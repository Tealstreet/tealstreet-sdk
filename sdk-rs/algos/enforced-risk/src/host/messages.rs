//! TS: enforcedRiskRuntimeMessages.ts, the runtime texts the web host's opening decision and Auto SL
//! maintainer produce. Each carries its i18n key and params so a host translates it as `riskText`
//! does; `text` is the no-i18n fallback (the English default, `{{name}}` replaced by `String(value)`).

use std::collections::BTreeMap;

use safe_cex_num::js_number_string;
use serde::Serialize;

use crate::native_size_text::native_size_text;
use crate::types::{Market, PositionSide};

/// A runtime message: TS `riskText(key, defaultValue, values)`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RuntimeMessage {
    /// The exact `trade.enforced-risk-...` key TS passes to `i18n.t`.
    pub key: &'static str,
    /// The TS interpolation values, by their TS names.
    pub params: BTreeMap<&'static str, Param>,
    /// The English default with every param interpolated.
    pub text: String,
}

/// A value interpolated into a runtime message.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(untagged)]
pub enum Param {
    /// A TS string: a symbol, a venue's error text, a host-formatted amount.
    Text(String),
    /// A TS number, interpolated as `String(value)`.
    Number(f64),
    /// Another runtime message, translated first (a side label, a nested refusal).
    Message(Box<RuntimeMessage>),
    /// TS ``` (${message})```: a failure's reason after the sentence it explains.
    Parenthesized { parenthesized: Box<Param> },
}

impl Param {
    /// `String(value)` of the value, as the English fallback interpolates it.
    pub fn text(&self) -> String {
        match self {
            Param::Text(text) => text.clone(),
            Param::Number(number) => js_number_string(*number),
            Param::Message(message) => message.text.clone(),
            Param::Parenthesized { parenthesized } => format!(" ({})", parenthesized.text()),
        }
    }

    /// TS inBrackets: ` (reason)`, a venue's text without its final full stop, or nothing. The web also cleans that
    /// text for a toast; hosts of this crate scrub their own.
    pub fn reason(inner: Param) -> Param {
        let inner = match inner {
            Param::Text(text) => {
                let text = text.trim().trim_end_matches(['.', '。', '．', '｡']);
                Param::Text(text.to_owned())
            }
            other => other,
        };
        if inner.text().is_empty() {
            Param::Text(String::new())
        } else {
            Param::Parenthesized {
                parenthesized: Box::new(inner),
            }
        }
    }
}

impl From<RuntimeMessage> for Param {
    fn from(message: RuntimeMessage) -> Self {
        Param::Message(Box::new(message))
    }
}

impl std::fmt::Display for RuntimeMessage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

/// TS riskText without an i18n instance. A name with no value reads `undefined`, as `String()` does.
fn risk_text(default_value: &str, values: &BTreeMap<&'static str, Param>) -> String {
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
            let value = values
                .get(&after[..name_len])
                .map_or_else(|| "undefined".to_owned(), Param::text);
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

pub(crate) fn runtime<const N: usize>(
    key: &'static str,
    default_value: &str,
    params: [(&'static str, Param); N],
) -> RuntimeMessage {
    let params: BTreeMap<&'static str, Param> = params.into_iter().collect();
    RuntimeMessage {
        key,
        text: risk_text(default_value, &params),
        params,
    }
}

pub fn auto_stop_distance_cap(percent: f64) -> RuntimeMessage {
    runtime(
        AUTO_STOP_DISTANCE_CAP.0,
        AUTO_STOP_DISTANCE_CAP.1,
        [("percent", Param::Number(percent))],
    )
}

const AUTO_STOP_DISTANCE_CAP: (&str, &str) = (
    "trade.enforced-risk-auto-stop-distance-cap",
    "Size capped: the stop would be closer than {{percent}}% from price.",
);

fn text(value: &str) -> Param {
    Param::Text(value.to_owned())
}

pub const AUTO_STOP_LIMIT_CANCEL_KEY: &str = "trade.enforced-risk-auto-stop-limit-cancel";
pub const AUTO_STOP_LIMIT_CANCEL_DEFAULT: &str = "Cancel your stop-limit on {{symbol}} {{side}}; auto stop loss then places a market stop at your max loss.";

/// Every message the crate can emit, as `(key, English default)`. The English is the web's
/// `riskText` default; `en/trade.json` holds it only for keys the SDK wrote (the Auto SL distance
/// copy, TEAL-737 and TEAL-844, and the TEAL-736 bounds). Other locales translate these keys.
pub const RUNTIME_MESSAGES: [(&str, &str); 57] = [
    AUTO_STOP_DISTANCE_CAP,
    (NOT_SENT.0, NOT_SENT.1),
    (AUTO_MARKET.0, AUTO_MARKET.1),
    (AUTO_FLAT.0, AUTO_FLAT.1),
    (AUTO_NO_STOP_YET.0, AUTO_NO_STOP_YET.1),
    (AUTO_COVERING_REST.0, AUTO_COVERING_REST.1),
    (AUTO_RESTING_UNSUPPORTED.0, AUTO_RESTING_UNSUPPORTED.1),
    (AUTO_UNSTOPPED_ENTRIES.0, AUTO_UNSTOPPED_ENTRIES.1),
    (AUTO_DATA.0, AUTO_DATA.1),
    (AUTO_PAST_MAX_LOSS.0, AUTO_PAST_MAX_LOSS.1),
    (
        AUTO_PAST_MAX_LOSS_NO_POSITION.0,
        AUTO_PAST_MAX_LOSS_NO_POSITION.1,
    ),
    (AUTO_NO_FIT.0, AUTO_NO_FIT.1),
    (
        AUTO_PAST_MAX_LOSS_PAST_ENTRY.0,
        AUTO_PAST_MAX_LOSS_PAST_ENTRY.1,
    ),
    (
        AUTO_PAST_MAX_LOSS_PAST_ENTRY_NO_POSITION.0,
        AUTO_PAST_MAX_LOSS_PAST_ENTRY_NO_POSITION.1,
    ),
    (AUTO_NO_FIT_AT_MARKET.0, AUTO_NO_FIT_AT_MARKET.1),
    (AUTO_NO_FIT_PAST_ENTRY.0, AUTO_NO_FIT_PAST_ENTRY.1),
    (AUTO_NO_FIT_DISTANCE.0, AUTO_NO_FIT_DISTANCE.1),
    (AUTO_LIQUIDATION.0, AUTO_LIQUIDATION.1),
    (AUTO_STOP_LIMIT_CANCEL_KEY, AUTO_STOP_LIMIT_CANCEL_DEFAULT),
    (AUTO_NO_STOP.0, AUTO_NO_STOP.1),
    (AUTO_PAST_LIQUIDATION.0, AUTO_PAST_LIQUIDATION.1),
    (AUTO_NO_STOP_NONE.0, AUTO_NO_STOP_NONE.1),
    (AUTO_PAST_LIQUIDATION_NONE.0, AUTO_PAST_LIQUIDATION_NONE.1),
    (AUTO_EXCLUDED.0, AUTO_EXCLUDED.1),
    (POSITION_UNKNOWN.0, POSITION_UNKNOWN.1),
    (AUTO_STOP_SIZE_UNKNOWN.0, AUTO_STOP_SIZE_UNKNOWN.1),
    (
        AUTO_ATTACHED_MOVE_UNSUPPORTED.0,
        AUTO_ATTACHED_MOVE_UNSUPPORTED.1,
    ),
    (AUTO_SIZE_CONVERSION.0, AUTO_SIZE_CONVERSION.1),
    (SIDE_MESSAGE.0, SIDE_MESSAGE.1),
    (AUTO_NEAR_LIQUIDATION.0, AUTO_NEAR_LIQUIDATION.1),
    (AUTO_CANCEL_FAILED.0, AUTO_CANCEL_FAILED.1),
    (AUTO_EXTRA_STOPS_KEPT.0, AUTO_EXTRA_STOPS_KEPT.1),
    (AUTO_PLACE_UNCONFIRMED.0, AUTO_PLACE_UNCONFIRMED.1),
    (AUTO_MOVE_FAILED.0, AUTO_MOVE_FAILED.1),
    (AUTO_PLACE_REFUSED.0, AUTO_PLACE_REFUSED.1),
    (AUTO_MOVE_UNANSWERED.0, AUTO_MOVE_UNANSWERED.1),
    (AUTO_PART_UNCOVERED.0, AUTO_PART_UNCOVERED.1),
    (AUTO_STOP_TOO_LARGE.0, AUTO_STOP_TOO_LARGE.1),
    (AUTO_LEFTOVER_STOP.0, AUTO_LEFTOVER_STOP.1),
    (AUTO_LEFTOVER_STOP_MANUAL.0, AUTO_LEFTOVER_STOP_MANUAL.1),
    (AUTO_LEFTOVER_STOPS.0, AUTO_LEFTOVER_STOPS.1),
    (AUTO_LEFTOVER_STOPS_MANUAL.0, AUTO_LEFTOVER_STOPS_MANUAL.1),
    (AUTO_UNNEEDED_STOP.0, AUTO_UNNEEDED_STOP.1),
    (AUTO_STOP_PAST.0, AUTO_STOP_PAST.1),
    (AUTO_TRADER_FULL_STOP_PAST.0, AUTO_TRADER_FULL_STOP_PAST.1),
    (
        AUTO_TRADER_FULL_STOP_OPENING.0,
        AUTO_TRADER_FULL_STOP_OPENING.1,
    ),
    (
        AUTO_BRACKET_RESTS_UNDER_FULL_STOP.0,
        AUTO_BRACKET_RESTS_UNDER_FULL_STOP.1,
    ),
    (AUTO_TIGHTEN_KEPT.0, AUTO_TIGHTEN_KEPT.1),
    (AUTO_MOVING.0, AUTO_MOVING.1),
    (AUTO_TIGHTEN_FAILED.0, AUTO_TIGHTEN_FAILED.1),
    (AUTO_MOVE_STUCK.0, AUTO_MOVE_STUCK.1),
    (AUTO_RESTING_STOP.0, AUTO_RESTING_STOP.1),
    (AUTO_AWAITING_CONFIRMATION.0, AUTO_AWAITING_CONFIRMATION.1),
    (AUTO_SETTINGS_SYNCING.0, AUTO_SETTINGS_SYNCING.1),
    (AUTO_SETTINGS_UNCONFIRMED.0, AUTO_SETTINGS_UNCONFIRMED.1),
    (SIDE_LONG.0, SIDE_LONG.1),
    (SIDE_SHORT.0, SIDE_SHORT.1),
];

type Entry = (&'static str, &'static str);

const NOT_SENT: Entry = (
    "trade.enforced-risk-runtime-not-sent",
    "Not sent. {{message}}",
);
const AUTO_MARKET: Entry = (
    "trade.enforced-risk-runtime-auto-market",
    "Not sent. Auto stop loss cannot price this market.",
);
const AUTO_FLAT: Entry = (
    "trade.enforced-risk-runtime-auto-flat",
    "Not sent. This order opens no new size, so auto stop loss has no stop to place for it.",
);
const AUTO_NO_STOP_YET: Entry = (
    "trade.enforced-risk-runtime-auto-no-stop-yet",
    "Not sent. Auto stop loss hasn’t placed this trade’s stop yet. Try again once it’s placed.",
);
const AUTO_COVERING_REST: Entry = (
    "trade.enforced-risk-runtime-auto-covering-rest",
    "Not sent. Auto stop loss is still covering the rest of the position. Try again once it’s covered.",
);
const AUTO_RESTING_UNSUPPORTED: Entry = (
    "trade.enforced-risk-runtime-auto-resting-unsupported",
    "Not sent. Auto stop loss can’t attach its stop to this resting order yet. Send a market order, or turn auto stop loss off to manage this entry’s stop yourself.",
);
const AUTO_UNSTOPPED_ENTRIES: Entry = (
    "trade.enforced-risk-runtime-auto-unstopped-entries",
    "Not sent. Entries without a stop loss yet: {{entries}}. Cancel the ones still resting, or wait: auto stop loss covers each one once it fills.",
);
const AUTO_DATA: Entry = (
    "trade.enforced-risk-runtime-auto-data",
    "Not sent. Auto stop loss cannot price the stop until the account and price data are loaded.",
);
const AUTO_PAST_MAX_LOSS: Entry = (
    "trade.enforced-risk-runtime-auto-past-max-loss",
    "Not sent. This trade already uses all of its max loss, so no new size fits. Reducing or closing still works.",
);
const AUTO_PAST_MAX_LOSS_NO_POSITION: Entry = (
    "trade.enforced-risk-runtime-auto-past-max-loss-no-position",
    "Not sent. This trade already uses all of its max loss, so no new size fits.",
);
const AUTO_NO_FIT: Entry = (
    "trade.enforced-risk-runtime-auto-no-fit",
    "Not sent. No stop loss keeps this trade within its max loss with even the smallest size of this order.",
);
const AUTO_PAST_MAX_LOSS_PAST_ENTRY: Entry = (
    "trade.enforced-risk-runtime-auto-past-max-loss-entry",
    "Not sent. This trade already uses all of its max loss: the stop can’t sit nearer than the resting entry at {{price}}. Cancelling or reducing that entry makes room, and reducing or closing still works.",
);
const AUTO_PAST_MAX_LOSS_PAST_ENTRY_NO_POSITION: Entry = (
    "trade.enforced-risk-runtime-auto-past-max-loss-entry-no-position",
    "Not sent. This trade already uses all of its max loss: the stop can’t sit nearer than the resting entry at {{price}}. Cancelling or reducing that entry makes room.",
);
const AUTO_NO_FIT_AT_MARKET: Entry = (
    "trade.enforced-risk-runtime-auto-no-fit-market",
    "Not sent. To keep this trade within its max loss with even the smallest size of this order, the stop would have to cross the market at {{price}}.",
);
const AUTO_NO_FIT_PAST_ENTRY: Entry = (
    "trade.enforced-risk-runtime-auto-no-fit-entry",
    "Not sent. The stop can’t sit nearer than the entry at {{price}}, and even there the smallest size of this order takes this trade past its max loss. Cancelling that entry or moving it nearer the market makes room.",
);
const AUTO_NO_FIT_DISTANCE: Entry = (
    "trade.enforced-risk-runtime-auto-no-fit-distance",
    "Not sent. Even the smallest size of this order would put the stop closer than {{percent}}% from price.",
);
const AUTO_LIQUIDATION: Entry = (
    "trade.enforced-risk-runtime-auto-liquidation",
    "Not sent. With this order added, the max-loss stop would sit past liquidation. Send a smaller order or lower the leverage.",
);
const AUTO_NO_STOP: Entry = (
    "trade.enforced-risk-runtime-auto-no-stop",
    "Auto stop loss could not find a stop that keeps this trade within its max loss. The current stop is kept.",
);
const AUTO_PAST_LIQUIDATION: Entry = (
    "trade.enforced-risk-runtime-auto-past-liquidation",
    "Auto stop loss cannot express your max loss: the stop would sit past liquidation. The current stop is kept.",
);
const AUTO_NO_STOP_NONE: Entry = (
    "trade.enforced-risk-runtime-auto-no-stop-none",
    "Auto stop loss could not find a stop that keeps this trade within its max loss. This position has no stop loss.",
);
const AUTO_PAST_LIQUIDATION_NONE: Entry = (
    "trade.enforced-risk-runtime-auto-past-liquidation-none",
    "Auto stop loss cannot express your max loss: the stop would sit past liquidation. This position has no stop loss.",
);
const AUTO_EXCLUDED: Entry = (
    "trade.enforced-risk-runtime-auto-excluded",
    "Excluded from Auto SL. It was already past its max loss when Auto SL was turned on, so Auto SL won’t manage it or change its orders. New entries on this side follow your max loss.",
);
const POSITION_UNKNOWN: Entry = (
    "trade.enforced-risk-runtime-position-unknown",
    "the position size is unknown",
);
const AUTO_STOP_SIZE_UNKNOWN: Entry = (
    "trade.enforced-risk-runtime-auto-stop-size-unknown",
    "the stop size is unknown",
);
const AUTO_ATTACHED_MOVE_UNSUPPORTED: Entry = (
    "trade.enforced-risk-runtime-auto-attached-move-unsupported",
    "this venue cannot move an attached stop without cancelling it first",
);
const AUTO_SIZE_CONVERSION: Entry = (
    "trade.enforced-risk-runtime-auto-size-conversion",
    "the stop size could not be converted",
);
const SIDE_MESSAGE: Entry = (
    "trade.enforced-risk-runtime-side-message",
    "{{symbol}} {{side}}: {{message}}",
);
const AUTO_NEAR_LIQUIDATION: Entry = (
    "trade.enforced-risk-runtime-auto-near-liquidation-info",
    "{{symbol}} {{side}}: the auto stop sits just before liquidation, so it risks {{risk}}, which is less than your max loss.",
);
const AUTO_CANCEL_FAILED: Entry = (
    "trade.enforced-risk-runtime-auto-cancel-failed",
    "{{symbol}} {{side}}: auto stop loss placed the new stop at {{price}} but could not cancel the old one{{reason}}. Both stops rest for now, both reduce-only; it retries the cancel on the next update.",
);
const AUTO_EXTRA_STOPS_KEPT: Entry = (
    "trade.enforced-risk-runtime-auto-extra-stops-kept",
    "{{symbol}} {{side}}: auto stop loss could not cancel its extra stops{{reason}}. Some may still be open, all reduce-only; it retries the cancel on the next update.",
);
const AUTO_PLACE_UNCONFIRMED: Entry = (
    "trade.enforced-risk-runtime-auto-place-unconfirmed",
    "auto stop loss could not confirm a new stop at {{price}}{{reason}}.",
);
const AUTO_MOVE_FAILED: Entry = (
    "trade.enforced-risk-runtime-auto-move-failed",
    "{{symbol}} {{side}}: auto stop loss could not move the stop to {{price}}{{reason}}. The current stop is kept; it retries on the next update.",
);
const AUTO_PLACE_REFUSED: Entry = (
    "trade.enforced-risk-runtime-auto-place-refused",
    "{{symbol}} {{side}}: auto stop loss could not place a new stop at {{price}}{{reason}}. The existing stop is still listed; it retries on the next update.",
);
const AUTO_PART_UNCOVERED: Entry = (
    "trade.enforced-risk-runtime-auto-part-uncovered",
    "{{symbol}} {{side}}: {{uncovered}} of {{size}} has no stop loss{{reason}}. Auto stop loss keeps trying.",
);
const AUTO_STOP_TOO_LARGE: Entry = (
    "trade.enforced-risk-runtime-auto-stop-too-large",
    "{{symbol}} {{side}}: stop orders cover more than the position{{reason}} and could open an opposite position. Auto stop loss keeps trying to reduce them.",
);
const AUTO_LEFTOVER_STOP: Entry = (
    "trade.enforced-risk-runtime-auto-leftover-stop",
    "{{symbol}} {{side}}: the position is closed, but its stop at {{price}} is still open{{reason}} and could open a new position. Auto stop loss keeps trying to cancel it.",
);
const AUTO_UNNEEDED_STOP: Entry = (
    "trade.enforced-risk-runtime-auto-unneeded-stop",
    "{{symbol}} {{side}}: the auto stop loss order at {{price}} is no longer needed but is still open{{reason}}. Auto stop loss keeps trying to cancel it.",
);
const AUTO_LEFTOVER_STOP_MANUAL: Entry = (
    "trade.enforced-risk-runtime-auto-leftover-stop-manual",
    "{{symbol}} {{side}}: there is no open position, but an auto stop loss order at {{price}} is still open and could open a new position. Cancel that order yourself.",
);
const AUTO_LEFTOVER_STOPS: Entry = (
    "trade.enforced-risk-runtime-auto-leftover-stops",
    "{{symbol}} {{side}}: the position is closed, but {{stops}} of its stops are still open{{reason}} and could open a new position. Auto stop loss keeps trying to cancel them.",
);
const AUTO_LEFTOVER_STOPS_MANUAL: Entry = (
    "trade.enforced-risk-runtime-auto-leftover-stops-manual",
    "{{symbol}} {{side}}: there is no open position, but {{stops}} auto stop loss orders are still open and could open a new position. Cancel them yourself.",
);
const AUTO_MOVE_UNANSWERED: Entry = (
    "trade.enforced-risk-runtime-auto-move-unanswered",
    "the exchange did not answer in time",
);
const AUTO_STOP_PAST: Entry = (
    "trade.enforced-risk-runtime-auto-stop-past",
    "{{symbol}} {{side}}: the stop is past your max loss and has not moved to {{price}}.",
);
const AUTO_TRADER_FULL_STOP_PAST: Entry = (
    "trade.enforced-risk-runtime-auto-trader-full-stop-past",
    "your own Full stop sits past your max loss. This venue keeps one Full stop per position, so auto stop loss cannot add its own beside it. Move your stop to {{price}} or nearer.",
);
const AUTO_TRADER_FULL_STOP_OPENING: Entry = (
    "trade.enforced-risk-runtime-auto-trader-full-stop-opening",
    "Not sent. Your own Full stop on this side sits past your max loss, and this venue keeps one Full stop per position, so auto stop loss cannot stop this order. Move your stop to {{price}} or nearer, or cancel it, then send the order again.",
);
const AUTO_BRACKET_RESTS_UNDER_FULL_STOP: Entry = (
    "trade.enforced-risk-runtime-auto-bracket-rests-under-full-stop",
    "Not sent. A resting order on this side carries auto stop loss’s stop, and HyroTrader makes that stop the position’s Full stop when the order fills, replacing yours. Cancel that order first, then send your stop again.",
);
const AUTO_TIGHTEN_KEPT: Entry = (
    "trade.enforced-risk-runtime-auto-tighten-kept",
    "{{symbol}} {{side}}: auto stop loss could not tighten the stop to {{price}}. The current stop is kept.",
);
const AUTO_MOVING: Entry = (
    "trade.enforced-risk-runtime-auto-moving",
    "Not sent. Auto stop loss is still moving the stop on this side. Try again in a moment.",
);
const AUTO_TIGHTEN_FAILED: Entry = (
    "trade.enforced-risk-runtime-auto-tighten-failed",
    "Not sent. Auto stop loss could not tighten the stop for this order first{{reason}}. The stop is unchanged.",
);
const AUTO_MOVE_STUCK: Entry = (
    "trade.enforced-risk-runtime-auto-move-stuck",
    "Not sent. Your stop couldn’t be moved, so this add would risk more than your max loss.",
);
/// The ticket check's `enforced-risk-precheck-auto-resting-stop`, as the send says it (TEAL-1004).
const AUTO_RESTING_STOP: Entry = (
    "trade.enforced-risk-runtime-auto-resting-stop",
    "Not sent. Auto SL can’t move the stop on a resting entry here. Cancel your resting entries, or add after they fill.",
);
const AUTO_AWAITING_CONFIRMATION: Entry = (
    "trade.enforced-risk-runtime-auto-awaiting-confirmation",
    "Not sent. Auto stop loss moved the stop for this order, but the exchange has not shown it yet. Try again in a moment.",
);
const AUTO_SETTINGS_SYNCING: Entry = (
    "trade.enforced-risk-runtime-auto-settings-syncing",
    "Not sent. Your risk settings changed on another device and have not reached this one yet. Try again in a moment.",
);
const AUTO_SETTINGS_UNCONFIRMED: Entry = (
    "trade.enforced-risk-runtime-auto-settings-unconfirmed",
    "Not sent. This device could not confirm that your risk settings are up to date. Try again in a moment.",
);
const SIDE_LONG: Entry = ("trade.enforced-risk-runtime-side-long", "long");
const SIDE_SHORT: Entry = ("trade.enforced-risk-runtime-side-short", "short");

fn entry(entry: Entry) -> RuntimeMessage {
    runtime(entry.0, entry.1, [])
}

/// TS: riskMessages.notSent.
pub fn not_sent(message: RuntimeMessage) -> RuntimeMessage {
    runtime(NOT_SENT.0, NOT_SENT.1, [("message", message.into())])
}

/// TS: riskMessages.autoMarket.
pub fn auto_market() -> RuntimeMessage {
    entry(AUTO_MARKET)
}

/// TS: riskMessages.autoFlat.
pub fn auto_flat() -> RuntimeMessage {
    entry(AUTO_FLAT)
}

/// TS: riskMessages.autoNoStopYet.
pub fn auto_no_stop_yet() -> RuntimeMessage {
    entry(AUTO_NO_STOP_YET)
}

/// TS: riskMessages.autoCoveringRest.
pub fn auto_covering_rest() -> RuntimeMessage {
    entry(AUTO_COVERING_REST)
}

/// TS: riskMessages.autoRestingUnsupported.
pub fn auto_resting_unsupported() -> RuntimeMessage {
    entry(AUTO_RESTING_UNSUPPORTED)
}

/// TS: riskMessages.autoUnstoppedEntries.
pub fn auto_unstopped_entries(entries: &str) -> RuntimeMessage {
    runtime(
        AUTO_UNSTOPPED_ENTRIES.0,
        AUTO_UNSTOPPED_ENTRIES.1,
        [("entries", text(entries))],
    )
}

/// TS: riskMessages.autoData.
pub fn auto_data() -> RuntimeMessage {
    entry(AUTO_DATA)
}

/// TS: riskMessages.autoPastMaxLoss.
pub fn auto_past_max_loss() -> RuntimeMessage {
    entry(AUTO_PAST_MAX_LOSS)
}

/// TS: riskMessages.autoPastMaxLossNoPosition. No position on the side, so nothing can be reduced (TEAL-626).
pub fn auto_past_max_loss_no_position() -> RuntimeMessage {
    entry(AUTO_PAST_MAX_LOSS_NO_POSITION)
}

/// TS: riskMessages.autoNoFit.
pub fn auto_no_fit() -> RuntimeMessage {
    entry(AUTO_NO_FIT)
}

/// TS: riskMessages.autoPastMaxLossPastEntry.
pub fn auto_past_max_loss_past_entry(price: f64) -> RuntimeMessage {
    runtime(
        AUTO_PAST_MAX_LOSS_PAST_ENTRY.0,
        AUTO_PAST_MAX_LOSS_PAST_ENTRY.1,
        [("price", Param::Number(price))],
    )
}

/// TS: riskMessages.autoPastMaxLossPastEntryNoPosition.
pub fn auto_past_max_loss_past_entry_no_position(price: f64) -> RuntimeMessage {
    runtime(
        AUTO_PAST_MAX_LOSS_PAST_ENTRY_NO_POSITION.0,
        AUTO_PAST_MAX_LOSS_PAST_ENTRY_NO_POSITION.1,
        [("price", Param::Number(price))],
    )
}

/// TS: riskMessages.autoNoFitAtMarket.
pub fn auto_no_fit_at_market(price: f64) -> RuntimeMessage {
    runtime(
        AUTO_NO_FIT_AT_MARKET.0,
        AUTO_NO_FIT_AT_MARKET.1,
        [("price", Param::Number(price))],
    )
}

/// TS: riskMessages.autoNoFitPastEntry.
pub fn auto_no_fit_past_entry(price: f64) -> RuntimeMessage {
    runtime(
        AUTO_NO_FIT_PAST_ENTRY.0,
        AUTO_NO_FIT_PAST_ENTRY.1,
        [("price", Param::Number(price))],
    )
}

/// A `noFit` the minimum stop distance alone caused (TEAL-844), worded as `auto_stop_distance_cap`.
pub fn auto_no_fit_distance(percent: f64) -> RuntimeMessage {
    runtime(
        AUTO_NO_FIT_DISTANCE.0,
        AUTO_NO_FIT_DISTANCE.1,
        [("percent", Param::Number(percent))],
    )
}

/// TS: riskMessages.autoLiquidation.
pub fn auto_liquidation() -> RuntimeMessage {
    entry(AUTO_LIQUIDATION)
}

/// TS: riskMessages.autoStopLimitCancel.
pub fn auto_stop_limit_cancel(symbol: &str, side: PositionSide) -> RuntimeMessage {
    runtime(
        AUTO_STOP_LIMIT_CANCEL_KEY,
        AUTO_STOP_LIMIT_CANCEL_DEFAULT,
        [("symbol", text(symbol)), ("side", risk_side(side).into())],
    )
}

/// TS: riskMessages.autoNoStop.
pub fn auto_no_stop() -> RuntimeMessage {
    entry(AUTO_NO_STOP)
}

/// TS: riskMessages.autoPastLiquidation.
pub fn auto_past_liquidation() -> RuntimeMessage {
    entry(AUTO_PAST_LIQUIDATION)
}

/// TS: riskMessages.autoNoStopNone.
pub fn auto_no_stop_none() -> RuntimeMessage {
    entry(AUTO_NO_STOP_NONE)
}

/// TS: riskMessages.autoPastLiquidationNone.
pub fn auto_past_liquidation_none() -> RuntimeMessage {
    entry(AUTO_PAST_LIQUIDATION_NONE)
}

/// TS: riskMessages.autoExcluded.
pub fn auto_excluded() -> RuntimeMessage {
    entry(AUTO_EXCLUDED)
}

/// TS: riskMessages.positionUnknown.
pub fn position_unknown() -> RuntimeMessage {
    entry(POSITION_UNKNOWN)
}

/// TS: riskMessages.autoStopSizeUnknown.
pub fn auto_stop_size_unknown() -> RuntimeMessage {
    entry(AUTO_STOP_SIZE_UNKNOWN)
}

/// TS: riskMessages.autoAttachedMoveUnsupported.
pub fn auto_attached_move_unsupported() -> RuntimeMessage {
    entry(AUTO_ATTACHED_MOVE_UNSUPPORTED)
}

/// TS: riskMessages.autoSizeConversion.
pub fn auto_size_conversion() -> RuntimeMessage {
    entry(AUTO_SIZE_CONVERSION)
}

/// TS: riskMessages.sideMessage.
pub fn side_message(symbol: &str, side: PositionSide, message: RuntimeMessage) -> RuntimeMessage {
    runtime(
        SIDE_MESSAGE.0,
        SIDE_MESSAGE.1,
        [
            ("symbol", text(symbol)),
            ("side", risk_side(side).into()),
            ("message", message.into()),
        ],
    )
}

/// TS: riskMessages.autoNearLiquidation. `risk` is the host's `formatRiskAmount` text.
pub fn auto_near_liquidation(symbol: &str, side: PositionSide, risk: &str) -> RuntimeMessage {
    runtime(
        AUTO_NEAR_LIQUIDATION.0,
        AUTO_NEAR_LIQUIDATION.1,
        [
            ("symbol", text(symbol)),
            ("side", risk_side(side).into()),
            ("risk", text(risk)),
        ],
    )
}

/// TS: riskMessages.autoCancelFailed. `reason` is [`Param::reason`] of the failure.
pub fn auto_cancel_failed(
    symbol: &str,
    side: PositionSide,
    price: f64,
    reason: Param,
) -> RuntimeMessage {
    runtime(
        AUTO_CANCEL_FAILED.0,
        AUTO_CANCEL_FAILED.1,
        [
            ("symbol", text(symbol)),
            ("side", risk_side(side).into()),
            ("price", Param::Number(price)),
            ("reason", reason),
        ],
    )
}

/// TS: riskMessages.autoExtraStopsKept. Extras beside the one stop kept were not cancelled (TEAL-626).
pub fn auto_extra_stops_kept(symbol: &str, side: PositionSide, reason: Param) -> RuntimeMessage {
    runtime(
        AUTO_EXTRA_STOPS_KEPT.0,
        AUTO_EXTRA_STOPS_KEPT.1,
        [
            ("symbol", text(symbol)),
            ("side", risk_side(side).into()),
            ("reason", reason),
        ],
    )
}

/// TS: riskMessages.autoPlaceUnconfirmed. A stop of unknown outcome where none is listed; goes in [`side_message`].
pub fn auto_place_unconfirmed(price: f64, reason: Param) -> RuntimeMessage {
    runtime(
        AUTO_PLACE_UNCONFIRMED.0,
        AUTO_PLACE_UNCONFIRMED.1,
        [("price", Param::Number(price)), ("reason", reason)],
    )
}

/// TS: riskMessages.autoPlaceRefused. `reason` is [`Param::reason`] of the failure.
pub fn auto_place_refused(
    symbol: &str,
    side: PositionSide,
    price: f64,
    reason: Param,
) -> RuntimeMessage {
    runtime(
        AUTO_PLACE_REFUSED.0,
        AUTO_PLACE_REFUSED.1,
        [
            ("symbol", text(symbol)),
            ("side", risk_side(side).into()),
            ("price", Param::Number(price)),
            ("reason", reason),
        ],
    )
}

/// TS: riskMessages.autoMoveFailed. `reason` is [`Param::reason`] of the failure.
pub fn auto_move_failed(
    symbol: &str,
    side: PositionSide,
    price: f64,
    reason: Param,
) -> RuntimeMessage {
    runtime(
        AUTO_MOVE_FAILED.0,
        AUTO_MOVE_FAILED.1,
        [
            ("symbol", text(symbol)),
            ("side", risk_side(side).into()),
            ("price", Param::Number(price)),
            ("reason", reason),
        ],
    )
}

/// TS: riskMessages.autoPartUncovered.
pub fn auto_part_uncovered(
    symbol: &str,
    side: PositionSide,
    uncovered: f64,
    size: f64,
    market: &Market,
    reason: Param,
) -> RuntimeMessage {
    runtime(
        AUTO_PART_UNCOVERED.0,
        AUTO_PART_UNCOVERED.1,
        [
            ("symbol", text(symbol)),
            ("side", risk_side(side).into()),
            (
                "uncovered",
                Param::Text(native_size_text(uncovered, market)),
            ),
            ("size", Param::Text(native_size_text(size, market))),
            ("reason", reason),
        ],
    )
}

/// TS: riskMessages.autoStopTooLarge.
pub fn auto_stop_too_large(symbol: &str, side: PositionSide, reason: Param) -> RuntimeMessage {
    runtime(
        AUTO_STOP_TOO_LARGE.0,
        AUTO_STOP_TOO_LARGE.1,
        [
            ("symbol", text(symbol)),
            ("side", risk_side(side).into()),
            ("reason", reason),
        ],
    )
}

/// TS: riskMessages.autoLeftoverStop.
pub fn auto_leftover_stop(
    symbol: &str,
    side: PositionSide,
    price: f64,
    reason: Param,
) -> RuntimeMessage {
    runtime(
        AUTO_LEFTOVER_STOP.0,
        AUTO_LEFTOVER_STOP.1,
        [
            ("symbol", text(symbol)),
            ("side", risk_side(side).into()),
            ("price", Param::Number(price)),
            ("reason", reason),
        ],
    )
}

/// TS: riskMessages.autoUnneededStop.
pub fn auto_unneeded_stop(
    symbol: &str,
    side: PositionSide,
    price: f64,
    reason: Param,
) -> RuntimeMessage {
    runtime(
        AUTO_UNNEEDED_STOP.0,
        AUTO_UNNEEDED_STOP.1,
        [
            ("symbol", text(symbol)),
            ("side", risk_side(side).into()),
            ("price", Param::Number(price)),
            ("reason", reason),
        ],
    )
}

/// TS: riskMessages.autoLeftoverStopManual.
pub fn auto_leftover_stop_manual(symbol: &str, side: PositionSide, price: f64) -> RuntimeMessage {
    runtime(
        AUTO_LEFTOVER_STOP_MANUAL.0,
        AUTO_LEFTOVER_STOP_MANUAL.1,
        [
            ("symbol", text(symbol)),
            ("side", risk_side(side).into()),
            ("price", Param::Number(price)),
        ],
    )
}

/// TS: riskMessages.autoLeftoverStops.
pub fn auto_leftover_stops(
    symbol: &str,
    side: PositionSide,
    stops: usize,
    reason: Param,
) -> RuntimeMessage {
    runtime(
        AUTO_LEFTOVER_STOPS.0,
        AUTO_LEFTOVER_STOPS.1,
        [
            ("symbol", text(symbol)),
            ("side", risk_side(side).into()),
            ("stops", Param::Number(stops as f64)),
            ("reason", reason),
        ],
    )
}

/// TS: riskMessages.autoLeftoverStopsManual.
pub fn auto_leftover_stops_manual(
    symbol: &str,
    side: PositionSide,
    stops: usize,
) -> RuntimeMessage {
    runtime(
        AUTO_LEFTOVER_STOPS_MANUAL.0,
        AUTO_LEFTOVER_STOPS_MANUAL.1,
        [
            ("symbol", text(symbol)),
            ("side", risk_side(side).into()),
            ("stops", Param::Number(stops as f64)),
        ],
    )
}

/// TS: riskMessages.autoMoveUnanswered. The reason [`auto_move_failed`] gives.
pub fn auto_move_unanswered() -> RuntimeMessage {
    entry(AUTO_MOVE_UNANSWERED)
}

/// TS: riskMessages.autoStopPast.
pub fn auto_stop_past(symbol: &str, side: PositionSide, price: f64) -> RuntimeMessage {
    runtime(
        AUTO_STOP_PAST.0,
        AUTO_STOP_PAST.1,
        [
            ("symbol", text(symbol)),
            ("side", risk_side(side).into()),
            ("price", Param::Number(price)),
        ],
    )
}

/// TS: riskMessages.autoTraderFullStopPast.
pub fn auto_trader_full_stop_past(price: f64) -> RuntimeMessage {
    runtime(
        AUTO_TRADER_FULL_STOP_PAST.0,
        AUTO_TRADER_FULL_STOP_PAST.1,
        [("price", Param::Number(price))],
    )
}

/// TS: riskMessages.autoTraderFullStopOpening.
pub fn auto_trader_full_stop_opening(price: f64) -> RuntimeMessage {
    runtime(
        AUTO_TRADER_FULL_STOP_OPENING.0,
        AUTO_TRADER_FULL_STOP_OPENING.1,
        [("price", Param::Number(price))],
    )
}

/// TS: riskMessages.autoBracketRestsUnderFullStop.
pub fn auto_bracket_rests_under_full_stop() -> RuntimeMessage {
    entry(AUTO_BRACKET_RESTS_UNDER_FULL_STOP)
}

/// TS: riskMessages.autoTightenKept.
pub fn auto_tighten_kept(symbol: &str, side: PositionSide, price: f64) -> RuntimeMessage {
    runtime(
        AUTO_TIGHTEN_KEPT.0,
        AUTO_TIGHTEN_KEPT.1,
        [
            ("symbol", text(symbol)),
            ("side", risk_side(side).into()),
            ("price", Param::Number(price)),
        ],
    )
}

/// TS: riskMessages.autoMoving.
pub fn auto_moving() -> RuntimeMessage {
    entry(AUTO_MOVING)
}

/// TS: riskMessages.autoTightenFailed. `reason` is [`Param::reason`] of the venue's shown reason.
pub fn auto_tighten_failed(reason: Param) -> RuntimeMessage {
    runtime(
        AUTO_TIGHTEN_FAILED.0,
        AUTO_TIGHTEN_FAILED.1,
        [("reason", reason)],
    )
}

/// TS: riskMessages.autoMoveStuck.
pub fn auto_move_stuck() -> RuntimeMessage {
    entry(AUTO_MOVE_STUCK)
}

/// TS: riskMessages.autoRestingStop.
pub fn auto_resting_stop() -> RuntimeMessage {
    entry(AUTO_RESTING_STOP)
}

/// TS: riskMessages.autoAwaitingConfirmation.
pub fn auto_awaiting_confirmation() -> RuntimeMessage {
    entry(AUTO_AWAITING_CONFIRMATION)
}

/// TS: riskMessages.autoSettingsSyncing. A pushed settings change has not been read yet (TEAL-647).
pub fn auto_settings_syncing() -> RuntimeMessage {
    entry(AUTO_SETTINGS_SYNCING)
}

/// TS: riskMessages.autoSettingsUnconfirmed. The settings read is too old to trust (TEAL-647).
pub fn auto_settings_unconfirmed() -> RuntimeMessage {
    entry(AUTO_SETTINGS_UNCONFIRMED)
}

/// TS: riskSide, through riskMessages.sideLong / sideShort.
pub fn risk_side(side: PositionSide) -> RuntimeMessage {
    match side {
        PositionSide::Long => entry(SIDE_LONG),
        PositionSide::Short => entry(SIDE_SHORT),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn placeholders(text: &str) -> std::collections::BTreeSet<String> {
        let mut names = std::collections::BTreeSet::new();
        let mut rest = text;
        while let Some(start) = rest.find("{{") {
            let after = &rest[start + 2..];
            match after.find("}}") {
                Some(end) => {
                    names.insert(after[..end].to_owned());
                    rest = &after[end + 2..];
                }
                None => break,
            }
        }
        names
    }

    // TS: riskText's fallback (`{{name}}` -> String(value)), as every runtime message test reads it.
    #[test]
    fn interpolates_like_the_fallback() {
        let moved = auto_move_failed(
            "BTCUSDT",
            PositionSide::Short,
            0.1,
            Param::reason(auto_attached_move_unsupported().into()),
        );
        assert_eq!(
            moved.text,
            "BTCUSDT short: auto stop loss could not move the stop to 0.1 (this venue cannot move an attached stop without cancelling it first). The current stop is kept; it retries on the next update."
        );
        assert_eq!(moved.key, "trade.enforced-risk-runtime-auto-move-failed");
        assert_eq!(
            moved.params["side"],
            Param::from(risk_side(PositionSide::Short))
        );
        assert_eq!(Param::reason(text("")), text(""));
        let empty = BTreeMap::new();
        assert_eq!(risk_text("{{missing}}", &empty), "undefined");
        assert_eq!(risk_text("a {{ b", &empty), "a {{ b");
    }

    // Every key is distinct and every default's placeholders are the params its function passes.
    #[test]
    fn keys_are_distinct_and_their_params_named() {
        let keys: std::collections::BTreeSet<&str> =
            RUNTIME_MESSAGES.iter().map(|(key, _)| *key).collect();
        assert_eq!(keys.len(), RUNTIME_MESSAGES.len());
        let side = PositionSide::Long;
        let reason = || Param::reason(text("x"));
        let emitted = [
            auto_stop_distance_cap(0.5),
            not_sent(auto_market()),
            auto_flat(),
            auto_no_stop_yet(),
            auto_covering_rest(),
            auto_resting_unsupported(),
            auto_unstopped_entries("e"),
            auto_data(),
            auto_past_max_loss(),
            auto_past_max_loss_no_position(),
            auto_no_fit(),
            auto_past_max_loss_past_entry(1.0),
            auto_past_max_loss_past_entry_no_position(1.0),
            auto_no_fit_at_market(1.0),
            auto_no_fit_past_entry(1.0),
            auto_no_fit_distance(0.5),
            auto_liquidation(),
            auto_stop_limit_cancel("S", side),
            auto_no_stop(),
            auto_past_liquidation(),
            auto_no_stop_none(),
            auto_past_liquidation_none(),
            auto_excluded(),
            position_unknown(),
            auto_stop_size_unknown(),
            auto_attached_move_unsupported(),
            auto_size_conversion(),
            side_message("S", side, auto_no_stop()),
            auto_near_liquidation("S", side, "1 USDT"),
            auto_cancel_failed("S", side, 1.0, reason()),
            auto_extra_stops_kept("S", side, reason()),
            side_message("S", side, auto_place_unconfirmed(1.0, reason())),
            auto_place_unconfirmed(1.0, reason()),
            auto_move_failed("S", side, 1.0, reason()),
            auto_place_refused("S", side, 1.0, reason()),
            auto_move_unanswered(),
            auto_part_uncovered(
                "S",
                side,
                0.1,
                0.3,
                &super::super::fixtures::market(),
                reason(),
            ),
            auto_stop_too_large("S", side, reason()),
            auto_leftover_stop("S", side, 1.0, reason()),
            auto_unneeded_stop("S", side, 1.0, reason()),
            auto_leftover_stop_manual("S", side, 1.0),
            auto_leftover_stops("S", side, 2, reason()),
            auto_leftover_stops_manual("S", side, 2),
            auto_stop_past("S", side, 1.0),
            auto_trader_full_stop_past(1.0),
            auto_trader_full_stop_opening(1.0),
            auto_bracket_rests_under_full_stop(),
            auto_tighten_kept("S", side, 1.0),
            auto_moving(),
            auto_tighten_failed(reason()),
            auto_move_stuck(),
            auto_resting_stop(),
            auto_awaiting_confirmation(),
            auto_settings_syncing(),
            auto_settings_unconfirmed(),
            risk_side(PositionSide::Long),
            risk_side(PositionSide::Short),
        ];
        let mut seen = std::collections::BTreeSet::new();
        for message in emitted.iter().chain(std::iter::once(&auto_market())) {
            let (_, default) = RUNTIME_MESSAGES
                .iter()
                .find(|(key, _)| *key == message.key)
                .unwrap_or_else(|| panic!("{} is not listed", message.key));
            let named: std::collections::BTreeSet<String> = message
                .params
                .keys()
                .map(|name| (*name).to_owned())
                .collect();
            assert_eq!(placeholders(default), named, "{}", message.key);
            seen.insert(message.key);
        }
        assert_eq!(seen, keys, "a listed key no function emits");
    }
}
