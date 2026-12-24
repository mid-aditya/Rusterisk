//! Call queue management for ACD

use chrono::{DateTime, Utc};
use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::agent::{Agent, AgentId, AgentState};
use crate::router::RouteStrategy;

/// Unique queue identifier
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct QueueId(Uuid);

impl QueueId {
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

impl Default for QueueId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for QueueId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Queue configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueConfig {
    pub id: QueueId,
    pub name: String,
    pub strategy: RouteStrategy,
    pub max_size: usize,
    pub timeout_secs: u64,
    pub wrap_up_time_secs: u64,
    pub announce_position: bool,
    pub announce_hold_time: bool,
    pub music_on_hold: Option<String>, // MoH class name
    pub recording_enabled: bool,
    pub priority: i32, // higher = more priority
}

impl Default for QueueConfig {
    fn default() -> Self {
        Self {
            id: QueueId::new(),
            name: String::new(),
            strategy: RouteStrategy::RoundRobin,
            max_size: 50,
            timeout_secs: 300,
            wrap_up_time_secs: 30,
            announce_position: true,
            announce_hold_time: true,
            music_on_hold: None,
            recording_enabled: false,
            priority: 0,
        }
    }
}

/// Queued call entry
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueuedCall {
    pub call_id: Uuid,
    pub from: String,
    pub to: String,
    pub skills: Vec<String>,
    pub priority: i32,
    pub enqueued_at: DateTime<Utc>,
    pub queue_start: Option<DateTime<Utc>>,
}

impl QueuedCall {
    pub fn wait_time(&self) -> Duration {
        (Utc::now() - self.enqueued_at)
            .to_std()
            .unwrap_or(Duration::ZERO)
    }

    pub fn queue_time(&self) -> Option<Duration> {
        self.queue_start
            .map(|t| (Utc::now() - t).to_std().unwrap_or(Duration::ZERO))
    }
}

/// Queue events
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum QueueEvent {
    CallEnqueued {
        queue_id: QueueId,
        call_id: Uuid,
        position: usize,
    },
    CallDequeued {
        queue_id: QueueId,
        call_id: Uuid,
        agent_id: Option<AgentId>,
    },
    CallAbandoned {
        queue_id: QueueId,
        call_id: Uuid,
        wait_time: Duration,
    },
    CallTimeout {
        queue_id: QueueId,
        call_id: Uuid,
    },
    AgentJoined {
        queue_id: QueueId,
        agent_id: AgentId,
    },
    AgentLeft {
        queue_id: QueueId,
        agent_id: AgentId,
    },
    QueueFull {
        queue_id: QueueId,
        call_id: Uuid,
    },
}

/// Call queue with routing strategy
pub struct CallQueue {
    config: QueueConfig,
    waiting_calls: DashMap<Uuid, QueuedCall>, // call_id -> call
    call_order: std::sync::Mutex<VecDeque<Uuid>>, // maintains order for FIFO
    event_tx: mpsc::UnboundedSender<QueueEvent>,
    round_robin_index: std::sync::atomic::AtomicUsize,
    stats: std::sync::RwLock<QueueStats>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct QueueStats {
    pub calls_received: u64,
    pub calls_answered: u64,
    pub calls_abandoned: u64,
    pub calls_timeout: u64,
    pub avg_wait_time_secs: f64,
    pub avg_talk_time_secs: f64,
    pub max_wait_time_secs: u64,
    pub current_waiting: usize,
    pub current_agents: usize,
}

impl CallQueue {
    pub fn new(config: QueueConfig) -> (Self, mpsc::UnboundedReceiver<QueueEvent>) {
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let queue = Self {
            config,
            waiting_calls: DashMap::new(),
            call_order: std::sync::Mutex::new(VecDeque::new()),
            event_tx,
            round_robin_index: std::sync::atomic::AtomicUsize::new(0),
            stats: std::sync::RwLock::new(QueueStats::default()),
        };
        (queue, event_rx)
    }

    pub fn id(&self) -> QueueId {
        self.config.id
    }

    pub fn name(&self) -> &str {
        &self.config.name
    }

    pub fn config(&self) -> &QueueConfig {
        &self.config
    }

    pub fn strategy(&self) -> RouteStrategy {
        self.config.strategy
    }

    /// Get current waiting count
    pub fn waiting_count(&self) -> usize {
        self.waiting_calls.len()
    }

    /// Get current queue position for a call
    pub fn position(&self, call_id: &Uuid) -> Option<usize> {
        let order = self.call_order.lock().unwrap();
        order.iter().position(|id| id == call_id).map(|p| p + 1)
    }

    /// Enqueue a call
    pub fn enqueue(&self, call: QueuedCall) -> Result<usize, QueueError> {
        if self.waiting_calls.len() >= self.config.max_size {
            let _ = self.event_tx.send(QueueEvent::QueueFull {
                queue_id: self.config.id,
                call_id: call.call_id,
            });
            return Err(QueueError::Full);
        }

        let position = self.waiting_calls.len() + 1;
        self.waiting_calls.insert(call.call_id, call.clone());
        self.call_order.lock().unwrap().push_back(call.call_id);

        let mut stats = self.stats.write().unwrap();
        stats.calls_received += 1;
        stats.current_waiting = self.waiting_calls.len();

        let _ = self.event_tx.send(QueueEvent::CallEnqueued {
            queue_id: self.config.id,
            call_id: call.call_id,
            position,
        });

        debug!(queue = %self.config.name, call_id = %call.call_id, position, "Call enqueued");
        Ok(position)
    }

    /// Dequeue the next call based on strategy
    pub fn dequeue(&self, agents: &[Arc<Agent>]) -> Option<QueuedCall> {
        let available_agents: Vec<_> = agents.iter().filter(|a| a.is_available()).collect();

        if available_agents.is_empty() {
            return None;
        }

        let call_id = match self.config.strategy {
            RouteStrategy::RoundRobin => self.dequeue_round_robin(&available_agents),
            RouteStrategy::LeastRecent => self.dequeue_least_recent(&available_agents),
            RouteStrategy::SkillBased => self.dequeue_skill_based(&available_agents),
            RouteStrategy::Priority => self.dequeue_priority(),
            RouteStrategy::RingAll => self.dequeue_ring_all(&available_agents),
        };

        if let Some(call_id) = call_id {
            if let Some((_, call)) = self.waiting_calls.remove(&call_id) {
                self.call_order.lock().unwrap().retain(|id| id != &call_id);

                let mut stats = self.stats.write().unwrap();
                stats.calls_answered += 1;
                stats.current_waiting = self.waiting_calls.len();
                if let Some(qt) = call.queue_time() {
                    let wait_secs = qt.as_secs();
                    stats.avg_wait_time_secs = (stats.avg_wait_time_secs
                        * (stats.calls_answered - 1) as f64
                        + wait_secs as f64)
                        / stats.calls_answered as f64;
                    stats.max_wait_time_secs = stats.max_wait_time_secs.max(wait_secs);
                }

                let _ = self.event_tx.send(QueueEvent::CallDequeued {
                    queue_id: self.config.id,
                    call_id,
                    agent_id: None, // will be set by caller
                });

                debug!(queue = %self.config.name, call_id = %call_id, "Call dequeued");
                return Some(call);
            }
        }
        None
    }

    fn dequeue_round_robin(&self, agents: &[&Arc<Agent>]) -> Option<Uuid> {
        if agents.is_empty() {
            return None;
        }
        let idx = self
            .round_robin_index
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            % agents.len();
        // For round-robin, we just take the first waiting call
        // The agent selection is done by the router
        self.call_order.lock().unwrap().front().copied()
    }

    fn dequeue_least_recent(&self, _agents: &[&Arc<Agent>]) -> Option<Uuid> {
        // Least recent = longest waiting agent gets the call
        // But we just return the first call in queue (FIFO)
        self.call_order.lock().unwrap().front().copied()
    }

    fn dequeue_skill_based(&self, agents: &[&Arc<Agent>]) -> Option<Uuid> {
        // Find a call that matches an available agent's skills
        let order = self.call_order.lock().unwrap();
        for call_id in order.iter() {
            if let Some(call) = self.waiting_calls.get(call_id) {
                for agent in agents {
                    let has_skill = call.skills.iter().any(|s| agent.skills().has_skill(s));
                    if has_skill || call.skills.is_empty() {
                        return Some(*call_id);
                    }
                }
            }
        }
        // Fallback to first call
        order.front().copied()
    }

    fn dequeue_priority(&self) -> Option<Uuid> {
        let order = self.call_order.lock().unwrap();
        let mut best: Option<Uuid> = None;
        let mut best_priority = i32::MIN;

        for call_id in order.iter() {
            if let Some(call) = self.waiting_calls.get(call_id) {
                if call.priority > best_priority {
                    best_priority = call.priority;
                    best = Some(*call_id);
                }
            }
        }
        best.or_else(|| order.front().copied())
    }

    fn dequeue_ring_all(&self, _agents: &[&Arc<Agent>]) -> Option<Uuid> {
        // Ring all - just return first call
        self.call_order.lock().unwrap().front().copied()
    }

    /// Remove a specific waiting call as answered (used when an agent answers).
    pub fn dequeue_call(&self, call_id: &Uuid) -> Option<QueuedCall> {
        let (_, call) = self.waiting_calls.remove(call_id)?;
        self.call_order.lock().unwrap().retain(|id| id != call_id);

        let mut stats = self.stats.write().unwrap();
        stats.calls_answered += 1;
        stats.current_waiting = self.waiting_calls.len();
        if let Some(qt) = call.queue_time() {
            let wait_secs = qt.as_secs();
            stats.avg_wait_time_secs =
                (stats.avg_wait_time_secs * (stats.calls_answered - 1) as f64 + wait_secs as f64)
                    / stats.calls_answered as f64;
            stats.max_wait_time_secs = stats.max_wait_time_secs.max(wait_secs);
        }

        let _ = self.event_tx.send(QueueEvent::CallDequeued {
            queue_id: self.config.id,
            call_id: *call_id,
            agent_id: None,
        });

        debug!(queue = %self.config.name, call_id = %call_id, "Call dequeued");
        Some(call)
    }

    /// Remove a call from queue (abandoned/timeout)
    pub fn remove_call(&self, call_id: &Uuid, abandoned: bool) -> Option<QueuedCall> {
        if let Some((_, call)) = self.waiting_calls.remove(call_id) {
            self.call_order.lock().unwrap().retain(|id| id != call_id);

            let mut stats = self.stats.write().unwrap();
            stats.current_waiting = self.waiting_calls.len();

            if abandoned {
                stats.calls_abandoned += 1;
                let wait_time = call.wait_time();
                let _ = self.event_tx.send(QueueEvent::CallAbandoned {
                    queue_id: self.config.id,
                    call_id: *call_id,
                    wait_time,
                });
            } else {
                stats.calls_timeout += 1;
                let _ = self.event_tx.send(QueueEvent::CallTimeout {
                    queue_id: self.config.id,
                    call_id: *call_id,
                });
            }

            Some(call)
        } else {
            None
        }
    }

    /// Get all waiting calls
    pub fn waiting_calls(&self) -> Vec<QueuedCall> {
        self.waiting_calls.iter().map(|e| e.clone()).collect()
    }

    /// Get queue stats
    pub fn stats(&self) -> QueueStats {
        self.stats.read().unwrap().clone()
    }

    /// Get event sender
    pub fn event_sender(&self) -> mpsc::UnboundedSender<QueueEvent> {
        self.event_tx.clone()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum QueueError {
    #[error("Queue is full")]
    Full,
    #[error("Call not found")]
    NotFound,
    #[error("Queue closed")]
    Closed,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{Agent, AgentConfig, AgentId, AgentSkills, AgentState};
    use chrono::Utc;
    use std::sync::Arc;
    use std::time::Duration;

    fn create_test_agent(id: AgentId, name: &str, available: bool) -> Arc<Agent> {
        let mut config = AgentConfig {
            id,
            name: name.to_string(),
            extension: "1000".to_string(),
            skills: AgentSkills::new(),
            max_concurrent_calls: 1,
            wrap_up_time_secs: 30,
            queues: vec![],
        };
        let agent = Arc::new(Agent::new(config));
        if available {
            agent.set_state(AgentState::Available);
        }
        agent
    }

    #[test]
    fn test_queue_enqueue_dequeue() {
        let config = QueueConfig {
            id: QueueId::new(),
            name: "test".to_string(),
            strategy: RouteStrategy::RoundRobin,
            max_size: 10,
            ..Default::default()
        };
        let (queue, _rx) = CallQueue::new(config);

        let call = QueuedCall {
            call_id: Uuid::new_v4(),
            from: "1001".to_string(),
            to: "2000".to_string(),
            skills: vec![],
            priority: 0,
            enqueued_at: Utc::now(),
            queue_start: Some(Utc::now()),
        };

        let pos = queue.enqueue(call).unwrap();
        assert_eq!(pos, 1);
        assert_eq!(queue.waiting_count(), 1);

        let agent = create_test_agent(AgentId::new(), "Agent1", true);
        let dequeued = queue.dequeue(&[agent]);
        assert!(dequeued.is_some());
        assert_eq!(queue.waiting_count(), 0);
    }

    #[test]
    fn test_queue_full() {
        let config = QueueConfig {
            id: QueueId::new(),
            name: "test".to_string(),
            strategy: RouteStrategy::RoundRobin,
            max_size: 2,
            ..Default::default()
        };
        let (queue, _rx) = CallQueue::new(config);

        for i in 0..3 {
            let call = QueuedCall {
                call_id: Uuid::new_v4(),
                from: format!("100{}", i),
                to: "2000".to_string(),
                skills: vec![],
                priority: 0,
                enqueued_at: Utc::now(),
                queue_start: Some(Utc::now()),
            };
            let result = queue.enqueue(call);
            if i < 2 {
                assert!(result.is_ok());
            } else {
                assert!(result.is_err());
            }
        }
    }

    #[test]
    fn test_priority_dequeue() {
        let config = QueueConfig {
            id: QueueId::new(),
            name: "test".to_string(),
            strategy: RouteStrategy::Priority,
            max_size: 10,
            ..Default::default()
        };
        let (queue, _rx) = CallQueue::new(config);

        // Enqueue low priority first
        let call1 = QueuedCall {
            call_id: Uuid::new_v4(),
            from: "1001".to_string(),
            to: "2000".to_string(),
            skills: vec![],
            priority: 1,
            enqueued_at: Utc::now(),
            queue_start: Some(Utc::now()),
        };
        queue.enqueue(call1).unwrap();

        // Enqueue high priority
        let call2 = QueuedCall {
            call_id: Uuid::new_v4(),
            from: "1002".to_string(),
            to: "2000".to_string(),
            skills: vec![],
            priority: 10,
            enqueued_at: Utc::now(),
            queue_start: Some(Utc::now()),
        };
        queue.enqueue(call2).unwrap();

        let agent = create_test_agent(AgentId::new(), "Agent1", true);
        let dequeued = queue.dequeue(&[agent]);
        assert!(dequeued.is_some());
        assert_eq!(dequeued.unwrap().priority, 10); // High priority should be dequeued first
    }
}
