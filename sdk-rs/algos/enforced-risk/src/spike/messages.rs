//! The feed texts of `docs/plans/SPIKE_TRIGGERS_v1.md` §7, as `host::messages` builds them: each a
//! `trade.spike-trigger-*` key, its params and the English default. Calm wording only.

use serde::Serialize;

use crate::host::messages::{Param, RuntimeMessage, runtime};

use super::engine::NotFiredReason;
use super::plan::{PlanSkip, PlannedExecution, SpikeAction};
use super::rules::{Direction, RuleProblem, Side, SpikeActionSpec};
use crate::types::OrderSide;

fn text(value: impl Into<String>) -> Param {
    Param::Text(value.into())
}

fn style(execution: PlannedExecution) -> RuntimeMessage {
    match execution {
        PlannedExecution::Market => runtime("trade.spike-trigger-style-market", "market", []),
        PlannedExecution::Chase => runtime("trade.spike-trigger-style-chase", "chase", []),
        PlannedExecution::Limit { price, .. } => runtime(
            "trade.spike-trigger-style-limit",
            "limit at {{price}}",
            [("price", Param::Number(price))],
        ),
    }
}

fn side_message(side: OrderSide) -> RuntimeMessage {
    match side {
        OrderSide::Buy => runtime("trade.spike-trigger-side-buy", "buy", []),
        OrderSide::Sell => runtime("trade.spike-trigger-side-sell", "sell", []),
    }
}

/// "market sell 0.5 BTCUSDT reduce-only": the order an action sends, every word a message. `coins` is its size
/// in base units, as is every size in this file: `action.size()` counts contracts on some venues.
pub fn order_summary(action: &SpikeAction, coins: f64) -> RuntimeMessage {
    let (order_side, symbol, execution) = match action {
        SpikeAction::Close {
            side,
            symbol,
            execution,
            ..
        }
        | SpikeAction::ReduceOnly {
            side,
            symbol,
            execution,
            ..
        }
        | SpikeAction::Open {
            side,
            symbol,
            execution,
            ..
        } => (*side, symbol, *execution),
    };
    let params = [
        ("style", style(execution).into()),
        ("side", side_message(order_side).into()),
        ("size", Param::Number(coins)),
        ("symbol", text(symbol.as_str())),
    ];
    match action {
        SpikeAction::Close { .. } => runtime(
            "trade.spike-trigger-order-close",
            "{{style}} {{side}} {{size}} {{symbol}} close",
            params,
        ),
        SpikeAction::ReduceOnly { .. } => runtime(
            "trade.spike-trigger-order-reduce-only",
            "{{style}} {{side}} {{size}} {{symbol}} reduce-only",
            params,
        ),
        SpikeAction::Open { .. } => runtime(
            "trade.spike-trigger-order-open",
            "{{style}} {{side}} {{size}} {{symbol}}",
            params,
        ),
    }
}

fn direction_message(direction: Direction) -> RuntimeMessage {
    match direction {
        Direction::Up => runtime("trade.spike-trigger-direction-up", "up", []),
        Direction::Down => runtime("trade.spike-trigger-direction-down", "down", []),
        Direction::Either => runtime("trade.spike-trigger-direction-either", "either way", []),
    }
}

pub fn fired(
    symbol: &str,
    direction: Direction,
    percent: bool,
    moved: f64,
    window_s: f64,
    price: f64,
) -> RuntimeMessage {
    let params = [
        ("symbol", text(symbol)),
        // to two decimals: a move of 1.0014005602 reads as 1
        ("move", Param::Number((moved * 100.0).round() / 100.0)),
        ("direction", direction_message(direction).into()),
        ("window", Param::Number(window_s)),
        ("price", Param::Number(price)),
    ];
    if percent {
        runtime(
            "trade.spike-trigger-fired-percent",
            "Spike rule fired: {{symbol}} moved {{move}}% {{direction}} within {{window}} s, to {{price}}",
            params,
        )
    } else {
        runtime(
            "trade.spike-trigger-fired",
            "Spike rule fired: {{symbol}} moved {{move}} {{direction}} within {{window}} s, to {{price}}",
            params,
        )
    }
}

pub fn placed(order: &RuntimeMessage) -> RuntimeMessage {
    runtime(
        "trade.spike-trigger-placed",
        "Spike rule: {{order}} placed",
        [("order", order.clone().into())],
    )
}

pub fn sized(order: &RuntimeMessage, requested: f64, sent: f64) -> RuntimeMessage {
    runtime(
        "trade.spike-trigger-sized",
        "Spike rule: {{order}} placed for {{sent}} instead of {{requested}}",
        [
            ("order", order.clone().into()),
            ("requested", Param::Number(requested)),
            ("sent", Param::Number(sent)),
        ],
    )
}

pub fn resting(order: &RuntimeMessage, rest_s: f64) -> RuntimeMessage {
    runtime(
        "trade.spike-trigger-resting",
        "Spike rule: {{order}} resting for {{rest}} s",
        [
            ("order", order.clone().into()),
            ("rest", Param::Number(rest_s)),
        ],
    )
}

pub fn filled(order: &RuntimeMessage) -> RuntimeMessage {
    runtime(
        "trade.spike-trigger-filled",
        "Spike rule: {{order}} filled",
        [("order", order.clone().into())],
    )
}

pub fn partial(order: &RuntimeMessage, filled: f64, rest_s: f64) -> RuntimeMessage {
    runtime(
        "trade.spike-trigger-partial",
        "Spike rule: {{order}} filled {{filled}}, the rest was cancelled after {{rest}} s",
        [
            ("order", order.clone().into()),
            ("filled", Param::Number(filled)),
            ("rest", Param::Number(rest_s)),
        ],
    )
}

pub fn market_partial(order: &RuntimeMessage, filled: f64, sent: f64) -> RuntimeMessage {
    runtime(
        "trade.spike-trigger-market-partial",
        "Spike rule: {{order}} filled {{filled}} of {{sent}}; the rest did not fill",
        [
            ("order", order.clone().into()),
            ("filled", Param::Number(filled)),
            ("sent", Param::Number(sent)),
        ],
    )
}

pub fn expired(order: &RuntimeMessage, rest_s: f64) -> RuntimeMessage {
    runtime(
        "trade.spike-trigger-expired",
        "Spike rule: {{order}} did not fill within {{rest}} s and was cancelled",
        [
            ("order", order.clone().into()),
            ("rest", Param::Number(rest_s)),
        ],
    )
}

pub fn kept(order: &RuntimeMessage, filled: f64, reason: Option<&str>) -> RuntimeMessage {
    runtime(
        "trade.spike-trigger-kept",
        "Spike rule: {{order}} filled {{filled}} and stays open, because a stop for the filled part could not be confirmed{{reason}}. Its own stop starts only once it fills completely. Set a stop now.",
        [
            ("order", order.clone().into()),
            ("filled", Param::Number(filled)),
            ("reason", Param::reason(text(reason.unwrap_or_default()))),
        ],
    )
}

pub fn unprotected(order: &RuntimeMessage, size: f64) -> RuntimeMessage {
    runtime(
        "trade.spike-trigger-unprotected",
        "Spike rule: {{size}} of {{order}} filled while it was being cancelled and has no stop. Set a stop now.",
        [
            ("order", order.clone().into()),
            ("size", Param::Number(size)),
        ],
    )
}

pub fn chasing(order: &RuntimeMessage) -> RuntimeMessage {
    runtime(
        "trade.spike-trigger-chasing",
        "Spike rule: chasing {{order}}",
        [("order", order.clone().into())],
    )
}

pub fn chase_ended(order: &RuntimeMessage, filled: f64, reason: Option<&str>) -> RuntimeMessage {
    runtime(
        "trade.spike-trigger-chase-ended",
        "Spike rule: chase {{order}} ended, filled {{filled}}{{reason}}",
        [
            ("order", order.clone().into()),
            ("filled", Param::Number(filled)),
            ("reason", Param::reason(text(reason.unwrap_or_default()))),
        ],
    )
}

pub fn refused(order: &RuntimeMessage, reason: &str) -> RuntimeMessage {
    runtime(
        "trade.spike-trigger-refused",
        "Spike rule: {{order}} was not placed{{reason}}",
        [
            ("order", order.clone().into()),
            ("reason", Param::reason(text(reason))),
        ],
    )
}

pub fn unknown(order: &RuntimeMessage, reason: Option<&str>) -> RuntimeMessage {
    runtime(
        "trade.spike-trigger-unknown",
        "Spike rule: {{order}} may have been placed{{reason}}. Check your open orders and positions before trying again; this rule sent nothing more.",
        [
            ("order", order.clone().into()),
            ("reason", Param::reason(text(reason.unwrap_or_default()))),
        ],
    )
}

/// A market order acknowledged without a fill its own fills prove.
pub fn fill_unproven(order: &RuntimeMessage) -> RuntimeMessage {
    runtime(
        "trade.spike-trigger-fill-unproven",
        "Spike rule: {{order}} was accepted, but its fill could not be confirmed. Check your open orders and positions before trying again; this rule sent nothing more.",
        [("order", order.clone().into())],
    )
}

/// A cancel (or a chase stop) whose outcome is not confirmed: the order may still be working.
pub fn cancel_unknown(order: &RuntimeMessage) -> RuntimeMessage {
    runtime(
        "trade.spike-trigger-cancel-unknown",
        "Spike rule: stopping {{order}} was not confirmed, so it may still be working. Check your open orders; this rule sent nothing more.",
        [("order", order.clone().into())],
    )
}

fn skip_reason(skip: PlanSkip) -> RuntimeMessage {
    match skip {
        PlanSkip::NoMarket => runtime(
            "trade.spike-trigger-skip-no-market",
            "the market is not loaded",
            [],
        ),
        PlanSkip::NoPosition => runtime(
            "trade.spike-trigger-skip-no-position",
            "no open position to close",
            [],
        ),
        PlanSkip::UnknownPosition => runtime(
            "trade.spike-trigger-skip-unknown-position",
            "the position size is not known yet",
            [],
        ),
        PlanSkip::SizeRoundsToZero => runtime(
            "trade.spike-trigger-skip-too-small",
            "the size is below one lot",
            [],
        ),
        PlanSkip::BadMarket => runtime(
            "trade.spike-trigger-skip-bad-market",
            "the market's size or price step is not usable",
            [],
        ),
        PlanSkip::Locked => runtime(
            "trade.spike-trigger-skip-locked",
            "the position is locked",
            [],
        ),
        PlanSkip::Spot => runtime(
            "trade.spike-trigger-skip-spot",
            "spike rules do not trade spot markets",
            [],
        ),
        PlanSkip::NoAutoStop => runtime(
            "trade.spike-trigger-skip-no-auto-stop",
            "this device does not maintain Auto SL for the rule's account",
            [],
        ),
        PlanSkip::OpeningChase => runtime(
            "trade.spike-trigger-skip-opening-chase",
            "an opening cannot be chased",
            [],
        ),
    }
}

pub fn skipped(index: usize, skip: PlanSkip) -> RuntimeMessage {
    runtime(
        "trade.spike-trigger-skipped",
        "Spike rule: action {{index}} skipped: {{reason}}",
        [
            ("index", Param::Number((index + 1) as f64)),
            ("reason", skip_reason(skip).into()),
        ],
    )
}

/// "reduce-only sell 0.5": a rule's step as the trader wrote it, in base units.
pub fn step(spec: &SpikeActionSpec) -> RuntimeMessage {
    let side_of = |side: &Side| {
        Param::from(side_message(match side {
            Side::Buy => OrderSide::Buy,
            Side::Sell => OrderSide::Sell,
        }))
    };
    match spec {
        SpikeActionSpec::Close { percent, .. } => runtime(
            "trade.spike-trigger-step-close",
            "close {{percent}}%",
            [("percent", Param::Number(*percent))],
        ),
        SpikeActionSpec::ReduceOnly { side, size, .. } => runtime(
            "trade.spike-trigger-step-reduce-only",
            "reduce-only {{side}} {{size}}",
            [("side", side_of(side)), ("size", Param::Number(*size))],
        ),
        SpikeActionSpec::Open { side, size, .. } => runtime(
            "trade.spike-trigger-step-open",
            "{{side}} {{size}}",
            [("side", side_of(side)), ("size", Param::Number(*size))],
        ),
    }
}

/// A step sent for less than the rule asked, because its opening order did not fully go out.
pub fn part_of(step: RuntimeMessage) -> RuntimeMessage {
    runtime(
        "trade.spike-trigger-step-part",
        "part of {{step}}",
        [("step", step.into())],
    )
}

fn list(steps: Vec<RuntimeMessage>) -> RuntimeMessage {
    steps
        .into_iter()
        .reduce(|before, next| {
            runtime(
                "trade.spike-trigger-step-list",
                "{{before}}, {{next}}",
                [("before", before.into()), ("next", next.into())],
            )
        })
        .unwrap_or_else(|| runtime("trade.spike-trigger-step-none", "nothing", []))
}

/// The one notice of a firing that live prices broke off in: what went out and what did not.
pub fn partly_sent(
    symbol: &str,
    sent: Vec<RuntimeMessage>,
    unconfirmed: Vec<RuntimeMessage>,
    unsent: Vec<RuntimeMessage>,
) -> RuntimeMessage {
    if unconfirmed.is_empty() {
        return runtime(
            "trade.spike-trigger-partly-sent",
            "Live prices for {{symbol}} were interrupted while a spike rule was running. Sent: {{sent}}. Not sent: {{unsent}}",
            [
                ("symbol", text(symbol)),
                ("sent", list(sent).into()),
                ("unsent", list(unsent).into()),
            ],
        );
    }
    runtime(
        "trade.spike-trigger-partly-sent-unconfirmed",
        "Live prices for {{symbol}} were interrupted while a spike rule was running. Sent: {{sent}}. Not confirmed: {{unconfirmed}}. Not sent: {{unsent}}",
        [
            ("symbol", text(symbol)),
            ("sent", list(sent).into()),
            ("unconfirmed", list(unconfirmed).into()),
            ("unsent", list(unsent).into()),
        ],
    )
}

/// The next page's notice of a firing whose page closed partway.
pub fn page_closed(
    symbol: &str,
    sent: Vec<RuntimeMessage>,
    unconfirmed: Vec<RuntimeMessage>,
    unsent: Vec<RuntimeMessage>,
) -> RuntimeMessage {
    runtime(
        "trade.spike-trigger-page-closed",
        "Tealstreet closed while a spike rule was running on {{symbol}}. Sent: {{sent}}. Not confirmed: {{unconfirmed}}. Not sent: {{unsent}}",
        [
            ("symbol", text(symbol)),
            ("sent", list(sent).into()),
            ("unconfirmed", list(unconfirmed).into()),
            ("unsent", list(unsent).into()),
        ],
    )
}

/// The next page's notice of orders still out when a stopped firing's page closed.
pub fn page_closed_unconfirmed(orders: Vec<RuntimeMessage>) -> RuntimeMessage {
    runtime(
        "trade.spike-trigger-page-closed-unconfirmed",
        "Tealstreet closed before a stopped spike rule's order was confirmed: {{orders}}. Check your open orders and positions.",
        [("orders", list(orders).into())],
    )
}

/// Why a firing sends nothing more.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum StopReason {
    RuleChanged,
    RuleDisarmed,
    RuleRemoved,
    LostLease,
    StaleSettings,
    PositionLate,
    /// Live prices were interrupted: the crossing was measured before the break.
    PricesLost,
    Unconfirmed,
}

fn stop_reason(reason: StopReason) -> RuntimeMessage {
    let (key, text) = match reason {
        StopReason::RuleChanged => ("trade.spike-trigger-stop-changed", "the rule was changed"),
        StopReason::RuleDisarmed => ("trade.spike-trigger-stop-disarmed", "the rule was disarmed"),
        StopReason::RuleRemoved => ("trade.spike-trigger-stop-removed", "the rule was removed"),
        StopReason::LostLease => (
            "trade.spike-trigger-stop-lost-lease",
            "this device no longer runs the account",
        ),
        StopReason::StaleSettings => (
            "trade.spike-trigger-stop-stale-settings",
            "settings could not be refreshed in time",
        ),
        StopReason::PositionLate => (
            "trade.spike-trigger-stop-position-late",
            "the position did not update in time",
        ),
        StopReason::PricesLost => (
            "trade.spike-trigger-stop-prices-lost",
            "live prices were interrupted",
        ),
        StopReason::Unconfirmed => (
            "trade.spike-trigger-stop-unconfirmed",
            "an order's outcome is not confirmed",
        ),
    };
    runtime(key, text, [])
}

pub fn stopped(placed: usize, total: usize, reason: StopReason) -> RuntimeMessage {
    runtime(
        "trade.spike-trigger-stopped",
        "Spike rule stopped after {{sent}} of {{total}} actions{{reason}}",
        [
            ("sent", Param::Number(placed as f64)),
            ("total", Param::Number(total as f64)),
            ("reason", Param::reason(stop_reason(reason).into())),
        ],
    )
}

pub fn done(placed: usize, total: usize) -> RuntimeMessage {
    runtime(
        "trade.spike-trigger-done",
        "Spike rule finished: {{placed}} of {{total}} actions placed",
        [
            ("placed", Param::Number(placed as f64)),
            ("total", Param::Number(total as f64)),
        ],
    )
}

fn not_fired_reason(reason: NotFiredReason) -> RuntimeMessage {
    let (key, text) = match reason {
        NotFiredReason::Standby => (
            "trade.spike-trigger-not-fired-standby",
            "another device runs this account",
        ),
        NotFiredReason::Pending => (
            "trade.spike-trigger-not-fired-pending",
            "waiting for the account's automation lease",
        ),
        NotFiredReason::Fallback => (
            "trade.spike-trigger-not-fired-fallback",
            "the automation lease is unreachable",
        ),
        NotFiredReason::NoElection => (
            "trade.spike-trigger-not-fired-no-election",
            "no automation lease for this account",
        ),
        NotFiredReason::Settling => (
            "trade.spike-trigger-not-fired-settling",
            "this device only just took over the account",
        ),
        NotFiredReason::StaleSettings => (
            "trade.spike-trigger-not-fired-stale-settings",
            "settings could not be refreshed in time",
        ),
        NotFiredReason::CoolingDown => (
            "trade.spike-trigger-not-fired-cooling-down",
            "the rule is cooling down",
        ),
        NotFiredReason::Busy => (
            "trade.spike-trigger-not-fired-busy",
            "the rule's previous firing is still running",
        ),
        NotFiredReason::ClaimedElsewhere => (
            "trade.spike-trigger-not-fired-claimed-elsewhere",
            "the trigger was already claimed, and no order is confirmed",
        ),
        NotFiredReason::RuleChanged => (
            "trade.spike-trigger-not-fired-rule-changed",
            "the rule changed on another device",
        ),
        NotFiredReason::AwaitingRule => (
            "trade.spike-trigger-not-fired-awaiting-rule",
            "the rule changed on another device and is being read again",
        ),
        NotFiredReason::PricesLost => (
            "trade.spike-trigger-not-fired-prices-lost",
            "live prices were interrupted",
        ),
    };
    runtime(key, text, [])
}

pub fn not_fired(symbol: &str, reason: NotFiredReason) -> RuntimeMessage {
    runtime(
        "trade.spike-trigger-not-fired",
        "{{symbol}} crossed a spike rule, but this device did not act ({{reason}})",
        [
            ("symbol", text(symbol)),
            ("reason", not_fired_reason(reason).into()),
        ],
    )
}

pub fn prices_stalled(symbol: &str) -> RuntimeMessage {
    runtime(
        "trade.spike-trigger-prices-stalled",
        "Spike rules on {{symbol}} are not running: no price has arrived for it",
        [("symbol", text(symbol))],
    )
}

/// The claim was not answered in time: it may still land, which would spend a `once` rule.
pub fn record_unconfirmed() -> RuntimeMessage {
    runtime(
        "trade.spike-trigger-record-unconfirmed",
        "A spike rule crossed, but we couldn't confirm the trigger was recorded. It may count as used, and no order was sent",
        [],
    )
}

pub fn record_failed() -> RuntimeMessage {
    runtime(
        "trade.spike-trigger-record-failed",
        "A spike rule crossed, but its firing could not be recorded, so no orders were sent",
        [],
    )
}

fn field_message(problem: &RuleProblem) -> RuntimeMessage {
    let (key, text) = match problem.field() {
        "window" => ("trade.spike-trigger-field-window", "window"),
        "threshold" => ("trade.spike-trigger-field-threshold", "threshold"),
        "cooldown" => ("trade.spike-trigger-field-cooldown", "cooldown"),
        "actions" => ("trade.spike-trigger-field-actions", "actions"),
        "percent" => ("trade.spike-trigger-field-percent", "percent"),
        "size" => ("trade.spike-trigger-field-size", "size"),
        "rest time" => ("trade.spike-trigger-field-rest-time", "rest time"),
        "armed" => ("trade.spike-trigger-field-armed", "armed switch"),
        "id" => ("trade.spike-trigger-field-id", "id"),
        "rules" => ("trade.spike-trigger-field-rules", "number of rules"),
        "symbol" => ("trade.spike-trigger-field-symbol", "symbol"),
        "execution" => ("trade.spike-trigger-field-execution", "order style"),
        "account" => (
            "trade.spike-trigger-field-account",
            "account (save it again)",
        ),
        _ => ("trade.spike-trigger-field-rule", "rule"),
    };
    runtime(key, text, [])
}

pub fn rule_refused(problem: &RuleProblem) -> RuntimeMessage {
    runtime(
        "trade.spike-trigger-rule-refused",
        "A spike rule is not valid and will not run: check its {{field}}",
        [("field", field_message(problem).into())],
    )
}
