//! Backup and restore of SQLite storage, recordings and configuration.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use pbx_acd::{sqlite_file_path, Backend, Store};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::config::Config;

#[derive(Debug, Error)]
pub enum BackupError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("storage error: {0}")]
    Storage(#[from] pbx_acd::StoreError),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid backup: {0}")]
    Invalid(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupManifest {
    pub version: String,
    pub created_at: u64,
    pub storage: String,
    pub database_file: Option<String>,
    pub recordings_included: bool,
    pub files: Vec<BackupFile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupFile {
    pub path: String,
    pub size: u64,
}

#[derive(Debug, Clone)]
pub struct BackupSummary {
    pub directory: PathBuf,
    pub files: usize,
    pub database: bool,
    pub recordings: usize,
}

#[derive(Debug, Clone)]
pub struct RestoreSummary {
    pub database: bool,
    pub recordings: usize,
    pub files: usize,
}

pub async fn create_backup(
    config: &Config,
    config_path: Option<&Path>,
    out_dir: &Path,
) -> Result<BackupSummary, BackupError> {
    if out_dir.exists() {
        if fs::read_dir(out_dir)?.next().is_some() {
            return Err(BackupError::Invalid(format!(
                "output directory is not empty: {}",
                out_dir.display()
            )));
        }
    } else {
        fs::create_dir_all(out_dir)?;
    }

    let mut files = Vec::new();
    let mut database_file = None;
    let mut storage_kind = "none".to_string();

    if let Some(url) = &config.storage.url {
        let backend =
            Backend::from_url(url).map_err(|error| BackupError::Invalid(error.to_string()))?;
        match backend {
            Backend::Sqlite => {
                if url.contains(":memory:") {
                    return Err(BackupError::Invalid(
                        "cannot back up in-memory SQLite storage".to_string(),
                    ));
                }
                storage_kind = "sqlite".to_string();
                let store = Store::connect(url).await?;
                let target = out_dir.join("storage.db");
                store.backup_sqlite_to(&target).await?;
                store.close().await;
                database_file = Some("storage.db".to_string());
                files.push(file_entry(out_dir, &target)?);
            }
            Backend::Postgres => {
                return Err(BackupError::Invalid(
                    "PostgreSQL backup is not supported by `pbx-server backup`; use pg_dump"
                        .to_string(),
                ));
            }
        }
    }

    let mut recordings_included = false;
    let mut recordings_count = 0;
    if let Some(dir) = &config.dialplan.recordings_dir {
        let source = Path::new(dir);
        if source.is_dir() {
            recordings_included = true;
            let target = out_dir.join("recordings");
            recordings_count = copy_dir_recursive(source, &target)?;
            collect_files(out_dir, &target, &mut files)?;
        }
    }

    if let Some(path) = config_path {
        if path.is_file() {
            let target = out_dir.join("config.toml");
            fs::copy(path, &target)?;
            files.push(file_entry(out_dir, &target)?);
        }
    }

    let manifest = BackupManifest {
        version: env!("CARGO_PKG_VERSION").to_string(),
        created_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0),
        storage: storage_kind,
        database_file,
        recordings_included,
        files,
    };
    fs::write(
        out_dir.join("manifest.json"),
        serde_json::to_vec_pretty(&manifest)?,
    )?;

    Ok(BackupSummary {
        directory: out_dir.to_path_buf(),
        files: manifest.files.len(),
        database: manifest.database_file.is_some(),
        recordings: recordings_count,
    })
}

pub async fn restore_backup(
    config: &Config,
    from_dir: &Path,
) -> Result<RestoreSummary, BackupError> {
    let manifest_path = from_dir.join("manifest.json");
    let manifest: BackupManifest = serde_json::from_slice(&fs::read(&manifest_path)?)?;

    let mut database = false;
    if let Some(db_file) = &manifest.database_file {
        let url = config.storage.url.as_deref().ok_or_else(|| {
            BackupError::Invalid(
                "backup contains a database but [storage] url is not configured".to_string(),
            )
        })?;
        let backend =
            Backend::from_url(url).map_err(|error| BackupError::Invalid(error.to_string()))?;
        if backend != Backend::Sqlite {
            return Err(BackupError::Invalid(
                "PostgreSQL restore is not supported by `pbx-server restore`; use pg_restore"
                    .to_string(),
            ));
        }
        let target = sqlite_file_path(url).ok_or_else(|| {
            BackupError::Invalid("SQLite storage URL has no file path".to_string())
        })?;
        if let Some(parent) = target.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        fs::copy(from_dir.join(db_file), &target)?;
        database = true;
    }

    let mut recordings = 0;
    if manifest.recordings_included {
        let source = from_dir.join("recordings");
        let target_dir = config.dialplan.recordings_dir.as_deref().ok_or_else(|| {
            BackupError::Invalid(
                "backup contains recordings but [dialplan] recordings_dir is not configured"
                    .to_string(),
            )
        })?;
        recordings = copy_dir_recursive(&source, Path::new(target_dir))?;
    }

    Ok(RestoreSummary {
        database,
        recordings,
        files: manifest.files.len(),
    })
}

fn file_entry(root: &Path, path: &Path) -> Result<BackupFile, BackupError> {
    let relative = path
        .strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/");
    let size = fs::metadata(path)?.len();
    Ok(BackupFile {
        path: relative,
        size,
    })
}

fn collect_files(root: &Path, dir: &Path, files: &mut Vec<BackupFile>) -> Result<(), BackupError> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            collect_files(root, &path, files)?;
        } else if path.is_file() {
            files.push(file_entry(root, &path)?);
        }
    }
    Ok(())
}

fn copy_dir_recursive(source: &Path, target: &Path) -> Result<usize, BackupError> {
    fs::create_dir_all(target)?;
    let mut copied = 0;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let path = entry.path();
        let destination = target.join(entry.file_name());
        if path.is_dir() {
            copied += copy_dir_recursive(&path, &destination)?;
        } else if path.is_file() {
            if let Some(parent) = destination.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(&path, &destination)?;
            copied += 1;
        }
    }
    Ok(copied)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pbx_core::Endpoint;

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("rusterisk-{tag}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn sqlite_config(db_path: &Path, recordings: &Path) -> Config {
        let mut config = Config::default();
        config.storage.url = Some(format!("sqlite://{}", db_path.display()));
        config.dialplan.recordings_dir = Some(recordings.display().to_string());
        config
    }

    #[tokio::test]
    async fn backup_and_restore_sqlite_database_recordings_and_config() {
        let root = temp_dir("backup");
        let db_path = root.join("pbx.db");
        let recordings = root.join("recordings");
        fs::create_dir_all(&recordings).expect("recordings dir");
        fs::write(recordings.join("call-1.wav"), b"RIFF-test-wav").expect("recording file");
        let config_path = root.join("config.toml");
        fs::write(&config_path, "[sip]\nbind = \"0.0.0.0:5060\"\n").expect("config file");
        let config = sqlite_config(&db_path, &recordings);

        let store = Store::connect(config.storage.url.as_deref().expect("url"))
            .await
            .expect("connect store");
        store.migrate().await.expect("migrate");
        let endpoint = Endpoint::new("ep-restored");
        store
            .upsert_endpoint(&endpoint)
            .await
            .expect("insert endpoint");
        store.close().await;

        let backup_dir = root.join("backup-out");
        let summary = create_backup(&config, Some(&config_path), &backup_dir)
            .await
            .expect("create backup");
        assert!(summary.database);
        assert_eq!(summary.recordings, 1);
        assert!(backup_dir.join("manifest.json").is_file());
        assert!(backup_dir.join("storage.db").is_file());
        assert!(backup_dir.join("recordings").join("call-1.wav").is_file());
        assert!(backup_dir.join("config.toml").is_file());

        fs::remove_file(&db_path).expect("remove original db");
        fs::remove_dir_all(&recordings).expect("remove original recordings");

        let restored = restore_backup(&config, &backup_dir)
            .await
            .expect("restore backup");
        assert!(restored.database);
        assert_eq!(restored.recordings, 1);
        assert!(db_path.is_file());
        assert!(recordings.join("call-1.wav").is_file());

        let reopened = Store::connect(config.storage.url.as_deref().expect("url"))
            .await
            .expect("reopen restored store");
        assert_eq!(
            reopened.endpoints().await.expect("endpoints"),
            vec![endpoint]
        );
        reopened.close().await;
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn backup_rejects_non_empty_output_and_postgres_storage() {
        let root = temp_dir("backup-errors");
        let config = sqlite_config(&root.join("pbx.db"), &root.join("recordings"));
        let out = root.join("out");
        fs::create_dir_all(&out).expect("out dir");
        fs::write(out.join("existing.txt"), b"x").expect("existing file");
        let error = create_backup(&config, None, &out)
            .await
            .expect_err("non-empty output rejected");
        assert!(error.to_string().contains("not empty"));

        let mut memory = Config::default();
        memory.storage.url = Some("sqlite::memory:".to_string());
        let error = create_backup(&memory, None, &root.join("memory-out"))
            .await
            .expect_err("in-memory backup rejected");
        assert!(error.to_string().contains("in-memory"));

        let mut pg = Config::default();
        pg.storage.url = Some("postgres://user:pass@localhost/pbx".to_string());
        let error = create_backup(&pg, None, &root.join("pg-out"))
            .await
            .expect_err("postgres backup rejected");
        assert!(error.to_string().contains("pg_dump"));
        let _ = fs::remove_dir_all(root);
    }
}
