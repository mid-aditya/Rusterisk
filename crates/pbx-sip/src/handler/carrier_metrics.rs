use std::collections::HashMap;
use std::time::{Duration, Instant};

use super::carrier_breaker::{CarrierBreaker, CarrierBreakerConfig, Outcome};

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

struct Attempt {
    carrier: String,
    answered_at: Option<Instant>,
    generation: Option<u64>,
}

#[derive(Default)]
pub(super) struct CarrierAccounting {
    active: HashMap<String, Attempt>,
    metrics: HashMap<String, CarrierMetrics>,
    breaker: Option<CarrierBreaker>,
}

impl CarrierAccounting {
    pub(super) fn with_breaker(config: CarrierBreakerConfig) -> Self {
        Self {
            breaker: Some(CarrierBreaker::new(config)),
            ..Self::default()
        }
    }

    pub(super) fn allows(&self, carrier: &str, now: Instant) -> bool {
        self.breaker
            .as_ref()
            .is_none_or(|breaker| breaker.allows(carrier, now))
    }

    pub(super) fn start(&mut self, key: &str, carrier: &str, now: Instant) {
        self.active.entry(key.to_owned()).or_insert_with(|| {
            self.metrics.entry(carrier.to_owned()).or_default().attempts += 1;
            Attempt {
                carrier: carrier.to_owned(),
                answered_at: None,
                generation: self
                    .breaker
                    .as_mut()
                    .and_then(|breaker| breaker.start(carrier, now)),
            }
        });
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
    fn carrier_metrics_count_attempts_and_finals_once_and_exclude_abandoned_calls_from_asr() {
        let now = Instant::now();
        let mut a = CarrierAccounting::default();
        let mut b = CarrierAccounting::default();
        a.start("failed", "carrier-a", now);
        a.start("failed", "carrier-a", now);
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
        a.final_response("retry", 200, now);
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
