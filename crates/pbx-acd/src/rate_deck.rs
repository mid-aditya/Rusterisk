use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// A wholesale rate in millionths of the named currency per minute.
/// Times are UTC; the start is inclusive and the end is exclusive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rate {
    pub prefix: String,
    pub currency: String,
    pub micros_per_minute: u64,
    pub effective_from: DateTime<Utc>,
    pub effective_until: Option<DateTime<Utc>>,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum RateDeckError {
    #[error("invalid dial prefix: {0}")]
    Prefix(String),
    #[error("invalid currency code: {0}")]
    Currency(String),
    #[error("rate end must be later than its effective start")]
    EffectiveWindow,
    #[error("multiple rates for the same prefix and currency start at the same instant")]
    Duplicate,
    #[error("dialed number must contain 1 to 15 digits with an optional leading +")]
    Number,
}

/// A deck belongs to one routing scope. Keep separate decks for each tenant/carrier.
#[derive(Debug, Default)]
pub struct RateDeck {
    currencies: HashMap<String, HashMap<String, Vec<Rate>>>,
}

impl RateDeck {
    pub fn new(rates: impl IntoIterator<Item = Rate>) -> Result<Self, RateDeckError> {
        let mut deck = Self::default();
        for mut rate in rates {
            rate.prefix = digits(&rate.prefix)
                .ok_or_else(|| RateDeckError::Prefix(rate.prefix.clone()))?
                .to_owned();
            rate.currency = currency(&rate.currency)?;
            if rate
                .effective_until
                .is_some_and(|end| end <= rate.effective_from)
            {
                return Err(RateDeckError::EffectiveWindow);
            }
            deck.currencies
                .entry(rate.currency.clone())
                .or_default()
                .entry(rate.prefix.clone())
                .or_default()
                .push(rate);
        }
        for history in deck.currencies.values_mut().flat_map(HashMap::values_mut) {
            history.sort_unstable_by_key(|rate| rate.effective_from);
            if history
                .windows(2)
                .any(|pair| pair[0].effective_from == pair[1].effective_from)
            {
                return Err(RateDeckError::Duplicate);
            }
        }
        Ok(deck)
    }

    /// Match the longest active prefix in the requested currency. At the same
    /// prefix the latest active start wins. Never converts or falls back to another currency.
    pub fn lookup(
        &self,
        number: &str,
        code: &str,
        at: DateTime<Utc>,
    ) -> Result<Option<&Rate>, RateDeckError> {
        let number = digits(number).ok_or(RateDeckError::Number)?;
        let code = currency(code)?;
        let Some(prefixes) = self.currencies.get(&code) else {
            return Ok(None);
        };
        for end in (1..=number.len()).rev() {
            if let Some(history) = prefixes.get(&number[..end]) {
                let effective = history.partition_point(|rate| rate.effective_from <= at);
                if let Some(rate) = history[..effective]
                    .iter()
                    .rev()
                    .find(|rate| rate.effective_until.is_none_or(|until| at < until))
                {
                    return Ok(Some(rate));
                }
            }
        }
        Ok(None)
    }
}

pub(crate) fn currency(code: &str) -> Result<String, RateDeckError> {
    if code.len() == 3 && code.bytes().all(|byte| byte.is_ascii_alphabetic()) {
        Ok(code.to_ascii_uppercase())
    } else {
        Err(RateDeckError::Currency(code.into()))
    }
}

pub(crate) fn digits(value: &str) -> Option<&str> {
    let value = value.strip_prefix('+').unwrap_or(value);
    ((1..=15).contains(&value.len()) && value.bytes().all(|digit| digit.is_ascii_digit()))
        .then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(seconds: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(seconds, 0).unwrap()
    }

    fn rate(prefix: &str, code: &str, amount: u64, start: i64, end: Option<i64>) -> Rate {
        Rate {
            prefix: prefix.into(),
            currency: code.into(),
            micros_per_minute: amount,
            effective_from: at(start),
            effective_until: end.map(at),
        }
    }

    #[test]
    fn picks_longest_active_prefix_in_the_requested_currency() {
        let deck = RateDeck::new([
            rate("6", "USD", 14, 0, None),
            rate("+62", "usd", 11, 100, Some(200)),
            rate("622", "USD", 21, 300, None),
            rate("62", "IDR", 19, 0, None),
        ])
        .unwrap();
        let amount = |code, seconds| {
            deck.lookup("+622555", code, at(seconds))
                .unwrap()
                .map(|rate| rate.micros_per_minute)
        };
        assert_eq!(amount("USD", 99), Some(14));
        assert_eq!(amount("uSd", 100), Some(11));
        assert_eq!(amount("USD", 199), Some(11));
        assert_eq!(amount("USD", 200), Some(14));
        assert_eq!(amount("USD", 300), Some(21));
        assert_eq!(amount("IDR", 300), Some(19));
        assert_eq!(amount("EUR", 300), None);
    }

    #[test]
    fn latest_active_version_wins_even_when_input_is_unsorted() {
        let deck = RateDeck::new([
            rate("62", "IDR", 8, 30, Some(50)),
            rate("62", "IDR", 5, 10, None),
            rate("62", "IDR", 6, 20, Some(40)),
        ])
        .unwrap();
        for (time, expected) in [(19, 5), (20, 6), (30, 8), (50, 5)] {
            assert_eq!(
                deck.lookup("6200", "IDR", at(time))
                    .unwrap()
                    .unwrap()
                    .micros_per_minute,
                expected
            );
        }
    }

    #[test]
    fn rejects_ambiguous_or_invalid_input() {
        assert!(matches!(
            RateDeck::new([
                rate("+62", "IDR", 1, 0, None),
                rate("62", "idr", 2, 0, None)
            ]),
            Err(RateDeckError::Duplicate)
        ));
        assert!(matches!(
            RateDeck::new([rate("6*", "IDR", 1, 0, None)]),
            Err(RateDeckError::Prefix(_))
        ));
        assert!(matches!(
            RateDeck::new([rate("62", "US1", 1, 0, None)]),
            Err(RateDeckError::Currency(_))
        ));
        assert!(matches!(
            RateDeck::new([rate("62", "IDR", 1, 10, Some(10))]),
            Err(RateDeckError::EffectiveWindow)
        ));
        assert_eq!(
            RateDeck::default().lookup("+62 21", "IDR", at(0)),
            Err(RateDeckError::Number)
        );
    }
}
