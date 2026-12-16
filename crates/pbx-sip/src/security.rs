use std::net::IpAddr;
use std::time::{Duration, Instant};

use dashmap::DashMap;

use crate::error::SipError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AclAction {
    Allow,
    Deny,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AclRule {
    pub action: AclAction,
    pub ip: IpAddr,
    pub prefix: u8,
}

impl AclRule {
    pub fn new(action: AclAction, cidr: &str) -> Result<Self, SipError> {
        let value = cidr.trim();
        let (ip_part, prefix_part) = value.split_once('/').map_or((value, None), |(ip, prefix)| {
            (ip.trim(), Some(prefix.trim()))
        });
        let ip = ip_part
            .parse::<IpAddr>()
            .map_err(|_| SipError::InvalidSecurityRule(format!("invalid IP in `{cidr}`")))?;
        let max_prefix = if ip.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix_part {
            Some(prefix) => prefix.parse::<u8>().map_err(|_| {
                SipError::InvalidSecurityRule(format!("invalid prefix in `{cidr}`"))
            })?,
            None => max_prefix,
        };
        if prefix > max_prefix {
            return Err(SipError::InvalidSecurityRule(format!(
                "prefix out of range in `{cidr}`"
            )));
        }
        Ok(Self { action, ip, prefix })
    }

    pub fn parse(value: &str) -> Result<Self, SipError> {
        let trimmed = value.trim();
        let (action, cidr) = trimmed.split_once(char::is_whitespace).ok_or_else(|| {
            SipError::InvalidSecurityRule(format!("expected `allow|deny <cidr>`, got `{value}`"))
        })?;
        let action = match action.trim().to_ascii_lowercase().as_str() {
            "allow" => AclAction::Allow,
            "deny" => AclAction::Deny,
            _ => {
                return Err(SipError::InvalidSecurityRule(format!(
                    "unknown ACL action in `{value}`"
                )))
            }
        };
        Self::new(action, cidr.trim())
    }

    pub fn matches(&self, ip: IpAddr) -> bool {
        match (self.ip, ip) {
            (IpAddr::V4(network), IpAddr::V4(address)) => {
                if self.prefix == 0 {
                    return true;
                }
                let mask = u32::MAX << (32 - u32::from(self.prefix));
                (u32::from(network) & mask) == (u32::from(address) & mask)
            }
            (IpAddr::V6(network), IpAddr::V6(address)) => {
                if self.prefix == 0 {
                    return true;
                }
                let mask = u128::MAX << (128 - u32::from(self.prefix));
                (u128::from(network) & mask) == (u128::from(address) & mask)
            }
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RateLimitConfig {
    pub burst: u32,
    pub refill_per_second: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fail2banConfig {
    pub max_failures: u32,
    pub window: Duration,
    pub ban_duration: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecurityEvent {
    AclDenied {
        ip: IpAddr,
    },
    IpBanned {
        ip: IpAddr,
    },
    RateLimited {
        ip: IpAddr,
        retry_after_secs: Option<u64>,
    },
    AuthFailed {
        ip: IpAddr,
        username: Option<String>,
    },
    AuthBanned {
        ip: IpAddr,
        failures: u32,
        ban_seconds: u64,
    },
}

impl SecurityEvent {
    pub fn log_line(&self) -> String {
        match self {
            SecurityEvent::AclDenied { ip } => format!("SECURITY acl_denied ip={ip}"),
            SecurityEvent::IpBanned { ip } => format!("SECURITY ip_banned ip={ip}"),
            SecurityEvent::RateLimited {
                ip,
                retry_after_secs,
            } => format!(
                "SECURITY rate_limited ip={ip} retry_after={}",
                retry_after_secs
                    .map(|seconds| seconds.to_string())
                    .unwrap_or_else(|| "-".to_string())
            ),
            SecurityEvent::AuthFailed { ip, username } => {
                let username = username
                    .as_deref()
                    .map(sanitize_field)
                    .unwrap_or_else(|| "-".to_string());
                format!("SECURITY auth_failure ip={ip} username={username}")
            }
            SecurityEvent::AuthBanned {
                ip,
                failures,
                ban_seconds,
            } => format!(
                "SECURITY auth_banned ip={ip} failures={failures} ban_seconds={ban_seconds}"
            ),
        }
    }
}

fn sanitize_field(value: &str) -> String {
    value
        .chars()
        .take(64)
        .map(|ch| {
            if ch.is_whitespace() || ch.is_control() {
                '_'
            } else {
                ch
            }
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestDecision {
    Allow,
    Deny {
        status: u16,
        reason: &'static str,
        retry_after_secs: Option<u64>,
        event: SecurityEvent,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum RateKey {
    Ip(IpAddr),
    Endpoint(String),
}

struct Bucket {
    tokens: f64,
    last_refill: Instant,
}

struct FailureState {
    failures: u32,
    window_start: Instant,
    banned_until: Option<Instant>,
}

pub struct SecurityPolicy {
    acl: Vec<AclRule>,
    rate_limit: Option<RateLimitConfig>,
    buckets: DashMap<RateKey, Bucket>,
    fail2ban: Option<Fail2banConfig>,
    failures: DashMap<IpAddr, FailureState>,
}

impl Default for SecurityPolicy {
    fn default() -> Self {
        Self::new()
    }
}

impl SecurityPolicy {
    pub fn new() -> Self {
        Self {
            acl: Vec::new(),
            rate_limit: None,
            buckets: DashMap::new(),
            fail2ban: None,
            failures: DashMap::new(),
        }
    }

    pub fn with_acl_rule(mut self, rule: AclRule) -> Self {
        self.acl.push(rule);
        self
    }

    pub fn allow(mut self, cidr: &str) -> Result<Self, SipError> {
        self.acl.push(AclRule::new(AclAction::Allow, cidr)?);
        Ok(self)
    }

    pub fn deny(mut self, cidr: &str) -> Result<Self, SipError> {
        self.acl.push(AclRule::new(AclAction::Deny, cidr)?);
        Ok(self)
    }

    pub fn rule(mut self, value: &str) -> Result<Self, SipError> {
        self.acl.push(AclRule::parse(value)?);
        Ok(self)
    }

    pub fn with_rate_limit(mut self, burst: u32, refill_per_second: f64) -> Self {
        let refill = if refill_per_second.is_finite() {
            refill_per_second.max(0.0)
        } else {
            0.0
        };
        self.rate_limit = Some(RateLimitConfig {
            burst,
            refill_per_second: refill,
        });
        self
    }

    pub fn with_fail2ban(
        mut self,
        max_failures: u32,
        window: Duration,
        ban_duration: Duration,
    ) -> Self {
        self.fail2ban = Some(Fail2banConfig {
            max_failures,
            window,
            ban_duration,
        });
        self
    }

    pub fn check_request(
        &self,
        ip: IpAddr,
        endpoint: Option<&str>,
        now: Instant,
    ) -> RequestDecision {
        if !self.acl_allows(ip) {
            return RequestDecision::Deny {
                status: 403,
                reason: "Forbidden",
                retry_after_secs: None,
                event: SecurityEvent::AclDenied { ip },
            };
        }
        if self.is_banned(ip, now) {
            return RequestDecision::Deny {
                status: 403,
                reason: "Forbidden",
                retry_after_secs: None,
                event: SecurityEvent::IpBanned { ip },
            };
        }
        if let Some(config) = self.rate_limit {
            if self.buckets.len() > 4096 {
                self.buckets.retain(|_, bucket| {
                    now.saturating_duration_since(bucket.last_refill) < Duration::from_secs(300)
                });
            }
            if let Err(retry_after_secs) = self.take_token(RateKey::Ip(ip), now, config) {
                return RequestDecision::Deny {
                    status: 429,
                    reason: "Too Many Requests",
                    retry_after_secs,
                    event: SecurityEvent::RateLimited {
                        ip,
                        retry_after_secs,
                    },
                };
            }
            if let Some(endpoint) = endpoint {
                if let Err(retry_after_secs) =
                    self.take_token(RateKey::Endpoint(endpoint.to_string()), now, config)
                {
                    return RequestDecision::Deny {
                        status: 429,
                        reason: "Too Many Requests",
                        retry_after_secs,
                        event: SecurityEvent::RateLimited {
                            ip,
                            retry_after_secs,
                        },
                    };
                }
            }
        }
        RequestDecision::Allow
    }

    pub fn record_auth_failure(
        &self,
        ip: IpAddr,
        username: Option<&str>,
        now: Instant,
    ) -> Vec<SecurityEvent> {
        let mut events = vec![SecurityEvent::AuthFailed {
            ip,
            username: username.map(str::to_owned),
        }];
        let Some(config) = self.fail2ban else {
            return events;
        };
        let mut state = self.failures.entry(ip).or_insert_with(|| FailureState {
            failures: 0,
            window_start: now,
            banned_until: None,
        });
        if let Some(until) = state.banned_until {
            if now < until {
                return events;
            }
            state.banned_until = None;
            state.failures = 0;
            state.window_start = now;
        }
        if state.failures == 0 || now.saturating_duration_since(state.window_start) > config.window
        {
            state.failures = 1;
            state.window_start = now;
        } else {
            state.failures += 1;
        }
        if state.failures >= config.max_failures {
            state.banned_until = Some(now + config.ban_duration);
            events.push(SecurityEvent::AuthBanned {
                ip,
                failures: state.failures,
                ban_seconds: config.ban_duration.as_secs(),
            });
        }
        events
    }

    pub fn record_auth_success(&self, ip: IpAddr) {
        self.failures.remove(&ip);
    }

    pub fn is_banned(&self, ip: IpAddr, now: Instant) -> bool {
        let Some(state) = self.failures.get(&ip) else {
            return false;
        };
        match state.banned_until {
            Some(until) if now < until => true,
            Some(_) => {
                drop(state);
                self.failures.remove(&ip);
                false
            }
            None => false,
        }
    }

    fn acl_allows(&self, ip: IpAddr) -> bool {
        if self
            .acl
            .iter()
            .any(|rule| rule.action == AclAction::Deny && rule.matches(ip))
        {
            return false;
        }
        let has_allow_rules = self.acl.iter().any(|rule| rule.action == AclAction::Allow);
        if has_allow_rules {
            self.acl
                .iter()
                .any(|rule| rule.action == AclAction::Allow && rule.matches(ip))
        } else {
            true
        }
    }

    fn take_token(
        &self,
        key: RateKey,
        now: Instant,
        config: RateLimitConfig,
    ) -> Result<(), Option<u64>> {
        if config.burst == 0 {
            return Err(None);
        }
        let mut bucket = self.buckets.entry(key).or_insert_with(|| Bucket {
            tokens: f64::from(config.burst),
            last_refill: now,
        });
        let elapsed = now
            .saturating_duration_since(bucket.last_refill)
            .as_secs_f64();
        if elapsed > 0.0 {
            bucket.tokens =
                (bucket.tokens + elapsed * config.refill_per_second).min(f64::from(config.burst));
            bucket.last_refill = now;
        }
        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            Ok(())
        } else if config.refill_per_second > 0.0 {
            let needed = (1.0 - bucket.tokens).max(0.0);
            let retry = (needed / config.refill_per_second).ceil().max(1.0) as u64;
            Err(Some(retry))
        } else {
            Err(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};

    use super::*;

    fn ip(octets: [u8; 4]) -> IpAddr {
        IpAddr::V4(Ipv4Addr::from(octets))
    }

    #[test]
    fn acl_rules_support_cidr_ipv6_and_deny_wins() {
        let allow = AclRule::parse("allow 10.0.0.0/8").expect("parse allow");
        assert!(allow.matches(ip([10, 20, 30, 40])));
        assert!(!allow.matches(ip([192, 168, 1, 1])));

        let deny = AclRule::parse("deny 10.1.0.0/16").expect("parse deny");
        assert!(deny.matches(ip([10, 1, 2, 3])));
        assert!(!deny.matches(ip([10, 2, 2, 3])));

        let single = AclRule::parse("deny 192.0.2.7").expect("parse single");
        assert!(single.matches(ip([192, 0, 2, 7])));
        assert!(!single.matches(ip([192, 0, 2, 8])));

        let v6 = AclRule::parse("allow 2001:db8::/32").expect("parse ipv6");
        assert!(v6.matches("2001:db8:1::1".parse().unwrap()));
        assert!(!v6.matches("2001:db9::1".parse().unwrap()));

        assert!(AclRule::parse("permit 10.0.0.0/8").is_err());
        assert!(AclRule::parse("allow 10.0.0.0/33").is_err());
        assert!(AclRule::parse("allow not-an-ip").is_err());

        let policy = SecurityPolicy::new()
            .allow("10.0.0.0/8")
            .unwrap()
            .deny("10.1.0.0/16")
            .unwrap();
        let now = Instant::now();
        assert!(matches!(
            policy.check_request(ip([10, 2, 0, 1]), None, now),
            RequestDecision::Allow
        ));
        assert!(matches!(
            policy.check_request(ip([10, 1, 0, 1]), None, now),
            RequestDecision::Deny { status: 403, .. }
        ));
        assert!(matches!(
            policy.check_request(ip([192, 168, 1, 1]), None, now),
            RequestDecision::Deny { status: 403, .. }
        ));

        let deny_all = SecurityPolicy::new().deny("0.0.0.0/0").unwrap();
        assert!(matches!(
            deny_all.check_request(ip([127, 0, 0, 1]), None, now),
            RequestDecision::Deny { status: 403, .. }
        ));
    }

    #[test]
    fn rate_limit_token_bucket_refills_and_reports_retry_after() {
        let policy = SecurityPolicy::new().with_rate_limit(2, 2.0);
        let t0 = Instant::now();
        let source = ip([198, 51, 100, 10]);

        assert!(matches!(
            policy.check_request(source, None, t0),
            RequestDecision::Allow
        ));
        assert!(matches!(
            policy.check_request(source, None, t0),
            RequestDecision::Allow
        ));
        match policy.check_request(source, None, t0) {
            RequestDecision::Deny {
                status,
                retry_after_secs,
                ..
            } => {
                assert_eq!(status, 429);
                assert_eq!(retry_after_secs, Some(1));
            }
            other => panic!("expected rate limit denial, got {other:?}"),
        }

        let later = t0 + Duration::from_millis(500);
        assert!(matches!(
            policy.check_request(source, None, later),
            RequestDecision::Allow
        ));
        assert!(matches!(
            policy.check_request(source, None, later),
            RequestDecision::Deny { status: 429, .. }
        ));
    }

    #[test]
    fn rate_limit_is_isolated_per_ip_and_per_endpoint() {
        let policy = SecurityPolicy::new().with_rate_limit(2, 0.0);
        let t0 = Instant::now();
        let ip1 = ip([198, 51, 100, 1]);
        let ip2 = ip([198, 51, 100, 2]);
        let ip3 = ip([198, 51, 100, 3]);

        assert!(matches!(
            policy.check_request(ip1, Some("alice"), t0),
            RequestDecision::Allow
        ));
        assert!(matches!(
            policy.check_request(ip2, Some("alice"), t0),
            RequestDecision::Allow
        ));
        assert!(matches!(
            policy.check_request(ip3, Some("alice"), t0),
            RequestDecision::Deny { status: 429, .. }
        ));
        assert!(matches!(
            policy.check_request(ip3, Some("bob"), t0),
            RequestDecision::Allow
        ));
    }

    #[test]
    fn fail2ban_bans_after_failures_and_expires() {
        let policy = SecurityPolicy::new().with_fail2ban(
            3,
            Duration::from_secs(60),
            Duration::from_secs(30),
        );
        let t0 = Instant::now();
        let source = ip([203, 0, 113, 5]);
        let other = ip([203, 0, 113, 6]);

        for _ in 0..2 {
            let events = policy.record_auth_failure(source, Some("alice"), t0);
            assert!(!events
                .iter()
                .any(|event| matches!(event, SecurityEvent::AuthBanned { .. })));
            assert!(!policy.is_banned(source, t0));
        }
        let events = policy.record_auth_failure(source, Some("alice"), t0);
        assert!(events
            .iter()
            .any(|event| matches!(event, SecurityEvent::AuthBanned { failures: 3, .. })));
        assert!(policy.is_banned(source, t0));
        assert!(matches!(
            policy.check_request(source, None, t0),
            RequestDecision::Deny { status: 403, .. }
        ));
        assert!(matches!(
            policy.check_request(other, None, t0),
            RequestDecision::Allow
        ));

        let after_ban = t0 + Duration::from_secs(31);
        assert!(!policy.is_banned(source, after_ban));
        assert!(matches!(
            policy.check_request(source, None, after_ban),
            RequestDecision::Allow
        ));
    }

    #[test]
    fn fail2ban_success_resets_and_window_expires() {
        let policy = SecurityPolicy::new().with_fail2ban(
            2,
            Duration::from_secs(60),
            Duration::from_secs(30),
        );
        let t0 = Instant::now();
        let source = ip([203, 0, 113, 7]);

        policy.record_auth_failure(source, Some("alice"), t0);
        policy.record_auth_success(source);
        let events = policy.record_auth_failure(source, Some("alice"), t0);
        assert!(!events
            .iter()
            .any(|event| matches!(event, SecurityEvent::AuthBanned { .. })));
        assert!(!policy.is_banned(source, t0));

        policy.record_auth_failure(source, Some("alice"), t0);
        assert!(policy.is_banned(source, t0));

        let second = ip([203, 0, 113, 8]);
        policy.record_auth_failure(second, Some("alice"), t0);
        policy.record_auth_failure(second, Some("alice"), t0 + Duration::from_secs(61));
        assert!(!policy.is_banned(second, t0 + Duration::from_secs(61)));
        policy.record_auth_failure(second, Some("alice"), t0 + Duration::from_secs(62));
        assert!(policy.is_banned(second, t0 + Duration::from_secs(62)));
    }

    #[test]
    fn security_log_lines_are_parseable_and_sanitized() {
        let source = ip([203, 0, 113, 9]);
        assert_eq!(
            SecurityEvent::AclDenied { ip: source }.log_line(),
            "SECURITY acl_denied ip=203.0.113.9"
        );
        assert_eq!(
            SecurityEvent::IpBanned { ip: source }.log_line(),
            "SECURITY ip_banned ip=203.0.113.9"
        );
        assert_eq!(
            SecurityEvent::RateLimited {
                ip: source,
                retry_after_secs: Some(2),
            }
            .log_line(),
            "SECURITY rate_limited ip=203.0.113.9 retry_after=2"
        );
        let line = SecurityEvent::AuthFailed {
            ip: source,
            username: Some("alice\r\nforge".to_string()),
        }
        .log_line();
        assert_eq!(
            line,
            "SECURITY auth_failure ip=203.0.113.9 username=alice__forge"
        );
        assert_eq!(
            SecurityEvent::AuthBanned {
                ip: source,
                failures: 3,
                ban_seconds: 60,
            }
            .log_line(),
            "SECURITY auth_banned ip=203.0.113.9 failures=3 ban_seconds=60"
        );
    }
}
