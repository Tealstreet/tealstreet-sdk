//! Functional amend contracts independent of the temporary TypeScript oracle.

use safe_cex_enforced_risk::currency::RiskCurrencyContext;
use safe_cex_enforced_risk::settings::AccountPolicy;
use safe_cex_enforced_risk::types::*;
use safe_cex_enforced_risk::{decide_opening_amend, decide_stop_edit};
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
        native_remaining:Rc::new(|row: &Rc<Order>| row.remaining), reference_price:Some(100.0),lot_step:Some(0.25),planned_stops:None,farthest_brackets:PerSide::default(),reduce_only_market:true,attached_stop_on_resting:false,entry_stop_replacement_of:None,bracket_stop_of:Some(Rc::new(|_| Some(None))),known_stops_of:None,bracket_unread_of:None,leg_of:None,worst_fill_of:None,extra_entries:None,reservation_of:None,frozen_max_loss:None,auto_stop_max_adverse_move_bps:None,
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
fn closer_admission_depends_on_which_stops_can_cover_delayed_entries() {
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
                            if entries.len() == 1
                    ) || matches!(
                        decision,
                        StopEditDecision::Refuse(_) | StopEditDecision::Snap(_)
                            if entries.len() > 1
                    ),
                    "{side:?}: {decision:?}"
                );
            }
        }
    }
}

#[test]
fn rule_b_refuses_when_an_unconfirmed_market_send_can_miss_a_stop() {
    for side in [PositionSide::Long, PositionSide::Short] {
        for (bracket, size) in [(Some(80.0), 0.5), (None, 0.5), (Some(80.0), 1.0)] {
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
            assert!(
                matches!(decision, StopEditDecision::Refuse(_)),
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

#[test]
fn a_late_entry_can_miss_the_closer_stop_and_still_hit_the_original_stop() {
    for side in [PositionSide::Long, PositionSide::Short] {
        for market_send in [false, true] {
            for fallback in [None, Some(20.0)] {
                // Replay a whole stop against a one-lot position and a half-lot
                // that lands after the closer stop has fired. The fallback, if
                // present, is a standing reduce-only stop that survives flat.
                let loss = |stop: f64, landing: f64| {
                    let distance = |entry: f64, exit: f64| {
                        (reflected(side, entry) - reflected(side, exit)).abs()
                    };
                    distance(100.0, stop)
                        + 0.5
                            * if landing >= stop {
                                distance(landing, stop)
                            } else {
                                fallback.map_or(f64::INFINITY, |exit| distance(landing, exit))
                            }
                };
                assert!(loss(85.0, 90.0) < loss(70.0, 90.0));
                assert!(loss(85.0, 80.0) > loss(70.0, 80.0));

                let mut stops = vec![("edit", 70.0, 0.0, None)];
                if let Some(fallback) = fallback {
                    stops.push(("fallback", fallback, 0.0, None));
                }
                let mut book =
                    reservation_book(side, &stops, &[("pending", 90.0, 0.5, None)], 100.0);
                if market_send {
                    let entry = Rc::make_mut(&mut book.extra_entries.as_mut().unwrap()[0]);
                    entry.market_filled = true;
                    entry.price = 100.0;
                }
                for mode in [AmendMode::Refuse, AmendMode::Snap] {
                    let edit = StopEdit {
                        order_id: "edit".into(),
                        from_price: reflected(side, 70.0),
                        to_price: reflected(side, 85.0),
                        from_native_size: None,
                        to_native_size: None,
                        reduce_only: Some(true),
                    };
                    assert!(
                        matches!(
                            decide_stop_edit(&book, side, &edit, mode),
                            StopEditDecision::Refuse(_)
                        ),
                        "{side:?} {mode:?} {market_send} {fallback:?}"
                    );
                }
            }
        }
    }
}
