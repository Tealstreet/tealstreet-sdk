//! Runners for the leaf families in `parity/leafFamilies.ts`: number formatting and rounding, the loss walk,
//! native sizes, the risk currency, stored settings, attached legs, venue tables and refusal parsing.

use super::wire::Wire;
use safe_cex_enforced_risk::attached_legs;
use safe_cex_enforced_risk::currency::{self, RiskCurrencyContext, RiskToNativeSizeOptions};
use safe_cex_enforced_risk::settings::{self, MaxLoss, MaxLossKind, ModeSettings, PlannedStops};
use safe_cex_enforced_risk::types::{Market, OrderSide, OrderType, Position, PositionSide};
use safe_cex_enforced_risk::venues::{self, AutoStopRefusalInput};
use safe_cex_enforced_risk::walk::{LossWalkOrder, LossWalkStart, walk_loss_direction};
use safe_cex_num::{
    handle_rounding_error, js_number_string, js_to_fixed, js_to_precision, math_round,
    number_from_string, round_down_to_multiple, round_to_nearest_multiple,
    round_to_nearest_multiple_down, round_up_to_multiple,
};
use serde::{Deserialize, Serialize};

/// Every family this runner answers: each must reach the suite with cases.
pub const FAMILIES: &[&str] = &[
    "numbers",
    "walkLossDirection",
    "nativePositionSize",
    "riskCurrency",
    "settings",
    "attachedLegs",
    "venues",
    "autoStopRefusal",
];

pub fn run(family: &str, input: &Wire) -> Option<Wire> {
    Some(match family {
        "numbers" => numbers(input),
        "walkLossDirection" => walk(input),
        "nativePositionSize" => {
            let position: Position = input.get("position").read();
            let market: Market = input.get("market").read();
            Wire::of(&currency::native_position_size(&position, &market))
        }
        "riskCurrency" => risk_currency(input),
        "settings" => stored_settings(input),
        "attachedLegs" => {
            let book = super::book::build(input.get("book"));
            let side: OrderSide = input.get("side").read();
            let orders = &book.orders;
            obj([
                (
                    "entries",
                    Wire::Arr(
                        orders
                            .iter()
                            .map(|order| {
                                attached_legs::attached_leg_entry(order, orders)
                                    .map_or(Wire::Null, |entry| Wire::Str(entry.id.clone()))
                            })
                            .collect(),
                    ),
                ),
                (
                    "opening",
                    Wire::Arr(
                        orders
                            .iter()
                            .map(|order| {
                                Wire::Bool(attached_legs::is_working_opening_row(
                                    order, side, orders, None,
                                ))
                            })
                            .collect(),
                    ),
                ),
                (
                    "folded",
                    Wire::Arr(
                        attached_legs::fold_attached_legs(orders)
                            .iter()
                            .map(|order| Wire::of(&**order))
                            .collect(),
                    ),
                ),
            ])
        }
        "venues" => {
            let venue = input.get("venue").str();
            let label = input.get("label").str();
            let support = venues::auto_stop_venue_support(venue);
            obj([
                ("support", Wire::of(&support)),
                (
                    "placesBeforeCancel",
                    Wire::Bool(venues::auto_stop_places_before_cancel(venue)),
                ),
                (
                    "message",
                    Wire::of(&venues::auto_stop_unavailable_message(label, &support)),
                ),
                (
                    "messageInfo",
                    Wire::of(&venues::auto_stop_unavailable_message_info(label, &support)),
                ),
                (
                    "attachesStopOnResting",
                    Wire::Bool(venues::attaches_stop_on_resting(
                        venue,
                        input.get("conditional").is_true(),
                    )),
                ),
                (
                    "attachedStopHeldBy",
                    Wire::of(&venues::attached_stop_held_by(venue)),
                ),
                (
                    "movesUnfilledEntryStop",
                    Wire::Bool(venues::moves_unfilled_entry_stop(venue)),
                ),
                (
                    "realStopWhileFlat",
                    Wire::Bool(venues::places_real_stop_while_flat(venue)),
                ),
            ])
        }
        "autoStopRefusal" => {
            let refusal: AutoStopRefusalInput = input.read();
            obj([
                (
                    "move",
                    Wire::of(&venues::auto_stop_move_after_refusal(&refusal)),
                ),
                (
                    "distance",
                    Wire::Bool(venues::auto_stop_refused_for_distance(&refusal.message)),
                ),
            ])
        }
        _ => return None,
    })
}

fn numbers(input: &Wire) -> Wire {
    let x = input.get("x").num();
    let m = input.get("m").num();
    let digits = input.get("digits").num();
    let precision = input.get("precision").num();
    obj([
        ("round", Wire::Num(math_round(x))),
        ("handleRoundingError", Wire::Num(handle_rounding_error(x))),
        ("nearest", Wire::Num(round_to_nearest_multiple(x, m))),
        (
            "nearestDown",
            Wire::Num(round_to_nearest_multiple_down(x, m)),
        ),
        ("down", Wire::Num(round_down_to_multiple(x, m))),
        ("up", Wire::Num(round_up_to_multiple(x, m))),
        ("fixed", Wire::Str(js_to_fixed(x, digits).unwrap())),
        (
            "precision",
            Wire::Str(js_to_precision(x, precision).unwrap()),
        ),
        ("text", Wire::Str(js_number_string(x))),
        (
            "reparsed",
            Wire::Num(number_from_string(&js_to_precision(x, 12.0).unwrap())),
        ),
    ])
}

pub fn obj<const N: usize>(members: [(&str, Wire); N]) -> Wire {
    Wire::Obj(
        members
            .into_iter()
            .map(|(key, value)| (key.to_string(), value))
            .collect(),
    )
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WalkOrder {
    id: String,
    #[serde(rename = "type")]
    order_type: OrderType,
    price: f64,
    amount: f64,
    filled: f64,
    remaining: f64,
    reduce_only: bool,
}

impl LossWalkOrder for WalkOrder {
    fn order_type(&self) -> OrderType {
        self.order_type
    }
    fn price(&self) -> f64 {
        self.price
    }
    fn amount(&self) -> f64 {
        self.amount
    }
    fn filled(&self) -> f64 {
        self.filled
    }
    fn remaining(&self) -> f64 {
        self.remaining
    }
    fn reduce_only(&self) -> bool {
        self.reduce_only
    }
}

fn walk(input: &Wire) -> Wire {
    let start = input.get("start");
    let start = LossWalkStart {
        size: start.get("size").num(),
        entry_price: start.get("entryPrice").num(),
    };
    let orders: Vec<WalkOrder> = input.get("orders").read();
    let doubled = |order: &WalkOrder| order.amount * 2.0;
    let native = input.get("native").is_true();
    let steps = walk_loss_direction(start, &orders, if native { Some(&doubled) } else { None });
    Wire::Arr(
        steps
            .iter()
            .map(|step| {
                obj([
                    ("order", Wire::of(&step.order)),
                    ("kind", Wire::of(&step.kind)),
                    ("entryBefore", Wire::Num(step.entry_before)),
                    ("sizeBefore", Wire::Num(step.size_before)),
                    ("realized", Wire::Num(step.realized)),
                    ("sizeAfter", Wire::Num(step.size_after)),
                ])
            })
            .collect(),
    )
}

fn risk_currency(input: &Wire) -> Wire {
    let ctx: RiskCurrencyContext = input.get("ctx").read();
    let native_size = input.get("nativeSize").num();
    let entry = input.get("entry").num();
    let exit = input.get("exit").num();
    let is_long = input.get("isLong").is_true();
    let amount = input.get("amount").num();
    let options = RiskToNativeSizeOptions {
        risk_in_quote: input.maybe("riskInQuote"),
    };
    obj([
        ("currency", Wire::Str(currency::risk_currency_of(&ctx))),
        (
            "isQuote",
            Wire::Bool(currency::is_risk_currency_quote(&ctx)),
        ),
        (
            "quote",
            Wire::Num(currency::quote_to_risk_currency(&ctx, amount, exit)),
        ),
        (
            "pnl",
            Wire::Num(currency::pnl_in_risk_currency(
                &ctx,
                native_size,
                entry,
                exit,
                is_long,
            )),
        ),
        (
            "value",
            Wire::Num(currency::position_value_in_risk_currency(
                &ctx,
                native_size,
                exit,
            )),
        ),
        (
            "size",
            Wire::Num(currency::risk_to_native_size(
                &ctx, amount, entry, exit, &options,
            )),
        ),
    ])
}

fn stored_settings(input: &Wire) -> Wire {
    let raw = |key: &str| input.opt(key).map(Wire::to_json);
    let kind: MaxLossKind = input.get("kind").read();
    let value: Option<f64> = input.maybe("value");
    let mode: ModeSettings = input.get("settings").read();
    let account = input.get("account").str();
    let planned: Option<PlannedStops> = input.maybe("planned");
    let side: PositionSide = input.get("side").read();
    let current: MaxLoss = input.get("current").read();
    let balance: Option<f64> = input.maybe("balance");
    let raw_max_loss = raw("rawMaxLoss");
    let by_kind = raw("byKind");
    let frozen = raw("frozen");
    let parsed = settings::parse_enforced_risk_max_loss(raw_max_loss.as_ref());
    let remembered = settings::with_enforced_risk_max_loss_by_kind(None, by_kind.as_ref());
    // Compare effective settings: Rust keeps the default implicit on its wire.
    let mut defaults =
        settings::with_enforced_risk_defaults(&raw("raw").unwrap_or(serde_json::Value::Null));
    defaults
        .min_stop_distance_percent
        .get_or_insert(settings::DEFAULT_MIN_STOP_DISTANCE_PERCENT);
    let mut policy = settings::resolve_enforced_risk_account(&mode, account);
    if let settings::AccountPolicy::Enforced(enforced) = &mut policy {
        enforced.min_stop_distance_percent = enforced
            .min_stop_distance_percent
            .filter(|percent| *percent != settings::DEFAULT_MIN_STOP_DISTANCE_PERCENT);
    }
    obj([
        ("defaults", Wire::of(&defaults)),
        ("maxLoss", Wire::of(&parsed)),
        (
            "valueError",
            Wire::of(&settings::enforced_risk_max_loss_value_error(kind, value)),
        ),
        (
            "byKind",
            Wire::of(&settings::with_enforced_risk_max_loss_by_kind(
                parsed.as_ref(),
                by_kind.as_ref(),
            )),
        ),
        (
            "valueFor",
            Wire::of(&settings::enforced_risk_max_loss_value_for(
                kind,
                Some(&remembered),
                balance,
            )),
        ),
        ("policy", Wire::of(&policy)),
        (
            "planned",
            Wire::of(&settings::planned_stop_for(
                planned.as_ref(),
                account,
                "SYM",
                side,
            )),
        ),
        (
            "frozen",
            Wire::of(&settings::frozen_max_loss_for(
                frozen.as_ref(),
                account,
                "SYM",
                side,
                &current,
            )),
        ),
    ])
}
