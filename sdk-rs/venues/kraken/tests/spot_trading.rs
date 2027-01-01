// Rule 5 (Sam, 2026-11-20): display pins move; outcome and no-resend assertions stay.
mod spot_support;
use safe_cex_engine::{Action, Command, Event, Notice, Query, model::PlaceOrderOpts};
use spot_support::*;
fn opts(kind: &str, price: f64) -> PlaceOrderOpts {
    serde_json::from_str(&format!(
        r#"{{"symbol":"XBT/USD","type":"{kind}","side":"buy","amount":1,"price":{price}}}"#
    ))
    .unwrap()
}
fn done(
    e: &mut safe_cex_engine::Engine<safe_cex_venue_kraken::KrakenSpot>,
    command: u32,
) -> Result<String, String> {
    e.drain_plain()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandDone { command: c, result }) if c == command => {
                Some(Ok(result))
            }
            Action::Notice(Notice::CommandFailed { command: c, error }) if c == command => {
                Some(Err(error.legacy_text()))
            }
            _ => None,
        })
        .unwrap()
}
#[test]
fn every_order_of_a_batch_receipts_its_exact_native_cl_ord_id_before_dispatch() {
    let (mut e, _, _) = ready(false);
    e.handle(
        NOW,
        Event::Command(Command::PlaceOrders {
            command: 91,
            orders: vec![
                opts("limit", 99.),
                opts("stop_market", 95.),
                opts("take_profit_market", 105.),
            ],
        }),
    );
    let mut identities = std::collections::HashSet::new();
    for index in 0..3 {
        let actions = e.drain_plain().collect::<Vec<_>>();
        let (at, receipts) = actions
            .iter()
            .enumerate()
            .find_map(|(i, action)| match action {
                Action::Notice(Notice::CommandProgress {
                    command: 91,
                    receipts,
                }) => Some((i, receipts)),
                _ => None,
            })
            .unwrap();
        let (write_at, request) = actions
            .iter()
            .enumerate()
            .find_map(|(i, action)| match action {
                Action::Http(request) if request.url.ends_with("AddOrder") => Some((i, request)),
                _ => None,
            })
            .unwrap();
        assert!(at < write_at);
        assert_eq!(receipts.len(), 1);
        assert_eq!(receipts[0].symbol, "XBT/USD");
        assert_eq!(
            receipts[0].kind,
            safe_cex_engine::OrderIdentityKind::ClientOrderId
        );
        let actual = request
            .body
            .as_deref()
            .unwrap()
            .split('&')
            .find_map(|part| part.strip_prefix("cl_ord_id="))
            .unwrap();
        assert_eq!(receipts[0].identity, actual);
        assert!(identities.insert(receipts[0].identity.clone()));
        reply(
            &mut e,
            request,
            &format!(r#"{{"error":[],"result":{{"txid":["accepted-{index}"]}}}}"#),
        );
    }
}
#[test]
fn a_reduce_only_or_close_buy_is_refused_and_the_sell_goes_out_plain() {
    for kind in ["limit", "market", "stop_market", "take_profit_market"] {
        for close in [false, true] {
            let flagged = |side| {
                let mut order = opts(kind, 98.);
                order.side = side;
                order.reduce_only = Some(!close);
                order.close = Some(close);
                Event::Command(Command::PlaceOrders {
                    command: 1,
                    orders: vec![order],
                })
            };
            let (mut e, _, _) = ready(false);
            e.handle(NOW, flagged(safe_cex_engine::model::OrderSide::Buy));
            let actions = e.drain_plain().collect::<Vec<_>>();
            assert!(
                !actions
                    .iter()
                    .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("AddOrder")))
            );
            assert!(actions.iter().any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 1, error })
                if error.outcome == Some(safe_cex_engine::Outcome::NotSent) && error.message.contains("on a Spot buy"))));

            let (mut e, _, _) = ready(false);
            e.handle(NOW, flagged(safe_cex_engine::model::OrderSide::Sell));
            let request = requests(&mut e).pop().unwrap();
            let body = request.body.as_ref().unwrap();
            assert!(
                body.contains("type=sell") && !body.contains("reduce"),
                "{body}"
            );
        }
    }
}
#[test]
fn native_place_types_exact_client_id_and_trailing_distance() {
    for (kind, raw, expected) in [
        ("limit", "limit", "price=98"),
        ("market", "market", "volume=1"),
        ("stop_market", "stop-loss", "price=98"),
        ("take_profit_market", "take-profit", "price=98"),
        ("trailing_stop_market", "trailing-stop", "price=%2B2"),
    ] {
        let (mut e, _, _) = ready(false);
        e.handle(
            NOW,
            Event::Command(Command::PlaceOrders {
                command: 1,
                orders: vec![opts(kind, 98.)],
            }),
        );
        let r = requests(&mut e).pop().unwrap();
        let body = r.body.as_ref().unwrap();
        assert!(body.contains("pair=XXBTZUSD"));
        assert!(body.contains(&format!("ordertype={raw}")));
        assert!(body.contains(expected));
        assert!(!body.contains("userref") && !body.contains("reduce_only"));
        let id = body
            .split('&')
            .find_map(|p| p.strip_prefix("cl_ord_id="))
            .unwrap();
        assert_eq!(id.len(), 32);
        assert!(
            id.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
        reply(
            &mut e,
            &r,
            r#"{"error":[],"result":{"txid":["KRAKEN-TXID"]}}"#,
        );
        assert_eq!(done(&mut e, 1).unwrap(), r#"["KRAKEN-TXID"]"#);
    }
}
#[test]
fn caller_ids_bad_brackets_and_zero_trailing_fail_before_any_write() {
    let (mut e, _, _) = ready(false);
    for (mut bad, id) in [
        (opts("limit", 99.), Some("")),
        (opts("limit", 99.), Some("caller")),
        (opts("trailing_stop_market", 100.), None),
    ] {
        bad.client_order_id = id.map(str::to_owned);
        e.handle(
            NOW,
            Event::Command(Command::PlaceOrders {
                command: 2,
                orders: vec![opts("limit", 99.), bad],
            }),
        );
        let actions = e.drain_plain().collect::<Vec<_>>();
        assert!(!actions.iter().any(|a| matches!(a, Action::Http(_))));
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 2, .. })))
        );
    }
    let mut bad = opts("limit", 99.);
    bad.stop_loss = Some(-1.);
    e.handle(
        NOW,
        Event::Command(Command::PlaceOrders {
            command: 3,
            orders: vec![bad],
        }),
    );
    assert!(done(&mut e, 3).is_err());
}
#[test]
fn native_amend_preserves_txid_and_uses_total_amount_postonly_price() {
    let (mut e, _, _) = ready(false);
    e.handle(
        NOW,
        Event::Command(Command::AmendOrder {
            command: 4,
            id: "O-100".into(),
            amount: Some(3.),
            price: Some(98.5),
        }),
    );
    let r = requests(&mut e).pop().unwrap();
    assert!(r.url.ends_with("/AmendOrder"));
    let body = r.body.as_ref().unwrap();
    assert!(
        body.contains("txid=O-100")
            && body.contains("order_qty=3")
            && body.contains("limit_price=98.5")
            && body.contains("post_only=true")
    );
    assert!(!body.contains("volume=") && !body.contains("trigger_price"));
    reply(
        &mut e,
        &r,
        r#"{"error":[],"result":{"amend_id":"AMEND-OTHER-ID"}}"#,
    );
    assert_eq!(done(&mut e, 4).unwrap(), r#"["O-100"]"#);
}
#[test]
fn trigger_amend_uses_trigger_price_and_unsafe_types_reject_without_cancel() {
    for raw in [
        "stop-loss",
        "take-profit",
        "trailing-stop",
        "stop-loss-limit",
        "take-profit-limit",
        "market",
    ] {
        let (mut e, _, private) = ready(false);
        let s = private.unwrap();
        message(
            &mut e,
            s,
            &format!(
                r#"{{"channel":"executions","type":"snapshot","data":[{{"order_id":"TRIGGER","symbol":"BTC/USD","side":"sell","order_type":"{raw}","order_qty":2,"cum_qty":0,"trigger_price":99}}]}}"#
            ),
        );
        e.drain_plain().for_each(drop);
        // A sell stop moves below the price, a take profit above it.
        let moved = if raw.starts_with("take-profit") {
            103.
        } else {
            97.
        };
        e.handle(
            NOW,
            Event::Command(Command::AmendOrder {
                command: 5,
                id: "TRIGGER".into(),
                price: Some(moved),
                amount: None,
            }),
        );
        let actions = e.drain_plain().collect::<Vec<_>>();
        if matches!(raw, "stop-loss" | "take-profit") {
            let r = actions
                .into_iter()
                .find_map(|a| match a {
                    Action::Http(r) => Some(r),
                    _ => None,
                })
                .unwrap();
            assert!(r.url.ends_with("AmendOrder"));
            assert!(r.body.unwrap().contains(&format!("trigger_price={moved}")));
        } else {
            assert!(!actions.iter().any(|a| matches!(a, Action::Http(_))));
            assert!(
                actions
                    .iter()
                    .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { .. })))
            );
        }
    }
}
#[test]
fn queues_serialize_batches_and_independent_commands() {
    let (mut e, _, _) = ready(false);
    e.handle(
        NOW,
        Event::Command(Command::PlaceOrders {
            command: 6,
            orders: vec![
                opts("limit", 99.),
                opts("stop_market", 95.),
                opts("take_profit_market", 105.),
            ],
        }),
    );
    let first = requests(&mut e).pop().unwrap();
    e.handle(
        NOW,
        Event::Command(Command::CancelOrders {
            command: 7,
            ids: vec!["O-100".into()],
        }),
    );
    assert!(requests(&mut e).is_empty());
    reply(
        &mut e,
        &first,
        r#"{"error":[],"result":{"txid":["ENTRY"]}}"#,
    );
    let stop = requests(&mut e).pop().unwrap();
    assert!(stop.body.as_ref().unwrap().contains("ordertype=stop-loss"));
    reply(&mut e, &stop, r#"{"error":[],"result":{"txid":["STOP"]}}"#);
    let tp = requests(&mut e).pop().unwrap();
    assert!(tp.body.as_ref().unwrap().contains("ordertype=take-profit"));
    reply(&mut e, &tp, r#"{"error":[],"result":{"txid":["TP"]}}"#);
    let actions = e.drain_plain().collect::<Vec<_>>();
    assert!(actions.iter().any(|a|matches!(a,Action::Notice(Notice::CommandDone{command:6,result:ids})if ids.contains("ENTRY")&&ids.contains("STOP")&&ids.contains("TP"))));
    assert!(
        actions
            .iter()
            .any(|a| matches!(a,Action::Http(r)if r.url.ends_with("CancelOrder")))
    );
}
#[test]
fn uncertain_write_is_never_replayed_but_signature_rejection_resigns_once() {
    let (mut e, _, _) = ready(false);
    e.handle(
        NOW,
        Event::Command(Command::PlaceOrders {
            command: 8,
            orders: vec![opts("limit", 99.)],
        }),
    );
    let first = requests(&mut e).pop().unwrap();
    reply(
        &mut e,
        &first,
        r#"{"error":["EAPI:Invalid signature"],"result":{}}"#,
    );
    let second = requests(&mut e).pop().unwrap();
    assert_ne!(first.body, second.body);
    let id = |r: &safe_cex_engine::HttpRequest| {
        r.body
            .as_ref()
            .unwrap()
            .split('&')
            .find(|v| v.starts_with("cl_ord_id="))
            .unwrap()
            .to_owned()
    };
    assert_eq!(id(&first), id(&second));
    e.handle(
        NOW,
        Event::HttpFailed {
            request: second.id,
            error: "timeout after send",
        },
    );
    let actions = e.drain_plain().collect::<Vec<_>>();
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Http(r) if !r.url.ends_with("OpenOrders")))
    );
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("OpenOrders")))
    );
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 8, .. })))
    );
}
#[test]
fn a_cancel_of_a_gone_order_goes_on_and_does_not_remove_store_orders() {
    let (mut e, _, _) = ready(false);
    e.handle(
        NOW,
        Event::Command(Command::CancelOrders {
            command: 9,
            ids: vec!["O-100".into(), "O-200".into()],
        }),
    );
    let r = requests(&mut e).pop().unwrap();
    reply(
        &mut e,
        &r,
        r#"{"error":["EOrder:Unknown order"],"result":{}}"#,
    );
    let second = requests(&mut e).pop().unwrap();
    assert!(second.body.as_deref().unwrap().contains("txid=O-200"));
    assert!(e.store().order("O-100").is_some());
}
#[test]
fn rowless_named_cancel_requires_algo_ownership_before_any_write() {
    // Beside a listed order only the missing one is refused (`several_cancelled`).
    for ids in [vec!["O-777"]] {
        let (mut e, _, _) = ready(false);
        e.handle(
            NOW,
            Event::Command(Command::CancelOrdersWithSymbols {
                command: 11,
                orders: ids
                    .iter()
                    .map(|id| safe_cex_engine::model::CancelOrderRef {
                        id: (*id).into(),
                        symbol: "ETH/USD".into(),
                    })
                    .collect(),
                own_orders: false,
            }),
        );
        let actions: Vec<_> = e.drain_actions().collect();
        assert!(
            !actions.iter().any(|a| matches!(a, Action::Http(_))),
            "{actions:?}"
        );
        let error = actions
            .iter()
            .find_map(|a| match a {
                Action::Notice(Notice::CommandFailed { command: 11, error }) => Some(error),
                _ => None,
            })
            .expect("rowless cancel must be refused");
        assert!(error.message.contains("Order O-777 not found"), "{error:?}");
        assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::NotSent));
        assert!(e.store().order("O-100").is_some());
    }
}

#[test]
fn named_cancel_succeeds_for_algo_rowless_and_either_listed_caller() {
    for (id, own_orders) in [("O-777", true), ("O-100", false), ("O-100", true)] {
        let (mut e, _, _) = ready(false);
        e.handle(
            NOW,
            Event::Command(Command::CancelOrdersWithSymbols {
                command: 12,
                orders: vec![safe_cex_engine::model::CancelOrderRef {
                    id: id.into(),
                    symbol: "wrong-pair".into(),
                }],
                own_orders,
            }),
        );
        let r = requests(&mut e).pop().unwrap();
        assert!(r.url.ends_with("CancelOrder"));
        let body = r.body.as_deref().unwrap();
        assert!(
            body.contains(&format!("txid={id}")) && !body.contains("pair"),
            "{body}"
        );
        reply(&mut e, &r, r#"{"error":[],"result":{"count":1}}"#);
        assert!(done(&mut e, 12).is_ok());
    }
}

// An algo's own rowless cancel retains the venue's unknown-order refusal.
#[test]
fn a_rowless_named_cancels_unknown_order_answer_is_refused_never_cancelled() {
    let (mut e, _, _) = ready(false);
    assert!(e.store().order("O-777").is_none());
    e.handle(
        NOW,
        Event::Command(Command::CancelOrdersWithSymbols {
            command: 10,
            orders: vec![safe_cex_engine::model::CancelOrderRef {
                id: "O-777".into(),
                symbol: "ETH/USD".into(),
            }],
            own_orders: true,
        }),
    );
    let r = requests(&mut e).pop().unwrap();
    assert!(r.url.ends_with("CancelOrder"), "{}", r.url);
    let body = r.body.as_deref().unwrap_or_default();
    assert!(
        body.contains("O-777") && !body.contains("ETH") && !body.contains("pair"),
        "{body}"
    );
    reply(
        &mut e,
        &r,
        r#"{"error":["EOrder:Unknown order"],"result":{}}"#,
    );
    let [error] = failures(&mut e).try_into().unwrap();
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Rejected));
}
#[test]
fn inherited_history_lookup_and_settings_settle_explicitly() {
    let (mut e, _, _) = ready(false);
    for query in [
        Query::Fills {
            symbol: None,
            order_id: None,
            from_ms: None,
            to_ms: None,
            limit: None,
        },
        Query::OrderHistory {
            symbol: None,
            from_ms: None,
            to_ms: None,
            limit: None,
        },
        Query::Income {
            symbol: None,
            kind: None,
            from_ms: None,
            to_ms: None,
            limit: None,
        },
    ] {
        e.handle(NOW, Event::Command(Command::Query { command: 10, query }));
        assert_eq!(done(&mut e, 10).unwrap(), "[]");
    }
    e.handle(
        NOW,
        Event::Command(Command::Query {
            command: 11,
            query: Query::OrderByClientId {
                symbol: "XBT/USD".into(),
                client_order_id: "internal".into(),
            },
        }),
    );
    assert_eq!(
        done(&mut e, 11).unwrap(),
        r#"{"found":false,"definitive":false}"#
    );
    e.handle(
        NOW,
        Event::Command(Command::SetLeverage {
            command: 12,
            symbol: "XBT/USD".into(),
            leverage: 2.,
            side: None,
        }),
    );
    assert!(done(&mut e, 12).is_err());
}

#[test]
fn queued_amend_rechecks_reconciled_native_kind_before_write() {
    let (mut e, _, private) = ready(false);
    e.handle(
        NOW,
        Event::Command(Command::PlaceOrders {
            command: 40,
            orders: vec![opts("limit", 99.)],
        }),
    );
    let first = requests(&mut e).pop().unwrap();
    e.handle(
        NOW,
        Event::Command(Command::AmendOrder {
            command: 41,
            id: "O-100".into(),
            price: Some(98.),
            amount: None,
        }),
    );
    assert!(requests(&mut e).is_empty());
    message(
        &mut e,
        private.unwrap(),
        r#"{"channel":"executions","type":"update","data":[{"order_id":"O-100","symbol":"BTC/USD","side":"buy","order_type":"stop-loss-limit","order_qty":2,"cum_qty":0.5,"exec_type":"amended","limit_price":98,"timestamp":"2023-11-14T22:13:21Z"}]}"#,
    );
    e.drain_plain().for_each(drop);
    reply(
        &mut e,
        &first,
        r#"{"error":[],"result":{"txid":["ENTRY"]}}"#,
    );
    let actions = e.drain_plain().collect::<Vec<_>>();
    assert!(!actions.iter().any(|a| matches!(a, Action::Http(_))));
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 41, .. })))
    );
}

#[test]
fn trailing_quantizes_the_distance_from_unrounded_chart_price() {
    let (mut e, s, _) = ready(false);
    message(
        &mut e,
        s,
        r#"{"channel":"ticker","type":"update","data":[{"symbol":"BTC/USD","last":100.04}]}"#,
    );
    e.drain_plain().for_each(drop);
    e.handle(
        NOW,
        Event::Command(Command::PlaceOrders {
            command: 42,
            orders: vec![opts("trailing_stop_market", 99.96)],
        }),
    );
    let r = requests(&mut e).pop().unwrap();
    assert!(r.body.unwrap().contains("price=%2B0.1"));
}

/// TEAL-1285: the legs are orders of their own, so they could fill although the entry never did.
#[test]
fn a_limit_entry_with_a_stop_or_take_profit_is_refused_whole_and_unsent() {
    use safe_cex_engine::model::TimeInForce;
    for time_in_force in [
        None,
        Some(TimeInForce::GoodTillCancel),
        Some(TimeInForce::PostOnly),
        Some(TimeInForce::ImmediateOrCancel),
        Some(TimeInForce::FillOrKill),
    ] {
        for (stop_loss, take_profit) in [
            (Some(95.), None),
            (None, Some(105.)),
            (Some(95.), Some(105.)),
        ] {
            let (mut e, _, _) = ready(false);
            // A scaled order: one rung with a leg refuses the whole ladder.
            let mut orders = vec![opts("limit", 99.), opts("limit", 98.), opts("limit", 97.)];
            orders[1].time_in_force = time_in_force;
            orders[1].stop_loss = stop_loss;
            orders[1].take_profit = take_profit;
            e.handle(
                NOW,
                Event::Command(Command::PlaceOrders {
                    command: 47,
                    orders,
                }),
            );
            let actions = e.drain_plain().collect::<Vec<_>>();
            assert!(!actions.iter().any(|a| matches!(a, Action::Http(_))));
            assert!(
                actions.iter().any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 47, error })
                    if error.outcome == Some(safe_cex_engine::Outcome::NotSent)
                        && error.legacy_text() == "Kraken can't attach a stop-loss or take-profit to this limit order. Place it after the order fills.")),
                "{time_in_force:?} {stop_loss:?} {take_profit:?}"
            );
        }
    }
}

#[test]
fn zero_disabled_brackets_match_ts_without_a_protective_write() {
    let (mut e, _, _) = ready(false);
    let mut o = opts("limit", 99.);
    o.stop_loss = Some(0.);
    o.take_profit = Some(0.);
    e.handle(
        NOW,
        Event::Command(Command::PlaceOrders {
            command: 43,
            orders: vec![o],
        }),
    );
    let r = requests(&mut e).pop().unwrap();
    reply(&mut e, &r, r#"{"error":[],"result":{"txid":["ENTRY"]}}"#);
    let actions = e.drain_plain().collect::<Vec<_>>();
    assert!(!actions.iter().any(|a| matches!(a, Action::Http(_))));
    assert!(actions.iter().any(|a| matches!(
        a,
        Action::Notice(Notice::CommandDone {
            command: 43,
            result: _
        })
    )));
}
#[test]
fn trade_permission_denied_fails_the_order_without_deactivating_a_read_key() {
    let (mut e, _, _) = ready(false);
    e.handle(
        NOW,
        Event::Command(Command::PlaceOrders {
            command: 31,
            orders: vec![opts("limit", 98.)],
        }),
    );
    let r = requests(&mut e).pop().unwrap();
    reply(
        &mut e,
        &r,
        r#"{"error":["EGeneral:Permission denied"],"result":{}}"#,
    );
    let actions = e.drain_plain().collect::<Vec<_>>();
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::Deactivate)))
    );
    assert!(actions.iter().any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 31, error: m }) if m.legacy_text().contains("Permission denied"))));
}
#[test]
fn market_entry_with_tpsl_names_the_unsupported_legs() {
    let (mut e, _, _) = ready(false);
    let mut o = opts("market", 99.);
    o.take_profit = Some(110.);
    e.handle(
        NOW,
        Event::Command(Command::PlaceOrders {
            command: 44,
            orders: vec![opts("limit", 99.), o],
        }),
    );
    let actions = e.drain_plain().collect::<Vec<_>>();
    assert!(!actions.iter().any(|a| matches!(a, Action::Http(_))));
    assert!(actions.iter().any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 44, error: m }) if m.legacy_text().contains("take-profit/stop-loss legs on a market entry"))));
}
#[test]
fn market_entry_with_zero_brackets_places_only_the_entry() {
    let (mut e, _, _) = ready(false);
    let mut o = opts("market", 99.);
    o.stop_loss = Some(0.);
    e.handle(
        NOW,
        Event::Command(Command::PlaceOrders {
            command: 45,
            orders: vec![o],
        }),
    );
    let r = requests(&mut e).pop().unwrap();
    reply(&mut e, &r, r#"{"error":[],"result":{"txid":["ENTRY"]}}"#);
    let actions = e.drain_plain().collect::<Vec<_>>();
    assert!(!actions.iter().any(|a| matches!(a, Action::Http(_))));
    assert!(actions.iter().any(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 45, result: ids }) if ids == r#"["ENTRY"]"#)));
}

#[test]
fn trigger_price_is_refused_unless_it_repeats_the_stop_price() {
    for (kind, trigger, says) in [
        ("stop_market", 98., "Stops with a limit price"),
        ("limit", 99., "trigger price"),
    ] {
        let (mut e, _, _) = ready(false);
        let mut o = opts(kind, 99.);
        o.trigger_price = Some(trigger);
        e.handle(
            NOW,
            Event::Command(Command::PlaceOrders {
                command: 46,
                orders: vec![o],
            }),
        );
        let actions = e.drain_plain().collect::<Vec<_>>();
        assert!(!actions.iter().any(|a| matches!(a, Action::Http(_))));
        assert!(actions.iter().any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 46, error: m }) if m.legacy_text().contains(says))));
    }
    let (mut e, _, _) = ready(false);
    let mut o = opts("stop_market", 99.);
    o.trigger_price = Some(99.);
    e.handle(
        NOW,
        Event::Command(Command::PlaceOrders {
            command: 47,
            orders: vec![o],
        }),
    );
    let r = requests(&mut e).pop().unwrap();
    assert!(r.body.as_ref().unwrap().contains("ordertype=stop-loss"));
}

#[test]
fn write_failures_are_classified_without_changing_their_text() {
    use safe_cex_engine::{ErrorKind, Outcome, Response};
    let rejected = |kind| (Some(kind), Some(Outcome::Rejected));
    let unknown = (None, Some(Outcome::Unknown));
    for (status, body, classified, text) in [
        (
            200,
            r#"{"error":["EOrder:Insufficient funds"]}"#,
            rejected(ErrorKind::Rejected),
            "Kraken Spot: EOrder:Insufficient funds",
        ),
        (
            200,
            r#"{"error":["EAPI:Rate limit exceeded"]}"#,
            (Some(ErrorKind::RateLimited), Some(Outcome::Unknown)),
            "Kraken Spot: EAPI:Rate limit exceeded",
        ),
        (
            200,
            r#"{"error":["EService:Unavailable"]}"#,
            unknown,
            "Kraken Spot: EService:Unavailable",
        ),
        (
            200,
            r#"{"error":["EFuture:Something"]}"#,
            unknown,
            "Kraken Spot: EFuture:Something",
        ),
        (
            200,
            r#"{"error":[],"result":{}}"#,
            unknown,
            "Kraken Spot missing placement txids",
        ),
        (503, "<html>", unknown, "Kraken Spot invalid response"),
        (
            429,
            r#"{"error":[]}"#,
            (Some(ErrorKind::RateLimited), Some(Outcome::Unknown)),
            "Kraken Spot HTTP 429",
        ),
    ] {
        let (mut e, _, _) = ready(false);
        e.handle(
            NOW,
            Event::Command(Command::PlaceOrders {
                command: 8,
                orders: vec![opts("limit", 99.)],
            }),
        );
        let r = requests(&mut e).pop().unwrap();
        e.handle(
            NOW,
            Event::HttpResponse {
                request: r.id,
                response: Response {
                    status,
                    headers: "",
                    body,
                },
            },
        );
        let [error] = failures(&mut e).try_into().unwrap();
        assert_eq!(
            ((error.kind, error.outcome), error.legacy_text().as_str()),
            (classified, text),
            "{status} {body}"
        );
    }
    // Transport loss on a write is Unknown and never retried.
    let (mut e, _, _) = ready(false);
    e.handle(
        NOW,
        Event::Command(Command::PlaceOrders {
            command: 8,
            orders: vec![opts("limit", 99.)],
        }),
    );
    let r = requests(&mut e).pop().unwrap();
    e.handle(
        NOW,
        Event::HttpFailed {
            request: r.id,
            error: "reset",
        },
    );
    let [error] = failures(&mut e).try_into().unwrap();
    assert_eq!(
        (error.kind, error.outcome),
        (Some(ErrorKind::Network), Some(Outcome::Unknown))
    );
}

mod owned_nonpageable {
    use super::*;
    use safe_cex_engine::{Action, ErrorKind, Event, Level, Notice, Outcome, Value, log::code};

    fn queries() -> [Query; 3] {
        [
            Query::Fills {
                symbol: None,
                order_id: None,
                from_ms: None,
                to_ms: None,
                limit: None,
            },
            Query::OrderHistory {
                symbol: None,
                from_ms: None,
                to_ms: None,
                limit: None,
            },
            Query::Income {
                symbol: None,
                kind: None,
                from_ms: None,
                to_ms: None,
                limit: None,
            },
        ]
    }
    fn incomplete(output: &[Action], command: u32) {
        let [
            Action::Notice(Notice::Event(marker)),
            Action::Notice(Notice::CommandDone {
                command: owner,
                result,
            }),
        ] = output
        else {
            panic!("one coverage marker before one result, and no I/O: {output:?}");
        };
        assert_eq!(*owner, command);
        assert_eq!(result, "[]");
        assert_eq!(marker.code, code::HISTORY_INCOMPLETE);
        assert_eq!(marker.level, Level::Warn);
        assert!(marker.message.contains("INCOMPLETE"));
        assert!(marker.message.contains("Kraken Spot"));
        assert!(
            matches!(marker.fields.as_slice(), [("command", Value::Num(owner)), ("reason", Value::Str(reason))] if *owner == f64::from(command) && reason == "noNativeRead")
        );
    }

    #[test]
    fn history_has_owned_incomplete_coverage_even_with_cached_orders_and_error_log_level() {
        let (mut e, _, _) = ready(false);

        e.drain_actions().for_each(drop);
        let before = e.store().orders().to_vec();
        assert!(
            !before.is_empty(),
            "live orders do not establish history completeness"
        );
        let balance = e.store().balance().clone();
        e.set_log_level(Level::Error);
        for (index, query) in queries().into_iter().enumerate() {
            let command = 100 + index as u32;
            e.handle(5000., Event::Command(Command::Query { command, query }));
            incomplete(&e.drain_actions().collect::<Vec<_>>(), command);
            assert_eq!(e.store().orders(), before);
            assert_eq!(e.store().balance(), &balance);
        }
    }

    #[test]
    fn public_trade_refusal_is_typed_not_sent_with_original_text_and_no_coverage() {
        let (mut e, _, _) = ready(false);
        e.drain_actions().for_each(drop);
        e.handle(
            5000.,
            Event::Command(Command::Query {
                command: 200,
                query: Query::PublicTrades {
                    symbol: "XBT/USD".into(),
                    limit: Some(10),
                },
            }),
        );
        let output: Vec<_> = e.drain_actions().collect();
        let [
            Action::Notice(Notice::CommandFailed {
                command: 200,
                error,
            }),
        ] = output.as_slice()
        else {
            panic!("one refusal, no I/O or unrelated coverage: {output:?}");
        };
        assert_eq!(
            error.message,
            "Kraken Spot public trades are not implemented"
        );
        assert_eq!(error.kind, Some(ErrorKind::Unsupported));
        assert_eq!(error.outcome, Some(Outcome::NotSent));
    }

    #[test]
    fn lookup_miss_remains_nondefinitive_without_a_history_marker_or_io() {
        let (mut e, _, _) = ready(false);
        e.drain_actions().for_each(drop);
        e.handle(
            5000.,
            Event::Command(Command::Query {
                command: 300,
                query: Query::OrderByClientId {
                    symbol: "XBT/USD".into(),
                    client_order_id: "0x11111111111111111111111111111111".into(),
                },
            }),
        );
        let output: Vec<_> = e.drain_actions().collect();
        let [
            Action::Notice(Notice::CommandDone {
                command: 300,
                result,
            }),
        ] = output.as_slice()
        else {
            panic!("one explicit nondefinitive lookup, no history marker or I/O: {output:?}");
        };
        assert_eq!(result, r#"{"found":false,"definitive":false}"#);
    }
}

#[test]
fn beta_partial_placement_retains_ids_and_reconciles_uncertainty() {
    for body in [r#"{"error":["EOrder:Insufficient funds"]}"#, "<html>"] {
        let (mut e, _, _) = ready(false);
        e.handle(
            NOW,
            Event::Command(Command::PlaceOrders {
                command: 91,
                orders: vec![opts("limit", 99.), opts("limit", 99.), opts("limit", 99.)],
            }),
        );
        let first = requests(&mut e).pop().unwrap();
        reply(
            &mut e,
            &first,
            r#"{"error":[],"result":{"txid":["accepted"]}}"#,
        );
        let second = requests(&mut e).pop().unwrap();
        e.handle(
            NOW,
            Event::HttpResponse {
                request: second.id,
                response: safe_cex_engine::Response {
                    status: if body == "<html>" { 503 } else { 200 },
                    headers: "",
                    body,
                },
            },
        );
        let actions = safe_cex_engine::test_support::prepared_actions(&mut e, NOW);
        let error = actions
            .iter()
            .find_map(|a| match a {
                Action::Notice(Notice::CommandFailed { error, .. }) => Some(error),
                _ => None,
            })
            .unwrap();
        assert_eq!(error.partial.as_ref().unwrap().order_ids, ["accepted"]);
        assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("OpenOrders")))
        );
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("AddOrder")))
        );
    }
}

#[test]
fn beta_one_http_auth_failure_does_not_deactivate_spot() {
    use safe_cex_engine::{ErrorKind, Response};
    for (status, kind) in [
        (401, ErrorKind::AuthInvalid),
        (403, ErrorKind::AuthPermission),
    ] {
        let (mut e, _, _) = ready(false);
        e.handle(
            NOW,
            Event::Command(Command::PlaceOrders {
                command: 91,
                orders: vec![opts("limit", 99.)],
            }),
        );
        let request = requests(&mut e).pop().unwrap();
        e.handle(
            NOW,
            Event::HttpResponse {
                request: request.id,
                response: Response {
                    status,
                    headers: "",
                    body: "<html>",
                },
            },
        );
        let actions = e.drain_plain().collect::<Vec<_>>();
        let error = actions
            .iter()
            .find_map(|a| match a {
                Action::Notice(Notice::CommandFailed { error, .. }) => Some(error),
                _ => None,
            })
            .expect("typed auth failure");
        assert_eq!(error.kind, Some(kind));
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, Action::Notice(Notice::Deactivate)))
        );
        let reconcile = actions
            .iter()
            .find_map(|a| match a {
                Action::Http(r) if r.url.ends_with("OpenOrders") => Some(r.clone()),
                _ => None,
            })
            .expect("the ambiguous write is reconciled before another placement");
        reply(&mut e, &reconcile, r#"{"error":[],"result":{"open":{}}}"#);
        e.handle(
            NOW,
            Event::Command(Command::PlaceOrders {
                command: 92,
                orders: vec![opts("limit", 99.)],
            }),
        );
        let request = requests(&mut e)
            .into_iter()
            .find(|r| r.url.ends_with("AddOrder"))
            .expect("venue still active");
        reply(
            &mut e,
            &request,
            r#"{"error":[],"result":{"txid":["after-auth"]}}"#,
        );
        assert_eq!(done(&mut e, 92).unwrap(), r#"["after-auth"]"#);
    }
}

#[test]
fn beta_an_old_inflight_read_cannot_clear_a_new_uncertain_write() {
    let (mut e, _, _) = ready(false);
    let send = |e: &mut safe_cex_engine::Engine<safe_cex_venue_kraken::KrakenSpot>,
                command,
                symbol: &str| {
        let mut order = opts("limit", 49.);
        order.symbol = symbol.into();
        e.handle(
            NOW,
            Event::Command(Command::PlaceOrders {
                command,
                orders: vec![order],
            }),
        );
        let request = requests(e).pop().unwrap();
        e.handle(
            NOW,
            Event::HttpResponse {
                request: request.id,
                response: safe_cex_engine::Response {
                    status: 503,
                    headers: "",
                    body: "<html>",
                },
            },
        );
    };
    send(&mut e, 81, "ETH/USD");
    let old = requests(&mut e)
        .into_iter()
        .find(|r| r.url.ends_with("OpenOrders"))
        .unwrap();
    send(&mut e, 82, "XBT/USD");
    assert!(
        !requests(&mut e)
            .iter()
            .any(|r| r.url.ends_with("OpenOrders"))
    );
    reply(&mut e, &old, r#"{"error":[],"result":{"open":{}}}"#);
    let fresh = requests(&mut e)
        .into_iter()
        .find(|r| r.url.ends_with("OpenOrders"))
        .unwrap();
    assert_ne!(old.id, fresh.id);
    reply(&mut e, &old, r#"{"error":[],"result":{"open":{}}}"#);
    let retry = |command| {
        let mut order = opts("limit", 49.);
        order.symbol = "XBT/USD".into();
        let orders = vec![order];
        Event::Command(Command::PlaceOrders { command, orders })
    };
    e.handle(NOW, retry(83));
    let actions = e.drain_plain().collect::<Vec<_>>();
    assert!(actions.iter().any(|a| matches!(a, Action::Notice(Notice::CommandFailed {command:83, error}) if error.message.contains("confirm") && error.outcome == Some(safe_cex_engine::Outcome::NotSent))));
    assert!(!actions.iter().any(|a| matches!(a, Action::Http(_))));
    reply(&mut e, &fresh, r#"{"error":[],"result":{"open":{}}}"#);
    reply(&mut e, &old, r#"{"error":[],"result":{"open":{}}}"#);
    e.handle(NOW, retry(84));
    assert!(requests(&mut e).iter().any(|r| r.url.ends_with("AddOrder")));
}

#[test]
fn a_cancel_of_several_goes_on_after_a_gone_order() {
    let (mut e, _, _) = ready(false);
    e.handle(
        NOW,
        Event::Command(Command::CancelOrders {
            command: 81,
            ids: vec!["a".into(), "b".into(), "c".into()],
        }),
    );
    let first = requests(&mut e).pop().unwrap();
    reply(&mut e, &first, r#"{"error":[],"result":{"count":1}}"#);
    let second = requests(&mut e).pop().unwrap();
    reply(&mut e, &second, r#"{"error":["EOrder:Unknown order"]}"#);
    let third = requests(&mut e).pop().unwrap();
    reply(&mut e, &third, r#"{"error":[],"result":{"count":1}}"#);
    let actions = e.drain_plain().collect::<Vec<_>>();
    let error = actions
        .iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandFailed { error, .. }) => Some(error),
            _ => None,
        })
        .unwrap();
    let rows = serde_json::to_value(error.elements.as_ref().unwrap()).unwrap();
    let rows: Vec<_> = (0..3).map(|at| rows[at]["status"].clone()).collect();
    assert_eq!(rows, ["applied", "unknown", "applied"]);
}

#[test]
fn http_429_signature_error_must_not_resend_add_order() {
    let (mut e, _, _) = ready(false);
    e.handle(
        NOW,
        Event::Command(Command::PlaceOrders {
            command: 81,
            orders: vec![opts("limit", 99.)],
        }),
    );
    let sent = requests(&mut e);
    assert_eq!(sent.len(), 1, "one initial physical write");
    let first = &sent[0];
    assert!(first.url.ends_with("AddOrder"));
    e.handle(
        NOW,
        Event::HttpResponse {
            request: first.id,
            response: safe_cex_engine::Response {
                status: 429,
                headers: "",
                body: r#"{"error":["EAPI:Invalid signature"]}"#,
            },
        },
    );
    // Complete host preparation so this counts physical dispatches, not intents.
    let actions = safe_cex_engine::test_support::prepared_actions(&mut e, NOW);
    let duplicates = actions
        .iter()
        .filter(|a| matches!(a, Action::Http(r) if r.url.ends_with("AddOrder")))
        .count();
    assert_eq!(
        duplicates, 0,
        "HTTP 429 with a native signature error must not dispatch a second AddOrder"
    );
    assert!(actions.iter().any(|a| matches!(a,
        Action::Notice(Notice::CommandFailed { command: 81, error })
            if error.outcome == Some(safe_cex_engine::Outcome::Unknown)
    )));
    assert!(actions.iter().any(|a| matches!(a,
        Action::Http(r) if r.url.ends_with("OpenOrders")
    )));
}

#[test]
fn beta_unproven_status_never_grants_a_signature_resend() {
    for status in [429, 408, 500, 502, 503, 504] {
        let (mut e, _, _) = ready(false);
        e.handle(
            NOW,
            Event::Command(Command::PlaceOrders {
                command: 81,
                orders: vec![opts("limit", 99.)],
            }),
        );
        let request = requests(&mut e).pop().unwrap();
        e.handle(
            NOW,
            Event::HttpResponse {
                request: request.id,
                response: safe_cex_engine::Response {
                    status,
                    headers: "",
                    body: r#"{"error":["EAPI:Invalid signature"]}"#,
                },
            },
        );
        let actions = safe_cex_engine::test_support::prepared_actions(&mut e, NOW);
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("AddOrder"))),
            "HTTP {status} must not physically dispatch another AddOrder: {actions:?}"
        );
        assert!(actions.iter().any(|a| matches!(a, Action::Notice(Notice::CommandFailed {command: 81, error}) if error.outcome == Some(safe_cex_engine::Outcome::Unknown))));
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("OpenOrders"))),
            "HTTP {status} must reconcile the uncertain placement: {actions:?}"
        );
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, Action::Notice(Notice::Deactivate)))
        );
    }
}

#[test]
fn rate_limited_writes_ignore_native_auth_and_refusal_codes() {
    use safe_cex_engine::{ErrorKind, Outcome, Response};
    for native in [
        "EAPI:Invalid signature",
        "EAPI:Invalid key",
        "EAPI:Invalid nonce",
        "EGeneral:Permission denied",
        "EAPI:Rate limit exceeded",
        "EOrder:Insufficient funds",
    ] {
        for (command, path) in [
            (
                Command::PlaceOrders {
                    command: 81,
                    orders: vec![opts("limit", 99.)],
                },
                "AddOrder",
            ),
            (
                Command::AmendOrder {
                    command: 81,
                    id: "O-100".into(),
                    price: Some(98.),
                    amount: None,
                },
                "AmendOrder",
            ),
            (
                Command::CancelOrders {
                    command: 81,
                    ids: vec!["O-100".into()],
                },
                "CancelOrder",
            ),
        ] {
            let (mut e, _, _) = ready(false);
            e.handle(NOW, Event::Command(command));
            let first = requests(&mut e).pop().unwrap();
            assert!(first.url.ends_with(path));
            let body = format!(r#"{{"error":["{native}"]}}"#);
            e.handle(
                NOW,
                Event::HttpResponse {
                    request: first.id,
                    response: Response {
                        status: 429,
                        headers: "",
                        body: &body,
                    },
                },
            );
            let actions = safe_cex_engine::test_support::prepared_actions(&mut e, NOW);
            assert!(
                !actions.iter().any(|a| matches!(a, Action::Http(r)
                    if r.url.ends_with("AddOrder") || r.url.ends_with("AmendOrder")
                        || r.url.ends_with("CancelOrder") || r.url.ends_with("CancelAll"))),
                "{path} / {native} must not resend or fall back: {actions:?}"
            );
            let errors: Vec<_> = actions
                .iter()
                .filter_map(|a| match a {
                    Action::Notice(Notice::CommandFailed { command: 81, error }) => Some(error),
                    _ => None,
                })
                .collect();
            assert_eq!(errors.len(), 1, "{path} / {native}: {actions:?}");
            assert_eq!(errors[0].outcome, Some(Outcome::Unknown));
            assert_eq!(errors[0].kind, Some(ErrorKind::RateLimited));
            assert_eq!(errors[0].message, format!("Kraken Spot: {native}"));
            assert!(
                !actions
                    .iter()
                    .any(|a| matches!(a, Action::Notice(Notice::Deactivate)))
            );
        }
    }
}

#[test]
fn beta_unknown_placement_fences_retry_and_amend_until_a_fresh_read() {
    let (mut e, _, _) = ready(false);
    let place = |e: &mut safe_cex_engine::Engine<safe_cex_venue_kraken::KrakenSpot>, command| {
        e.handle(
            NOW,
            Event::Command(Command::PlaceOrders {
                command,
                orders: vec![opts("limit", 99.)],
            }),
        );
    };
    let mut other = opts("limit", 49.);
    other.symbol = "ETH/USD".into();
    e.handle(
        NOW,
        Event::Command(Command::PlaceOrders {
            command: 80,
            orders: vec![other],
        }),
    );
    let prior = requests(&mut e)
        .into_iter()
        .find(|r| r.url.ends_with("AddOrder"))
        .unwrap();
    e.handle(
        NOW,
        Event::HttpResponse {
            request: prior.id,
            response: safe_cex_engine::Response {
                status: 503,
                headers: "",
                body: "<html>",
            },
        },
    );
    let old = requests(&mut e)
        .into_iter()
        .find(|r| r.url.ends_with("OpenOrders"))
        .unwrap();
    place(&mut e, 81);
    let unknown = requests(&mut e)
        .into_iter()
        .find(|r| r.url.ends_with("AddOrder"))
        .unwrap();
    e.handle(
        NOW,
        Event::HttpResponse {
            request: unknown.id,
            response: safe_cex_engine::Response {
                status: 503,
                headers: "",
                body: "<html>",
            },
        },
    );
    let sealed = e.drain_plain().collect::<Vec<_>>();
    assert!(sealed.iter().any(|a| matches!(a,
        Action::Notice(Notice::CommandFailed { command: 81, error })
            if error.outcome == Some(safe_cex_engine::Outcome::Unknown))));
    assert!(
        !sealed
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("OpenOrders")))
    );
    let refused =
        |e: &mut safe_cex_engine::Engine<safe_cex_venue_kraken::KrakenSpot>, input, id| {
            e.handle(NOW, Event::Command(input));
            let actions = e.drain_plain().collect::<Vec<_>>();
            assert!(
                !actions.iter().any(
                    |a| matches!(a, Action::Http(r) if r.method != safe_cex_engine::Method::Get)
                ),
                "an uncertain placement must not admit another write: {actions:?}"
            );
            assert!(
                actions.iter().any(|a| matches!(a,
            Action::Notice(Notice::CommandFailed { command, error })
                if *command == id && error.outcome == Some(safe_cex_engine::Outcome::NotSent)
                && error.message.contains("confirm"))),
                "{actions:?}"
            );
        };
    refused(
        &mut e,
        Command::PlaceOrders {
            command: 82,
            orders: vec![opts("limit", 99.)],
        },
        82,
    );
    refused(
        &mut e,
        Command::AmendOrder {
            command: 83,
            id: "O-100".into(),
            amount: Some(3.),
            price: Some(98.),
        },
        83,
    );
    reply(&mut e, &old, r#"{"error":[],"result":{"open":{}}}"#);
    let fresh = requests(&mut e)
        .into_iter()
        .find(|r| r.url.ends_with("OpenOrders"))
        .unwrap();
    assert_ne!(old.id, fresh.id);
    reply(&mut e, &old, r#"{"error":[],"result":{"open":{}}}"#);
    refused(
        &mut e,
        Command::PlaceOrders {
            command: 84,
            orders: vec![opts("limit", 99.)],
        },
        84,
    );
    reply(&mut e, &fresh, r#"{"error":[],"result":{"open":{}}}"#);
    reply(&mut e, &old, r#"{"error":[],"result":{"open":{}}}"#);
    place(&mut e, 85);
    assert!(requests(&mut e).iter().any(|r| r.url.ends_with("AddOrder")));
}

#[test]
fn beta_slow_reconcile_joins_reasks_and_only_a_clean_retry_releases() {
    slow_reconcile(false);
}

#[test]
fn beta_slow_fresh_read_releases_after_three_engine_reasks() {
    slow_reconcile(true);
}

fn slow_reconcile(held_completes_cleanly: bool) {
    let (mut e, _, _) = ready(false);
    let collect = |e: &mut safe_cex_engine::Engine<safe_cex_venue_kraken::KrakenSpot>| {
        e.drain_plain().collect::<Vec<_>>()
    };
    let read = |actions: &[Action]| {
        actions
            .iter()
            .find_map(|a| match a {
                Action::Http(r) if r.url.ends_with("OpenOrders") => Some(r.clone()),
                _ => None,
            })
            .expect("a reconcile read")
    };
    let place =
        |e: &mut safe_cex_engine::Engine<safe_cex_venue_kraken::KrakenSpot>, now, command| {
            e.handle(
                now,
                Event::Command(Command::PlaceOrders {
                    command,
                    orders: vec![opts("limit", 99.)],
                }),
            );
        };
    let respond = |e: &mut safe_cex_engine::Engine<safe_cex_venue_kraken::KrakenSpot>,
                   now,
                   request: &safe_cex_engine::HttpRequest,
                   status,
                   body: &str| {
        e.handle(
            now,
            Event::HttpResponse {
                request: request.id,
                response: safe_cex_engine::Response {
                    status,
                    headers: "",
                    body,
                },
            },
        );
    };
    let refused = |actions: &[Action]| {
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("AddOrder")))
        );
        assert!(
            actions.iter().any(|a| matches!(a,
            Action::Notice(Notice::CommandFailed { error, .. })
                if error.outcome == Some(safe_cex_engine::Outcome::NotSent)
                    && error.message.contains("confirm"))),
            "{actions:?}"
        );
    };
    place(&mut e, NOW, 180);
    let sent = collect(&mut e);
    let write = sent
        .iter()
        .find_map(|a| match a {
            Action::Http(r) if r.url.ends_with("AddOrder") => Some(r.clone()),
            _ => None,
        })
        .unwrap();
    respond(&mut e, NOW, &write, 503, "<html>");
    let mut log = collect(&mut e);
    let held = read(&log);
    // These are the engine's captured re-ask wakes, while the original read is held.
    let fire = |e: &mut safe_cex_engine::Engine<safe_cex_venue_kraken::KrakenSpot>,
                log: &mut Vec<Action>,
                offset: f64| {
        let timer = log
            .iter()
            .rev()
            .find_map(|a| match a {
                Action::SetTimer { timer, at_ms } if *at_ms == NOW + offset => Some(*timer),
                _ => None,
            })
            .expect("the engine reconcile wake");
        e.handle(NOW + offset, Event::TimerFired { timer });
        let out = collect(e);
        log.extend(out.iter().cloned());
        out
    };
    for offset in [1000., 3000., 7000.] {
        let out = fire(&mut e, &mut log, offset);
        assert!(
            !out.iter()
                .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("OpenOrders"))),
            "a re-ask must join the original read: {out:?}"
        );
    }
    if held_completes_cleanly {
        place(&mut e, NOW + 7050., 181);
        refused(&collect(&mut e));
        respond(
            &mut e,
            NOW + 7100.,
            &held,
            200,
            r#"{"error":[],"result":{"open":{}}}"#,
        );
        let completed = collect(&mut e);
        assert!(
            !completed.iter().any(|a| matches!(a,
            Action::Http(r) if r.url.ends_with("OpenOrders"))),
            "the original clean read must not owe a spurious successor: {completed:?}"
        );
        place(&mut e, NOW + 7200., 182);
        assert!(
            collect(&mut e).iter().any(|a| matches!(a,
            Action::Http(r) if r.url.ends_with("AddOrder"))),
            "the original held read releases the fence"
        );
        return;
    }
    // Failure preserves the fence; a later engine wake supplies another read.
    respond(&mut e, NOW + 7100., &held, 503, "<html>");
    log.extend(collect(&mut e));
    place(&mut e, NOW + 7200., 181);
    refused(&collect(&mut e));
    let second = read(&fire(&mut e, &mut log, 15000.));
    respond(
        &mut e,
        NOW + 15100.,
        &second,
        200,
        r#"{"error":[],"result":{"open":{"unknown":{"descr":{}}}}}"#,
    );
    log.extend(collect(&mut e));
    place(&mut e, NOW + 15200., 182);
    refused(&collect(&mut e));
    let third = read(&fire(&mut e, &mut log, 31000.));
    respond(
        &mut e,
        NOW + 31100.,
        &third,
        200,
        r#"{"error":[],"result":{"open":{}}}"#,
    );
    collect(&mut e);
    place(&mut e, NOW + 31200., 183);
    assert!(
        collect(&mut e)
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("AddOrder")))
    );
}

fn add_order_answer(
    e: &mut safe_cex_engine::Engine<safe_cex_venue_kraken::KrakenSpot>,
    command: u32,
    body: &str,
) -> Vec<Action> {
    e.handle(
        NOW,
        Event::Command(Command::PlaceOrders {
            command,
            orders: vec![opts("limit", 99.)],
        }),
    );
    let write = requests(e)
        .into_iter()
        .find(|r| r.url.ends_with("AddOrder"))
        .unwrap();
    reply(e, &write, body);
    e.drain_plain().collect()
}
fn spot_outcome(actions: &[Action]) -> Option<safe_cex_engine::Outcome> {
    actions.iter().find_map(|a| match a {
        Action::Notice(Notice::CommandFailed { error, .. }) => error.outcome,
        _ => None,
    })
}

#[test]
fn mixed_spot_errors_stay_unknown_without_signature_replay() {
    use safe_cex_engine::Outcome;
    for ambiguous in ["EService:Unavailable", "EGeneral:Internal error"] {
        for refusal in ["EAPI:Invalid signature", "EOrder:Insufficient funds"] {
            for codes in [[ambiguous, refusal], [refusal, ambiguous]] {
                let (mut e, _, _) = ready(false);
                let body = serde_json::json!({ "error": codes }).to_string();
                let settled = add_order_answer(&mut e, 90, &body);
                assert!(
                    !settled
                        .iter()
                        .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("AddOrder"))),
                    "must not replay an ambiguous placement: {body}"
                );
                assert_eq!(spot_outcome(&settled), Some(Outcome::Unknown), "{body}");
                e.handle(
                    NOW,
                    Event::Command(Command::PlaceOrders {
                        command: 91,
                        orders: vec![opts("limit", 99.)],
                    }),
                );
                assert!(
                    !requests(&mut e).iter().any(|r| r.url.ends_with("AddOrder")),
                    "placement stays fenced: {body}"
                );
            }
        }
    }
}

#[test]
fn native_spot_rate_limits_stay_unknown_until_reconciled() {
    use safe_cex_engine::{ErrorKind, Outcome};
    for code in ["EAPI:Rate limit exceeded", "EOrder:Rate limit exceeded"] {
        let (mut e, _, _) = ready(false);
        let body = serde_json::json!({ "error": [code] }).to_string();
        let settled = add_order_answer(&mut e, 90, &body);
        let error = settled
            .iter()
            .find_map(|a| match a {
                Action::Notice(Notice::CommandFailed { command: 90, error }) => Some(error),
                _ => None,
            })
            .expect("placement failure");
        assert_eq!(error.outcome, Some(Outcome::Unknown), "{code}");
        assert_eq!(error.kind, Some(ErrorKind::RateLimited), "{code}");
        assert_eq!(error.venue_code.as_deref(), Some(code));
        assert!(
            !settled
                .iter()
                .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("AddOrder"))),
            "must not replay a rate-limited placement: {code}"
        );
        let read = settled
            .iter()
            .find_map(|a| match a {
                Action::Http(r) if r.url.ends_with("OpenOrders") => Some(r.clone()),
                _ => None,
            })
            .expect("placement reconciliation");
        e.handle(
            NOW,
            Event::Command(Command::PlaceOrders {
                command: 91,
                orders: vec![opts("limit", 99.)],
            }),
        );
        assert!(
            !requests(&mut e).iter().any(|r| r.url.ends_with("AddOrder")),
            "placement stays fenced: {code}"
        );
        reply(&mut e, &read, r#"{"error":[],"result":{"open":{}}}"#);
        let _ = add_order_answer(&mut e, 92, r#"{"error":["EOrder:Insufficient funds"]}"#);
    }
}

#[test]
fn documented_spot_errors_refuse_and_leave_no_fence() {
    for code in [
        "ETrade:Invalid request",
        "EService:Market in cancel_only mode",
        "EService:Market in post_only mode",
    ] {
        let (mut e, _, _) = ready(false);
        let body = format!(r#"{{"error":["{code}"]}}"#);
        let settled = add_order_answer(&mut e, 90, &body);
        assert_eq!(
            spot_outcome(&settled),
            Some(safe_cex_engine::Outcome::Rejected),
            "{code}"
        );
        let _ = add_order_answer(&mut e, 91, r#"{"error":["EOrder:Insufficient funds"]}"#);
    }
}

#[test]
fn an_unlisted_spot_error_stays_unknown_and_clears_on_the_next_read() {
    let (mut e, _, _) = ready(false);
    let settled = add_order_answer(&mut e, 90, r#"{"error":["EFuture:Unlisted"]}"#);
    assert_eq!(
        spot_outcome(&settled),
        Some(safe_cex_engine::Outcome::Unknown)
    );
    let read = settled
        .iter()
        .find_map(|a| match a {
            Action::Http(r) if r.url.ends_with("OpenOrders") => Some(r.clone()),
            _ => None,
        })
        .expect("the read starts with the answer");
    e.handle(
        NOW,
        Event::Command(Command::PlaceOrders {
            command: 91,
            orders: vec![opts("limit", 99.)],
        }),
    );
    assert!(
        !requests(&mut e).iter().any(|r| r.url.ends_with("AddOrder")),
        "fenced"
    );
    reply(&mut e, &read, r#"{"error":[],"result":{"open":{}}}"#);
    let _ = add_order_answer(&mut e, 92, r#"{"error":["EOrder:Insufficient funds"]}"#);
}

#[test]
fn reduce_only_position_is_closed_stays_unknown() {
    let (mut e, _, _) = ready(false);
    let settled = add_order_answer(
        &mut e,
        90,
        r#"{"error":["EOrder:Reduce only:Position is closed"]}"#,
    );
    assert_eq!(
        spot_outcome(&settled),
        Some(safe_cex_engine::Outcome::Unknown)
    );
}

#[test]
fn a_fence_an_unreadable_order_holds_says_why() {
    let (mut e, _, _) = ready(false);
    let settled = add_order_answer(&mut e, 90, r#"{"error":["EFuture:Unlisted"]}"#);
    let read = settled
        .iter()
        .find_map(|a| match a {
            Action::Http(r) if r.url.ends_with("OpenOrders") => Some(r.clone()),
            _ => None,
        })
        .expect("the read starts with the answer");
    reply(
        &mut e,
        &read,
        r#"{"error":[],"result":{"open":{"O1":{"status":"open","descr":{"pair":"XBT/USD","type":"sideways","ordertype":"limit","price":"1"},"vol":"1","vol_exec":"0"}}}}"#,
    );
    e.handle(
        NOW,
        Event::Command(Command::PlaceOrders {
            command: 91,
            orders: vec![opts("limit", 99.)],
        }),
    );
    let held = safe_cex_engine::test_support::prepared_actions(&mut e, NOW)
        .into_iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandFailed { error, .. }) => Some(error.message),
            _ => None,
        })
        .expect("refused");
    assert!(held.contains("Cancel that order on Kraken"), "{held}");
}

#[test]
fn a_nuke_account_cancel_sends_cancel_all_with_no_order_in_the_store() {
    let (mut e, _, _) = ready(false);
    assert!(e.capabilities().nuke_account_cancel);
    e.handle(
        NOW,
        Event::Command(Command::Venue {
            command: 85,
            action: safe_cex_engine::VenueAction::CancelAccountOrders,
        }),
    );
    let sent = requests(&mut e).pop().expect("a cancel-all request");
    assert!(sent.url.ends_with("/0/private/CancelAll"), "{}", sent.url);
    reply(&mut e, &sent, r#"{"error":[],"result":{"count":0}}"#);
    assert!(
        e.drain_plain()
            .any(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 85, .. })))
    );
}

#[test]
fn a_symbol_cancel_never_sends_the_account_wide_cancel() {
    let (mut e, _, _) = ready(false);
    e.handle(
        NOW,
        Event::Command(Command::CancelSymbolOrders {
            command: 86,
            symbol: String::new(),
        }),
    );
    assert!(!requests(&mut e).iter().any(|r| r.url.contains("CancelAll")));
}

/// Its row can still be on its way.
#[test]
fn a_symbol_cancel_names_a_single_order_that_was_just_accepted() {
    let (mut e, _, _) = ready(false);
    e.handle(
        NOW,
        Event::Command(Command::PlaceOrders {
            command: 87,
            orders: vec![opts("limit", 99.)],
        }),
    );
    let place = requests(&mut e).pop().unwrap();
    reply(
        &mut e,
        &place,
        r#"{"error":[],"result":{"txid":["NEW-1"]}}"#,
    );
    assert!(done(&mut e, 87).is_ok());
    assert!(e.store().order("NEW-1").is_none());
    e.handle(
        NOW,
        Event::Command(Command::CancelSymbolOrders {
            command: 88,
            symbol: "XBT/USD".into(),
        }),
    );
    let (mut named, mut ended) = (Vec::new(), false);
    while !ended {
        let actions = safe_cex_engine::test_support::prepared_actions(&mut e, NOW);
        assert!(!actions.is_empty(), "{named:?}");
        for action in actions {
            match action {
                Action::Http(cancel) => {
                    assert!(cancel.url.ends_with("/0/private/CancelOrder"));
                    named.push(cancel.body.clone().unwrap());
                    reply(&mut e, &cancel, r#"{"error":[],"result":{"count":1}}"#);
                }
                Action::Notice(Notice::CommandDone { command: 88, .. }) => ended = true,
                Action::Notice(Notice::CommandFailed { error, .. }) => panic!("{error:?}"),
                _ => {}
            }
        }
    }
    let of_new = named.iter().filter(|body| body.contains("NEW-1")).count();
    assert_eq!(of_new, 1, "{named:?}");
}

fn queued_write_after_native_failure(case: &str, body: &str, unknown: bool) {
    use safe_cex_engine::{Method, Outcome};
    let (mut e, _, _) = ready(false);
    e.handle(
        NOW,
        Event::Command(Command::PlaceOrders {
            command: 901,
            orders: vec![opts("limit", 99.)],
        }),
    );
    let first = requests(&mut e)
        .into_iter()
        .find(|r| r.url.ends_with("AddOrder"))
        .unwrap();
    let next = if case == "place" {
        Command::PlaceOrders {
            command: 902,
            orders: vec![opts("limit", 98.)],
        }
    } else {
        Command::AmendOrder {
            command: 902,
            id: "O-100".into(),
            price: Some(98.),
            amount: None,
        }
    };
    e.handle(NOW, Event::Command(next));
    let queued = safe_cex_engine::test_support::prepared_actions(&mut e, NOW);
    assert!(!queued.iter().any(|a| matches!(a, Action::Http(r)
        if r.url.ends_with("AddOrder") || r.url.ends_with("AmendOrder"))));
    assert!(!queued.iter().any(|a| matches!(
        a,
        Action::Notice(Notice::CommandFailed { command: 902, .. })
    )));
    reply(&mut e, &first, body);
    let actions = safe_cex_engine::test_support::prepared_actions(&mut e, NOW);
    let error = actions
        .iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandFailed {
                command: 901,
                error,
            }) => Some(error),
            _ => None,
        })
        .expect("first command completes");
    assert_eq!(
        error.outcome,
        Some(if unknown {
            Outcome::Unknown
        } else {
            Outcome::Rejected
        })
    );
    let paths: Vec<_> = actions
        .iter()
        .filter_map(|a| match a {
            Action::Http(r)
                if r.method == Method::Post
                    && (r.url.ends_with("AddOrder") || r.url.ends_with("AmendOrder")) =>
            {
                Some(r.url.clone())
            }
            _ => None,
        })
        .collect();
    if unknown {
        e.handle(
            NOW,
            Event::Command(Command::PlaceOrders {
                command: 903,
                orders: vec![opts("limit", 97.)],
            }),
        );
        let blocked = safe_cex_engine::test_support::prepared_actions(&mut e, NOW);
        assert!(
            blocked.iter().any(|a| matches!(a,
            Action::Notice(Notice::CommandFailed { command: 903, error })
                if error.outcome == Some(Outcome::NotSent) && error.message.contains("confirm"))),
            "fresh entry must demonstrate that the uncertainty fence is still held"
        );
        assert!(
            !blocked
                .iter()
                .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("AddOrder")))
        );
        assert!(
            paths.is_empty(),
            "queued {case} bypassed uncertainty before any reconciliation response: {paths:?}"
        );
        assert!(actions.iter().any(|action| matches!(action,
            Action::Notice(Notice::CommandFailed { command: 902, error })
                if error.outcome == Some(Outcome::NotSent)
                    && error.message.replace("Check your open orders", "Check Open Orders").contains("Check Open Orders"))));
        let read = actions
            .iter()
            .find_map(|action| match action {
                Action::Http(request) if request.url.ends_with("OpenOrders") => Some(request),
                _ => None,
            })
            .expect("uncertain placement starts reconciliation");
        reply(&mut e, read, OPEN);
        assert!(
            requests(&mut e).iter().all(|request| {
                !request.url.ends_with("AddOrder") && !request.url.ends_with("AmendOrder")
            }),
            "reconciliation must not replay the refused queue"
        );
        e.handle(
            NOW,
            Event::Command(Command::PlaceOrders {
                command: 904,
                orders: vec![opts("limit", 96.)],
            }),
        );
        assert!(
            requests(&mut e)
                .iter()
                .any(|request| request.url.ends_with("AddOrder")),
            "a fresh explicit retry is allowed after reconciliation"
        );
    } else {
        assert_eq!(paths.len(), 1, "definitive refusal may advance the queue");
    }
}

#[test]
fn api_rate_failure_refuses_already_queued_place() {
    queued_write_after_native_failure("place", r#"{"error":["EAPI:Rate limit exceeded"]}"#, true);
}
#[test]
fn order_rate_failure_refuses_already_queued_amend() {
    queued_write_after_native_failure("amend", r#"{"error":["EOrder:Rate limit exceeded"]}"#, true);
}
#[test]
fn mixed_service_signature_failure_refuses_already_queued_place() {
    queued_write_after_native_failure(
        "place",
        r#"{"error":["EService:Unavailable","EAPI:Invalid signature"]}"#,
        true,
    );
}
#[test]
fn mixed_signature_internal_failure_refuses_already_queued_amend() {
    queued_write_after_native_failure(
        "amend",
        r#"{"error":["EAPI:Invalid signature","EGeneral:Internal error"]}"#,
        true,
    );
}
#[test]
fn definitive_refusal_advances_queued_place() {
    queued_write_after_native_failure("place", r#"{"error":["EOrder:Insufficient funds"]}"#, false);
}
#[test]
fn definitive_refusal_advances_queued_amend() {
    queued_write_after_native_failure("amend", r#"{"error":["EOrder:Insufficient funds"]}"#, false);
}

#[test]
fn unknown_or_partial_write_refuses_queued_mutations_but_keeps_cancels() {
    use safe_cex_engine::Outcome;
    for partial in [false, true] {
        let (mut e, _, _) = ready(false);
        let orders = if partial {
            vec![opts("limit", 99.), opts("limit", 98.)]
        } else {
            vec![opts("limit", 99.)]
        };
        e.handle(
            NOW,
            Event::Command(Command::PlaceOrders {
                command: 901,
                orders,
            }),
        );
        let mut first = requests(&mut e)
            .into_iter()
            .find(|r| r.url.ends_with("AddOrder"))
            .unwrap();
        for command in [
            Command::PlaceOrders {
                command: 902,
                orders: vec![opts("limit", 97.)],
            },
            Command::AmendOrder {
                command: 903,
                id: "O-100".into(),
                price: Some(96.),
                amount: None,
            },
            Command::CancelOrders {
                command: 904,
                ids: vec!["O-CANCEL".into()],
            },
        ] {
            e.handle(NOW, Event::Command(command));
        }
        let queued = safe_cex_engine::test_support::prepared_actions(&mut e, NOW);
        assert!(!queued.iter().any(|a| matches!(a, Action::Http(_))));
        if partial {
            reply(
                &mut e,
                &first,
                r#"{"error":[],"result":{"txid":["accepted-entry"]}}"#,
            );
            first = requests(&mut e)
                .into_iter()
                .find(|r| r.url.ends_with("AddOrder"))
                .unwrap();
        }
        reply(
            &mut e,
            &first,
            if partial {
                r#"{"error":["EOrder:Insufficient funds"]}"#
            } else {
                r#"{"error":["EAPI:Rate limit exceeded"]}"#
            },
        );
        let settled = safe_cex_engine::test_support::prepared_actions(&mut e, NOW);
        let failed = settled
            .iter()
            .find_map(|a| match a {
                Action::Notice(Notice::CommandFailed {
                    command: 901,
                    error,
                }) => Some(error),
                _ => None,
            })
            .expect("the original command settles");
        assert_eq!(failed.outcome, Some(Outcome::Unknown));
        if partial {
            assert_eq!(
                failed.partial.as_ref().unwrap().order_ids,
                ["accepted-entry"]
            );
        }
        for expected in [902, 903] {
            assert!(settled.iter().any(|a| matches!(a,
                Action::Notice(Notice::CommandFailed { command, error })
                    if *command == expected && error.outcome == Some(Outcome::NotSent))));
        }
        let writes: Vec<_> = settled
            .iter()
            .filter_map(|a| match a {
                Action::Http(r)
                    if r.url.ends_with("AddOrder")
                        || r.url.ends_with("AmendOrder")
                        || r.url.ends_with("CancelOrder") =>
                {
                    Some(r)
                }
                _ => None,
            })
            .collect();
        assert_eq!(writes.len(), 1);
        assert!(writes[0].url.ends_with("CancelOrder"));
        reply(&mut e, writes[0], r#"{"error":[],"result":{"count":1}}"#);
        let after_cancel = safe_cex_engine::test_support::prepared_actions(&mut e, NOW);
        assert!(
            after_cancel
                .iter()
                .any(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 904, .. })))
        );
        assert!(!after_cancel.iter().any(|a| matches!(a, Action::Http(r)
            if r.url.ends_with("AddOrder") || r.url.ends_with("AmendOrder"))));
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn a_write_refused_before_the_host_sends_it_names_its_command_and_reports_not_sent() {
    let (mut e, _, _) = ready(false);
    e.handle(
        NOW,
        Event::Command(Command::PlaceOrders {
            command: 61,
            orders: vec![opts("limit", 99.)],
        }),
    );
    let write = requests(&mut e).pop().unwrap();
    assert_eq!(e.http_write_commands(write.id), [61]);
    e.legacy_http_not_sent(
        NOW,
        write.id,
        safe_cex_engine::request_context::Error::Revoked,
        safe_cex_engine::VenueError::new("The command ran out of time."),
    );
    let out: Vec<_> = e.drain_plain().collect();
    assert!(
        !out.iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("AddOrder")))
    );
    assert!(out.iter().any(|a| matches!(a,
        Action::Notice(Notice::CommandFailed { command: 61, error })
            if error.outcome == Some(safe_cex_engine::Outcome::NotSent))));
}

/// TEAL-1219: Kraken counts each order on a pair (1) and drains the count by 1/s; 60 blocks.
#[test]
fn a_long_scaled_order_stays_inside_the_order_counter() {
    for legs in [100, 340] {
        let (mut e, _, _) = ready(false);
        let orders = (0..legs).map(|_| opts("limit", 99.)).collect();
        let ladder = safe_cex_engine::test_support::ladder(&mut e, NOW, orders, |r, n| {
            (r.url.ends_with("AddOrder"))
                .then(|| format!(r#"{{"error":[],"result":{{"txid":["O-{n}"]}}}}"#))
        });
        assert_eq!(ladder.placed(), legs);
        let (mut counter, mut last) = (0_f64, NOW);
        for at in ladder.sent {
            counter = (counter - (at - last) / 1_000.).max(0.) + 1.;
            last = at;
            assert!(counter <= 60., "{counter}");
        }
    }
}

fn long_ladder(
    legs: usize,
    order: PlaceOrderOpts,
    commands: Vec<(usize, Command)>,
    between: bool,
) -> safe_cex_engine::test_support::Interrupted {
    let (mut e, _, _) = ready(false);
    let orders = vec![order; legs];
    safe_cex_engine::test_support::interrupted(&mut e, NOW, orders, commands, between, |r, n| {
        let result = match r.url.rsplit('/').next().unwrap() {
            "AddOrder" => format!(r#"{{"txid":["O-{n}"]}}"#),
            "AmendOrder" => r#"{"amend_id":"A-1"}"#.into(),
            "CancelOrder" if r.body.as_deref().unwrap().contains("txid=O-5&") => {
                return Some(r#"{"error":["EOrder:Unknown order"]}"#.into());
            }
            "CancelOrder" | "CancelAll" => r#"{"count":1}"#.into(),
            _ => return None,
        };
        Some(format!(r#"{{"error":[],"result":{result}}}"#))
    })
}
use safe_cex_engine::test_support::LADDER;
const STOPPED: &str = "Placed 50 of 200 orders. 150 weren’t sent because you cancelled the orders.";

/// TEAL-1219: cancelling one of a long scaled order's orders ends it, and does not wait for it.
#[test]
fn a_cancel_of_one_leg_ends_a_long_scaled_order_at_once() {
    for between in [false, true] {
        let cancel = Command::CancelOrders {
            command: 2,
            ids: vec!["O-3".into()],
        };
        let run = long_ladder(200, opts("limit", 99.), vec![(50, cancel)], between);
        assert_eq!(run.count("AddOrder"), 50);
        run.follows_at_once(50, "CancelOrder");
        assert_eq!(run.stopped(LADDER), (50, STOPPED));
        assert!(run.result(2).is_ok());
    }
}

/// The symbol's cancel also covers the leg in flight when it came, whose row has not streamed,
/// and goes on past an order that is already gone.
#[test]
fn a_symbol_cancel_ends_a_long_scaled_order_and_covers_the_leg_in_flight() {
    for between in [false, true] {
        let cancel = Command::CancelSymbolOrders {
            command: 2,
            symbol: "XBT/USD".into(),
        };
        let run = long_ladder(200, opts("limit", 99.), vec![(50, cancel)], between);
        assert_eq!(run.count("AddOrder"), 50);
        run.follows_at_once(50, "CancelOrder");
        assert_eq!(run.stopped(LADDER), (50, STOPPED));
        let covered = |id: &str| {
            (run.sent.iter())
                .any(|(_, r)| r.contains("CancelOrder") && r.contains(&format!("txid={id}")))
        };
        assert!(covered("O-100"), "the order that already rested");
        assert!((0..50).all(|leg| covered(&format!("O-{leg}"))));
        run.succeeded(2);
    }
}

#[test]
fn a_nuke_ends_a_long_scaled_order_and_nothing_follows_it() {
    for between in [false, true] {
        let nuke = Command::Venue {
            command: 2,
            action: safe_cex_engine::VenueAction::CancelAccountOrders,
        };
        let queued = Command::PlaceOrders {
            command: 3,
            orders: vec![opts("limit", 98.); 2],
        };
        let run = long_ladder(
            200,
            opts("limit", 99.),
            vec![(50, queued), (50, nuke)],
            between,
        );
        assert_eq!(run.stopped(LADDER), (50, STOPPED));
        assert_eq!(
            run.count("AddOrder"),
            50,
            "the queued placement never starts"
        );
        assert!(run.stopped(3).1.starts_with("Placed 0 of 2 orders."));
        run.follows_at_once(50, "CancelAll");
        assert!(run.sent.last().unwrap().1.contains("CancelAll"));
        assert!(run.result(2).is_ok());
    }
}

/// TEAL-1219: closing positions never waits behind a long scaled order, which goes on after it.
#[test]
fn a_close_goes_ahead_of_a_long_scaled_order() {
    for between in [false, true] {
        let close = Command::PlaceOrders {
            command: 2,
            orders: vec![opts("market", 0.); 2],
        };
        let run = long_ladder(200, opts("limit", 99.), vec![(50, close)], between);
        run.close_goes_first(50, "ordertype=market");
        run.succeeded(2);
        run.succeeded(LADDER);
    }
}

#[test]
fn an_unrelated_amend_or_cancel_runs_between_two_legs() {
    for between in [false, true] {
        let amend = Command::AmendOrder {
            command: 2,
            id: "O-100".into(),
            price: Some(98.),
            amount: None,
        };
        let cancel = Command::CancelOrders {
            command: 3,
            ids: vec!["O-100".into()],
        };
        let run = long_ladder(
            200,
            opts("limit", 99.),
            vec![(50, amend), (60, cancel)],
            between,
        );
        run.follows_at_once(50, "AmendOrder");
        run.follows_at_once(60, "CancelOrder");
        assert!(run.result(2).is_ok() && run.result(3).is_ok());
        let ids = run.result(LADDER).as_ref().unwrap();
        assert_eq!(ids.matches("O-").count(), 200);
    }
}

/// Three minutes of the first are left when the second's caller gives up.
#[test]
fn a_placement_queued_past_its_deadline_is_never_sent() {
    let second = Command::PlaceOrders {
        command: 2,
        orders: vec![opts("limit", 98.); 2],
    };
    let run = long_ladder(340, opts("limit", 99.), vec![(1, second)], false);
    assert!(run.result(LADDER).is_ok());
    assert_eq!(run.count("AddOrder"), 340);
    let refused = run.result(2).as_ref().unwrap_err();
    assert_eq!(refused.outcome, Some(safe_cex_engine::Outcome::NotSent));
    assert_eq!(refused.message, "This wasn’t sent because time ran out.");
}

mod several_cancelled {
    //! TEAL-1306: a cancel of several orders sends every cancel it can and answers for each order.
    use super::*;
    use safe_cex_engine::test_support::{cancel_several, cancel_several_named, rest_orders};

    const IDS: [&str; 3] = ["OAAAAA-00001", "OAAAAA-00002", "OAAAAA-00003"];
    const MISSING: &str = "OAAAAA-00009";

    /// Each cancel is accepted but that of `refused`.
    fn answer(r: &safe_cex_engine::HttpRequest, refused: &str) -> Option<String> {
        let named = format!("{} {}", r.url, r.body.as_deref().unwrap_or_default());
        let ours = r.url.ends_with("/CancelOrder");
        let refuses = !refused.is_empty() && named.contains(refused);
        ours.then(|| match refuses {
            true => r#"{"error":["EOrder:Invalid order"]}"#.to_owned(),
            false => r#"{"error":[],"result":{"count":1}}"#.to_owned(),
        })
    }

    #[test]
    fn a_missing_order_in_any_place_blocks_no_other() {
        for at in 0..=3 {
            let (mut e, _, _) = ready(false);
            rest_orders(&mut e, "XBT/USD", &IDS);
            let mut ids = IDS.to_vec();
            ids.insert(at, MISSING);
            let run = cancel_several_named(&mut e, NOW, "XBT/USD", &ids, |r| answer(r, ""));
            run.sends(&IDS, MISSING);
            let mut expected = ["applied"; 4];
            expected[at] = "notSent";
            run.gives(&expected);
        }
    }

    #[test]
    fn a_refused_cancel_in_any_place_stops_no_other() {
        for at in 0..3 {
            let (mut e, _, _) = ready(false);
            rest_orders(&mut e, "XBT/USD", &IDS);
            let run = cancel_several(&mut e, NOW, &IDS, |r| answer(r, IDS[at]));
            run.sends(&IDS, MISSING);
            let mut expected = ["applied"; 3];
            expected[at] = "notSent";
            run.gives(&expected);
        }
    }
}
