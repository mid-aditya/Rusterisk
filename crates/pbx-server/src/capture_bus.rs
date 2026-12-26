//! Records inbound/outbound SIP datagrams into per-call pcap files.

use std::net::SocketAddr;
use std::sync::Arc;

use pbx_media::CaptureManager;

pub fn capture_sip(
    capture: Option<&Arc<CaptureManager>>,
    datagram: &[u8],
    src: SocketAddr,
    dst: SocketAddr,
) {
    let Some(manager) = capture else {
        return;
    };
    if !manager.sip_enabled() {
        return;
    }
    let Some(call_id) = extract_call_id(datagram) else {
        return;
    };
    manager.record_sip(&call_id, src, dst, datagram);
}

pub fn extract_call_id(datagram: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(datagram);
    for line in text.lines() {
        if line.is_empty() {
            break;
        }
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim();
        if name.eq_ignore_ascii_case("Call-ID") || name.eq_ignore_ascii_case("i") {
            let value = value.trim();
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("rusterisk-{tag}-{}-{nanos}", std::process::id()));
        dir
    }

    #[test]
    fn extracts_call_id_from_request_response_and_compact_header() {
        let request = b"INVITE sip:100@pbx SIP/2.0\r\nVia: SIP/2.0/UDP 1.2.3.4\r\nCall-ID: call-abc@host\r\nCSeq: 1 INVITE\r\n\r\n";
        assert_eq!(extract_call_id(request).as_deref(), Some("call-abc@host"));
        let response = b"SIP/2.0 200 OK\r\nFrom: <sip:a@h>\r\nCall-ID: call-resp\r\n\r\n";
        assert_eq!(extract_call_id(response).as_deref(), Some("call-resp"));
        let compact = b"BYE sip:100@pbx SIP/2.0\r\ni: call-compact\r\n\r\n";
        assert_eq!(extract_call_id(compact).as_deref(), Some("call-compact"));
        assert_eq!(extract_call_id(b"OPTIONS sip:pbx SIP/2.0\r\n\r\n"), None);
    }

    #[test]
    fn capture_sip_writes_call_pcap() {
        let dir = temp_dir("capture-sip");
        let manager = Arc::new(CaptureManager::new(&dir, true, false).expect("manager"));
        let src: SocketAddr = "127.0.0.1:5060".parse().expect("src");
        let dst: SocketAddr = "127.0.0.1:5061".parse().expect("dst");
        let message = b"INVITE sip:100@pbx SIP/2.0\r\nCall-ID: call-sip-test\r\n\r\n";
        capture_sip(Some(&manager), message, src, dst);
        manager.close_call("call-sip-test");
        let bytes = std::fs::read(manager.call_file("call-sip-test")).expect("pcap");
        assert_eq!(&bytes[..4], &[0xd4, 0xc3, 0xb2, 0xa1]);
        assert!(bytes.windows(message.len()).any(|window| window == message));
        capture_sip(None, message, src, dst);
        let _ = std::fs::remove_dir_all(dir);
    }
}
