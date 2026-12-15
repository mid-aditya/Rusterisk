//! Sans-I/O SIP message model, parser and serializer for the subset needed by
//! Phase 1: `REGISTER`, `OPTIONS`, `INVITE`, `ACK`, `BYE`, `CANCEL` and their
//! responses.
//!
//! The parser normalizes RFC 3261 compact header forms, handles display names
//! and splits comma-separated multi-value `Contact` headers while preserving
//! quoted commas.

use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::error::SipError;

pub const SIP_VERSION: &str = "SIP/2.0";
pub const DEFAULT_EXPIRES: u32 = 3600;

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// A locally unique token, used for `tag` and `branch` values.
pub fn new_token(prefix: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}{nanos:x}{n:x}")
}

pub fn new_tag() -> String {
    new_token("")
}

pub fn new_branch() -> String {
    format!("z9hG4bK{}", new_token(""))
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Method {
    Register,
    Invite,
    Ack,
    Bye,
    Cancel,
    Options,
    Notify,
    Subscribe,
    Publish,
    Info,
    Refer,
    Update,
    Prack,
    Other(String),
}

impl Method {
    pub fn as_str(&self) -> &str {
        match self {
            Method::Register => "REGISTER",
            Method::Invite => "INVITE",
            Method::Ack => "ACK",
            Method::Bye => "BYE",
            Method::Cancel => "CANCEL",
            Method::Options => "OPTIONS",
            Method::Notify => "NOTIFY",
            Method::Subscribe => "SUBSCRIBE",
            Method::Publish => "PUBLISH",
            Method::Info => "INFO",
            Method::Refer => "REFER",
            Method::Update => "UPDATE",
            Method::Prack => "PRACK",
            Method::Other(s) => s.as_str(),
        }
    }
}

impl FromStr for Method {
    type Err = SipError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s.to_ascii_uppercase().as_str() {
            "REGISTER" => Method::Register,
            "INVITE" => Method::Invite,
            "ACK" => Method::Ack,
            "BYE" => Method::Bye,
            "CANCEL" => Method::Cancel,
            "OPTIONS" => Method::Options,
            "NOTIFY" => Method::Notify,
            "SUBSCRIBE" => Method::Subscribe,
            "PUBLISH" => Method::Publish,
            "INFO" => Method::Info,
            "REFER" => Method::Refer,
            "UPDATE" => Method::Update,
            "PRACK" => Method::Prack,
            other => Method::Other(other.to_string()),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub name: String,
    pub value: String,
}

/// RFC 3261 compact header names mapped to canonical long forms.
fn canonical_header_name(name: &str) -> &str {
    let trimmed = name.trim();
    if trimmed.len() != 1 {
        return trimmed;
    }
    match trimmed.as_bytes()[0].to_ascii_lowercase() {
        b'a' => "Accept-Contact",
        b'b' => "Referred-By",
        b'c' => "Content-Type",
        b'd' => "Request-Disposition",
        b'e' => "Content-Encoding",
        b'f' => "From",
        b'i' => "Call-ID",
        b'j' => "Reject-Contact",
        b'k' => "Supported",
        b'l' => "Content-Length",
        b'm' => "Contact",
        b'o' => "Event",
        b'r' => "Refer-To",
        b's' => "Subject",
        b't' => "To",
        b'u' => "Allow-Events",
        b'v' => "Via",
        b'x' => "Session-Expires",
        b'y' => "Identity",
        _ => trimmed,
    }
}

fn header_name_matches(stored: &str, query: &str) -> bool {
    canonical_header_name(stored).eq_ignore_ascii_case(canonical_header_name(query))
}

fn split_top_level_commas(value: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut in_quotes = false;
    let mut escaped = false;
    let mut angle_depth = 0usize;
    for (idx, ch) in value.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            '<' if !in_quotes => angle_depth += 1,
            '>' if !in_quotes && angle_depth > 0 => angle_depth -= 1,
            ',' if !in_quotes && angle_depth == 0 => {
                let part = value[start..idx].trim();
                if !part.is_empty() {
                    parts.push(part.to_string());
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    let tail = value[start..].trim();
    if !tail.is_empty() {
        parts.push(tail.to_string());
    }
    parts
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartLine {
    Request {
        method: Method,
        request_uri: String,
        version: String,
    },
    Status {
        version: String,
        code: u16,
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SipMessage {
    pub start: StartLine,
    pub headers: Vec<Header>,
    pub body: Vec<u8>,
}

impl SipMessage {
    pub fn new_request(method: Method, request_uri: &str) -> Self {
        Self {
            start: StartLine::Request {
                method,
                request_uri: request_uri.to_string(),
                version: SIP_VERSION.to_string(),
            },
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    pub fn new_response(code: u16, reason: &str) -> Self {
        Self {
            start: StartLine::Status {
                version: SIP_VERSION.to_string(),
                code,
                reason: reason.to_string(),
            },
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    pub fn method(&self) -> Option<&Method> {
        match &self.start {
            StartLine::Request { method, .. } => Some(method),
            _ => None,
        }
    }

    pub fn is_request(&self) -> bool {
        matches!(self.start, StartLine::Request { .. })
    }

    pub fn status_code(&self) -> Option<u16> {
        match &self.start {
            StartLine::Status { code, .. } => Some(*code),
            _ => None,
        }
    }

    pub fn request_uri(&self) -> Option<&str> {
        match &self.start {
            StartLine::Request { request_uri, .. } => Some(request_uri),
            _ => None,
        }
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|h| header_name_matches(&h.name, name))
            .map(|h| h.value.as_str())
    }

    pub fn header_all(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|h| header_name_matches(&h.name, name))
            .map(|h| h.value.as_str())
            .collect()
    }

    /// Replace the first header of `name`, or append one if absent.
    pub fn set_header(&mut self, name: &str, value: &str) {
        if let Some(h) = self
            .headers
            .iter_mut()
            .find(|h| header_name_matches(&h.name, name))
        {
            h.value = value.to_string();
        } else {
            self.headers.push(Header {
                name: canonical_header_name(name).to_string(),
                value: value.to_string(),
            });
        }
    }

    /// Append a header (keeps existing ones; used for multi-valued headers).
    pub fn add_header(&mut self, name: &str, value: &str) {
        self.headers.push(Header {
            name: canonical_header_name(name).to_string(),
            value: value.to_string(),
        });
    }

    /// Prepend a header (used for inserting a `Via`/`Record-Route` hop).
    pub fn push_header(&mut self, name: &str, value: &str) {
        self.headers.insert(
            0,
            Header {
                name: canonical_header_name(name).to_string(),
                value: value.to_string(),
            },
        );
    }

    /// Serialize to a SIP datagram, auto-filling `Content-Length`.
    pub fn into_bytes(mut self) -> Vec<u8> {
        if self.header("Content-Length").is_none() {
            let len = self.body.len();
            self.set_header("Content-Length", &len.to_string());
        }
        serialize(&self)
    }
}

/// Extract a top-level `;param=value` from a header value (ignores quotes and
/// URI parameters inside `<...>`).
pub fn parameter(value: &str, name: &str) -> Option<String> {
    let mut segments = Vec::new();
    let mut start = 0;
    let mut in_quotes = false;
    let mut escaped = false;
    let mut angle_depth = 0usize;
    for (idx, ch) in value.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            '<' if !in_quotes => angle_depth += 1,
            '>' if !in_quotes && angle_depth > 0 => angle_depth -= 1,
            ';' if !in_quotes && angle_depth == 0 => {
                segments.push(&value[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    segments.push(&value[start..]);

    segments
        .into_iter()
        .skip(1)
        .filter_map(|segment| {
            let (key, val) = segment.split_once('=')?;
            key.trim()
                .eq_ignore_ascii_case(name)
                .then(|| val.trim().to_string())
        })
        .next()
}

/// Extract the URI from a header value, handling display names like
/// `"Alice, A." <sip:alice@host>;tag=1` as well as bare URIs.
pub fn extract_uri(value: &str) -> Option<&str> {
    let trimmed = value.trim();
    if let Some(start) = trimmed.find('<') {
        let after = &trimmed[start + 1..];
        let end = after.find('>')?;
        let uri = after[..end].trim();
        return (!uri.is_empty()).then_some(uri);
    }
    let end = trimmed.find([';', '?']).unwrap_or(trimmed.len());
    let uri = trimmed[..end].trim();
    (!uri.is_empty()).then_some(uri)
}

/// Extract the user part of a SIP/SIPS/TEL URI, lowercased.
pub fn uri_user(uri: &str) -> Option<String> {
    let s = extract_uri(uri)?;
    let stripped = ["sip:", "sips:", "tel:"]
        .into_iter()
        .find_map(|scheme| {
            s.get(..scheme.len())
                .filter(|prefix| prefix.eq_ignore_ascii_case(scheme))
                .map(|_| &s[scheme.len()..])
        })
        .unwrap_or(s);
    let stripped = stripped.split([';', '?']).next()?;
    let user = stripped.split('@').next()?.trim();
    if user.is_empty() {
        None
    } else {
        Some(user.to_ascii_lowercase())
    }
}

/// The method recorded in a `CSeq: <seq> <method>` header.
pub fn cseq_method(msg: &SipMessage) -> Option<Method> {
    msg.header("CSeq")?.split_whitespace().nth(1)?.parse().ok()
}

/// Build a response that echoes the mandatory routing headers of `req`.
pub fn response_to(req: &SipMessage, code: u16, reason: &str) -> SipMessage {
    let mut resp = SipMessage::new_response(code, reason);

    for name in ["Via", "From", "Call-ID", "CSeq"] {
        for v in req.header_all(name) {
            resp.add_header(name, v);
        }
    }

    // `To` must carry a tag in responses.
    let to = req.header("To").unwrap_or("");
    let to_with_tag = if parameter(to, "tag").is_some() {
        to.to_string()
    } else {
        format!("{to};tag={}", new_tag())
    };
    resp.set_header("To", &to_with_tag);

    resp
}

fn parse_start_line(line: &str) -> Result<StartLine, SipError> {
    if line.starts_with(SIP_VERSION) {
        let mut parts = line.splitn(3, ' ');
        let version = parts.next().unwrap_or_default().to_string();
        let code = parts
            .next()
            .and_then(|c| c.parse::<u16>().ok())
            .ok_or_else(|| SipError::Malformed("invalid status code".into()))?;
        let reason = parts.next().unwrap_or_default().to_string();
        Ok(StartLine::Status {
            version,
            code,
            reason,
        })
    } else {
        let mut parts = line.splitn(3, ' ');
        let method = parts
            .next()
            .ok_or_else(|| SipError::Malformed("empty request line".into()))?
            .parse()?;
        let request_uri = parts
            .next()
            .ok_or_else(|| SipError::Malformed("missing request URI".into()))?
            .to_string();
        let version = parts.next().unwrap_or_default().to_string();
        Ok(StartLine::Request {
            method,
            request_uri,
            version,
        })
    }
}

fn find_header_separator(input: &[u8]) -> usize {
    if let Some(pos) = input.windows(4).position(|w| w == b"\r\n\r\n") {
        return pos + 4;
    }
    if let Some(pos) = input.windows(2).position(|w| w == b"\n\n") {
        return pos + 2;
    }
    input.len()
}

/// Parse a datagram into a [`SipMessage`]. Tolerates CRLF and bare LF.
pub fn parse_message(input: &[u8]) -> Result<SipMessage, SipError> {
    let sep = find_header_separator(input);
    let (head, body_after_sep) = input.split_at(sep);

    let head = std::str::from_utf8(head)
        .map_err(|_| SipError::Malformed("header section is not valid UTF-8".into()))?;

    let mut lines: Vec<&str> = head
        .split("\r\n")
        .flat_map(|l| l.split('\n'))
        .filter(|l| !l.is_empty())
        .collect();

    if lines.is_empty() {
        return Err(SipError::Malformed("empty message".into()));
    }

    let first = lines.remove(0);
    let start = parse_start_line(first)?;

    let mut headers: Vec<Header> = Vec::new();
    for line in lines {
        // Folded continuation: append to the last header. Rare in practice.
        if line.starts_with(' ') || line.starts_with('\t') {
            if let Some(last) = headers.last_mut() {
                last.value.push(' ');
                last.value.push_str(line.trim());
                continue;
            }
        }
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| SipError::Malformed(format!("malformed header line: {line:?}")))?;
        let canonical = canonical_header_name(name).to_string();
        let value = value.trim();
        if canonical.eq_ignore_ascii_case("Contact") {
            for contact in split_top_level_commas(value) {
                headers.push(Header {
                    name: canonical.clone(),
                    value: contact,
                });
            }
        } else {
            headers.push(Header {
                name: canonical,
                value: value.to_string(),
            });
        }
    }

    let content_length = headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case("Content-Length"))
        .and_then(|h| h.value.trim().parse::<usize>().ok())
        .unwrap_or(0);

    if body_after_sep.len() < content_length {
        return Err(SipError::Malformed("truncated body".into()));
    }

    let body = body_after_sep[..content_length].to_vec();

    Ok(SipMessage {
        start,
        headers,
        body,
    })
}

fn serialize(msg: &SipMessage) -> Vec<u8> {
    use std::fmt::Write;

    let mut out = String::with_capacity(512);
    match &msg.start {
        StartLine::Request {
            method,
            request_uri,
            version,
        } => {
            let _ = write!(out, "{} {} {}\r\n", method.as_str(), request_uri, version);
        }
        StartLine::Status {
            version,
            code,
            reason,
        } => {
            let _ = write!(out, "{} {} {}\r\n", version, code, reason);
        }
    }
    for h in &msg.headers {
        let _ = write!(out, "{}: {}\r\n", h.name, h.value);
    }
    out.push_str("\r\n");

    let mut buf = out.into_bytes();
    buf.extend_from_slice(&msg.body);
    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_headers_are_normalized_and_compact_content_length_parsed() {
        let raw = "INVITE sip:bob@localhost SIP/2.0\r\n\
                   v: SIP/2.0/UDP 127.0.0.1:5060;branch=z9hG4bK1\r\n\
                   f: \"Alice, A.\" <sip:Alice@localhost>;tag=t1\r\n\
                   t: <sip:bob@localhost>\r\n\
                   i: compact-call\r\n\
                   CSeq: 1 INVITE\r\n\
                   m: <sip:alice@127.0.0.1:5060>;expires=60\r\n\
                   c: application/sdp\r\n\
                   l: 5\r\n\r\nhello";
        let msg = parse_message(raw.as_bytes()).expect("parse compact headers");
        assert_eq!(msg.header("v"), msg.header("Via"));
        assert!(msg.header("Via").unwrap().contains("branch=z9hG4bK1"));
        assert_eq!(
            msg.header("From"),
            Some("\"Alice, A.\" <sip:Alice@localhost>;tag=t1")
        );
        assert_eq!(msg.header("f"), msg.header("From"));
        assert_eq!(msg.header("t"), Some("<sip:bob@localhost>"));
        assert_eq!(msg.header("Call-ID"), Some("compact-call"));
        assert_eq!(msg.header("i"), Some("compact-call"));
        assert_eq!(
            msg.header("Contact"),
            Some("<sip:alice@127.0.0.1:5060>;expires=60")
        );
        assert_eq!(msg.header("Content-Type"), Some("application/sdp"));
        assert_eq!(msg.header("l"), Some("5"));
        assert_eq!(msg.body, b"hello");
        assert!(msg.headers.iter().any(|h| h.name == "From"));
        assert!(msg.headers.iter().any(|h| h.name == "Call-ID"));
    }

    #[test]
    fn display_name_uris_and_parameters_parse_correctly() {
        assert_eq!(
            uri_user("\"Alice Smith\" <sip:Alice@Example.com>;tag=1").as_deref(),
            Some("alice")
        );
        assert_eq!(
            uri_user("Bob <sips:bob@host:5061;transport=tls>").as_deref(),
            Some("bob")
        );
        assert_eq!(uri_user("sip:carol@host").as_deref(), Some("carol"));
        assert_eq!(uri_user("tel:+62812").as_deref(), Some("+62812"));
        assert_eq!(uri_user("SIP:DAVE@host").as_deref(), Some("dave"));

        let header = "\"Smith; John\" <sip:a@host;transport=tcp>;tag=abc;expires=60";
        assert_eq!(parameter(header, "tag").as_deref(), Some("abc"));
        assert_eq!(parameter(header, "expires").as_deref(), Some("60"));
        assert_eq!(parameter(header, "transport"), None);
    }

    #[test]
    fn multi_contact_headers_and_comma_lists_are_split() {
        let raw = "REGISTER sip:server SIP/2.0\r\n\
                   v: SIP/2.0/UDP 127.0.0.1:5060;branch=z9hG4bK1\r\n\
                   f: \"Alice\" <sip:alice@server>;tag=a1\r\n\
                   t: <sip:alice@server>\r\n\
                   i: reg-1\r\n\
                   CSeq: 1 REGISTER\r\n\
                   m: <sip:alice@10.0.0.1:5060>;expires=60, \"Bob, B.\" <sip:bob@10.0.0.2:5061>;expires=120\r\n\
                   m: <sip:carol@10.0.0.3:5062>;expires=30\r\n\
                   l: 0\r\n\r\n";
        let msg = parse_message(raw.as_bytes()).expect("parse contacts");
        let contacts = msg.header_all("Contact");
        assert_eq!(contacts.len(), 3);
        assert!(contacts[0].contains("<sip:alice@10.0.0.1:5060>"));
        assert!(contacts[1].contains("\"Bob, B.\" <sip:bob@10.0.0.2:5061>"));
        assert!(contacts[2].contains("<sip:carol@10.0.0.3:5062>"));
        assert_eq!(parameter(contacts[0], "expires").as_deref(), Some("60"));
        assert_eq!(parameter(contacts[1], "expires").as_deref(), Some("120"));
        assert_eq!(parameter(contacts[2], "expires").as_deref(), Some("30"));
        assert_eq!(msg.header_all("m").len(), 3);
    }

    #[test]
    fn header_methods_accept_compact_aliases() {
        let mut msg = SipMessage::new_response(200, "OK");
        msg.set_header("m", "<sip:alice@host>");
        assert_eq!(msg.header("Contact"), Some("<sip:alice@host>"));
        assert_eq!(msg.header("m"), Some("<sip:alice@host>"));
        msg.add_header("m", "<sip:bob@host>");
        assert_eq!(msg.header_all("Contact").len(), 2);
    }
}
