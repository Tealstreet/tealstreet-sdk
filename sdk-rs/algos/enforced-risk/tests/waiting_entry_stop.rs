//! TEAL-1404: a waiting entry's own stop, in each exchange's shape, counts for that entry alone. Held 1 at 100, an
//! entry for 1 at 95 with its stop at 90 (mirrored for a short).

use std::rc::Rc;

use safe_cex_enforced_risk::currency::RiskCurrencyContext;
use safe_cex_enforced_risk::settings::AccountPolicy;
use safe_cex_enforced_risk::types::*;
use safe_cex_enforced_risk::{decide_opening_amend, decide_stop_edit, read_enforced_risk_budget};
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
    let book = book(side, rows, open, record, 50.0);
    read_enforced_risk_budget(&book, side, None, None).map(|budget| budget.committed_loss)
}

fn book(
    side: PositionSide,
    rows: Vec<Value>,
    open: bool,
    record: Option<f64>,
    max_loss: f64,
) -> Book {
    let ctx: RiskCurrencyContext = serde_json::from_value(json!({"market":{"symbol":"SYM","base":"BASE","quote":"USD","precision":{"price":0.5,"amount":0.25},"takerFee":0},"balanceInQuote":true})).unwrap();
    let policy: AccountPolicy = serde_json::from_value(
        json!({"kind":"enforced","maxLoss":{"kind":"amount","value":max_loss},"bufferBps":0}),
    )
    .unwrap();
    let positions = if open {
        vec![serde_json::from_value(json!({"symbol":"SYM","side":side,"entryPrice":100,"contracts":1,"notional":100,"extra":{"contractsNative":1}})).unwrap()]
    } else {
        vec![]
    };
    Book {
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
        partial_stop_minimum: None,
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
    }
}

fn edit(side: PositionSide, id: &Value, to: f64) -> StopEdit {
    StopEdit {
        order_id: id.as_str().unwrap().into(),
        from_price: at(side, 90.0),
        to_price: at(side, to),
        from_native_size: None,
        to_native_size: None,
        reduce_only: Some(true),
    }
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
fn it_counts_once_while_it_is_being_edited() {
    for side in [PositionSide::Long, PositionSide::Short] {
        let own = stop(
            side,
            json!({"id":"own","price":at(side, 60.0),"amount":0,"remaining":0}),
        );
        for (name, rows) in shapes(side).into_iter().take(5) {
            let farther = edit(side, &rows[1]["id"], 70.0);
            let beside: Vec<_> = rows.iter().cloned().chain([own.clone()]).collect();
            let mut unread = beside.clone();
            unread[0].as_object_mut().unwrap().remove("stopLoss");
            // 40 for the position and 25 for the entry; counted as the position's too it would be 10 less
            for (rows, max, passes) in [
                (&beside, 60.0, false),
                (&beside, 80.0, true),
                (&unread, 60.0, false),
                (&unread, 66.0, true),
            ] {
                let book = book(side, rows.clone(), true, None, max);
                let decision = decide_stop_edit(&book, side, &farther, AmendMode::Refuse);
                assert_eq!(
                    matches!(decision, StopEditDecision::Allow(_)),
                    passes,
                    "{name} {side:?} at {max}"
                );
            }
            let alone = book(side, rows.clone(), true, None, 1000.0);
            assert!(
                matches!(
                    decide_stop_edit(&alone, side, &farther, AmendMode::Refuse),
                    StopEditDecision::Refuse(_)
                ),
                "{name} {side:?}"
            );
            let nearer = edit(side, &rows[1]["id"], 91.0);
            assert!(
                matches!(
                    decide_stop_edit(&alone, side, &nearer, AmendMode::Refuse),
                    StopEditDecision::Allow(_)
                ),
                "{name} {side:?}"
            );
        }
    }
}

#[test]
fn with_a_limit_of_its_own_it_is_priced_there_and_can_still_move_nearer() {
    for side in [PositionSide::Long, PositionSide::Short] {
        let own = stop(
            side,
            json!({"id":"own","price":at(side, 60.0),"amount":0,"remaining":0}),
        );
        let limited = json!({"extra":{"conditionalOrderPrice":at(side, 80.0)}});
        let rows = vec![entry(side, json!({})), stop(side, limited), own.clone()];
        let mut unread = rows.clone();
        unread[0].as_object_mut().unwrap().remove("stopLoss");
        let priced = entry(side, json!({"stopLoss":at(side, 80.0)}));
        assert_eq!(
            loss(side, unread, true),
            loss(side, vec![priced, own], true)
        );
        let book = book(side, rows, true, None, 1000.0);
        for (to, passes) in [(91.0, true), (85.0, true), (75.0, false)] {
            let edit = edit(side, &json!("e__stop_loss"), to);
            let decision = decide_stop_edit(&book, side, &edit, AmendMode::Refuse);
            assert_eq!(
                matches!(decision, StopEditDecision::Allow(_)),
                passes,
                "{side:?} to {to}"
            );
        }
    }
}

#[test]
fn it_is_no_proof_that_it_follows_a_bigger_size() {
    for side in [PositionSide::Long, PositionSide::Short] {
        let mut unread = entry(side, json!({}));
        unread.as_object_mut().unwrap().remove("stopLoss");
        let book = book(side, vec![unread, stop(side, json!({}))], false, None, 50.0);
        let amend = |to_native_size: f64| {
            let amend = OpeningAmend {
                order_id: "e".into(),
                to_price: at(side, 95.0),
                to_native_size,
                to_limit_price: None,
                stop_follows_part_fill: false,
            };
            decide_opening_amend(&book, &amend, AmendMode::Refuse)
        };
        assert!(matches!(
            amend(1.5),
            OpeningAmendDecision::Refuse(refuse)
                if refuse.reason
                    == OpeningAmendRefusal::Amend(OpeningAmendOrderRefusal::StopCoversLess)
                    && refuse.message.contains("would cover the new size")
        ));
        assert_eq!(amend(0.5), OpeningAmendDecision::Allow);
    }
}

#[test]
fn it_keeps_its_own_size() {
    let sized = |side, size: f64| stop(side, json!({"amount":size,"remaining":size}));
    for side in [PositionSide::Long, PositionSide::Short] {
        let mut unread = entry(side, json!({}));
        unread.as_object_mut().unwrap().remove("stopLoss");
        for waiting in [entry(side, json!({})), unread] {
            assert_eq!(
                loss(side, vec![waiting.clone(), sized(side, 0.5)], false),
                f64::INFINITY
            );
            let grow = |size: f64, waiting: &Value| {
                let rows = vec![waiting.clone(), sized(side, size)];
                let amend = OpeningAmend {
                    order_id: "e".into(),
                    to_price: at(side, 95.0),
                    to_native_size: 1.5,
                    to_limit_price: None,
                    stop_follows_part_fill: false,
                };
                let book = book(side, rows, false, None, 50.0);
                decide_opening_amend(&book, &amend, AmendMode::Refuse)
                    == OpeningAmendDecision::Allow
            };
            let partly = row(waiting.clone(), json!({"filled":0.5,"amount":1.5}));
            // its row alone does not say what the bigger order's stop is
            let named = waiting.get("stopLoss").is_some();
            assert!(!grow(1.0, &waiting) && grow(1.5, &waiting) == named && !grow(1.5, &partly));
            let decide = |listed: f64, to: f64, size: f64| {
                let edit = StopEdit {
                    from_native_size: Some(StopSize::Native(listed)),
                    to_native_size: Some(StopSize::Native(size)),
                    ..edit(side, &json!("e__stop_loss"), to)
                };
                let rows = vec![waiting.clone(), sized(side, listed)];
                let book = book(side, rows, false, None, 20.0);
                decide_stop_edit(&book, side, &edit, AmendMode::Refuse)
            };
            for to in [85.0, 90.0, 91.0] {
                assert!(matches!(
                    decide(1.0, to, 0.5),
                    StopEditDecision::Refuse(refuse) if refuse.reason == StopEditRefusal::StopCoversLess
                ));
            }
            for (listed, size) in [(1.0, 1.0), (1.0, 1.5), (2.0, 1.0), (0.5, 0.5), (0.5, 0.75)] {
                for to in [90.0, 91.0] {
                    assert!(
                        matches!(decide(listed, to, size), StopEditDecision::Allow(_)),
                        "{side:?} {listed} to {size} at {to}"
                    );
                }
            }
            assert!(matches!(
                decide(1.0, 70.0, 1.5),
                StopEditDecision::Refuse(_)
            ));
        }
    }
}

#[test]
fn one_that_is_part_of_its_order_follows_its_size() {
    // Bybit, Bitget and ApeX, then BloFin; Weex, not checked on the exchange; then orders of their own
    let rows = [
        (
            json!({"parentId":"e","reduceOnly":false,"extra":{"stopScope":"position"}}),
            true,
        ),
        (json!({"parentId":"e","reduceOnly":false}), true),
        (json!({"parentId":"e"}), true),
        (json!({"id":"e__sl","parentId":"e"}), false),
        (json!({"id":"child","parentId":"e"}), false),
        (json!({"id":"t__stop_loss","parentId":"e"}), false),
        (json!({}), false),
    ];
    for side in [PositionSide::Long, PositionSide::Short] {
        let own = stop(
            side,
            json!({"id":"own","price":at(side, 85.0),"amount":0,"remaining":0}),
        );
        let mut unread = entry(side, json!({}));
        unread.as_object_mut().unwrap().remove("stopLoss");
        for (waiting, named) in [(entry(side, json!({})), true), (unread, false)] {
            for (shape, follows) in &rows {
                let follows = &(*follows && named);
                let allowed =
                    |waiting: Value, more: Option<Value>, size: f64, unread: bool, proven: bool| {
                        let open = more.is_some() && !unread;
                        let orders = [waiting, stop(side, shape.clone())];
                        let orders = orders.into_iter().chain(more).collect();
                        let amend = OpeningAmend {
                            order_id: "e".into(),
                            to_price: at(side, 95.0),
                            to_native_size: size,
                            to_limit_price: None,
                            stop_follows_part_fill: proven,
                        };
                        let mut book = book(side, orders, open, None, 100.0);
                        if unread {
                            let last = Rc::make_mut(book.orders.last_mut().unwrap());
                            (last.amount, last.remaining) = (f64::NAN, f64::NAN);
                        }
                        match decide_opening_amend(&book, &amend, AmendMode::Refuse) {
                            OpeningAmendDecision::Allow => true,
                            OpeningAmendDecision::Refuse(refuse) => {
                                let less = OpeningAmendRefusal::Amend(
                                    OpeningAmendOrderRefusal::StopCoversLess,
                                );
                                assert_eq!(refuse.reason, less);
                                false
                            }
                            cap => panic!("{cap:?}"),
                        }
                    };
                let name = format!("{side:?} {shape}");
                assert_eq!(
                    allowed(waiting.clone(), None, 1.5, false, false),
                    *follows,
                    "{name}"
                );
                let partly = row(waiting.clone(), json!({"amount":1.5,"filled":0.5}));
                assert!(
                    !allowed(partly.clone(), Some(own.clone()), 1.25, false, false),
                    "{name}"
                );
                // unless the host knows better
                assert_eq!(
                    allowed(partly, Some(own.clone()), 1.25, false, true),
                    *follows,
                    "{name}"
                );
                // another stop of the order, whose size cannot be read
                let unread = stop(side, json!({"id":"other","parentId":"e"}));
                assert!(
                    !allowed(waiting.clone(), Some(unread), 1.5, true, false),
                    "{name}"
                );
            }
        }
    }
}

#[test]
fn a_bigger_order_needs_its_own_word_its_reservation_or_the_saved_record_too() {
    // [the order names its stop, its reservation, the saved record, allowed with a row that covers the size, with one that
    // is part of the order, with BloFin's]
    let cases = [
        (false, None, None, [false, false, false]),
        (false, None, Some(92.0), [true, false, false]),
        (false, None, Some(80.0), [false, false, false]),
        (false, Some(None), None, [false, false, false]),
        (false, Some(None), Some(92.0), [false, false, false]),
        (false, Some(None), Some(80.0), [false, false, false]),
        (false, Some(Some(90.0)), None, [true, true, true]),
        (false, Some(Some(90.0)), Some(92.0), [true, true, true]),
        (false, Some(Some(90.0)), Some(80.0), [true, true, true]),
        (true, None, None, [true, true, true]),
        (true, None, Some(80.0), [true, true, true]),
        (true, Some(None), None, [false, false, false]),
        (true, Some(Some(90.0)), Some(80.0), [true, true, true]),
    ];
    let covers = json!({"id":"child","parentId":"e","amount":1.5,"remaining":1.5});
    let shapes = [
        covers.clone(),
        json!({"parentId":"e","reduceOnly":false}),
        json!({"parentId":"e"}),
    ];
    for side in [PositionSide::Long, PositionSide::Short] {
        let allowed = |named: bool,
                       reserved: Option<Option<f64>>,
                       record: Option<f64>,
                       over: &Value| {
            let mut waiting = entry(side, json!({}));
            if !named {
                waiting.as_object_mut().unwrap().remove("stopLoss");
            }
            let rows = vec![waiting, stop(side, over.clone())];
            let mut book = book(side, rows, false, record.map(|price| at(side, price)), 14.0);
            if let Some(reserved) = reserved {
                let level = reserved.map(|price| at(side, price));
                book.bracket_stop_of = Some(Rc::new(move |_: &Rc<Order>| Some(level)));
            }
            let amend = OpeningAmend {
                order_id: "e".into(),
                to_price: at(side, 95.0),
                to_native_size: 1.5,
                to_limit_price: None,
                stop_follows_part_fill: false,
            };
            match decide_opening_amend(&book, &amend, AmendMode::Refuse) {
                OpeningAmendDecision::Allow => true,
                OpeningAmendDecision::Refuse(refuse) => {
                    // its stop is what is not confirmed, unless its reservation says it has none or its row alone is too far
                    if reserved.is_none() && over.get("price").is_none() {
                        assert_eq!(
                            refuse.reason,
                            OpeningAmendRefusal::Amend(OpeningAmendOrderRefusal::StopCoversLess)
                        );
                        assert!(refuse.message.contains("would cover the new size"));
                    }
                    false
                }
                cap => panic!("{cap:?}"),
            }
        };
        for (named, reserved, record, expected) in cases {
            let decided = shapes
                .each_ref()
                .map(|over| allowed(named, reserved, record, over));
            assert_eq!(
                decided, expected,
                "{side:?} {named} {reserved:?} {record:?}"
            );
        }
        // the farther of the record and the stop row counts
        let far = row(covers.clone(), json!({"price":at(side, 80.0)}));
        assert!(!allowed(false, None, Some(92.0), &far));
    }
}

#[test]
fn a_bigger_order_names_another_one_whose_stop_is_not_known() {
    for side in [PositionSide::Long, PositionSide::Short] {
        let sized = |id: &str, parent: &str| {
            stop(
                side,
                json!({"id":id,"parentId":parent,"amount":1.5,"remaining":1.5}),
            )
        };
        let mut other = entry(side, json!({"id":"o"}));
        other.as_object_mut().unwrap().remove("stopLoss");
        let rows = vec![
            entry(side, json!({})),
            sized("child", "e"),
            other,
            sized("other", "o"),
        ];
        let amend = OpeningAmend {
            order_id: "e".into(),
            to_price: at(side, 95.0),
            to_native_size: 1.5,
            to_limit_price: None,
            stop_follows_part_fill: false,
        };
        let book = book(side, rows, false, None, 50.0);
        let OpeningAmendDecision::Refuse(refuse) =
            decide_opening_amend(&book, &amend, AmendMode::Refuse)
        else {
            panic!("expected a refusal");
        };
        assert_eq!(
            refuse.reason,
            OpeningAmendRefusal::Risk(Refusal::UnknownBracket)
        );
        let named = refuse.unknown_bracket_entries.unwrap();
        assert_eq!(named.len(), 1);
        assert_eq!(named[0].order_id.as_deref(), Some("o"));
    }
}

#[test]
fn one_listed_at_size_0_covers_a_partly_filled_order_only_where_that_is_known() {
    for side in [PositionSide::Long, PositionSide::Short] {
        let own = stop(
            side,
            json!({"id":"own","price":at(side, 85.0),"amount":0,"remaining":0}),
        );
        let allowed = |over: Value, filled: f64, proven: bool| {
            let waiting = entry(side, json!({"amount":1.0 + filled,"filled":filled}));
            let mut rows = vec![waiting, stop(side, over)];
            if filled > 0.0 {
                rows.push(own.clone());
            }
            let amend = OpeningAmend {
                order_id: "e".into(),
                to_price: at(side, 95.0),
                to_native_size: 1.25,
                to_limit_price: None,
                stop_follows_part_fill: proven,
            };
            let book = book(side, rows, filled > 0.0, None, 100.0);
            decide_opening_amend(&book, &amend, AmendMode::Refuse) == OpeningAmendDecision::Allow
        };
        let zero = json!({"parentId":"e","reduceOnly":false,"amount":0});
        assert!(allowed(zero.clone(), 0.0, false));
        assert!(!allowed(zero.clone(), 0.5, false));
        assert!(allowed(zero, 0.5, true));
        assert!(allowed(json!({"parentId":"e","close":true}), 0.5, false));
    }
}

#[test]
fn it_can_be_moved_once_its_order_is_partly_filled() {
    for side in [PositionSide::Long, PositionSide::Short] {
        let partly = entry(side, json!({"amount":1.5,"filled":0.5}));
        let own = stop(
            side,
            json!({"id":"own","price":at(side, 85.0),"amount":0,"remaining":0}),
        );
        for size in [1.0, 1.5] {
            let leg = stop(side, json!({"amount":size,"remaining":size}));
            let rows = vec![partly.clone(), leg, own.clone()];
            for (to, max, passes) in [(91.0, 5.0, true), (88.0, 200.0, true), (50.0, 30.0, false)] {
                let book = book(side, rows.clone(), true, None, max);
                let edit = edit(side, &json!("e__stop_loss"), to);
                assert_eq!(
                    matches!(
                        decide_stop_edit(&book, side, &edit, AmendMode::Refuse),
                        StopEditDecision::Allow(_)
                    ),
                    passes,
                    "{side:?} to {to}"
                );
            }
        }
    }
}

#[test]
fn a_filled_entrys_stop_is_the_positions() {
    for side in [PositionSide::Long, PositionSide::Short] {
        let own = json!({"id":"t__stop_loss","parentId":"e","extra":{"stopScope":"standalone"}});
        assert!(loss(side, vec![stop(side, own.clone())], true).is_finite());
        // still named by an entry the list has not dropped yet
        let rows = vec![entry(side, json!({})), stop(side, own)];
        assert!(loss(side, rows, true).is_finite());
    }
}
