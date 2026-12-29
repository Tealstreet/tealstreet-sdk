//! The crate over JSON, for TS hosts (the CLI, through the combined wasm engine) and the parity
//! suite alike. [`call`] answers every parity family by the oracle's own name and shapes, and the
//! host ops below; `sdk-rs/hosts/wasm/js/engine.d.mts` documents each op's input and output.

pub mod book;
pub mod cli;
mod core;
mod leaf;
pub mod maintainer;
mod reservations;
pub mod spike;
pub mod trade;
pub mod wire;

use std::rc::Rc;

use serde_json::Value;
use wire::{Res, Wire, obj};

use crate::attached_legs::is_working_opening_row;
use crate::cli_gate::{is_hedged_trade, leg_positions};
use crate::host::client_order_id::tag_auto_stop_client_order_id;
use crate::reservations::{Reservations, no_reservations};
use crate::settings::with_enforced_risk_defaults;
use crate::types::{Market, Order, OrderSide, Position};

/// The parity families, per runner: each must reach the suite with cases.
pub const FAMILIES: [&[&str]; 4] = [
    leaf::FAMILIES,
    core::FAMILIES,
    reservations::FAMILIES,
    cli::FAMILIES,
];

/// The host ops beside the families.
pub const HOST_OPS: &[&str] = &[
    "cliAdmitOrder",
    "cliAlgoStart",
    "cliGovernedAccount",
    "reservationOp",
    "legPositions",
    "isHedgedTrade",
    "isWorkingOpeningRow",
    "withEnforcedRiskDefaults",
    "tagAutoStopClientOrderId",
];

/// One op on a decoded input; `None` for an op this crate does not know.
pub fn run(op: &str, input: &Wire) -> Option<Res<Wire>> {
    leaf::run(op, input)
        .or_else(|| core::run(op, input))
        .or_else(|| reservations::run(op, input))
        .or_else(|| cli::run(op, input))
        .or_else(|| host_op(op, input))
}

/// `enforcedRiskCall(op, input)`: `{"ok": output}`, or `{"error": message}` for an unknown op or
/// an input it cannot read. Non-finite numbers travel as `{"$f": …}` both ways.
pub fn call(op: &str, input: &str) -> String {
    let answer = Wire::parse(input).and_then(|input| match run(op, &input) {
        Some(answer) => answer,
        None => Err(format!("unknown op {op}")),
    });
    match answer {
        Ok(output) => obj([("ok", output)]).to_text(),
        Err(message) => obj([("error", Wire::Str(message))]).to_text(),
    }
}

fn host_op(op: &str, input: &Wire) -> Option<Res<Wire>> {
    Some(match op {
        "cliAdmitOrder" => cli::admit_order(input, None),
        "cliAlgoStart" => cli::algo_start(input, None),
        "cliGovernedAccount" => cli::governed_account(input),
        "reservationOp" => reservation_op(input),
        "legPositions" => leg_positions_op(input),
        "isHedgedTrade" => hedged_trade(input),
        "isWorkingOpeningRow" => working_opening_row(input),
        "withEnforcedRiskDefaults" => Ok(Wire::of(&with_enforced_risk_defaults(&input.to_json()))),
        "tagAutoStopClientOrderId" => Ok(
            match tag_auto_stop_client_order_id(input.get("minted").str().ok()) {
                Some(tagged) => Wire::Str(tagged),
                None => Wire::Null,
            },
        ),
        _ => return None,
    })
}

/// `{state, op}`: one `enforcedRiskReservations.ts` call on `state` (null is `NO_RESERVATIONS`).
fn reservation_op(input: &Wire) -> Res<Wire> {
    let state: Reservations = input.maybe("state")?.unwrap_or_else(no_reservations);
    Ok(match reservations::apply(&state, input.get("op"))? {
        Ok(next) => obj([("state", Wire::of(&next))]),
        Err(error) => obj([(
            "error",
            obj([
                ("code", Wire::of(&error.code)),
                ("message", Wire::Str(error.message)),
            ]),
        )]),
    })
}

fn leg_positions_op(input: &Wire) -> Res<Wire> {
    let positions: Vec<Position> = input.get("positions").read()?;
    let market: Market = input.get("market").read()?;
    let legs = leg_positions(&positions, input.get("symbol").str()?, &market);
    let size = |size: Option<f64>| size.map_or(Wire::Null, Wire::Num);
    Ok(obj([(
        "legs",
        obj([
            ("long", size(legs.long)),
            ("short", size(legs.short)),
            ("net", size(legs.net)),
        ]),
    )]))
}

fn hedged_trade(input: &Wire) -> Res<Wire> {
    let positions: Vec<Position> = input.get("positions").read()?;
    let ledger: Reservations = input.maybe("ledger")?.unwrap_or_else(no_reservations);
    Ok(Wire::Bool(is_hedged_trade(
        &positions,
        input.get("symbol").str()?,
        &ledger,
        input.get("accountHedged").is_true(),
    )))
}

fn working_opening_row(input: &Wire) -> Res<Wire> {
    let order = Rc::new(input.get("order").read::<Order>()?);
    let side: OrderSide = input.get("side").read()?;
    let orders: Vec<Rc<Order>> = input
        .get("orders")
        .read::<Vec<Order>>()?
        .into_iter()
        .map(Rc::new)
        .collect();
    Ok(Wire::Bool(is_working_opening_row(
        &order, side, &orders, None,
    )))
}

/// Raw stored JSON members read as plain JSON.
pub(crate) fn json_at(input: &Wire, key: &str) -> Value {
    input.opt(key).map_or(Value::Null, Wire::to_json)
}

#[cfg(test)]
mod tests;
