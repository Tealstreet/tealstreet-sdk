use super::*;

fn fresh(e: &mut Engine<Coinbase>, command_id: u32) -> Vec<Action> {
    let mut o = opts();
    o.client_order_id = Some(format!("fresh-{command_id}"));
    command(
        e,
        Command::PlaceOrders {
            command: command_id,
            orders: vec![o],
        },
    )
}
fn refuse_if_dispatched(e: &mut Engine<Coinbase>, actions: &[Action]) {
    // Exercise the old overwrite-and-refuse path as well as the fixed early refusal.
    if let Some(r) = requests(actions).into_iter().find(|r| {
        matches!(
            packet(r)["method"].as_str(),
            Some("private/cancel" | "private/set_leverage")
        )
    }) {
        let body = json!({"jsonrpc":"2.0","id":packet(&r)["id"],"error":fixtures()["insufficient_margin"]}).to_string();
        e.handle(
            safe_cex_engine::test_support::dispatch_now(e),
            Event::HttpResponse {
                request: r.id,
                response: Response {
                    status: 200,
                    headers: "",
                    body: &body,
                },
            },
        );
        prepared_now(e);
    }
}
#[test]
fn duplicate_cancel_cannot_clear_the_original_unknown_fence() {
    let mut e = engine();
    let r = place(&mut e, opts());
    reply(&mut e, &r, fixtures()["partial"].clone());
    let a = command(
        &mut e,
        Command::CancelOrders {
            command: 2,
            ids: vec!["USDC-94166".into()],
        },
    );
    let cancel = requests(&a).pop().unwrap();
    e.handle(
        safe_cex_engine::test_support::dispatch_now(&e).max(1002.),
        Event::HttpFailed {
            request: cancel.id,
            error: "synthetic loss",
        },
    );
    let a = prepared_now(&mut e);
    let read = requests(&a)
        .into_iter()
        .find(|r| packet(r)["method"] == "private/get_order_state")
        .unwrap();
    let a = command(
        &mut e,
        Command::CancelOrders {
            command: 3,
            ids: vec!["USDC-94166".into()],
        },
    );
    refuse_if_dispatched(&mut e, &a);
    assert!(
        requests(&fresh(&mut e, 4)).is_empty(),
        "a later refusal must not erase older uncertainty"
    );
    assert!(
        requests(&a)
            .iter()
            .all(|r| packet(r)["method"] != "private/cancel")
    );
    assert!(a.iter().any(|a|matches!(a,Action::Notice(Notice::CommandFailed{command:3,error}) if error.outcome==Some(Outcome::NotSent))));
    let a = reply(&mut e, &read, fixtures()["partial"]["order"].clone());
    assert!(
        requests(&fresh(&mut e, 5)).is_empty(),
        "unchanged read keeps original uncertainty"
    );
    let timer = a
        .iter()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms < 10000. => Some((*timer, *at_ms)),
            _ => None,
        })
        .unwrap();
    e.handle(timer.1, Event::TimerFired { timer: timer.0 });
    let a = prepared_now(&mut e);
    let read = requests(&a)
        .into_iter()
        .find(|r| packet(r)["method"] == "private/get_order_state")
        .unwrap();
    let mut canceled = fixtures()["partial"]["order"].clone();
    canceled["order_state"] = json!("cancelled");
    reply(&mut e, &read, canceled);
    assert!(
        requests(&fresh(&mut e, 6))
            .iter()
            .any(|r| packet(r)["method"] == "private/buy"),
        "terminal original read releases its fence"
    );
}
#[test]
fn overlapping_leverage_cannot_replace_the_first_attempts_recovery() {
    let mut e = engine();
    let a = command(
        &mut e,
        Command::SetLeverage {
            command: 1,
            symbol: SYMBOL.into(),
            leverage: 5.,
            side: None,
        },
    );
    let first = requests(&a).pop().unwrap();
    let a = command(
        &mut e,
        Command::SetLeverage {
            command: 2,
            symbol: SYMBOL.into(),
            leverage: 7.,
            side: None,
        },
    );
    refuse_if_dispatched(&mut e, &a);
    e.handle(
        safe_cex_engine::test_support::dispatch_now(&e).max(1002.),
        Event::HttpFailed {
            request: first.id,
            error: "synthetic loss",
        },
    );
    let a = prepared_now(&mut e);
    assert!(
        requests(&a)
            .iter()
            .any(|r| packet(r)["method"] == "private/get_leverage"),
        "first attempt retains its native read-back"
    );
    assert!(requests(&fresh(&mut e, 3)).is_empty());
}
fn protection() -> PlaceOrderOpts {
    let mut o = opts();
    o.kind = OrderType::StopLoss;
    o.side = OrderSide::Sell;
    o.reduce_only = Some(true);
    o.price = Some(60000.);
    o.trigger_type = Some(StopTriggerType::MarkPrice);
    o
}
fn protective_row() -> Value {
    let mut row = fixtures()["partial"]["order"].clone();
    row["direction"] = json!("sell");
    row["order_type"] = json!("stop_market");
    row["reduce_only"] = json!(true);
    row["price"] = json!("market_price");
    row["trigger_price"] = json!(60000.);
    row["trigger"] = json!("mark_price");
    row["filled_amount"] = json!(0.);
    row["order_state"] = json!("untriggered");
    row
}
#[test]
fn a_standalone_exit_takes_the_source_named_for_its_leg() {
    use StopTriggerType::{IndexPrice, LastPrice, MarkPrice};
    for (kind, sl, tp, plain, sent) in [
        (
            OrderType::StopLoss,
            Some(MarkPrice),
            None,
            None,
            "mark_price",
        ),
        (
            OrderType::StopLoss,
            Some(MarkPrice),
            Some(LastPrice),
            None,
            "mark_price",
        ),
        (
            OrderType::StopLoss,
            Some(MarkPrice),
            None,
            Some(IndexPrice),
            "mark_price",
        ),
        (
            OrderType::StopLoss,
            None,
            None,
            Some(MarkPrice),
            "mark_price",
        ),
        (OrderType::StopLoss, None, None, None, "last_price"),
        (
            OrderType::TakeProfit,
            Some(MarkPrice),
            None,
            None,
            "last_price",
        ),
        (
            OrderType::TakeProfit,
            None,
            Some(MarkPrice),
            None,
            "mark_price",
        ),
    ] {
        let mut o = protection();
        o.kind = kind;
        o.sl_trigger_type = sl;
        o.tp_trigger_type = tp;
        o.trigger_type = plain;
        let p = packet(&place(&mut engine(), o));
        assert_eq!(
            p["params"]["trigger"], sent,
            "{kind:?} {sl:?} {tp:?} {plain:?}"
        );
    }
}
#[test]
fn protective_ack_and_readback_must_match_trigger_price_and_basis() {
    for (field, value) in [
        ("trigger_price", json!(70000.)),
        ("trigger_price", Value::Null),
        ("trigger", json!("last_price")),
        ("trigger", Value::Null),
    ] {
        let mut e = engine();
        let r = place(&mut e, protection());
        let mut row = protective_row();
        row[field] = value;
        let a = reply(&mut e, &r, json!({"order":row,"trades":[]}));
        assert!(!done(&a), "unproven {field} cannot acknowledge protection");
        assert!(e.store().orders().is_empty());
        let read = requests(&a)
            .into_iter()
            .find(|r| packet(r)["method"] == "private/get_order_state_by_label")
            .unwrap();
        reply(&mut e, &read, json!([row]));
        assert!(e.store().orders().is_empty());
        assert!(
            requests(&fresh(&mut e, 2)).is_empty(),
            "mismatched read retains the fence"
        );
    }
    let mut e = engine();
    let r = place(&mut e, protection());
    assert!(done(&reply(
        &mut e,
        &r,
        json!({"order":protective_row(),"trades":[]})
    )));
    assert_eq!(
        e.store().order("USDC-94166").unwrap().trigger_type,
        Some(StopTriggerType::MarkPrice)
    );
}

#[test]
fn default_leverage_query_and_recovery_validate_the_native_optional_value() {
    for (custom, max, expected) in [
        (Some(Value::Null), Some(json!(50.)), Some(50.)),
        (None, Some(json!(50.)), Some(50.)),
        (Some(json!(5.)), Some(json!(50.)), Some(5.)),
        (Some(Value::Null), None, None),
        (Some(json!(5.)), None, None),
        (Some(json!(75.)), Some(json!(50.)), None),
        (Some(json!("5")), Some(json!(50.)), None),
        (Some(json!(false)), Some(json!(50.)), None),
        (Some(Value::Null), Some(json!(-1.)), None),
    ] {
        for recovery in [false, true] {
            let mut e = engine();
            let cmd = if recovery {
                Command::SetLeverage {
                    command: 1,
                    symbol: SYMBOL.into(),
                    leverage: 5.,
                    side: None,
                }
            } else {
                Command::FetchLeverage {
                    command: 1,
                    symbol: SYMBOL.into(),
                }
            };
            let a = command(&mut e, cmd);
            let mut r = requests(&a).pop().unwrap();
            if recovery {
                e.handle(
                    safe_cex_engine::test_support::dispatch_now(&e).max(1001.),
                    Event::HttpFailed {
                        request: r.id,
                        error: "synthetic loss",
                    },
                );
                r = requests(&prepared_now(&mut e))
                    .into_iter()
                    .find(|r| packet(r)["method"] == "private/get_leverage")
                    .unwrap();
            }
            let mut result = json!({"instrument_name":"BTC_USDC-PERPETUAL"});
            if let Some(value) = &custom {
                result["leverage"] = value.clone();
            }
            if let Some(value) = &max {
                result["max_leverage"] = value.clone();
            }
            let a = reply(&mut e, &r, result);
            if let Some(expected) = expected {
                assert_eq!(
                    e.store().setting(SYMBOL).map(|s| s.leverage),
                    Some(expected),
                    "valid native default/custom leverage must publish"
                );
                if !recovery {
                    assert!(done(&a));
                } else {
                    assert!(
                        requests(&fresh(&mut e, 2))
                            .iter()
                            .any(|r| packet(r)["method"] == "private/buy")
                    );
                }
            } else {
                assert!(!done(&a));
                assert!(e.store().setting(SYMBOL).is_none());
                if recovery {
                    assert!(
                        requests(&fresh(&mut e, 2)).is_empty(),
                        "malformed read must retain uncertainty"
                    );
                }
            }
        }
    }
}

#[test]
fn internal_market_limit_ack_and_readback_keep_the_original_market_intent() {
    for original in [None, Some("market"), Some("market_limit")] {
        for recovery in [false, true] {
            let mut e = engine();
            let mut o = opts();
            o.kind = OrderType::Market;
            let r = place(&mut e, o);
            let mut row = fixtures()["partial"]["order"].clone();
            row["time_in_force"] = json!("immediate_or_cancel");
            if let Some(original) = original {
                row["original_order_type"] = json!(original);
            }
            let a = if recovery {
                e.handle(
                    safe_cex_engine::test_support::dispatch_now(&e).max(1001.),
                    Event::HttpFailed {
                        request: r.id,
                        error: "synthetic loss",
                    },
                );
                let read = requests(&prepared_now(&mut e))
                    .into_iter()
                    .find(|r| packet(r)["method"] == "private/get_order_state_by_label")
                    .unwrap();
                reply(&mut e, &read, json!([row]))
            } else {
                reply(&mut e, &r, json!({"order":row,"trades":[]}))
            };
            if original.is_some() {
                assert_eq!(
                    e.store().order("USDC-94166").map(|o| o.kind),
                    Some(OrderType::Market),
                    "documented original market metadata must survive internal limit execution"
                );
                if !recovery {
                    assert!(done(&a));
                }
                assert!(
                    requests(&fresh(&mut e, 2))
                        .iter()
                        .any(|r| packet(r)["method"] == "private/buy")
                );
            } else {
                assert!(!done(&a));
                assert!(e.store().orders().is_empty());
                assert!(
                    requests(&fresh(&mut e, 2)).is_empty(),
                    "a genuine limit cannot prove a market placement"
                );
            }
        }
    }
    let mut e = engine();
    let r = place(&mut e, opts());
    let mut result = fixtures()["partial"].clone();
    result["order"]["original_order_type"] = json!("market");
    assert!(
        !done(&reply(&mut e, &r, result)),
        "original market metadata cannot prove a requested limit"
    );
    assert!(e.store().orders().is_empty());
}

#[test]
fn label_capacity_does_not_block_unlabelled_operations() {
    for command in [
        Command::CancelOrders {
            command: 2,
            ids: vec!["USDC-94166".into()],
        },
        Command::CancelSymbolOrders {
            command: 2,
            symbol: SYMBOL.into(),
        },
        Command::FetchLeverage {
            command: 2,
            symbol: SYMBOL.into(),
        },
        Command::SetLeverage {
            command: 2,
            symbol: SYMBOL.into(),
            leverage: 5.,
            side: None,
        },
    ] {
        let mut e = engine_with_labels(super::super::MAX_LABELS);
        assert_eq!(
            requests(&super::command(&mut e, command)).len(),
            1,
            "exhausted placement labels must not block risk reduction or reads"
        );
    }
    // This used to assert that a full window REFUSED a fresh label ("new labels
    // remain bounded"). That lifetime cap stopped every placement after 4096
    // orders. The window now evicts its oldest label: the bound is on memory,
    // not on orders. Reuse refusal is pinned in
    // `labels_beyond_the_window_still_refuse_reuse_of_a_live_or_recent_id`.
    let mut e = engine_with_labels(super::super::MAX_LABELS);
    assert_eq!(
        requests(&fresh(&mut e, 2)).len(),
        1,
        "a full label window evicts its oldest label instead of refusing"
    );
    assert_eq!(
        e.venue().trading_drb.used_labels.len(),
        super::super::MAX_LABELS
    );
    assert!(!e.venue().trading_drb.used_labels.contains("reserved-0"));
}

/// Place order `n` of a long run at 4 orders/s, inside drb's matching pool of
/// 5/s, so only the label window can refuse it. The run outlasts the 900 s
/// fixture token, so a re-authentication is answered when the engine asks.
fn place_paced(e: &mut Engine<Coinbase>, o: PlaceOrderOpts, n: usize) -> HttpRequest {
    e.handle(
        1000. + 250. * n as f64,
        Event::Command(Command::PlaceOrders {
            command: 1,
            orders: vec![o],
        }),
    );
    let mut actions = prepared_now(e);
    if let Some(auth) = requests(&actions)
        .into_iter()
        .find(|r| packet(r)["method"] == "public/auth")
    {
        actions = reply(e, &auth, fixtures()["auth"].clone());
    }
    let r = requests(&actions);
    assert_eq!(
        r.len(),
        1,
        "placement {n} expected a gateway write: {actions:?}"
    );
    assert_ne!(packet(&r[0])["method"], "public/auth");
    r[0].clone()
}

/// Acknowledge one placement with a native row that echoes its own label and
/// a distinct order ID, so every order in a long run is a separate live order.
fn ack_placement(e: &mut Engine<Coinbase>, r: &HttpRequest, n: usize) {
    let mut result = fixtures()["partial"].clone();
    result["order"]["label"] = packet(r)["params"]["label"].clone();
    result["order"]["order_id"] = json!(format!("USDC-{n}"));
    assert!(
        done(&reply(e, r, result)),
        "placement {n} was not confirmed"
    );
}

fn refused_as_reused(actions: &[Action]) -> bool {
    actions.iter().any(|a| {
        matches!(a, Action::Notice(Notice::CommandFailed { error, .. })
            if error.outcome == Some(Outcome::NotSent)
                && error.message.contains("client order ID was already used"))
    })
}

#[test]
fn more_than_max_labels_generated_placements_are_never_refused() {
    // A quoting client without its own IDs. Before the window, placement
    // MAX_LABELS + 1 was refused for the life of the engine.
    let mut e = engine();
    for n in 0..super::super::MAX_LABELS + 200 {
        let mut o = opts();
        o.client_order_id = None;
        let r = place_paced(&mut e, o, n);
        let label = packet(&r)["params"]["label"].as_str().unwrap().to_owned();
        assert!(label.starts_with("tealstreet-"));
        ack_placement(&mut e, &r, n);
    }
    assert_eq!(
        e.venue().trading_drb.used_labels.len(),
        super::super::MAX_LABELS
    );
}

#[test]
fn labels_beyond_the_window_still_refuse_reuse_of_a_live_or_recent_id() {
    let total = super::super::MAX_LABELS + 200;
    let mut e = engine();
    for n in 0..total {
        let mut o = opts();
        o.client_order_id = Some(format!("bot-{n}"));
        let r = place_paced(&mut e, o, n);
        ack_placement(&mut e, &r, n);
    }
    let reuse = |e: &mut Engine<Coinbase>, command: u32, id: &str| {
        let mut o = opts();
        o.client_order_id = Some(id.into());
        super::command(
            e,
            Command::PlaceOrders {
                command,
                orders: vec![o],
            },
        )
    };
    // Recent: still inside the window.
    let a = reuse(&mut e, 2, &format!("bot-{}", total - 1));
    assert!(
        requests(&a).is_empty(),
        "a recent caller ID must not resend"
    );
    assert!(refused_as_reused(&a));
    // Evicted from the window, but its order still rests on the book.
    assert!(!e.venue().trading_drb.used_labels.contains("bot-0"));
    let a = reuse(&mut e, 3, "bot-0");
    assert!(
        requests(&a).is_empty(),
        "a live order's caller ID must not resend after eviction"
    );
    assert!(refused_as_reused(&a));
    // Evicted and terminal: the ID is free again, and placement dispatches.
    let mut cancelled = e.store().order("USDC-1").unwrap().clone();
    cancelled.status = OrderStatus::Canceled;
    e.store_mut().upsert_order(cancelled);
    let a = reuse(&mut e, 4, "bot-1");
    assert_eq!(requests(&a).len(), 1);
    assert_eq!(packet(&requests(&a)[0])["params"]["label"], "bot-1");
}

/// Review at 877d4f6c: a batch reserves every label before sending, and its
/// `recovery` key only starts at send. While authentication is pending all jobs
/// wait, so 42 batches push the first batch's labels out of the window; a resubmit
/// of one must still be refused, or the queued original would later send it too.
#[test]
fn a_queued_label_evicted_from_the_window_still_refuses_reuse() {
    let mut e = engine();
    let submit = |e: &mut Engine<Coinbase>, command: u32, ids: Vec<String>| {
        let orders = ids
            .into_iter()
            .map(|id| {
                let mut o = opts();
                o.client_order_id = Some(id);
                o
            })
            .collect();
        e.handle(
            1000.,
            Event::Command(Command::PlaceOrders { command, orders }),
        );
        prepared_now(e)
    };
    // Authentication is never answered: every job waits with its labels reserved.
    submit(&mut e, 1, vec!["queued-0".into(), "queued-1".into()]);
    for batch in 0..42u32 {
        let ids = (0..100).map(|n| format!("fill-{batch}-{n}")).collect();
        let a = submit(&mut e, 2 + batch, ids);
        assert!(
            !a.iter()
                .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { .. }))),
            "batch {batch} must queue: {a:?}"
        );
    }
    assert!(!e.venue().trading_drb.used_labels.contains("queued-1"));
    let a = submit(&mut e, 99, vec!["queued-1".into()]);
    assert!(
        requests(&a)
            .iter()
            .all(|r| packet(r)["method"] == "public/auth"),
        "a queued caller ID must not be sent twice: {a:?}"
    );
    assert!(refused_as_reused(&a), "{a:?}");
}

#[test]
fn protective_decoder_publishes_trigger_and_execution_separately() {
    let call = super::super::Call {
        edit: None,
        method: super::super::Method::Sell,
        params: json!({}),
        symbol: SYMBOL.into(),
        instrument: SYMBOL.into(),
        label: Some("fixture-entry".into()),
        id: None,
    };
    for native in ["stop_limit", "take_limit"] {
        let mut row = protective_row();
        row["order_type"] = json!(native);
        row["price"] = json!(59000.);
        let order = super::super::decode_order(&call, &row).unwrap();
        assert_eq!(order.price, 60000.);
        assert_eq!(
            order.extra.as_ref().unwrap().conditional_order_price,
            Some(59000.)
        );
    }
}

#[test]
fn review266_integer_native_price_matches_float_intent_for_ack_and_recovery() {
    for recovery in [false, true] {
        let mut e = engine();
        let mut o = opts();
        o.price = Some(66000.);
        let write = place(&mut e, o);
        let mut row = fixtures()["partial"]["order"].clone();
        row["price"] = json!(66000);
        if recovery {
            e.handle(
                1001.,
                Event::HttpFailed {
                    request: write.id,
                    error: "synthetic lost ACK",
                },
            );
            let read = requests(&prepared_now(&mut e))
                .into_iter()
                .find(|r| packet(r)["method"] == "private/get_order_state_by_label")
                .unwrap();
            reply(&mut e, &read, json!([row]));
        } else {
            assert!(done(&reply(
                &mut e,
                &write,
                json!({"order":row,"trades":[]})
            )));
        }
        assert!(e.store().order("USDC-94166").is_some());
        assert_eq!(
            requests(&fresh(&mut e, 2)).len(),
            1,
            "equivalent numeric prices release the fence"
        );
    }
}

#[test]
fn review266_symbol_cancel_recovery_ignores_only_out_of_scope_uncertain_labels() {
    for same_symbol in [false, true] {
        let mut e = engine();
        let mut markets = e.store().markets().to_vec();
        let mut eth = markets[0].clone();
        eth.id = "ETH_USDC-PERPETUAL".into();
        eth.symbol = eth.id.clone();
        eth.base = "ETH".into();
        markets.push(eth);
        e.store_mut().set_markets(markets);
        let mut o = opts();
        if !same_symbol {
            o.symbol = "ETH_USDC-PERPETUAL".into();
        }
        let write = place(&mut e, o);
        e.handle(
            1001.,
            Event::HttpFailed {
                request: write.id,
                error: "synthetic placement uncertainty",
            },
        );
        prepared_now(&mut e);
        let a = command(
            &mut e,
            Command::CancelSymbolOrders {
                command: 2,
                symbol: SYMBOL.into(),
            },
        );
        let cancel = requests(&a)
            .into_iter()
            .find(|r| packet(r)["method"] == "private/cancel_all_by_instrument")
            .unwrap();
        e.handle(
            1002.,
            Event::HttpFailed {
                request: cancel.id,
                error: "synthetic cancellation uncertainty",
            },
        );
        let read = requests(&prepared_now(&mut e))
            .into_iter()
            .find(|r| packet(r)["method"] == "private/get_open_orders_by_instrument")
            .unwrap();
        reply(&mut e, &read, json!([]));
        let a = fresh(&mut e, 3);
        assert_eq!(
            requests(&a).len(),
            usize::from(!same_symbol),
            "only in-scope placement uncertainty blocks BTC"
        );
        if !same_symbol {
            let mut eth = opts();
            eth.symbol = "ETH_USDC-PERPETUAL".into();
            eth.client_order_id = Some("fresh-eth".into());
            let a = command(
                &mut e,
                Command::PlaceOrders {
                    command: 4,
                    orders: vec![eth],
                },
            );
            assert!(
                requests(&a).is_empty(),
                "ETH retains its own placement uncertainty"
            );
        }
    }
}

#[test]
fn review266_triggered_protection_is_valid_in_bulk_cancel_readback() {
    for kind in ["stop_limit", "take_limit"] {
        let mut e = engine();
        let a = command(
            &mut e,
            Command::CancelSymbolOrders {
                command: 2,
                symbol: SYMBOL.into(),
            },
        );
        let write = requests(&a).pop().unwrap();
        e.handle(
            1001.,
            Event::HttpFailed {
                request: write.id,
                error: "synthetic cancellation uncertainty",
            },
        );
        let read = requests(&prepared_now(&mut e))
            .into_iter()
            .find(|r| packet(r)["method"] == "private/get_open_orders_by_instrument")
            .unwrap();
        let mut row = protective_row();
        row["order_type"] = json!(kind);
        row["order_state"] = json!("triggered");
        row["price"] = json!(59000.);
        reply(&mut e, &read, json!([row]));
        assert_eq!(
            e.store().order("USDC-94166").unwrap().status,
            OrderStatus::Open
        );
        assert_eq!(requests(&fresh(&mut e, 3)).len(), 1);
    }
}

#[test]
fn review266_numeric_price_equivalence_does_not_accept_wrong_or_missing_prices() {
    for price in [json!(65000), Value::Null, json!("66000")] {
        let mut e = engine();
        let mut o = opts();
        o.price = Some(66000.);
        let write = place(&mut e, o);
        let mut row = fixtures()["partial"]["order"].clone();
        row["price"] = price;
        let a = reply(&mut e, &write, json!({"order":row,"trades":[]}));
        assert!(!done(&a));
        let read = requests(&a)
            .into_iter()
            .find(|r| packet(r)["method"] == "private/get_order_state_by_label")
            .unwrap();
        reply(&mut e, &read, json!([row]));
        assert!(e.store().orders().is_empty());
        assert!(requests(&fresh(&mut e, 2)).is_empty());
    }
}

#[test]
fn review266_shared_status_decoder_keeps_rejected_and_partial_filled_ack_refusals() {
    for state in ["rejected", "filled"] {
        let mut e = engine();
        let write = place(&mut e, opts());
        let mut row = fixtures()["partial"]["order"].clone();
        row["order_state"] = json!(state);
        let a = reply(&mut e, &write, json!({"order":row,"trades":[]}));
        assert!(!done(&a));
        assert!(e.store().orders().is_empty());
    }
}
