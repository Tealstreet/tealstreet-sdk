//! TEAL-487: the 2026-12-10 case, judged by the risk core on a venue's own mapped row. A hedged
//! account holds both legs, each stopped; one leg's take profit rests while the other leg's stop
//! is tightened. Venue tests include this file by path.
use std::rc::Rc;

use safe_cex_enforced_risk::currency::RiskCurrencyContext;
use safe_cex_enforced_risk::decide_stop_edit;
use safe_cex_enforced_risk::port::{market_of, native_remaining_of, order_of};
use safe_cex_enforced_risk::settings::{AccountPolicy, EnforcedPolicy, MaxLoss};
use safe_cex_enforced_risk::types::{
    AmendMode, Book, Order, OrderSide, OrderType, PerSide, Position, PositionExtra, PositionMode,
    PositionSide, StopEdit, StopEditDecision,
};
use safe_cex_engine::Store;
use safe_cex_engine::model as engine;

const ENTRY: f64 = 60_000.0;
/// Base units on each leg, and the size the take profit must have.
pub const SIZE: f64 = 0.05;
/// The take profit price of each leg.
pub const LONG_TP: f64 = 60_500.0;
pub const SHORT_TP: f64 = 59_500.0;

fn core_side(side: engine::PositionSide) -> PositionSide {
    match side {
        engine::PositionSide::Long => PositionSide::Long,
        engine::PositionSide::Short => PositionSide::Short,
    }
}

/// Whether tightening the other leg's stop is allowed while `closer` rests, with the leg its row
/// names (`named`) or without one, as every row read before.
fn allowed(store: &Store, closer: &engine::Order, leg: engine::PositionSide, named: bool) -> bool {
    let is_long = leg == engine::PositionSide::Long;
    let other = if is_long {
        PositionSide::Short
    } else {
        PositionSide::Long
    };
    let mirrored = |price: f64| if is_long { price } else { 2.0 * ENTRY - price };
    let row = order_of(closer);
    let stop = |id: &str, side: OrderSide, price: f64| {
        Rc::new(Order {
            id: id.into(),
            order_type: OrderType::StopLoss,
            side,
            price: mirrored(price),
            amount: 0.0,
            filled: 0.0,
            remaining: 0.0,
            reduce_only: true,
            client_order_id: None,
            take_profit: None,
            stop_loss: None,
            extra: None,
            ..row.clone()
        })
    };
    let entry_side = match row.side {
        OrderSide::Buy => OrderSide::Sell,
        OrderSide::Sell => OrderSide::Buy,
    };
    let mut market = market_of(store.market(&closer.symbol).unwrap(), false);
    market.taker_fee = Some(0.0005);
    let native = SIZE / market.contract_size.unwrap_or(1.0);
    let position = |side: PositionSide| Position {
        symbol: closer.symbol.clone(),
        side,
        entry_price: ENTRY,
        notional: Some(SIZE * ENTRY),
        contracts: SIZE,
        position_mode: Some(PositionMode::Hedged),
        extra: Some(PositionExtra {
            contracts_native: Some(native),
        }),
    };
    let planned = PerSide {
        long: (!is_long).then_some(mirrored(60_300.0)),
        short: is_long.then_some(mirrored(60_300.0)),
    };
    let named_leg = closer
        .extra
        .as_ref()
        .and_then(|extra| extra.position_side)
        .filter(|_| named)
        .map(core_side);
    let id = closer.id.clone();
    let book = Book {
        lot_step: Some(market.precision.amount),
        ctx: RiskCurrencyContext {
            market,
            balance_in_quote: true,
            btc_price: None,
        },
        policy: AccountPolicy::Enforced(EnforcedPolicy {
            max_loss: MaxLoss::PercentOfAdjustedBalance { value: 1.0 },
            buffer_bps: 5.0,
            min_stop_distance_percent: None,
        }),
        adjusted_balance: 10_000.0,
        positions: vec![position(PositionSide::Long), position(PositionSide::Short)],
        positions_loaded: true,
        native_remaining: native_remaining_of(&[closer]),
        orders: vec![
            stop("legStop", row.side, 59_500.0),
            stop("otherStop", entry_side, 60_800.0),
            Rc::new(row.clone()),
        ],
        reference_price: Some(ENTRY),
        planned_stops: Some(planned),
        farthest_brackets: planned,
        reduce_only_market: true,
        attached_stop_on_resting: true,
        entry_stop_refused: None,
        partial_stop_minimum: None,
        entry_stop_replacement_of: None,
        bracket_stop_of: None,
        known_stops_of: None,
        bracket_unread_of: None,
        leg_of: Some(Rc::new(move |order: &Rc<Order>| {
            named_leg.filter(|_| order.id == id)
        })),
        worst_fill_of: None,
        extra_entries: None,
        reservation_of: None,
        frozen_max_loss: None,
        auto_stop_max_adverse_move_bps: None,
        auto_stop_loss: false,
    };
    let edit = StopEdit {
        order_id: "otherStop".into(),
        from_price: mirrored(60_800.0),
        to_price: mirrored(60_300.0),
        from_native_size: None,
        to_native_size: None,
        reduce_only: None,
    };
    match decide_stop_edit(&book, other, &edit, AmendMode::Refuse) {
        StopEditDecision::Allow(_) => true,
        StopEditDecision::Refuse(_) => false,
        StopEditDecision::Snap(snap) => panic!("a refuse-mode edit snapped: {snap:?}"),
    }
}

/// `id` is `leg`'s take profit as the venue lists it: not reduce-only, so without its leg it blocks
/// the other leg's stop, and with the leg its row names it does not.
pub fn assert_leg_unblocks_the_other_stop(store: &Store, id: &str, leg: engine::PositionSide) {
    let closer = store.order(id).unwrap_or_else(|| panic!("no row {id}"));
    assert!(!closer.reduce_only, "{id}");
    let price = if leg == engine::PositionSide::Long {
        LONG_TP
    } else {
        SHORT_TP
    };
    assert_eq!((closer.price, closer.remaining), (price, SIZE), "{id}");
    assert!(!allowed(store, closer, leg, false), "{id}: blocked today");
    assert!(allowed(store, closer, leg, true), "{id}: its leg unblocks");
}
