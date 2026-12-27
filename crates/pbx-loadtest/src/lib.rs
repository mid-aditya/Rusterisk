//! Reproducible in-process SIP load generator for R-801.
//!
//! Each concurrent call drives the real `SipHandler` through INVITE (optional
//! SDP offer), 200 OK from the callee (optional SDP answer → RTP relay bind),
//! ACK, and BYE. It measures setup latency (start of INVITE to forwarded 200
//! OK at the caller), full call latency (through BYE), and throughput per level.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use pbx_core::model::{ContactBinding, Transport};
use pbx_core::registry::Registry;
use pbx_sip::message::{new_branch, parse_message, Method};
use pbx_sip::{Outbound, SipHandler, SipMessage};
use serde::Serialize;

const CALLEE_PEER_PORT: u16 = 6000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Media,
    Signaling,
}

impl Mode {
    pub fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "media" => Some(Mode::Media),
            "signaling" | "signal" => Some(Mode::Signaling),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Media => "media",
            Mode::Signaling => "signaling",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct LatencyStatsMs {
    pub p50: f64,
    pub p95: f64,
    pub p99: f64,
    pub max: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct LevelReport {
    pub calls: usize,
    pub succeeded: usize,
    pub failed: usize,
    pub concurrency: usize,
    pub wall_ms: f64,
    pub setup_ms: LatencyStatsMs,
    pub total_ms: LatencyStatsMs,
    pub call_throughput_calls_per_sec: f64,
    pub error_samples: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LoadReport {
    pub generated_at_unix: u64,
    pub mode: Mode,
    pub levels: Vec<LevelReport>,
}

pub fn generated_at_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

pub async fn run_load(levels: &[usize], mode: Mode) -> LoadReport {
    let mut reports = Vec::with_capacity(levels.len());
    for &calls in levels {
        reports.push(run_level(calls, mode).await);
    }
    LoadReport {
        generated_at_unix: generated_at_unix(),
        mode,
        levels: reports,
    }
}

pub async fn run_level(calls: usize, mode: Mode) -> LevelReport {
    let (registry, _events) = Registry::new();
    registry
        .register(ContactBinding {
            aor: "bob".to_string(),
            contact: format!("<sip:bob@127.0.0.1:{CALLEE_PEER_PORT}>"),
            transport: Transport::Udp,
            source: loopback(CALLEE_PEER_PORT),
            expires: 300,
            registered_at: SystemTime::now(),
        })
        .expect("register bob");
    let handler = Arc::new(SipHandler::new(
        registry,
        loopback(5060),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
    ));

    let level_start = Instant::now();
    let mut handles = Vec::with_capacity(calls);
    for index in 0..calls {
        let handler = handler.clone();
        handles.push(tokio::spawn(
            async move { run_call(handler, index, mode).await },
        ));
    }

    let mut setup_ms = Vec::with_capacity(calls);
    let mut total_ms = Vec::with_capacity(calls);
    let mut failed = 0usize;
    let mut error_samples = Vec::new();
    for handle in handles {
        match handle.await {
            Ok(Ok((setup, total))) => {
                setup_ms.push(setup.as_secs_f64() * 1000.0);
                total_ms.push(total.as_secs_f64() * 1000.0);
            }
            Ok(Err(error)) => {
                failed += 1;
                if error_samples.len() < 5 {
                    error_samples.push(error);
                }
            }
            Err(error) => {
                failed += 1;
                if error_samples.len() < 5 {
                    error_samples.push(format!("task join error: {error}"));
                }
            }
        }
    }
    let wall_secs = level_start.elapsed().as_secs_f64().max(f64::EPSILON);
    let succeeded = setup_ms.len();
    setup_ms.sort_by(|a, b| a.total_cmp(b));
    total_ms.sort_by(|a, b| a.total_cmp(b));
    let setup_stats = latency_stats(&setup_ms);
    let total_stats = latency_stats(&total_ms);
    // Let aborted relay tasks release sockets before the next level runs.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    LevelReport {
        calls,
        succeeded,
        failed,
        concurrency: calls,
        wall_ms: wall_secs * 1000.0,
        setup_ms: setup_stats,
        total_ms: total_stats,
        call_throughput_calls_per_sec: succeeded as f64 / wall_secs,
        error_samples,
    }
}

async fn run_call(
    handler: Arc<SipHandler>,
    index: usize,
    mode: Mode,
) -> Result<(std::time::Duration, std::time::Duration), String> {
    let started = Instant::now();
    let caller_peer = loopback(20_000 + (index % 30_000) as u16);
    let callee_peer = loopback(CALLEE_PEER_PORT);
    let call_id = format!("load-{index}-{caller_peer}");
    let caller_tag = format!("caller-{index}");
    let caller_audio_port = 30_000 + (index % 20_000) as u16;
    let callee_audio_port = 35_000;

    let offer = match mode {
        Mode::Media => Some(sdp(caller_audio_port)),
        Mode::Signaling => None,
    };
    let invite = invite_bytes(caller_peer, "bob", &call_id, &caller_tag, offer.as_deref());
    let out = parse_outbound(&handler.handle_with_media(&invite, caller_peer).await);
    let forwarded = out
        .iter()
        .find(|(addr, msg)| *addr == callee_peer && msg.method() == Some(&Method::Invite))
        .map(|(_, msg)| msg.clone())
        .ok_or_else(|| "INVITE was not forwarded to callee".to_string())?;

    let answer = match mode {
        Mode::Media => Some(sdp(callee_audio_port)),
        Mode::Signaling => None,
    };
    let ok_to_callee = response_from_request(200, "OK", &forwarded, "callee-ok", answer.as_deref());
    let out = parse_outbound(&handler.handle_with_media(&ok_to_callee, callee_peer).await);
    let ok_to_caller = out
        .iter()
        .find(|(addr, msg)| *addr == caller_peer && msg.status_code() == Some(200))
        .map(|(_, msg)| msg.clone())
        .ok_or_else(|| "200 OK was not forwarded to caller".to_string())?;
    let setup = started.elapsed();

    let to_header = ok_to_caller
        .header("To")
        .ok_or_else(|| "200 OK missing To header".to_string())?
        .to_string();
    let ack = in_dialog_request(
        Method::Ack,
        caller_peer,
        &call_id,
        &caller_tag,
        &to_header,
        1,
    );
    let ack_out = parse_outbound(&handler.handle(&ack, caller_peer));
    if !ack_out
        .iter()
        .any(|(addr, msg)| *addr == callee_peer && msg.method() == Some(&Method::Ack))
    {
        return Err("ACK was not forwarded to callee".to_string());
    }

    let bye = in_dialog_request(
        Method::Bye,
        caller_peer,
        &call_id,
        &caller_tag,
        &to_header,
        2,
    );
    let bye_out = parse_outbound(&handler.handle(&bye, caller_peer));
    if !bye_out
        .iter()
        .any(|(addr, msg)| *addr == caller_peer && msg.status_code() == Some(200))
    {
        return Err("BYE was not answered with 200 OK".to_string());
    }
    if !bye_out
        .iter()
        .any(|(addr, msg)| *addr == callee_peer && msg.method() == Some(&Method::Bye))
    {
        return Err("BYE was not forwarded to callee".to_string());
    }
    Ok((setup, started.elapsed()))
}

fn loopback(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

fn sdp(audio_port: u16) -> String {
    format!(
        "v=0\r\n\
         o=- 1 1 IN IP4 127.0.0.1\r\n\
         s=-\r\n\
         c=IN IP4 127.0.0.1\r\n\
         t=0 0\r\n\
         m=audio {audio_port} RTP/AVP 0\r\n"
    )
}

fn invite_bytes(
    caller: SocketAddr,
    target: &str,
    call_id: &str,
    caller_tag: &str,
    body: Option<&str>,
) -> Vec<u8> {
    let sdp = body.unwrap_or("");
    format!(
        "INVITE sip:{target}@localhost SIP/2.0\r\n\
         Via: SIP/2.0/UDP {caller};branch={branch}\r\n\
         From: <sip:alice@localhost>;tag={caller_tag}\r\n\
         To: <sip:{target}@localhost>\r\n\
         Call-ID: {call_id}\r\n\
         CSeq: 1 INVITE\r\n\
         Max-Forwards: 70\r\n\
         Contact: <sip:alice@{caller}>\r\n\
         Content-Type: application/sdp\r\n\
         Content-Length: {}\r\n\r\n{sdp}",
        sdp.len(),
        branch = new_branch()
    )
    .into_bytes()
}

fn response_from_request(
    code: u16,
    reason: &str,
    request: &SipMessage,
    to_tag: &str,
    body: Option<&str>,
) -> Vec<u8> {
    let via = request.header("Via").unwrap_or("");
    let from = request.header("From").unwrap_or("");
    let call_id = request.header("Call-ID").unwrap_or("");
    let cseq = request.header("CSeq").unwrap_or("1 INVITE");
    let to_base = request.header("To").unwrap_or("");
    let to = if to_base.contains(";tag=") {
        to_base.to_string()
    } else {
        format!("{to_base};tag={to_tag}")
    };
    let body = body.unwrap_or("");
    if body.is_empty() {
        format!(
            "SIP/2.0 {code} {reason}\r\nVia: {via}\r\nFrom: {from}\r\nTo: {to}\r\nCall-ID: {call_id}\r\nCSeq: {cseq}\r\nContact: <sip:bob@127.0.0.1:{CALLEE_PEER_PORT}>\r\nContent-Length: 0\r\n\r\n"
        )
        .into_bytes()
    } else {
        format!(
            "SIP/2.0 {code} {reason}\r\nVia: {via}\r\nFrom: {from}\r\nTo: {to}\r\nCall-ID: {call_id}\r\nCSeq: {cseq}\r\nContact: <sip:bob@127.0.0.1:{CALLEE_PEER_PORT}>\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }
}

fn in_dialog_request(
    method: Method,
    caller: SocketAddr,
    call_id: &str,
    caller_tag: &str,
    to: &str,
    cseq: u32,
) -> Vec<u8> {
    format!(
        "{method} sip:bob@localhost SIP/2.0\r\n\
         Via: SIP/2.0/UDP {caller};branch={branch}\r\n\
         From: <sip:alice@localhost>;tag={caller_tag}\r\n\
         To: {to}\r\n\
         Call-ID: {call_id}\r\n\
         CSeq: {cseq} {method}\r\n\
         Max-Forwards: 70\r\n\
         Content-Length: 0\r\n\r\n",
        method = method.as_str(),
        branch = new_branch()
    )
    .into_bytes()
}

fn parse_outbound(out: &[Outbound]) -> Vec<(SocketAddr, SipMessage)> {
    out.iter()
        .filter_map(|item| {
            parse_message(&item.bytes)
                .ok()
                .map(|message| (item.addr, message))
        })
        .collect()
}

fn latency_stats(values: &[f64]) -> LatencyStatsMs {
    if values.is_empty() {
        return LatencyStatsMs {
            p50: 0.0,
            p95: 0.0,
            p99: 0.0,
            max: 0.0,
        };
    }
    LatencyStatsMs {
        p50: percentile(values, 0.50),
        p95: percentile(values, 0.95),
        p99: percentile(values, 0.99),
        max: *values.last().unwrap_or(&0.0),
    }
}

fn percentile(sorted: &[f64], fraction: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let index = ((sorted.len().saturating_sub(1)) as f64 * fraction).round() as usize;
    sorted[index.min(sorted.len() - 1)]
}

pub fn parse_levels(value: &str) -> Result<Vec<usize>, String> {
    let mut levels = Vec::new();
    for part in value.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let calls: usize = part
            .parse()
            .map_err(|_| format!("invalid call count: {part}"))?;
        if calls == 0 {
            return Err("call count must be > 0".to_string());
        }
        levels.push(calls);
    }
    if levels.is_empty() {
        return Err("at least one call count is required".to_string());
    }
    Ok(levels)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_level_lists_and_percentiles() {
        assert_eq!(
            parse_levels("100, 500,1000").expect("levels"),
            vec![100, 500, 1000]
        );
        assert!(parse_levels("").is_err());
        assert!(parse_levels("0").is_err());
        assert!(parse_levels("abc").is_err());
        assert_eq!(percentile(&[1.0, 2.0, 3.0, 4.0], 0.5), 3.0);
        assert_eq!(percentile(&[1.0, 2.0, 3.0, 4.0], 1.0), 4.0);
    }
}
