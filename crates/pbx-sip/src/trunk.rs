use std::collections::HashSet;
use std::time::Instant;

use dashmap::DashMap;
use pbx_core::Trunk;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrunkLimitError {
    ConcurrentLimit,
    CpsLimit,
}

struct TrunkState {
    tokens: f64,
    last_refill: Instant,
    active: HashSet<String>,
}

#[derive(Default)]
pub struct TrunkLimits {
    states: DashMap<String, TrunkState>,
    active_calls: DashMap<String, String>,
}

impl TrunkLimits {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reserve(
        &self,
        trunk: &Trunk,
        call_id: &str,
        now: Instant,
    ) -> Result<(), TrunkLimitError> {
        if let Some(existing) = self.active_calls.get(call_id) {
            if existing.value() == &trunk.id {
                return Ok(());
            }
        }
        let initial_tokens = trunk.max_cps.map(f64::from).unwrap_or(0.0);
        let mut state = self
            .states
            .entry(trunk.id.clone())
            .or_insert_with(|| TrunkState {
                tokens: initial_tokens,
                last_refill: now,
                active: HashSet::new(),
            });
        if let Some(max_concurrent) = trunk.max_concurrent {
            if state.active.len() >= max_concurrent as usize {
                return Err(TrunkLimitError::ConcurrentLimit);
            }
        }
        if let Some(max_cps) = trunk.max_cps {
            if max_cps == 0 {
                return Err(TrunkLimitError::CpsLimit);
            }
            let elapsed = now
                .saturating_duration_since(state.last_refill)
                .as_secs_f64();
            if elapsed > 0.0 {
                state.tokens =
                    (state.tokens + elapsed * f64::from(max_cps)).min(f64::from(max_cps));
                state.last_refill = now;
            }
            if state.tokens < 1.0 {
                return Err(TrunkLimitError::CpsLimit);
            }
            state.tokens -= 1.0;
        }
        state.active.insert(call_id.to_string());
        self.active_calls
            .insert(call_id.to_string(), trunk.id.clone());
        Ok(())
    }

    pub fn release_call(&self, call_id: &str) {
        if let Some((_, trunk_id)) = self.active_calls.remove(call_id) {
            if let Some(mut state) = self.states.get_mut(&trunk_id) {
                state.active.remove(call_id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn trunk() -> Trunk {
        Trunk::new("carrier", "ep-trunk").with_prefix("1")
    }

    #[test]
    fn cps_limit_refills_over_time() {
        let limits = TrunkLimits::new();
        let trunk = trunk().with_max_cps(2);
        let t0 = Instant::now();
        assert_eq!(limits.reserve(&trunk, "call-1", t0), Ok(()));
        assert_eq!(limits.reserve(&trunk, "call-2", t0), Ok(()));
        assert_eq!(
            limits.reserve(&trunk, "call-3", t0),
            Err(TrunkLimitError::CpsLimit)
        );

        let later = t0 + Duration::from_millis(500);
        assert_eq!(limits.reserve(&trunk, "call-3", later), Ok(()));
        assert_eq!(
            limits.reserve(&trunk, "call-4", later),
            Err(TrunkLimitError::CpsLimit)
        );
    }

    #[test]
    fn concurrency_limit_releases_per_call_and_is_idempotent() {
        let limits = TrunkLimits::new();
        let trunk = trunk().with_max_concurrent(2);
        let now = Instant::now();
        assert_eq!(limits.reserve(&trunk, "call-1", now), Ok(()));
        assert_eq!(limits.reserve(&trunk, "call-1", now), Ok(()));
        assert_eq!(limits.reserve(&trunk, "call-2", now), Ok(()));
        assert_eq!(
            limits.reserve(&trunk, "call-3", now),
            Err(TrunkLimitError::ConcurrentLimit)
        );

        limits.release_call("call-2");
        assert_eq!(limits.reserve(&trunk, "call-3", now), Ok(()));
        limits.release_call("missing");
        limits.release_call("call-1");
        limits.release_call("call-3");
        assert_eq!(limits.reserve(&trunk, "call-4", now), Ok(()));
        assert_eq!(limits.reserve(&trunk, "call-5", now), Ok(()));
        assert_eq!(
            limits.reserve(&trunk, "call-6", now),
            Err(TrunkLimitError::ConcurrentLimit)
        );
    }

    #[test]
    fn concurrency_rejection_does_not_consume_cps_token() {
        let limits = TrunkLimits::new();
        let trunk = trunk().with_max_cps(2).with_max_concurrent(1);
        let now = Instant::now();
        assert_eq!(limits.reserve(&trunk, "call-1", now), Ok(()));
        assert_eq!(
            limits.reserve(&trunk, "call-2", now),
            Err(TrunkLimitError::ConcurrentLimit)
        );
        limits.release_call("call-1");
        assert_eq!(limits.reserve(&trunk, "call-2", now), Ok(()));
        limits.release_call("call-2");
        assert_eq!(
            limits.reserve(&trunk, "call-3", now),
            Err(TrunkLimitError::CpsLimit)
        );
    }
}
