//! Market-shaped order policy; arithmetic stays in `order`.
use crate::{
    NativeSizeInputs, NativeSizeMarket, js_number_string, math_min, native_position_size, order,
    round_to_nearest_multiple as nearest, round_to_nearest_multiple_down as nearest_down,
};
use safe_cex_types::{
    Market, Order, OrderSide, OrderStatus, OrderType, PlaceOrderOpts, Position, PositionMode,
    PositionSide, Ticker,
};
use std::borrow::{Borrow, BorrowMut};

#[path = "order_metadata.rs"]
mod metadata;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptValidationError {
    pub name: &'static str,
    pub message: String,
}
impl ScriptValidationError {
    pub fn new(message: String) -> Self {
        Self {
            name: "ScriptValidationError",
            message,
        }
    }
}
impl std::fmt::Display for ScriptValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.name, self.message)
    }
}
impl std::error::Error for ScriptValidationError {}

fn truthy(value: f64) -> bool {
    value != 0.0 && !value.is_nan()
}
fn amount_step(market: &Market) -> f64 {
    if truthy(market.precision.amount) {
        market.precision.amount
    } else {
        1e-8
    }
}
pub fn round_order_price(raw: f64, market: &Market) -> f64 {
    nearest(
        raw,
        if truthy(market.precision.price) {
            market.precision.price
        } else {
            0.01
        },
    )
}
/// Sizes an order whose direction the caller does not know, so it never means "down": a stop or
/// a close rounded down can leave part of a position unprotected.
pub fn round_order_size(raw: f64, market: &Market, exchange_name: Option<&str>) -> f64 {
    if order::should_round_size_down(market, exchange_name) {
        nearest_down(raw, amount_step(market))
    } else {
        nearest(raw, amount_step(market))
    }
}
/// Only for a size that opens or grows a position: never above `raw` (TEAL-1400). Never for a
/// stop, a take-profit or a close.
pub fn round_opening_size_down(raw: f64, market: &Market) -> f64 {
    order::floor_to_step(raw, amount_step(market))
}
/// The size of an order that can only reduce.
pub fn round_order_size_to_nearest(raw: f64, market: &Market) -> f64 {
    nearest(raw, amount_step(market))
}
pub fn round_market_close_size(raw: f64, market: &Market) -> f64 {
    order::round_close_size(raw, amount_step(market))
}
pub fn round_market_order_size(raw: f64, market: &Market, reduce_only: bool) -> f64 {
    order::round_market_order_size(raw, amount_step(market), reduce_only)
}

/// The size that is sent for `order` when `raw` is entered.
pub fn sendable_order_size(
    raw: f64,
    order: &PlaceOrderOpts,
    market: &Market,
    exchange_name: Option<&str>,
) -> f64 {
    order::sendable_size(
        raw,
        amount_step(market),
        only_reduces(order, market),
        order::should_round_size_down(market, exchange_name),
    )
}

/// Whether an order can only reduce a position.
pub fn only_reduces(order: &PlaceOrderOpts, market: &Market) -> bool {
    safe_cex_position_math::can_only_reduce(
        order.reduce_only == Some(true) || order.close == Some(true),
        is_stop_like_order_type(order.r#type) || is_linked_exit_pair(order),
        market.is_spot == Some(true),
        order.side == OrderSide::Sell,
    )
}

/// A stop loss and a take profit on one conditional order with no price or trigger of its own.
fn is_linked_exit_pair(order: &PlaceOrderOpts) -> bool {
    order.r#type == OrderType::Conditional
        && order.price.is_none()
        && order.trigger_price.is_none()
        && order.stop_loss.is_some_and(|price| price != 0.0)
        && order.take_profit.is_some_and(|price| price != 0.0)
}

/// A store's positions, with whether the list is out of date.
#[derive(Debug, Clone, Copy)]
pub struct ListedPositions<'a> {
    pub positions: &'a [Position],
    pub stale: bool,
}

/// Whether a reduce-only amount covers all of a position `side` closes. An unknown size proves nothing,
/// and neither does an out-of-date list.
pub fn covers_whole_position(
    amount: f64,
    symbol: &str,
    side: OrderSide,
    market: &Market,
    list: ListedPositions<'_>,
) -> bool {
    let closes = if side == OrderSide::Sell {
        PositionSide::Long
    } else {
        PositionSide::Short
    };
    let units = NativeSizeMarket {
        contract_size: market.contract_size,
        is_inverse: market.is_inverse,
    };
    let covered = |p: &Position| {
        let size = NativeSizeInputs {
            contracts: Some(p.contracts),
            notional: p.notional,
            contracts_native: p.extra.value().and_then(|e| e.contracts_native),
        };
        native_position_size(&size, &units)
            .is_some_and(|full| full > 0.0 && amount >= full * (1.0 - 1e-9))
    };
    !list.stale
        && list
            .positions
            .iter()
            .any(|p| p.symbol == symbol && p.side == closes && covered(p))
}

/// A reduce-only amount that rounds to no lots and would leave part of the position open.
pub fn is_partial_sub_lot_close(
    amount: f64,
    symbol: &str,
    side: OrderSide,
    market: &Market,
    list: ListedPositions<'_>,
) -> bool {
    nearest(amount, amount_step(market)) <= 0.0
        && !covers_whole_position(amount, symbol, side, market, list)
}
pub fn is_stop_like_order_type(kind: OrderType) -> bool {
    matches!(
        kind,
        OrderType::StopLoss | OrderType::TakeProfit | OrderType::TrailingStopLoss
    )
}

pub fn venue_supports_infinity_stops(
    exchange_name: &str,
) -> Result<Option<bool>, ScriptValidationError> {
    if let Some((_, supported, _)) = metadata::ORDER_METADATA
        .iter()
        .find(|(name, _, _)| *name == exchange_name)
    {
        return Ok(Some(*supported));
    }
    // These ordinary Object.prototype entries are truthy metadata objects/functions
    // with no supportsInfinityStops field: the source returns undefined.
    if matches!(
        exchange_name,
        "constructor"
            | "__proto__"
            | "__defineGetter__"
            | "__defineSetter__"
            | "hasOwnProperty"
            | "__lookupGetter__"
            | "__lookupSetter__"
            | "isPrototypeOf"
            | "propertyIsEnumerable"
            | "toLocaleString"
            | "toString"
            | "valueOf"
    ) {
        return Ok(None);
    }
    Err(ScriptValidationError {
        name: "Error",
        message: format!("Unknown exchange metadata: {exchange_name}"),
    })
}
pub fn venue_auto_downsizes_reduce_orders(exchange_name: &str) -> bool {
    metadata::ORDER_METADATA
        .iter()
        .find(|(name, _, _)| *name == exchange_name)
        .is_some_and(|(_, _, downsize)| *downsize)
}

pub fn needs_fractional_lot_base_conversion(market: &Market) -> bool {
    let contract_size = market.contract_size.filter(|n| truthy(*n)).unwrap_or(1.0);
    market.is_inverse != Some(true) && contract_size > 0.0 && contract_size < 1.0
}

pub fn down_size_reduce_order<T: Borrow<PlaceOrderOpts> + BorrowMut<PlaceOrderOpts>>(
    market: &Market,
    mut input: T,
    positions: &[Position],
    orders: &[Order],
    price: f64,
    log: &mut dyn FnMut(&str),
) -> T {
    let order = input.borrow();
    if order.reduce_only != Some(true) || !truthy(price) {
        return input;
    }
    let side = if order.side == OrderSide::Buy {
        PositionSide::Short
    } else {
        PositionSide::Long
    };
    let found: Vec<_> = positions
        .iter()
        .filter(|p| p.symbol == order.symbol && p.contracts > 0.0 && p.side == side)
        .collect();
    let Some(position) = found.first() else {
        return input;
    };
    if found.len() > 1 {
        log("autoDownSizeReduceOrders: found multiple positions, using first");
    }
    let fractional = needs_fractional_lot_base_conversion(market);
    let contract_size = market.contract_size.filter(|n| truthy(*n)).unwrap_or(1.0);
    let order_amount_base = if fractional {
        order.amount * contract_size
    } else {
        order.amount
    };
    let mut available = position.contracts;
    for ahead in orders.iter().filter(|o| {
        o.symbol == order.symbol
            && o.side == order.side
            && o.r#type == OrderType::Limit
            && matches!(
                o.status,
                safe_cex_types::ModelField::Value(OrderStatus::Open | OrderStatus::Creating)
            )
            && (position.position_mode != Some(PositionMode::Hedged) || o.reduce_only == true)
            && ((order.side == OrderSide::Buy && o.price.to_number() >= price)
                || (order.side == OrderSide::Sell && o.price.to_number() <= price))
    }) {
        available -= ahead.amount;
    }
    let reduced_size = math_min(order_amount_base, available);
    if reduced_size <= 0.0 {
        return input;
    }
    let rounded = nearest(reduced_size, amount_step(market));
    input.borrow_mut().amount = if fractional && contract_size > 0.0 {
        rounded / contract_size
    } else {
        rounded
    };
    input
}

#[derive(Debug, Clone, Copy)]
pub struct OrderPolicyContext<'a> {
    pub market: &'a Market,
    pub exchange_name: Option<&'a str>,
}
#[derive(Debug, Clone, Copy)]
pub struct ReduceOnlyClampContext<'a> {
    pub policy: OrderPolicyContext<'a>,
    pub positions: &'a [Position],
    /// `positions` is out of date, so it can't prove a whole close.
    pub positions_stale: bool,
    pub resting_orders: &'a [Order],
    pub ticker: Option<&'a Ticker>,
}

/// Why TypeScript's `assertSendableOrderSize` refuses this size.
fn unsendable_size(requested: f64, rounded: f64, symbol: &str) -> ScriptValidationError {
    if !requested.is_finite() || requested < 0.0 {
        return ScriptValidationError::new(format!(
            "order size {} for '{symbol}' is not a valid size",
            js_number_string(requested)
        ));
    }
    ScriptValidationError::new(format!(
        "order size {} rounds to {} for '{symbol}' — below the venue lot step",
        js_number_string(requested),
        js_number_string(rounded),
    ))
}

pub fn prepare_order<T: Borrow<PlaceOrderOpts> + BorrowMut<PlaceOrderOpts> + Clone>(
    input: &T,
    context: OrderPolicyContext<'_>,
) -> Result<T, ScriptValidationError> {
    let opts = input.borrow();
    let spot = context.market.is_spot == Some(true);
    let amount = if opts.reduce_only == Some(true) && opts.r#type == OrderType::Market && !spot {
        round_market_order_size(opts.amount, context.market, true)
    } else {
        sendable_order_size(opts.amount, opts, context.market, context.exchange_name)
    };
    let infinity_stop = opts.amount == 0.0 && is_stop_like_order_type(opts.r#type);
    if infinity_stop {
        let name = context.exchange_name.filter(|n| !n.is_empty());
        if match name {
            Some(name) => venue_supports_infinity_stops(name)? != Some(true),
            None => true,
        } {
            return Err(ScriptValidationError::new(format!(
                "'{}' does not support Full (Infinity) TP/SL orders",
                context.exchange_name.unwrap_or("this venue")
            )));
        }
    } else if !opts.amount.is_finite() || opts.amount < 0.0 || !amount.is_finite() || amount <= 0.0
    {
        return Err(unsendable_size(opts.amount, amount, &opts.symbol));
    }
    let symbol = opts.symbol.clone();
    let mut result = input.clone();
    let out = result.borrow_mut();
    out.amount = amount;
    // Preserve source field order and every venue extension on T.
    for (field, label) in [
        (&mut out.price, "price"),
        (&mut out.stop_loss, "stopLoss"),
        (&mut out.take_profit, "takeProfit"),
        (&mut out.trigger_price, "triggerPrice"),
    ] {
        if let Some(value) = *field {
            let rounded = round_order_price(value, context.market);
            if !rounded.is_finite() || rounded <= 0.0 {
                return Err(ScriptValidationError::new(format!(
                    "invalid {label} for '{symbol}': {}",
                    js_number_string(value)
                )));
            }
            *field = Some(rounded);
        }
    }
    Ok(result)
}

pub fn clamp_reduce_only_order<T: Borrow<PlaceOrderOpts> + BorrowMut<PlaceOrderOpts>>(
    input: T,
    context: ReduceOnlyClampContext<'_>,
    log: &mut dyn FnMut(&str),
) -> Result<T, ScriptValidationError> {
    let order = input.borrow();
    if order.reduce_only != Some(true) {
        return Ok(input);
    }
    if order.r#type == OrderType::Market
        && is_partial_sub_lot_close(
            order.amount,
            &order.symbol,
            order.side,
            context.policy.market,
            ListedPositions {
                positions: context.positions,
                stale: context.positions_stale,
            },
        )
    {
        if order.amount > 0.0 && context.positions_stale {
            return Err(ScriptValidationError::new(format!(
                "Your {} position is out of date, so this close under one lot wasn’t sent. Try again in a moment.",
                order.symbol
            )));
        }
        return Err(unsendable_size(order.amount, 0.0, &order.symbol));
    }
    let Some(name) = context.policy.exchange_name.filter(|n| !n.is_empty()) else {
        return Ok(input);
    };
    if !venue_auto_downsizes_reduce_orders(name) {
        return Ok(input);
    }
    let price = order
        .price
        .filter(|n| truthy(*n))
        .or_else(|| context.ticker.map(|t| t.mark).filter(|n| truthy(*n)))
        .or_else(|| context.ticker.map(|t| t.last).filter(|n| truthy(*n)))
        .unwrap_or(0.0);
    if !truthy(price) {
        return Ok(input);
    }
    Ok(down_size_reduce_order(
        context.policy.market,
        input,
        context.positions,
        context.resting_orders,
        price,
        log,
    ))
}
