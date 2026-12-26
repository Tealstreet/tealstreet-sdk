//! TEAL-1150, not fixed here: where the Rust side still counts one order more than once. Each test pins
//! today's count beside the right one, so the fix has to change it. The last pins what is already ported. The TypeScript ledger's fix and its
//! arrival-order tests are in `packages/script-api-core/src/order/enforcedRiskReservations.ts`.

use safe_cex_enforced_risk::auto_stop_price;
use safe_cex_enforced_risk::cli_gate::read_store_book;
use safe_cex_enforced_risk::port::TradeRead;
use safe_cex_enforced_risk::reservations::{
    absorb_fills, acknowledge_send, no_reservations, record_fill, reserve_send,
};
use safe_cex_enforced_risk::settings::AccountPolicy;
use safe_cex_enforced_risk::types::{
    AutoStopOptions, AutoStopOrRefused, Book, Order, PositionSide,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::rc::Rc;

fn of<T: DeserializeOwned>(value: Value) -> T {
    serde_json::from_value(value).unwrap()
}

/// A long of `held` from 100 with a buy at 95 that has filled `filled` of 1.
fn resident_book(held: f64, filled: f64) -> Book {
    let entry: Order = of(json!({
        "id": "entry", "status": "open", "symbol": "SYM", "type": "limit", "side": "buy", "price": 95,
        "amount": 1, "filled": filled, "remaining": 1.0 - filled, "reduceOnly": false, "lastUpdate": 0,
        "stopLoss": 80
    }));
    let trade = TradeRead {
        market: of(json!({
            "symbol": "SYM", "base": "BASE", "quote": "USD",
            "precision": { "price": 0.01, "amount": 0.1 }, "takerFee": 0
        })),
        minimum_amount: 0.1,
        reduce_only_market: true,
        balance_in_quote: true,
        adjusted_balance: 1_000.0,
        positions: vec![of(json!({
            "symbol": "SYM", "side": "long", "entryPrice": 100, "contracts": held, "notional": 100.0 * held,
            "extra": { "contractsNative": held }
        }))],
        positions_loaded: true,
        orders: vec![Rc::new(entry)],
        native_remaining: Rc::new(|row: &Rc<Order>| row.remaining),
        reference_price: Some(100.0),
        lot_step: Some(0.1),
        bid: Some(100.0),
        ask: Some(100.0),
        btc_price: None,
    };
    let policy: AccountPolicy = of(json!({
        "kind": "enforced", "maxLoss": { "kind": "amount", "value": 20 }, "bufferBps": 0
    }));
    read_store_book(&trade, "main", policy, None, Vec::new(), 1.0)
}

fn beside_rows(book: &Book) -> f64 {
    book.extra_entries
        .iter()
        .flatten()
        .map(|entry| entry.native_size)
        .sum()
}

fn stop_of(book: &Book) -> f64 {
    match auto_stop_price(book, PositionSide::Long, &AutoStopOptions::default()) {
        AutoStopOrRefused::Price(at) => at.price,
        other => panic!("no auto stop price: {other:?}"),
    }
}

/// The resident's book (`resident_auto_stop.rs`) reserves the resting rows on a new ledger every pass, so
/// what a row shows filled always reads as "the position may not hold it yet" and no venue read ever
/// confirms it. The position holds it too, so a part-filled entry's filled lots count twice until it is done.
#[test]
fn the_resident_counts_a_part_filled_entrys_filled_lots_twice() {
    assert_eq!(beside_rows(&resident_book(2.0, 0.0)), 0.0);

    let part_filled = resident_book(2.4, 0.4);
    let twice = beside_rows(&part_filled);
    assert!((twice - 0.4).abs() < 1e-9, "should be 0, counts {twice}");

    let mut counted_once = part_filled.clone();
    counted_once.extra_entries = None;
    let (first, right) = (stop_of(&part_filled), stop_of(&counted_once));
    assert!(
        first > right,
        "the double count puts the stop nearer: {first} against {right}"
    );
}

/// The ported ledger (`reservations.rs`) has the TypeScript ledger's old behaviour: a fill heard before the
/// answer names its order is never matched to it. No host runs these operations yet.
#[test]
fn the_ledger_counts_an_order_filled_before_its_answer_three_times() {
    let trade =
        json!({ "account": "main", "symbol": "SYM", "leg": "net", "side": "buy", "price": 100 });
    let with = |extra: Value| {
        let mut all = trade.clone();
        all.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        all
    };
    let send = with(json!({
        "sendId": "s0", "clientIds": [], "nativeSize": 1, "marketFilled": true
    }));
    let mut state = reserve_send(&no_reservations(), &of(send)).unwrap();
    let fill = with(json!({ "nativeSize": 1, "orderId": "v0", "heardAt": 1 }));
    state = record_fill(&state, &of(fill), Some(0.0));
    let ack = json!({ "venueOrderIds": ["v0"], "readAfter": 2 });
    state = acknowledge_send(&state, "s0", &of(ack));
    state = absorb_fills(&state, "main", "SYM", &of(json!({ "net": 1 })));

    let pending: f64 = state.sends.iter().map(|r| r.terms.native_size).sum();
    let heard: f64 = state
        .journals
        .iter()
        .flat_map(|journal| &journal.fills)
        .map(|fill| fill.signed_native)
        .sum();
    // beside the position's 1: the send and its own fill, where nothing should be left
    assert_eq!((pending, heard), (1.0, 1.0));
}

/// A market order filled in more parts than the ledger enumerates settles from its fills, as in TypeScript, and stays
/// held while a part of the move is unexplained.
#[test]
fn an_order_filled_in_twenty_parts_settles_from_its_fills() {
    for (side, leg, sign) in [
        ("buy", "net", 1.0),
        ("sell", "net", -1.0),
        ("buy", "long", 1.0),
        ("sell", "short", 1.0),
    ] {
        let trade = |extra: Value| {
            let mut all = json!({
                "account": "main", "symbol": "SYM", "leg": leg, "side": side, "price": 100
            });
            let extra = extra.as_object().unwrap().clone();
            all.as_object_mut().unwrap().extend(extra);
            all
        };
        let send = trade(json!({
            "sendId": "s0", "clientIds": [], "venueOrderIds": ["v0"], "nativeSize": 1, "marketFilled": true
        }));
        let mut state = reserve_send(&no_reservations(), &of(send)).unwrap();
        for part in 0..20 {
            let fill = trade(json!({ "nativeSize": 0.05, "orderId": "v0", "heardAt": part }));
            state = record_fill(&state, &of(fill), Some(0.0));
        }
        // 19 of the parts landed, but not which: every one still counts
        let most = absorb_fills(&state, "main", "SYM", &of(json!({ leg: sign * 0.95 })));
        assert_eq!(most.journals[0].fills.len(), 20, "{side} {leg}");

        let all = absorb_fills(&state, "main", "SYM", &of(json!({ leg: sign })));
        assert!(
            all.sends.is_empty() && all.journals.is_empty(),
            "{side} {leg}"
        );
    }
}
