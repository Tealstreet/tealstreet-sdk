//! A spike rule as the synced `trade.spikeTriggers` setting stores it (`docs/plans/SPIKE_TRIGGERS_v1.md`
//! in the monorepo, section 1), and the checks every host runs before arming one. A rule that fails
//! any check is refused whole, with the reason: an old host never half-runs a rule a newer editor wrote.

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const MIN_WINDOW_MS: f64 = 10_000.0;
pub const MAX_WINDOW_MS: f64 = 900_000.0;
pub const MAX_ACTIONS: usize = 5;
pub const MAX_RULES_PER_ACCOUNT: usize = 20;
pub const MIN_COOLDOWN_MS: f64 = 60_000.0;
pub const DEFAULT_COOLDOWN_MS: f64 = 300_000.0;

// Every shape refuses fields it does not know, so a field a newer editor adds (a per-action stop,
// a trigger kind) refuses the rule on an older host instead of being dropped.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SpikeRule {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The label the rule was written under: whose locks and risk policy it is held to.
    pub account: String,
    /// The venue account's lease key (`host::lease_key`), stamped by the editor: the engine of the
    /// host holding that venue account runs the rule, under whatever label it gives it.
    pub account_key: String,
    pub symbol: String,
    pub armed: bool,
    /// Epoch ms of the arming: the one-shot key a firing record names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub armed_at: Option<f64>,
    pub trigger: Trigger,
    #[serde(default)]
    pub repeat: Repeat,
    pub actions: Vec<SpikeActionSpec>,
    /// Epoch ms of the last edit; the claim refuses a firing of a copy older than the stored one.
    pub updated_at: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Trigger {
    pub window_ms: f64,
    pub threshold: Threshold,
    pub direction: Direction,
}

/// `absolute` is in quote units; `percent` is in percent of the window's extreme (1.5 is 1.5%).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum Threshold {
    Absolute { value: f64 },
    Percent { value: f64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Direction {
    Up,
    Down,
    Either,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "camelCase", deny_unknown_fields)]
pub enum Repeat {
    // `{}`: a unit variant would ignore unknown fields
    Once {},
    #[serde(rename_all = "camelCase")]
    Repeat {
        #[serde(default = "default_cooldown")]
        cooldown_ms: f64,
    },
}

impl Default for Repeat {
    fn default() -> Self {
        Repeat::Once {}
    }
}

fn default_cooldown() -> f64 {
    DEFAULT_COOLDOWN_MS
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Side {
    Buy,
    Sell,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CloseSide {
    Long,
    Short,
    Any,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum SpikeActionSpec {
    /// Close `percent` (1 ..= 100) of the open position on `side`.
    Close {
        percent: f64,
        side: CloseSide,
        execution: Execution,
    },
    /// A reduce-only order of `size` base units.
    ReduceOnly {
        side: Side,
        size: f64,
        execution: Execution,
    },
    /// An opening order of `size` base units, through the host's enforced-risk gate.
    Open {
        side: Side,
        size: f64,
        execution: Execution,
    },
}

impl SpikeActionSpec {
    pub fn execution(&self) -> &Execution {
        match self {
            SpikeActionSpec::Close { execution, .. }
            | SpikeActionSpec::ReduceOnly { execution, .. }
            | SpikeActionSpec::Open { execution, .. } => execution,
        }
    }
}

/// How an order action executes. `limit` rests at the measured trigger price for `rest_ms`
/// (default: the rule's window), then its remainder is cancelled.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "style", rename_all = "camelCase", deny_unknown_fields)]
pub enum Execution {
    // `{}`: a unit variant would ignore unknown fields (a future slippage bound)
    Market {},
    Chase {},
    #[serde(rename_all = "camelCase")]
    Limit {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rest_ms: Option<f64>,
    },
}

/// Why a rule was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuleProblem {
    /// The stored value does not parse as a rule (an unknown action kind or execution style
    /// included); the serde error text.
    Unreadable(String),
    Window,
    Threshold,
    Cooldown,
    NoActions,
    TooManyActions,
    Percent {
        action: usize,
    },
    Size {
        action: usize,
    },
    RestTime {
        action: usize,
    },
    /// Armed with no `armedAt`: a once rule would have no key to be spent by.
    ArmedWithoutStamp,
    /// No venue account key, or no edit stamp: no host could claim a firing of it.
    Unstamped,
    /// An `open` with the `chase` style: a chase cannot attach Auto SL's stop (§6).
    OpeningChase {
        action: usize,
    },
    /// A spot market: reduce-only is not enforced there, so a close could buy (§1).
    SpotMarket,
    /// Written under this label for a venue account whose key has changed since (a rotated API
    /// key, a re-added account): it runs nowhere until it is saved again.
    KeyChanged,
    DuplicateId,
    TooManyRules,
    /// The account lists no market under the rule's symbol.
    UnknownSymbol,
}

impl RuleProblem {
    /// The field the trader fixes, in the editor's words.
    pub fn field(&self) -> &'static str {
        match self {
            RuleProblem::Unreadable(_) => "rule",
            RuleProblem::Window => "window",
            RuleProblem::Threshold => "threshold",
            RuleProblem::Cooldown => "cooldown",
            RuleProblem::NoActions | RuleProblem::TooManyActions => "actions",
            RuleProblem::Percent { .. } => "percent",
            RuleProblem::Size { .. } => "size",
            RuleProblem::RestTime { .. } => "rest time",
            RuleProblem::ArmedWithoutStamp => "armed",
            RuleProblem::Unstamped | RuleProblem::KeyChanged => "account",
            RuleProblem::OpeningChase { .. } => "execution",
            RuleProblem::SpotMarket => "symbol",
            RuleProblem::DuplicateId => "id",
            RuleProblem::TooManyRules => "rules",
            RuleProblem::UnknownSymbol => "symbol",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct RuleRefusal {
    /// The rule's id when it could be read.
    pub rule_id: Option<String>,
    pub problem: RuleProblem,
}

fn positive(value: f64) -> bool {
    value.is_finite() && value > 0.0
}

/// One rule's own fields; `parse_rules` adds the checks across rules.
pub fn validate(rule: &SpikeRule) -> Result<(), RuleProblem> {
    if rule.account_key.is_empty() || !positive(rule.updated_at) {
        return Err(RuleProblem::Unstamped);
    }
    let window = rule.trigger.window_ms;
    // whole milliseconds: rules with one window length share one price window
    if !window.is_finite()
        || window.fract() != 0.0
        || !(MIN_WINDOW_MS..=MAX_WINDOW_MS).contains(&window)
    {
        return Err(RuleProblem::Window);
    }
    let threshold = match rule.trigger.threshold {
        Threshold::Absolute { value } => positive(value),
        Threshold::Percent { value } => positive(value) && value < 100.0,
    };
    if !threshold {
        return Err(RuleProblem::Threshold);
    }
    if let Repeat::Repeat { cooldown_ms } = rule.repeat
        && !(cooldown_ms.is_finite() && cooldown_ms >= MIN_COOLDOWN_MS)
    {
        return Err(RuleProblem::Cooldown);
    }
    if rule.actions.is_empty() {
        return Err(RuleProblem::NoActions);
    }
    if rule.actions.len() > MAX_ACTIONS {
        return Err(RuleProblem::TooManyActions);
    }
    for (action, spec) in rule.actions.iter().enumerate() {
        if let SpikeActionSpec::Open {
            execution: Execution::Chase {},
            ..
        } = spec
        {
            return Err(RuleProblem::OpeningChase { action });
        }
        match spec {
            SpikeActionSpec::Close { percent, .. } => {
                if !(percent.is_finite() && (1.0..=100.0).contains(percent)) {
                    return Err(RuleProblem::Percent { action });
                }
            }
            SpikeActionSpec::ReduceOnly { size, .. } | SpikeActionSpec::Open { size, .. } => {
                if !positive(*size) {
                    return Err(RuleProblem::Size { action });
                }
            }
        }
        if let Execution::Limit {
            rest_ms: Some(rest_ms),
        } = spec.execution()
            && !(rest_ms.is_finite() && (1_000.0..=MAX_WINDOW_MS * 4.0).contains(rest_ms))
        {
            return Err(RuleProblem::RestTime { action });
        }
    }
    if rule.armed && !rule.armed_at.is_some_and(f64::is_finite) {
        return Err(RuleProblem::ArmedWithoutStamp);
    }
    Ok(())
}

/// The setting's `rules` array, each element read and checked on its own so one bad rule refuses
/// only itself. A repeated id refuses every copy after the first; past `MAX_RULES_PER_ACCOUNT` on one
/// venue account (by `accountKey`, whatever its labels) the later rules are refused.
pub fn parse_rules(rules: &[Value]) -> Vec<Result<SpikeRule, RuleRefusal>> {
    let mut seen_ids: Vec<String> = Vec::new();
    let mut per_account: Vec<(String, usize)> = Vec::new();
    rules
        .iter()
        .map(|value| {
            let rule_id = value.get("id").and_then(Value::as_str).map(str::to_owned);
            let refuse = |problem| RuleRefusal {
                rule_id: rule_id.clone(),
                problem,
            };
            let stamped = value
                .get("accountKey")
                .is_some_and(|key| key.as_str().is_some_and(|key| !key.is_empty()))
                && value.get("updatedAt").is_some_and(Value::is_number);
            if !stamped {
                return Err(refuse(RuleProblem::Unstamped));
            }
            let rule: SpikeRule = serde_json::from_value(value.clone())
                .map_err(|error| refuse(RuleProblem::Unreadable(error.to_string())))?;
            validate(&rule).map_err(refuse)?;
            if seen_ids.contains(&rule.id) {
                return Err(refuse(RuleProblem::DuplicateId));
            }
            seen_ids.push(rule.id.clone());
            let count = match per_account
                .iter_mut()
                .find(|(account, _)| *account == rule.account_key)
            {
                Some((_, count)) => count,
                None => {
                    per_account.push((rule.account_key.clone(), 0));
                    &mut per_account.last_mut().expect("just pushed").1
                }
            };
            *count += 1;
            if *count > MAX_RULES_PER_ACCOUNT {
                return Err(refuse(RuleProblem::TooManyRules));
            }
            Ok(rule)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sams_rule() -> Value {
        json!({
            "id": "r1",
            "account": "Main",
            "accountKey": "key-main",
            "symbol": "BTCUSDT",
            "armed": true,
            "armedAt": 1_765_000_000_000.0,
            "trigger": { "windowMs": 60_000, "threshold": { "kind": "absolute", "value": 300 }, "direction": "either" },
            "repeat": { "mode": "once" },
            "actions": [
                { "kind": "close", "percent": 50, "side": "any", "execution": { "style": "market" } },
                { "kind": "reduceOnly", "side": "sell", "size": 0.5, "execution": { "style": "market" } },
                { "kind": "open", "side": "buy", "size": 0.5, "execution": { "style": "market" } }
            ],
            "updatedAt": 1_765_000_000_000.0
        })
    }

    fn with(mut rule: Value, path: &[&str], value: Value) -> Value {
        let mut at = &mut rule;
        for key in &path[..path.len() - 1] {
            at = match key.parse::<usize>() {
                Ok(index) => &mut at[index],
                Err(_) => &mut at[*key],
            };
        }
        at[path[path.len() - 1]] = value;
        rule
    }

    fn problem(rule: Value) -> RuleProblem {
        parse_rules(&[rule]).remove(0).expect_err("refused").problem
    }

    #[test]
    fn sams_example_parses() {
        let rule = parse_rules(&[sams_rule()]).remove(0).expect("valid");
        assert_eq!(rule.trigger.threshold, Threshold::Absolute { value: 300.0 });
        assert_eq!(rule.trigger.direction, Direction::Either);
        assert_eq!(rule.repeat, Repeat::Once {});
        assert_eq!(rule.actions.len(), 3);
        assert_eq!(
            rule.actions[2],
            SpikeActionSpec::Open {
                side: Side::Buy,
                size: 0.5,
                execution: Execution::Market {}
            }
        );
    }

    #[test]
    fn repeat_defaults_to_once_and_limit_rest_is_optional() {
        let mut rule = sams_rule();
        rule.as_object_mut().unwrap().remove("repeat");
        let rule = with(
            rule,
            &["actions", "0", "execution"],
            json!({ "style": "limit" }),
        );
        let rule = parse_rules(&[rule]).remove(0).expect("valid");
        assert_eq!(rule.repeat, Repeat::Once {});
        assert_eq!(
            *rule.actions[0].execution(),
            Execution::Limit { rest_ms: None }
        );
    }

    #[test]
    fn an_unknown_action_kind_refuses_the_whole_rule() {
        let rule = with(
            sams_rule(),
            &["actions", "1", "kind"],
            json!("trailingStop"),
        );
        assert!(matches!(problem(rule), RuleProblem::Unreadable(_)));
        let rule = with(
            sams_rule(),
            &["actions", "1", "execution"],
            json!({ "style": "twap" }),
        );
        assert!(matches!(problem(rule), RuleProblem::Unreadable(_)));
    }

    #[test]
    fn bounds_are_checked() {
        assert_eq!(
            problem(with(sams_rule(), &["trigger", "windowMs"], json!(5_000))),
            RuleProblem::Window
        );
        assert_eq!(
            problem(with(
                sams_rule(),
                &["trigger", "windowMs"],
                json!(1_000_000)
            )),
            RuleProblem::Window
        );
        assert_eq!(
            problem(with(
                sams_rule(),
                &["trigger", "threshold", "value"],
                json!(0)
            )),
            RuleProblem::Threshold
        );
        assert_eq!(
            problem(with(
                sams_rule(),
                &["trigger", "threshold"],
                json!({ "kind": "percent", "value": 150 })
            )),
            RuleProblem::Threshold
        );
        assert_eq!(
            problem(with(
                sams_rule(),
                &["repeat"],
                json!({ "mode": "repeat", "cooldownMs": 30_000 })
            )),
            RuleProblem::Cooldown
        );
        assert_eq!(
            problem(with(sams_rule(), &["actions", "0", "percent"], json!(0))),
            RuleProblem::Percent { action: 0 }
        );
        assert_eq!(
            problem(with(sams_rule(), &["actions", "2", "size"], json!(-1))),
            RuleProblem::Size { action: 2 }
        );
        assert_eq!(
            problem(with(
                sams_rule(),
                &["actions", "1", "execution"],
                json!({ "style": "limit", "restMs": 10 })
            )),
            RuleProblem::RestTime { action: 1 }
        );
        assert_eq!(
            problem(with(sams_rule(), &["actions"], json!([]))),
            RuleProblem::NoActions
        );
        let six = json!([
            { "kind": "close", "percent": 10, "side": "any", "execution": { "style": "market" } },
            { "kind": "close", "percent": 10, "side": "any", "execution": { "style": "market" } },
            { "kind": "close", "percent": 10, "side": "any", "execution": { "style": "market" } },
            { "kind": "close", "percent": 10, "side": "any", "execution": { "style": "market" } },
            { "kind": "close", "percent": 10, "side": "any", "execution": { "style": "market" } },
            { "kind": "close", "percent": 10, "side": "any", "execution": { "style": "market" } }
        ]);
        assert_eq!(
            problem(with(sams_rule(), &["actions"], six)),
            RuleProblem::TooManyActions
        );
    }

    #[test]
    fn an_armed_rule_needs_its_stamp() {
        let mut rule = sams_rule();
        rule.as_object_mut().unwrap().remove("armedAt");
        assert_eq!(problem(rule.clone()), RuleProblem::ArmedWithoutStamp);
        // a disarmed rule needs none
        let rule = with(rule, &["armed"], json!(false));
        assert!(parse_rules(&[rule]).remove(0).is_ok());
    }

    #[test]
    fn one_bad_rule_refuses_only_itself() {
        let bad = with(sams_rule(), &["id"], json!("r2"));
        let bad = with(bad, &["trigger", "windowMs"], json!(1));
        let good = with(sams_rule(), &["id"], json!("r3"));
        let parsed = parse_rules(&[sams_rule(), bad, good, sams_rule()]);
        assert!(parsed[0].is_ok());
        assert_eq!(
            parsed[1].as_ref().unwrap_err(),
            &RuleRefusal {
                rule_id: Some("r2".into()),
                problem: RuleProblem::Window
            }
        );
        assert!(parsed[2].is_ok());
        assert_eq!(
            parsed[3].as_ref().unwrap_err().problem,
            RuleProblem::DuplicateId
        );
    }

    #[test]
    fn at_most_twenty_rules_per_account() {
        let rules: Vec<Value> = (0..22)
            .map(|i| with(sams_rule(), &["id"], json!(format!("r{i}"))))
            .collect();
        let parsed = parse_rules(&rules);
        assert!(parsed[..20].iter().all(Result::is_ok));
        assert!(
            parsed[20..]
                .iter()
                .all(|r| r.as_ref().unwrap_err().problem == RuleProblem::TooManyRules)
        );
        // counted per venue account: another label of the same key is still over the cap
        let relabelled = with(
            with(sams_rule(), &["id"], json!("y")),
            &["account"],
            json!("Main (2)"),
        );
        let other = with(
            with(sams_rule(), &["id"], json!("x")),
            &["accountKey"],
            json!("key-other"),
        );
        let mut more = rules.clone();
        more.push(relabelled);
        more.push(other);
        let parsed = parse_rules(&more);
        assert_eq!(
            parsed[22].as_ref().unwrap_err().problem,
            RuleProblem::TooManyRules
        );
        assert!(parsed[23].is_ok());
    }

    #[test]
    fn unknown_fields_and_missing_stamps_refuse_the_rule() {
        let stop = with(
            sams_rule(),
            &["actions", "2", "stop"],
            json!({ "price": 1 }),
        );
        assert!(matches!(problem(stop), RuleProblem::Unreadable(_)));
        let kind = with(sams_rule(), &["trigger", "kind"], json!("price"));
        assert!(matches!(problem(kind), RuleProblem::Unreadable(_)));
        let mut keyless = sams_rule();
        keyless.as_object_mut().unwrap().remove("accountKey");
        assert_eq!(problem(keyless), RuleProblem::Unstamped);
        // unit-like variants refuse unknown fields too
        let slippage = with(
            sams_rule(),
            &["actions", "0", "execution", "slippageBps"],
            json!(5),
        );
        assert!(matches!(problem(slippage), RuleProblem::Unreadable(_)));
        let once_cooldown = with(sams_rule(), &["repeat", "cooldownMs"], json!(60_000));
        assert!(matches!(problem(once_cooldown), RuleProblem::Unreadable(_)));
        assert_eq!(
            problem(with(sams_rule(), &["accountKey"], json!(""))),
            RuleProblem::Unstamped
        );
        let mut unstamped = sams_rule();
        unstamped.as_object_mut().unwrap().remove("updatedAt");
        assert_eq!(problem(unstamped), RuleProblem::Unstamped);
        assert_eq!(
            problem(with(sams_rule(), &["trigger", "windowMs"], json!(10_000.5))),
            RuleProblem::Window
        );
    }

    #[test]
    fn an_opening_chase_is_refused() {
        let rule = with(
            sams_rule(),
            &["actions", "2", "execution"],
            json!({ "style": "chase" }),
        );
        assert_eq!(problem(rule), RuleProblem::OpeningChase { action: 2 });
        // a reduce-only chase is fine
        let rule = with(
            sams_rule(),
            &["actions", "1", "execution"],
            json!({ "style": "chase" }),
        );
        assert!(parse_rules(&[rule]).remove(0).is_ok());
    }

    #[test]
    fn a_repeat_rule_without_a_cooldown_takes_the_default() {
        let rule = with(sams_rule(), &["repeat"], json!({ "mode": "repeat" }));
        let parsed = parse_rules(&[rule]).remove(0).expect("valid");
        assert_eq!(
            parsed.repeat,
            Repeat::Repeat {
                cooldown_ms: DEFAULT_COOLDOWN_MS
            }
        );
    }
}
