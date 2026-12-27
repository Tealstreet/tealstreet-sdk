//! The builder rate an account pays where Tealstreet gives each trader their own (TEAL-758).
//! A host names it at construction (`builderFeeBps`) and again with `SetBuilderFee`, so a
//! rate read late reaches a running engine. Hosts that never name one keep the venue's
//! standard fee.
use serde::{Deserialize, Deserializer};

/// One hundredth of a basis point: the finest step a rate has.
pub type HundredthBps = u32;

/// 10 bps, the most either venue lets a builder charge.
const MAX_RATE: f64 = 1_000.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BuilderFee {
    /// The host never named a rate: the venue's standard fee.
    #[default]
    Standard,
    /// The host does not know this trader's rate yet: orders carry no builder fee.
    Unknown,
    /// This trader's rate. Zero carries no builder fields, so it needs no approval.
    Rate(HundredthBps),
}

impl BuilderFee {
    /// A rate that is missing, malformed or above the cap is unknown, never the standard fee.
    pub fn from_bps(bps: Option<f64>) -> Self {
        let Some(units) = bps.map(|bps| bps * 100.0) else {
            return Self::Unknown;
        };
        let rate = units.round();
        if (0.0..=MAX_RATE).contains(&rate) && (units - rate).abs() < 1e-6 {
            Self::Rate(rate as HundredthBps)
        } else {
            Self::Unknown
        }
    }

    /// The host spelling: `Some(None)` is unknown, `None` never named.
    pub fn bps(self) -> Option<Option<f64>> {
        match self {
            Self::Standard => None,
            Self::Unknown => Some(None),
            Self::Rate(rate) => Some(Some(f64::from(rate) / 100.0)),
        }
    }

    /// A device whose read failed must not clear the rate another one already gave.
    pub fn update(&mut self, next: Self) {
        if !matches!((*self, next), (Self::Rate(_), Self::Unknown)) {
            *self = next;
        }
    }
}

/// `null` is unknown; an absent field takes the default through `#[serde(default)]`.
impl<'de> Deserialize<'de> for BuilderFee {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self::from_bps(
            serde_json::Value::deserialize(deserializer)?.as_f64(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rate_is_exact_and_anything_else_is_unknown() {
        for (bps, rate) in [
            (0.0, 0),
            (0.25, 25),
            (1.0, 100),
            (1.1, 110),
            (2.5, 250),
            (10.0, 1_000),
        ] {
            assert_eq!(BuilderFee::from_bps(Some(bps)), BuilderFee::Rate(rate));
            assert_eq!(BuilderFee::Rate(rate).bps(), Some(Some(bps)));
        }
        for bps in [-1.0, 10.01, 0.123, f64::NAN, f64::INFINITY] {
            assert_eq!(
                BuilderFee::from_bps(Some(bps)),
                BuilderFee::Unknown,
                "{bps}"
            );
        }
        for json in ["null", r#""2""#, "true", "{}"] {
            assert_eq!(
                serde_json::from_str::<BuilderFee>(json).unwrap(),
                BuilderFee::Unknown,
                "{json}"
            );
        }
    }

    #[test]
    fn only_a_known_rate_survives_a_later_unknown() {
        for (from, next, expected) in [
            (
                BuilderFee::Standard,
                BuilderFee::Unknown,
                BuilderFee::Unknown,
            ),
            (
                BuilderFee::Unknown,
                BuilderFee::Rate(1),
                BuilderFee::Rate(1),
            ),
            (
                BuilderFee::Rate(1),
                BuilderFee::Unknown,
                BuilderFee::Rate(1),
            ),
            (
                BuilderFee::Rate(1),
                BuilderFee::Rate(2),
                BuilderFee::Rate(2),
            ),
        ] {
            let mut fee = from;
            fee.update(next);
            assert_eq!(fee, expected);
        }
    }
}
