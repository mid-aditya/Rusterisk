//! Sans-I/O SIP message model, parser and serializer for the subset needed by
//! Phase 1: `REGISTER`, `OPTIONS`, `INVITE`, `ACK`, `BYE`, `CANCEL` and their
//! responses.
//!
//! ponytail: hand-rolled minimal parser (CRLF framing, one Via/Record-Route
//! hop, no header folding), adequate for a single-domain signaling bridge.
//! Upgrade path: swap the parsing core for `rsip` when full RFC 3261 grammar
//! (compact forms, multi-homed Via stacks, multipart bodies) is required.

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
            .find(|h| h.name.eq_ignore_ascii_case(name))
            .map(|h| h.value.as_str())
    }

    pub fn header_all(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|h| h.name.eq_ignore_ascii_case(name))
            .map(|h| h.value.as_str())
            .collect()
    }

    /// Replace the first header of `name`, or append one if absent.
    pub fn set_header(&mut self, name: &str, value: &str) {
        if let Some(h) = self
            .headers
            .iter_mut()
            .find(|h| h.name.eq_ignore_ascii_case(name))
        {
            h.value = value.to_string();
        } else {
            self.headers.push(Header {
                name: name.to_string(),
                value: value.to_string(),
            });
        }
    }

    /// Append a header (keeps existing ones; used for multi-valued headers).
    pub fn add_header(&mut self, name: &str, value: &str) {
        self.headers.push(Header {
            name: name.to_string(),
            value: value.to_string(),
        });
    }

    /// Prepend a header (used for inserting a `Via`/`Record-Route` hop).
    pub fn push_header(&mut self, name: &str, value: &str) {
        self.headers.insert(
            0,
            Header {
                name: name.to_string(),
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

/// Extract a `;param=value` from a header value (e.g. the `tag` of a `From`/`To`).
pub fn parameter(value: &str, name: &str) -> Option<String> {
    value
        .split(';')
        .skip(1)
        .map(str::trim)
        .filter_map(|p| {
            let (k, v) = p.split_once('=')?;
            k.trim()
                .eq_ignore_ascii_case(name)
                .then(|| v.trim().to_string())
        })
        .next()
}

/// Extract the user part of a SIP/SIPS/TEL URI, lowercased.
pub fn uri_user(uri: &str) -> Option<String> {
    let s = uri.trim();
    let s = s.strip_prefix('<').unwrap_or(s);
    let s = s
        .strip_prefix("sip:")
        .or_else(|| s.strip_prefix("sips:"))
        .or_else(|| s.strip_prefix("tel:"))
        .unwrap_or(s);
    let s = s.split([';', '?']).next()?;
    let user = s.split('@').next()?;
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
        headers.push(Header {
            name: name.trim().to_string(),
            value: value.trim().to_string(),
        });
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
