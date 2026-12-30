//! TEAL-1404: a waiting entry's own stop, in each exchange's shape, counts for that entry alone. Held 1 at 100, an
//! entry for 1 at 95 with its stop at 90 (mirrored for a short).

use std::rc::Rc;

use safe_cex_enforced_risk::currency::RiskCurrencyContext;
use safe_cex_enforced_risk::read_enforced_risk_budget;
use safe_cex_enforced_risk::settings::AccountPolicy;
use safe_cex_enforced_risk::types::*;
use serde_json::{Value, json};

fn at(side: PositionSide, price: f64) -> f64 {
    if side == PositionSide::Long {
        price
    } else {
        200.0 - price
    }
}

fn row(base: Value, over: Value) -> Value {
    let mut row = base;
    for (key, value) in over.as_object().unwrap() {
        row[key] = value.clone();
    }
    row
}

fn entry(side: PositionSide, over: Value) -> Value {
    let order_side = if side == PositionSide::Long {
        "buy"
    } else {
        "sell"
    };
    row(
        json!({"id":"e","status":"open","symbol":"SYM","type":"limit","side":order_side,"price":at(side, 95.0),"amount":1,"filled":0,"remaining":1,"reduceOnly":false,"lastUpdate":0,"stopLoss":at(side, 90.0)}),
        over,
    )
}

fn stop(side: PositionSide, over: Value) -> Value {
    let order_side = if side == PositionSide::Long {
        "sell"
    } else {
        "buy"
    };
    row(
        json!({"id":"e__stop_loss","status":"open","symbol":"SYM","type":"stop_market","side":order_side,"price":at(side, 90.0),"amount":1,"filled":0,"remaining":1,"reduceOnly":true,"lastUpdate":0}),
        over,
    )
}

fn shapes(side: PositionSide) -> Vec<(&'static str, Vec<Value>)> {
    let named = json!({"parentId":"e"});
    vec![
        (
            "BloFin",
            vec![entry(side, json!({})), stop(side, named.clone())],
        ),
        (
            "Bitrue",
            vec![
                entry(side, json!({})),
                stop(side, json!({"id":"child","parentId":"e"})),
            ],
        ),
        (
            "KuCoin",
            vec![entry(side, json!({})), stop(side, json!({}))],
        ),
        (
            "Bitunix",
            vec![entry(side, json!({})), stop(side, json!({"id":"e__sl"}))],
        ),
        (
            "Phemex",
            vec![
                entry(side, json!({})),
                stop(side, json!({"parentId":"e","reduceOnly":false,"amount":0})),
            ],
        ),
        (
            "cancelling",
            vec![
                entry(side, json!({"status":"canceling"})),
                stop(side, named),
            ],
        ),
    ]
}

fn loss(side: PositionSide, rows: Vec<Value>, open: bool) -> f64 {
    loss_with(side, rows, open, None).expect("readable")
}

fn loss_with(side: PositionSide, rows: Vec<Value>, open: bool, record: Option<f64>) -> Option<f64> {
    let ctx: RiskCurrencyContext = serde_json::from_value(json!({"market":{"symbol":"SYM","base":"BASE","quote":"USD","precision":{"price":0.5,"amount":0.25},"takerFee":0},"balanceInQuote":true})).unwrap();
    let policy: AccountPolicy = serde_json::from_value(
        json!({"kind":"enforced","maxLoss":{"kind":"amount","value":50},"bufferBps":0}),
    )
    .unwrap();
    let positions = if open {
        vec![serde_json::from_value(json!({"symbol":"SYM","side":side,"entryPrice":100,"contracts":1,"notional":100,"extra":{"contractsNative":1}})).unwrap()]
    } else {
        vec![]
    };
    let book = Book {
        ctx,
        policy,
        adjusted_balance: 1000.0,
        positions,
        positions_loaded: true,
        orders: rows
            .into_iter()
            .map(|row| Rc::new(serde_json::from_value(row).unwrap()))
            .collect(),
        native_remaining: Rc::new(|row: &Rc<Order>| row.remaining),
        reference_price: Some(100.0),
        lot_step: Some(0.25),
        planned_stops: None,
        farthest_brackets: match side {
            PositionSide::Long => PerSide {
                long: record,
                short: None,
            },
            PositionSide::Short => PerSide {
                long: None,
                short: record,
            },
        },
        reduce_only_market: true,
        attached_stop_on_resting: true,
        entry_stop_refused: None,
        entry_stop_replacement_of: None,
        bracket_stop_of: None,
        known_stops_of: None,
        bracket_unread_of: None,
        leg_of: None,
        worst_fill_of: None,
        extra_entries: None,
        reservation_of: None,
        frozen_max_loss: None,
        auto_stop_max_adverse_move_bps: None,
        auto_stop_loss: false,
    };
    read_enforced_risk_budget(&book, side, None, None).map(|budget| budget.committed_loss)
}

#[test]
fn a_waiting_entrys_stop_counts_for_its_own_order_alone() {
    for side in [PositionSide::Long, PositionSide::Short] {
        for (name, rows) in shapes(side) {
            assert_eq!(loss(side, rows, true), f64::INFINITY, "{name} {side:?}");
        }
    }
}

#[test]
fn it_changes_nothing_for_its_entry_nor_beside_the_positions_own_stop() {
    for side in [PositionSide::Long, PositionSide::Short] {
        let own = || {
            stop(
                side,
                json!({"id":"own","price":at(side, 85.0),"amount":0,"remaining":0}),
            )
        };
        let plain = || entry(side, json!({}));
        let (flat, beside) = (
            loss(side, vec![plain()], false),
            loss(side, vec![plain(), own()], true),
        );
        assert!(flat.is_finite() && beside.is_finite());
        for (name, rows) in shapes(side) {
            assert_eq!(loss(side, rows.clone(), false), flat, "{name} {side:?}");
            let rows = rows.into_iter().chain([own()]).collect();
            assert_eq!(loss(side, rows, true), beside, "{name} {side:?}");
        }
    }
}

#[test]
fn a_waiting_entry_is_priced_no_nearer_than_the_stop_listed_for_it() {
    for side in [PositionSide::Long, PositionSide::Short] {
        let own = stop(
            side,
            json!({"id":"own","price":at(side, 85.0),"amount":0,"remaining":0}),
        );
        let mut unread = entry(side, json!({}));
        unread.as_object_mut().unwrap().remove("stopLoss");
        let far = stop(side, json!({"price":at(side, 70.0)}));
        let known = entry(side, json!({"stopLoss":at(side, 70.0)}));
        let expected = loss(side, vec![known, own.clone()], true);
        let rows = vec![unread, far.clone(), own.clone()];
        let record = Some(at(side, 90.0));
        assert_eq!(loss_with(side, rows.clone(), true, record), Some(expected));
        assert_eq!(loss_with(side, rows.clone(), true, None), Some(expected));
        let mut cancelling = rows;
        cancelling[1]["status"] = json!("canceling");
        assert_eq!(loss_with(side, cancelling, true, None), None);
        let nearer_row = vec![entry(side, json!({})), far, own];
        assert_eq!(loss(side, nearer_row, true), expected);
    }
}

#[test]
fn a_filled_entrys_stop_is_the_positions() {
    for side in [PositionSide::Long, PositionSide::Short] {
        let own = json!({"id":"t__stop_loss","parentId":"e","extra":{"stopScope":"standalone"}});
        assert!(loss(side, vec![stop(side, own)], true).is_finite());
    }
}
