use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::SystemTime;

use rustls::pki_types::{
    CertificateDer, PrivateKeyDer, PrivatePkcs1KeyDer, PrivatePkcs8KeyDer, PrivateSec1KeyDer,
};
use rustls::ServerConfig;
use tokio::net::TcpStream;
use tokio_rustls::{server::TlsStream, TlsAcceptor};

use crate::error::SipError;

pub fn load_server_config(
    cert_path: &Path,
    key_path: &Path,
) -> Result<Arc<ServerConfig>, SipError> {
    let mut cert_reader = BufReader::new(File::open(cert_path)?);
    let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut cert_reader)?
        .into_iter()
        .map(CertificateDer::from)
        .collect();
    if certs.is_empty() {
        return Err(SipError::Transport(format!(
            "no certificates found in `{}`",
            cert_path.display()
        )));
    }
    let key = load_private_key(key_path)?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| SipError::Transport(format!("invalid TLS versions: {error}")))?;
    let config = builder
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|error| SipError::Transport(format!("invalid TLS certificate/key: {error}")))?;
    Ok(Arc::new(config))
}

fn load_private_key(key_path: &Path) -> Result<PrivateKeyDer<'static>, SipError> {
    let mut reader = BufReader::new(File::open(key_path)?);
    if let Some(key) = rustls_pemfile::pkcs8_private_keys(&mut reader)?
        .into_iter()
        .next()
    {
        return Ok(PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key)));
    }
    let mut reader = BufReader::new(File::open(key_path)?);
    if let Some(key) = rustls_pemfile::rsa_private_keys(&mut reader)?
        .into_iter()
        .next()
    {
        return Ok(PrivateKeyDer::Pkcs1(PrivatePkcs1KeyDer::from(key)));
    }
    let mut reader = BufReader::new(File::open(key_path)?);
    if let Some(key) = rustls_pemfile::ec_private_keys(&mut reader)?
        .into_iter()
        .next()
    {
        return Ok(PrivateKeyDer::Sec1(PrivateSec1KeyDer::from(key)));
    }
    Err(SipError::Transport(format!(
        "no private key found in `{}`",
        key_path.display()
    )))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: Option<SystemTime>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    cert: FileStamp,
    key: FileStamp,
}

fn stamp_file(path: &Path) -> Result<FileStamp, SipError> {
    let meta = std::fs::metadata(path)?;
    Ok(FileStamp {
        len: meta.len(),
        modified: meta.modified().ok(),
    })
}

pub struct ReloadableTlsAcceptor {
    cert_path: PathBuf,
    key_path: PathBuf,
    current: RwLock<Arc<ServerConfig>>,
    stamp: RwLock<Stamp>,
}

impl ReloadableTlsAcceptor {
    pub fn from_files(
        cert_path: impl Into<PathBuf>,
        key_path: impl Into<PathBuf>,
    ) -> Result<Self, SipError> {
        let cert_path = cert_path.into();
        let key_path = key_path.into();
        let config = load_server_config(&cert_path, &key_path)?;
        let stamp = Stamp {
            cert: stamp_file(&cert_path)?,
            key: stamp_file(&key_path)?,
        };
        Ok(Self {
            cert_path,
            key_path,
            current: RwLock::new(config),
            stamp: RwLock::new(stamp),
        })
    }

    pub fn config(&self) -> Arc<ServerConfig> {
        match self.current.read() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    fn read_stamp(&self) -> Stamp {
        match self.stamp.read() {
            Ok(guard) => *guard,
            Err(poisoned) => *poisoned.into_inner(),
        }
    }

    fn files_stamp(&self) -> Result<Stamp, SipError> {
        Ok(Stamp {
            cert: stamp_file(&self.cert_path)?,
            key: stamp_file(&self.key_path)?,
        })
    }

    pub fn reload(&self) -> Result<(), SipError> {
        let stamp = self.files_stamp()?;
        let config = load_server_config(&self.cert_path, &self.key_path)?;
        match self.current.write() {
            Ok(mut guard) => *guard = config,
            Err(poisoned) => *poisoned.into_inner() = config,
        }
        match self.stamp.write() {
            Ok(mut guard) => *guard = stamp,
            Err(poisoned) => *poisoned.into_inner() = stamp,
        }
        Ok(())
    }

    pub fn reload_if_changed(&self) -> Result<bool, SipError> {
        let stamp = self.files_stamp()?;
        if stamp == self.read_stamp() {
            return Ok(false);
        }
        self.reload()?;
        Ok(true)
    }

    pub async fn accept(&self, stream: TcpStream) -> Result<TlsStream<TcpStream>, SipError> {
        if let Err(error) = self.reload_if_changed() {
            tracing::warn!(error = %error, cert = %self.cert_path.display(), "TLS certificate reload failed; keeping previous certificate");
        }
        let acceptor = TlsAcceptor::from(self.config());
        acceptor
            .accept(stream)
            .await
            .map_err(|error| SipError::Transport(format!("TLS handshake failed: {error}")))
    }
}
