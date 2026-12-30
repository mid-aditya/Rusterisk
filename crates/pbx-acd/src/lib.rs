//! ACD (Automatic Call Distribution) module for call center functionality.
//!
//! This module provides:
//! - Call queues with multiple routing strategies (round-robin, least-recent, skill-based)
//! - Music on Hold (MoH) streaming
//! - CDR/CEL batching for call detail records
//! - Agent management and state tracking

pub mod agent;
pub mod cdr;
pub mod cluster;
pub mod field_crypto;
pub mod moh;
pub mod queue;
pub mod rate_deck;
pub mod router;
pub mod store;
pub mod wholesale_routing;

pub use agent::{Agent, AgentConfig, AgentId, AgentSkills, AgentState};
pub use cdr::{
    CallDirection, Cdr, CdrBatch, CdrEventType, CelEvent, CelEventType, ChannelState,
    DisconnectCause,
};
pub use cluster::{ClusterLocation, ClusterNode, ClusterTransfer, CDR_WRITER_LEASE};
pub use field_crypto::{FieldCipher, FieldCryptoError};
pub use moh::{MohConfig, MusicOnHold};
pub use queue::{CallQueue, QueueConfig, QueueEvent, QueueId, QueuedCall};
pub use router::{RouteStrategy, Router, RoutingRule};
pub use store::{
    call_uuid, sqlite_file_path, Backend, DialogRecord, RecordingRecord, Store, StoreError,
    TranscriptRecord,
};

use dashmap::DashMap;
use std::sync::Arc;
use uuid::Uuid;

/// Main ACD engine managing queues, agents, and routing
pub struct AcEngine {
    queues: DashMap<QueueId, Arc<CallQueue>>,
    agents: DashMap<AgentId, Arc<Agent>>,
    router: Router,
    moh: MusicOnHold,
    cdr_batch: CdrBatch,
}

impl AcEngine {
    /// Create a new ACD engine
    pub fn new(moh: MusicOnHold, cdr_batch: CdrBatch) -> Self {
        Self {
            queues: DashMap::new(),
            agents: DashMap::new(),
            router: Router::new(),
            moh,
            cdr_batch,
        }
    }

    /// Add a queue to the ACD
    pub fn add_queue(&self, queue: Arc<CallQueue>) {
        self.queues.insert(queue.id(), queue);
    }

    /// Get a queue by ID
    pub fn get_queue(&self, id: &QueueId) -> Option<Arc<CallQueue>> {
        self.queues.get(id).map(|q| q.clone())
    }

    /// Find a queue by its configured name.
    pub fn queue_by_name(&self, name: &str) -> Option<Arc<CallQueue>> {
        self.queues
            .iter()
            .find(|entry| entry.value().name() == name)
            .map(|entry| entry.value().clone())
    }

    /// Select the next available agent for a queue using round-robin order.
    pub fn select_agent(&self, queue_id: QueueId) -> Option<Arc<Agent>> {
        let agents = self.agents();
        self.router.next_round_robin_agent(queue_id, &agents)
    }

    /// Remove a queue
    pub fn remove_queue(&self, id: &QueueId) -> bool {
        self.queues.remove(id).is_some()
    }

    /// Add an agent
    pub fn add_agent(&self, agent: Arc<Agent>) {
        self.agents.insert(agent.id(), agent);
    }

    /// Get an agent by ID
    pub fn get_agent(&self, id: &AgentId) -> Option<Arc<Agent>> {
        self.agents.get(id).map(|a| a.clone())
    }

    /// Remove an agent
    pub fn remove_agent(&self, id: &AgentId) -> bool {
        self.agents.remove(id).is_some()
    }

    /// Get the router
    pub fn router(&self) -> &Router {
        &self.router
    }

    /// Get Music on Hold
    pub fn moh(&self) -> &MusicOnHold {
        &self.moh
    }

    /// Get CDR batcher
    pub fn cdr_batch(&self) -> &CdrBatch {
        &self.cdr_batch
    }

    /// Get all queues
    pub fn queues(&self) -> Vec<Arc<CallQueue>> {
        self.queues.iter().map(|q| q.clone()).collect()
    }

    /// Get all agents
    pub fn agents(&self) -> Vec<Arc<Agent>> {
        self.agents.iter().map(|a| a.clone()).collect()
    }

    /// Route an incoming call to the best available agent/queue
    pub async fn route_call(
        &self,
        call_id: Uuid,
        from: String,
        to: String,
        skills: Vec<String>,
    ) -> Option<QueueId> {
        self.router
            .route(call_id, from, to, skills, &self.queues)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cdr::CdrBatch;
    use crate::moh::MohConfig;
    use crate::queue::{QueueConfig, QueueId};
    use crate::router::RouteStrategy;
    use std::sync::Arc;
    use std::time::Duration;

    #[tokio::test]
    async fn test_acd_engine_creation() {
        let moh = MusicOnHold::new(MohConfig::default());
        let (cdr_batch, _rx) = CdrBatch::new(100, Duration::from_secs(30));
        let engine = AcEngine::new(moh, cdr_batch);

        let queue_id = QueueId::new();
        let (queue, _rx) = CallQueue::new(QueueConfig {
            id: queue_id,
            name: "test".to_string(),
            strategy: RouteStrategy::RoundRobin,
            max_size: 100,
            ..Default::default()
        });
        engine.add_queue(Arc::new(queue));

        assert_eq!(engine.queues().len(), 1);
    }
}
