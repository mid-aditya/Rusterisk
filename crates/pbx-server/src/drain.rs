//! Drain state machine used by the server loop during graceful upgrades.

use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrainStatus {
    Draining { remaining: usize },
    Complete,
    TimedOut { remaining: usize },
}

pub struct DrainTracker {
    timeout: Duration,
    deadline: Option<Instant>,
}

impl DrainTracker {
    pub fn new(timeout: Duration) -> Self {
        Self {
            timeout,
            deadline: None,
        }
    }

    pub fn is_started(&self) -> bool {
        self.deadline.is_some()
    }

    pub fn start(&mut self, now: Instant) {
        self.deadline = Some(now + self.timeout);
    }

    pub fn check(&self, now: Instant, active_calls: usize) -> DrainStatus {
        let Some(deadline) = self.deadline else {
            return DrainStatus::Draining {
                remaining: active_calls,
            };
        };
        if active_calls == 0 {
            DrainStatus::Complete
        } else if now >= deadline {
            DrainStatus::TimedOut {
                remaining: active_calls,
            }
        } else {
            DrainStatus::Draining {
                remaining: active_calls,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completes_when_active_calls_reach_zero() {
        let now = Instant::now();
        let mut tracker = DrainTracker::new(Duration::from_secs(30));
        assert!(!tracker.is_started());
        assert_eq!(
            tracker.check(now, 2),
            DrainStatus::Draining { remaining: 2 }
        );
        tracker.start(now);
        assert!(tracker.is_started());
        assert_eq!(
            tracker.check(now + Duration::from_secs(5), 1),
            DrainStatus::Draining { remaining: 1 }
        );
        assert_eq!(
            tracker.check(now + Duration::from_secs(10), 0),
            DrainStatus::Complete
        );
    }

    #[test]
    fn times_out_with_remaining_calls() {
        let now = Instant::now();
        let mut tracker = DrainTracker::new(Duration::from_secs(5));
        tracker.start(now);
        assert_eq!(
            tracker.check(now + Duration::from_secs(4), 3),
            DrainStatus::Draining { remaining: 3 }
        );
        assert_eq!(
            tracker.check(now + Duration::from_secs(5), 3),
            DrainStatus::TimedOut { remaining: 3 }
        );
    }
}
