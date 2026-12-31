//! Functional amend contracts independent of the temporary TypeScript oracle.

use safe_cex_enforced_risk::currency::RiskCurrencyContext;
use safe_cex_enforced_risk::decide_opening_amend;
use safe_cex_enforced_risk::settings::AccountPolicy;
use safe_cex_enforced_risk::types::*;
use serde_json::json;
use std::rc::Rc;

fn book(side: PositionSide) -> Book {
    let long = side == PositionSide::Long;
    let order_side = if long { "buy" } else { "sell" };
    let rows = vec![
        json!({ "id":"entry", "status":"open", "symbol":"SYM", "type":"limit", "side":order_side, "price": if long {95} else {105}, "amount":0.5,"filled":0,"remaining":0.5,"reduceOnly":false,"lastUpdate":0 }),
    ];
    let ctx: RiskCurrencyContext = serde_json::from_value(json!({ "market": {"symbol":"SYM","base":"BASE","quote":"USD","precision":{"price":0.5,"amount":0.25},"takerFee":0},"balanceInQuote":true })).unwrap();
    let policy: AccountPolicy = serde_json::from_value(
        json!({"kind":"enforced","maxLoss":{"kind":"amount","value":20},"bufferBps":0}),
    )
    .unwrap();
    Book {
        ctx,
        policy,
        adjusted_balance: 1000.0,
        positions: Vec::new(),
        positions_loaded: true,
        orders: rows
            .into_iter()
            .map(|row| Rc::new(serde_json::from_value(row).unwrap()))
            .collect(),
        native_remaining: Rc::new(|row: &Rc<Order>| row.remaining),
        reference_price: Some(100.0),
        lot_step: Some(0.25),
        planned_stops: None,
        farthest_brackets: PerSide::default(),
        reduce_only_market: true,
        attached_stop_on_resting: false,
        entry_stop_refused: None,
        partial_stop_minimum: None,
        entry_stop_replacement_of: None,
        bracket_stop_of: Some(Rc::new(|_| Some(None))),
        known_stops_of: None,
        bracket_unread_of: None,
        leg_of: None,
        worst_fill_of: None,
        extra_entries: None,
        reservation_of: None,
        frozen_max_loss: None,
        auto_stop_max_adverse_move_bps: None,
        auto_stop_loss: false,
    }
}

#[test]
fn opening_amend_preserves_identity_keyed_reservation_metadata() {
    for side in [PositionSide::Long, PositionSide::Short] {
        let mut book = book(side);
        book.policy = serde_json::from_value(
            json!({"kind":"enforced","maxLoss":{"kind":"amount","value":5},"bufferBps":0}),
        )
        .unwrap();
        let original = book.orders[0].clone();
        let bracket = if side == PositionSide::Long {
            90.0
        } else {
            110.0
        };
        let matched = original.clone();
        book.bracket_stop_of = Some(Rc::new(move |row| {
            Some(Rc::ptr_eq(row, &matched).then_some(bracket))
        }));
        let matched = original.clone();
        book.known_stops_of = Some(Rc::new(move |row| {
            Rc::ptr_eq(row, &matched).then_some(vec![bracket])
        }));
        let matched = original.clone();
        book.bracket_unread_of = Some(Rc::new(move |row| !Rc::ptr_eq(row, &matched)));
        let amend = OpeningAmend {
            order_id: original.id.clone(),
            to_price: original.price,
            to_native_size: 1.0,
            to_limit_price: None,
            stop_follows_part_fill: false,
        };
        for mode in [AmendMode::Refuse, AmendMode::Snap] {
            assert_eq!(
                decide_opening_amend(&book, &amend, mode),
                OpeningAmendDecision::Allow,
                "{side:?}"
            );
        }
        book.bracket_stop_of = Some(Rc::new(|_| Some(None)));
        book.known_stops_of = None;
        book.bracket_unread_of = None;
        assert_ne!(
            decide_opening_amend(&book, &amend, AmendMode::Refuse),
            OpeningAmendDecision::Allow,
            "stopless control: {side:?}"
        );
    }
}
