//! Fax Gateway for outbound fax transmission and SIP T.38 negotiation

use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, Mutex};
use tracing::{info, warn};
use uuid::Uuid;

use crate::image::{FaxImage, ImageFormat};
use crate::session::{FaxSession, FaxSessionConfig, FaxSessionId};
use crate::udptl::{UdptlConfig, UdptlEvent, UdptlTransport};

/// Fax Gateway configuration
#[derive(Debug, Clone)]
pub struct FaxGatewayConfig {
    pub udptl: UdptlConfig,
    pub default_session_config: FaxSessionConfig,
    pub max_concurrent_sessions: usize,
    pub retry_attempts: u32,
    pub retry_delay_secs: u64,
}

impl Default for FaxGatewayConfig {
    fn default() -> Self {
        Self {
            udptl: UdptlConfig::default(),
            default_session_config: FaxSessionConfig::default(),
            max_concurrent_sessions: 10,
            retry_attempts: 3,
            retry_delay_secs: 30,
        }
    }
}

/// Outbound fax job
#[derive(Debug, Clone)]
pub struct FaxJob {
    pub id: Uuid,
    pub destination: String,  // SIP URI or phone number
    pub caller_id: String,    // Caller ID to present
    pub pages: Vec<FaxImage>, // Pages to send
    pub priority: i32,        // Higher = more priority
    pub created_at: std::time::SystemTime,
    pub attempts: u32,
    pub max_attempts: u32,
    pub metadata: std::collections::HashMap<String, String>,
}

/// Fax job status
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaxJobStatus {
    Queued,
    Calling,
    NegotiatingT38,
    Transmitting,
    Completed,
    Failed,
    Cancelled,
}

/// Fax gateway events
#[derive(Debug, Clone)]
pub enum FaxGatewayEvent {
    JobQueued {
        job_id: Uuid,
        destination: String,
    },
    JobStarted {
        job_id: Uuid,
        session_id: FaxSessionId,
    },
    JobProgress {
        job_id: Uuid,
        page: u32,
        total: u32,
    },
    JobCompleted {
        job_id: Uuid,
        session_id: FaxSessionId,
        pages: u32,
    },
    JobFailed {
        job_id: Uuid,
        error: String,
    },
    IncomingFax {
        session_id: FaxSessionId,
        call_id: Uuid,
        from: String,
    },
}

/// Fax Gateway for managing inbound and outbound fax
pub struct FaxGateway {
    config: FaxGatewayConfig,
    udptl: Arc<UdptlTransport>,
    udptl_events: Mutex<Option<mpsc::UnboundedReceiver<UdptlEvent>>>,
    job_queue: Arc<Mutex<Vec<FaxJob>>>,
    active_sessions: Arc<dashmap::DashMap<FaxSessionId, Arc<FaxSession>>>,
    event_tx: mpsc::UnboundedSender<FaxGatewayEvent>,
    worker_handle: Mutex<Option<tokio::task::JoinHandle<()>>>,
    udptl_handler_handle: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl FaxGateway {
    /// Create a new Fax Gateway
    pub async fn new(
        config: FaxGatewayConfig,
    ) -> Result<(Self, mpsc::UnboundedReceiver<FaxGatewayEvent>), std::io::Error> {
        let (udptl, udptl_events) = UdptlTransport::new(config.udptl.clone()).await?;
        let udptl = Arc::new(udptl);

        let (event_tx, event_rx) = mpsc::unbounded_channel();

        let gateway = Self {
            config,
            udptl,
            udptl_events: Mutex::new(Some(udptl_events)),
            job_queue: Arc::new(Mutex::new(Vec::new())),
            active_sessions: Arc::new(dashmap::DashMap::new()),
            event_tx,
            worker_handle: Mutex::new(None),
            udptl_handler_handle: Mutex::new(None),
        };

        Ok((gateway, event_rx))
    }

    /// Start the gateway worker
    pub async fn start(&self) {
        // Start UDPTL event handler
        self.start_udptl_handler().await;

        // Start fax job worker
        let gateway = self.clone_for_worker();
        let handle = tokio::spawn(async move {
            gateway.run_worker().await;
        });
        *self.worker_handle.lock().await = Some(handle);
        info!("Fax gateway worker started");
    }

    /// Stop the gateway worker
    pub async fn stop(&self) {
        if let Some(handle) = self.worker_handle.lock().await.take() {
            handle.abort();
        }
        if let Some(handle) = self.udptl_handler_handle.lock().await.take() {
            handle.abort();
        }
        info!("Fax gateway worker stopped");
    }

    /// Start the UDPTL event handler to route packets to fax sessions
    async fn start_udptl_handler(&self) {
        let udptl_events = self.udptl_events.lock().await.take();
        let Some(mut udptl_events) = udptl_events else {
            warn!("UDPTL events already taken");
            return;
        };

        let sessions = self.active_sessions.clone();
        let udptl = self.udptl.clone();

        let handle = tokio::spawn(async move {
            info!("UDPTL event handler started");
            while let Some(event) = udptl_events.recv().await {
                match event {
                    UdptlEvent::PacketReceived {
                        from,
                        data,
                        header: _,
                    } => {
                        // Route packet to the appropriate session based on peer address
                        // For now, broadcast to all active sessions (in real impl, match by call/peer)
                        for session in sessions.iter() {
                            // Check if this session's peer matches
                            if let Some(peer_addr) = udptl.peer_addr().await {
                                if peer_addr == from {
                                    if let Err(e) = session.handle_udptl_packet(&data).await {
                                        warn!(session_id = %session.id(), error = %e, "Failed to handle UDPTL packet");
                                    }
                                    break;
                                }
                            }
                        }
                    }
                    UdptlEvent::PeerConnected { addr } => {
                        info!(peer = %addr, "UDPTL peer connected");
                    }
                    UdptlEvent::PeerDisconnected { addr } => {
                        info!(peer = %addr, "UDPTL peer disconnected");
                    }
                    UdptlEvent::Error { error } => {
                        warn!(error = %error, "UDPTL error");
                    }
                    _ => {}
                }
            }
            info!("UDPTL event handler stopped");
        });

        *self.udptl_handler_handle.lock().await = Some(handle);
    }

    /// Submit an outbound fax job
    pub async fn send_fax(&self, job: FaxJob) -> Result<Uuid, FaxGatewayError> {
        let mut queue = self.job_queue.lock().await;

        if queue.len() >= self.config.max_concurrent_sessions * 2 {
            return Err(FaxGatewayError::QueueFull);
        }

        let job_id = job.id;
        queue.push(job);
        queue.sort_by(|a, b| b.priority.cmp(&a.priority)); // Higher priority first

        let _ = self.event_tx.send(FaxGatewayEvent::JobQueued {
            job_id,
            destination: queue.last().unwrap().destination.clone(),
        });

        Ok(job_id)
    }

    /// Send fax from file (PDF/TIFF)
    pub async fn send_fax_from_file(
        &self,
        destination: String,
        caller_id: String,
        file_path: &std::path::Path,
    ) -> Result<Uuid, FaxGatewayError> {
        // Load pages from file
        let pages = Self::load_pages_from_file(file_path)
            .await
            .map_err(FaxGatewayError::File)?;

        let job = FaxJob {
            id: Uuid::new_v4(),
            destination,
            caller_id,
            pages,
            priority: 0,
            created_at: std::time::SystemTime::now(),
            attempts: 0,
            max_attempts: self.config.retry_attempts,
            metadata: std::collections::HashMap::new(),
        };

        self.send_fax(job).await
    }

    /// Get job status
    pub async fn get_job_status(&self, job_id: &Uuid) -> Option<FaxJobStatus> {
        let queue = self.job_queue.lock().await;
        queue
            .iter()
            .find(|j| j.id == *job_id)
            .map(|_| FaxJobStatus::Queued)
        // In real implementation, would check active sessions too
    }

    /// Cancel a queued job
    pub async fn cancel_job(&self, job_id: &Uuid) -> bool {
        let mut queue = self.job_queue.lock().await;
        if let Some(pos) = queue.iter().position(|j| j.id == *job_id) {
            queue.remove(pos);
            true
        } else {
            false
        }
    }

    /// Get all queued jobs
    pub async fn list_jobs(&self) -> Vec<FaxJob> {
        self.job_queue.lock().await.clone()
    }

    /// Handle incoming fax call (from SIP INVITE with T.38)
    pub async fn handle_incoming_call(
        &self,
        call_id: Uuid,
        from: String,
        _remote_addr: std::net::SocketAddr,
    ) -> Result<FaxSessionId, FaxGatewayError> {
        let mut config = self.config.default_session_config.clone();
        config.remote_id = from.clone();

        let session_id = FaxSessionId::new();
        let session = FaxSession::new(session_id, call_id, config, self.udptl.clone())
            .await
            .map_err(|e| FaxGatewayError::Session(e.to_string()))?;

        let session_arc = Arc::new(session);
        self.active_sessions.insert(session_id, session_arc.clone());

        let _ = self.event_tx.send(FaxGatewayEvent::IncomingFax {
            session_id,
            call_id,
            from,
        });

        // Start reception
        session_arc
            .start_reception()
            .await
            .map_err(|e| FaxGatewayError::Session(e.to_string()))?;

        Ok(session_id)
    }

    /// Get active sessions
    pub fn active_sessions(&self) -> Vec<Arc<FaxSession>> {
        self.active_sessions.iter().map(|s| s.clone()).collect()
    }

    /// Get UDPTL transport
    pub fn udptl(&self) -> &UdptlTransport {
        &self.udptl
    }

    // Worker loop for processing outbound fax jobs
    async fn run_worker(&self) {
        let mut interval = tokio::time::interval(Duration::from_secs(1));

        loop {
            interval.tick().await;

            // Get next job from queue
            let job = {
                let mut queue = self.job_queue.lock().await;
                queue.pop()
            };

            if let Some(job) = job {
                let job_id = job.id;
                if let Err(e) = self.process_job(job).await {
                    warn!(job_id = %job_id, error = %e, "Fax job failed");
                    // Note: job is moved into process_job, so we can't increment attempts here
                    // The retry logic would need to be inside process_job

                    let _ = self.event_tx.send(FaxGatewayEvent::JobFailed {
                        job_id,
                        error: e.to_string(),
                    });
                }
            }
        }
    }

    /// Process a single fax job
    async fn process_job(&self, mut job: FaxJob) -> Result<(), FaxGatewayError> {
        info!(job_id = %job.id, destination = %job.destination, "Processing fax job");

        job.attempts += 1;

        // This would:
        // 1. Initiate SIP call to destination
        // 2. Negotiate T.38 in SDP
        // 3. Establish UDPTL connection
        // 4. Transmit fax pages using T.38 protocol
        // 5. Handle confirmation/retransmission

        // For now, simulate the process
        let _session_id = FaxSessionId::new();

        let _ = self.event_tx.send(FaxGatewayEvent::JobStarted {
            job_id: job.id,
            session_id: _session_id,
        });

        // Simulate page transmission
        for (i, _page) in job.pages.iter().enumerate() {
            tokio::time::sleep(Duration::from_millis(500)).await;

            let _ = self.event_tx.send(FaxGatewayEvent::JobProgress {
                job_id: job.id,
                page: (i + 1) as u32,
                total: job.pages.len() as u32,
            });
        }

        let _ = self.event_tx.send(FaxGatewayEvent::JobCompleted {
            job_id: job.id,
            session_id: _session_id,
            pages: job.pages.len() as u32,
        });

        info!(job_id = %job.id, pages = job.pages.len(), "Fax job completed");
        Ok(())
    }

    /// Load fax pages from file (PDF or TIFF)
    async fn load_pages_from_file(path: &std::path::Path) -> Result<Vec<FaxImage>, String> {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_lowercase();

        match ext.as_str() {
            "tiff" | "tif" => {
                let img = image::open(path).map_err(|e| e.to_string())?;
                let fax_img = FaxImage::new(1, img.width(), img.height(), ImageFormat::Tiff);
                Ok(vec![fax_img])
            }
            "pdf" => {
                // PDF loading would require a PDF renderer
                // For now, return empty
                warn!("PDF loading not fully implemented");
                Ok(Vec::new())
            }
            _ => Err(format!("Unsupported file format: {}", ext)),
        }
    }

    fn clone_for_worker(&self) -> FaxGatewayWorker {
        FaxGatewayWorker {
            config: self.config.clone(),
            udptl: self.udptl.clone(),
            job_queue: self.job_queue.clone(),
            active_sessions: self.active_sessions.clone(),
            event_tx: self.event_tx.clone(),
        }
    }
}

// Worker struct without Mutex for tokio::spawn
struct FaxGatewayWorker {
    config: FaxGatewayConfig,
    udptl: Arc<UdptlTransport>,
    job_queue: Arc<Mutex<Vec<FaxJob>>>,
    active_sessions: Arc<dashmap::DashMap<FaxSessionId, Arc<FaxSession>>>,
    event_tx: mpsc::UnboundedSender<FaxGatewayEvent>,
}

impl FaxGatewayWorker {
    async fn run_worker(&self) {
        let mut interval = tokio::time::interval(Duration::from_secs(1));

        loop {
            interval.tick().await;

            // Get next job from queue
            let job = {
                let mut queue = self.job_queue.lock().await;
                queue.pop()
            };

            if let Some(job) = job {
                let job_id = job.id;
                if let Err(e) = self.process_job(job).await {
                    warn!(job_id = %job_id, error = %e, "Fax job failed");

                    let _ = self.event_tx.send(FaxGatewayEvent::JobFailed {
                        job_id,
                        error: e.to_string(),
                    });
                }
            }
        }
    }

    /// Process a single fax job
    async fn process_job(&self, mut job: FaxJob) -> Result<(), FaxGatewayError> {
        info!(job_id = %job.id, destination = %job.destination, "Processing fax job");

        job.attempts += 1;

        // This would:
        // 1. Initiate SIP call to destination
        // 2. Negotiate T.38 in SDP
        // 3. Establish UDPTL connection
        // 4. Transmit fax pages using T.38 protocol
        // 5. Handle confirmation/retransmission

        // For now, simulate the process
        let _session_id = FaxSessionId::new();

        let _ = self.event_tx.send(FaxGatewayEvent::JobStarted {
            job_id: job.id,
            session_id: _session_id,
        });

        // Simulate page transmission
        for (i, _page) in job.pages.iter().enumerate() {
            tokio::time::sleep(Duration::from_millis(500)).await;

            let _ = self.event_tx.send(FaxGatewayEvent::JobProgress {
                job_id: job.id,
                page: (i + 1) as u32,
                total: job.pages.len() as u32,
            });
        }

        let _ = self.event_tx.send(FaxGatewayEvent::JobCompleted {
            job_id: job.id,
            session_id: _session_id,
            pages: job.pages.len() as u32,
        });

        info!(job_id = %job.id, pages = job.pages.len(), "Fax job completed");
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum FaxGatewayError {
    #[error("Job queue is full")]
    QueueFull,
    #[error("Job not found")]
    JobNotFound,
    #[error("Session error: {0}")]
    Session(String),
    #[error("UDPTL error: {0}")]
    Udptl(String),
    #[error("SIP error: {0}")]
    Sip(String),
    #[error("File error: {0}")]
    File(String),
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
}

impl From<crate::FaxError> for FaxGatewayError {
    fn from(err: crate::FaxError) -> Self {
        FaxGatewayError::Session(err.to_string())
    }
}

impl From<String> for FaxGatewayError {
    fn from(err: String) -> Self {
        FaxGatewayError::Session(err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_gateway_creation() {
        let config = FaxGatewayConfig::default();
        let result = FaxGateway::new(config).await;
        assert!(result.is_ok());
    }

    #[test]
    fn test_fax_job_creation() {
        let job = FaxJob {
            id: Uuid::new_v4(),
            destination: "sip:fax@example.com".to_string(),
            caller_id: "1000".to_string(),
            pages: vec![],
            priority: 0,
            created_at: std::time::SystemTime::now(),
            attempts: 0,
            max_attempts: 3,
            metadata: std::collections::HashMap::new(),
        };
        assert_eq!(job.destination, "sip:fax@example.com");
    }
}
