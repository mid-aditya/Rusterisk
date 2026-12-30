use std::collections::HashSet;

use chrono::{DateTime, Utc};

use crate::rate_deck::{currency, digits, Rate, RateDeck, RateDeckError};

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum RoutingError {
    #[error(transparent)]
    Rate(#[from] RateDeckError),
    #[error("invalid or duplicate carrier key")]
    Carrier,
    #[error("invalid outgoing number rewrite")]
    Rewrite,
    #[error("invalid or duplicate routing header")]
    Header,
}

#[derive(Debug)]
pub struct NumberRewrite {
    prefix: String,
    replacement: String,
}

impl NumberRewrite {
    pub fn new(prefix: &str, replacement: &str) -> Result<Self, RoutingError> {
        let prefix = digits(prefix).ok_or(RoutingError::Rewrite)?.to_owned();
        if !matches!(replacement, "" | "+") && digits(replacement).is_none() {
            return Err(RoutingError::Rewrite);
        }
        Ok(Self {
            prefix,
            replacement: replacement.to_owned(),
        })
    }

    fn apply(&self, number: &str) -> Option<String> {
        let rest = digits(number)?.strip_prefix(&self.prefix)?;
        let outgoing = format!("{}{rest}", self.replacement);
        digits(&outgoing)?;
        Some(outgoing)
    }
}

/// Mutations are limited to dedicated route metadata, not SIP protocol headers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeaderEdit {
    Set { name: String, value: String },
    Remove { name: String },
}

impl HeaderEdit {
    fn name(&self) -> &str {
        match self {
            Self::Set { name, .. } | Self::Remove { name } => name,
        }
    }

    fn is_valid(&self) -> bool {
        let name = self.name();
        let lower = name.to_ascii_lowercase();
        let Some(suffix) = lower.strip_prefix("x-rusterisk-route-") else {
            return false;
        };
        if !(1..=32).contains(&suffix.len())
            || !suffix
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        {
            return false;
        }
        match self {
            Self::Set { value, .. } => {
                value.len() <= 256 && value.bytes().all(|byte| (b' '..=b'~').contains(&byte))
            }
            Self::Remove { .. } => true,
        }
    }
}

#[derive(Debug)]
pub struct CarrierRoute {
    pub id: String,
    /// Lower values win ties between equally priced carriers.
    pub priority: u32,
    pub deck: RateDeck,
    /// When provided, only numbers matching this rewrite prefix are eligible.
    pub rewrite: Option<NumberRewrite>,
    pub headers: Vec<HeaderEdit>,
}

/// Build one profile from the carrier decks of a single tenant.
#[derive(Debug)]
pub struct RoutingProfile {
    currency: String,
    carriers: Vec<CarrierRoute>,
}

#[derive(Debug)]
pub struct RouteCandidate<'a> {
    pub carrier: &'a str,
    pub outgoing_number: String,
    pub rate: &'a Rate,
    pub headers: &'a [HeaderEdit],
}

impl RoutingProfile {
    pub fn new(code: &str, carriers: Vec<CarrierRoute>) -> Result<Self, RoutingError> {
        let currency = currency(code)?;
        let mut ids = HashSet::new();
        for carrier in &carriers {
            if !(1..=48).contains(&carrier.id.len())
                || carrier.id.starts_with('-')
                || carrier.id.ends_with('-')
                || !carrier
                    .id
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
                || !ids.insert(&carrier.id)
            {
                return Err(RoutingError::Carrier);
            }
            let mut names = HashSet::new();
            for edit in &carrier.headers {
                if !edit.is_valid() || !names.insert(edit.name().to_ascii_lowercase()) {
                    return Err(RoutingError::Header);
                }
            }
        }
        Ok(Self { currency, carriers })
    }

    pub fn carrier_ids(&self) -> impl Iterator<Item = &str> {
        self.carriers.iter().map(|carrier| carrier.id.as_str())
    }

    /// Quotes the original normalized number. Rewrites only affect the number
    /// sent to the carrier; a carrier access prefix never changes the rated tariff.
    pub fn rank(
        &self,
        dialed: &str,
        at: DateTime<Utc>,
    ) -> Result<Vec<RouteCandidate<'_>>, RoutingError> {
        digits(dialed).ok_or(RateDeckError::Number)?;
        let mut candidates = Vec::new();
        for carrier in &self.carriers {
            let outgoing_number = match &carrier.rewrite {
                Some(rewrite) => match rewrite.apply(dialed) {
                    Some(number) => number,
                    None => continue,
                },
                None => dialed.to_owned(),
            };
            if let Some(rate) = carrier.deck.lookup(dialed, &self.currency, at)? {
                candidates.push((
                    carrier.priority,
                    RouteCandidate {
                        carrier: &carrier.id,
                        outgoing_number,
                        rate,
                        headers: &carrier.headers,
                    },
                ));
            }
        }
        candidates.sort_unstable_by_key(|(priority, route)| {
            (route.rate.micros_per_minute, *priority, route.carrier)
        });
        Ok(candidates.into_iter().map(|(_, route)| route).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(seconds: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(seconds, 0).unwrap()
    }

    fn carrier(id: &str, priority: u32, amount: u64, code: &str) -> CarrierRoute {
        CarrierRoute {
            id: id.into(),
            priority,
            deck: RateDeck::new([Rate {
                prefix: "62".into(),
                currency: code.into(),
                micros_per_minute: amount,
                effective_from: at(10),
                effective_until: None,
            }])
            .unwrap(),
            rewrite: None,
            headers: Vec::new(),
        }
    }

    #[test]
    fn ranks_only_active_rates_in_one_currency_with_deterministic_ties() {
        let profile = RoutingProfile::new(
            "usd",
            vec![
                carrier("zeta", 1, 20, "USD"),
                carrier("beta", 1, 20, "USD"),
                carrier("cheapest", 9, 15, "USD"),
                carrier("other-currency", 0, 1, "IDR"),
                carrier("lower-priority", 2, 20, "USD"),
            ],
        )
        .unwrap();
        assert!(profile.rank("+622123", at(9)).unwrap().is_empty());
        let routes = profile.rank("+622123", at(10)).unwrap();
        assert_eq!(
            routes.iter().map(|route| route.carrier).collect::<Vec<_>>(),
            ["cheapest", "beta", "zeta", "lower-priority"]
        );
    }

    #[test]
    fn returns_carrier_number_and_header_edits_without_rerating_the_number() {
        let mut route = carrier("alpha", 1, 25, "IDR");
        route.rewrite = Some(NumberRewrite::new("622", "002").unwrap());
        route.headers = vec![HeaderEdit::Set {
            name: "X-Rusterisk-Route-Class".into(),
            value: "wholesale".into(),
        }];
        let profile = RoutingProfile::new("IDR", vec![route]).unwrap();
        assert!(profile.rank("623123", at(10)).unwrap().is_empty());
        let routes = profile.rank("+622555", at(10)).unwrap();
        assert_eq!(routes[0].rate.prefix, "62");
        assert_eq!(routes[0].outgoing_number, "002555");
        assert_eq!(routes[0].headers.len(), 1);
    }

    #[test]
    fn rejects_reserved_headers_and_invalid_rewrites() {
        assert_eq!(
            NumberRewrite::new("62", "sip:").unwrap_err(),
            RoutingError::Rewrite
        );
        for (name, value) in [
            ("Via", "x"),
            ("X-Rusterisk-Route-Test", "ok\r\nInjected: value"),
        ] {
            let mut route = carrier("alpha", 1, 25, "USD");
            route.headers.push(HeaderEdit::Set {
                name: name.into(),
                value: value.into(),
            });
            assert_eq!(
                RoutingProfile::new("USD", vec![route]).unwrap_err(),
                RoutingError::Header
            );
        }
        let profile = RoutingProfile::new("USD", vec![]).unwrap();
        assert!(matches!(
            profile.rank("+62 55", at(10)),
            Err(RoutingError::Rate(RateDeckError::Number))
        ));
    }
}
