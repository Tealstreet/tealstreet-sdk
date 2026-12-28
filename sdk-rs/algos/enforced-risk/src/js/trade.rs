//! `TradeSpec`: one trade as a TS host's store shows it, the wire form of [`TradeRead`]. The host
//! reads only what the store holds (balance slice, lot step, native leaves); policy reads it here.

use std::collections::BTreeMap;
use std::rc::Rc;

use serde::Deserialize;

use super::wire::{Res, Wire, obj};
use crate::port::TradeRead;
use crate::types::{Market, Order, Position};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TradeSpec {
    market: Market,
    /// `market.limits.amount.min`, in the venue's published units.
    #[serde(default)]
    minimum_amount: Option<f64>,
    /// `market.limits.amount.max`; absent or 0 when unpublished.
    #[serde(default)]
    maximum_amount: Option<f64>,
    /// `reduceOnlyMarket(market)`.
    #[serde(default)]
    reduce_only_market: bool,
    /// `cliBalanceInQuote`.
    #[serde(default)]
    balance_in_quote: bool,
    /// The margin-currency slice plus its unrealized PnL; NaN (or absent) while unloaded.
    #[serde(default)]
    adjusted_balance: Option<f64>,
    /// The symbol's rows; absent where the caller's view carries the account's rows.
    #[serde(default)]
    positions: Option<Vec<Position>>,
    #[serde(default)]
    positions_loaded: bool,
    /// `store.loaded.positionsComplete === true`.
    #[serde(default)]
    positions_complete: bool,
    /// `store.loaded.positionsStale === true`.
    #[serde(default)]
    positions_stale: bool,
    /// `store.options.isHedged === true`.
    #[serde(default)]
    account_hedged: bool,
    #[serde(default)]
    orders: Option<Vec<Order>>,
    /// `order.extra?.remainingNative` by order id, where the adapter supplies it.
    #[serde(default)]
    native_remaining: BTreeMap<String, f64>,
    /// The ticker's last price when positive.
    #[serde(default)]
    reference_price: Option<f64>,
    /// `cliNativeLotStep`.
    #[serde(default)]
    lot_step: Option<f64>,
    #[serde(default)]
    bid: Option<f64>,
    #[serde(default)]
    ask: Option<f64>,
    #[serde(default)]
    btc_price: Option<f64>,
}

/// The trade a `TradeSpec` describes. Rows of another symbol are left out; where the spec carries
/// none, `rows` (the account's) stand in.
pub fn trade_of(spec: &Wire, rows: Option<(&[Position], &[Rc<Order>])>) -> Res<TradeRead> {
    let spec: TradeSpec = spec.read()?;
    let symbol = spec.market.symbol.clone();
    let positions = match (spec.positions, rows) {
        (Some(positions), _) => positions,
        (None, Some((positions, _))) => positions.to_vec(),
        (None, None) => Vec::new(),
    };
    let orders: Vec<Rc<Order>> = match (spec.orders, rows) {
        (Some(orders), _) => orders.into_iter().map(Rc::new).collect(),
        (None, Some((_, orders))) => orders.to_vec(),
        (None, None) => Vec::new(),
    };
    let native = spec.native_remaining;
    Ok(TradeRead {
        minimum_amount: spec.minimum_amount.unwrap_or(0.0),
        maximum_amount: spec.maximum_amount.unwrap_or(0.0),
        reduce_only_market: spec.reduce_only_market,
        balance_in_quote: spec.balance_in_quote,
        adjusted_balance: spec.adjusted_balance.unwrap_or(f64::NAN),
        positions: positions
            .into_iter()
            .filter(|p| p.symbol == symbol)
            .collect(),
        positions_loaded: spec.positions_loaded,
        positions_complete: spec.positions_complete,
        positions_stale: spec.positions_stale,
        account_hedged: spec.account_hedged,
        orders: orders.into_iter().filter(|o| o.symbol == symbol).collect(),
        native_remaining: Rc::new(move |order: &Rc<Order>| {
            native.get(&order.id).copied().unwrap_or(order.remaining)
        }),
        reference_price: spec.reference_price,
        lot_step: spec.lot_step,
        bid: spec.bid,
        ask: spec.ask,
        btc_price: spec.btc_price,
        market: spec.market,
    })
}

/// The `TradeSpec` of a trade read from an engine store, as a TS host would write it.
pub fn spec_of(trade: &TradeRead) -> Wire {
    let native: BTreeMap<String, Wire> = trade
        .orders
        .iter()
        .filter_map(|order| {
            let remaining = (trade.native_remaining)(order);
            (remaining.to_bits() != order.remaining.to_bits())
                .then(|| (order.id.clone(), Wire::Num(remaining)))
        })
        .collect();
    let mut spec = obj([
        ("market", Wire::of(&trade.market)),
        ("minimumAmount", Wire::Num(trade.minimum_amount)),
        ("maximumAmount", Wire::Num(trade.maximum_amount)),
        ("reduceOnlyMarket", Wire::Bool(trade.reduce_only_market)),
        ("balanceInQuote", Wire::Bool(trade.balance_in_quote)),
        ("adjustedBalance", Wire::Num(trade.adjusted_balance)),
        ("positions", Wire::of(&trade.positions)),
        ("positionsLoaded", Wire::Bool(trade.positions_loaded)),
        ("positionsComplete", Wire::Bool(trade.positions_complete)),
        ("positionsStale", Wire::Bool(trade.positions_stale)),
        ("accountHedged", Wire::Bool(trade.account_hedged)),
        (
            "orders",
            Wire::Arr(trade.orders.iter().map(|o| Wire::of(&**o)).collect()),
        ),
        ("nativeRemaining", Wire::Obj(native)),
    ]);
    if let Wire::Obj(members) = &mut spec {
        for (key, value) in [
            ("referencePrice", trade.reference_price),
            ("lotStep", trade.lot_step),
            ("bid", trade.bid),
            ("ask", trade.ask),
            ("btcPrice", trade.btc_price),
        ] {
            if let Some(value) = value {
                members.insert(key.to_owned(), Wire::Num(value));
            }
        }
    }
    spec
}
