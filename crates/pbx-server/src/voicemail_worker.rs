//! Background worker for Voicemail Pro: STT transcription, transcript
//! persistence, SMTP delivery and MWI NOTIFY on mailbox summary changes.

use std::sync::Arc;
use std::time::SystemTime;

use pbx_acd::{call_uuid, Store, TranscriptRecord};
use pbx_sip::{Outbound, SipHandler};
use pbx_voicemail::{
    send_voicemail_email, transcribe_wav, EmailTemplate, SmtpConfig, SttSettings, VoicemailEvent,
    VoicemailStore,
};
use tokio::sync::{broadcast, mpsc};
use tracing::{debug, info, warn};
use uuid::Uuid;

#[derive(Clone)]
pub struct DeliveryConfig {
    pub stt: SttSettings,
    pub smtp: SmtpConfig,
    pub template: EmailTemplate,
    pub acd_store: Option<Arc<Store>>,
}

pub struct WorkerConfig {
    pub store: Arc<VoicemailStore>,
    pub handler: Arc<SipHandler>,
    pub outbound: mpsc::UnboundedSender<Outbound>,
    pub delivery: DeliveryConfig,
}

pub fn spawn_worker(config: WorkerConfig) -> tokio::task::JoinHandle<()> {
    let mut events = config.store.subscribe();
    tokio::spawn(async move {
        loop {
            match events.recv().await {
                Ok(VoicemailEvent::MessageRecorded {
                    mailbox,
                    message_id,
                }) => {
                    let store = config.store.clone();
                    let delivery = config.delivery.clone();
                    tokio::spawn(async move {
                        process_recorded_message(&store, &delivery, &mailbox, message_id).await;
                    });
                }
                Ok(VoicemailEvent::SummaryChanged { mailbox, .. }) => {
                    for outbound in config.handler.notify_mwi(&mailbox) {
                        if config.outbound.send(outbound).is_err() {
                            break;
                        }
                    }
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    warn!(skipped, "voicemail event subscriber lagged");
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    })
}

/// Transcribe a saved voicemail, persist its transcript and email the owner.
pub async fn process_recorded_message(
    store: &VoicemailStore,
    delivery: &DeliveryConfig,
    mailbox: &str,
    message_id: Uuid,
) {
    let Ok(mut message) = store.message(mailbox, message_id) else {
        return;
    };
    let path = store.recording_path(mailbox, message_id);
    let mut transcript = message
        .transcript
        .clone()
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty());
    if transcript.is_none() && message.size_bytes > 44 {
        match transcribe_wav(&path, &delivery.stt).await {
            Ok(text) => {
                let text = text.trim().to_string();
                if let Err(error) = store.set_transcript(mailbox, message_id, &text) {
                    warn!(%message_id, %error, "failed to store voicemail transcript");
                }
                transcript = Some(text);
                debug!(%message_id, mailbox, "voicemail transcribed");
            }
            Err(error) => {
                warn!(%message_id, %error, "voicemail transcription failed");
            }
        }
    }
    if let (Some(text), Some(acd_store)) = (&transcript, &delivery.acd_store) {
        let record = TranscriptRecord {
            id: Uuid::new_v4(),
            call_id: call_uuid(&message_id.to_string()),
            session_id: Some(format!("voicemail:{mailbox}")),
            source: "voicemail".to_string(),
            source_path: Some(path.display().to_string()),
            text: text.clone(),
            is_final: true,
            confidence: 0.95,
            created_at: SystemTime::now(),
        };
        if let Err(error) = acd_store.save_transcript(&record).await {
            warn!(%message_id, %error, "failed to persist voicemail transcript");
        }
    }

    let Some(entry) = store.mailbox(mailbox).ok().flatten() else {
        return;
    };
    let Some(recipient) = entry
        .email
        .as_deref()
        .map(str::trim)
        .filter(|email| !email.is_empty())
    else {
        return;
    };
    let wav = match store.recording(mailbox, message_id) {
        Ok(wav) => wav,
        Err(error) => {
            warn!(%message_id, %error, "failed to read voicemail recording for email");
            return;
        }
    };
    if let Ok(updated) = store.message(mailbox, message_id) {
        message = updated;
    }
    match send_voicemail_email(
        &delivery.smtp,
        &delivery.template,
        mailbox,
        recipient,
        &message,
        transcript.as_deref(),
        &wav,
    )
    .await
    {
        Ok(()) => {
            let _ = store.mark_email_sent(mailbox, message_id);
            info!(%message_id, mailbox, recipient, "voicemail notification email sent");
        }
        Err(error) => {
            warn!(%message_id, mailbox, recipient, %error, "voicemail notification email failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pbx_voicemail::Mailbox;
    use std::fs;
    use std::time::{SystemTime as StdSystemTime, UNIX_EPOCH};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let nanos = StdSystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "rusterisk-voicemail-worker-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    async fn mock_smtp(captured: oneshot::Sender<String>) -> u16 {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.expect("accept");
            let (read_half, mut write_half) = socket.into_split();
            let mut reader = BufReader::new(read_half);
            let _ = write_half.write_all(b"220 mock ESMTP\r\n").await;
            let mut data = String::new();
            let mut in_data = false;
            loop {
                let mut line = String::new();
                let read = match reader.read_line(&mut line).await {
                    Ok(read) => read,
                    Err(_) => break,
                };
                if read == 0 {
                    break;
                }
                if in_data {
                    if line == ".\r\n" {
                        in_data = false;
                        let _ = write_half.write_all(b"250 queued\r\n").await;
                        continue;
                    }
                    data.push_str(&line);
                    continue;
                }
                let upper = line.to_ascii_uppercase();
                if upper.starts_with("EHLO") {
                    let _ = write_half.write_all(b"250 mock\r\n").await;
                } else if upper.starts_with("MAIL FROM") || upper.starts_with("RCPT TO") {
                    let _ = write_half.write_all(b"250 ok\r\n").await;
                } else if upper.starts_with("DATA") {
                    in_data = true;
                    let _ = write_half.write_all(b"354 go\r\n").await;
                } else if upper.starts_with("QUIT") {
                    let _ = write_half.write_all(b"221 bye\r\n").await;
                    break;
                }
            }
            let _ = captured.send(data);
        });
        port
    }

    #[tokio::test]
    async fn worker_transcribes_persists_and_emails_voicemail() {
        let dir = temp_dir("process");
        let store = VoicemailStore::open(dir.join("vm")).expect("store");
        store
            .create_mailbox(Mailbox::new("1000", "Alice").with_email("alice@example.test"))
            .expect("mailbox");
        let message = store
            .save_message_from_samples("1000", "caller", Some("Caller"), &[120i16; 1600])
            .expect("message");

        let acd_store = Arc::new(
            Store::connect(&format!("sqlite://{}", dir.join("pbx.db").display()))
                .await
                .expect("sqlite"),
        );
        acd_store.migrate().await.expect("migrate");

        let (captured_tx, captured_rx) = oneshot::channel();
        let port = mock_smtp(captured_tx).await;
        let delivery = DeliveryConfig {
            stt: SttSettings::default(),
            smtp: SmtpConfig {
                host: "127.0.0.1".to_string(),
                port,
                username: None,
                password: None,
                from: "voicemail@example.test".to_string(),
                timeout_secs: 5,
                branding: None,
            },
            template: EmailTemplate::default(),
            acd_store: Some(acd_store.clone()),
        };

        process_recorded_message(&store, &delivery, "1000", message.id).await;

        let updated = store.message("1000", message.id).expect("updated");
        assert_eq!(updated.transcript.as_deref(), Some("Mock transcript"));
        assert!(updated.email_sent);

        let rows = acd_store
            .transcripts_for_call_ref(&message.id.to_string())
            .await
            .expect("transcripts");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].text, "Mock transcript");
        assert_eq!(rows[0].source, "voicemail");
        assert_eq!(rows[0].session_id.as_deref(), Some("voicemail:1000"));
        assert!(rows[0].is_final);
        assert!(rows[0]
            .source_path
            .as_deref()
            .is_some_and(|path| path.ends_with(".wav")));

        let raw = captured_rx.await.expect("captured email");
        assert!(raw.contains("Subject: New voicemail for 1000"));
        assert!(raw.contains("Content-Type: audio/wav"));
        assert!(raw.contains("Mock transcript"));
        assert!(raw.contains("alice@example.test"));

        acd_store.close().await;
        let _ = fs::remove_dir_all(dir);
    }
}
