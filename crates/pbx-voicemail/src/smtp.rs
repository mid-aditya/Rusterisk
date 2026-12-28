//! Minimal async SMTP delivery with templated voicemail email + WAV attachment.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use uuid::Uuid;

use crate::model::{Message, VoicemailError};
use crate::EmailBranding;

#[derive(Clone)]
pub struct SmtpConfig {
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub password: Option<String>,
    pub from: String,
    pub timeout_secs: u64,
    pub branding: Option<Arc<EmailBranding>>,
}

impl Default for SmtpConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: 25,
            username: None,
            password: None,
            from: "voicemail@localhost".to_string(),
            timeout_secs: 10,
            branding: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct EmailTemplate {
    pub subject: String,
    pub body: String,
}

impl Default for EmailTemplate {
    fn default() -> Self {
        Self {
            subject: "New voicemail for {mailbox} from {caller}".to_string(),
            body: "You have a new voicemail.\n\nMailbox: {mailbox}\nFrom: {caller}\nReceived: {received_at}\nDuration: {duration_ms} ms\n\nTranscript:\n{transcript}\n"
                .to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct EmailMessage {
    pub from: String,
    pub to: Vec<String>,
    pub subject: String,
    /// Raw RFC 5322/MIME message separated by CRLF.
    pub raw: Vec<u8>,
}

fn sanitize_header(value: &str) -> String {
    value
        .chars()
        .map(|ch| if ch == '\r' || ch == '\n' { ' ' } else { ch })
        .collect::<String>()
        .trim()
        .to_string()
}

fn validate_address(address: &str) -> Result<&str, VoicemailError> {
    let trimmed = address.trim();
    if trimmed.is_empty() || trimmed.contains(['\r', '\n', '<', '>']) {
        return Err(VoicemailError::Smtp(format!(
            "invalid email address: {address}"
        )));
    }
    Ok(trimmed)
}

pub fn render_template(template: &str, variables: &[(&str, &str)]) -> String {
    let mut rendered = template.to_string();
    for (key, value) in variables {
        rendered = rendered.replace(&format!("{{{key}}}"), value);
    }
    rendered
}

/// Build a multipart/mixed email carrying the transcript and WAV attachment.
pub fn build_voicemail_email(
    from: &str,
    to: &[String],
    mailbox: &str,
    message: &Message,
    transcript: Option<&str>,
    wav: &[u8],
    template: &EmailTemplate,
) -> Result<EmailMessage, VoicemailError> {
    let from = validate_address(from)?.to_string();
    let mut recipients = Vec::new();
    for recipient in to {
        recipients.push(validate_address(recipient)?.to_string());
    }
    if recipients.is_empty() {
        return Err(VoicemailError::Smtp(
            "voicemail email has no recipients".to_string(),
        ));
    }

    let (subject, body) = voicemail_text(template, mailbox, message, transcript);
    build_mime(from, recipients, subject, body, message.id, wav)
}

fn voicemail_text(
    template: &EmailTemplate,
    mailbox: &str,
    message: &Message,
    transcript: Option<&str>,
) -> (String, String) {
    let caller = match message.caller_name.as_deref() {
        Some(name) if !name.trim().is_empty() => format!("{name} <{}>", message.caller),
        _ => message.caller.clone(),
    };
    let received_at = chrono::DateTime::<chrono::Utc>::from(
        SystemTime::UNIX_EPOCH + Duration::from_secs(message.created_at),
    )
    .to_rfc2822();
    let duration = message.duration_ms.to_string();
    let transcript = transcript.unwrap_or("").trim();
    let variables = [
        ("mailbox", mailbox),
        ("caller", caller.as_str()),
        ("received_at", received_at.as_str()),
        ("duration_ms", duration.as_str()),
        ("transcript", transcript),
        ("message_id", &message.id.to_string()),
    ];
    let subject = sanitize_header(&render_template(&template.subject, &variables));
    let body = render_template(&template.body, &variables);
    (subject, body)
}

fn build_mime(
    from: String,
    recipients: Vec<String>,
    subject: String,
    body: String,
    id: Uuid,
    wav: &[u8],
) -> Result<EmailMessage, VoicemailError> {
    let boundary = format!("rusterisk-{}", Uuid::new_v4().simple());
    let filename = format!("voicemail-{id}.wav");
    let mut raw = Vec::new();
    let headers = format!(
        "From: {from}\r\nTo: {}\r\nSubject: {subject}\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"{boundary}\"\r\n\r\n",
        recipients.join(", ")
    );
    raw.extend_from_slice(headers.as_bytes());
    raw.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: 8bit\r\n\r\n{body}\r\n"
        )
        .as_bytes(),
    );
    raw.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Type: audio/wav; name=\"{filename}\"\r\nContent-Transfer-Encoding: base64\r\nContent-Disposition: attachment; filename=\"{filename}\"\r\n\r\n"
        )
        .as_bytes(),
    );
    let encoded = BASE64.encode(wav);
    for chunk in encoded.as_bytes().chunks(76) {
        raw.extend_from_slice(chunk);
        raw.extend_from_slice(b"\r\n");
    }
    raw.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());

    Ok(EmailMessage {
        from,
        to: recipients,
        subject,
        raw,
    })
}

/// Build and send a voicemail notification email with an attached WAV.
pub async fn send_voicemail_email(
    smtp: &SmtpConfig,
    template: &EmailTemplate,
    mailbox: &str,
    recipient: &str,
    message: &Message,
    transcript: Option<&str>,
    wav: &[u8],
) -> Result<(), VoicemailError> {
    let recipients = [recipient.to_owned()];
    let email = if let Some(branding) = &smtp.branding {
        let (subject, body) = voicemail_text(template, mailbox, message, transcript);
        branding.render(&recipients, subject, body, message.id, wav)?
    } else {
        build_voicemail_email(
            &smtp.from,
            &recipients,
            mailbox,
            message,
            transcript,
            wav,
            template,
        )?
    };
    send_email(smtp, &email).await
}

/// Deliver an already-rendered email through a plaintext SMTP relay
/// (supports optional AUTH PLAIN).
pub async fn send_email(smtp: &SmtpConfig, email: &EmailMessage) -> Result<(), VoicemailError> {
    let timeout = Duration::from_secs(smtp.timeout_secs.max(1));
    tokio::time::timeout(timeout, send_email_inner(smtp, email))
        .await
        .map_err(|_| VoicemailError::Smtp("smtp timeout".to_string()))?
}

async fn send_email_inner(smtp: &SmtpConfig, email: &EmailMessage) -> Result<(), VoicemailError> {
    let stream = TcpStream::connect((smtp.host.as_str(), smtp.port))
        .await
        .map_err(|error| VoicemailError::Smtp(format!("connect failed: {error}")))?;
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    expect_code(&mut reader, 220, "greeting").await?;
    command(&mut write_half, "EHLO rusterisk\r\n").await?;
    let ehlo = read_response(&mut reader).await?;
    if ehlo.0 != 250 {
        return Err(VoicemailError::Smtp(format!(
            "EHLO failed: {} {}",
            ehlo.0, ehlo.1
        )));
    }
    if let Some(username) = smtp
        .username
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let password = smtp.password.as_deref().unwrap_or("");
        let payload = BASE64.encode(format!("\0{username}\0{password}"));
        command(&mut write_half, &format!("AUTH PLAIN {payload}\r\n")).await?;
        let auth = read_response(&mut reader).await?;
        if auth.0 != 235 {
            return Err(VoicemailError::Smtp(format!(
                "AUTH failed: {} {}",
                auth.0, auth.1
            )));
        }
    }
    let from = validate_address(&email.from)?;
    command(&mut write_half, &format!("MAIL FROM:<{from}>\r\n")).await?;
    expect_code(&mut reader, 250, "MAIL FROM").await?;
    for recipient in &email.to {
        let recipient = validate_address(recipient)?;
        command(&mut write_half, &format!("RCPT TO:<{recipient}>\r\n")).await?;
        let response = read_response(&mut reader).await?;
        if response.0 != 250 && response.0 != 251 {
            return Err(VoicemailError::Smtp(format!(
                "RCPT TO failed for {recipient}: {} {}",
                response.0, response.1
            )));
        }
    }
    command(&mut write_half, "DATA\r\n").await?;
    expect_code(&mut reader, 354, "DATA").await?;
    write_half
        .write_all(&dot_stuffed(&email.raw))
        .await
        .map_err(|error| VoicemailError::Smtp(error.to_string()))?;
    write_half
        .flush()
        .await
        .map_err(|error| VoicemailError::Smtp(error.to_string()))?;
    expect_code(&mut reader, 250, "message body").await?;
    let _ = command(&mut write_half, "QUIT\r\n").await;
    let _ = read_response(&mut reader).await;
    Ok(())
}

async fn command(
    write_half: &mut tokio::net::tcp::OwnedWriteHalf,
    line: &str,
) -> Result<(), VoicemailError> {
    write_half
        .write_all(line.as_bytes())
        .await
        .map_err(|error| VoicemailError::Smtp(error.to_string()))?;
    write_half
        .flush()
        .await
        .map_err(|error| VoicemailError::Smtp(error.to_string()))
}

async fn expect_code(
    reader: &mut BufReader<tokio::net::tcp::OwnedReadHalf>,
    expected: u16,
    stage: &str,
) -> Result<(), VoicemailError> {
    let (code, text) = read_response(reader).await?;
    if code != expected {
        return Err(VoicemailError::Smtp(format!(
            "{stage} failed: {code} {text}"
        )));
    }
    Ok(())
}

async fn read_response(
    reader: &mut BufReader<tokio::net::tcp::OwnedReadHalf>,
) -> Result<(u16, String), VoicemailError> {
    let mut lines = Vec::new();
    loop {
        let mut line = String::new();
        let read = reader
            .read_line(&mut line)
            .await
            .map_err(|error| VoicemailError::Smtp(error.to_string()))?;
        if read == 0 {
            return Err(VoicemailError::Smtp("smtp connection closed".to_string()));
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        lines.push(trimmed.to_string());
        if trimmed.len() < 4 || trimmed.as_bytes()[3] != b'-' {
            break;
        }
    }
    let first = lines
        .first()
        .ok_or_else(|| VoicemailError::Smtp("empty smtp response".to_string()))?;
    let code = first
        .get(0..3)
        .and_then(|value| value.parse::<u16>().ok())
        .ok_or_else(|| VoicemailError::Smtp(format!("malformed smtp response: {first}")))?;
    Ok((code, lines.join(" | ")))
}

/// Escape lines beginning with `.` and terminate with `<CRLF>.<CRLF>`.
fn dot_stuffed(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len() + 5);
    for line in raw.split_inclusive(|&byte| byte == b'\n') {
        let line = line
            .strip_suffix(b"\r\n")
            .or_else(|| line.strip_suffix(b"\n"))
            .unwrap_or(line);
        if line.starts_with(b".") {
            out.push(b'.');
        }
        out.extend_from_slice(line);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b".\r\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::encode_wav;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;

    fn sample_message() -> Message {
        Message {
            id: Uuid::new_v4(),
            mailbox: "1000".to_string(),
            caller: "alice".to_string(),
            caller_name: Some("Alice".to_string()),
            created_at: 1_700_000_000,
            duration_ms: 1_500,
            size_bytes: 100,
            heard: false,
            saved: false,
            deleted: false,
            transcript: None,
            email_sent: false,
            forwarded_from: None,
            reply_to: None,
        }
    }

    #[test]
    fn smtp_dot_stuffing_preserves_existing_crlf_and_bytes() {
        let raw = b"Subject: test\r\n\r\n.one\r\nbody\r\n";
        assert_eq!(
            dot_stuffed(raw),
            b"Subject: test\r\n\r\n..one\r\nbody\r\n.\r\n"
        );
    }

    #[test]
    fn builds_templated_multipart_email_with_attachment() {
        let message = sample_message();
        let wav = encode_wav(&[100i16; 1600]).expect("wav");
        let email = build_voicemail_email(
            "voicemail@example.test",
            &["owner@example.test".to_string()],
            "1000",
            &message,
            Some("hello from caller"),
            &wav,
            &EmailTemplate::default(),
        )
        .expect("build email");
        assert_eq!(email.subject, "New voicemail for 1000 from Alice <alice>");
        let raw = String::from_utf8_lossy(&email.raw);
        assert!(raw.contains("multipart/mixed"));
        assert!(raw.contains("Content-Type: audio/wav"));
        assert!(raw.contains("voicemail-"));
        assert!(raw.contains("hello from caller"));
        assert!(raw.contains("BASE64") || raw.contains(&BASE64.encode(&wav)[..12]));
    }

    #[tokio::test]
    async fn sends_voicemail_email_to_smtp_relay() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (tx, rx) = oneshot::channel::<String>();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.expect("accept");
            let (read_half, mut write_half) = socket.into_split();
            let mut reader = BufReader::new(read_half);
            write_half
                .write_all(b"220 mock ESMTP\r\n")
                .await
                .expect("greet");
            let mut data = String::new();
            let mut in_data = false;
            let mut auth_seen = false;
            loop {
                let mut line = String::new();
                let read = reader.read_line(&mut line).await.expect("read line");
                if read == 0 {
                    break;
                }
                if in_data {
                    if line == ".\r\n" {
                        in_data = false;
                        write_half
                            .write_all(b"250 queued\r\n")
                            .await
                            .expect("queued");
                        continue;
                    }
                    data.push_str(&line);
                    continue;
                }
                let upper = line.to_ascii_uppercase();
                if upper.starts_with("EHLO") {
                    write_half
                        .write_all(b"250-mock\r\n250 AUTH PLAIN\r\n")
                        .await
                        .expect("ehlo");
                } else if upper.starts_with("AUTH PLAIN") {
                    auth_seen = true;
                    write_half.write_all(b"235 ok\r\n").await.expect("auth");
                } else if upper.starts_with("MAIL FROM") {
                    write_half.write_all(b"250 ok\r\n").await.expect("mail");
                } else if upper.starts_with("RCPT TO") {
                    write_half.write_all(b"250 ok\r\n").await.expect("rcpt");
                } else if upper.starts_with("DATA") {
                    in_data = true;
                    write_half.write_all(b"354 go\r\n").await.expect("data");
                } else if upper.starts_with("QUIT") {
                    write_half.write_all(b"221 bye\r\n").await.expect("quit");
                    break;
                }
            }
            let _ = tx.send(format!("auth={auth_seen}\n{data}"));
        });

        let smtp = SmtpConfig {
            host: "127.0.0.1".to_string(),
            port: addr.port(),
            username: Some("user".to_string()),
            password: Some("secret".to_string()),
            from: "voicemail@example.test".to_string(),
            timeout_secs: 5,
            branding: None,
        };
        let message = sample_message();
        let wav = encode_wav(&[100i16; 1600]).expect("wav");
        send_voicemail_email(
            &smtp,
            &EmailTemplate::default(),
            "1000",
            "owner@example.test",
            &message,
            Some("hello from caller"),
            &wav,
        )
        .await
        .expect("send email");
        let captured = rx.await.expect("captured");
        server.await.expect("server");
        assert!(captured.starts_with("auth=true\n"));
        assert!(captured.contains("Subject: New voicemail for 1000"));
        assert!(captured.contains("Content-Type: audio/wav"));
        assert!(captured.contains("hello from caller"));
        assert!(captured.contains(&BASE64.encode(&wav)[..12]));
    }
}
