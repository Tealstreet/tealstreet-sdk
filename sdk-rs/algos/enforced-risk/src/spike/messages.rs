//! The feed texts of `docs/plans/SPIKE_TRIGGERS_v1.md` §7, as `host::messages` builds them: each a
//! `trade.spike-trigger-*` key, its params and the English default. Calm wording only.

use crate::host::messages::{Param, RuntimeMessage, runtime};

use super::plan::{PlanSkip, PlannedExecution, SpikeAction};
use super::rules::RuleProblem;
use crate::types::OrderSide;

fn text(value: impl Into<String>) -> Param {
    Param::Text(value.into())
}

fn side(side: OrderSide) -> &'static str {
    match side {
        OrderSide::Buy => "buy",
        OrderSide::Sell => "sell",
    }
}

/// "market sell 0.5 BTCUSDT reduce-only", the order an action sends, for the English default.
pub fn order_summary(action: &SpikeAction) -> String {
    let (kind, order_side, size, symbol, execution) = match action {
        SpikeAction::Close {
            side,
            size,
            symbol,
            execution,
            ..
        } => ("close", *side, *size, symbol, *execution),
        SpikeAction::ReduceOnly {
            side,
            size,
            symbol,
            execution,
        } => ("reduce-only", *side, *size, symbol, *execution),
        SpikeAction::Open {
            side,
            size,
            symbol,
            execution,
        } => ("", *side, *size, symbol, *execution),
    };
    let style = match execution {
        PlannedExecution::Market => "market".to_owned(),
        PlannedExecution::Chase => "chase".to_owned(),
        PlannedExecution::Limit { price, .. } => {
            format!("limit at {}", safe_cex_num::js_number_string(price))
        }
    };
    let size = safe_cex_num::js_number_string(size);
    if kind.is_empty() {
        format!("{style} {} {size} {symbol}", side(order_side))
    } else {
        format!("{style} {} {size} {symbol} {kind}", side(order_side))
    }
}

pub fn fired(
    symbol: &str,
    direction: &str,
    moved: f64,
    window_s: f64,
    price: f64,
) -> RuntimeMessage {
    runtime(
        "trade.spike-trigger-fired",
        "Spike rule fired: {{symbol}} moved {{move}} {{direction}} within {{window}} s, to {{price}}",
        [
            ("symbol", text(symbol)),
            ("move", Param::Number(moved)),
            ("direction", text(direction)),
            ("window", Param::Number(window_s)),
            ("price", Param::Number(price)),
        ],
    )
}

pub fn placed(order: &str) -> RuntimeMessage {
    runtime(
        "trade.spike-trigger-placed",
        "Spike rule: {{order}} placed",
        [("order", text(order))],
    )
}

pub fn sized(order: &str, requested: f64, sent: f64) -> RuntimeMessage {
    runtime(
        "trade.spike-trigger-sized",
        "Spike rule: {{order}} placed, sized down from {{requested}} to {{sent}} to fit your risk limit",
        [
            ("order", text(order)),
            ("requested", Param::Number(requested)),
            ("sent", Param::Number(sent)),
        ],
    )
}

pub fn resting(order: &str, rest_s: f64) -> RuntimeMessage {
    runtime(
        "trade.spike-trigger-resting",
        "Spike rule: {{order}} resting for {{rest}} s",
        [("order", text(order)), ("rest", Param::Number(rest_s))],
    )
}

pub fn filled(order: &str) -> RuntimeMessage {
    runtime(
        "trade.spike-trigger-filled",
        "Spike rule: {{order}} filled",
        [("order", text(order))],
    )
}

pub fn partial(order: &str, filled: f64, rest_s: f64) -> RuntimeMessage {
    runtime(
        "trade.spike-trigger-partial",
        "Spike rule: {{order}} filled {{filled}}, the rest was cancelled after {{rest}} s",
        [
            ("order", text(order)),
            ("filled", Param::Number(filled)),
            ("rest", Param::Number(rest_s)),
        ],
    )
}

pub fn market_partial(order: &str, filled: f64, sent: f64) -> RuntimeMessage {
    runtime(
        "trade.spike-trigger-market-partial",
        "Spike rule: {{order}} filled {{filled}} of {{sent}}; the rest did not fill",
        [
            ("order", text(order)),
            ("filled", Param::Number(filled)),
            ("sent", Param::Number(sent)),
        ],
    )
}

pub fn expired(order: &str, rest_s: f64) -> RuntimeMessage {
    runtime(
        "trade.spike-trigger-expired",
        "Spike rule: {{order}} did not fill within {{rest}} s and was cancelled",
        [("order", text(order)), ("rest", Param::Number(rest_s))],
    )
}

pub fn chasing(order: &str) -> RuntimeMessage {
    runtime(
        "trade.spike-trigger-chasing",
        "Spike rule: chasing {{order}}",
        [("order", text(order))],
    )
}

pub fn chase_ended(order: &str, filled: f64, reason: Option<&str>) -> RuntimeMessage {
    runtime(
        "trade.spike-trigger-chase-ended",
        "Spike rule: chase {{order}} ended, filled {{filled}}{{reason}}",
        [
            ("order", text(order)),
            ("filled", Param::Number(filled)),
            ("reason", Param::reason(text(reason.unwrap_or_default()))),
        ],
    )
}

pub fn refused(order: &str, reason: &str) -> RuntimeMessage {
    runtime(
        "trade.spike-trigger-refused",
        "Spike rule: {{order}} was not placed{{reason}}",
        [
            ("order", text(order)),
            ("reason", Param::reason(text(reason))),
        ],
    )
}

pub fn unknown(order: &str) -> RuntimeMessage {
    runtime(
        "trade.spike-trigger-unknown",
        "Spike rule: {{order}} may have been placed. Check your open orders and positions before trying again; this rule sent nothing more.",
        [("order", text(order))],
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

pub fn stopped(sent: usize, total: usize, reason: &str) -> RuntimeMessage {
    runtime(
        "trade.spike-trigger-stopped",
        "Spike rule stopped after {{sent}} of {{total}} actions{{reason}}",
        [
            ("sent", Param::Number(sent as f64)),
            ("total", Param::Number(total as f64)),
            ("reason", Param::reason(text(reason))),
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

pub fn not_fired(symbol: &str, reason: &str) -> RuntimeMessage {
    runtime(
        "trade.spike-trigger-not-fired",
        "{{symbol}} crossed a spike rule, but this device did not act ({{reason}})",
        [("symbol", text(symbol)), ("reason", text(reason))],
    )
}

pub fn record_failed() -> RuntimeMessage {
    runtime(
        "trade.spike-trigger-record-failed",
        "A spike rule crossed, but its firing could not be recorded, so no orders were sent",
        [],
    )
}

pub fn rule_refused(problem: &RuleProblem) -> RuntimeMessage {
    runtime(
        "trade.spike-trigger-rule-refused",
        "A spike rule is not valid and will not run: check its {{field}}",
        [("field", text(problem.field()))],
    )
}
