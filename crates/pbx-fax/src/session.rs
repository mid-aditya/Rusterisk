//! Fax session management for T.38

use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, Mutex};
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::image::{FaxImage, ImageFormat};
use crate::t30::{HdlcFrame, StationRole, T30Command, T30Session};
use crate::udptl::UdptlTransport;

/// Unique fax session identifier
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FaxSessionId(Uuid);

impl FaxSessionId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }

    pub fn from_uuid(uuid: Uuid) -> Self {
        Self(uuid)
    }

    pub fn as_uuid(&self) -> Uuid {
        self.0
    }
}

impl Default for FaxSessionId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for FaxSessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Fax session configuration
#[derive(Debug, Clone)]
pub struct FaxSessionConfig {
    pub local_id: String,
    pub remote_id: String,
    pub max_rate: u16,           // Max fax rate (e.g., 14400 for V.17)
    pub ecm_enabled: bool,       // Error Correction Mode
    pub page_timeout_secs: u64,  // Timeout per page
    pub total_timeout_secs: u64, // Total session timeout
    pub output_format: ImageFormat,
    pub output_path: String, // Directory to save received faxes
}

impl Default for FaxSessionConfig {
    fn default() -> Self {
        Self {
            local_id: "Rusterisk".to_string(),
            remote_id: String::new(),
            max_rate: 14400,
            ecm_enabled: true,
            page_timeout_secs: 60,
            total_timeout_secs: 300,
            output_format: ImageFormat::Pdf,
            output_path: "./faxes".to_string(),
        }
    }
}

/// Fax session state
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaxState {
    /// Session initiated, waiting for T.38 negotiation
    Pending,
    /// T.38 negotiated, fax protocol starting
    Negotiating,
    /// Active fax transmission/reception
    Active,
    /// Page being received
    ReceivingPage,
    /// Page received, processing
    ProcessingPage,
    /// Session completed successfully
    Completed,
    /// Session failed
    Failed,
    /// Session cancelled
    Cancelled,
}

/// Fax session for a single T.38 call
pub struct FaxSession {
    id: FaxSessionId,
    call_id: Uuid,
    config: FaxSessionConfig,
    state: Arc<Mutex<FaxState>>,
    udptl: Arc<UdptlTransport>,
    event_tx: mpsc::UnboundedSender<FaxEvent>,
    current_page: Arc<Mutex<Option<FaxImage>>>,
    pages: Arc<Mutex<Vec<FaxImage>>>,
    start_time: Instant,
    last_activity: Arc<Mutex<Instant>>,
    stats: Arc<Mutex<FaxStats>>,
    t30: Arc<Mutex<T30Session>>,
}

#[derive(Debug, Clone, Default)]
pub struct FaxStats {
    pub pages_received: u32,
    pub total_bytes: u64,
    pub bad_rows: u32,
    pub duration_secs: u64,
    pub rate: u16,
}

#[derive(Debug, Clone)]
pub enum FaxEvent {
    SessionStarted {
        session_id: FaxSessionId,
        call_id: Uuid,
    },
    StateChanged {
        session_id: FaxSessionId,
        old_state: FaxState,
        new_state: FaxState,
    },
    PageReceived {
        session_id: FaxSessionId,
        page_num: u32,
        image: FaxImage,
    },
    PageSaved {
        session_id: FaxSessionId,
        page_num: u32,
        path: String,
    },
    SessionCompleted {
        session_id: FaxSessionId,
        pages: u32,
        path: String,
    },
    SessionFailed {
        session_id: FaxSessionId,
        error: String,
    },
}

impl FaxSession {
    pub async fn new(
        id: FaxSessionId,
        call_id: Uuid,
        config: FaxSessionConfig,
        udptl: Arc<UdptlTransport>,
    ) -> Result<Self, crate::FaxError> {
        let (event_tx, _event_rx) = mpsc::unbounded_channel();

        // Determine T.30 role based on call direction (simplified: assume receiver for incoming)
        let t30_role = StationRole::Receiver;
        let t30_session = T30Session::new(t30_role);

        let session = Self {
            id,
            call_id,
            config,
            state: Arc::new(Mutex::new(FaxState::Pending)),
            udptl,
            event_tx,
            current_page: Arc::new(Mutex::new(None)),
            pages: Arc::new(Mutex::new(Vec::new())),
            start_time: Instant::now(),
            last_activity: Arc::new(Mutex::new(Instant::now())),
            stats: Arc::new(Mutex::new(FaxStats::default())),
            t30: Arc::new(Mutex::new(t30_session)),
        };

        // Create output directory
        std::fs::create_dir_all(&session.config.output_path).ok();

        info!(session_id = %id, call_id = %call_id, "Fax session created");
        let _ = session.event_tx.send(FaxEvent::SessionStarted {
            session_id: id,
            call_id,
        });

        Ok(session)
    }

    pub fn id(&self) -> FaxSessionId {
        self.id
    }

    pub fn call_id(&self) -> Uuid {
        self.call_id
    }

    pub async fn state(&self) -> FaxState {
        *self.state.lock().await
    }

    pub async fn set_state(&self, new_state: FaxState) {
        let old_state = *self.state.lock().await;
        if old_state != new_state {
            *self.state.lock().await = new_state;
            *self.last_activity.lock().await = Instant::now();
            debug!(session_id = %self.id, old = ?old_state, new = ?new_state, "Fax state changed");
            let _ = self.event_tx.send(FaxEvent::StateChanged {
                session_id: self.id,
                old_state,
                new_state,
            });
        }
    }

    pub fn config(&self) -> &FaxSessionConfig {
        &self.config
    }

    pub async fn handle_udptl_packet(&self, data: &[u8]) -> Result<(), crate::FaxError> {
        // Handle incoming UDPTL packets (T.38 IFP packets containing HDLC frames)
        *self.last_activity.lock().await = Instant::now();

        if data.is_empty() {
            return Ok(());
        }

        // Decode HDLC frame from UDPTL payload
        match HdlcFrame::decode(data) {
            Some(frame) => {
                debug!(session_id = %self.id, frame_len = data.len(), cmd = ?frame.command(), "Processing HDLC frame");

                // Process through T.30 state machine
                let responses = {
                    let mut t30 = self.t30.lock().await;
                    t30.process_hdlc(frame)
                };

                // Send response frames back via UDPTL
                for mut resp_frame in responses {
                    let encoded = resp_frame.encode();
                    if let Err(e) = self.udptl.send_ifp(&encoded, 0).await {
                        warn!(session_id = %self.id, error = %e, "Failed to send T.30 response");
                    } else {
                        debug!(session_id = %self.id, cmd = ?resp_frame.command(), "Sent T.30 response");
                    }
                }
                Ok(())
            }
            None => {
                warn!(session_id = %self.id, "Failed to decode HDLC frame");
                Ok(())
            }
        }
    }

    pub async fn start_reception(&self) -> Result<(), crate::FaxError> {
        self.set_state(FaxState::Negotiating).await;

        // Simulate T.38 negotiation
        tokio::time::sleep(Duration::from_millis(100)).await;

        self.set_state(FaxState::Active).await;

        // Start page reception loop
        self.receive_pages().await;

        Ok(())
    }

    async fn receive_pages(&self) {
        // Use real T.30 protocol for fax reception
        let session = self.clone_for_task();
        tokio::spawn(async move {
            // Process incoming UDPTL packets through T.30 state machine
            session.run_t30_reception().await;
        });
    }

    async fn save_page(&self, image: &FaxImage, page_num: u32) -> String {
        let filename = format!(
            "fax_{}_{:03}.{}",
            self.call_id,
            page_num,
            image.format.extension()
        );
        let path = std::path::Path::new(&self.config.output_path).join(&filename);

        // Save based on format
        match self.config.output_format {
            ImageFormat::Tiff => {
                image.save_tiff(&path).await.ok();
            }
            ImageFormat::Pdf => {
                // For multi-page PDF, we'd accumulate and save at the end
                image.save_tiff(&path.with_extension("tiff")).await.ok();
            }
            ImageFormat::Png => {
                image.save_png(&path).await.ok();
            }
        }

        path.to_string_lossy().to_string()
    }

    async fn complete(&self) {
        let pages = self.pages.lock().await.clone();
        let page_count = pages.len() as u32;

        // Save final PDF if multiple pages
        if page_count > 1 && self.config.output_format == ImageFormat::Pdf {
            let pdf_path = std::path::Path::new(&self.config.output_path)
                .join(format!("fax_{}.pdf", self.call_id));
            let pages_clone = pages.clone();
            let pdf_path_clone = pdf_path.clone();
            let session_id = self.id;
            let event_tx = self.event_tx.clone();
            let page_count_clone = page_count;

            // Use spawn_blocking since PdfDocument uses Rc<RefCell> which is not Send
            tokio::task::spawn_blocking(move || {
                // We need to run the async save in a blocking context
                // Since save_multi_page_pdf is async, we'll use block_on
                let rt = tokio::runtime::Handle::current();
                rt.block_on(async {
                    if let Err(e) = FaxImage::save_multi_page_pdf(&pages_clone, &pdf_path_clone).await {
                        warn!(session_id = %session_id, error = %e, "Failed to save multi-page PDF");
                    } else {
                        let _ = event_tx.send(FaxEvent::PageSaved {
                            session_id: session_id,
                            page_num: page_count_clone,
                            path: pdf_path_clone.to_string_lossy().to_string(),
                        });
                    }
                });
            }).await.ok();
        }

        let mut stats = self.stats.lock().await;
        stats.duration_secs = self.start_time.elapsed().as_secs();
        stats.pages_received = page_count;

        self.set_state(FaxState::Completed).await;

        let path = if page_count > 1 && self.config.output_format == ImageFormat::Pdf {
            format!("{}/fax_{}.pdf", self.config.output_path, self.call_id)
        } else if page_count == 1 {
            format!("{}/fax_{}_001.tiff", self.config.output_path, self.call_id)
        } else {
            self.config.output_path.clone()
        };

        let _ = self.event_tx.send(FaxEvent::SessionCompleted {
            session_id: self.id,
            pages: page_count,
            path,
        });

        info!(session_id = %self.id, pages = page_count, "Fax session completed");
    }

    pub async fn cancel(&self, reason: String) {
        self.set_state(FaxState::Cancelled).await;
        let _ = self.event_tx.send(FaxEvent::SessionFailed {
            session_id: self.id,
            error: reason,
        });
    }

    fn clone_for_task(&self) -> FaxSessionTask {
        FaxSessionTask {
            id: self.id,
            call_id: self.call_id,
            state: self.state.clone(),
            current_page: self.current_page.clone(),
            pages: self.pages.clone(),
            event_tx: self.event_tx.clone(),
            config: self.config.clone(),
            start_time: self.start_time,
            last_activity: self.last_activity.clone(),
            stats: self.stats.clone(),
            t30: self.t30.clone(),
        }
    }

    pub async fn stats(&self) -> FaxStats {
        self.stats.lock().await.clone()
    }
}

// Helper struct for spawning tasks (avoids holding Mutex across await)
struct FaxSessionTask {
    id: FaxSessionId,
    call_id: Uuid,
    state: Arc<Mutex<FaxState>>,
    current_page: Arc<Mutex<Option<FaxImage>>>,
    pages: Arc<Mutex<Vec<FaxImage>>>,
    event_tx: mpsc::UnboundedSender<FaxEvent>,
    config: FaxSessionConfig,
    start_time: Instant,
    last_activity: Arc<Mutex<Instant>>,
    stats: Arc<Mutex<FaxStats>>,
    t30: Arc<Mutex<T30Session>>,
}

impl FaxSessionTask {
    pub async fn cancel(&self, reason: String) {
        self.set_state(FaxState::Cancelled).await;
        let _ = self.event_tx.send(FaxEvent::SessionFailed {
            session_id: self.id,
            error: reason,
        });
    }

    async fn set_state(&self, new_state: FaxState) {
        let old_state = *self.state.lock().await;
        if old_state != new_state {
            *self.state.lock().await = new_state;
            *self.last_activity.lock().await = Instant::now();
            debug!(session_id = %self.id, old = ?old_state, new = ?new_state, "Fax state changed");
            let _ = self.event_tx.send(FaxEvent::StateChanged {
                session_id: self.id,
                old_state,
                new_state,
            });
        }
    }

    async fn save_page(&self, image: &FaxImage, page_num: u32) -> String {
        let filename = format!(
            "fax_{}_{:03}.{}",
            self.call_id,
            page_num,
            image.format.extension()
        );
        let path = std::path::Path::new(&self.config.output_path).join(&filename);

        // Save based on format
        match self.config.output_format {
            ImageFormat::Tiff => {
                image.save_tiff(&path).await.ok();
            }
            ImageFormat::Pdf => {
                // For multi-page PDF, we'd accumulate and save at the end
                image.save_tiff(&path.with_extension("tiff")).await.ok();
            }
            ImageFormat::Png => {
                image.save_png(&path).await.ok();
            }
        }

        path.to_string_lossy().to_string()
    }

    async fn complete(&self) {
        let pages = self.pages.lock().await.clone();
        let page_count = pages.len() as u32;

        // Save final PDF if multiple pages
        if page_count > 1 && self.config.output_format == ImageFormat::Pdf {
            let pdf_path = std::path::Path::new(&self.config.output_path)
                .join(format!("fax_{}.pdf", self.call_id));
            let pages_clone = pages.clone();
            let pdf_path_clone = pdf_path.clone();
            let session_id = self.id;
            let event_tx = self.event_tx.clone();
            let page_count_clone = page_count;

            // Use spawn_blocking since PdfDocument uses Rc<RefCell> which is not Send
            tokio::task::spawn_blocking(move || {
                // We need to run the async save in a blocking context
                // Since save_multi_page_pdf is async, we'll use block_on
                let rt = tokio::runtime::Handle::current();
                rt.block_on(async {
                    if let Err(e) = FaxImage::save_multi_page_pdf(&pages_clone, &pdf_path_clone).await {
                        warn!(session_id = %session_id, error = %e, "Failed to save multi-page PDF");
                    } else {
                        let _ = event_tx.send(FaxEvent::PageSaved {
                            session_id: session_id,
                            page_num: page_count_clone,
                            path: pdf_path_clone.to_string_lossy().to_string(),
                        });
                    }
                });
            }).await.ok();
        }

        let mut stats = self.stats.lock().await;
        stats.duration_secs = self.start_time.elapsed().as_secs();
        stats.pages_received = page_count;

        self.set_state(FaxState::Completed).await;

        let path = if page_count > 1 && self.config.output_format == ImageFormat::Pdf {
            format!("{}/fax_{}.pdf", self.config.output_path, self.call_id)
        } else if page_count == 1 {
            format!("{}/fax_{}_001.tiff", self.config.output_path, self.call_id)
        } else {
            self.config.output_path.clone()
        };

        let _ = self.event_tx.send(FaxEvent::SessionCompleted {
            session_id: self.id,
            pages: page_count,
            path,
        });

        info!(session_id = %self.id, pages = page_count, "Fax session completed");
    }

    /// Run T.30 reception loop - initializes T.30 session, packet processing happens via handle_udptl_packet
    async fn run_t30_reception(&self) {
        self.set_state(FaxState::Negotiating).await;

        // Start T.30 session (receiver role)
        {
            let mut t30 = self.t30.lock().await;
            t30.start_transmission(0); // Will be updated as pages come in
        }

        self.set_state(FaxState::Active).await;

        // The actual T.30 protocol processing is event-driven via handle_udptl_packet
        // which is called when UDPTL packets arrive from the gateway.
        // This task just keeps the session alive and handles timeouts.
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        loop {
            interval.tick().await;

            // Check for cancellation
            if *self.state.lock().await == FaxState::Cancelled {
                break;
            }

            // Check for session timeout
            let elapsed = self.last_activity.lock().await.elapsed();
            if elapsed > Duration::from_secs(self.config.total_timeout_secs) {
                warn!(session_id = %self.id, "Fax session timed out");
                self.cancel("Session timeout".to_string()).await;
                break;
            }

            // Check if T.30 session is complete
            let is_complete = {
                let t30 = self.t30.lock().await;
                t30.is_complete()
            };
            if is_complete {
                info!(session_id = %self.id, "T.30 session complete");
                self.complete().await;
                break;
            }
        }
    }

    /// Simulate T.30 handshake for testing
    async fn simulate_t30_handshake(&self) {
        let mut t30 = self.t30.lock().await;

        // Phase B: Send DIS (receiver capabilities)
        let dis_frame = HdlcFrame::new_command(T30Command::DIS, &t30.local_caps.to_bytes());
        let responses = t30.process_hdlc(dis_frame);

        // Queue responses for transmission
        for resp in responses {
            t30.queue_frame(resp);
        }

        // Phase B: Transmitter sends DCS (simulated)
        if let Some(modulation) = t30.negotiated_modulation {
            debug!(modulation = ?modulation, "T.30 modulation negotiated");
        }

        // Phase C: Training check (TCF) - simulated
        let tcf_frame = HdlcFrame::new_command(T30Command::TCF, &[]);
        let responses = t30.process_hdlc(tcf_frame);
        for resp in responses {
            t30.queue_frame(resp);
        }

        // Phase C: Transmitter sends CFR (simulated)
        let cfr_frame = HdlcFrame::new_command(T30Command::CFR, &[]);
        let responses = t30.process_hdlc(cfr_frame);
        for resp in responses {
            t30.queue_frame(resp);
        }

        debug!(phase = ?t30.phase, "T.30 handshake simulation complete");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::ImageFormat;

    #[test]
    fn test_fax_session_id() {
        let id1 = FaxSessionId::new();
        let id2 = FaxSessionId::new();
        assert_ne!(id1, id2);
    }

    #[test]
    fn test_fax_session_config_default() {
        let config = FaxSessionConfig::default();
        assert_eq!(config.max_rate, 14400);
        assert!(config.ecm_enabled);
        assert_eq!(config.output_format, ImageFormat::Pdf);
    }
}
