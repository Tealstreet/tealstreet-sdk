//! TS: enforcedRiskRuntimeMessages.ts, the runtime texts the web host's opening decision and Auto SL
//! maintainer produce. The host resolves them through i18n at delivery; this is its no-i18n path
//! (`riskText`'s fallback): the English default with `{{name}}` replaced by `String(value)`.

use crate::num;
use crate::types::PositionSide;

/// A value interpolated into a runtime text: `String(value)` of a TS string or number.
#[derive(Clone, Debug, PartialEq)]
pub enum Value<'a> {
    Text(&'a str),
    Number(f64),
}

impl Value<'_> {
    fn text(&self) -> String {
        match self {
            Value::Text(text) => (*text).to_owned(),
            Value::Number(number) => num::number_text(*number),
        }
    }
}

/// TS: riskText without an i18n instance. A name with no value reads `undefined`, as `String()` does.
fn risk_text(default_value: &str, values: &[(&str, Value<'_>)]) -> String {
    let mut out = String::with_capacity(default_value.len());
    let mut rest = default_value;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let name_len = after
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
            .count();
        if name_len > 0 && after[name_len..].starts_with("}}") {
            let name = &after[..name_len];
            let value = values
                .iter()
                .find(|(key, _)| *key == name)
                .map_or_else(|| "undefined".to_owned(), |(_, value)| value.text());
            out.push_str(&value);
            rest = &after[name_len + 2..];
        } else {
            out.push_str("{{");
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

pub const AUTO_STOP_LIMIT_CANCEL_KEY: &str = "trade.enforced-risk-auto-stop-limit-cancel";
pub const AUTO_STOP_LIMIT_CANCEL_DEFAULT: &str = "Cancel your stop-limit on {{symbol}} {{side}}; auto stop loss then places a market stop at your max loss.";

/// TS: riskMessages.notSent.
pub fn not_sent(message: &str) -> String {
    risk_text(
        "Not sent. {{message}}",
        &[("message", Value::Text(message))],
    )
}

/// TS: riskMessages.autoMarket.
pub fn auto_market() -> String {
    risk_text("Not sent. Auto stop loss cannot price this market.", &[])
}

/// TS: riskMessages.autoFlat.
pub fn auto_flat() -> String {
    risk_text(
        "Not sent. This order opens no new size, so auto stop loss has no stop to place for it.",
        &[],
    )
}

/// TS: riskMessages.autoNoStopYet.
pub fn auto_no_stop_yet() -> String {
    risk_text(
        "Not sent. Auto stop loss hasn’t placed this trade’s stop yet. Try again in a moment.",
        &[],
    )
}

/// TS: riskMessages.autoCoveringRest.
pub fn auto_covering_rest() -> String {
    risk_text(
        "Not sent. Auto stop loss is still covering the rest of the position. Try again in a moment.",
        &[],
    )
}

/// TS: riskMessages.autoRestingUnsupported.
pub fn auto_resting_unsupported() -> String {
    risk_text(
        "Not sent. Auto stop loss can’t attach its stop to this resting order yet. Send a market order, or turn auto stop loss off to manage this entry’s stop yourself.",
        &[],
    )
}

/// TS: riskMessages.autoUnstoppedEntries.
pub fn auto_unstopped_entries(entries: &str) -> String {
    risk_text(
        "Not sent. Entries without a stop loss yet: {{entries}}. Cancel the ones still resting, or wait: auto stop loss covers each one once it fills.",
        &[("entries", Value::Text(entries))],
    )
}

/// TS: riskMessages.autoData.
pub fn auto_data() -> String {
    risk_text(
        "Not sent. Auto stop loss cannot price the stop until the account and price data are loaded.",
        &[],
    )
}

/// TS: riskMessages.autoPastMaxLoss.
pub fn auto_past_max_loss() -> String {
    risk_text(
        "Not sent. This trade already uses all of its max loss, so no new size fits. Reducing or closing still works.",
        &[],
    )
}

/// TS: riskMessages.autoNoFit.
pub fn auto_no_fit() -> String {
    risk_text(
        "Not sent. No stop loss keeps this trade within its max loss with even the smallest size of this order.",
        &[],
    )
}

/// TS: riskMessages.autoLiquidation.
pub fn auto_liquidation() -> String {
    risk_text(
        "Not sent. With this order added, the max-loss stop would sit past liquidation. Send a smaller order or lower the leverage.",
        &[],
    )
}

/// TS: riskMessages.autoStopLimitCancel.
pub fn auto_stop_limit_cancel(symbol: &str, side: &str) -> String {
    risk_text(
        AUTO_STOP_LIMIT_CANCEL_DEFAULT,
        &[("symbol", Value::Text(symbol)), ("side", Value::Text(side))],
    )
}

/// TS: riskMessages.autoNoStop.
pub fn auto_no_stop() -> String {
    risk_text(
        "Auto stop loss could not find a stop that keeps this trade within its max loss. The current stop is kept.",
        &[],
    )
}

/// TS: riskMessages.autoPastLiquidation.
pub fn auto_past_liquidation() -> String {
    risk_text(
        "Auto stop loss cannot express your max loss: the stop would sit past liquidation. The current stop is kept.",
        &[],
    )
}

/// TS: riskMessages.autoNoStopNone.
pub fn auto_no_stop_none() -> String {
    risk_text(
        "Auto stop loss could not find a stop that keeps this trade within its max loss. This position has no stop loss.",
        &[],
    )
}

/// TS: riskMessages.autoPastLiquidationNone.
pub fn auto_past_liquidation_none() -> String {
    risk_text(
        "Auto stop loss cannot express your max loss: the stop would sit past liquidation. This position has no stop loss.",
        &[],
    )
}

/// TS: riskMessages.autoExcluded.
pub fn auto_excluded() -> String {
    risk_text(
        "Excluded from Auto SL. It was already past its max loss when Auto SL was turned on, so Auto SL won’t manage it or change its orders. New entries on this side follow your max loss.",
        &[],
    )
}

/// TS: riskMessages.positionUnknown.
pub fn position_unknown() -> String {
    risk_text("the position size is unknown", &[])
}

/// TS: riskMessages.autoStopSizeUnknown.
pub fn auto_stop_size_unknown() -> String {
    risk_text("the stop size is unknown", &[])
}

/// TS: riskMessages.autoAttachedMoveUnsupported.
pub fn auto_attached_move_unsupported() -> String {
    risk_text(
        "this venue cannot move an attached stop without cancelling it first",
        &[],
    )
}

/// TS: riskMessages.autoSizeConversion.
pub fn auto_size_conversion() -> String {
    risk_text("the stop size could not be converted", &[])
}

/// TS: riskMessages.sideMessage.
pub fn side_message(symbol: &str, side: &str, message: &str) -> String {
    risk_text(
        "{{symbol}} {{side}}: {{message}}",
        &[
            ("symbol", Value::Text(symbol)),
            ("side", Value::Text(side)),
            ("message", Value::Text(message)),
        ],
    )
}

/// TS: riskMessages.autoNearLiquidation. `risk` is the host's `formatRiskAmount` text.
pub fn auto_near_liquidation(symbol: &str, side: &str, risk: &str) -> String {
    risk_text(
        "{{symbol}} {{side}}: the auto stop sits just before liquidation, so it risks {{risk}}, which is less than your max loss.",
        &[
            ("symbol", Value::Text(symbol)),
            ("side", Value::Text(side)),
            ("risk", Value::Text(risk)),
        ],
    )
}

/// TS: riskMessages.autoCancelFailed. `reason` is ` (<message>)` or empty.
pub fn auto_cancel_failed(symbol: &str, side: &str, price: f64, reason: &str) -> String {
    risk_text(
        "{{symbol}} {{side}}: auto stop loss placed the new stop at {{price}} but could not cancel the old one{{reason}}. Both stops rest for now, both reduce-only; it retries the cancel on the next update.",
        &[
            ("symbol", Value::Text(symbol)),
            ("side", Value::Text(side)),
            ("price", Value::Number(price)),
            ("reason", Value::Text(reason)),
        ],
    )
}

/// TS: riskMessages.autoMoveFailed. `reason` is ` (<message>)` or empty.
pub fn auto_move_failed(symbol: &str, side: &str, price: f64, reason: &str) -> String {
    risk_text(
        "{{symbol}} {{side}}: auto stop loss could not move the stop to {{price}}{{reason}}. The current stop is kept; it retries on the next update.",
        &[
            ("symbol", Value::Text(symbol)),
            ("side", Value::Text(side)),
            ("price", Value::Number(price)),
            ("reason", Value::Text(reason)),
        ],
    )
}

/// TS: riskMessages.autoTraderFullStopPast.
pub fn auto_trader_full_stop_past(price: f64) -> String {
    risk_text(
        "your own Full stop sits past your max loss. This venue keeps one Full stop per position, so auto stop loss cannot add its own beside it. Move your stop to {{price}} or nearer, or cancel it.",
        &[("price", Value::Number(price))],
    )
}

/// TS: riskMessages.autoTightenKept.
pub fn auto_tighten_kept(symbol: &str, side: &str, price: f64) -> String {
    risk_text(
        "{{symbol}} {{side}}: auto stop loss could not tighten the stop to {{price}}. The current stop is kept.",
        &[
            ("symbol", Value::Text(symbol)),
            ("side", Value::Text(side)),
            ("price", Value::Number(price)),
        ],
    )
}

/// TS: riskMessages.autoMoving.
pub fn auto_moving() -> String {
    risk_text(
        "Not sent. Auto stop loss is still moving the stop on this side. Try again in a moment.",
        &[],
    )
}

/// TS: riskMessages.autoTightenFailed. `reason` is ` (<venue reason>)` or empty.
pub fn auto_tighten_failed(reason: &str) -> String {
    risk_text(
        "Not sent. Auto stop loss could not tighten the stop for this order first{{reason}}. The stop is unchanged.",
        &[("reason", Value::Text(reason))],
    )
}

/// TS: riskMessages.autoAwaitingConfirmation.
pub fn auto_awaiting_confirmation() -> String {
    risk_text(
        "Not sent. Auto stop loss moved the stop for this order, but the exchange has not shown it yet. Try again in a moment.",
        &[],
    )
}

/// TS: riskMessages.sideLong / sideShort through riskSide.
pub fn risk_side(side: PositionSide) -> &'static str {
    match side {
        PositionSide::Long => "long",
        PositionSide::Short => "short",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // TS: riskText's fallback (`{{name}}` -> String(value)), as every runtime message test reads it.
    #[test]
    fn interpolates_like_the_fallback() {
        assert_eq!(
            side_message("BTCUSDT", "long", "x"),
            "BTCUSDT long: x".to_owned()
        );
        assert_eq!(
            auto_move_failed("BTCUSDT", "short", 0.1, ""),
            "BTCUSDT short: auto stop loss could not move the stop to 0.1. The current stop is kept; it retries on the next update."
        );
        assert_eq!(risk_text("{{missing}}", &[]), "undefined");
        assert_eq!(risk_text("a {{ b", &[]), "a {{ b");
    }
}
