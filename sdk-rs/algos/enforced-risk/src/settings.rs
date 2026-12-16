//! TS: enforcedRiskSettings.ts. Settings types, defaults and the per-account policy. Stored
//! settings arrive as untyped JSON, so the parsers take `serde_json::Value` as TS takes `unknown`.

use std::collections::BTreeMap;

use safe_cex_num::math_round;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::types::{Literal, PerSide, PositionSide, is_positive_finite};

/// TS: EnforcedRiskMaxLoss.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum MaxLoss {
    PercentOfAdjustedBalance {
        value: f64,
    },
    /// In the market's quote currency (USD, USDT or USDC).
    Amount {
        value: f64,
    },
}

impl MaxLoss {
    pub fn kind(&self) -> MaxLossKind {
        match self {
            MaxLoss::PercentOfAdjustedBalance { .. } => MaxLossKind::PercentOfAdjustedBalance,
            MaxLoss::Amount { .. } => MaxLossKind::Amount,
        }
    }

    pub fn value(&self) -> f64 {
        match self {
            MaxLoss::PercentOfAdjustedBalance { value } | MaxLoss::Amount { value } => *value,
        }
    }

    fn of(kind: MaxLossKind, value: f64) -> Self {
        match kind {
            MaxLossKind::PercentOfAdjustedBalance => MaxLoss::PercentOfAdjustedBalance { value },
            MaxLossKind::Amount => MaxLoss::Amount { value },
        }
    }
}

/// TS: EnforcedRiskMaxLossKind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MaxLossKind {
    PercentOfAdjustedBalance,
    Amount,
}

impl MaxLossKind {
    fn key(self) -> &'static str {
        match self {
            MaxLossKind::PercentOfAdjustedBalance => "percentOfAdjustedBalance",
            MaxLossKind::Amount => "amount",
        }
    }
}

/// TS: EnforcedRiskMaxLossByKind.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MaxLossByKind {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percent_of_adjusted_balance: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub amount: Option<f64>,
}

impl MaxLossByKind {
    pub fn get(&self, kind: MaxLossKind) -> Option<f64> {
        match kind {
            MaxLossKind::PercentOfAdjustedBalance => self.percent_of_adjusted_balance,
            MaxLossKind::Amount => self.amount,
        }
    }

    fn set(&mut self, kind: MaxLossKind, value: f64) {
        match kind {
            MaxLossKind::PercentOfAdjustedBalance => self.percent_of_adjusted_balance = Some(value),
            MaxLossKind::Amount => self.amount = Some(value),
        }
    }

    /// `Object.keys(byKind).length`.
    fn len(&self) -> usize {
        usize::from(self.percent_of_adjusted_balance.is_some()) + usize::from(self.amount.is_some())
    }
}

/// TS: EnforcedRiskAccountOverride.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AccountOverride {
    /// An exempt account keeps its remembered values, so making it governed again restores them.
    Exempt {
        exempt: Literal<true>,
        #[serde(
            default,
            rename = "minStopDistancePct",
            skip_serializing_if = "Option::is_none"
        )]
        min_stop_distance_pct: Option<f64>,
        #[serde(
            default,
            rename = "maxLossByKind",
            skip_serializing_if = "Option::is_none"
        )]
        max_loss_by_kind: Option<MaxLossByKind>,
    },
    Governed {
        #[serde(rename = "maxLoss")]
        max_loss: MaxLoss,
        #[serde(
            default,
            rename = "minStopDistancePct",
            skip_serializing_if = "Option::is_none"
        )]
        min_stop_distance_pct: Option<f64>,
        #[serde(
            default,
            rename = "maxLossByKind",
            skip_serializing_if = "Option::is_none"
        )]
        max_loss_by_kind: Option<MaxLossByKind>,
    },
}

/// TS: EnforcedRiskModeSettings. `accountOverrides` is keyed by account name; a `BTreeMap`
/// serializes sorted where TS keeps insertion order, which no deep comparison observes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModeSettings {
    pub enabled: bool,
    pub max_loss: MaxLoss,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_loss_by_kind: Option<MaxLossByKind>,
    pub buffer_bps: f64,
    #[serde(default = "default_min_stop_distance_pct")]
    pub min_stop_distance_pct: f64,
    pub account_overrides: BTreeMap<String, AccountOverride>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto_stop_loss: bool,
}

/// TS: EnforcedRiskFrozenMaxLoss.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FrozenMaxLoss {
    pub value: f64,
    pub from: MaxLoss,
}

/// TS: EnforcedRiskPlannedStops (account -> symbol -> per side).
pub type PlannedStops = BTreeMap<String, BTreeMap<String, PerSide>>;

/// TS: EnforcedRiskMaxLossValueError.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MaxLossValueError {
    Required,
    NotPositive,
    OverHundredPercent,
}

/// TS: EnforcedRiskAccountPolicy. `Extract<…, { kind: 'enforced' }>` is [`EnforcedPolicy`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum AccountPolicy {
    Off,
    Exempt,
    Enforced(EnforcedPolicy),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnforcedPolicy {
    pub max_loss: MaxLoss,
    pub buffer_bps: f64,
    #[serde(default = "default_min_stop_distance_pct")]
    pub min_stop_distance_pct: f64,
}

pub const DEFAULT_ENFORCED_RISK_MAX_LOSS: MaxLoss =
    MaxLoss::PercentOfAdjustedBalance { value: 1.0 };
/// First-time fixed amount: this percent of the adjusted balance, in whole quote-currency units.
pub const DEFAULT_ENFORCED_RISK_AMOUNT_PERCENT: f64 = 1.0;
pub const DEFAULT_ENFORCED_RISK_BUFFER_BPS: f64 = 5.0;
/// Percent of reference price; legacy settings get the same enabled floor.
pub const DEFAULT_MIN_STOP_DISTANCE_PCT: f64 = 0.5;

pub fn default_min_stop_distance_pct() -> f64 {
    DEFAULT_MIN_STOP_DISTANCE_PCT
}

fn valid_min_stop_distance_pct(value: f64) -> bool {
    value.is_finite() && value > 0.0 && value < 100.0
}

fn parse_min_stop_distance_pct(raw: Option<&Value>) -> Option<f64> {
    number(raw).filter(|value| valid_min_stop_distance_pct(*value))
}

impl EnforcedPolicy {
    pub fn minimum_stop_distance_pct(&self) -> f64 {
        if valid_min_stop_distance_pct(self.min_stop_distance_pct) {
            self.min_stop_distance_pct
        } else {
            DEFAULT_MIN_STOP_DISTANCE_PCT
        }
    }
}
/// Generous ceiling: a buffer is a slippage allowance, not a second max loss.
pub const MAX_ENFORCED_RISK_BUFFER_BPS: f64 = 1_000.0;

/// TS: DEFAULT_ENFORCED_RISK_MODE.
pub fn default_enforced_risk_mode() -> ModeSettings {
    let mut by_kind = MaxLossByKind::default();
    by_kind.set(
        DEFAULT_ENFORCED_RISK_MAX_LOSS.kind(),
        DEFAULT_ENFORCED_RISK_MAX_LOSS.value(),
    );
    ModeSettings {
        enabled: false,
        max_loss: DEFAULT_ENFORCED_RISK_MAX_LOSS,
        max_loss_by_kind: Some(by_kind),
        buffer_bps: DEFAULT_ENFORCED_RISK_BUFFER_BPS,
        min_stop_distance_pct: DEFAULT_MIN_STOP_DISTANCE_PCT,
        account_overrides: BTreeMap::new(),
        auto_stop_loss: false,
    }
}

fn record(value: Option<&Value>) -> Option<&serde_json::Map<String, Value>> {
    value.and_then(Value::as_object)
}

/// `typeof value === 'number'`.
fn number(value: Option<&Value>) -> Option<f64> {
    value.and_then(Value::as_f64)
}

/// TS: enforcedRiskMaxLossValueError. Why a value cannot be a max loss of this kind.
pub fn enforced_risk_max_loss_value_error(
    kind: MaxLossKind,
    value: Option<f64>,
) -> Option<MaxLossValueError> {
    let value = match value {
        Some(value) if !value.is_nan() => value,
        _ => return Some(MaxLossValueError::Required),
    };
    if !value.is_finite() || value <= 0.0 {
        return Some(MaxLossValueError::NotPositive);
    }
    if kind == MaxLossKind::PercentOfAdjustedBalance && value > 100.0 {
        return Some(MaxLossValueError::OverHundredPercent);
    }
    None
}

/// TS: parseEnforcedRiskMaxLoss.
pub fn parse_enforced_risk_max_loss(raw: Option<&Value>) -> Option<MaxLoss> {
    let raw = record(raw)?;
    let value = number(raw.get("value"))?;
    let kind = match raw.get("kind").and_then(Value::as_str) {
        Some("percentOfAdjustedBalance") => MaxLossKind::PercentOfAdjustedBalance,
        Some("amount") => MaxLossKind::Amount,
        _ => return None,
    };
    if enforced_risk_max_loss_value_error(kind, Some(value)).is_some() {
        return None;
    }
    Some(MaxLoss::of(kind, value))
}

/// TS: withEnforcedRiskMaxLossByKind. Valid remembered values, the active max loss winning its kind.
pub fn with_enforced_risk_max_loss_by_kind(
    max_loss: Option<&MaxLoss>,
    raw_by_kind: Option<&Value>,
) -> MaxLossByKind {
    let mut by_kind = MaxLossByKind::default();
    if let Some(raw) = record(raw_by_kind) {
        for kind in [MaxLossKind::PercentOfAdjustedBalance, MaxLossKind::Amount] {
            if let Some(value) = number(raw.get(kind.key()))
                && enforced_risk_max_loss_value_error(kind, Some(value)).is_none()
            {
                by_kind.set(kind, value);
            }
        }
    }
    if let Some(max_loss) = max_loss {
        by_kind.set(max_loss.kind(), max_loss.value());
    }
    by_kind
}

/// TS: enforcedRiskMaxLossValueFor. The value a kind starts from when the user switches to it.
pub fn enforced_risk_max_loss_value_for(
    kind: MaxLossKind,
    by_kind: Option<&MaxLossByKind>,
    adjusted_balance: Option<f64>,
) -> Option<f64> {
    let remembered = by_kind.and_then(|by_kind| by_kind.get(kind));
    if let Some(remembered) = remembered
        && enforced_risk_max_loss_value_error(kind, Some(remembered)).is_none()
    {
        return Some(remembered);
    }
    if kind == MaxLossKind::PercentOfAdjustedBalance {
        return Some(DEFAULT_ENFORCED_RISK_MAX_LOSS.value());
    }
    let adjusted_balance =
        adjusted_balance.filter(|balance| balance.is_finite() && *balance > 0.0)?;
    let amount = math_round((adjusted_balance * DEFAULT_ENFORCED_RISK_AMOUNT_PERCENT) / 100.0);
    if amount > 0.0 { Some(amount) } else { None }
}

fn parse_override(raw: &Value) -> Option<AccountOverride> {
    let raw = raw.as_object()?;
    if raw.get("exempt") == Some(&Value::Bool(true)) {
        let max_loss_by_kind = with_enforced_risk_max_loss_by_kind(None, raw.get("maxLossByKind"));
        let remembered = max_loss_by_kind.len() > 0;
        return Some(AccountOverride::Exempt {
            exempt: Literal,
            min_stop_distance_pct: parse_min_stop_distance_pct(raw.get("minStopDistancePct")),
            max_loss_by_kind: remembered.then_some(max_loss_by_kind),
        });
    }
    let max_loss = parse_enforced_risk_max_loss(raw.get("maxLoss"))?;
    // only when it remembers the other kind too, so an override that never switched keeps its old shape
    let max_loss_by_kind =
        with_enforced_risk_max_loss_by_kind(Some(&max_loss), raw.get("maxLossByKind"));
    let remembered = max_loss_by_kind.len() > 1;
    Some(AccountOverride::Governed {
        max_loss,
        min_stop_distance_pct: parse_min_stop_distance_pct(raw.get("minStopDistancePct")),
        max_loss_by_kind: remembered.then_some(max_loss_by_kind),
    })
}

/// TS: withEnforcedRiskDefaults. Stored settings with defaults applied field by field.
pub fn with_enforced_risk_defaults(raw: &Value) -> ModeSettings {
    let Some(raw) = raw.as_object() else {
        return default_enforced_risk_mode();
    };
    let buffer_bps = match number(raw.get("bufferBps")) {
        Some(bps) if bps.is_finite() && (0.0..=MAX_ENFORCED_RISK_BUFFER_BPS).contains(&bps) => bps,
        _ => DEFAULT_ENFORCED_RISK_BUFFER_BPS,
    };
    let mut account_overrides = BTreeMap::new();
    if let Some(overrides) = record(raw.get("accountOverrides")) {
        for (account, value) in overrides {
            if let Some(parsed) = parse_override(value) {
                account_overrides.insert(account.clone(), parsed);
            }
        }
    }
    // an unreadable active max loss falls back to percent, at the percent the user last entered
    let max_loss = parse_enforced_risk_max_loss(raw.get("maxLoss")).unwrap_or_else(|| {
        let kind = DEFAULT_ENFORCED_RISK_MAX_LOSS.kind();
        let remembered = with_enforced_risk_max_loss_by_kind(None, raw.get("maxLossByKind"));
        let value = enforced_risk_max_loss_value_for(kind, Some(&remembered), None)
            .unwrap_or(DEFAULT_ENFORCED_RISK_MAX_LOSS.value());
        MaxLoss::of(kind, value)
    });
    let max_loss_by_kind =
        with_enforced_risk_max_loss_by_kind(Some(&max_loss), raw.get("maxLossByKind"));
    ModeSettings {
        enabled: raw.get("enabled") == Some(&Value::Bool(true)),
        max_loss,
        max_loss_by_kind: Some(max_loss_by_kind),
        buffer_bps,
        min_stop_distance_pct: parse_min_stop_distance_pct(raw.get("minStopDistancePct"))
            .unwrap_or(DEFAULT_MIN_STOP_DISTANCE_PCT),
        account_overrides,
        auto_stop_loss: raw.get("autoStopLoss") == Some(&Value::Bool(true)),
    }
}

/// TS: resolveEnforcedRiskAccount. Off, exempt, or its max loss (the override, else the global one).
pub fn resolve_enforced_risk_account(settings: &ModeSettings, account: &str) -> AccountPolicy {
    if !settings.enabled {
        return AccountPolicy::Off;
    }
    let max_loss = match settings.account_overrides.get(account) {
        Some(AccountOverride::Exempt { .. }) => return AccountPolicy::Exempt,
        Some(AccountOverride::Governed { max_loss, .. }) => max_loss.clone(),
        None => settings.max_loss.clone(),
    };
    let per_account = match settings.account_overrides.get(account) {
        Some(AccountOverride::Governed {
            min_stop_distance_pct,
            ..
        }) => *min_stop_distance_pct,
        _ => None,
    };
    let min_stop_distance_pct = per_account
        .filter(|value| valid_min_stop_distance_pct(*value))
        .unwrap_or(settings.min_stop_distance_pct);
    AccountPolicy::Enforced(EnforcedPolicy {
        max_loss,
        min_stop_distance_pct,
        buffer_bps: settings.buffer_bps,
    })
}

fn side_of(values: &PerSide, side: PositionSide) -> Option<f64> {
    match side {
        PositionSide::Long => values.long,
        PositionSide::Short => values.short,
    }
}

/// TS: plannedStopFor.
pub fn planned_stop_for(
    planned_stops: Option<&PlannedStops>,
    account: &str,
    symbol: &str,
    side: PositionSide,
) -> Option<f64> {
    let price = planned_stops?
        .get(account)?
        .get(symbol)
        .and_then(|sides| side_of(sides, side))?;
    is_positive_finite(price).then_some(price)
}

/// TS: frozenMaxLossFor. `frozen` is the stored `EnforcedRiskAutoStopFrozen`, read defensively as
/// TS does. Undefined once the setting changed, so the host freezes the new one.
pub fn frozen_max_loss_for(
    frozen: Option<&Value>,
    account: &str,
    symbol: &str,
    side: PositionSide,
    current: &MaxLoss,
) -> Option<f64> {
    let by_symbol = record(record(frozen)?.get(account))?.get(symbol);
    let key = match side {
        PositionSide::Long => "long",
        PositionSide::Short => "short",
    };
    let entry = record(record(by_symbol)?.get(key))?;
    let value = number(entry.get("value")).filter(|value| is_positive_finite(*value))?;
    let from = parse_enforced_risk_max_loss(entry.get("from"))?;
    (from.kind() == current.kind() && from.value() == current.value()).then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn percent(settings: &ModeSettings, account: &str) -> f64 {
        let AccountPolicy::Enforced(policy) = resolve_enforced_risk_account(settings, account)
        else {
            panic!("governed account");
        };
        policy.minimum_stop_distance_pct()
    }

    #[test]
    fn legacy_settings_and_policy_enable_the_default_floor() {
        let settings = with_enforced_risk_defaults(&json!({"enabled":true}));
        assert_eq!(settings.min_stop_distance_pct, 0.5);
        assert_eq!(percent(&settings, "main"), 0.5);
        let policy: EnforcedPolicy = serde_json::from_value(json!({
            "maxLoss":{"kind":"amount","value":100}, "bufferBps":0
        }))
        .unwrap();
        assert_eq!(policy.minimum_stop_distance_pct(), 0.5);
    }

    #[test]
    fn account_floor_overrides_the_global_and_survives_exemption() {
        let settings = with_enforced_risk_defaults(&json!({
            "enabled":true,"minStopDistancePct":0.75,
            "accountOverrides":{
                "custom":{"maxLoss":{"kind":"amount","value":100},"minStopDistancePct":0.25},
                "inherited":{"maxLoss":{"kind":"amount","value":100}},
                "exempt":{"exempt":true,"minStopDistancePct":0.1}
            }
        }));
        assert_eq!(percent(&settings, "main"), 0.75);
        assert_eq!(percent(&settings, "custom"), 0.25);
        assert_eq!(percent(&settings, "inherited"), 0.75);
        assert_eq!(
            resolve_enforced_risk_account(&settings, "exempt"),
            AccountPolicy::Exempt
        );
        assert_eq!(
            serde_json::to_value(&settings).unwrap()["accountOverrides"]["exempt"]["minStopDistancePct"],
            0.1
        );
    }

    #[test]
    fn invalid_floors_cannot_disable_the_policy() {
        for invalid in [
            json!(0),
            json!(-1),
            json!(100),
            json!(1000),
            json!("0.1"),
            json!(null),
        ] {
            let settings = with_enforced_risk_defaults(&json!({
                "enabled":true,"minStopDistancePct":invalid,
                "accountOverrides":{"main":{"maxLoss":{"kind":"amount","value":100},"minStopDistancePct":invalid}}
            }));
            assert_eq!(percent(&settings, "main"), DEFAULT_MIN_STOP_DISTANCE_PCT);
        }
        for invalid in [0.0, -1.0, f64::NAN, f64::INFINITY, 100.0] {
            let policy = EnforcedPolicy {
                max_loss: MaxLoss::Amount { value: 100.0 },
                buffer_bps: 0.0,
                min_stop_distance_pct: invalid,
            };
            assert_eq!(
                policy.minimum_stop_distance_pct(),
                DEFAULT_MIN_STOP_DISTANCE_PCT
            );
        }
    }
}
