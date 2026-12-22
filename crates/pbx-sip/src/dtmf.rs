//! SIP INFO DTMF parsing (`application/dtmf-relay` and `application/dtmf`).

use pbx_media::dtmf::DtmfDigit;

/// A DTMF digit carried in a SIP INFO body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DtmfInfo {
    pub digit: DtmfDigit,
    pub duration_ms: Option<u32>,
}

/// Parse an INFO body carrying DTMF.
///
/// Supports `application/dtmf-relay` (`Signal=5` + `Duration=200`) and
/// `application/dtmf` (single digit body).
pub fn parse_info_dtmf(content_type: &str, body: &[u8]) -> Option<DtmfInfo> {
    let content_type = content_type.to_ascii_lowercase();
    let text = std::str::from_utf8(body).ok()?;
    if content_type.contains("application/dtmf-relay") {
        let mut digit = None;
        let mut duration_ms = None;
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            match key.trim().to_ascii_lowercase().as_str() {
                "signal" => digit = parse_signal(value.trim()),
                "duration" => duration_ms = value.trim().parse::<u32>().ok(),
                _ => {}
            }
        }
        return digit.map(|digit| DtmfInfo { digit, duration_ms });
    }
    if content_type.contains("application/dtmf") {
        let mut chars = text.trim().chars();
        let digit = DtmfDigit::from_char(chars.next()?)?;
        if chars.next().is_some() {
            return None;
        }
        return Some(DtmfInfo {
            digit,
            duration_ms: None,
        });
    }
    None
}

fn parse_signal(value: &str) -> Option<DtmfDigit> {
    if let Ok(code) = value.parse::<u8>() {
        return DtmfDigit::from_event_code(code);
    }
    let mut chars = value.chars();
    let digit = DtmfDigit::from_char(chars.next()?)?;
    chars.next().is_none().then_some(digit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_dtmf_relay_signal_and_duration() {
        assert_eq!(
            parse_info_dtmf("application/dtmf-relay", b"Signal=5\r\nDuration=200\r\n"),
            Some(DtmfInfo {
                digit: DtmfDigit::D5,
                duration_ms: Some(200),
            })
        );
        assert_eq!(
            parse_info_dtmf("application/dtmf-relay", b"signal=#\r\nduration=250\r\n"),
            Some(DtmfInfo {
                digit: DtmfDigit::Hash,
                duration_ms: Some(250),
            })
        );
        assert_eq!(
            parse_info_dtmf("application/dtmf-relay", b"Signal=10\r\n"),
            Some(DtmfInfo {
                digit: DtmfDigit::Star,
                duration_ms: None,
            })
        );
        assert_eq!(
            parse_info_dtmf("application/dtmf-relay", b"Signal=99\r\n"),
            None
        );
    }

    #[test]
    fn parses_application_dtmf_body() {
        assert_eq!(
            parse_info_dtmf("application/dtmf", b"9\r\n"),
            Some(DtmfInfo {
                digit: DtmfDigit::D9,
                duration_ms: None,
            })
        );
        assert_eq!(
            parse_info_dtmf("application/dtmf; charset=utf-8", b"*"),
            Some(DtmfInfo {
                digit: DtmfDigit::Star,
                duration_ms: None,
            })
        );
        assert_eq!(parse_info_dtmf("application/dtmf", b"12"), None);
        assert_eq!(parse_info_dtmf("application/sdp", b"9"), None);
    }
}
