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
            out.push(format!(
                "m={} {} {} {}",
                media.kind,
                relay.port(),
                media.protocol,
                media.formats.join(" ")
            ));
            if !session_has_connection && media.connection.is_none() {
                out.push(format!("c=IN {family} {advertise_ip}"));
            }
            let override_attr = crypto_overrides.get(index).and_then(|value| value.as_ref());
            let mut crypto_written = false;
            for line in media.lines.iter().skip(1) {
                if line.starts_with("c=IN IP4 ") || line.starts_with("c=IN IP6 ") {
                    out.push(format!("c=IN {family} {advertise_ip}"));
                } else if line.trim().to_ascii_lowercase().starts_with("a=rtcp:") {
                    let rtcp_port = relay.port().wrapping_add(1);
                    out.push(format!("a=rtcp:{rtcp_port} IN {family} {advertise_ip}"));
                } else if line.trim().to_ascii_lowercase().starts_with("a=crypto:") {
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
            if !crypto_written {
                if let Some(attr) = override_attr {
                    out.push(attr.to_line());
                }
            }
        }
        Some(out.join("\r\n").into_bytes())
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
}
