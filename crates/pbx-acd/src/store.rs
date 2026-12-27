//! SQLite and PostgreSQL persistence for endpoints, CDRs, CEL events and recordings.

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use pbx_core::model::{CallState, DialogRole};
use pbx_core::{ContactBinding, Endpoint, Transport};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::postgres::{PgPool, PgPoolOptions};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};
use sqlx::Row;
use thiserror::Error;
use uuid::Uuid;

use crate::cdr::{Cdr, CelEvent};
use crate::cluster::{ClusterLocation, ClusterNode, ClusterTransfer};
use crate::field_crypto::{FieldCipher, FieldCryptoError};

/// Storage backend selected from the configured URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Sqlite,
    Postgres,
}

impl Backend {
    pub fn from_url(url: &str) -> Result<Self, StoreError> {
        let trimmed = url.trim();
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("postgres://") || lower.starts_with("postgresql://") {
            Ok(Backend::Postgres)
        } else if lower.starts_with("sqlite:")
            || lower == ":memory:"
            || lower.ends_with(".db")
            || lower.ends_with(".sqlite")
            || lower.ends_with(".sqlite3")
        {
            Ok(Backend::Sqlite)
        } else {
            Err(StoreError::UnsupportedUrl(trimmed.to_string()))
        }
    }
}

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("unsupported storage URL: {0}")]
    UnsupportedUrl(String),
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("serialization error: {0}")]
    Serialization(#[from] serde_json::Error),
    #[error("core error: {0}")]
    Core(#[from] pbx_core::CoreError),
    #[error("unsupported operation: {0}")]
    Unsupported(String),
    #[error("field crypto error: {0}")]
    Crypto(String),
}

impl From<FieldCryptoError> for StoreError {
    fn from(error: FieldCryptoError) -> Self {
        StoreError::Crypto(error.to_string())
    }
}

/// Extract the filesystem path from a SQLite storage URL. Returns `None` for
/// in-memory databases.
pub fn sqlite_file_path(url: &str) -> Option<PathBuf> {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.contains(":memory:") {
        return None;
    }
    let rest = trimmed.strip_prefix("sqlite:").unwrap_or(trimmed);
    let rest = rest.strip_prefix("//").unwrap_or(rest);
    let rest = rest.split('?').next().unwrap_or(rest);
    if rest.is_empty() {
        None
    } else {
        Some(PathBuf::from(rest))
    }
}

const SCHEMA: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS endpoints (\
        id TEXT PRIMARY KEY,\
        aors TEXT NOT NULL,\
        auths TEXT NOT NULL,\
        transport TEXT,\
        context TEXT,\
        caller_id TEXT,\
        codecs TEXT NOT NULL\
    )",
    "CREATE TABLE IF NOT EXISTS cdr (\
        id TEXT PRIMARY KEY,\
        call_id TEXT NOT NULL,\
        event_type TEXT NOT NULL,\
        timestamp BIGINT NOT NULL,\
        data TEXT NOT NULL\
    )",
    "CREATE INDEX IF NOT EXISTS idx_cdr_call_id ON cdr(call_id)",
    "CREATE TABLE IF NOT EXISTS cel (\
        id TEXT PRIMARY KEY,\
        call_id TEXT NOT NULL,\
        event_time BIGINT NOT NULL,\
        event_type TEXT NOT NULL,\
        channel TEXT NOT NULL,\
        channel_state TEXT NOT NULL,\
        data TEXT NOT NULL\
    )",
    "CREATE INDEX IF NOT EXISTS idx_cel_call_id ON cel(call_id)",
    "CREATE TABLE IF NOT EXISTS recordings (\
        id TEXT PRIMARY KEY,\
        call_id TEXT NOT NULL,\
        path TEXT NOT NULL,\
        mode TEXT NOT NULL,\
        format TEXT NOT NULL,\
        started_at BIGINT NOT NULL,\
        duration_secs BIGINT\
    )",
    "CREATE INDEX IF NOT EXISTS idx_recordings_call_id ON recordings(call_id)",
    "CREATE TABLE IF NOT EXISTS transcripts (\
        id TEXT PRIMARY KEY,\
        call_id TEXT NOT NULL,\
        session_id TEXT,\
        source TEXT NOT NULL,\
        source_path TEXT,\
        text TEXT NOT NULL,\
        is_final BOOLEAN NOT NULL,\
        confidence DOUBLE PRECISION NOT NULL,\
        created_at BIGINT NOT NULL\
    )",
    "CREATE INDEX IF NOT EXISTS idx_transcripts_call_id ON transcripts(call_id)",
    "CREATE TABLE IF NOT EXISTS registrations (\
        aor TEXT NOT NULL,\
        contact TEXT NOT NULL,\
        transport TEXT NOT NULL,\
        source TEXT NOT NULL,\
        expires BIGINT NOT NULL,\
        registered_at BIGINT NOT NULL,\
        PRIMARY KEY (aor, contact)\
    )",
    "CREATE INDEX IF NOT EXISTS idx_registrations_aor ON registrations(aor)",
    "CREATE TABLE IF NOT EXISTS cluster_nodes (\
        node_id TEXT PRIMARY KEY,\
        address TEXT NOT NULL,\
        role TEXT NOT NULL,\
        last_seen BIGINT NOT NULL\
    )",
    "CREATE TABLE IF NOT EXISTS cluster_locations (\
        kind TEXT NOT NULL,\
        key TEXT NOT NULL,\
        node_id TEXT NOT NULL,\
        detail TEXT NOT NULL,\
        updated_at BIGINT NOT NULL,\
        PRIMARY KEY (kind, key)\
    )",
    "CREATE INDEX IF NOT EXISTS idx_cluster_locations_node ON cluster_locations(node_id)",
    "CREATE TABLE IF NOT EXISTS cluster_transfers (\
        id TEXT PRIMARY KEY,\
        call_id TEXT NOT NULL,\
        from_node TEXT NOT NULL,\
        to_node TEXT NOT NULL,\
        status TEXT NOT NULL,\
        created_at BIGINT NOT NULL,\
        updated_at BIGINT NOT NULL\
    )",
    "CREATE INDEX IF NOT EXISTS idx_cluster_transfers_call ON cluster_transfers(call_id)",
    "CREATE TABLE IF NOT EXISTS cluster_leases (\
        name TEXT PRIMARY KEY,\
        holder TEXT NOT NULL,\
        expires_at BIGINT NOT NULL\
    )",
    "CREATE TABLE IF NOT EXISTS dialogs (\
        call_id TEXT NOT NULL,\
        local_tag TEXT NOT NULL,\
        remote_tag TEXT,\
        role TEXT NOT NULL,\
        state TEXT NOT NULL,\
        local_cseq BIGINT NOT NULL,\
        remote_cseq BIGINT,\
        target TEXT,\
        remote_addr TEXT NOT NULL,\
        peer_key TEXT NOT NULL,\
        route_target TEXT,\
        record_file TEXT,\
        updated_at BIGINT NOT NULL,\
        PRIMARY KEY (call_id, local_tag)\
    )",
];

/// Recording metadata stored for a call recording file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordingRecord {
    pub id: Uuid,
    pub call_id: Uuid,
    pub path: String,
    pub mode: String,
    pub format: String,
    pub started_at: SystemTime,
    pub duration_secs: Option<u64>,
}

/// Transcript row stored for a call (live STT segments or offline recording transcription).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TranscriptRecord {
    pub id: Uuid,
    pub call_id: Uuid,
    pub session_id: Option<String>,
    pub source: String,
    pub source_path: Option<String>,
    pub text: String,
    pub is_final: bool,
    pub confidence: f32,
    pub created_at: SystemTime,
}

/// Persisted SIP dialog leg snapshot for restart recovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DialogRecord {
    pub call_id: String,
    pub local_tag: String,
    pub remote_tag: Option<String>,
    pub role: DialogRole,
    pub state: CallState,
    pub local_cseq: u32,
    pub remote_cseq: Option<u32>,
    pub target: Option<String>,
    pub remote_addr: String,
    pub peer_key: String,
    pub route_target: Option<String>,
    pub record_file: Option<String>,
    pub updated_at: SystemTime,
}

/// Deterministic UUID key for a SIP Call-ID string.
pub fn call_uuid(call_id: &str) -> Uuid {
    Uuid::new_v5(&Uuid::NAMESPACE_OID, call_id.as_bytes())
}

enum StoreBackend {
    Sqlite(SqlitePool),
    Postgres(PgPool),
}

pub struct Store {
    backend: StoreBackend,
    cipher: Option<Arc<FieldCipher>>,
}

impl Store {
    pub async fn connect(url: &str) -> Result<Self, StoreError> {
        let backend = match Backend::from_url(url)? {
            Backend::Sqlite => {
                let options = SqliteConnectOptions::from_str(url)?.create_if_missing(true);
                let connections = if url.contains(":memory:") { 1 } else { 5 };
                let pool = SqlitePoolOptions::new()
                    .max_connections(connections)
                    .connect_with(options)
                    .await?;
                StoreBackend::Sqlite(pool)
            }
            Backend::Postgres => {
                let pool = PgPoolOptions::new().max_connections(5).connect(url).await?;
                StoreBackend::Postgres(pool)
            }
        };
        Ok(Self {
            backend,
            cipher: None,
        })
    }

    pub fn with_cipher(mut self, cipher: Option<Arc<FieldCipher>>) -> Self {
        self.cipher = cipher;
        self
    }

    pub fn encrypted(&self) -> bool {
        self.cipher.is_some()
    }

    fn encrypt_field(&self, field: &str, value: &str) -> Result<String, StoreError> {
        match &self.cipher {
            Some(cipher) => Ok(cipher.encrypt(field, value)?),
            None => Ok(value.to_string()),
        }
    }

    fn encrypt_opt(
        &self,
        field: &str,
        value: &Option<String>,
    ) -> Result<Option<String>, StoreError> {
        match (value, &self.cipher) {
            (Some(value), Some(cipher)) => Ok(Some(cipher.encrypt(field, value)?)),
            _ => Ok(value.clone()),
        }
    }

    fn decrypt_field(&self, field: &str, value: &str) -> Result<String, StoreError> {
        match &self.cipher {
            Some(cipher) => Ok(cipher.decrypt(field, value)?),
            None => Ok(value.to_string()),
        }
    }

    fn decrypt_opt(
        &self,
        field: &str,
        value: &Option<String>,
    ) -> Result<Option<String>, StoreError> {
        match (value, &self.cipher) {
            (Some(value), Some(cipher)) => Ok(Some(cipher.decrypt(field, value)?)),
            _ => Ok(value.clone()),
        }
    }

    fn encrypt_cdr(&self, cdr: &Cdr) -> Result<Cdr, StoreError> {
        let mut encrypted = cdr.clone();
        encrypted.from = self.encrypt_field("cdr.from", &encrypted.from)?;
        encrypted.to = self.encrypt_field("cdr.to", &encrypted.to)?;
        encrypted.from_name = self.encrypt_opt("cdr.from_name", &encrypted.from_name)?;
        encrypted.to_name = self.encrypt_opt("cdr.to_name", &encrypted.to_name)?;
        encrypted.recording_path =
            self.encrypt_opt("cdr.recording_path", &encrypted.recording_path)?;
        for value in encrypted.metadata.values_mut() {
            *value = self.encrypt_field("cdr.metadata", value)?;
        }
        Ok(encrypted)
    }

    fn decrypt_cdr(&self, cdr: &mut Cdr) -> Result<(), StoreError> {
        cdr.from = self.decrypt_field("cdr.from", &cdr.from)?;
        cdr.to = self.decrypt_field("cdr.to", &cdr.to)?;
        cdr.from_name = self.decrypt_opt("cdr.from_name", &cdr.from_name)?;
        cdr.to_name = self.decrypt_opt("cdr.to_name", &cdr.to_name)?;
        cdr.recording_path = self.decrypt_opt("cdr.recording_path", &cdr.recording_path)?;
        for value in cdr.metadata.values_mut() {
            *value = self.decrypt_field("cdr.metadata", value)?;
        }
        Ok(())
    }

    fn encrypt_cel(&self, cel: &CelEvent) -> Result<CelEvent, StoreError> {
        let mut encrypted = cel.clone();
        encrypted.channel = self.encrypt_field("cel.channel", &encrypted.channel)?;
        encrypted.application_data =
            self.encrypt_opt("cel.application_data", &encrypted.application_data)?;
        for value in encrypted.extra.values_mut() {
            *value = self.encrypt_field("cel.extra", value)?;
        }
        Ok(encrypted)
    }

    fn decrypt_cel(&self, cel: &mut CelEvent) -> Result<(), StoreError> {
        cel.channel = self.decrypt_field("cel.channel", &cel.channel)?;
        cel.application_data = self.decrypt_opt("cel.application_data", &cel.application_data)?;
        for value in cel.extra.values_mut() {
            *value = self.decrypt_field("cel.extra", value)?;
        }
        Ok(())
    }

    fn decrypt_recording(&self, recording: &mut RecordingRecord) -> Result<(), StoreError> {
        recording.path = self.decrypt_field("recording.path", &recording.path)?;
        Ok(())
    }

    fn encrypt_transcript(
        &self,
        transcript: &TranscriptRecord,
    ) -> Result<TranscriptRecord, StoreError> {
        let mut encrypted = transcript.clone();
        encrypted.text = self.encrypt_field("transcript.text", &encrypted.text)?;
        encrypted.source_path =
            self.encrypt_opt("transcript.source_path", &encrypted.source_path)?;
        Ok(encrypted)
    }

    fn decrypt_transcript(&self, transcript: &mut TranscriptRecord) -> Result<(), StoreError> {
        transcript.text = self.decrypt_field("transcript.text", &transcript.text)?;
        transcript.source_path =
            self.decrypt_opt("transcript.source_path", &transcript.source_path)?;
        Ok(())
    }

    pub async fn close(&self) {
        match &self.backend {
            StoreBackend::Sqlite(pool) => pool.close().await,
            StoreBackend::Postgres(pool) => pool.close().await,
        }
    }

    pub fn backend(&self) -> Backend {
        match &self.backend {
            StoreBackend::Sqlite(_) => Backend::Sqlite,
            StoreBackend::Postgres(_) => Backend::Postgres,
        }
    }

    pub async fn migrate(&self) -> Result<(), StoreError> {
        match &self.backend {
            StoreBackend::Sqlite(pool) => {
                for statement in SCHEMA {
                    sqlx::query(statement).execute(pool).await?;
                }
            }
            StoreBackend::Postgres(pool) => {
                for statement in SCHEMA {
                    sqlx::query(statement).execute(pool).await?;
                }
            }
        }
        Ok(())
    }

    /// Write a consistent SQLite snapshot to `path` using `VACUUM INTO`.
    pub async fn backup_sqlite_to(&self, path: &Path) -> Result<(), StoreError> {
        match &self.backend {
            StoreBackend::Sqlite(pool) => {
                let target = path.to_string_lossy().replace('\'', "''");
                sqlx::query(&format!("VACUUM INTO '{target}'"))
                    .execute(pool)
                    .await?;
                Ok(())
            }
            StoreBackend::Postgres(_) => Err(StoreError::Unsupported(
                "PostgreSQL backup requires pg_dump".to_string(),
            )),
        }
    }

    pub async fn upsert_endpoint(&self, endpoint: &Endpoint) -> Result<(), StoreError> {
        let aors = serde_json::to_string(&endpoint.aors)?;
        let auths = serde_json::to_string(&endpoint.auths)?;
        let codecs = serde_json::to_string(&endpoint.codecs)?;
        let transport = endpoint.transport.as_ref().map(enum_text).transpose()?;
        let update = "ON CONFLICT(id) DO UPDATE SET aors = excluded.aors, auths = excluded.auths, transport = excluded.transport, context = excluded.context, caller_id = excluded.caller_id, codecs = excluded.codecs";
        match &self.backend {
            StoreBackend::Sqlite(pool) => {
                sqlx::query(&format!(
                    "INSERT INTO endpoints (id, aors, auths, transport, context, caller_id, codecs) VALUES (?, ?, ?, ?, ?, ?, ?) {update}"
                ))
                .bind(&endpoint.id)
                .bind(&aors)
                .bind(&auths)
                .bind(transport.as_deref())
                .bind(endpoint.context.as_deref())
                .bind(endpoint.caller_id.as_deref())
                .bind(&codecs)
                .execute(pool)
                .await?;
            }
            StoreBackend::Postgres(pool) => {
                sqlx::query(&format!(
                    "INSERT INTO endpoints (id, aors, auths, transport, context, caller_id, codecs) VALUES ($1, $2, $3, $4, $5, $6, $7) {update}"
                ))
                .bind(&endpoint.id)
                .bind(&aors)
                .bind(&auths)
                .bind(transport.as_deref())
                .bind(endpoint.context.as_deref())
                .bind(endpoint.caller_id.as_deref())
                .bind(&codecs)
                .execute(pool)
                .await?;
            }
        }
        Ok(())
    }

    pub async fn endpoints(&self) -> Result<Vec<Endpoint>, StoreError> {
        const SELECT: &str = "SELECT id, aors, auths, transport, context, caller_id, codecs FROM endpoints ORDER BY id";
        match &self.backend {
            StoreBackend::Sqlite(pool) => {
                let rows = sqlx::query(SELECT).fetch_all(pool).await?;
                let mut endpoints = Vec::with_capacity(rows.len());
                for row in &rows {
                    endpoints.push(build_endpoint(
                        row.try_get("id")?,
                        row.try_get("aors")?,
                        row.try_get("auths")?,
                        row.try_get("transport")?,
                        row.try_get("context")?,
                        row.try_get("caller_id")?,
                        row.try_get("codecs")?,
                    )?);
                }
                Ok(endpoints)
            }
            StoreBackend::Postgres(pool) => {
                let rows = sqlx::query(SELECT).fetch_all(pool).await?;
                let mut endpoints = Vec::with_capacity(rows.len());
                for row in &rows {
                    endpoints.push(build_endpoint(
                        row.try_get("id")?,
                        row.try_get("aors")?,
                        row.try_get("auths")?,
                        row.try_get("transport")?,
                        row.try_get("context")?,
                        row.try_get("caller_id")?,
                        row.try_get("codecs")?,
                    )?);
                }
                Ok(endpoints)
            }
        }
    }

    pub async fn save_cdr(&self, cdr: &Cdr) -> Result<(), StoreError> {
        let cdr = self.encrypt_cdr(cdr)?;
        let data = serde_json::to_string(&cdr)?;
        let event_type = enum_text(&cdr.event_type)?;
        let timestamp = unix_nanos(cdr.timestamp);
        let id = cdr.id.to_string();
        let call_id = cdr.call_id.to_string();
        match &self.backend {
            StoreBackend::Sqlite(pool) => {
                sqlx::query("INSERT INTO cdr (id, call_id, event_type, timestamp, data) VALUES (?, ?, ?, ?, ?)")
                    .bind(&id)
                    .bind(&call_id)
                    .bind(&event_type)
                    .bind(timestamp)
                    .bind(&data)
                    .execute(pool)
                    .await?;
            }
            StoreBackend::Postgres(pool) => {
                sqlx::query("INSERT INTO cdr (id, call_id, event_type, timestamp, data) VALUES ($1, $2, $3, $4, $5)")
                    .bind(&id)
                    .bind(&call_id)
                    .bind(&event_type)
                    .bind(timestamp)
                    .bind(&data)
                    .execute(pool)
                    .await?;
            }
        }
        Ok(())
    }

    pub async fn cdrs_for_call(&self, call_id: &Uuid) -> Result<Vec<Cdr>, StoreError> {
        let call_id = call_id.to_string();
        match &self.backend {
            StoreBackend::Sqlite(pool) => {
                let rows =
                    sqlx::query("SELECT data FROM cdr WHERE call_id = ? ORDER BY timestamp, id")
                        .bind(&call_id)
                        .fetch_all(pool)
                        .await?;
                let mut cdrs = Vec::with_capacity(rows.len());
                for row in &rows {
                    let data: String = row.try_get("data")?;
                    let mut cdr: Cdr = serde_json::from_str(&data)?;
                    self.decrypt_cdr(&mut cdr)?;
                    cdrs.push(cdr);
                }
                Ok(cdrs)
            }
            StoreBackend::Postgres(pool) => {
                let rows =
                    sqlx::query("SELECT data FROM cdr WHERE call_id = $1 ORDER BY timestamp, id")
                        .bind(&call_id)
                        .fetch_all(pool)
                        .await?;
                let mut cdrs = Vec::with_capacity(rows.len());
                for row in &rows {
                    let data: String = row.try_get("data")?;
                    let mut cdr: Cdr = serde_json::from_str(&data)?;
                    self.decrypt_cdr(&mut cdr)?;
                    cdrs.push(cdr);
                }
                Ok(cdrs)
            }
        }
    }

    pub async fn cdrs_for_call_ref(&self, call_ref: &str) -> Result<Vec<Cdr>, StoreError> {
        self.cdrs_for_call(&call_uuid(call_ref)).await
    }

    pub async fn save_cel(&self, cel: &CelEvent) -> Result<(), StoreError> {
        let cel = self.encrypt_cel(cel)?;
        let data = serde_json::to_string(&cel)?;
        let event_type = enum_text(&cel.event_type)?;
        let channel_state = enum_text(&cel.channel_state)?;
        let event_time = unix_nanos(cel.event_time);
        let id = cel.id.to_string();
        let call_id = cel.call_id.to_string();
        match &self.backend {
            StoreBackend::Sqlite(pool) => {
                sqlx::query(
                    "INSERT INTO cel (id, call_id, event_time, event_type, channel, channel_state, data) VALUES (?, ?, ?, ?, ?, ?, ?)",
                )
                .bind(&id)
                .bind(&call_id)
                .bind(event_time)
                .bind(&event_type)
                .bind(&cel.channel)
                .bind(&channel_state)
                .bind(&data)
                .execute(pool)
                .await?;
            }
            StoreBackend::Postgres(pool) => {
                sqlx::query(
                    "INSERT INTO cel (id, call_id, event_time, event_type, channel, channel_state, data) VALUES ($1, $2, $3, $4, $5, $6, $7)",
                )
                .bind(&id)
                .bind(&call_id)
                .bind(event_time)
                .bind(&event_type)
                .bind(&cel.channel)
                .bind(&channel_state)
                .bind(&data)
                .execute(pool)
                .await?;
            }
        }
        Ok(())
    }

    pub async fn cel_for_call(&self, call_id: &Uuid) -> Result<Vec<CelEvent>, StoreError> {
        let call_id = call_id.to_string();
        match &self.backend {
            StoreBackend::Sqlite(pool) => {
                let rows =
                    sqlx::query("SELECT data FROM cel WHERE call_id = ? ORDER BY event_time, id")
                        .bind(&call_id)
                        .fetch_all(pool)
                        .await?;
                let mut events = Vec::with_capacity(rows.len());
                for row in &rows {
                    let data: String = row.try_get("data")?;
                    let mut event: CelEvent = serde_json::from_str(&data)?;
                    self.decrypt_cel(&mut event)?;
                    events.push(event);
                }
                Ok(events)
            }
            StoreBackend::Postgres(pool) => {
                let rows =
                    sqlx::query("SELECT data FROM cel WHERE call_id = $1 ORDER BY event_time, id")
                        .bind(&call_id)
                        .fetch_all(pool)
                        .await?;
                let mut events = Vec::with_capacity(rows.len());
                for row in &rows {
                    let data: String = row.try_get("data")?;
                    let mut event: CelEvent = serde_json::from_str(&data)?;
                    self.decrypt_cel(&mut event)?;
                    events.push(event);
                }
                Ok(events)
            }
        }
    }

    pub async fn cel_for_call_ref(&self, call_ref: &str) -> Result<Vec<CelEvent>, StoreError> {
        self.cel_for_call(&call_uuid(call_ref)).await
    }

    pub async fn save_recording(&self, recording: &RecordingRecord) -> Result<(), StoreError> {
        let path = self.encrypt_field("recording.path", &recording.path)?;
        let id = recording.id.to_string();
        let call_id = recording.call_id.to_string();
        let started_at = unix_nanos(recording.started_at);
        let duration = recording.duration_secs.map(u64_to_i64);
        let update = "ON CONFLICT(id) DO UPDATE SET call_id = excluded.call_id, path = excluded.path, mode = excluded.mode, format = excluded.format, started_at = excluded.started_at, duration_secs = excluded.duration_secs";
        match &self.backend {
            StoreBackend::Sqlite(pool) => {
                sqlx::query(&format!(
                    "INSERT INTO recordings (id, call_id, path, mode, format, started_at, duration_secs) VALUES (?, ?, ?, ?, ?, ?, ?) {update}"
                ))
                .bind(&id)
                .bind(&call_id)
                .bind(&path)
                .bind(&recording.mode)
                .bind(&recording.format)
                .bind(started_at)
                .bind(duration)
                .execute(pool)
                .await?;
            }
            StoreBackend::Postgres(pool) => {
                sqlx::query(&format!(
                    "INSERT INTO recordings (id, call_id, path, mode, format, started_at, duration_secs) VALUES ($1, $2, $3, $4, $5, $6, $7) {update}"
                ))
                .bind(&id)
                .bind(&call_id)
                .bind(&path)
                .bind(&recording.mode)
                .bind(&recording.format)
                .bind(started_at)
                .bind(duration)
                .execute(pool)
                .await?;
            }
        }
        Ok(())
    }

    pub async fn recordings_for_call(
        &self,
        call_id: &Uuid,
    ) -> Result<Vec<RecordingRecord>, StoreError> {
        let call_id = call_id.to_string();
        const SELECT: &str = "SELECT id, call_id, path, mode, format, started_at, duration_secs FROM recordings WHERE call_id = ? ORDER BY started_at, id";
        const SELECT_PG: &str = "SELECT id, call_id, path, mode, format, started_at, duration_secs FROM recordings WHERE call_id = $1 ORDER BY started_at, id";
        match &self.backend {
            StoreBackend::Sqlite(pool) => {
                let rows = sqlx::query(SELECT).bind(&call_id).fetch_all(pool).await?;
                let mut recordings = Vec::with_capacity(rows.len());
                for row in &rows {
                    recordings.push(RecordingRecord {
                        id: Uuid::parse_str(row.try_get::<String, _>("id")?.as_str())
                            .map_err(|error| sqlx::Error::Decode(Box::new(error)))?,
                        call_id: Uuid::parse_str(row.try_get::<String, _>("call_id")?.as_str())
                            .map_err(|error| sqlx::Error::Decode(Box::new(error)))?,
                        path: row.try_get("path")?,
                        mode: row.try_get("mode")?,
                        format: row.try_get("format")?,
                        started_at: from_unix_nanos(row.try_get("started_at")?),
                        duration_secs: row
                            .try_get::<Option<i64>, _>("duration_secs")?
                            .map(i64_to_u64),
                    });
                }
                for recording in &mut recordings {
                    self.decrypt_recording(recording)?;
                }
                Ok(recordings)
            }
            StoreBackend::Postgres(pool) => {
                let rows = sqlx::query(SELECT_PG)
                    .bind(&call_id)
                    .fetch_all(pool)
                    .await?;
                let mut recordings = Vec::with_capacity(rows.len());
                for row in &rows {
                    recordings.push(RecordingRecord {
                        id: Uuid::parse_str(row.try_get::<String, _>("id")?.as_str())
                            .map_err(|error| sqlx::Error::Decode(Box::new(error)))?,
                        call_id: Uuid::parse_str(row.try_get::<String, _>("call_id")?.as_str())
                            .map_err(|error| sqlx::Error::Decode(Box::new(error)))?,
                        path: row.try_get("path")?,
                        mode: row.try_get("mode")?,
                        format: row.try_get("format")?,
                        started_at: from_unix_nanos(row.try_get("started_at")?),
                        duration_secs: row
                            .try_get::<Option<i64>, _>("duration_secs")?
                            .map(i64_to_u64),
                    });
                }
                for recording in &mut recordings {
                    self.decrypt_recording(recording)?;
                }
                Ok(recordings)
            }
        }
    }

    pub async fn recordings_for_call_ref(
        &self,
        call_ref: &str,
    ) -> Result<Vec<RecordingRecord>, StoreError> {
        self.recordings_for_call(&call_uuid(call_ref)).await
    }

    pub async fn save_transcript(&self, transcript: &TranscriptRecord) -> Result<(), StoreError> {
        let transcript = self.encrypt_transcript(transcript)?;
        let id = transcript.id.to_string();
        let call_id = transcript.call_id.to_string();
        let created_at = unix_nanos(transcript.created_at);
        let confidence = transcript.confidence as f64;
        match &self.backend {
            StoreBackend::Sqlite(pool) => {
                sqlx::query(
                    "INSERT INTO transcripts (id, call_id, session_id, source, source_path, text, is_final, confidence, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
                )
                .bind(&id)
                .bind(&call_id)
                .bind(transcript.session_id.as_deref())
                .bind(&transcript.source)
                .bind(transcript.source_path.as_deref())
                .bind(&transcript.text)
                .bind(transcript.is_final)
                .bind(confidence)
                .bind(created_at)
                .execute(pool)
                .await?;
            }
            StoreBackend::Postgres(pool) => {
                sqlx::query(
                    "INSERT INTO transcripts (id, call_id, session_id, source, source_path, text, is_final, confidence, created_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
                )
                .bind(&id)
                .bind(&call_id)
                .bind(transcript.session_id.as_deref())
                .bind(&transcript.source)
                .bind(transcript.source_path.as_deref())
                .bind(&transcript.text)
                .bind(transcript.is_final)
                .bind(confidence)
                .bind(created_at)
                .execute(pool)
                .await?;
            }
        }
        Ok(())
    }

    pub async fn transcripts_for_call(
        &self,
        call_id: &Uuid,
    ) -> Result<Vec<TranscriptRecord>, StoreError> {
        let call_id = call_id.to_string();
        const SELECT: &str = "SELECT id, call_id, session_id, source, source_path, text, is_final, confidence, created_at FROM transcripts WHERE call_id = ? ORDER BY created_at, id";
        const SELECT_PG: &str = "SELECT id, call_id, session_id, source, source_path, text, is_final, confidence, created_at FROM transcripts WHERE call_id = $1 ORDER BY created_at, id";
        match &self.backend {
            StoreBackend::Sqlite(pool) => {
                let rows = sqlx::query(SELECT).bind(&call_id).fetch_all(pool).await?;
                let mut transcripts = Vec::with_capacity(rows.len());
                for row in &rows {
                    transcripts.push(transcript_from_sqlite_row(row)?);
                }
                for transcript in &mut transcripts {
                    self.decrypt_transcript(transcript)?;
                }
                Ok(transcripts)
            }
            StoreBackend::Postgres(pool) => {
                let rows = sqlx::query(SELECT_PG)
                    .bind(&call_id)
                    .fetch_all(pool)
                    .await?;
                let mut transcripts = Vec::with_capacity(rows.len());
                for row in &rows {
                    transcripts.push(transcript_from_pg_row(row)?);
                }
                for transcript in &mut transcripts {
                    self.decrypt_transcript(transcript)?;
                }
                Ok(transcripts)
            }
        }
    }

    pub async fn transcripts_for_call_ref(
        &self,
        call_ref: &str,
    ) -> Result<Vec<TranscriptRecord>, StoreError> {
        self.transcripts_for_call(&call_uuid(call_ref)).await
    }

    pub async fn recent_transcripts(
        &self,
        limit: usize,
    ) -> Result<Vec<TranscriptRecord>, StoreError> {
        let limit = limit.clamp(1, 500) as i64;
        const SELECT: &str = "SELECT id, call_id, session_id, source, source_path, text, is_final, confidence, created_at FROM transcripts ORDER BY created_at DESC, id DESC LIMIT ?";
        const SELECT_PG: &str = "SELECT id, call_id, session_id, source, source_path, text, is_final, confidence, created_at FROM transcripts ORDER BY created_at DESC, id DESC LIMIT $1";
        match &self.backend {
            StoreBackend::Sqlite(pool) => {
                let rows = sqlx::query(SELECT).bind(limit).fetch_all(pool).await?;
                let mut transcripts = Vec::with_capacity(rows.len());
                for row in &rows {
                    transcripts.push(transcript_from_sqlite_row(row)?);
                }
                for transcript in &mut transcripts {
                    self.decrypt_transcript(transcript)?;
                }
                Ok(transcripts)
            }
            StoreBackend::Postgres(pool) => {
                let rows = sqlx::query(SELECT_PG).bind(limit).fetch_all(pool).await?;
                let mut transcripts = Vec::with_capacity(rows.len());
                for row in &rows {
                    transcripts.push(transcript_from_pg_row(row)?);
                }
                for transcript in &mut transcripts {
                    self.decrypt_transcript(transcript)?;
                }
                Ok(transcripts)
            }
        }
    }

    pub async fn save_registration(&self, binding: &ContactBinding) -> Result<(), StoreError> {
        let transport = enum_text(&binding.transport)?;
        let source = binding.source.to_string();
        let expires = binding.expires as i64;
        let registered_at = unix_nanos(binding.registered_at);
        let update = "ON CONFLICT(aor, contact) DO UPDATE SET transport = excluded.transport, source = excluded.source, expires = excluded.expires, registered_at = excluded.registered_at";
        match &self.backend {
            StoreBackend::Sqlite(pool) => {
                sqlx::query(&format!(
                    "INSERT INTO registrations (aor, contact, transport, source, expires, registered_at) VALUES (?, ?, ?, ?, ?, ?) {update}"
                ))
                .bind(&binding.aor)
                .bind(&binding.contact)
                .bind(&transport)
                .bind(&source)
                .bind(expires)
                .bind(registered_at)
                .execute(pool)
                .await?;
            }
            StoreBackend::Postgres(pool) => {
                sqlx::query(&format!(
                    "INSERT INTO registrations (aor, contact, transport, source, expires, registered_at) VALUES ($1, $2, $3, $4, $5, $6) {update}"
                ))
                .bind(&binding.aor)
                .bind(&binding.contact)
                .bind(&transport)
                .bind(&source)
                .bind(expires)
                .bind(registered_at)
                .execute(pool)
                .await?;
            }
        }
        Ok(())
    }

    pub async fn delete_registration(&self, aor: &str, contact: &str) -> Result<(), StoreError> {
        match &self.backend {
            StoreBackend::Sqlite(pool) => {
                sqlx::query("DELETE FROM registrations WHERE aor = ? AND contact = ?")
                    .bind(aor)
                    .bind(contact)
                    .execute(pool)
                    .await?;
            }
            StoreBackend::Postgres(pool) => {
                sqlx::query("DELETE FROM registrations WHERE aor = $1 AND contact = $2")
                    .bind(aor)
                    .bind(contact)
                    .execute(pool)
                    .await?;
            }
        }
        Ok(())
    }

    pub async fn delete_registrations_for_aor(&self, aor: &str) -> Result<(), StoreError> {
        match &self.backend {
            StoreBackend::Sqlite(pool) => {
                sqlx::query("DELETE FROM registrations WHERE aor = ?")
                    .bind(aor)
                    .execute(pool)
                    .await?;
            }
            StoreBackend::Postgres(pool) => {
                sqlx::query("DELETE FROM registrations WHERE aor = $1")
                    .bind(aor)
                    .execute(pool)
                    .await?;
            }
        }
        Ok(())
    }

    pub async fn load_registrations(&self) -> Result<Vec<ContactBinding>, StoreError> {
        const SELECT: &str = "SELECT aor, contact, transport, source, expires, registered_at FROM registrations ORDER BY aor, contact";
        let mut registrations = Vec::new();
        match &self.backend {
            StoreBackend::Sqlite(pool) => {
                let rows = sqlx::query(SELECT).fetch_all(pool).await?;
                for row in &rows {
                    registrations.push(registration_from_sqlite_row(row)?);
                }
            }
            StoreBackend::Postgres(pool) => {
                let rows = sqlx::query(SELECT).fetch_all(pool).await?;
                for row in &rows {
                    registrations.push(registration_from_pg_row(row)?);
                }
            }
        }
        Ok(registrations)
    }

    pub async fn save_dialog(&self, dialog: &DialogRecord) -> Result<(), StoreError> {
        let role = enum_text(&dialog.role)?;
        let state = enum_text(&dialog.state)?;
        let local_cseq = dialog.local_cseq as i64;
        let remote_cseq = dialog.remote_cseq.map(|value| value as i64);
        let updated_at = unix_nanos(dialog.updated_at);
        let update = "ON CONFLICT(call_id, local_tag) DO UPDATE SET remote_tag = excluded.remote_tag, role = excluded.role, state = excluded.state, local_cseq = excluded.local_cseq, remote_cseq = excluded.remote_cseq, target = excluded.target, remote_addr = excluded.remote_addr, peer_key = excluded.peer_key, route_target = excluded.route_target, record_file = excluded.record_file, updated_at = excluded.updated_at";
        match &self.backend {
            StoreBackend::Sqlite(pool) => {
                sqlx::query(&format!(
                    "INSERT INTO dialogs (call_id, local_tag, remote_tag, role, state, local_cseq, remote_cseq, target, remote_addr, peer_key, route_target, record_file, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) {update}"
                ))
                .bind(&dialog.call_id)
                .bind(&dialog.local_tag)
                .bind(dialog.remote_tag.as_deref())
                .bind(&role)
                .bind(&state)
                .bind(local_cseq)
                .bind(remote_cseq)
                .bind(dialog.target.as_deref())
                .bind(&dialog.remote_addr)
                .bind(&dialog.peer_key)
                .bind(dialog.route_target.as_deref())
                .bind(dialog.record_file.as_deref())
                .bind(updated_at)
                .execute(pool)
                .await?;
            }
            StoreBackend::Postgres(pool) => {
                sqlx::query(&format!(
                    "INSERT INTO dialogs (call_id, local_tag, remote_tag, role, state, local_cseq, remote_cseq, target, remote_addr, peer_key, route_target, record_file, updated_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13) {update}"
                ))
                .bind(&dialog.call_id)
                .bind(&dialog.local_tag)
                .bind(dialog.remote_tag.as_deref())
                .bind(&role)
                .bind(&state)
                .bind(local_cseq)
                .bind(remote_cseq)
                .bind(dialog.target.as_deref())
                .bind(&dialog.remote_addr)
                .bind(&dialog.peer_key)
                .bind(dialog.route_target.as_deref())
                .bind(dialog.record_file.as_deref())
                .bind(updated_at)
                .execute(pool)
                .await?;
            }
        }
        Ok(())
    }

    pub async fn delete_dialog(&self, call_id: &str, local_tag: &str) -> Result<(), StoreError> {
        match &self.backend {
            StoreBackend::Sqlite(pool) => {
                sqlx::query("DELETE FROM dialogs WHERE call_id = ? AND local_tag = ?")
                    .bind(call_id)
                    .bind(local_tag)
                    .execute(pool)
                    .await?;
            }
            StoreBackend::Postgres(pool) => {
                sqlx::query("DELETE FROM dialogs WHERE call_id = $1 AND local_tag = $2")
                    .bind(call_id)
                    .bind(local_tag)
                    .execute(pool)
                    .await?;
            }
        }
        Ok(())
    }

    pub async fn dialogs(&self) -> Result<Vec<DialogRecord>, StoreError> {
        const SELECT: &str = "SELECT call_id, local_tag, remote_tag, role, state, local_cseq, remote_cseq, target, remote_addr, peer_key, route_target, record_file, updated_at FROM dialogs ORDER BY updated_at, call_id, local_tag";
        let mut dialogs = Vec::new();
        match &self.backend {
            StoreBackend::Sqlite(pool) => {
                let rows = sqlx::query(SELECT).fetch_all(pool).await?;
                for row in &rows {
                    dialogs.push(dialog_from_sqlite_row(row)?);
                }
            }
            StoreBackend::Postgres(pool) => {
                let rows = sqlx::query(SELECT).fetch_all(pool).await?;
                for row in &rows {
                    dialogs.push(dialog_from_pg_row(row)?);
                }
            }
        }
        Ok(dialogs)
    }

    pub async fn upsert_cluster_node(&self, node: &ClusterNode) -> Result<(), StoreError> {
        let last_seen = unix_nanos(node.last_seen);
        let update = "ON CONFLICT(node_id) DO UPDATE SET address = excluded.address, role = excluded.role, last_seen = excluded.last_seen";
        match &self.backend {
            StoreBackend::Sqlite(pool) => {
                sqlx::query(&format!(
                    "INSERT INTO cluster_nodes (node_id, address, role, last_seen) VALUES (?, ?, ?, ?) {update}"
                ))
                .bind(&node.node_id)
                .bind(&node.address)
                .bind(&node.role)
                .bind(last_seen)
                .execute(pool)
                .await?;
            }
            StoreBackend::Postgres(pool) => {
                sqlx::query(&format!(
                    "INSERT INTO cluster_nodes (node_id, address, role, last_seen) VALUES ($1, $2, $3, $4) {update}"
                ))
                .bind(&node.node_id)
                .bind(&node.address)
                .bind(&node.role)
                .bind(last_seen)
                .execute(pool)
                .await?;
            }
        }
        Ok(())
    }

    pub async fn cluster_nodes(&self) -> Result<Vec<ClusterNode>, StoreError> {
        const SELECT: &str =
            "SELECT node_id, address, role, last_seen FROM cluster_nodes ORDER BY node_id";
        let mut nodes = Vec::new();
        match &self.backend {
            StoreBackend::Sqlite(pool) => {
                let rows = sqlx::query(SELECT).fetch_all(pool).await?;
                for row in &rows {
                    nodes.push(cluster_node_from_sqlite_row(row)?);
                }
            }
            StoreBackend::Postgres(pool) => {
                let rows = sqlx::query(SELECT).fetch_all(pool).await?;
                for row in &rows {
                    nodes.push(cluster_node_from_pg_row(row)?);
                }
            }
        }
        Ok(nodes)
    }

    pub async fn remove_cluster_node(&self, node_id: &str) -> Result<(), StoreError> {
        match &self.backend {
            StoreBackend::Sqlite(pool) => {
                sqlx::query("DELETE FROM cluster_nodes WHERE node_id = ?")
                    .bind(node_id)
                    .execute(pool)
                    .await?;
            }
            StoreBackend::Postgres(pool) => {
                sqlx::query("DELETE FROM cluster_nodes WHERE node_id = $1")
                    .bind(node_id)
                    .execute(pool)
                    .await?;
            }
        }
        Ok(())
    }

    pub async fn set_cluster_location(&self, location: &ClusterLocation) -> Result<(), StoreError> {
        let updated_at = unix_nanos(location.updated_at);
        let update = "ON CONFLICT(kind, key) DO UPDATE SET node_id = excluded.node_id, detail = excluded.detail, updated_at = excluded.updated_at";
        match &self.backend {
            StoreBackend::Sqlite(pool) => {
                sqlx::query(&format!(
                    "INSERT INTO cluster_locations (kind, key, node_id, detail, updated_at) VALUES (?, ?, ?, ?, ?) {update}"
                ))
                .bind(&location.kind)
                .bind(&location.key)
                .bind(&location.node_id)
                .bind(&location.detail)
                .bind(updated_at)
                .execute(pool)
                .await?;
            }
            StoreBackend::Postgres(pool) => {
                sqlx::query(&format!(
                    "INSERT INTO cluster_locations (kind, key, node_id, detail, updated_at) VALUES ($1, $2, $3, $4, $5) {update}"
                ))
                .bind(&location.kind)
                .bind(&location.key)
                .bind(&location.node_id)
                .bind(&location.detail)
                .bind(updated_at)
                .execute(pool)
                .await?;
            }
        }
        Ok(())
    }

    pub async fn delete_cluster_location(&self, kind: &str, key: &str) -> Result<(), StoreError> {
        match &self.backend {
            StoreBackend::Sqlite(pool) => {
                sqlx::query("DELETE FROM cluster_locations WHERE kind = ? AND key = ?")
                    .bind(kind)
                    .bind(key)
                    .execute(pool)
                    .await?;
            }
            StoreBackend::Postgres(pool) => {
                sqlx::query("DELETE FROM cluster_locations WHERE kind = $1 AND key = $2")
                    .bind(kind)
                    .bind(key)
                    .execute(pool)
                    .await?;
            }
        }
        Ok(())
    }

    pub async fn delete_cluster_location_for_node(
        &self,
        kind: &str,
        key: &str,
        node_id: &str,
    ) -> Result<(), StoreError> {
        match &self.backend {
            StoreBackend::Sqlite(pool) => {
                sqlx::query(
                    "DELETE FROM cluster_locations WHERE kind = ? AND key = ? AND node_id = ?",
                )
                .bind(kind)
                .bind(key)
                .bind(node_id)
                .execute(pool)
                .await?;
            }
            StoreBackend::Postgres(pool) => {
                sqlx::query(
                    "DELETE FROM cluster_locations WHERE kind = $1 AND key = $2 AND node_id = $3",
                )
                .bind(kind)
                .bind(key)
                .bind(node_id)
                .execute(pool)
                .await?;
            }
        }
        Ok(())
    }

    pub async fn cluster_location(
        &self,
        kind: &str,
        key: &str,
    ) -> Result<Option<ClusterLocation>, StoreError> {
        const SELECT: &str = "SELECT kind, key, node_id, detail, updated_at FROM cluster_locations WHERE kind = ? AND key = ?";
        const SELECT_PG: &str = "SELECT kind, key, node_id, detail, updated_at FROM cluster_locations WHERE kind = $1 AND key = $2";
        match &self.backend {
            StoreBackend::Sqlite(pool) => {
                if let Some(row) = sqlx::query(SELECT)
                    .bind(kind)
                    .bind(key)
                    .fetch_optional(pool)
                    .await?
                {
                    return Ok(Some(cluster_location_from_sqlite_row(&row)?));
                }
            }
            StoreBackend::Postgres(pool) => {
                if let Some(row) = sqlx::query(SELECT_PG)
                    .bind(kind)
                    .bind(key)
                    .fetch_optional(pool)
                    .await?
                {
                    return Ok(Some(cluster_location_from_pg_row(&row)?));
                }
            }
        }
        Ok(None)
    }

    pub async fn cluster_locations(&self) -> Result<Vec<ClusterLocation>, StoreError> {
        const SELECT: &str = "SELECT kind, key, node_id, detail, updated_at FROM cluster_locations ORDER BY kind, key";
        let mut locations = Vec::new();
        match &self.backend {
            StoreBackend::Sqlite(pool) => {
                let rows = sqlx::query(SELECT).fetch_all(pool).await?;
                for row in &rows {
                    locations.push(cluster_location_from_sqlite_row(row)?);
                }
            }
            StoreBackend::Postgres(pool) => {
                let rows = sqlx::query(SELECT).fetch_all(pool).await?;
                for row in &rows {
                    locations.push(cluster_location_from_pg_row(row)?);
                }
            }
        }
        Ok(locations)
    }

    pub async fn create_cluster_transfer(
        &self,
        call_id: &str,
        from_node: &str,
        to_node: &str,
    ) -> Result<ClusterTransfer, StoreError> {
        if let Some(existing) = self
            .pending_cluster_transfers(to_node)
            .await?
            .into_iter()
            .find(|transfer| transfer.call_id == call_id)
        {
            return Ok(existing);
        }
        let now = SystemTime::now();
        let transfer = ClusterTransfer {
            id: Uuid::new_v4(),
            call_id: call_id.to_string(),
            from_node: from_node.to_string(),
            to_node: to_node.to_string(),
            status: "pending".to_string(),
            created_at: now,
            updated_at: now,
        };
        let id = transfer.id.to_string();
        let created_at = unix_nanos(transfer.created_at);
        let updated_at = unix_nanos(transfer.updated_at);
        match &self.backend {
            StoreBackend::Sqlite(pool) => {
                sqlx::query("INSERT INTO cluster_transfers (id, call_id, from_node, to_node, status, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?)")
                    .bind(&id)
                    .bind(&transfer.call_id)
                    .bind(&transfer.from_node)
                    .bind(&transfer.to_node)
                    .bind(&transfer.status)
                    .bind(created_at)
                    .bind(updated_at)
                    .execute(pool)
                    .await?;
            }
            StoreBackend::Postgres(pool) => {
                sqlx::query("INSERT INTO cluster_transfers (id, call_id, from_node, to_node, status, created_at, updated_at) VALUES ($1, $2, $3, $4, $5, $6, $7)")
                    .bind(&id)
                    .bind(&transfer.call_id)
                    .bind(&transfer.from_node)
                    .bind(&transfer.to_node)
                    .bind(&transfer.status)
                    .bind(created_at)
                    .bind(updated_at)
                    .execute(pool)
                    .await?;
            }
        }
        Ok(transfer)
    }

    pub async fn cluster_transfers(&self) -> Result<Vec<ClusterTransfer>, StoreError> {
        const SELECT: &str = "SELECT id, call_id, from_node, to_node, status, created_at, updated_at FROM cluster_transfers ORDER BY created_at, id";
        let mut transfers = Vec::new();
        match &self.backend {
            StoreBackend::Sqlite(pool) => {
                let rows = sqlx::query(SELECT).fetch_all(pool).await?;
                for row in &rows {
                    transfers.push(cluster_transfer_from_sqlite_row(row)?);
                }
            }
            StoreBackend::Postgres(pool) => {
                let rows = sqlx::query(SELECT).fetch_all(pool).await?;
                for row in &rows {
                    transfers.push(cluster_transfer_from_pg_row(row)?);
                }
            }
        }
        Ok(transfers)
    }

    pub async fn pending_cluster_transfers(
        &self,
        to_node: &str,
    ) -> Result<Vec<ClusterTransfer>, StoreError> {
        const SELECT: &str = "SELECT id, call_id, from_node, to_node, status, created_at, updated_at FROM cluster_transfers WHERE to_node = ? AND status = 'pending' ORDER BY created_at, id";
        const SELECT_PG: &str = "SELECT id, call_id, from_node, to_node, status, created_at, updated_at FROM cluster_transfers WHERE to_node = $1 AND status = 'pending' ORDER BY created_at, id";
        let mut transfers = Vec::new();
        match &self.backend {
            StoreBackend::Sqlite(pool) => {
                let rows = sqlx::query(SELECT).bind(to_node).fetch_all(pool).await?;
                for row in &rows {
                    transfers.push(cluster_transfer_from_sqlite_row(row)?);
                }
            }
            StoreBackend::Postgres(pool) => {
                let rows = sqlx::query(SELECT_PG).bind(to_node).fetch_all(pool).await?;
                for row in &rows {
                    transfers.push(cluster_transfer_from_pg_row(row)?);
                }
            }
        }
        Ok(transfers)
    }

    pub async fn accept_cluster_transfer(
        &self,
        id: &Uuid,
        node_id: &str,
    ) -> Result<bool, StoreError> {
        let id_text = id.to_string();
        let now = SystemTime::now();
        let updated_at = unix_nanos(now);
        let call_id = {
            let existing = self
                .cluster_transfers()
                .await?
                .into_iter()
                .find(|transfer| transfer.id == *id);
            let Some(existing) = existing else {
                return Ok(false);
            };
            if existing.status != "pending" || existing.to_node != node_id {
                return Ok(false);
            }
            existing.call_id
        };
        let affected = match &self.backend {
            StoreBackend::Sqlite(pool) => sqlx::query(
                "UPDATE cluster_transfers SET status = 'accepted', updated_at = ? WHERE id = ? AND to_node = ? AND status = 'pending'",
            )
            .bind(updated_at)
            .bind(&id_text)
            .bind(node_id)
            .execute(pool)
            .await?
            .rows_affected(),
            StoreBackend::Postgres(pool) => sqlx::query(
                "UPDATE cluster_transfers SET status = 'accepted', updated_at = $1 WHERE id = $2 AND to_node = $3 AND status = 'pending'",
            )
            .bind(updated_at)
            .bind(&id_text)
            .bind(node_id)
            .execute(pool)
            .await?
            .rows_affected(),
        };
        if affected == 0 {
            return Ok(false);
        }
        self.set_cluster_location(&ClusterLocation {
            kind: "call".to_string(),
            key: call_id,
            node_id: node_id.to_string(),
            detail: format!("transfer:{id}"),
            updated_at: now,
        })
        .await?;
        Ok(true)
    }

    pub async fn complete_cluster_transfer(&self, id: &Uuid) -> Result<bool, StoreError> {
        let id_text = id.to_string();
        let updated_at = unix_nanos(SystemTime::now());
        let affected = match &self.backend {
            StoreBackend::Sqlite(pool) => sqlx::query(
                "UPDATE cluster_transfers SET status = 'completed', updated_at = ? WHERE id = ? AND status = 'accepted'",
            )
            .bind(updated_at)
            .bind(&id_text)
            .execute(pool)
            .await?
            .rows_affected(),
            StoreBackend::Postgres(pool) => sqlx::query(
                "UPDATE cluster_transfers SET status = 'completed', updated_at = $1 WHERE id = $2 AND status = 'accepted'",
            )
            .bind(updated_at)
            .bind(&id_text)
            .execute(pool)
            .await?
            .rows_affected(),
        };
        Ok(affected == 1)
    }

    pub async fn acquire_cluster_lease(
        &self,
        name: &str,
        holder: &str,
        ttl: Duration,
    ) -> Result<bool, StoreError> {
        let now = SystemTime::now();
        let now_nanos = unix_nanos(now);
        let expires_at = now_nanos.saturating_add(ttl.as_nanos().min(i64::MAX as u128) as i64);
        let affected = match &self.backend {
            StoreBackend::Sqlite(pool) => sqlx::query(
                "INSERT INTO cluster_leases (name, holder, expires_at) VALUES (?, ?, ?) \
                 ON CONFLICT(name) DO UPDATE SET holder = excluded.holder, expires_at = excluded.expires_at \
                 WHERE cluster_leases.expires_at <= ? OR cluster_leases.holder = excluded.holder",
            )
            .bind(name)
            .bind(holder)
            .bind(expires_at)
            .bind(now_nanos)
            .execute(pool)
            .await?
            .rows_affected(),
            StoreBackend::Postgres(pool) => sqlx::query(
                "INSERT INTO cluster_leases (name, holder, expires_at) VALUES ($1, $2, $3) \
                 ON CONFLICT(name) DO UPDATE SET holder = excluded.holder, expires_at = excluded.expires_at \
                 WHERE cluster_leases.expires_at <= $4 OR cluster_leases.holder = excluded.holder",
            )
            .bind(name)
            .bind(holder)
            .bind(expires_at)
            .bind(now_nanos)
            .execute(pool)
            .await?
            .rows_affected(),
        };
        Ok(affected == 1)
    }

    pub async fn cluster_lease_holder(&self, name: &str) -> Result<Option<String>, StoreError> {
        let now = unix_nanos(SystemTime::now());
        const SELECT: &str = "SELECT holder FROM cluster_leases WHERE name = ? AND expires_at > ?";
        const SELECT_PG: &str =
            "SELECT holder FROM cluster_leases WHERE name = $1 AND expires_at > $2";
        match &self.backend {
            StoreBackend::Sqlite(pool) => {
                if let Some(row) = sqlx::query(SELECT)
                    .bind(name)
                    .bind(now)
                    .fetch_optional(pool)
                    .await?
                {
                    return Ok(Some(row.try_get("holder")?));
                }
            }
            StoreBackend::Postgres(pool) => {
                if let Some(row) = sqlx::query(SELECT_PG)
                    .bind(name)
                    .bind(now)
                    .fetch_optional(pool)
                    .await?
                {
                    return Ok(Some(row.try_get("holder")?));
                }
            }
        }
        Ok(None)
    }

    pub async fn release_cluster_lease(&self, name: &str, holder: &str) -> Result<(), StoreError> {
        match &self.backend {
            StoreBackend::Sqlite(pool) => {
                sqlx::query("DELETE FROM cluster_leases WHERE name = ? AND holder = ?")
                    .bind(name)
                    .bind(holder)
                    .execute(pool)
                    .await?;
            }
            StoreBackend::Postgres(pool) => {
                sqlx::query("DELETE FROM cluster_leases WHERE name = $1 AND holder = $2")
                    .bind(name)
                    .bind(holder)
                    .execute(pool)
                    .await?;
            }
        }
        Ok(())
    }

    pub async fn dialog_count_for_call(&self, call_id: &str) -> Result<i64, StoreError> {
        const SELECT: &str = "SELECT COUNT(*) AS count FROM dialogs WHERE call_id = ?";
        const SELECT_PG: &str = "SELECT COUNT(*) AS count FROM dialogs WHERE call_id = $1";
        match &self.backend {
            StoreBackend::Sqlite(pool) => {
                let row = sqlx::query(SELECT).bind(call_id).fetch_one(pool).await?;
                Ok(row.try_get("count")?)
            }
            StoreBackend::Postgres(pool) => {
                let row = sqlx::query(SELECT_PG).bind(call_id).fetch_one(pool).await?;
                Ok(row.try_get("count")?)
            }
        }
    }
}

fn cluster_node_from_sqlite_row(row: &sqlx::sqlite::SqliteRow) -> Result<ClusterNode, StoreError> {
    use sqlx::Row;
    cluster_node_from_parts(
        row.try_get("node_id")?,
        row.try_get("address")?,
        row.try_get("role")?,
        row.try_get("last_seen")?,
    )
}

fn cluster_node_from_pg_row(row: &sqlx::postgres::PgRow) -> Result<ClusterNode, StoreError> {
    use sqlx::Row;
    cluster_node_from_parts(
        row.try_get("node_id")?,
        row.try_get("address")?,
        row.try_get("role")?,
        row.try_get("last_seen")?,
    )
}

fn cluster_node_from_parts(
    node_id: String,
    address: String,
    role: String,
    last_seen: i64,
) -> Result<ClusterNode, StoreError> {
    Ok(ClusterNode {
        node_id,
        address,
        role,
        last_seen: from_unix_nanos(last_seen),
    })
}

fn cluster_location_from_sqlite_row(
    row: &sqlx::sqlite::SqliteRow,
) -> Result<ClusterLocation, StoreError> {
    use sqlx::Row;
    cluster_location_from_parts(
        row.try_get("kind")?,
        row.try_get("key")?,
        row.try_get("node_id")?,
        row.try_get("detail")?,
        row.try_get("updated_at")?,
    )
}

fn cluster_location_from_pg_row(
    row: &sqlx::postgres::PgRow,
) -> Result<ClusterLocation, StoreError> {
    use sqlx::Row;
    cluster_location_from_parts(
        row.try_get("kind")?,
        row.try_get("key")?,
        row.try_get("node_id")?,
        row.try_get("detail")?,
        row.try_get("updated_at")?,
    )
}

fn cluster_location_from_parts(
    kind: String,
    key: String,
    node_id: String,
    detail: String,
    updated_at: i64,
) -> Result<ClusterLocation, StoreError> {
    Ok(ClusterLocation {
        kind,
        key,
        node_id,
        detail,
        updated_at: from_unix_nanos(updated_at),
    })
}

fn cluster_transfer_from_sqlite_row(
    row: &sqlx::sqlite::SqliteRow,
) -> Result<ClusterTransfer, StoreError> {
    use sqlx::Row;
    cluster_transfer_from_parts(
        row.try_get("id")?,
        row.try_get("call_id")?,
        row.try_get("from_node")?,
        row.try_get("to_node")?,
        row.try_get("status")?,
        row.try_get("created_at")?,
        row.try_get("updated_at")?,
    )
}

fn cluster_transfer_from_pg_row(
    row: &sqlx::postgres::PgRow,
) -> Result<ClusterTransfer, StoreError> {
    use sqlx::Row;
    cluster_transfer_from_parts(
        row.try_get("id")?,
        row.try_get("call_id")?,
        row.try_get("from_node")?,
        row.try_get("to_node")?,
        row.try_get("status")?,
        row.try_get("created_at")?,
        row.try_get("updated_at")?,
    )
}

fn cluster_transfer_from_parts(
    id: String,
    call_id: String,
    from_node: String,
    to_node: String,
    status: String,
    created_at: i64,
    updated_at: i64,
) -> Result<ClusterTransfer, StoreError> {
    Ok(ClusterTransfer {
        id: Uuid::parse_str(&id).map_err(|error| sqlx::Error::Decode(Box::new(error)))?,
        call_id,
        from_node,
        to_node,
        status,
        created_at: from_unix_nanos(created_at),
        updated_at: from_unix_nanos(updated_at),
    })
}

fn registration_from_sqlite_row(
    row: &sqlx::sqlite::SqliteRow,
) -> Result<ContactBinding, StoreError> {
    use sqlx::Row;
    registration_from_parts(
        row.try_get("aor")?,
        row.try_get("contact")?,
        row.try_get("transport")?,
        row.try_get("source")?,
        row.try_get("expires")?,
        row.try_get("registered_at")?,
    )
}

fn registration_from_pg_row(row: &sqlx::postgres::PgRow) -> Result<ContactBinding, StoreError> {
    use sqlx::Row;
    registration_from_parts(
        row.try_get("aor")?,
        row.try_get("contact")?,
        row.try_get("transport")?,
        row.try_get("source")?,
        row.try_get("expires")?,
        row.try_get("registered_at")?,
    )
}

fn registration_from_parts(
    aor: String,
    contact: String,
    transport: String,
    source: String,
    expires: i64,
    registered_at: i64,
) -> Result<ContactBinding, StoreError> {
    let transport = parse_enum::<Transport>(&transport)?;
    let source = source
        .parse()
        .map_err(|error| sqlx::Error::Decode(Box::new(error)))?;
    Ok(ContactBinding {
        aor,
        contact,
        transport,
        source,
        expires: i64_to_u64(expires) as u32,
        registered_at: from_unix_nanos(registered_at),
    })
}

fn dialog_from_sqlite_row(row: &sqlx::sqlite::SqliteRow) -> Result<DialogRecord, StoreError> {
    use sqlx::Row;
    dialog_from_parts(
        row.try_get("call_id")?,
        row.try_get("local_tag")?,
        row.try_get("remote_tag")?,
        row.try_get("role")?,
        row.try_get("state")?,
        row.try_get("local_cseq")?,
        row.try_get("remote_cseq")?,
        row.try_get("target")?,
        row.try_get("remote_addr")?,
        row.try_get("peer_key")?,
        row.try_get("route_target")?,
        row.try_get("record_file")?,
        row.try_get("updated_at")?,
    )
}

fn dialog_from_pg_row(row: &sqlx::postgres::PgRow) -> Result<DialogRecord, StoreError> {
    use sqlx::Row;
    dialog_from_parts(
        row.try_get("call_id")?,
        row.try_get("local_tag")?,
        row.try_get("remote_tag")?,
        row.try_get("role")?,
        row.try_get("state")?,
        row.try_get("local_cseq")?,
        row.try_get("remote_cseq")?,
        row.try_get("target")?,
        row.try_get("remote_addr")?,
        row.try_get("peer_key")?,
        row.try_get("route_target")?,
        row.try_get("record_file")?,
        row.try_get("updated_at")?,
    )
}

#[allow(clippy::too_many_arguments)]
fn dialog_from_parts(
    call_id: String,
    local_tag: String,
    remote_tag: Option<String>,
    role: String,
    state: String,
    local_cseq: i64,
    remote_cseq: Option<i64>,
    target: Option<String>,
    remote_addr: String,
    peer_key: String,
    route_target: Option<String>,
    record_file: Option<String>,
    updated_at: i64,
) -> Result<DialogRecord, StoreError> {
    Ok(DialogRecord {
        call_id,
        local_tag,
        remote_tag,
        role: parse_enum::<DialogRole>(&role)?,
        state: parse_enum::<CallState>(&state)?,
        local_cseq: i64_to_u64(local_cseq) as u32,
        remote_cseq: remote_cseq.map(|value| i64_to_u64(value) as u32),
        target,
        remote_addr,
        peer_key,
        route_target,
        record_file,
        updated_at: from_unix_nanos(updated_at),
    })
}

fn transcript_from_sqlite_row(
    row: &sqlx::sqlite::SqliteRow,
) -> Result<TranscriptRecord, StoreError> {
    use sqlx::Row;
    transcript_from_parts(
        row.try_get("id")?,
        row.try_get("call_id")?,
        row.try_get("session_id")?,
        row.try_get("source")?,
        row.try_get("source_path")?,
        row.try_get("text")?,
        row.try_get("is_final")?,
        row.try_get("confidence")?,
        row.try_get("created_at")?,
    )
}

fn transcript_from_pg_row(row: &sqlx::postgres::PgRow) -> Result<TranscriptRecord, StoreError> {
    use sqlx::Row;
    transcript_from_parts(
        row.try_get("id")?,
        row.try_get("call_id")?,
        row.try_get("session_id")?,
        row.try_get("source")?,
        row.try_get("source_path")?,
        row.try_get("text")?,
        row.try_get("is_final")?,
        row.try_get("confidence")?,
        row.try_get("created_at")?,
    )
}

#[allow(clippy::too_many_arguments)]
fn transcript_from_parts(
    id: String,
    call_id: String,
    session_id: Option<String>,
    source: String,
    source_path: Option<String>,
    text: String,
    is_final: bool,
    confidence: f64,
    created_at: i64,
) -> Result<TranscriptRecord, StoreError> {
    Ok(TranscriptRecord {
        id: Uuid::parse_str(&id).map_err(|error| sqlx::Error::Decode(Box::new(error)))?,
        call_id: Uuid::parse_str(&call_id).map_err(|error| sqlx::Error::Decode(Box::new(error)))?,
        session_id,
        source,
        source_path,
        text,
        is_final,
        confidence: confidence as f32,
        created_at: from_unix_nanos(created_at),
    })
}

fn build_endpoint(
    id: String,
    aors: String,
    auths: String,
    transport: Option<String>,
    context: Option<String>,
    caller_id: Option<String>,
    codecs: String,
) -> Result<Endpoint, StoreError> {
    let transport = transport
        .map(|text| parse_enum::<Transport>(&text))
        .transpose()?;
    Ok(Endpoint {
        id,
        aors: serde_json::from_str(&aors)?,
        auths: serde_json::from_str(&auths)?,
        transport,
        context,
        caller_id,
        codecs: serde_json::from_str(&codecs)?,
    })
}

fn enum_text<T: Serialize>(value: &T) -> Result<String, StoreError> {
    match serde_json::to_value(value)? {
        Value::String(text) => Ok(text),
        other => Ok(other.to_string()),
    }
}

fn parse_enum<T: DeserializeOwned>(text: &str) -> Result<T, StoreError> {
    Ok(serde_json::from_value(Value::String(text.to_string()))?)
}

fn unix_nanos(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

fn from_unix_nanos(nanos: i64) -> SystemTime {
    if nanos <= 0 {
        UNIX_EPOCH
    } else {
        UNIX_EPOCH + Duration::from_nanos(nanos as u64)
    }
}

fn u64_to_i64(value: u64) -> i64 {
    value.min(i64::MAX as u64) as i64
}

fn i64_to_u64(value: i64) -> u64 {
    value.max(0) as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    use crate::agent::AgentId;
    use crate::cdr::{CallDirection, CdrEventType, CelEventType, ChannelState, DisconnectCause};
    use crate::queue::QueueId;

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    async fn memory_store() -> Store {
        let store = Store::connect("sqlite::memory:")
            .await
            .expect("sqlite memory connects");
        store.migrate().await.expect("schema migrates");
        store
    }

    #[test]
    fn backend_is_selected_from_url() {
        assert_eq!(
            Backend::from_url("sqlite://rusterisk.db").expect("sqlite url"),
            Backend::Sqlite
        );
        assert_eq!(
            Backend::from_url("sqlite::memory:").expect("sqlite memory"),
            Backend::Sqlite
        );
        assert_eq!(
            Backend::from_url("postgres://user:pass@localhost/pbx").expect("postgres url"),
            Backend::Postgres
        );
        assert_eq!(
            Backend::from_url("postgresql://user:pass@localhost/pbx").expect("postgresql url"),
            Backend::Postgres
        );
        assert!(matches!(
            Backend::from_url("mysql://localhost/pbx"),
            Err(StoreError::UnsupportedUrl(_))
        ));
    }

    #[test]
    fn sqlite_urls_map_to_file_paths() {
        assert_eq!(
            sqlite_file_path("sqlite://rusterisk.db"),
            Some(PathBuf::from("rusterisk.db"))
        );
        assert_eq!(
            sqlite_file_path("sqlite:///var/lib/rusterisk/pbx.db"),
            Some(PathBuf::from("/var/lib/rusterisk/pbx.db"))
        );
        assert_eq!(
            sqlite_file_path("sqlite:data/pbx.db?mode=rwc"),
            Some(PathBuf::from("data/pbx.db"))
        );
        assert_eq!(sqlite_file_path("sqlite::memory:"), None);
        assert_eq!(sqlite_file_path(":memory:"), None);
    }

    #[tokio::test]
    async fn sqlite_backup_creates_readable_copy() {
        let dir = std::env::temp_dir().join(format!("rusterisk-store-backup-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let source_url = format!("sqlite://{}", dir.join("source.db").display());
        let store = Store::connect(&source_url).await.expect("source connects");
        store.migrate().await.expect("source migrates");
        let endpoint = Endpoint::new("ep-backup");
        store
            .upsert_endpoint(&endpoint)
            .await
            .expect("insert endpoint");
        let path = dir.join("backup.db");
        store
            .backup_sqlite_to(&path)
            .await
            .expect("backup snapshot");
        store.close().await;
        assert!(path.is_file());
        let restored = Store::connect(&format!("sqlite://{}", path.display()))
            .await
            .expect("open backup");
        assert_eq!(
            restored.endpoints().await.expect("endpoints"),
            vec![endpoint]
        );
        restored.close().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn transcripts_roundtrip_and_order_by_time() {
        let store = memory_store().await;
        let call = call_uuid("call-transcript");
        let interim = TranscriptRecord {
            id: Uuid::new_v4(),
            call_id: call,
            session_id: Some("session-1".to_string()),
            source: "live".to_string(),
            source_path: None,
            text: "hel".to_string(),
            is_final: false,
            confidence: 0.5,
            created_at: at(10),
        };
        let final_row = TranscriptRecord {
            id: Uuid::new_v4(),
            call_id: call,
            session_id: Some("session-1".to_string()),
            source: "offline".to_string(),
            source_path: Some("recordings/call.wav".to_string()),
            text: "hello".to_string(),
            is_final: true,
            confidence: 0.9,
            created_at: at(11),
        };
        store.save_transcript(&interim).await.expect("save interim");
        store.save_transcript(&final_row).await.expect("save final");
        assert_eq!(
            store
                .transcripts_for_call_ref("call-transcript")
                .await
                .expect("by call ref"),
            vec![interim, final_row.clone()]
        );
        let recent = store.recent_transcripts(1).await.expect("recent");
        assert_eq!(recent, vec![final_row]);
    }

    #[tokio::test]
    async fn registrations_and_dialogs_roundtrip_and_delete() {
        let store = memory_store().await;
        let binding = ContactBinding {
            aor: "bob".to_string(),
            contact: "<sip:bob@127.0.0.1:6000>".to_string(),
            transport: Transport::Udp,
            source: "127.0.0.1:6000".parse().expect("source"),
            expires: 300,
            registered_at: at(1_700_000_100),
        };
        store
            .save_registration(&binding)
            .await
            .expect("save registration");
        assert_eq!(
            store
                .load_registrations()
                .await
                .expect("load registrations"),
            vec![binding.clone()]
        );
        let mut updated = binding.clone();
        updated.expires = 120;
        updated.registered_at = at(1_700_000_200);
        store
            .save_registration(&updated)
            .await
            .expect("update registration");
        assert_eq!(
            store.load_registrations().await.expect("load updated"),
            vec![updated.clone()]
        );
        store
            .delete_registration("bob", "<sip:bob@127.0.0.1:6000>")
            .await
            .expect("delete registration");
        assert!(store
            .load_registrations()
            .await
            .expect("empty registrations")
            .is_empty());
        store
            .save_registration(&binding)
            .await
            .expect("re-save registration");
        store
            .delete_registrations_for_aor("bob")
            .await
            .expect("delete aor registrations");
        assert!(store
            .load_registrations()
            .await
            .expect("empty after aor delete")
            .is_empty());

        let dialog = DialogRecord {
            call_id: "call-dialog-1".to_string(),
            local_tag: "local-1".to_string(),
            remote_tag: Some("remote-1".to_string()),
            role: DialogRole::Uas,
            state: CallState::Established,
            local_cseq: 2,
            remote_cseq: Some(3),
            target: Some("sip:bob@127.0.0.1:6000".to_string()),
            remote_addr: "127.0.0.1:6000".to_string(),
            peer_key: "call-dialog-1;local-2".to_string(),
            route_target: Some("bob".to_string()),
            record_file: Some("recordings/call.wav".to_string()),
            updated_at: at(1_700_000_300),
        };
        store.save_dialog(&dialog).await.expect("save dialog");
        assert_eq!(
            store.dialogs().await.expect("dialogs"),
            vec![dialog.clone()]
        );
        let mut updated_dialog = dialog.clone();
        updated_dialog.state = CallState::Terminated;
        updated_dialog.peer_key.clear();
        updated_dialog.updated_at = at(1_700_000_400);
        store
            .save_dialog(&updated_dialog)
            .await
            .expect("update dialog");
        assert_eq!(
            store.dialogs().await.expect("updated dialogs"),
            vec![updated_dialog]
        );
        store
            .delete_dialog("call-dialog-1", "local-1")
            .await
            .expect("delete dialog");
        assert!(store.dialogs().await.expect("empty dialogs").is_empty());
    }

    #[tokio::test]
    async fn encrypts_sensitive_fields_at_rest_and_decrypts_on_read() {
        use crate::field_crypto::FieldCipher;
        let cipher = Arc::new(FieldCipher::from_secret("field-test-key").expect("cipher"));
        let store = memory_store().await.with_cipher(Some(cipher));
        assert!(store.encrypted());
        let call_id = call_uuid("call-enc-1");
        let mut metadata = HashMap::new();
        metadata.insert("call_ref".to_string(), "call-enc-1".to_string());
        let start = Cdr {
            id: Uuid::new_v4(),
            call_id,
            linked_id: None,
            event_type: CdrEventType::Start,
            timestamp: at(1_700_000_000),
            from: "alice-secret".to_string(),
            to: "bob-secret".to_string(),
            from_name: Some("Alice Secret".to_string()),
            to_name: Some("Bob Secret".to_string()),
            direction: CallDirection::Inbound,
            queue_id: None,
            agent_id: None,
            duration_secs: 0,
            billable_secs: 0,
            hold_time_secs: 0,
            talk_time_secs: 0,
            wrap_up_time_secs: 0,
            ring_time_secs: 0,
            wait_time_secs: 0,
            disconnection_cause: DisconnectCause::NormalClearing,
            recording_path: Some("recordings/secret-name.wav".to_string()),
            metadata: metadata.clone(),
        };
        store.save_cdr(&start).await.expect("save cdr");
        let mut extra = HashMap::new();
        extra.insert("digit".to_string(), "7".to_string());
        extra.insert("call_ref".to_string(), "call-enc-1".to_string());
        let event = CelEvent {
            id: Uuid::new_v4(),
            call_id,
            event_time: at(1_700_000_010),
            event_type: CelEventType::DTMF,
            channel: "SIP/alice-secret".to_string(),
            channel_state: ChannelState::Up,
            application: Some("DTMF".to_string()),
            application_data: Some("7".to_string()),
            extra: extra.clone(),
        };
        store.save_cel(&event).await.expect("save cel");
        let recording = RecordingRecord {
            id: Uuid::new_v4(),
            call_id,
            path: "recordings/secret-name.wav".to_string(),
            mode: "mono".to_string(),
            format: "wav".to_string(),
            started_at: at(1_700_000_020),
            duration_secs: None,
        };
        store
            .save_recording(&recording)
            .await
            .expect("save recording");
        let transcript = TranscriptRecord {
            id: Uuid::new_v4(),
            call_id,
            session_id: Some("session-secret".to_string()),
            source: "live".to_string(),
            source_path: Some("recordings/secret-name.wav".to_string()),
            text: "very secret words".to_string(),
            is_final: true,
            confidence: 0.9,
            created_at: at(1_700_000_030),
        };
        store
            .save_transcript(&transcript)
            .await
            .expect("save transcript");

        assert_eq!(
            store.cdrs_for_call_ref("call-enc-1").await.expect("cdrs"),
            vec![start.clone()]
        );
        assert_eq!(
            store.cel_for_call_ref("call-enc-1").await.expect("cel"),
            vec![event]
        );
        assert_eq!(
            store
                .recordings_for_call_ref("call-enc-1")
                .await
                .expect("recordings"),
            vec![recording]
        );
        assert_eq!(
            store
                .transcripts_for_call_ref("call-enc-1")
                .await
                .expect("transcripts"),
            vec![transcript.clone()]
        );

        let StoreBackend::Sqlite(pool) = &store.backend else {
            panic!("expected sqlite backend");
        };
        let cdr_raw: String = sqlx::query_scalar("SELECT data FROM cdr LIMIT 1")
            .fetch_one(pool)
            .await
            .expect("raw cdr");
        assert!(!cdr_raw.contains("alice-secret"));
        assert!(!cdr_raw.contains("bob-secret"));
        assert!(cdr_raw.contains("enc:v1:"));
        let cel_raw: String = sqlx::query_scalar("SELECT data FROM cel LIMIT 1")
            .fetch_one(pool)
            .await
            .expect("raw cel");
        assert!(!cel_raw.contains("alice-secret"));
        assert!(cel_raw.contains("enc:v1:"));
        let path_raw: String = sqlx::query_scalar("SELECT path FROM recordings LIMIT 1")
            .fetch_one(pool)
            .await
            .expect("raw recording path");
        assert!(!path_raw.contains("secret-name"));
        assert!(path_raw.starts_with("enc:v1:"));
        let text_raw: String = sqlx::query_scalar("SELECT text FROM transcripts LIMIT 1")
            .fetch_one(pool)
            .await
            .expect("raw transcript text");
        assert!(!text_raw.contains("secret words"));
        assert!(text_raw.starts_with("enc:v1:"));
        let source_raw: Option<String> =
            sqlx::query_scalar("SELECT source_path FROM transcripts LIMIT 1")
                .fetch_one(pool)
                .await
                .expect("raw transcript source path");
        assert!(source_raw.expect("source path").starts_with("enc:v1:"));

        // Legacy plaintext rows remain readable when a key is configured.
        let legacy_call = call_uuid("call-legacy");
        let legacy = Cdr {
            id: Uuid::new_v4(),
            call_id: legacy_call,
            from: "legacy-from".to_string(),
            to: "legacy-to".to_string(),
            ..start
        };
        let data = serde_json::to_string(&legacy).expect("legacy json");
        sqlx::query(
            "INSERT INTO cdr (id, call_id, event_type, timestamp, data) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(legacy.id.to_string())
        .bind(legacy_call.to_string())
        .bind("Start")
        .bind(unix_nanos(legacy.timestamp))
        .bind(&data)
        .execute(pool)
        .await
        .expect("insert legacy cdr");
        assert_eq!(
            store
                .cdrs_for_call_ref("call-legacy")
                .await
                .expect("legacy cdr readable"),
            vec![legacy]
        );
    }

    #[tokio::test]
    async fn wrong_encryption_key_fails_to_read_ciphertext() {
        use crate::field_crypto::FieldCipher;
        let dir = std::env::temp_dir().join(format!("rusterisk-store-cipher-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let url = format!("sqlite://{}", dir.join("pbx.db").display());
        let store = Store::connect(&url)
            .await
            .expect("connect")
            .with_cipher(Some(Arc::new(
                FieldCipher::from_secret("key-a").expect("cipher"),
            )));
        store.migrate().await.expect("migrate");
        store
            .save_transcript(&TranscriptRecord {
                id: Uuid::new_v4(),
                call_id: call_uuid("call-enc-1"),
                session_id: None,
                source: "live".to_string(),
                source_path: None,
                text: "hidden".to_string(),
                is_final: true,
                confidence: 0.9,
                created_at: at(1),
            })
            .await
            .expect("save");
        store.close().await;

        let wrong = Store::connect(&url)
            .await
            .expect("reconnect")
            .with_cipher(Some(Arc::new(
                FieldCipher::from_secret("key-b").expect("wrong cipher"),
            )));
        let error = wrong
            .transcripts_for_call_ref("call-enc-1")
            .await
            .expect_err("wrong key rejected");
        assert!(matches!(error, StoreError::Crypto(_)), "got {error:?}");
        wrong.close().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn cluster_nodes_locations_transfers_and_leases() {
        use crate::cluster::{ClusterLocation, ClusterNode, CDR_WRITER_LEASE};
        let store = memory_store().await;
        let node_a = ClusterNode {
            node_id: "node-a".to_string(),
            address: "10.0.0.1:5060".to_string(),
            role: "active".to_string(),
            last_seen: at(100),
        };
        let node_b = ClusterNode {
            node_id: "node-b".to_string(),
            address: "10.0.0.2:5060".to_string(),
            role: "standby".to_string(),
            last_seen: at(100),
        };
        store.upsert_cluster_node(&node_a).await.expect("node-a");
        store.upsert_cluster_node(&node_b).await.expect("node-b");
        assert_eq!(
            store.cluster_nodes().await.expect("nodes"),
            vec![node_a.clone(), node_b.clone()]
        );
        assert!(node_a.is_active(at(110), Duration::from_secs(15)));
        assert!(!node_a.is_active(at(130), Duration::from_secs(15)));
        store
            .remove_cluster_node("node-b")
            .await
            .expect("remove node");
        assert_eq!(store.cluster_nodes().await.expect("nodes").len(), 1);

        let location = ClusterLocation {
            kind: "endpoint".to_string(),
            key: "bob".to_string(),
            node_id: "node-a".to_string(),
            detail: "<sip:bob@10.0.0.1:6000>".to_string(),
            updated_at: at(101),
        };
        store
            .set_cluster_location(&location)
            .await
            .expect("set location");
        assert_eq!(
            store
                .cluster_location("endpoint", "bob")
                .await
                .expect("location"),
            Some(location.clone())
        );
        assert_eq!(
            store.cluster_locations().await.expect("locations"),
            vec![location]
        );
        store
            .delete_cluster_location_for_node("endpoint", "bob", "node-b")
            .await
            .expect("wrong node delete");
        assert!(store
            .cluster_location("endpoint", "bob")
            .await
            .expect("still present")
            .is_some());
        store
            .delete_cluster_location_for_node("endpoint", "bob", "node-a")
            .await
            .expect("delete location");
        assert!(store
            .cluster_location("endpoint", "bob")
            .await
            .expect("deleted")
            .is_none());

        let call_location = ClusterLocation {
            kind: "call".to_string(),
            key: "call-cluster-1".to_string(),
            node_id: "node-a".to_string(),
            detail: "local-1".to_string(),
            updated_at: at(102),
        };
        store
            .set_cluster_location(&call_location)
            .await
            .expect("set call location");
        let transfer = store
            .create_cluster_transfer("call-cluster-1", "node-a", "node-b")
            .await
            .expect("create transfer");
        assert_eq!(transfer.status, "pending");
        assert_eq!(transfer.from_node, "node-a");
        assert_eq!(transfer.to_node, "node-b");
        assert_eq!(
            store
                .pending_cluster_transfers("node-b")
                .await
                .expect("pending"),
            vec![transfer.clone()]
        );
        let duplicate = store
            .create_cluster_transfer("call-cluster-1", "node-a", "node-b")
            .await
            .expect("idempotent pending transfer");
        assert_eq!(duplicate.id, transfer.id);
        assert!(!store
            .accept_cluster_transfer(&transfer.id, "node-a")
            .await
            .expect("wrong node cannot accept"));
        assert!(store
            .accept_cluster_transfer(&transfer.id, "node-b")
            .await
            .expect("accept transfer"));
        assert_eq!(
            store
                .cluster_location("call", "call-cluster-1")
                .await
                .expect("call location")
                .expect("exists")
                .node_id,
            "node-b"
        );
        assert!(store
            .pending_cluster_transfers("node-b")
            .await
            .expect("pending after accept")
            .is_empty());
        assert!(store
            .complete_cluster_transfer(&transfer.id)
            .await
            .expect("complete transfer"));
        assert_eq!(
            store.cluster_transfers().await.expect("transfers")[0].status,
            "completed"
        );

        let lease_ttl = Duration::from_millis(80);
        assert!(store
            .acquire_cluster_lease(CDR_WRITER_LEASE, "node-a", lease_ttl)
            .await
            .expect("acquire lease"));
        assert_eq!(
            store
                .cluster_lease_holder(CDR_WRITER_LEASE)
                .await
                .expect("lease holder")
                .as_deref(),
            Some("node-a")
        );
        assert!(store
            .acquire_cluster_lease(CDR_WRITER_LEASE, "node-a", lease_ttl)
            .await
            .expect("same holder renews"));
        assert!(!store
            .acquire_cluster_lease(CDR_WRITER_LEASE, "node-b", lease_ttl)
            .await
            .expect("other holder refused"));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(store
            .acquire_cluster_lease(CDR_WRITER_LEASE, "node-b", lease_ttl)
            .await
            .expect("expired lease takeover"));
        assert_eq!(
            store
                .cluster_lease_holder(CDR_WRITER_LEASE)
                .await
                .expect("new holder")
                .as_deref(),
            Some("node-b")
        );
        store
            .release_cluster_lease(CDR_WRITER_LEASE, "node-b")
            .await
            .expect("release lease");
        assert!(store
            .cluster_lease_holder(CDR_WRITER_LEASE)
            .await
            .expect("released")
            .is_none());
    }

    #[test]
    fn call_uuid_is_deterministic() {
        let first = call_uuid("call-abc@host");
        let second = call_uuid("call-abc@host");
        let other = call_uuid("call-xyz@host");
        assert_eq!(first, second);
        assert_ne!(first, other);
    }

    #[tokio::test]
    async fn migrate_is_idempotent_and_endpoints_roundtrip() {
        let store = memory_store().await;
        store.migrate().await.expect("second migrate is idempotent");
        assert_eq!(store.backend(), Backend::Sqlite);

        let mut endpoint = Endpoint::new("ep-db");
        endpoint.aors = vec!["1001".to_string(), "1002".to_string()];
        endpoint.auths = vec!["auth-1".to_string()];
        endpoint.transport = Some(Transport::Tls);
        endpoint.context = Some("internal".to_string());
        endpoint.caller_id = Some("<sip:1001@pbx.example>".to_string());
        endpoint.codecs = vec!["opus".to_string(), "ulaw".to_string()];
        store
            .upsert_endpoint(&endpoint)
            .await
            .expect("insert endpoint");

        let loaded = store.endpoints().await.expect("list endpoints");
        assert_eq!(loaded, vec![endpoint.clone()]);

        endpoint.context = Some("support".to_string());
        endpoint.codecs = vec!["ulaw".to_string()];
        endpoint.transport = None;
        store
            .upsert_endpoint(&endpoint)
            .await
            .expect("update endpoint");

        let loaded = store.endpoints().await.expect("list endpoints");
        assert_eq!(loaded, vec![endpoint]);
    }

    #[tokio::test]
    async fn cdr_roundtrip_preserves_fields_and_orders_by_timestamp() {
        let store = memory_store().await;
        let call_id = call_uuid("call-cdr-1");
        let mut metadata = HashMap::new();
        metadata.insert("call_ref".to_string(), "call-cdr-1".to_string());
        metadata.insert("tenant".to_string(), "acme".to_string());

        let start = Cdr {
            id: Uuid::new_v4(),
            call_id,
            linked_id: None,
            event_type: CdrEventType::Start,
            timestamp: at(1_700_000_000),
            from: "1001".to_string(),
            to: "2000".to_string(),
            from_name: Some("Alice".to_string()),
            to_name: None,
            direction: CallDirection::Inbound,
            queue_id: Some(QueueId::new()),
            agent_id: Some(AgentId::new()),
            duration_secs: 0,
            billable_secs: 0,
            hold_time_secs: 0,
            talk_time_secs: 0,
            wrap_up_time_secs: 0,
            ring_time_secs: 0,
            wait_time_secs: 5,
            disconnection_cause: DisconnectCause::Unknown,
            recording_path: None,
            metadata: metadata.clone(),
        };
        let end = Cdr {
            id: Uuid::new_v4(),
            call_id,
            event_type: CdrEventType::End,
            timestamp: at(1_700_000_060),
            duration_secs: 60,
            billable_secs: 42,
            talk_time_secs: 42,
            hold_time_secs: 3,
            ring_time_secs: 4,
            disconnection_cause: DisconnectCause::NormalClearing,
            recording_path: Some("recordings/call-cdr-1.wav".to_string()),
            ..start.clone()
        };

        store.save_cdr(&end).await.expect("insert end CDR");
        store.save_cdr(&start).await.expect("insert start CDR");

        let loaded = store.cdrs_for_call(&call_id).await.expect("cdrs");
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0], start, "earlier timestamp sorts first");
        assert_eq!(loaded[1], end);
        let by_ref = store
            .cdrs_for_call_ref("call-cdr-1")
            .await
            .expect("cdrs by ref");
        assert_eq!(by_ref, loaded);
    }

    #[tokio::test]
    async fn cel_roundtrip_preserves_fields() {
        let store = memory_store().await;
        let call_id = call_uuid("call-cel-1");
        let mut extra = HashMap::new();
        extra.insert("digit".to_string(), "5".to_string());
        extra.insert("duration_ms".to_string(), "160".to_string());
        let event = CelEvent {
            id: Uuid::new_v4(),
            call_id,
            event_time: at(1_700_000_010),
            event_type: CelEventType::DTMF,
            channel: "SIP/alice-00000001".to_string(),
            channel_state: ChannelState::Up,
            application: Some("DTMF".to_string()),
            application_data: Some("5".to_string()),
            extra: extra.clone(),
        };
        store.save_cel(&event).await.expect("insert CEL");

        let loaded = store.cel_for_call(&call_id).await.expect("cel");
        assert_eq!(loaded, vec![event]);
        let by_ref = store
            .cel_for_call_ref("call-cel-1")
            .await
            .expect("cel by ref");
        assert_eq!(by_ref.len(), 1);
    }

    #[tokio::test]
    async fn recording_roundtrip_preserves_fields() {
        let store = memory_store().await;
        let call_id = call_uuid("call-rec-1");
        let recording = RecordingRecord {
            id: Uuid::new_v4(),
            call_id,
            path: "recordings/call-rec-1.wav".to_string(),
            mode: "stereo".to_string(),
            format: "wav".to_string(),
            started_at: at(1_700_000_020),
            duration_secs: None,
        };
        store
            .save_recording(&recording)
            .await
            .expect("insert recording");

        let loaded = store
            .recordings_for_call(&call_id)
            .await
            .expect("recordings");
        assert_eq!(loaded, vec![recording.clone()]);

        let updated = RecordingRecord {
            duration_secs: Some(30),
            ..recording
        };
        store
            .save_recording(&updated)
            .await
            .expect("update recording");
        let loaded = store
            .recordings_for_call_ref("call-rec-1")
            .await
            .expect("recordings by ref");
        assert_eq!(loaded, vec![updated]);
    }
}
