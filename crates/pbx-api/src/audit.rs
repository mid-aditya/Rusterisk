use std::fs::OpenOptions;
use std::io;
use std::path::Path;

use axum::http::{Method, StatusCode};
use serde::Serialize;
use tokio::fs::File;
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;

pub struct AuditLog {
    file: Mutex<File>,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AuditAction {
    Login,
    AccessDenied,
    RestWrite,
}

#[derive(Serialize)]
struct AuditRecord {
    occurred_at: String,
    action: AuditAction,
    actor: Option<String>,
    method: &'static str,
    route: &'static str,
    status: u16,
}

impl AuditLog {
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(path)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "audit log must be a regular file",
            ));
        }
        Ok(Self {
            file: Mutex::new(File::from_std(file)),
        })
    }

    pub(crate) async fn record(
        &self,
        action: AuditAction,
        actor: Option<&str>,
        method: &Method,
        route: &'static str,
        status: StatusCode,
    ) {
        let method = match *method {
            Method::GET => "GET",
            Method::HEAD => "HEAD",
            Method::POST => "POST",
            Method::PUT => "PUT",
            Method::PATCH => "PATCH",
            Method::DELETE => "DELETE",
            Method::OPTIONS => "OPTIONS",
            _ => "OTHER",
        };
        let entry = AuditRecord {
            occurred_at: chrono::Utc::now().to_rfc3339(),
            action,
            actor: actor.map(|value| value.chars().take(128).collect()),
            method,
            route,
            status: status.as_u16(),
        };
        if let Err(error) = self.append(&entry).await {
            tracing::warn!(%error, "console audit event could not be written");
        }
    }

    async fn append(&self, entry: &AuditRecord) -> io::Result<()> {
        let mut line = serde_json::to_vec(entry)?;
        line.push(b'\n');
        let mut file = self.file.lock().await;
        file.write_all(&line).await?;
        file.flush().await
    }
}
