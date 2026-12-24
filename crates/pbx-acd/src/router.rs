//! Call routing logic for ACD

use chrono::{Datelike, Timelike, Utc};
use dashmap::DashMap;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use tracing::debug;
use uuid::Uuid;

use crate::agent::{Agent, AgentId, AgentState};
use crate::queue::{CallQueue, QueueId, QueuedCall};

/// Routing strategy for queue
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteStrategy {
    /// Round-robin distribution among available agents
    #[serde(alias = "roundrobin")]
    RoundRobin,
    /// Route to least recently used agent
    #[serde(alias = "leastrecent")]
    LeastRecent,
    /// Skill-based routing
    #[serde(alias = "skillbased")]
    SkillBased,
    /// Priority-based (highest priority first)
    Priority,
    /// Ring all available agents simultaneously
    #[serde(alias = "ringall")]
    RingAll,
}

impl Default for RouteStrategy {
    fn default() -> Self {
        Self::RoundRobin
    }
}

/// Routing rule for matching calls to queues
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoutingRule {
    pub id: Uuid,
    pub name: String,
    pub priority: i32,
    pub conditions: Vec<RoutingCondition>,
    pub target_queue: QueueId,
    pub enabled: bool,
}

impl RoutingRule {
    pub fn new(name: String, target_queue: QueueId) -> Self {
        Self {
            id: Uuid::new_v4(),
            name,
            priority: 0,
            conditions: Vec::new(),
            target_queue,
            enabled: true,
        }
    }

    pub fn with_condition(mut self, condition: RoutingCondition) -> Self {
        self.conditions.push(condition);
        self
    }

    pub fn with_priority(mut self, priority: i32) -> Self {
        self.priority = priority;
        self
    }

    pub fn matches(&self, from: &str, to: &str, skills: &[String]) -> bool {
        if !self.enabled {
            return false;
        }
        self.conditions.iter().all(|c| c.matches(from, to, skills))
    }
}

/// Condition for routing rules
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum RoutingCondition {
    /// Match caller ID pattern
    CallerIdPattern(String),
    /// Match called number pattern
    CalledNumberPattern(String),
    /// Require specific skill
    RequireSkill(String),
    /// Time of day range (start_hour, end_hour)
    TimeOfDay(u8, u8),
    /// Day of week (0=Sunday, 6=Saturday)
    DayOfWeek(u8),
    /// Custom function (would need scripting)
    Custom(String),
}

impl RoutingCondition {
    pub fn matches(&self, from: &str, to: &str, skills: &[String]) -> bool {
        match self {
            RoutingCondition::CallerIdPattern(pattern) => Self::match_pattern(from, pattern),
            RoutingCondition::CalledNumberPattern(pattern) => Self::match_pattern(to, pattern),
            RoutingCondition::RequireSkill(skill) => skills.iter().any(|s| s == skill),
            RoutingCondition::TimeOfDay(start, end) => {
                let hour = Utc::now().hour() as u8;
                if *start <= *end {
                    hour >= *start && hour <= *end
                } else {
                    // Overnight range (e.g., 22-06)
                    hour >= *start || hour <= *end
                }
            }
            RoutingCondition::DayOfWeek(day) => {
                let wday = Utc::now().weekday().num_days_from_sunday() as u8;
                wday == *day
            }
            RoutingCondition::Custom(_) => true, // Would need scripting engine
        }
    }

    fn match_pattern(value: &str, pattern: &str) -> bool {
        // Simple pattern matching: * = any chars, ? = single char
        if pattern == "*" {
            return true;
        }
        let regex = pattern.replace("*", ".*").replace("?", ".");
        Regex::new(&format!("^{}$", regex))
            .map(|re| re.is_match(value))
            .unwrap_or(false)
    }
}

/// Router for matching calls to queues and agents
pub struct Router {
    rules: DashMap<Uuid, RoutingRule>,
    round_robin_counters: DashMap<QueueId, std::sync::atomic::AtomicUsize>,
}

impl Router {
    pub fn new() -> Self {
        Self {
            rules: DashMap::new(),
            round_robin_counters: DashMap::new(),
        }
    }

    /// Add a routing rule
    pub fn add_rule(&self, rule: RoutingRule) {
        self.rules.insert(rule.id, rule);
    }

    /// Remove a routing rule
    pub fn remove_rule(&self, id: &Uuid) -> bool {
        self.rules.remove(id).is_some()
    }

    /// Get all rules sorted by priority (highest first)
    pub fn get_rules(&self) -> Vec<RoutingRule> {
        let mut rules: Vec<_> = self.rules.iter().map(|r| r.clone()).collect();
        rules.sort_by(|a, b| b.priority.cmp(&a.priority));
        rules
    }

    /// Route a call to the best matching queue
    pub async fn route(
        &self,
        call_id: Uuid,
        from: String,
        to: String,
        skills: Vec<String>,
        queues: &DashMap<QueueId, Arc<CallQueue>>,
    ) -> Option<QueueId> {
        let rules = self.get_rules();

        for rule in rules {
            if rule.matches(&from, &to, &skills) {
                if let Some(queue) = queues.get(&rule.target_queue) {
                    debug!(
                        call_id = %call_id,
                        queue = %queue.name(),
                        rule = %rule.name,
                        "Call matched routing rule"
                    );
                    return Some(rule.target_queue);
                }
            }
        }

        // No matching rule - fallback to first queue with capacity
        for queue in queues.iter() {
            if queue.waiting_count() < queue.config().max_size {
                debug!(
                    call_id = %call_id,
                    queue = %queue.name(),
                    "Call routed to fallback queue"
                );
                return Some(queue.id());
            }
        }

        None
    }

    /// Select the best agent for a call from a queue
    pub fn select_agent(
        &self,
        queue_id: QueueId,
        call: &QueuedCall,
        agents: &[Arc<Agent>],
    ) -> Option<Arc<Agent>> {
        let available: Vec<_> = agents
            .iter()
            .filter(|a| a.is_available() && a.queues().contains(&queue_id))
            .cloned()
            .collect();

        if available.is_empty() {
            return None;
        }

        // Get queue config to determine strategy
        // For now, use a default strategy
        // In real implementation, we'd get this from the queue

        // Simple selection: first available agent with matching skills
        for agent in &available {
            let has_skill = call.skills.iter().any(|s| agent.skills().has_skill(s));
            if has_skill || call.skills.is_empty() {
                return Some(agent.clone());
            }
        }

        // Fallback to first available
        available.first().cloned()
    }

    /// Get next agent in round-robin for a queue
    pub fn next_round_robin_agent(
        &self,
        queue_id: QueueId,
        agents: &[Arc<Agent>],
    ) -> Option<Arc<Agent>> {
        let mut available: Vec<_> = agents
            .iter()
            .filter(|a| a.is_available() && a.queues().contains(&queue_id))
            .cloned()
            .collect();
        available.sort_by(|a, b| {
            a.extension()
                .cmp(b.extension())
                .then_with(|| a.name().cmp(b.name()))
        });

        if available.is_empty() {
            return None;
        }

        let counter = self
            .round_robin_counters
            .entry(queue_id)
            .or_insert_with(|| std::sync::atomic::AtomicUsize::new(0));

        let idx = counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % available.len();
        Some(available[idx].clone())
    }

    /// Get least recently used agent (longest idle)
    pub fn least_recent_agent(&self, agents: &[Arc<Agent>]) -> Option<Arc<Agent>> {
        let available: Vec<_> = agents
            .iter()
            .filter(|a| a.is_available())
            .cloned()
            .collect();

        if available.is_empty() {
            return None;
        }

        // In a real implementation, we'd track last call completion time
        // For now, return first available
        available.first().cloned()
    }
}

impl Default for Router {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::QueueId;

    #[test]
    fn test_routing_rule_matching() {
        let queue_id = QueueId::new();
        let rule = RoutingRule::new("Support".to_string(), queue_id)
            .with_condition(RoutingCondition::CalledNumberPattern("1*".to_string()))
            .with_condition(RoutingCondition::RequireSkill("support".to_string()));

        assert!(rule.matches("1001", "1234", &["support".to_string()]));
        assert!(!rule.matches("1001", "2234", &["support".to_string()]));
        assert!(!rule.matches("1001", "1234", &["sales".to_string()]));
    }

    #[test]
    fn test_time_of_day_condition() {
        let cond = RoutingCondition::TimeOfDay(9, 17);
        // This will depend on current time, so just test it doesn't panic
        let _ = cond.matches("1001", "2000", &[]);
    }
}
