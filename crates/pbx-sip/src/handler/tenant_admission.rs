use std::collections::VecDeque;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TenantLimits {
    pub max_cps: Option<u32>,
    pub max_concurrent: Option<u32>,
}

impl TenantLimits {
    pub(crate) fn validate(self) -> Result<Self, &'static str> {
        if self.max_cps.is_some_and(|cps| !(1..=10_000).contains(&cps))
            || self.max_concurrent == Some(0)
            || (self.max_cps.is_none() && self.max_concurrent.is_none())
        {
            return Err("tenant limits require max_cps (1 to 10000) or a positive max_concurrent");
        }
        Ok(self)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum TenantLimitError {
    Concurrency,
    Cps,
}

pub(super) struct TenantAdmission {
    pub(super) config: TenantLimits,
    arrivals: VecDeque<Instant>,
}

impl TenantAdmission {
    pub(super) fn new(config: TenantLimits) -> Self {
        Self {
            config,
            arrivals: VecDeque::new(),
        }
    }

    pub(super) fn check(
        &mut self,
        active: usize,
        count_attempt: bool,
        now: Instant,
    ) -> Result<(), TenantLimitError> {
        if self
            .config
            .max_concurrent
            .is_some_and(|max| active >= max as usize)
        {
            return Err(TenantLimitError::Concurrency);
        }
        if count_attempt && self.config.max_cps.is_some() {
            self.check_cps(now)?;
            self.arrivals.push_back(now);
        }
        Ok(())
    }

    pub(super) fn preview(&mut self, active: usize, now: Instant) -> Result<(), TenantLimitError> {
        self.check(active, false, now)?;
        self.check_cps(now)
    }

    fn check_cps(&mut self, now: Instant) -> Result<(), TenantLimitError> {
        if let Some(max) = self.config.max_cps {
            while self.arrivals.front().is_some_and(|arrival| {
                now.saturating_duration_since(*arrival) >= Duration::from_secs(1)
            }) {
                self.arrivals.pop_front();
            }
            if self.arrivals.len() >= max as usize {
                return Err(TenantLimitError::Cps);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tenant_admission_has_a_rolling_window_and_checks_concurrency_before_spending_cps() {
        let config = TenantLimits {
            max_cps: Some(2),
            max_concurrent: Some(1),
        };
        let mut a = TenantAdmission::new(config);
        let mut b = TenantAdmission::new(config);
        let now = Instant::now();
        assert_eq!(a.check(0, true, now), Ok(()));
        assert_eq!(a.check(1, true, now), Err(TenantLimitError::Concurrency));
        assert_eq!(a.check(0, true, now + Duration::from_millis(500)), Ok(()));
        assert_eq!(a.check(0, false, now + Duration::from_millis(999)), Ok(()));
        assert_eq!(
            a.check(1, false, now + Duration::from_millis(999)),
            Err(TenantLimitError::Concurrency)
        );
        assert_eq!(
            a.check(0, true, now + Duration::from_millis(999)),
            Err(TenantLimitError::Cps)
        );
        assert_eq!(b.check(0, true, now + Duration::from_millis(999)), Ok(()));
        assert_eq!(a.check(0, true, now + Duration::from_secs(1)), Ok(()));
        assert_eq!(
            a.check(0, true, now + Duration::from_millis(1_001)),
            Err(TenantLimitError::Cps)
        );
    }
}
