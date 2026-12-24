//! Call Detail Record (CDR) and Channel Event Logging (CEL) for ACD

use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::mpsc;
use tracing::{debug, info};
use uuid::Uuid;

use crate::agent::AgentId;
use crate::queue::QueueId;

/// CDR event types
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CdrEventType {
    /// Call started
    Start,
    /// Call answered
    Answer,
    /// Call ended normally
    End,
    /// Call failed/busy/no answer
    Failed,
    /// Call transferred
    Transfer,
    /// Call put on hold
    Hold,
    /// Call resumed from hold
    Unhold,
    /// Call parked
    Park,
    /// Call picked up from park
    Pickup,
}

/// CDR record
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Cdr {
    pub id: Uuid,
    pub call_id: Uuid,
    pub linked_id: Option<Uuid>, // for transfers/conferences
    pub event_type: CdrEventType,
    pub timestamp: SystemTime,
    pub from: String,
    pub to: String,
    pub from_name: Option<String>,
    pub to_name: Option<String>,
    pub direction: CallDirection,
    pub queue_id: Option<QueueId>,
    pub agent_id: Option<AgentId>,
    pub duration_secs: u64,
    pub billable_secs: u64,
    pub hold_time_secs: u64,
    pub talk_time_secs: u64,
    pub wrap_up_time_secs: u64,
    pub ring_time_secs: u64,
    pub wait_time_secs: u64,
    pub disconnection_cause: DisconnectCause,
    pub recording_path: Option<String>,
    pub metadata: HashMap<String, String>,
}

/// Call direction
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CallDirection {
    Inbound,
    Outbound,
    Internal,
}

/// Disconnection cause codes (based on ISDN/Q.850)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DisconnectCause {
    Unknown = 0,
    UnassignedNumber = 1,
    NoRouteToDestination = 3,
    ChannelUnacceptable = 6,
    CallAwardedDelivered = 7,
    NormalClearing = 16,
    UserBusy = 17,
    NoUserResponse = 18,
    NoAnswer = 19,
    SubscriberAbsent = 20,
    CallRejected = 21,
    NumberChanged = 22,
    DestinationOutOfOrder = 27,
    InvalidNumberFormat = 28,
    FacilityRejected = 29,
    NormalUnspecified = 31,
    Congestion = 34,
    NetworkOutOfOrder = 38,
    TemporaryFailure = 41,
    SwitchingEquipmentCongestion = 42,
    AccessInfoDiscarded = 43,
    RequestedChannelNotAvailable = 44,
    Preempted = 45,
    ResourceUnavailable = 47,
    FacilityNotSubscribed = 50,
    IncomingCallsBarred = 55,
    BearerCapabilityNotAuthorized = 57,
    BearerCapabilityNotAvailable = 58,
    BearerCapabilityNotImplemented = 65,
    ChannelNotImplemented = 66,
    FacilityNotImplemented = 69,
    InvalidCallReference = 81,
    IncompatibleDestination = 88,
    InvalidMessage = 95,
    MandatoryIeMissing = 96,
    MessageTypeNonExistent = 97,
    InvalidIeContents = 100,
    WrongMessage = 101,
    RecoveryOnTimerExpiry = 102,
    ProtocolError = 111,
    Interworking = 127,
}

impl Default for DisconnectCause {
    fn default() -> Self {
        Self::NormalClearing
    }
}

/// CDR batcher for efficient database writes
pub struct CdrBatch {
    buffer: DashMap<Uuid, Cdr>,
    batch_size: usize,
    flush_interval: Duration,
    event_tx: mpsc::UnboundedSender<Cdr>,
    flush_task: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl CdrBatch {
    pub fn new(
        batch_size: usize,
        flush_interval: Duration,
    ) -> (Self, mpsc::UnboundedReceiver<Cdr>) {
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let batcher = Self {
            buffer: DashMap::new(),
            batch_size,
            flush_interval,
            event_tx,
            flush_task: std::sync::Mutex::new(None),
        };
        (batcher, event_rx)
    }

    /// Add a CDR to the batch
    pub fn add(&self, cdr: Cdr) {
        self.buffer.insert(cdr.call_id, cdr.clone());

        // Send to event channel for real-time processing
        let _ = self.event_tx.send(cdr);

        // Check if we should flush
        if self.buffer.len() >= self.batch_size {
            self.flush();
        }
    }

    /// Update an existing CDR (e.g., when call ends)
    pub fn update(&self, call_id: Uuid, updater: impl FnOnce(&mut Cdr)) {
        if let Some(mut cdr) = self.buffer.get_mut(&call_id) {
            updater(&mut cdr);
        }
    }

    /// Get a CDR by call ID
    pub fn get(&self, call_id: &Uuid) -> Option<Cdr> {
        self.buffer.get(call_id).map(|c| c.clone())
    }

    /// Flush all buffered CDRs
    pub fn flush(&self) -> Vec<Cdr> {
        let cdrs: Vec<_> = self.buffer.iter().map(|e| e.clone()).collect();
        self.buffer.clear();

        if !cdrs.is_empty() {
            info!(count = cdrs.len(), "Flushing CDR batch");
            // In real implementation, write to database here
            for cdr in &cdrs {
                debug!(call_id = %cdr.call_id, event = ?cdr.event_type, "CDR flushed");
            }
        }
        cdrs
    }

    /// Start background flush task
    pub fn start_flush_task(&self) {
        let buffer = self.buffer.clone();
        let batch_size = self.batch_size;
        let flush_interval = self.flush_interval;

        let handle = tokio::spawn(async move {
            let mut interval = tokio::time::interval(flush_interval);
            loop {
                interval.tick().await;
                if buffer.len() >= batch_size || !buffer.is_empty() {
                    let cdrs: Vec<_> = buffer.iter().map(|e| e.clone()).collect();
                    buffer.clear();
                    if !cdrs.is_empty() {
                        info!(count = cdrs.len(), "Periodic CDR flush");
                        // Write to database
                    }
                }
            }
        });

        *self.flush_task.lock().unwrap() = Some(handle);
    }

    /// Stop background flush task
    pub fn stop_flush_task(&self) {
        if let Some(handle) = self.flush_task.lock().unwrap().take() {
            handle.abort();
        }
    }

    /// Get current buffer size
    pub fn len(&self) -> usize {
        self.buffer.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buffer.is_empty()
    }
}

impl Drop for CdrBatch {
    fn drop(&mut self) {
        self.stop_flush_task();
        // Flush any remaining
        let _ = self.flush();
    }
}

/// CEL (Channel Event Logging) event
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CelEvent {
    pub id: Uuid,
    pub call_id: Uuid,
    pub event_time: SystemTime,
    pub event_type: CelEventType,
    pub channel: String,
    pub channel_state: ChannelState,
    pub application: Option<String>,
    pub application_data: Option<String>,
    pub extra: HashMap<String, String>,
}

/// CEL event types
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CelEventType {
    ChannelCreate,
    ChannelDestroy,
    ChannelAnswer,
    ChannelHangup,
    ChannelHold,
    ChannelUnhold,
    ChannelRing,
    ChannelProgress,
    ChannelTransfer,
    ChannelBridge,
    ChannelUnbridge,
    ChannelPark,
    ChannelUnpark,
    ChannelMasquerade,
    ChannelRedirect,
    ChannelUpdate,
    UserEvent,
    AppStart,
    AppEnd,
    VarSet,
    VarDelete,
    LinkStart,
    LinkEnd,
    ParkStart,
    ParkEnd,
    BlindTransferStart,
    BlindTransferEnd,
    AttendedTransferStart,
    AttendedTransferEnd,
    PickupStart,
    PickupEnd,
    ForwardStart,
    ForwardEnd,
    FailedStart,
    FailedEnd,
    DTMF,
    FrameSent,
    FrameReceived,
}

/// Channel state
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChannelState {
    Down,
    Reserve,
    OffHook,
    Dialing,
    Ringing,
    RingingActive,
    Up,
    Busy,
    DialingOffhook,
    PreRing,
}

/// CEL logger
pub struct CelLogger {
    event_tx: mpsc::UnboundedSender<CelEvent>,
}

impl CelLogger {
    pub fn new() -> (Self, mpsc::UnboundedReceiver<CelEvent>) {
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        (Self { event_tx }, event_rx)
    }

    pub fn log(&self, event: CelEvent) {
        let _ = self.event_tx.send(event);
    }

    pub fn log_simple(
        &self,
        call_id: Uuid,
        event_type: CelEventType,
        channel: &str,
        state: ChannelState,
    ) {
        self.log(CelEvent {
            id: Uuid::new_v4(),
            call_id,
            event_time: SystemTime::now(),
            event_type,
            channel: channel.to_string(),
            channel_state: state,
            application: None,
            application_data: None,
            extra: HashMap::new(),
        });
    }
}

impl Default for CelLogger {
    fn default() -> Self {
        Self::new().0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn test_cdr_batch() {
        let (batch, _rx) = CdrBatch::new(10, Duration::from_secs(1));

        let cdr = Cdr {
            id: Uuid::new_v4(),
            call_id: Uuid::new_v4(),
            linked_id: None,
            event_type: CdrEventType::Start,
            timestamp: SystemTime::now(),
            from: "1001".to_string(),
            to: "2000".to_string(),
            from_name: None,
            to_name: None,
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
            disconnection_cause: DisconnectCause::default(),
            recording_path: None,
            metadata: HashMap::new(),
        };

        batch.add(cdr.clone());
        assert_eq!(batch.len(), 1);

        let flushed = batch.flush();
        assert_eq!(flushed.len(), 1);
        assert_eq!(batch.len(), 0);
    }

    #[test]
    fn test_cdr_update() {
        let (batch, _rx) = CdrBatch::new(10, Duration::from_secs(1));
        let call_id = Uuid::new_v4();

        let cdr = Cdr {
            id: Uuid::new_v4(),
            call_id,
            linked_id: None,
            event_type: CdrEventType::Start,
            timestamp: SystemTime::now(),
            from: "1001".to_string(),
            to: "2000".to_string(),
            from_name: None,
            to_name: None,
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
            disconnection_cause: DisconnectCause::default(),
            recording_path: None,
            metadata: HashMap::new(),
        };

        batch.add(cdr);
        batch.update(call_id, |c| {
            c.event_type = CdrEventType::Answer;
            c.duration_secs = 60;
        });

        let updated = batch.get(&call_id).unwrap();
        assert_eq!(updated.event_type, CdrEventType::Answer);
        assert_eq!(updated.duration_secs, 60);
    }

    #[test]
    fn test_cel_logger() {
        let (logger, _rx) = CelLogger::new();
        let call_id = Uuid::new_v4();

        logger.log_simple(
            call_id,
            CelEventType::ChannelCreate,
            "SIP/1001-00000001",
            ChannelState::Down,
        );
        logger.log_simple(
            call_id,
            CelEventType::ChannelAnswer,
            "SIP/1001-00000001",
            ChannelState::Up,
        );
        logger.log_simple(
            call_id,
            CelEventType::ChannelHangup,
            "SIP/1001-00000001",
            ChannelState::Down,
        );
    }
}
