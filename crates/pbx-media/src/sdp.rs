use std::net::{IpAddr, SocketAddr};

use crate::srtp::CryptoAttribute;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaEndpoint {
    pub index: usize,
    pub kind: String,
    pub addr: SocketAddr,
    pub rtcp_addr: SocketAddr,
    pub rtcp_mux: bool,
    pub crypto: Option<CryptoAttribute>,
}

/// A codec advertised by one `m=` line: payload type plus `a=rtpmap` parameters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodecFormat {
    pub payload_type: u8,
    pub encoding: String,
    pub clock_rate: u32,
    pub channels: u16,
    pub fmtp: Option<String>,
}

impl CodecFormat {
    pub fn new(
        payload_type: u8,
        encoding: impl Into<String>,
        clock_rate: u32,
        channels: u16,
    ) -> Self {
        Self {
            payload_type,
            encoding: encoding.into(),
            clock_rate,
            channels,
            fmtp: None,
        }
    }

    pub fn with_fmtp(mut self, fmtp: impl Into<String>) -> Self {
        self.fmtp = Some(fmtp.into());
        self
    }

    pub fn is_dynamic(&self) -> bool {
        self.payload_type >= 96
    }

    pub fn rtpmap_line(&self) -> String {
        if self.channels > 1 {
            format!(
                "a=rtpmap:{} {}/{}/{}",
                self.payload_type, self.encoding, self.clock_rate, self.channels
            )
        } else {
            format!(
                "a=rtpmap:{} {}/{}",
                self.payload_type, self.encoding, self.clock_rate
            )
        }
    }

    pub fn fmtp_line(&self) -> Option<String> {
        self.fmtp
            .as_ref()
            .map(|fmtp| format!("a=fmtp:{} {fmtp}", self.payload_type))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SdpMedia {
    pub kind: String,
    pub port: u16,
    pub protocol: String,
    pub formats: Vec<String>,
    pub connection: Option<IpAddr>,
    pub rtcp_port: Option<u16>,
    pub rtcp_mux: bool,
    pub crypto: Option<CryptoAttribute>,
    pub lines: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SdpSession {
    pub session_lines: Vec<String>,
    pub session_connection: Option<IpAddr>,
    pub media: Vec<SdpMedia>,
}

impl SdpSession {
    pub fn parse(body: &[u8]) -> Option<Self> {
        let text = std::str::from_utf8(body).ok()?;
        let mut session_lines = Vec::new();
        let mut media: Vec<SdpMedia> = Vec::new();
        let mut session_connection = None;
        let mut has_version = false;
        let mut current_media: Option<SdpMedia> = None;

        for raw in text.lines() {
            let line = raw.trim_end_matches('\r').to_string();
            if line.starts_with("m=") {
                if let Some(previous) = current_media.take() {
                    media.push(previous);
                }
                let mut fields = line.split_whitespace();
                let kind = fields.next()?.strip_prefix("m=")?.to_string();
                let port = fields.next()?.parse::<u16>().ok()?;
                let protocol = fields.next()?.to_string();
                let formats = fields.map(str::to_string).collect();
                current_media = Some(SdpMedia {
                    kind,
                    port,
                    protocol,
                    formats,
                    connection: None,
                    rtcp_port: None,
                    rtcp_mux: false,
                    crypto: None,
                    lines: vec![line],
                });
                continue;
            }
            if let Some(media) = current_media.as_mut() {
                if let Some(ip) = parse_connection(&line) {
                    media.connection = Some(ip);
                } else if let Some(port) = parse_rtcp_port(&line) {
                    media.rtcp_port = Some(port);
                } else if line.trim().eq_ignore_ascii_case("a=rtcp-mux") {
                    media.rtcp_mux = true;
                } else if media.crypto.is_none() {
                    media.crypto = CryptoAttribute::parse_line(&line);
                }
                media.lines.push(line);
            } else {
                if line.starts_with("v=") {
                    has_version = true;
                }
                if let Some(ip) = parse_connection(&line) {
                    session_connection = Some(ip);
                }
                session_lines.push(line);
            }
        }
        if let Some(last) = current_media {
            media.push(last);
        }
        if !has_version || media.is_empty() {
            return None;
        }
        Some(Self {
            session_lines,
            session_connection,
            media,
        })
    }

    pub fn media_endpoints(&self) -> Option<Vec<MediaEndpoint>> {
        let mut endpoints = Vec::new();
        for (index, media) in self.media.iter().enumerate() {
            if media.port == 0 {
                continue;
            }
            let ip = media.connection.or(self.session_connection)?;
            let addr = SocketAddr::new(ip, media.port);
            let rtcp_port = media.rtcp_port.unwrap_or(media.port.wrapping_add(1));
            let rtcp_addr = SocketAddr::new(ip, rtcp_port);
            endpoints.push(MediaEndpoint {
                index,
                kind: media.kind.clone(),
                addr,
                rtcp_addr,
                rtcp_mux: media.rtcp_mux,
                crypto: media.crypto.clone(),
            });
        }
        if endpoints.is_empty() {
            None
        } else {
            Some(endpoints)
        }
    }

    pub fn audio_addr(&self) -> Option<SocketAddr> {
        self.media_endpoints()?
            .into_iter()
            .find(|endpoint| endpoint.kind == "audio")
            .map(|endpoint| endpoint.addr)
    }

    pub fn rewrite_streams(
        &self,
        advertise_ip: IpAddr,
        relay_addrs: &[SocketAddr],
        crypto_overrides: &[Option<CryptoAttribute>],
    ) -> Option<Vec<u8>> {
        self.rewrite_streams_with_formats(advertise_ip, relay_addrs, crypto_overrides, &[])
    }

    /// Rewrite relay addresses, crypto attributes and, optionally, the payload
    /// type list of individual media streams.
    ///
    /// A stream with a format override gets a fresh `m=` format list, its
    /// original `a=rtpmap`/`a=fmtp` lines dropped, and an `a=rtpmap` line
    /// emitted for every dynamic payload type in the override.
    pub fn rewrite_streams_with_formats(
        &self,
        advertise_ip: IpAddr,
        relay_addrs: &[SocketAddr],
        crypto_overrides: &[Option<CryptoAttribute>],
        format_overrides: &[Option<Vec<CodecFormat>>],
    ) -> Option<Vec<u8>> {
        let family = if advertise_ip.is_ipv4() { "IP4" } else { "IP6" };
        let mut out: Vec<String> = Vec::new();
        let session_has_connection = self.session_connection.is_some();
        for line in &self.session_lines {
            if line.starts_with("c=IN IP4 ") || line.starts_with("c=IN IP6 ") {
                out.push(format!("c=IN {family} {advertise_ip}"));
            } else {
                out.push(line.clone());
            }
        }

        for (index, media) in self.media.iter().enumerate() {
            let relay = relay_addrs.get(index).copied().filter(|_| media.port != 0);
            let Some(relay) = relay else {
                out.extend(media.lines.iter().cloned());
                continue;
            };
            let format_override = format_overrides.get(index).and_then(|value| value.as_ref());
            let formats = match format_override {
                Some(formats) => formats
                    .iter()
                    .map(|format| format.payload_type.to_string())
                    .collect::<Vec<_>>()
                    .join(" "),
                None => media.formats.join(" "),
            };
            out.push(format!(
                "m={} {} {} {}",
                media.kind,
                relay.port(),
                media.protocol,
                formats
            ));
            if !session_has_connection && media.connection.is_none() {
                out.push(format!("c=IN {family} {advertise_ip}"));
            }
            let override_attr = crypto_overrides.get(index).and_then(|value| value.as_ref());
            let mut crypto_written = false;
            for line in media.lines.iter().skip(1) {
                let lower = line.trim().to_ascii_lowercase();
                if format_override.is_some()
                    && (lower.starts_with("a=rtpmap:") || lower.starts_with("a=fmtp:"))
                {
                    continue;
                }
                if line.starts_with("c=IN IP4 ") || line.starts_with("c=IN IP6 ") {
                    out.push(format!("c=IN {family} {advertise_ip}"));
                } else if lower.starts_with("a=rtcp:") {
                    let rtcp_port = relay.port().wrapping_add(1);
                    out.push(format!("a=rtcp:{rtcp_port} IN {family} {advertise_ip}"));
                } else if lower.starts_with("a=crypto:") {
                    crypto_written = true;
                    if let Some(attr) = override_attr {
                        out.push(attr.to_line());
                    } else {
                        out.push(line.clone());
                    }
                } else {
                    out.push(line.clone());
                }
            }
            if let Some(formats) = format_override {
                for format in formats.iter().filter(|format| format.is_dynamic()) {
                    out.push(format.rtpmap_line());
                }
                for format in formats {
                    if let Some(line) = format.fmtp_line() {
                        out.push(line);
                    }
                }
            }
            if !crypto_written {
                if let Some(attr) = override_attr {
                    out.push(attr.to_line());
                }
            }
        }
        Some(out.join("\r\n").into_bytes())
    }
}

impl SdpMedia {
    /// Codecs advertised by this media section, in `m=` format order.
    pub fn codec_formats(&self) -> Vec<CodecFormat> {
        self.formats
            .iter()
            .filter_map(|format| {
                let payload_type = format.parse::<u8>().ok()?;
                if let Some(parsed) = self.rtpmap_for(payload_type) {
                    return Some(parsed);
                }
                let codec = crate::codec::Codec::from_payload_type(payload_type)?;
                Some(CodecFormat::new(
                    payload_type,
                    codec.encoding_name(),
                    codec.rtp_clock_rate(),
                    1,
                ))
            })
            .collect()
    }

    fn rtpmap_for(&self, payload_type: u8) -> Option<CodecFormat> {
        for line in &self.lines {
            let Some(rest) = line.trim().strip_prefix("a=rtpmap:") else {
                continue;
            };
            let mut fields = rest.split_whitespace();
            let parsed_type = fields.next()?.parse::<u8>().ok()?;
            if parsed_type != payload_type {
                continue;
            }
            let encoding = fields.next()?;
            let mut parts = encoding.split('/');
            let name = parts.next()?.to_string();
            let clock_rate = parts.next()?.parse().ok()?;
            let channels = parts
                .next()
                .and_then(|channels| channels.parse().ok())
                .unwrap_or(1);
            return Some(CodecFormat::new(parsed_type, name, clock_rate, channels));
        }
        None
    }
}

fn parse_connection(line: &str) -> Option<IpAddr> {
    let line = line.trim();
    let value = line
        .strip_prefix("c=IN IP4 ")
        .or_else(|| line.strip_prefix("c=IN IP6 "))?;
    value.trim().parse().ok()
}

fn parse_rtcp_port(line: &str) -> Option<u16> {
    let line = line.trim();
    let rest = line
        .to_ascii_lowercase()
        .strip_prefix("a=rtcp:")?
        .to_string();
    rest.split_whitespace().next()?.parse().ok()
}

pub fn rewrite_multi(
    body: &[u8],
    advertise_ip: IpAddr,
    relay_addrs: &[SocketAddr],
    crypto_overrides: &[Option<CryptoAttribute>],
) -> Option<Vec<u8>> {
    SdpSession::parse(body)?.rewrite_streams(advertise_ip, relay_addrs, crypto_overrides)
}

pub fn parse_endpoints(body: &[u8]) -> Option<Vec<MediaEndpoint>> {
    SdpSession::parse(body)?.media_endpoints()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::srtp::SrtpCryptoSuite;

    fn multi_sdp() -> Vec<u8> {
        b"v=0\r\n\
          o=- 1 1 IN IP4 192.0.2.10\r\n\
          s=-\r\n\
          c=IN IP4 192.0.2.10\r\n\
          t=0 0\r\n\
          m=audio 4000 RTP/AVP 0 8\r\n\
          c=IN IP4 203.0.113.10\r\n\
          a=rtcp:4001\r\n\
          a=crypto:1 AES_CM_128_HMAC_SHA1_80 inline:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwd\r\n\
          m=video 5000 RTP/AVP 96\r\n\
          a=rtcp-mux\r\n\
          a=mid:video\r\n"
            .to_vec()
    }

    #[test]
    fn parses_multiple_media_sections_and_endpoints() {
        let session = SdpSession::parse(&multi_sdp()).expect("multi SDP");
        assert_eq!(session.media.len(), 2);
        assert_eq!(session.media[0].kind, "audio");
        assert_eq!(session.media[0].port, 4000);
        assert_eq!(session.media[0].rtcp_port, Some(4001));
        assert!(session.media[0].crypto.is_some());
        assert_eq!(session.media[1].kind, "video");
        assert!(session.media[1].rtcp_mux);
        let endpoints = session.media_endpoints().expect("endpoints");
        assert_eq!(endpoints.len(), 2);
        assert_eq!(endpoints[0].addr, "203.0.113.10:4000".parse().unwrap());
        assert_eq!(endpoints[0].rtcp_addr, "203.0.113.10:4001".parse().unwrap());
        assert_eq!(endpoints[1].addr, "192.0.2.10:5000".parse().unwrap());
        assert_eq!(endpoints[1].rtcp_addr, "192.0.2.10:5001".parse().unwrap());
        assert_eq!(
            session.audio_addr(),
            Some("203.0.113.10:4000".parse().unwrap())
        );
    }

    #[test]
    fn rewrites_all_media_sections_with_relay_ports_and_crypto() {
        let session = SdpSession::parse(&multi_sdp()).expect("multi SDP");
        let relays = [
            SocketAddr::from(([127, 0, 0, 1], 41000)),
            SocketAddr::from(([127, 0, 0, 1], 42000)),
        ];
        let video_crypto = CryptoAttribute {
            tag: 2,
            suite: SrtpCryptoSuite::AesCm128HmacSha1_32,
            key: vec![9u8; 30],
        };
        let overrides = [None, Some(video_crypto.clone())];
        let rewritten = session
            .rewrite_streams(
                IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
                &relays,
                &overrides,
            )
            .expect("rewritten");
        let text = String::from_utf8(rewritten).expect("UTF-8");
        assert!(text.contains("m=audio 41000 RTP/AVP 0 8"));
        assert!(text.contains("m=video 42000 RTP/AVP 96"));
        assert!(text.contains("a=rtcp:41001 IN IP4 127.0.0.1"));
        assert!(text.contains(&video_crypto.to_line()));
        assert!(text.contains("c=IN IP4 127.0.0.1"));
        assert!(!text.contains("203.0.113.10"));
        let parsed = SdpSession::parse(text.as_bytes()).expect("reparse");
        assert_eq!(parsed.media[0].port, 41000);
        assert_eq!(parsed.media[1].port, 42000);
        assert_eq!(parsed.media[1].crypto, Some(video_crypto));
    }

    #[test]
    fn preserves_rejected_media_sections() {
        let body = b"v=0\r\no=- 1 1 IN IP4 192.0.2.10\r\ns=-\r\nc=IN IP4 192.0.2.10\r\nt=0 0\r\nm=audio 4000 RTP/AVP 0\r\nm=video 0 RTP/AVP 96\r\n";
        let session = SdpSession::parse(body).expect("SDP");
        let relays = [
            SocketAddr::from(([127, 0, 0, 1], 41000)),
            SocketAddr::from(([127, 0, 0, 1], 42000)),
        ];
        let rewritten = session
            .rewrite_streams(
                IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
                &relays,
                &[None, None],
            )
            .expect("rewrite");
        let text = String::from_utf8(rewritten).expect("UTF-8");
        assert!(text.contains("m=audio 41000 RTP/AVP 0"));
        assert!(text.contains("m=video 0 RTP/AVP 96"));
        assert_eq!(session.media_endpoints().map(|v| v.len()), Some(1));
    }

    #[test]
    fn rewrites_formats_and_rtpmap_per_stream() {
        let body = b"v=0\r\no=- 1 1 IN IP4 192.0.2.10\r\ns=-\r\nc=IN IP4 192.0.2.10\r\nt=0 0\r\nm=audio 4000 RTP/AVP 0 8\r\na=rtpmap:8 PCMA/8000\r\na=fmtp:8 mode=1\r\nm=video 5000 RTP/AVP 96\r\na=rtpmap:96 VP8/90000\r\n";
        let session = SdpSession::parse(body).expect("SDP");
        let relays = [
            SocketAddr::from(([127, 0, 0, 1], 41000)),
            SocketAddr::from(([127, 0, 0, 1], 42000)),
        ];
        let opus = CodecFormat::new(crate::codec::DEFAULT_OPUS_PAYLOAD_TYPE, "opus", 48_000, 2);
        let rewritten = session
            .rewrite_streams_with_formats(
                IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
                &relays,
                &[None, None],
                &[Some(vec![opus]), None],
            )
            .expect("rewrite");
        let text = String::from_utf8(rewritten).expect("UTF-8");
        assert!(text.contains("m=audio 41000 RTP/AVP 111"));
        assert!(text.contains("a=rtpmap:111 opus/48000/2"));
        assert!(!text.contains("a=rtpmap:8 PCMA/8000"));
        assert!(!text.contains("a=fmtp:8"));
        assert!(text.contains("m=video 42000 RTP/AVP 96"));
        assert!(text.contains("a=rtpmap:96 VP8/90000"));
    }

    #[test]
    fn reads_codec_formats_from_rtpmap_and_static_payloads() {
        let body = b"v=0\r\no=- 1 1 IN IP4 192.0.2.10\r\ns=-\r\nc=IN IP4 192.0.2.10\r\nt=0 0\r\nm=audio 4000 RTP/AVP 0 9 111\r\na=rtpmap:111 opus/48000/2\r\n";
        let session = SdpSession::parse(body).expect("SDP");
        let formats = session.media[0].codec_formats();
        assert_eq!(formats.len(), 3);
        assert_eq!(formats[0], CodecFormat::new(0, "PCMU", 8_000, 1));
        assert_eq!(formats[1], CodecFormat::new(9, "G722", 8_000, 1));
        assert_eq!(formats[2], CodecFormat::new(111, "opus", 48_000, 2));
        assert!(formats[2].is_dynamic());
        assert_eq!(formats[2].rtpmap_line(), "a=rtpmap:111 opus/48000/2");
    }
}
