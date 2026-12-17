#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum RtcpError {
    #[error("RTCP packet is truncated")]
    Truncated,
    #[error("invalid RTCP version")]
    InvalidVersion,
    #[error("invalid RTCP length")]
    InvalidLength,
    #[error("invalid RTCP padding")]
    InvalidPadding,
}

pub const PT_SR: u8 = 200;
pub const PT_RR: u8 = 201;
pub const PT_BYE: u8 = 203;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportBlock {
    pub ssrc: u32,
    pub fraction_lost: u8,
    pub cumulative_lost: i32,
    pub extended_highest_seq: u32,
    pub jitter: u32,
    pub last_sr: u32,
    pub delay_since_last_sr: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SenderReport {
    pub ssrc: u32,
    pub ntp_timestamp: u64,
    pub rtp_timestamp: u32,
    pub packet_count: u32,
    pub octet_count: u32,
    pub reports: Vec<ReportBlock>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiverReport {
    pub ssrc: u32,
    pub reports: Vec<ReportBlock>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bye {
    pub ssrcs: Vec<u32>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RtcpPacket {
    SenderReport(SenderReport),
    ReceiverReport(ReceiverReport),
    Bye(Bye),
    Other { payload_type: u8, data: Vec<u8> },
}

impl RtcpPacket {
    pub fn encode(&self) -> Vec<u8> {
        match self {
            Self::SenderReport(report) => encode_sender_report(report),
            Self::ReceiverReport(report) => encode_receiver_report(report),
            Self::Bye(bye) => encode_bye(bye),
            Self::Other { payload_type, data } => encode_raw(*payload_type, 0, data),
        }
    }
}

pub fn looks_like_rtcp(packet: &[u8]) -> bool {
    if packet.len() < 8 || (packet[0] >> 6) != 2 || !(192..=223).contains(&packet[1]) {
        return false;
    }
    let words = usize::from(u16::from_be_bytes([packet[2], packet[3]]));
    (words + 1) * 4 <= packet.len()
}

pub fn parse_rtcp(packet: &[u8]) -> Result<Vec<RtcpPacket>, RtcpError> {
    let mut packets = Vec::new();
    let mut offset = 0usize;
    while offset < packet.len() {
        if offset + 4 > packet.len() {
            return Err(RtcpError::Truncated);
        }
        let header = packet[offset];
        if header >> 6 != 2 {
            return Err(RtcpError::InvalidVersion);
        }
        let count = usize::from(header & 0x1f);
        let has_padding = header & 0x20 != 0;
        let payload_type = packet[offset + 1];
        let words = usize::from(u16::from_be_bytes([packet[offset + 2], packet[offset + 3]]));
        let length = (words + 1).checked_mul(4).ok_or(RtcpError::InvalidLength)?;
        let end = offset.checked_add(length).ok_or(RtcpError::InvalidLength)?;
        if end > packet.len() {
            return Err(RtcpError::Truncated);
        }
        let mut body = &packet[offset + 4..end];
        if has_padding {
            let Some(&pad) = body.last() else {
                return Err(RtcpError::InvalidPadding);
            };
            let pad = usize::from(pad);
            if pad == 0 || pad > body.len() {
                return Err(RtcpError::InvalidPadding);
            }
            body = &body[..body.len() - pad];
        }
        packets.push(parse_body(payload_type, count, body)?);
        offset = end;
    }
    Ok(packets)
}

fn parse_body(payload_type: u8, count: usize, body: &[u8]) -> Result<RtcpPacket, RtcpError> {
    match payload_type {
        PT_SR => {
            let base = 24usize;
            if body.len() < base + count * 24 {
                return Err(RtcpError::Truncated);
            }
            let ssrc = u32::from_be_bytes(body[0..4].try_into().expect("4 bytes"));
            let ntp_timestamp = u64::from_be_bytes(body[4..12].try_into().expect("8 bytes"));
            let rtp_timestamp = u32::from_be_bytes(body[12..16].try_into().expect("4 bytes"));
            let packet_count = u32::from_be_bytes(body[16..20].try_into().expect("4 bytes"));
            let octet_count = u32::from_be_bytes(body[20..24].try_into().expect("4 bytes"));
            let reports = parse_blocks(&body[base..]);
            Ok(RtcpPacket::SenderReport(SenderReport {
                ssrc,
                ntp_timestamp,
                rtp_timestamp,
                packet_count,
                octet_count,
                reports,
            }))
        }
        PT_RR => {
            if body.len() < 4 + count * 24 {
                return Err(RtcpError::Truncated);
            }
            let ssrc = u32::from_be_bytes(body[0..4].try_into().expect("4 bytes"));
            let reports = parse_blocks(&body[4..]);
            Ok(RtcpPacket::ReceiverReport(ReceiverReport { ssrc, reports }))
        }
        PT_BYE => {
            if body.len() < count * 4 {
                return Err(RtcpError::Truncated);
            }
            let mut ssrcs = Vec::with_capacity(count);
            for index in 0..count {
                let start = index * 4;
                ssrcs.push(u32::from_be_bytes(
                    body[start..start + 4].try_into().expect("4 bytes"),
                ));
            }
            let reason = if body.len() > count * 4 {
                let len = usize::from(body[count * 4]);
                if count * 4 + 1 + len > body.len() {
                    return Err(RtcpError::Truncated);
                }
                let text = &body[count * 4 + 1..count * 4 + 1 + len];
                Some(String::from_utf8_lossy(text).into_owned())
            } else {
                None
            };
            Ok(RtcpPacket::Bye(Bye { ssrcs, reason }))
        }
        other => Ok(RtcpPacket::Other {
            payload_type: other,
            data: body.to_vec(),
        }),
    }
}

fn parse_blocks(data: &[u8]) -> Vec<ReportBlock> {
    let blocks = data.len() / 24;
    let mut reports = Vec::with_capacity(blocks);
    for index in 0..blocks {
        let block = &data[index * 24..(index + 1) * 24];
        let ssrc = u32::from_be_bytes(block[0..4].try_into().expect("4 bytes"));
        let fraction_lost = block[4];
        let raw = (i32::from(block[5]) << 16) | (i32::from(block[6]) << 8) | i32::from(block[7]);
        let cumulative_lost = if raw & 0x80_0000 != 0 {
            raw | !0x00ff_ffff
        } else {
            raw
        };
        let extended_highest_seq = u32::from_be_bytes(block[8..12].try_into().expect("4 bytes"));
        let jitter = u32::from_be_bytes(block[12..16].try_into().expect("4 bytes"));
        let last_sr = u32::from_be_bytes(block[16..20].try_into().expect("4 bytes"));
        let delay_since_last_sr = u32::from_be_bytes(block[20..24].try_into().expect("4 bytes"));
        reports.push(ReportBlock {
            ssrc,
            fraction_lost,
            cumulative_lost,
            extended_highest_seq,
            jitter,
            last_sr,
            delay_since_last_sr,
        });
    }
    reports
}

pub fn encode_sender_report(report: &SenderReport) -> Vec<u8> {
    let count = report.reports.len().min(31);
    let mut body = Vec::with_capacity(24 + count * 24);
    body.extend_from_slice(&report.ssrc.to_be_bytes());
    body.extend_from_slice(&report.ntp_timestamp.to_be_bytes());
    body.extend_from_slice(&report.rtp_timestamp.to_be_bytes());
    body.extend_from_slice(&report.packet_count.to_be_bytes());
    body.extend_from_slice(&report.octet_count.to_be_bytes());
    for block in report.reports.iter().take(count) {
        encode_block(&mut body, block);
    }
    encode_raw(PT_SR, count as u8, &body)
}

pub fn encode_receiver_report(report: &ReceiverReport) -> Vec<u8> {
    let count = report.reports.len().min(31);
    let mut body = Vec::with_capacity(8 + count * 24);
    body.extend_from_slice(&report.ssrc.to_be_bytes());
    for block in report.reports.iter().take(count) {
        encode_block(&mut body, block);
    }
    encode_raw(PT_RR, count as u8, &body)
}

pub fn encode_bye(bye: &Bye) -> Vec<u8> {
    let count = bye.ssrcs.len().min(31);
    let mut body = Vec::new();
    for ssrc in bye.ssrcs.iter().take(count) {
        body.extend_from_slice(&ssrc.to_be_bytes());
    }
    if let Some(reason) = &bye.reason {
        let bytes = reason.as_bytes();
        let len = bytes.len().min(255);
        body.push(len as u8);
        body.extend_from_slice(&bytes[..len]);
    }
    encode_raw(PT_BYE, count as u8, &body)
}

fn encode_block(out: &mut Vec<u8>, block: &ReportBlock) {
    out.extend_from_slice(&block.ssrc.to_be_bytes());
    out.push(block.fraction_lost);
    let raw = block.cumulative_lost.to_be_bytes();
    out.extend_from_slice(&raw[1..4]);
    out.extend_from_slice(&block.extended_highest_seq.to_be_bytes());
    out.extend_from_slice(&block.jitter.to_be_bytes());
    out.extend_from_slice(&block.last_sr.to_be_bytes());
    out.extend_from_slice(&block.delay_since_last_sr.to_be_bytes());
}

fn encode_raw(payload_type: u8, count: u8, body: &[u8]) -> Vec<u8> {
    let mut padded = body.to_vec();
    while !padded.len().is_multiple_of(4) {
        padded.push(0);
    }
    let words = (padded.len() / 4) as u16;
    let mut out = Vec::with_capacity(4 + padded.len());
    out.push(0x80 | (count & 0x1f));
    out.push(payload_type);
    out.extend_from_slice(&words.to_be_bytes());
    out.extend_from_slice(&padded);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_block() -> ReportBlock {
        ReportBlock {
            ssrc: 0x1122_3344,
            fraction_lost: 7,
            cumulative_lost: -3,
            extended_highest_seq: 42,
            jitter: 13,
            last_sr: 0x0102_0304,
            delay_since_last_sr: 99,
        }
    }

    #[test]
    fn sender_report_round_trip() {
        let report = SenderReport {
            ssrc: 0x0abc_def1,
            ntp_timestamp: 0x1234_5678_9abc_def0,
            rtp_timestamp: 0x0011_2233,
            packet_count: 500,
            octet_count: 80_000,
            reports: vec![sample_block()],
        };
        let encoded = encode_sender_report(&report);
        let parsed = parse_rtcp(&encoded).expect("parse SR");
        assert_eq!(parsed, vec![RtcpPacket::SenderReport(report)]);
        assert!(looks_like_rtcp(&encoded));
    }

    #[test]
    fn compound_receiver_report_and_bye_round_trip() {
        let rr = ReceiverReport {
            ssrc: 0xdead_beef,
            reports: vec![sample_block(), sample_block()],
        };
        let bye = Bye {
            ssrcs: vec![0xdead_beef],
            reason: Some("done".to_string()),
        };
        let mut compound = encode_receiver_report(&rr);
        compound.extend_from_slice(&encode_bye(&bye));
        let parsed = parse_rtcp(&compound).expect("parse compound");
        assert_eq!(
            parsed,
            vec![RtcpPacket::ReceiverReport(rr), RtcpPacket::Bye(bye),]
        );
    }

    #[test]
    fn rejects_truncated_and_bad_version() {
        assert_eq!(parse_rtcp(&[0x80, 200, 0, 1]), Err(RtcpError::Truncated));
        assert_eq!(
            parse_rtcp(&[0x00, 200, 0, 1]),
            Err(RtcpError::InvalidVersion)
        );
    }
}
