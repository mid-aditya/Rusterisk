//! Agent management for ACD

use crate::queue::QueueId;
use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::Instant;
use uuid::Uuid;

/// Unique agent identifier
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AgentId(Uuid);

impl AgentId {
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

impl Default for AgentId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for AgentId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Agent skills for skill-based routing
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AgentSkills {
    skills: Vec<String>,
    levels: HashMap<String, u8>, // skill -> level (1-10)
}

impl AgentSkills {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_skill(&mut self, skill: String, level: u8) {
        self.skills.push(skill.clone());
        self.levels.insert(skill, level.min(10));
    }

    pub fn has_skill(&self, skill: &str) -> bool {
        self.skills.iter().any(|s| s == skill)
    }

    pub fn get_level(&self, skill: &str) -> Option<u8> {
        self.levels.get(skill).copied()
    }

    pub fn skills(&self) -> &[String] {
        &self.skills
    }
}

/// Agent state in the ACD
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentState {
    /// Agent is logged in and available for calls
    Available,
    /// Agent is on a call
    OnCall,
    /// Agent is in wrap-up/after-call work
    WrapUp,
    /// Agent is paused (break, meeting, etc.)
    Paused(String), // reason
    /// Agent is logged out
    LoggedOut,
    /// Agent is ringing (call offered)
    Ringing,
}

/// Agent configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentConfig {
    pub id: AgentId,
    pub name: String,
    pub extension: String,
    pub skills: AgentSkills,
    pub max_concurrent_calls: usize,
    pub wrap_up_time_secs: u64,
    pub queues: Vec<QueueId>, // queues this agent belongs to
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            id: AgentId::new(),
            name: String::new(),
            extension: String::new(),
            skills: AgentSkills::new(),
            max_concurrent_calls: 1,
            wrap_up_time_secs: 30,
            queues: Vec::new(),
        }
    }
}

/// Agent in the ACD system
pub struct Agent {
    config: AgentConfig,
    state: std::sync::RwLock<AgentState>,
    current_calls: DashMap<Uuid, Instant>, // call_id -> start_time
    stats: std::sync::RwLock<AgentStats>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AgentStats {
    pub calls_handled: u64,
    pub total_talk_time_secs: u64,
    pub total_hold_time_secs: u64,
    pub total_wrap_up_time_secs: u64,
    pub avg_handle_time_secs: f64,
    pub occupancy_rate: f64,
}

impl Agent {
    pub fn new(config: AgentConfig) -> Self {
        Self {
            config,
            state: std::sync::RwLock::new(AgentState::LoggedOut),
            current_calls: DashMap::new(),
            stats: std::sync::RwLock::new(AgentStats::default()),
        }
    }

    pub fn id(&self) -> AgentId {
        self.config.id
    }

    pub fn name(&self) -> &str {
        &self.config.name
    }

    pub fn extension(&self) -> &str {
        &self.config.extension
    }

    pub fn config(&self) -> &AgentConfig {
        &self.config
    }

    pub fn state(&self) -> AgentState {
        self.state.read().unwrap().clone()
    }

    pub fn set_state(&self, state: AgentState) {
        *self.state.write().unwrap() = state;
    }

    pub fn skills(&self) -> &AgentSkills {
        &self.config.skills
    }

    pub fn queues(&self) -> &[QueueId] {
        &self.config.queues
    }

    pub fn is_available(&self) -> bool {
        let state = self.state();
        matches!(state, AgentState::Available)
            && self.current_calls.len() < self.config.max_concurrent_calls
    }

    pub fn add_call(&self, call_id: Uuid) {
        self.current_calls.insert(call_id, Instant::now());
        self.set_state(AgentState::OnCall);
    }

    pub fn remove_call(&self, call_id: Uuid) -> Option<Instant> {
        let removed = self.current_calls.remove(&call_id);
        if self.current_calls.is_empty() {
            self.set_state(AgentState::WrapUp);
        }
        removed.map(|(_, t)| t)
    }

    pub fn current_calls(&self) -> Vec<Uuid> {
        self.current_calls.iter().map(|e| *e.key()).collect()
    }

    pub fn call_count(&self) -> usize {
        self.current_calls.len()
    }

    pub fn max_concurrent_calls(&self) -> usize {
        self.config.max_concurrent_calls
    }

    pub fn wrap_up_time_secs(&self) -> u64 {
        self.config.wrap_up_time_secs
    }

    pub fn stats(&self) -> AgentStats {
        self.stats.read().unwrap().clone()
    }

    pub fn record_call_handled(
        &self,
        talk_time_secs: u64,
        hold_time_secs: u64,
        wrap_up_time_secs: u64,
    ) {
        let mut stats = self.stats.write().unwrap();
        stats.calls_handled += 1;
        stats.total_talk_time_secs += talk_time_secs;
        stats.total_hold_time_secs += hold_time_secs;
        stats.total_wrap_up_time_secs += wrap_up_time_secs;
        let total_time =
            stats.total_talk_time_secs + stats.total_hold_time_secs + stats.total_wrap_up_time_secs;
        stats.avg_handle_time_secs = total_time as f64 / stats.calls_handled as f64;
        // Occupancy would need shift time tracking
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_agent_creation() {
        let config = AgentConfig {
            id: AgentId::new(),
            name: "Test Agent".to_string(),
            extension: "1001".to_string(),
            skills: AgentSkills::new(),
            max_concurrent_calls: 2,
            wrap_up_time_secs: 30,
            queues: vec![],
        };
        let agent = Agent::new(config);
        assert_eq!(agent.name(), "Test Agent");
        assert_eq!(agent.extension(), "1001");
        assert_eq!(agent.state(), AgentState::LoggedOut);
        assert!(agent.is_available() == false); // logged out
    }

    #[test]
    fn test_agent_skills() {
        let mut skills = AgentSkills::new();
        skills.add_skill("support".to_string(), 8);
        skills.add_skill("sales".to_string(), 5);
        assert!(skills.has_skill("support"));
        assert!(skills.has_skill("sales"));
        assert!(!skills.has_skill("billing"));
        assert_eq!(skills.get_level("support"), Some(8));
    }
}
