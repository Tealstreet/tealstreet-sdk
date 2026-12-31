//! Functional amend contracts independent of the temporary TypeScript oracle.

use safe_cex_enforced_risk::currency::RiskCurrencyContext;
use safe_cex_enforced_risk::settings::AccountPolicy;
use safe_cex_enforced_risk::types::*;
use safe_cex_enforced_risk::{decide_opening_amend, decide_stop_edit, read_enforced_risk_budget};
use serde_json::json;
use std::rc::Rc;

fn book(side: PositionSide, entry: bool) -> Book {
    let long = side == PositionSide::Long;
    let order_side = if long { "buy" } else { "sell" };
    let exit_side = if long { "sell" } else { "buy" };
    let mut rows = vec![
        json!({ "id":"stop", "status":"open", "symbol":"SYM", "type":"stop_market", "side":exit_side, "price": if long {90} else {110}, "amount":0,"filled":0,"remaining":0,"reduceOnly":true,"lastUpdate":0 }),
    ];
    if entry {
        rows.push(json!({ "id":"entry", "status":"open", "symbol":"SYM", "type":"limit", "side":order_side, "price": if long {95} else {105}, "amount":0.5,"filled":0,"remaining":0.5,"reduceOnly":false,"lastUpdate":0 }));
    }
    let ctx: RiskCurrencyContext = serde_json::from_value(json!({ "market": {"symbol":"SYM","base":"BASE","quote":"USD","precision":{"price":0.5,"amount":0.25},"takerFee":0},"balanceInQuote":true })).unwrap();
    let policy: AccountPolicy = serde_json::from_value(
        json!({"kind":"enforced","maxLoss":{"kind":"amount","value":20},"bufferBps":0}),
    )
    .unwrap();
    Book {
        ctx,policy,adjusted_balance:1000.0,
        positions:vec![serde_json::from_value(json!({"symbol":"SYM","side":side,"entryPrice":100,"contracts":1,"notional":100,"extra":{"contractsNative":1}})).unwrap()],
        positions_loaded:true,
        orders:rows.into_iter().map(|row| Rc::new(serde_json::from_value(row).unwrap())).collect(),
        native_remaining:Rc::new(|row: &Rc<Order>| row.remaining), reference_price:Some(100.0),lot_step:Some(0.25),planned_stops:None,farthest_brackets:PerSide::default(),reduce_only_market:true,attached_stop_on_resting:false,entry_stop_refused:None,partial_stop_minimum:None,entry_stop_replacement_of:None,bracket_stop_of:Some(Rc::new(|_| Some(None))),known_stops_of:None,bracket_unread_of:None,leg_of:None,worst_fill_of:None,extra_entries:None,reservation_of:None,frozen_max_loss:None,auto_stop_max_adverse_move_bps:None,auto_stop_loss:false,
    }
}

fn edit(side: PositionSide, to: f64) -> StopEdit {
    StopEdit {
        order_id: "stop".into(),
        from_price: if side == PositionSide::Long {
            90.0
        } else {
            110.0
        },
        to_price: if side == PositionSide::Long {
            to
        } else {
            200.0 - to
        },
        from_native_size: None,
        to_native_size: None,
        reduce_only: Some(true),
    }
}

#[test]
fn farther_snaps_but_a_closer_stranding_an_entry_does_not_pass() {
    for side in [PositionSide::Long, PositionSide::Short] {
        let plain = book(side, false);
        let decision = decide_stop_edit(&plain, side, &edit(side, 70.0), AmendMode::Snap);
        assert!(
            matches!(decision,StopEditDecision::Snap(snap) if snap.price==if side==PositionSide::Long {80.0} else {120.0})
        );
        let resting = book(side, true);
        assert!(
            matches!(decide_stop_edit(&resting,side,&edit(side,96.0),AmendMode::Refuse),StopEditDecision::Refuse(refuse) if refuse.reason==StopEditRefusal::BeyondLastStop)
        );
        let close = decide_stop_edit(&resting, side, &edit(side, 100.0), AmendMode::Refuse);
        assert!(
            matches!(close,StopEditDecision::Allow(StopEditAllow { warning:Some(warning) }) if warning.entries.len()==1 && warning.entries[0].order_id.as_deref()==Some("entry"))
        );
    }
}

#[test]
fn teal_493_a_closer_stop_limit_left_on_the_wrong_side_of_its_limit_changes_nothing() {
    for side in [PositionSide::Long, PositionSide::Short] {
        let long = side == PositionSide::Long;
        let mut resting = book(side, true);
        // a sell stop at 90 limited at 99 rests above the market once fired: it protects nothing at 90, 93 or 96
        let mut row = (*resting.orders[0]).clone();
        row.extra = Some(OrderExtra {
            stop_scope: None,
            conditional_order_price: Some(if long { 99.0 } else { 101.0 }),
            filled_in_placement_units: None,
        });
        resting.orders[0] = Rc::new(row);
        for to in [93.0, 96.0] {
            for mode in [AmendMode::Refuse, AmendMode::Snap] {
                assert!(
                    matches!(
                        decide_stop_edit(&resting, side, &edit(side, to), mode),
                        StopEditDecision::Allow(_)
                    ),
                    "{side:?} to {to}"
                );
            }
        }
    }
}

type Row<'a> = (&'a str, f64, f64, Option<f64>);

/// A stop-edit property book, long at 60,000 and its mirror around 60,000: max loss 20, stops `(id, trigger, size, limit)`
/// (size 0 whole), entries `(id, price, size, bracket)`, one stopless entry known to carry none.
fn property_book(
    side: PositionSide,
    held: f64,
    stops: &[Row<'_>],
    entries: &[Row<'_>],
    record: f64,
    stopless: &'static str,
) -> Book {
    let long = side == PositionSide::Long;
    let at = |x: f64| if long { x } else { 120_000.0 - x };
    let (entry_side, exit_side) = if long {
        ("buy", "sell")
    } else {
        ("sell", "buy")
    };
    let row = |(id, price, amount, extra): &Row<'_>, stop: bool| {
        let (kind, side) = if stop {
            ("stop_market", exit_side)
        } else {
            ("limit", entry_side)
        };
        let mut row = json!({ "id":id, "status":"open", "symbol":"SYM", "type":kind, "side":side, "price":at(*price), "amount":amount,"filled":0,"remaining":amount,"reduceOnly":stop,"lastUpdate":0 });
        match (extra, stop) {
            (Some(limit), true) => row["extra"] = json!({ "conditionalOrderPrice": at(*limit) }),
            (Some(bracket), false) => row["stopLoss"] = json!(at(*bracket)),
            _ => {}
        }
        Rc::new(serde_json::from_value(row).unwrap())
    };
    let orders = stops
        .iter()
        .map(|stop| row(stop, true))
        .chain(entries.iter().map(|entry| row(entry, false)))
        .collect();
    let ctx: RiskCurrencyContext = serde_json::from_value(json!({ "market": {"symbol":"SYM","base":"BTC","quote":"USDT","precision":{"price":0.01,"amount":0.001},"takerFee":0.0005},"balanceInQuote":true })).unwrap();
    let policy: AccountPolicy = serde_json::from_value(
        json!({"kind":"enforced","maxLoss":{"kind":"amount","value":20},"bufferBps":5}),
    )
    .unwrap();
    Book {
        ctx,policy,adjusted_balance:10_000.0,
        positions:vec![serde_json::from_value(json!({"symbol":"SYM","side":side,"entryPrice":60_000,"contracts":held,"notional":held * 60_000.0,"extra":{"contractsNative":held}})).unwrap()],
        positions_loaded:true,
        orders,
        native_remaining:Rc::new(|row: &Rc<Order>| row.remaining), reference_price:Some(60_000.0),lot_step:Some(0.001),planned_stops:None,
        farthest_brackets:if long { PerSide { long: Some(record), short: None } } else { PerSide { long: None, short: Some(at(record)) } },
        reduce_only_market:true,attached_stop_on_resting:false,entry_stop_refused:None,partial_stop_minimum:None,entry_stop_replacement_of:None,
        bracket_stop_of:Some(Rc::new(move |row: &Rc<Order>| if row.id == stopless { Some(None) } else { None })),
        known_stops_of:None,bracket_unread_of:None,leg_of:None,worst_fill_of:None,extra_entries:None,reservation_of:None,frozen_max_loss:None,auto_stop_max_adverse_move_bps:None,auto_stop_loss:false,
    }
}

/// The stop-edit property's run 70 (seed 2,100,001), long 0.016.
fn run_70_book(side: PositionSide) -> Book {
    property_book(
        side,
        0.016,
        &[
            ("full", 59_777.0, 0.0, Some(59_794.0)),
            ("far", 57_715.0, 0.0, None),
            ("wrong", 59_863.0, 0.006, Some(59_864.0)),
        ],
        &[
            ("e2", 59_777.0, 0.002, Some(58_464.75)),
            ("e1", 56_757.5, 0.028, None),
        ],
        58_464.75,
        "e1",
    )
}

#[test]
fn teal_493_a_farther_stop_limit_is_never_offered_a_price_past_its_limit() {
    // The stop-edit property's run 1,158 (seed 77,005,001), on master too: the max-loss search offered 55,947.26, past
    // the limit at 57,216.25, where the stop protects nothing and the edit refuses
    for side in [PositionSide::Long, PositionSide::Short] {
        let long = side == PositionSide::Long;
        let at = |x: f64| if long { x } else { 120_000.0 - x };
        let book = property_book(
            side,
            0.005,
            &[
                ("full", 59_122.0, 0.002, None),
                ("sized", 58_485.25, 0.012, None),
                ("sized2", 59_990.25, 0.015, Some(57_216.25)),
            ],
            &[("e1", 59_145.5, 0.009, None)],
            59_122.0,
            "e1",
        );
        let edit = StopEdit {
            order_id: "sized2".into(),
            from_price: at(59_990.25),
            to_price: at(58_485.25),
            from_native_size: Some(StopSize::Native(0.015)),
            to_native_size: Some(StopSize::Native(0.015)),
            reduce_only: Some(true),
        };
        let past_limit = |price: f64| {
            if long {
                price < 57_216.25
            } else {
                price > at(57_216.25)
            }
        };
        let offered = match decide_stop_edit(&book, side, &edit, AmendMode::Refuse) {
            StopEditDecision::Refuse(refuse) => refuse.max_loss_price,
            other => panic!("{side:?}: {other:?}"),
        };
        let snapped = match decide_stop_edit(&book, side, &edit, AmendMode::Snap) {
            StopEditDecision::Snap(snap) => Some(snap.price),
            _ => None,
        };
        for price in offered.into_iter().chain(snapped) {
            assert!(!past_limit(price), "{side:?} offered {price}");
            let at_offer = StopEdit {
                to_price: price,
                ..edit.clone()
            };
            assert!(
                matches!(
                    decide_stop_edit(&book, side, &at_offer, AmendMode::Refuse),
                    StopEditDecision::Allow(_)
                ),
                "{side:?} {price}"
            );
        }
    }
}

#[test]
fn teal_493_a_stop_limit_across_its_limit_beside_a_stranded_entry_stays_refused() {
    // Moving either stop-limit across its limit is safe, but the strict count over-reads the floor before, and the listing
    // cannot prove it: the stopless buy, already left beyond every stop, may fill in part.
    for side in [PositionSide::Long, PositionSide::Short] {
        let long = side == PositionSide::Long;
        let at = |x: f64| if long { x } else { 120_000.0 - x };
        let book = run_70_book(side);
        let edits = [
            ("wrong", 59_863.0, 59_874.0, StopSize::Native(0.006)),
            ("full", 59_777.0, 59_990.0, StopSize::Whole),
        ];
        for (id, from, to, size) in edits {
            let edit = StopEdit {
                order_id: id.into(),
                from_price: at(from),
                to_price: at(to),
                from_native_size: Some(size),
                to_native_size: Some(size),
                reduce_only: Some(true),
            };
            assert_refused_across_its_limit(&book, side, &edit);
        }
    }
}

#[test]
fn teal_493_a_sized_stop_limit_across_its_limit_may_not_unbound_the_trade() {
    // Every size is one lot, so nothing fills in part. Before, once `e2` fills, its whole bracket closes `e` too. After,
    // the two sized stops flatten the trade first, that bracket goes with it, and `e` fills with nothing to close it.
    for side in [PositionSide::Long, PositionSide::Short] {
        let long = side == PositionSide::Long;
        let at = |x: f64| if long { x } else { 120_000.0 - x };
        let mut book = property_book(
            side,
            0.001,
            &[
                ("s1", 59_200.0, 0.001, None),
                ("edited", 59_100.0, 0.001, Some(59_250.0)),
            ],
            &[
                ("e2", 59_500.0, 0.001, Some(57_000.0)),
                ("e", 58_000.0, 0.001, None),
            ],
            57_000.0,
            "e",
        );
        book.policy = serde_json::from_value(
            json!({"kind":"enforced","maxLoss":{"kind":"amount","value":2},"bufferBps":5}),
        )
        .unwrap();
        let edit = StopEdit {
            order_id: "edited".into(),
            from_price: at(59_100.0),
            to_price: at(59_400.0),
            from_native_size: Some(StopSize::Native(0.001)),
            to_native_size: Some(StopSize::Native(0.001)),
            reduce_only: Some(true),
        };
        assert_refused_across_its_limit(&book, side, &edit);
    }
}

fn assert_refused_across_its_limit(book: &Book, side: PositionSide, edit: &StopEdit) {
    let refused = decide_stop_edit(book, side, edit, AmendMode::Refuse);
    assert!(
        matches!(&refused, StopEditDecision::Refuse(refuse) if refuse.reason == StopEditRefusal::ExceedsMaxLoss),
        "{side:?} {}: {refused:?}",
        edit.order_id
    );
    let snapped = decide_stop_edit(book, side, edit, AmendMode::Snap);
    assert!(
        !matches!(snapped, StopEditDecision::Allow(_)),
        "{side:?} {}: {snapped:?}",
        edit.order_id
    );
}

#[test]
fn larger_entry_is_capped_and_smaller_same_terms_pass_without_positions() {
    for side in [PositionSide::Long, PositionSide::Short] {
        let mut book = book(side, true);
        let price = if side == PositionSide::Long {
            95.0
        } else {
            105.0
        };
        let amend = OpeningAmend {
            order_id: "entry".into(),
            to_price: price,
            to_native_size: 4.0,
            to_limit_price: None,
            stop_follows_part_fill: false,
        };
        assert!(
            matches!(decide_opening_amend(&book,&amend,AmendMode::Refuse),OpeningAmendDecision::Cap(cap) if cap.adjusted==safe_cex_enforced_risk::messages::AmendAdjusted::Size && cap.native_size==2.0)
        );
        book.positions_loaded = false;
        assert_eq!(
            decide_opening_amend(
                &book,
                &OpeningAmend {
                    to_native_size: 0.25,
                    ..amend
                },
                AmendMode::Refuse
            ),
            OpeningAmendDecision::Allow
        );
    }
}

fn reflected(side: PositionSide, price: f64) -> f64 {
    if side == PositionSide::Long {
        price
    } else {
        200.0 - price
    }
}

type StopTerms<'a> = (&'a str, f64, f64, Option<f64>);
type EntryTerms<'a> = (&'a str, f64, f64, Option<f64>);

fn reservation_book(
    side: PositionSide,
    stops: &[StopTerms<'_>],
    entries: &[EntryTerms<'_>],
    max: f64,
) -> Book {
    let mut book = book(side, false);
    book.ctx.market.precision.amount = 0.5;
    book.lot_step = Some(0.5);
    book.policy = serde_json::from_value(
        json!({"kind":"enforced","maxLoss":{"kind":"amount","value":max},"bufferBps":0}),
    )
    .unwrap();
    let entry_side = if side == PositionSide::Long {
        OrderSide::Buy
    } else {
        OrderSide::Sell
    };
    let exit_side = if side == PositionSide::Long {
        OrderSide::Sell
    } else {
        OrderSide::Buy
    };
    book.orders = stops.iter().map(|(id, price, size, limit)| Rc::new(serde_json::from_value(json!({"id":id,"status":"open","symbol":"SYM","type":"stop_market","side":exit_side,"price":reflected(side,*price),"amount":size,"filled":0,"remaining":size,"reduceOnly":true,"lastUpdate":0,"extra":{"conditionalOrderPrice":limit.map(|limit|reflected(side,limit))}})).unwrap())).collect();
    book.extra_entries = Some(entries.iter().map(|(id,price,size,stop)| Rc::new(serde_json::from_value(json!({"id":id,"side":entry_side,"price":reflected(side,*price),"nativeSize":size,"marketFilled":false,"stop":stop.map(|stop|reflected(side,stop))})).unwrap())).collect());
    book
}

#[test]
fn teal_695_known_single_term_closers_pass_without_a_snap() {
    for side in [PositionSide::Long, PositionSide::Short] {
        for (stops, entries, from, to) in [
            (
                vec![("edit", 70.0, 2.0, None)],
                vec![("entry", 85.0, 0.5, Some(60.0))],
                70.0,
                85.0,
            ),
            (
                vec![("edit", 75.0, 2.0, None), ("far", 60.0, 0.0, None)],
                vec![
                    ("bracketed", 90.0, 0.5, Some(60.0)),
                    ("bare", 95.0, 0.5, None),
                ],
                75.0,
                95.0,
            ),
        ] {
            let book = reservation_book(side, &stops, &entries, 5.0);
            let edit = StopEdit {
                order_id: "edit".into(),
                from_price: reflected(side, from),
                to_price: reflected(side, to),
                from_native_size: None,
                to_native_size: None,
                reduce_only: Some(true),
            };
            for mode in [AmendMode::Refuse, AmendMode::Snap] {
                let decision = decide_stop_edit(&book, side, &edit, mode);
                assert!(
                    matches!(
                        decision,
                        StopEditDecision::Allow(StopEditAllow { warning: None })
                    ),
                    "{side:?}: {decision:?}"
                );
            }
        }
    }
}

#[test]
fn teal_800_landed_closer_budget_is_bounded_in_both_directions() {
    for side in [PositionSide::Long, PositionSide::Short] {
        // The beyondLastStop fixture from enforcedRisk.stopCloser.test.ts after the edit lands.
        let book = reservation_book(
            side,
            &[("edit", 95.0, 2.0, None), ("far", 60.0, 0.0, None)],
            &[
                ("bracketed", 90.0, 0.5, Some(60.0)),
                ("bare", 95.0, 0.5, None),
            ],
            5.0,
        );
        let budget = read_enforced_risk_budget(&book, side, None, None).unwrap();
        assert!(budget.committed_loss.is_finite(), "{side:?}: {budget:?}");
        assert!(budget.warning.is_none(), "{side:?}: {budget:?}");
        assert_eq!(budget.entries_beyond_last_stop, 0);

        let mut uncovered = book;
        uncovered.orders.retain(|order| order.id != "far");
        let budget = read_enforced_risk_budget(&uncovered, side, None, None).unwrap();
        assert_eq!(budget.committed_loss, f64::INFINITY);
        assert!(budget.warning.is_some());
    }
}

#[test]
fn teal_695_rule_b_crossing_requires_indivisible_fills_and_no_strand() {
    for side in [PositionSide::Long, PositionSide::Short] {
        for (bracket, size, allowed) in [
            (Some(80.0), 0.5, true),
            (None, 0.5, false),
            (Some(80.0), 1.0, false),
        ] {
            let mut book = reservation_book(
                side,
                &[("immediate", 101.0, 0.0, None), ("edit", 90.0, 0.0, None)],
                &[],
                20.0,
            );
            let entry_side = if side == PositionSide::Long {
                OrderSide::Buy
            } else {
                OrderSide::Sell
            };
            book.orders.push(Rc::new(serde_json::from_value(json!({"id":"entry","status":"open","symbol":"SYM","type":"limit","side":entry_side,"price":reflected(side,95.0),"amount":0.5,"filled":0,"remaining":0.5,"reduceOnly":false,"lastUpdate":0,"stopLoss":bracket.map(|price|reflected(side,price))})).unwrap()));
            book.bracket_stop_of = Some(Rc::new(move |_| {
                Some(bracket.map(|price| reflected(side, price)))
            }));
            book.extra_entries=Some(vec![Rc::new(serde_json::from_value(json!({"side":entry_side,"price":100,"nativeSize":size,"marketFilled":true,"stop":null})).unwrap())]);
            let edit = StopEdit {
                order_id: "edit".into(),
                from_price: reflected(side, 90.0),
                to_price: reflected(side, 96.0),
                from_native_size: None,
                to_native_size: None,
                reduce_only: Some(true),
            };
            let decision = decide_stop_edit(&book, side, &edit, AmendMode::Refuse);
            assert_eq!(
                matches!(decision, StopEditDecision::Allow(_)),
                allowed,
                "{side:?}: {decision:?}"
            );
        }
    }
}

#[test]
fn teal_695_uncertain_terms_and_duplicate_sends_do_not_gain_admission() {
    for side in [PositionSide::Long, PositionSide::Short] {
        let base = reservation_book(
            side,
            &[("edit", 70.0, 2.0, None)],
            &[("entry", 85.0, 0.5, Some(60.0))],
            5.0,
        );
        let entry = base.extra_entries.as_ref().unwrap()[0].as_ref().clone();
        let edit = StopEdit {
            order_id: "edit".into(),
            from_price: reflected(side, 70.0),
            to_price: reflected(side, 85.0),
            from_native_size: None,
            to_native_size: None,
            reduce_only: Some(true),
        };
        for uncertain in [
            WorkingEntry {
                alternate_terms: true,
                ..entry.clone()
            },
            WorkingEntry {
                latest_rest: Some(reflected(side, 80.0)),
                ..entry.clone()
            },
            WorkingEntry {
                worst_fill: Some(Fill {
                    price: reflected(side, 90.0),
                    market_filled: false,
                }),
                ..entry.clone()
            },
            WorkingEntry {
                bracket_unread: true,
                ..entry.clone()
            },
            WorkingEntry {
                stop: Some(None),
                ..entry.clone()
            },
        ] {
            let book = Book {
                extra_entries: Some(vec![Rc::new(uncertain)]),
                ..base.clone()
            };
            assert!(!matches!(
                decide_stop_edit(&book, side, &edit, AmendMode::Refuse),
                StopEditDecision::Allow(_)
            ));
        }
        let duplicate = Book {
            extra_entries: Some(vec![
                Rc::new(entry.clone()),
                Rc::new(WorkingEntry {
                    id: Some("other".into()),
                    ..entry
                }),
            ]),
            reservation_of: Some(Rc::new(|_| {
                Some(ReservationRef {
                    send_id: "same-send".into(),
                    order_id: None,
                })
            })),
            ..base
        };
        assert!(!matches!(
            decide_stop_edit(&duplicate, side, &edit, AmendMode::Refuse),
            StopEditDecision::Allow(_)
        ));
    }
}

/// TEAL-559: the trade already risks 42.25 past a max loss of 18 and the edit adds nothing in any world, but no single
/// outcome before covers every outcome after.
#[test]
fn a_farther_stop_passes_where_each_outcome_after_is_matched_by_some_outcome_before() {
    for side in [PositionSide::Long, PositionSide::Short] {
        let mut book = reservation_book(
            side,
            &[("full", 84.0, 0.0, None), ("sized", 87.5, 2.0, None)],
            &[],
            18.0,
        );
        book.ctx.market.precision.price = 0.01;
        for order in &mut book.orders {
            let order = Rc::make_mut(order);
            order.extra = Some(serde_json::from_value(json!({"stopScope":"position"})).unwrap());
        }
        let entry_side = if side == PositionSide::Long {
            "buy"
        } else {
            "sell"
        };
        book.orders.push(Rc::new(serde_json::from_value(json!({"id":"entry","status":"open","symbol":"SYM","type":"limit","side":entry_side,"price":reflected(side,99.0),"amount":2,"filled":0,"remaining":2,"reduceOnly":false,"stopLoss":reflected(side,85.25),"lastUpdate":0})).unwrap()));
        book.bracket_stop_of = None;
        let moved = StopEdit {
            order_id: "full".into(),
            from_price: reflected(side, 84.0),
            to_price: reflected(side, 80.0),
            from_native_size: None,
            to_native_size: None,
            reduce_only: Some(true),
        };
        assert_eq!(
            decide_stop_edit(&book, side, &moved, AmendMode::Refuse),
            StopEditDecision::Allow(StopEditAllow { warning: None })
        );
    }
}

#[test]
fn teal_1089_a_smaller_stop_never_strands_an_entry_past_a_position_tied_stop() {
    // The repro of #4290's review, as in enforcedRisk.flatCancels.test.ts: made smaller across its limit, `edit` can
    // flatten the trade, and a position-tied far stop goes with it before the buy at 57,709.5 fills.
    let decide = |side: PositionSide, scope: &str, bare_far: bool, mode| {
        let at = |price: f64| {
            if side == PositionSide::Long {
                price
            } else {
                120_000.0 - price
            }
        };
        let (entry_side, exit_side) = if side == PositionSide::Long {
            ("buy", "sell")
        } else {
            ("sell", "buy")
        };
        let mut rows = vec![
            json!({"id":"edit","status":"open","symbol":"SYM","type":"stop_market","side":exit_side,"price":at(58_814.0),"amount":0,"filled":0,"remaining":0,"reduceOnly":true,"lastUpdate":0,"extra":{"conditionalOrderPrice":at(58_815.0)}}),
            json!({"id":"far","status":"open","symbol":"SYM","type":"stop_market","side":exit_side,"price":at(57_627.0),"amount":0,"filled":0,"remaining":0,"reduceOnly":true,"lastUpdate":0,"extra":{"stopScope":scope}}),
            json!({"id":"near","status":"open","symbol":"SYM","type":"limit","side":entry_side,"price":at(59_470.5),"amount":0.004,"filled":0,"remaining":0.004,"reduceOnly":false,"lastUpdate":0}),
        ];
        if bare_far {
            rows.push(json!({"id":"bare","status":"open","symbol":"SYM","type":"limit","side":entry_side,"price":at(57_709.5),"amount":0.005,"filled":0,"remaining":0.005,"reduceOnly":false,"lastUpdate":0}));
        }
        let mut book = book(side, false);
        book.ctx = serde_json::from_value(json!({"market":{"symbol":"SYM","base":"BASE","quote":"USD","precision":{"price":0.01,"amount":0.001},"takerFee":0.0005},"balanceInQuote":true})).unwrap();
        book.policy = serde_json::from_value(
            json!({"kind":"enforced","maxLoss":{"kind":"amount","value":200},"bufferBps":5}),
        )
        .unwrap();
        book.positions = vec![serde_json::from_value(json!({"symbol":"SYM","side":side,"entryPrice":60_000,"contracts":0.015,"notional":900,"extra":{"contractsNative":0.015}})).unwrap()];
        book.orders = rows
            .into_iter()
            .map(|row| Rc::new(serde_json::from_value(row).unwrap()))
            .collect();
        book.reference_price = Some(60_000.0);
        book.lot_step = Some(0.001);
        let edit = StopEdit {
            order_id: "edit".into(),
            from_price: at(58_814.0),
            to_price: at(58_954.0),
            from_native_size: Some(StopSize::Whole),
            to_native_size: Some(StopSize::Native(0.018)),
            reduce_only: Some(true),
        };
        decide_stop_edit(&book, side, &edit, mode)
    };
    for side in [PositionSide::Long, PositionSide::Short] {
        for mode in [AmendMode::Refuse, AmendMode::Snap] {
            let stranding = decide(side, "position", true, mode);
            assert!(
                matches!(&stranding, StopEditDecision::Refuse(refuse) if refuse.reason == StopEditRefusal::BeyondLastStop
                    && refuse.message.starts_with("Stop not made smaller. The resting entry ")
                    && refuse.message.ends_with(" Cancel it first.")
                    && refuse.unknown_bracket_entries.as_ref().is_some_and(|entries| entries.len() == 1 && entries[0].order_id.as_deref() == Some("bare"))),
                "{side:?}: {stranding:?}"
            );
            // Controls: the far stop survives the flat, or nothing rests past it.
            for (scope, bare_far) in [("standalone", true), ("position", false)] {
                let safe = decide(side, scope, bare_far, mode);
                assert!(
                    matches!(
                        safe,
                        StopEditDecision::Allow(StopEditAllow { warning: None })
                    ),
                    "{side:?} {scope}: {safe:?}"
                );
            }
        }
    }
}
