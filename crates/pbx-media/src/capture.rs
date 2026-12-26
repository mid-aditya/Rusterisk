//! Per-call pcap capture of SIP and RTP/RTCP datagrams.
//!
//! Files use classic pcap with `LINKTYPE_RAW` (101): each record contains a
//! synthetic IPv4/IPv6 + UDP header followed by the captured SIP or RTP payload.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

const LINKTYPE_RAW: u32 = 101;
const SNAPLEN: u32 = 65_535;

pub struct CaptureManager {
    dir: PathBuf,
    include_sip: bool,
    include_rtp: bool,
    files: Mutex<HashMap<String, Arc<Mutex<CaptureWriter>>>>,
}

impl CaptureManager {
    pub fn new(
        dir: impl AsRef<Path>,
        include_sip: bool,
        include_rtp: bool,
    ) -> std::io::Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        let manager = Self {
            dir,
            include_sip,
            include_rtp,
            files: Mutex::new(HashMap::new()),
        };
        if include_sip || include_rtp {
            fs::create_dir_all(manager.dir_path())?;
        }
        Ok(manager)
    }

    pub fn dir_path(&self) -> &Path {
        &self.dir
    }

    pub fn sip_enabled(&self) -> bool {
        self.include_sip
    }

    pub fn rtp_enabled(&self) -> bool {
        self.include_rtp
    }

    pub fn call_file(&self, call_id: &str) -> PathBuf {
        self.dir.join(format!(
            "{}-{:08x}.pcap",
            sanitize_call_id(call_id),
            fnv1a(call_id) as u32
        ))
    }

    pub fn sink(self: &Arc<Self>, call_id: impl Into<String>) -> CaptureSink {
        CaptureSink {
            manager: self.clone(),
            call_id: Arc::new(call_id.into()),
        }
    }

    pub fn record_sip(&self, call_id: &str, src: SocketAddr, dst: SocketAddr, datagram: &[u8]) {
        if !self.include_sip {
            return;
        }
        self.record_packet(call_id, src, dst, datagram);
    }

    pub fn record_rtp(&self, call_id: &str, src: SocketAddr, dst: SocketAddr, datagram: &[u8]) {
        if !self.include_rtp {
            return;
        }
        self.record_packet(call_id, src, dst, datagram);
    }

    pub fn close_call(&self, call_id: &str) {
        let writer = self.files.lock().expect("capture map lock").remove(call_id);
        if let Some(writer) = writer {
            {
                let mut guard = match writer.lock() {
                    Ok(guard) => guard,
                    Err(_) => return,
                };
                let _ = guard.flush();
            }
        }
    }

    fn record_packet(&self, call_id: &str, src: SocketAddr, dst: SocketAddr, datagram: &[u8]) {
        let packet = build_ip_udp(src, dst, datagram);
        if packet.is_empty() {
            return;
        }
        let writer = match self.writer_for(call_id) {
            Ok(writer) => writer,
            Err(error) => {
                tracing::warn!(%error, call_id, "failed to open packet capture file");
                return;
            }
        };
        {
            let mut guard = match writer.lock() {
                Ok(guard) => guard,
                Err(_) => return,
            };
            if let Err(error) = guard.write_packet(&packet) {
                tracing::warn!(%error, call_id, "failed to write packet capture");
            }
        }
    }

    fn writer_for(&self, call_id: &str) -> std::io::Result<Arc<Mutex<CaptureWriter>>> {
        if let Some(existing) = self.files.lock().expect("capture map lock").get(call_id) {
            return Ok(existing.clone());
        }
        let path = self.call_file(call_id);
        let writer = Arc::new(Mutex::new(CaptureWriter::create(&path)?));
        let mut files = self.files.lock().expect("capture map lock");
        Ok(files.entry(call_id.to_string()).or_insert(writer).clone())
    }
}

#[derive(Clone)]
pub struct CaptureSink {
    manager: Arc<CaptureManager>,
    call_id: Arc<String>,
}

impl CaptureSink {
    pub fn record_rtp(&self, src: SocketAddr, dst: SocketAddr, datagram: &[u8]) {
        self.manager.record_rtp(&self.call_id, src, dst, datagram);
    }
}

struct CaptureWriter {
    file: BufWriter<File>,
}

impl CaptureWriter {
    fn create(path: &Path) -> std::io::Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let existing_len = fs::metadata(path).map(|meta| meta.len()).unwrap_or(0);
        if existing_len >= 24 {
            let file = OpenOptions::new().append(true).open(path)?;
            return Ok(Self {
                file: BufWriter::new(file),
            });
        }
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path)?;
        let mut writer = BufWriter::new(file);
        writer.write_all(&0xa1b2_c3d4u32.to_le_bytes())?;
        writer.write_all(&2u16.to_le_bytes())?;
        writer.write_all(&4u16.to_le_bytes())?;
        writer.write_all(&0i32.to_le_bytes())?;
        writer.write_all(&0u32.to_le_bytes())?;
        writer.write_all(&SNAPLEN.to_le_bytes())?;
        writer.write_all(&LINKTYPE_RAW.to_le_bytes())?;
        writer.flush()?;
        Ok(Self { file: writer })
    }

    fn write_packet(&mut self, packet: &[u8]) -> std::io::Result<()> {
        let since_epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let secs = since_epoch.as_secs().min(u32::MAX as u64) as u32;
        let micros = since_epoch.subsec_micros();
        let len = packet.len().min(SNAPLEN as usize) as u32;
        self.file.write_all(&secs.to_le_bytes())?;
        self.file.write_all(&micros.to_le_bytes())?;
        self.file.write_all(&len.to_le_bytes())?;
        self.file.write_all(&len.to_le_bytes())?;
        self.file.write_all(&packet[..len as usize])?;
        self.file.flush()
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

fn build_ip_udp(src: SocketAddr, dst: SocketAddr, payload: &[u8]) -> Vec<u8> {
    let payload = &payload[..payload.len().min(65_507)];
    match (src.ip(), dst.ip()) {
        (IpAddr::V4(src_ip), IpAddr::V4(dst_ip)) => {
            let udp_len = 8 + payload.len();
            let total_len = 20 + udp_len;
            let mut packet = Vec::with_capacity(total_len);
            packet.extend_from_slice(&[0x45, 0x00]);
            packet.extend_from_slice(&(total_len as u16).to_be_bytes());
            packet.extend_from_slice(&0u16.to_be_bytes());
            packet.extend_from_slice(&0u16.to_be_bytes());
            packet.push(64);
            packet.push(17);
            packet.extend_from_slice(&0u16.to_be_bytes());
            packet.extend_from_slice(&src_ip.octets());
            packet.extend_from_slice(&dst_ip.octets());
            let checksum = ipv4_checksum(&packet[..20]);
            packet[10..12].copy_from_slice(&checksum.to_be_bytes());
            packet.extend_from_slice(&src.port().to_be_bytes());
            packet.extend_from_slice(&dst.port().to_be_bytes());
            packet.extend_from_slice(&(udp_len as u16).to_be_bytes());
            packet.extend_from_slice(&0u16.to_be_bytes());
            packet.extend_from_slice(payload);
            packet
        }
        (IpAddr::V6(src_ip), IpAddr::V6(dst_ip)) => {
            let udp_len = 8 + payload.len();
            let mut packet = Vec::with_capacity(40 + udp_len);
            packet.extend_from_slice(&[0x60, 0x00, 0x00, 0x00]);
            packet.extend_from_slice(&(udp_len as u16).to_be_bytes());
            packet.push(17);
            packet.push(64);
            packet.extend_from_slice(&src_ip.octets());
            packet.extend_from_slice(&dst_ip.octets());
            packet.extend_from_slice(&src.port().to_be_bytes());
            packet.extend_from_slice(&dst.port().to_be_bytes());
            packet.extend_from_slice(&(udp_len as u16).to_be_bytes());
            packet.extend_from_slice(&0u16.to_be_bytes());
            packet.extend_from_slice(payload);
            packet
        }
        _ => Vec::new(),
    }
}

fn ipv4_checksum(header: &[u8]) -> u16 {
    let mut sum: u32 = 0;
    for chunk in header.chunks(2) {
        let word = if chunk.len() == 2 {
            u16::from_be_bytes([chunk[0], chunk[1]])
        } else {
            (chunk[0] as u16) << 8
        };
        sum = sum.wrapping_add(word as u32);
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

fn sanitize_call_id(call_id: &str) -> String {
    let cleaned: String = call_id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        return "call".to_string();
    }
    cleaned.chars().take(100).collect()
}

fn fnv1a(text: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, SocketAddr};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir() -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        std::env::temp_dir().join(format!("rusterisk-capture-{}-{nanos}", std::process::id()))
    }

    #[test]
    fn pcap_records_sip_and_rtp_payloads_with_ipv4_udp_headers() {
        let dir = temp_dir();
        let manager = Arc::new(CaptureManager::new(&dir, true, true).expect("manager"));
        let call_id = "call-1@127.0.0.1";
        let sip_src = SocketAddr::from(([127, 0, 0, 1], 5060));
        let sip_dst = SocketAddr::from(([127, 0, 0, 1], 5061));
        let sip = b"INVITE sip:100@pbx SIP/2.0\r\nCall-ID: call-1@127.0.0.1\r\n\r\n";
        manager.record_sip(call_id, sip_src, sip_dst, sip);

        let sink = manager.sink(call_id);
        let rtp_src = SocketAddr::from(([127, 0, 0, 1], 4000));
        let rtp_dst = SocketAddr::from(([127, 0, 0, 1], 4002));
        let rtp = [
            0x80u8, 0x00, 0x00, 0x01, 0, 0, 0, 160, 1, 2, 3, 4, 9, 8, 7, 6,
        ];
        sink.record_rtp(rtp_src, rtp_dst, &rtp);
        manager.close_call(call_id);

        let path = manager.call_file(call_id);
        assert!(path.exists());
        assert!(path
            .file_name()
            .expect("name")
            .to_string_lossy()
            .ends_with(".pcap"));
        let bytes = fs::read(&path).expect("pcap read");
        assert_eq!(&bytes[..4], &[0xd4, 0xc3, 0xb2, 0xa1]);
        assert_eq!(
            u32::from_le_bytes(bytes[20..24].try_into().expect("linktype")),
            LINKTYPE_RAW
        );

        let mut offset = 24usize;
        let mut payloads = Vec::new();
        let mut endpoints = Vec::new();
        while offset < bytes.len() {
            let incl_len =
                u32::from_le_bytes(bytes[offset + 8..offset + 12].try_into().expect("len"))
                    as usize;
            let packet = &bytes[offset + 16..offset + 16 + incl_len];
            offset += 16 + incl_len;
            assert_eq!(packet[0] >> 4, 4);
            assert_eq!(packet[9], 17);
            let ip_len = u16::from_be_bytes([packet[2], packet[3]]) as usize;
            assert_eq!(ip_len, packet.len());
            let src_port = u16::from_be_bytes([packet[20], packet[21]]);
            let dst_port = u16::from_be_bytes([packet[22], packet[23]]);
            let udp_len = u16::from_be_bytes([packet[24], packet[25]]) as usize;
            assert_eq!(udp_len, packet.len() - 20);
            payloads.push(packet[28..].to_vec());
            endpoints.push((src_port, dst_port));
        }
        assert_eq!(payloads.len(), 2);
        assert_eq!(payloads[0], sip.to_vec());
        assert_eq!(payloads[1], rtp.to_vec());
        assert_eq!(endpoints[0], (5060, 5061));
        assert_eq!(endpoints[1], (4000, 4002));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn disabled_protocols_do_not_create_files_and_ipv6_packets_are_supported() {
        let dir = temp_dir();
        let manager = Arc::new(CaptureManager::new(&dir, false, false).expect("manager disabled"));
        manager.record_sip(
            "call-off",
            SocketAddr::from(([127, 0, 0, 1], 5060)),
            SocketAddr::from(([127, 0, 0, 1], 5061)),
            b"INVITE",
        );
        assert!(!manager.call_file("call-off").exists());

        let manager = Arc::new(CaptureManager::new(&dir, true, false).expect("manager"));
        let src: SocketAddr = "[::1]:5060".parse().expect("ipv6 src");
        let dst: SocketAddr = "[::1]:5061".parse().expect("ipv6 dst");
        manager.record_sip("call-v6", src, dst, b"OPTIONS");
        manager.close_call("call-v6");
        let bytes = fs::read(manager.call_file("call-v6")).expect("pcap read");
        assert_eq!(bytes[24 + 16] >> 4, 6);
    }

    #[test]
    fn sanitizes_unsafe_call_id_characters() {
        let dir = temp_dir();
        let manager = CaptureManager::new(&dir, true, true).expect("manager");
        let path = manager.call_file("abc/def*ghi");
        let name = path.file_name().expect("name").to_string_lossy();
        assert!(name.starts_with("abc_def_ghi-"));
        assert!(name.ends_with(".pcap"));
        let _ = Ipv4Addr::LOCALHOST;
        let _ = fs::remove_dir_all(dir);
    }
}
