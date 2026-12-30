use std::collections::HashMap;
use std::time::{Duration, Instant};

use super::carrier_breaker::{CarrierBreaker, CarrierBreakerConfig, Outcome};
use super::tenant_admission::{TenantAdmission, TenantLimits};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CarrierMetrics {
    pub attempts: u64,
    pub completed: u64,
    pub answered: u64,
    pub carrier_failures: u64,
    pub ended_answered: u64,
    pub answered_duration: Duration,
}

impl CarrierMetrics {
    pub fn asr(&self) -> Option<f64> {
        (self.completed != 0).then(|| self.answered as f64 / self.completed as f64)
    }

    pub fn average_call_duration_secs(&self) -> Option<f64> {
        (self.ended_answered != 0)
            .then(|| self.answered_duration.as_secs_f64() / self.ended_answered as f64)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnsweredCarrierRate {
    pub carrier: String,
    pub currency: String,
    pub micros_per_minute: u64,
}

struct Attempt {
    carrier: String,
    rate: Option<(String, u64)>,
    answered_at: Option<Instant>,
    generation: Option<u64>,
}

#[derive(Default)]
pub(super) struct CarrierAccounting {
    active: HashMap<String, Attempt>,
    metrics: HashMap<String, CarrierMetrics>,
    breaker: Option<CarrierBreaker>,
    limits: HashMap<String, TenantAdmission>,
}

impl CarrierAccounting {
    pub(super) fn set_breaker(&mut self, config: CarrierBreakerConfig) {
        self.breaker = Some(CarrierBreaker::new(config));
    }

    pub(super) fn set_limits(&mut self, limits: HashMap<String, TenantLimits>) {
        self.limits = limits
            .into_iter()
            .map(|(carrier, limit)| (carrier, TenantAdmission::new(limit)))
            .collect();
    }

    fn admit(&mut self, carrier: &str, now: Instant, start: bool) -> bool {
        if self
            .breaker
            .as_ref()
            .is_some_and(|breaker| !breaker.allows(carrier, now))
        {
            return false;
        }
        let Some(limits) = self.limits.get_mut(carrier) else {
            return true;
        };
        let active = if limits.config.max_concurrent.is_some() {
            self.active
                .values()
                .filter(|attempt| attempt.carrier == carrier)
                .count()
        } else {
            0
        };
        if start {
            limits.check(active, true, now).is_ok()
        } else {
            limits.preview(active, now).is_ok()
        }
    }

    pub(super) fn allows(&mut self, carrier: &str, now: Instant) -> bool {
        self.admit(carrier, now, false)
    }

    pub(super) fn start(&mut self, key: &str, carrier: &str, now: Instant) -> bool {
        if let Some(existing) = self.active.get(key) {
            return existing.carrier == carrier;
        }
        if !self.admit(carrier, now, true) {
            return false;
        }
        self.metrics.entry(carrier.to_owned()).or_default().attempts += 1;
        let generation = self
            .breaker
            .as_mut()
            .and_then(|breaker| breaker.start(carrier, now));
        self.active.insert(
            key.to_owned(),
            Attempt {
                carrier: carrier.to_owned(),
                rate: None,
                answered_at: None,
                generation,
            },
        );
        true
    }

    pub(super) fn pin_rate(&mut self, key: &str, currency: &str, micros_per_minute: u64) {
        if let Some(attempt) = self.active.get_mut(key) {
            attempt
                .rate
                .get_or_insert_with(|| (currency.to_owned(), micros_per_minute));
        }
    }

    pub(super) fn answered_rate(&self, key: &str) -> Option<AnsweredCarrierRate> {
        let attempt = self.active.get(key)?;
        attempt.answered_at?;
        let (currency, micros_per_minute) = attempt.rate.as_ref()?;
        Some(AnsweredCarrierRate {
            carrier: attempt.carrier.clone(),
            currency: currency.clone(),
            micros_per_minute: *micros_per_minute,
        })
    }

    pub(super) fn final_response(&mut self, key: &str, status: u16, now: Instant) {
        let outcome = match status {
            200..=299 => Outcome::Answered,
            500..=599 => Outcome::CarrierFailure,
            300..=499 | 600..=699 => Outcome::Unanswered,
            _ => return,
        };
        self.complete(key, outcome, now);
    }

    pub(super) fn timeout(&mut self, key: &str, now: Instant) -> bool {
        self.complete(key, Outcome::CarrierFailure, now)
    }

    fn complete(&mut self, key: &str, outcome: Outcome, now: Instant) -> bool {
        let Some(attempt) = self.active.get_mut(key) else {
            return false;
        };
        if attempt.answered_at.is_some() {
            return false;
        }
        if let (Some(breaker), Some(generation)) = (&mut self.breaker, attempt.generation) {
            breaker.outcome(&attempt.carrier, generation, outcome, now);
        }
        let metrics = self.metrics.entry(attempt.carrier.clone()).or_default();
        metrics.completed += 1;
        if matches!(outcome, Outcome::Answered) {
            metrics.answered += 1;
            attempt.answered_at = Some(now);
        } else {
            if matches!(outcome, Outcome::CarrierFailure) {
                metrics.carrier_failures += 1;
            }
            self.active.remove(key);
        }
        true
    }

    pub(super) fn end(&mut self, key: &str, now: Instant) {
        let Some(attempt) = self.active.remove(key) else {
            return;
        };
        let duration = attempt
            .answered_at
            .map(|time| now.saturating_duration_since(time));
        if let (Some(breaker), Some(generation)) = (&mut self.breaker, attempt.generation) {
            breaker.end(&attempt.carrier, generation, duration, now);
        }
        if let Some(duration) = duration {
            let metrics = self.metrics.entry(attempt.carrier).or_default();
            metrics.ended_answered += 1;
            metrics.answered_duration += duration;
        }
    }

    pub(super) fn is_answered(&self, key: &str) -> bool {
        self.active
            .get(key)
            .is_some_and(|attempt| attempt.answered_at.is_some())
    }

    pub(super) fn snapshot(&self, carrier: &str) -> Option<CarrierMetrics> {
        self.metrics.get(carrier).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn carrier_limits_count_emitted_attempts_and_release_slots_on_final_timeout_or_end() {
        let now = Instant::now();
        let limits = TenantLimits {
            max_cps: Some(2),
            max_concurrent: Some(1),
        };
        let mut tenant = CarrierAccounting::default();
        let mut other = CarrierAccounting::default();
        tenant.set_limits(HashMap::from([
            ("cheap".into(), limits),
            ("alternate".into(), limits),
        ]));
        other.set_limits(HashMap::from([("cheap".into(), limits)]));
        assert!(tenant.allows("cheap", now));
        assert!(tenant.allows("cheap", now));
        assert!(tenant.start("first", "cheap", now));
        assert!(tenant.start("first", "cheap", now));
        tenant.final_response("first", 180, now);
        assert!(!tenant.start("blocked", "cheap", now));
        assert!(other.start("blocked", "cheap", now));
        assert!(tenant.start("other-call", "alternate", now));
        tenant.final_response("first", 503, now);
        assert!(tenant.start("second", "cheap", now));
        assert!(tenant.timeout("second", now));
        assert!(!tenant.allows("cheap", now));
        assert_eq!(tenant.snapshot("cheap").unwrap().attempts, 2);
        tenant.final_response("other-call", 200, now);
        assert!(!tenant.allows("alternate", now));
        tenant.end("other-call", now);
        assert!(tenant.start("third", "alternate", now));
        tenant.end("third", now);
        assert!(!tenant.allows("alternate", now));
        assert!(tenant.start("fourth", "alternate", now + Duration::from_secs(1)));
        assert!(tenant.start("fifth", "cheap", now + Duration::from_secs(1)));
    }

    #[test]
    fn carrier_metrics_count_attempts_and_finals_once_and_exclude_abandoned_calls_from_asr() {
        let now = Instant::now();
        let mut a = CarrierAccounting::default();
        let mut b = CarrierAccounting::default();
        a.start("failed", "carrier-a", now);
        a.start("failed", "carrier-a", now);
        a.pin_rate("failed", "USD", 200);
        assert!(a.answered_rate("failed").is_none());
        a.final_response("failed", 180, now);
        assert_eq!(a.snapshot("carrier-a").unwrap().asr(), None);
        a.final_response("failed", 503, now);
        a.final_response("failed", 503, now);
        a.start("busy", "carrier-a", now);
        a.final_response("busy", 486, now);
        a.start("cancelled", "carrier-a", now);
        a.end("cancelled", now);
        a.final_response("cancelled", 487, now);
        assert!(!a.timeout("cancelled", now));
        assert_eq!(
            a.snapshot("carrier-a"),
            Some(CarrierMetrics {
                attempts: 3,
                completed: 2,
                carrier_failures: 1,
                ..Default::default()
            })
        );
        a.start("retry", "carrier-b", now);
        a.pin_rate("retry", "USD", 300);
        a.final_response("retry", 200, now);
        a.pin_rate("retry", "USD", 900);
        assert!(a.answered_rate("failed").is_none());
        assert_eq!(
            a.answered_rate("retry"),
            Some(AnsweredCarrierRate {
                carrier: "carrier-b".into(),
                currency: "USD".into(),
                micros_per_minute: 300,
            })
        );
        a.final_response("retry", 200, now + Duration::from_secs(3));
        assert!(!a.timeout("retry", now));
        assert_eq!(a.snapshot("carrier-b").unwrap().asr(), Some(1.0));
        assert_eq!(
            a.snapshot("carrier-b")
                .unwrap()
                .average_call_duration_secs(),
            None
        );
        a.end("retry", now + Duration::from_secs(12));
        a.end("retry", now + Duration::from_secs(13));
        assert_eq!(
            a.snapshot("carrier-b")
                .unwrap()
                .average_call_duration_secs(),
            Some(12.0)
        );

        b.start("failed", "carrier-a", now);
        b.final_response("failed", 200, now);
        assert_eq!(b.snapshot("carrier-a").unwrap().asr(), Some(1.0));
        assert_eq!(a.snapshot("carrier-a").unwrap().asr(), Some(0.0));
    }
}
