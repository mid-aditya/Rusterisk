use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CarrierBreakerConfig {
    pub sample_window: usize,
    pub min_samples: usize,
    pub cooldown_secs: u64,
    pub max_failure_percent: Option<u8>,
    pub min_asr_percent: Option<u8>,
    pub min_acd_secs: Option<u64>,
}

impl CarrierBreakerConfig {
    pub(crate) fn validate(self) -> Result<Self, &'static str> {
        if !(1..=1024).contains(&self.sample_window)
            || !(1..=self.sample_window).contains(&self.min_samples)
            || !(1..=3600).contains(&self.cooldown_secs)
            || self.max_failure_percent.is_some_and(|pct| pct >= 100)
            || self
                .min_asr_percent
                .is_some_and(|pct| !(1..=100).contains(&pct))
            || self
                .min_acd_secs
                .is_some_and(|secs| !(1..=86400).contains(&secs))
            || (self.max_failure_percent.is_none()
                && self.min_asr_percent.is_none()
                && self.min_acd_secs.is_none())
        {
            return Err(
                "invalid carrier breaker sample window, minimum samples, cooldown or thresholds",
            );
        }
        Ok(self)
    }
}

#[derive(Default)]
enum Phase {
    #[default]
    Closed,
    Open(Instant),
    Probe,
}

#[derive(Clone, Copy)]
pub(super) enum Outcome {
    Answered,
    CarrierFailure,
    Unanswered,
}

#[derive(Default)]
struct Carrier {
    phase: Phase,
    generation: u64,
    outcomes: VecDeque<Outcome>,
    durations: VecDeque<Duration>,
}

impl Carrier {
    fn open(&mut self, now: Instant) {
        self.generation += 1;
        self.phase = Phase::Open(now);
        self.outcomes.clear();
        self.durations.clear();
    }

    fn allows(&self, config: CarrierBreakerConfig, now: Instant) -> bool {
        match self.phase {
            Phase::Closed => true,
            Phase::Open(since) => {
                now.saturating_duration_since(since).as_secs() >= config.cooldown_secs
            }
            Phase::Probe => false,
        }
    }
}

pub(super) struct CarrierBreaker {
    config: CarrierBreakerConfig,
    carriers: HashMap<String, Carrier>,
}

impl CarrierBreaker {
    pub(super) fn new(config: CarrierBreakerConfig) -> Self {
        Self {
            config,
            carriers: HashMap::new(),
        }
    }

    pub(super) fn allows(&self, id: &str, now: Instant) -> bool {
        self.carriers
            .get(id)
            .is_none_or(|carrier| carrier.allows(self.config, now))
    }

    pub(super) fn start(&mut self, id: &str, now: Instant) -> Option<u64> {
        let carrier = self.carriers.entry(id.to_string()).or_default();
        if !carrier.allows(self.config, now) {
            return None;
        }
        if matches!(carrier.phase, Phase::Open(_)) {
            carrier.phase = Phase::Probe;
        }
        Some(carrier.generation)
    }

    pub(super) fn outcome(&mut self, id: &str, generation: u64, outcome: Outcome, now: Instant) {
        let Some(carrier) = self
            .carriers
            .get_mut(id)
            .filter(|c| c.generation == generation)
        else {
            return;
        };
        match carrier.phase {
            Phase::Probe if matches!(outcome, Outcome::CarrierFailure) => {
                carrier.open(now);
                return;
            }
            Phase::Probe => {
                carrier.phase = Phase::Closed;
                return;
            }
            Phase::Open(_) => return,
            Phase::Closed => {}
        }
        push_sample(&mut carrier.outcomes, self.config.sample_window, outcome);
        let len = carrier.outcomes.len();
        if len < self.config.min_samples {
            return;
        }
        let failed = carrier
            .outcomes
            .iter()
            .filter(|o| matches!(o, Outcome::CarrierFailure))
            .count();
        let answered = carrier
            .outcomes
            .iter()
            .filter(|o| matches!(o, Outcome::Answered))
            .count();
        if self
            .config
            .max_failure_percent
            .is_some_and(|pct| failed * 100 > len * usize::from(pct))
            || self
                .config
                .min_asr_percent
                .is_some_and(|pct| answered * 100 < len * usize::from(pct))
        {
            carrier.open(now);
        }
    }

    pub(super) fn end(
        &mut self,
        id: &str,
        generation: u64,
        duration: Option<Duration>,
        now: Instant,
    ) {
        let Some(carrier) = self
            .carriers
            .get_mut(id)
            .filter(|c| c.generation == generation)
        else {
            return;
        };
        match (duration, &carrier.phase) {
            (None, Phase::Probe) => carrier.open(now),
            (Some(duration), Phase::Closed) => {
                let Some(min_secs) = self.config.min_acd_secs else {
                    return;
                };
                push_sample(&mut carrier.durations, self.config.sample_window, duration);
                let len = carrier.durations.len();
                if len >= self.config.min_samples {
                    let total: u128 = carrier.durations.iter().map(Duration::as_nanos).sum();
                    if total < Duration::from_secs(min_secs).as_nanos() * len as u128 {
                        carrier.open(now);
                    }
                }
            }
            _ => {}
        }
    }
}

fn push_sample<T>(samples: &mut VecDeque<T>, limit: usize, sample: T) {
    if samples.len() == limit {
        samples.pop_front();
    }
    samples.push_back(sample);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> CarrierBreakerConfig {
        CarrierBreakerConfig {
            sample_window: 2,
            min_samples: 2,
            cooldown_secs: 10,
            max_failure_percent: Some(25),
            min_asr_percent: None,
            min_acd_secs: None,
        }
    }

    #[test]
    fn carrier_breaker_allows_one_probe_and_ignores_stale_results() {
        let now = Instant::now();
        let mut breaker = CarrierBreaker::new(config());
        let initial = breaker.start("a", now).unwrap();
        breaker.outcome("a", initial, Outcome::CarrierFailure, now);
        assert!(breaker.allows("a", now));
        breaker.outcome("a", initial, Outcome::Unanswered, now);
        assert!(!breaker.allows("a", now));
        assert!(breaker.allows("b", now));

        let next = now + Duration::from_secs(10);
        let probe = breaker.start("a", next).unwrap();
        assert!(breaker.start("a", next).is_none());
        breaker.outcome("a", initial, Outcome::Answered, next);
        assert!(!breaker.allows("a", next));
        breaker.end("a", probe, None, next);
        assert!(breaker.start("a", next).is_none());

        let next = next + Duration::from_secs(10);
        let probe = breaker.start("a", next).unwrap();
        breaker.outcome("a", probe, Outcome::CarrierFailure, next);
        assert!(!breaker.allows("a", next));
        let next = next + Duration::from_secs(10);
        let probe = breaker.start("a", next).unwrap();
        breaker.outcome("a", probe, Outcome::Answered, next);
        assert!(breaker.allows("a", next));
    }

    #[test]
    fn carrier_breaker_checks_asr_and_acd_separately_after_minimum_samples() {
        let now = Instant::now();
        let mut breaker = CarrierBreaker::new(CarrierBreakerConfig {
            max_failure_percent: None,
            min_asr_percent: Some(75),
            min_acd_secs: Some(10),
            ..config()
        });
        let asr = breaker.start("asr", now).unwrap();
        breaker.outcome("asr", asr, Outcome::Unanswered, now);
        assert!(breaker.allows("asr", now));
        breaker.outcome("asr", asr, Outcome::Answered, now);
        assert!(!breaker.allows("asr", now));

        let acd = breaker.start("acd", now).unwrap();
        breaker.outcome("acd", acd, Outcome::Answered, now);
        breaker.end("acd", acd, Some(Duration::from_secs(4)), now);
        assert!(breaker.allows("acd", now));
        breaker.outcome("acd", acd, Outcome::Answered, now);
        breaker.end("acd", acd, Some(Duration::from_secs(14)), now);
        assert!(!breaker.allows("acd", now));
    }
}
