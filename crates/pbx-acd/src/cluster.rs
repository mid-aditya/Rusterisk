//! Multi-node coordination primitives backed by the shared storage.

use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const CDR_WRITER_LEASE: &str = "cdr-writer";
pub const TRANSFER_PENDING: &str = "pending";
pub const TRANSFER_ACCEPTED: &str = "accepted";
pub const TRANSFER_COMPLETED: &str = "completed";

/// A node registered in the cluster heartbeat table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterNode {
    pub node_id: String,
    pub address: String,
    pub role: String,
    pub last_seen: SystemTime,
}

impl ClusterNode {
    pub fn is_active(&self, now: SystemTime, timeout: Duration) -> bool {
        now.duration_since(self.last_seen)
            .map(|age| age <= timeout)
            .unwrap_or(true)
    }
}

/// Locator entry: where a key (endpoint AOR, call, ...) currently lives.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterLocation {
    pub kind: String,
    pub key: String,
    pub node_id: String,
    pub detail: String,
    pub updated_at: SystemTime,
}

/// Request to hand a call over from one node to another.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterTransfer {
    pub id: Uuid,
    pub call_id: String,
    pub from_node: String,
    pub to_node: String,
    pub status: String,
    pub created_at: SystemTime,
    pub updated_at: SystemTime,
}
