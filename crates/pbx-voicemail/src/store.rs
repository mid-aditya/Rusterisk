//! Filesystem-backed voicemail store: mailbox index, WAV recordings and operations.

use std::collections::HashMap;
use std::fs;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::model::{Mailbox, Message, MwiSummary, VoicemailError, DEFAULT_SAMPLE_RATE};
use crate::mwi::summarize;

const INDEX_FILE: &str = "voicemail.json";

/// Events broadcast after voicemail mutations. The server worker listens for
/// `MessageRecorded` (transcription + email) and `SummaryChanged` (MWI NOTIFY).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VoicemailEvent {
    MessageRecorded { mailbox: String, message_id: Uuid },
    SummaryChanged { mailbox: String, mwi_sent: bool },
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct StoreState {
    #[serde(default)]
    mailboxes: HashMap<String, Mailbox>,
    #[serde(default)]
    messages: Vec<Message>,
}

/// Thread-safe voicemail store persisted as JSON plus per-message WAV files.
pub struct VoicemailStore {
    root: PathBuf,
    state: Mutex<StoreState>,
    events: broadcast::Sender<VoicemailEvent>,
}

impl VoicemailStore {
    pub fn open(root: impl Into<PathBuf>) -> Result<Self, VoicemailError> {
        let root = root.into();
        fs::create_dir_all(&root)?;
        let index_path = root.join(INDEX_FILE);
        let state = match fs::read(&index_path) {
            Ok(bytes) => {
                let state: StoreState = serde_json::from_slice(&bytes)?;
                validate_state(&state)?;
                state
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => StoreState::default(),
            Err(error) => return Err(error.into()),
        };
        let (events, _) = broadcast::channel(256);
        Ok(Self {
            root,
            state: Mutex::new(state),
            events,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn subscribe(&self) -> broadcast::Receiver<VoicemailEvent> {
        self.events.subscribe()
    }

    pub fn create_mailbox(&self, mailbox: Mailbox) -> Result<Mailbox, VoicemailError> {
        validate_mailbox_id(&mailbox.id)?;
        let mut state = self.lock()?;
        if state.mailboxes.contains_key(&mailbox.id) {
            return Err(VoicemailError::InvalidInput(format!(
                "mailbox already exists: {}",
                mailbox.id
            )));
        }
        let mailbox = normalize_mailbox(mailbox);
        state.mailboxes.insert(mailbox.id.clone(), mailbox.clone());
        self.persist(&state)?;
        Ok(mailbox)
    }

    /// Ensure a mailbox exists, creating a basic entry when absent.
    pub fn ensure_mailbox(&self, id: &str, name: Option<&str>) -> Result<Mailbox, VoicemailError> {
        validate_mailbox_id(id)?;
        let mut state = self.lock()?;
        if let Some(existing) = state.mailboxes.get(id) {
            return Ok(existing.clone());
        }
        let mut mailbox = Mailbox::new(id, name.unwrap_or(id));
        mailbox.created_at = unix_now();
        state.mailboxes.insert(id.to_string(), mailbox.clone());
        self.persist(&state)?;
        Ok(mailbox)
    }

    /// Create or update mailbox metadata, preserving an existing greeting.
    pub fn upsert_mailbox(&self, mailbox: Mailbox) -> Result<Mailbox, VoicemailError> {
        validate_mailbox_id(&mailbox.id)?;
        let mut state = self.lock()?;
        let mut mailbox = normalize_mailbox(mailbox);
        if let Some(existing) = state.mailboxes.get(&mailbox.id) {
            mailbox.greeting = existing.greeting.clone();
            mailbox.created_at = existing.created_at;
        }
        state.mailboxes.insert(mailbox.id.clone(), mailbox.clone());
        self.persist(&state)?;
        Ok(mailbox)
    }

    pub fn mailbox(&self, id: &str) -> Result<Option<Mailbox>, VoicemailError> {
        let state = self.lock()?;
        Ok(state.mailboxes.get(id).cloned())
    }

    pub fn list_mailboxes(&self) -> Result<Vec<Mailbox>, VoicemailError> {
        let state = self.lock()?;
        let mut mailboxes: Vec<Mailbox> = state.mailboxes.values().cloned().collect();
        mailboxes.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(mailboxes)
    }

    /// Store or clear a custom greeting WAV for a mailbox.
    pub fn set_greeting(
        &self,
        mailbox: &str,
        wav: Option<&[u8]>,
    ) -> Result<Mailbox, VoicemailError> {
        validate_mailbox_id(mailbox)?;
        let mut state = self.lock()?;
        let Some(existing) = state.mailboxes.get(mailbox).cloned() else {
            return Err(VoicemailError::NotFound(format!("mailbox {mailbox}")));
        };
        let mut updated = existing;
        match wav {
            Some(bytes) => {
                validate_wav(bytes)?;
                let relative = format!("greetings/{mailbox}.wav");
                let path = self.root.join(&relative);
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(&path, bytes)?;
                updated.greeting = Some(relative);
            }
            None => {
                if let Some(relative) = updated.greeting.take() {
                    let path = self.root.join(relative);
                    match fs::remove_file(path) {
                        Ok(()) => {}
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => return Err(error.into()),
                    }
                }
            }
        }
        state.mailboxes.insert(mailbox.to_string(), updated.clone());
        self.persist(&state)?;
        Ok(updated)
    }

    pub fn greeting_wav(&self, mailbox: &str) -> Result<Option<Vec<u8>>, VoicemailError> {
        let state = self.lock()?;
        let Some(relative) = state
            .mailboxes
            .get(mailbox)
            .and_then(|entry| entry.greeting.as_deref())
        else {
            return Ok(None);
        };
        match fs::read(self.root.join(relative)) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Save a new voicemail from decoded 8 kHz mono PCM samples.
    pub fn save_message_from_samples(
        &self,
        mailbox: &str,
        caller: &str,
        caller_name: Option<&str>,
        samples: &[i16],
    ) -> Result<Message, VoicemailError> {
        validate_mailbox_id(mailbox)?;
        let wav = encode_wav(samples)?;
        let id = Uuid::new_v4();
        let duration_ms = samples.len() as u64 * 1_000 / u64::from(DEFAULT_SAMPLE_RATE);
        self.insert_message(
            Message {
                id,
                mailbox: mailbox.to_string(),
                caller: normalize_caller(caller),
                caller_name: caller_name
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .map(str::to_string),
                created_at: unix_now(),
                duration_ms,
                size_bytes: wav.len() as u64,
                heard: false,
                saved: false,
                deleted: false,
                transcript: None,
                email_sent: false,
                forwarded_from: None,
                reply_to: None,
            },
            &wav,
        )
    }

    /// Save a new voicemail from an existing WAV file.
    pub fn save_message_from_wav(
        &self,
        mailbox: &str,
        caller: &str,
        caller_name: Option<&str>,
        wav: &[u8],
    ) -> Result<Message, VoicemailError> {
        validate_mailbox_id(mailbox)?;
        let duration_ms = wav_duration_ms(wav)?;
        let id = Uuid::new_v4();
        self.insert_message(
            Message {
                id,
                mailbox: mailbox.to_string(),
                caller: normalize_caller(caller),
                caller_name: caller_name
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .map(str::to_string),
                created_at: unix_now(),
                duration_ms,
                size_bytes: wav.len() as u64,
                heard: false,
                saved: false,
                deleted: false,
                transcript: None,
                email_sent: false,
                forwarded_from: None,
                reply_to: None,
            },
            wav,
        )
    }

    /// Record a reply for a received message. The reply is stored in `target`
    /// (defaulting to the source mailbox) and linked through `reply_to`.
    pub fn reply(
        &self,
        mailbox: &str,
        message_id: Uuid,
        target: Option<&str>,
        wav: Option<&[u8]>,
        text: Option<&str>,
    ) -> Result<Message, VoicemailError> {
        let original = self.message(mailbox, message_id)?;
        let target = target.unwrap_or(mailbox);
        validate_mailbox_id(target)?;
        let wav = match wav {
            Some(bytes) => {
                validate_wav(bytes)?;
                bytes.to_vec()
            }
            None => encode_wav(&[])?,
        };
        let duration_ms = wav_duration_ms(&wav)?;
        let id = Uuid::new_v4();
        let message = Message {
            id,
            mailbox: target.to_string(),
            caller: mailbox.to_string(),
            caller_name: self
                .mailbox(mailbox)?
                .map(|entry| entry.name)
                .or_else(|| Some(mailbox.to_string())),
            created_at: unix_now(),
            duration_ms,
            size_bytes: wav.len() as u64,
            heard: false,
            saved: true,
            deleted: false,
            transcript: text
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_string),
            email_sent: false,
            forwarded_from: None,
            reply_to: Some(original.id),
        };
        self.insert_message(message, &wav)
    }

    /// Copy a message into another mailbox.
    pub fn forward(
        &self,
        mailbox: &str,
        message_id: Uuid,
        target: &str,
    ) -> Result<Message, VoicemailError> {
        validate_mailbox_id(target)?;
        let original = self.message(mailbox, message_id)?;
        let wav = self.recording(mailbox, message_id)?;
        let id = Uuid::new_v4();
        let message = Message {
            id,
            mailbox: target.to_string(),
            caller: original.caller.clone(),
            caller_name: original.caller_name.clone(),
            created_at: unix_now(),
            duration_ms: original.duration_ms,
            size_bytes: wav.len() as u64,
            heard: false,
            saved: false,
            deleted: false,
            transcript: original.transcript.clone(),
            email_sent: false,
            forwarded_from: Some(original.id),
            reply_to: None,
        };
        self.insert_message(message, &wav)
    }

    pub fn messages(
        &self,
        mailbox: &str,
        include_deleted: bool,
    ) -> Result<Vec<Message>, VoicemailError> {
        validate_mailbox_id(mailbox)?;
        let state = self.lock()?;
        if !state.mailboxes.contains_key(mailbox) {
            return Err(VoicemailError::NotFound(format!("mailbox {mailbox}")));
        }
        let mut messages: Vec<Message> = state
            .messages
            .iter()
            .filter(|message| message.mailbox == mailbox && (include_deleted || !message.deleted))
            .cloned()
            .collect();
        messages.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| b.id.cmp(&a.id))
        });
        Ok(messages)
    }

    pub fn message(&self, mailbox: &str, id: Uuid) -> Result<Message, VoicemailError> {
        validate_mailbox_id(mailbox)?;
        let state = self.lock()?;
        state
            .messages
            .iter()
            .find(|message| message.mailbox == mailbox && message.id == id)
            .cloned()
            .ok_or_else(|| VoicemailError::NotFound(format!("message {id}")))
    }

    /// Play a message: marks it heard and returns the metadata plus WAV bytes.
    pub fn play(&self, mailbox: &str, id: Uuid) -> Result<(Message, Vec<u8>), VoicemailError> {
        let updated = self.mutate(mailbox, id, true, |message| {
            message.heard = true;
        })?;
        let wav = self.recording(mailbox, id)?;
        Ok((updated, wav))
    }

    /// Save a message (moves it out of the "new" MWI bucket).
    pub fn save_message(&self, mailbox: &str, id: Uuid) -> Result<Message, VoicemailError> {
        self.mutate(mailbox, id, true, |message| {
            message.saved = true;
        })
    }

    /// Soft-delete a message by default; `permanent` removes metadata + WAV.
    pub fn delete_message(
        &self,
        mailbox: &str,
        id: Uuid,
        permanent: bool,
    ) -> Result<Message, VoicemailError> {
        let updated = if permanent {
            validate_mailbox_id(mailbox)?;
            let mut state = self.lock()?;
            let Some(index) = state
                .messages
                .iter()
                .position(|message| message.mailbox == mailbox && message.id == id)
            else {
                return Err(VoicemailError::NotFound(format!("message {id}")));
            };
            let mut removed = state.messages.remove(index);
            removed.deleted = true;
            self.persist(&state)?;
            drop(state);
            let path = self.recording_path(mailbox, id);
            match fs::remove_file(path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            let _ = self.events.send(VoicemailEvent::SummaryChanged {
                mailbox: mailbox.to_string(),
                mwi_sent: false,
            });
            removed
        } else {
            self.mutate(mailbox, id, true, |message| {
                message.deleted = true;
            })?
        };
        Ok(updated)
    }

    /// Read the WAV recording bytes for a message.
    pub fn recording(&self, mailbox: &str, id: Uuid) -> Result<Vec<u8>, VoicemailError> {
        validate_mailbox_id(mailbox)?;
        let message = self.message(mailbox, id)?;
        if message.mailbox != mailbox {
            return Err(VoicemailError::NotFound(format!("message {id}")));
        }
        fs::read(self.recording_path(mailbox, id)).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                VoicemailError::NotFound(format!("recording {id}"))
            } else {
                error.into()
            }
        })
    }

    pub fn recording_path(&self, mailbox: &str, id: Uuid) -> PathBuf {
        self.root.join(mailbox).join(format!("{id}.wav"))
    }

    pub fn set_transcript(
        &self,
        mailbox: &str,
        id: Uuid,
        transcript: &str,
    ) -> Result<Message, VoicemailError> {
        self.mutate(mailbox, id, false, |message| {
            message.transcript = Some(transcript.to_string());
        })
    }

    pub fn mark_email_sent(&self, mailbox: &str, id: Uuid) -> Result<Message, VoicemailError> {
        self.mutate(mailbox, id, false, |message| {
            message.email_sent = true;
        })
    }

    pub fn mwi_summary(&self, mailbox: &str) -> Result<MwiSummary, VoicemailError> {
        validate_mailbox_id(mailbox)?;
        let state = self.lock()?;
        let messages: Vec<Message> = state
            .messages
            .iter()
            .filter(|message| message.mailbox == mailbox)
            .cloned()
            .collect();
        Ok(summarize(mailbox, &messages))
    }

    fn insert_message(&self, message: Message, wav: &[u8]) -> Result<Message, VoicemailError> {
        let mailbox_dir = self.root.join(&message.mailbox);
        fs::create_dir_all(&mailbox_dir)?;
        let path = mailbox_dir.join(format!("{}.wav", message.id));
        fs::write(&path, wav)?;
        let mut state = self.lock()?;
        state
            .mailboxes
            .entry(message.mailbox.clone())
            .or_insert_with(|| Mailbox {
                id: message.mailbox.clone(),
                name: message.mailbox.clone(),
                email: None,
                greeting: None,
                created_at: message.created_at,
            });
        state.messages.push(message.clone());
        self.persist(&state)?;
        drop(state);
        let _ = self.events.send(VoicemailEvent::MessageRecorded {
            mailbox: message.mailbox.clone(),
            message_id: message.id,
        });
        let _ = self.events.send(VoicemailEvent::SummaryChanged {
            mailbox: message.mailbox.clone(),
            mwi_sent: false,
        });
        Ok(message)
    }

    fn mutate(
        &self,
        mailbox: &str,
        id: Uuid,
        summary_changed: bool,
        change: impl FnOnce(&mut Message),
    ) -> Result<Message, VoicemailError> {
        validate_mailbox_id(mailbox)?;
        let mut state = self.lock()?;
        let Some(message) = state
            .messages
            .iter_mut()
            .find(|message| message.mailbox == mailbox && message.id == id)
        else {
            return Err(VoicemailError::NotFound(format!("message {id}")));
        };
        change(message);
        let updated = message.clone();
        self.persist(&state)?;
        drop(state);
        if summary_changed {
            let _ = self.events.send(VoicemailEvent::SummaryChanged {
                mailbox: mailbox.to_string(),
                mwi_sent: false,
            });
        }
        Ok(updated)
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, StoreState>, VoicemailError> {
        self.state
            .lock()
            .map_err(|_| VoicemailError::InvalidInput("voicemail state lock poisoned".to_string()))
    }

    fn persist(&self, state: &StoreState) -> Result<(), VoicemailError> {
        let bytes = serde_json::to_vec_pretty(state)?;
        let tmp = self.root.join(format!("{INDEX_FILE}.tmp"));
        let mut file = fs::File::create(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(tmp, self.root.join(INDEX_FILE))?;
        Ok(())
    }
}

fn validate_state(state: &StoreState) -> Result<(), VoicemailError> {
    for id in state.mailboxes.keys() {
        validate_mailbox_id(id)?;
    }
    for message in &state.messages {
        validate_mailbox_id(&message.mailbox)?;
    }
    Ok(())
}

fn normalize_mailbox(mailbox: Mailbox) -> Mailbox {
    let mut mailbox = mailbox;
    mailbox.id = mailbox.id.trim().to_string();
    mailbox.name = if mailbox.name.trim().is_empty() {
        mailbox.id.clone()
    } else {
        mailbox.name.trim().to_string()
    };
    mailbox.email = mailbox
        .email
        .map(|email| email.trim().to_string())
        .filter(|email| !email.is_empty());
    mailbox
}

fn normalize_caller(caller: &str) -> String {
    let caller = caller.trim();
    if caller.is_empty() {
        "unknown".to_string()
    } else {
        caller.to_string()
    }
}

/// Mailbox ids become directory names; reject path separators and traversal.
pub fn validate_mailbox_id(id: &str) -> Result<(), VoicemailError> {
    let trimmed = id.trim();
    let valid = !trimmed.is_empty()
        && trimmed.len() <= 64
        && trimmed
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
        && trimmed != "."
        && trimmed != ".."
        && !trimmed.contains("..");
    if valid {
        Ok(())
    } else {
        Err(VoicemailError::InvalidMailbox(format!(
            "mailbox id must be 1-64 characters of [A-Za-z0-9._-] without '..': {id}"
        )))
    }
}

fn validate_wav(bytes: &[u8]) -> Result<(), VoicemailError> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(VoicemailError::Audio(
            "recording is not a RIFF/WAVE file".to_string(),
        ));
    }
    Ok(())
}

fn wav_duration_ms(wav: &[u8]) -> Result<u64, VoicemailError> {
    validate_wav(wav)?;
    let reader = hound::WavReader::new(Cursor::new(wav))
        .map_err(|error| VoicemailError::Audio(error.to_string()))?;
    let spec = reader.spec();
    let channels = u64::from(spec.channels.max(1));
    let rate = u64::from(spec.sample_rate.max(1));
    let samples = u64::from(reader.len());
    Ok(samples / channels * 1_000 / rate)
}

/// Encode 8 kHz mono 16-bit PCM samples as WAV bytes.
pub fn encode_wav(samples: &[i16]) -> Result<Vec<u8>, VoicemailError> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: DEFAULT_SAMPLE_RATE,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut writer = hound::WavWriter::new(&mut cursor, spec)
            .map_err(|error| VoicemailError::Audio(error.to_string()))?;
        for sample in samples {
            writer
                .write_sample(*sample)
                .map_err(|error| VoicemailError::Audio(error.to_string()))?;
        }
        writer
            .finalize()
            .map_err(|error| VoicemailError::Audio(error.to_string()))?;
    }
    Ok(cursor.into_inner())
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "rusterisk-voicemail-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn stores_messages_operations_and_persists() {
        let dir = temp_dir("store");
        let store = VoicemailStore::open(&dir).expect("open store");
        let mut events = store.subscribe();
        let mailbox = store
            .create_mailbox(Mailbox::new("1000", "Alice").with_email("alice@example.test"))
            .expect("mailbox");
        assert_eq!(mailbox.email.as_deref(), Some("alice@example.test"));

        let message = store
            .save_message_from_samples("1000", "alice", Some("Alice"), &[100i16; 800])
            .expect("save message");
        assert_eq!(message.duration_ms, 100);
        assert!(message.is_new());
        assert!(matches!(
            events.try_recv().expect("recorded event"),
            VoicemailEvent::MessageRecorded { .. }
        ));

        let summary = store.mwi_summary("1000").expect("summary");
        assert_eq!(summary.new_messages, 1);
        assert!(summary.waiting);

        let (played, wav) = store.play("1000", message.id).expect("play");
        assert!(played.heard);
        assert!(wav.starts_with(b"RIFF"));
        assert_eq!(store.mwi_summary("1000").expect("summary").new_messages, 0);

        let saved = store.save_message("1000", message.id).expect("save");
        assert!(saved.saved);
        let deleted = store
            .delete_message("1000", message.id, false)
            .expect("delete");
        assert!(deleted.deleted);
        assert!(store.messages("1000", false).expect("list").is_empty());
        assert_eq!(store.messages("1000", true).expect("list all").len(), 1);

        // Persistence across reopen.
        let reopened = VoicemailStore::open(&dir).expect("reopen");
        let rows = reopened.messages("1000", true).expect("messages");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, message.id);
        assert_eq!(
            reopened
                .mailbox("1000")
                .expect("mailbox")
                .expect("exists")
                .name,
            "Alice"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn forward_reply_greeting_and_validation() {
        let dir = temp_dir("ops");
        let store = VoicemailStore::open(&dir).expect("open");
        store.ensure_mailbox("1000", None).expect("ensure 1000");
        store
            .create_mailbox(Mailbox::new("2000", "Bob"))
            .expect("create 2000");
        let message = store
            .save_message_from_samples("1000", "alice", None, &[10i16; 1600])
            .expect("save");

        let forwarded = store.forward("1000", message.id, "2000").expect("forward");
        assert_eq!(forwarded.mailbox, "2000");
        assert_eq!(forwarded.forwarded_from, Some(message.id));
        assert_eq!(
            store.messages("2000", false).expect("bob messages").len(),
            1
        );

        let reply = store
            .reply(
                "1000",
                message.id,
                None,
                Some(&encode_wav(&[5i16; 800]).expect("wav")),
                Some("call me back"),
            )
            .expect("reply");
        assert_eq!(reply.reply_to, Some(message.id));
        assert_eq!(reply.transcript.as_deref(), Some("call me back"));

        let greeting = encode_wav(&[7i16; 160]).expect("greeting wav");
        let updated = store
            .set_greeting("1000", Some(&greeting))
            .expect("greeting");
        assert_eq!(updated.greeting.as_deref(), Some("greetings/1000.wav"));
        assert_eq!(
            store.greeting_wav("1000").expect("greeting read"),
            Some(greeting)
        );

        assert!(matches!(
            store.create_mailbox(Mailbox::new("../escape", "bad")),
            Err(VoicemailError::InvalidMailbox(_))
        ));
        assert!(matches!(
            store.save_message_from_wav("1000", "alice", None, b"nope"),
            Err(VoicemailError::Audio(_))
        ));
        assert!(matches!(
            store.message("1000", Uuid::new_v4()),
            Err(VoicemailError::NotFound(_))
        ));

        let removed = store
            .delete_message("1000", message.id, true)
            .expect("permanent delete");
        assert!(removed.deleted);
        assert!(!store.recording_path("1000", message.id).exists());
        let _ = fs::remove_dir_all(dir);
    }
}
