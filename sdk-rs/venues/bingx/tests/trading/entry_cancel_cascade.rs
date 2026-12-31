//! TEAL-19 (option c), TEAL-179: cancelling an entry with zero fill also cancels the
//! standalone TRIGGER_MARKET legs placed with it; a partly filled entry keeps them.
//! Reply shapes follow BingX's Cancel Order and Query Order examples; no live key yet.
use super::*;

const STEM: &str = "tslk0123456789abcdef0123456789abcdef";
const ENTRY: &str = "9223372036854775806";
/// An entry created at 1 000 and cancelled long after.
const SETTLED: u64 = 900_000;

fn linked(mark: char) -> Order {
    Order {
        client_order_id: Some(format!("{STEM}e{mark}")),
        ..order()
    }
}
fn harness(orders: Vec<Order>) -> Harness {
    let mut h = Harness::new(None);
    h.engine.store_mut().set_orders(orders);
    h
}
fn cancel(h: &mut Harness, ids: &[&str]) {
    h.command(Command::CancelOrders {
        command: 1,
        ids: ids.iter().map(|id| id.to_string()).collect(),
    });
}
fn entry_row(status: &str, filled: &str, update: u64) -> String {
    format!(
        r#"{{"symbol":"BTC-USDT","orderId":{ENTRY},"side":"BUY","positionSide":"BOTH","type":"LIMIT","origQty":"1.0000","price":"95.0","executedQty":"{filled}","avgPrice":"0.0","status":"{status}","time":1000,"updateTime":{update},"clientOrderId":"{STEM}eb","workingType":"MARK_PRICE"}}"#
    )
}
fn order_reply(row: &str) -> String {
    format!(r#"{{"code":0,"msg":"","data":{{"order":{row}}}}}"#)
}
fn leg_row(mark: char, id: u64, side: &str, status: &str) -> String {
    format!(
        r#"{{"symbol":"BTC-USDT","orderId":{id},"side":"{side}","positionSide":"BOTH","type":"TRIGGER_MARKET","origQty":"1.0000","price":"0.0","executedQty":"0.0000","stopPrice":"90.0","status":"{status}","time":1100,"updateTime":1100,"clientOrderId":"{STEM}{mark}","reduceOnly":true,"workingType":"MARK_PRICE"}}"#
    )
}
fn leg_cancelled(id: u64) -> String {
    order_reply(&format!(
        r#"{{"symbol":"BTC-USDT","orderId":{id},"side":"SELL","positionSide":"BOTH","type":"TRIGGER_MARKET","executedQty":"0.0000","status":"CANCELLED"}}"#
    ))
}
fn url(h: &Harness) -> &str {
    &h.requests[0].url
}
fn failure(h: &Harness) -> &str {
    &h.failures.last().expect("a visible failure").message
}

fn import_link_change(h: &mut Harness, change: impl FnOnce(&mut serde_json::Value)) {
    let mut state = h.engine.venue().trading.export_venue_state(true);
    let start = state
        .windows(b"{\"placed\"".len())
        .position(|window| window == b"{\"placed\"")
        .unwrap();
    let mut links = serde_json::from_slice(&state[start..]).unwrap();
    change(&mut links);
    let payload = serde_json::to_vec(&links).unwrap();
    state.truncate(start - 4);
    state.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    state.extend_from_slice(&payload);
    let message = format!("venue-state:{}", serde_json::to_string(&state).unwrap());
    h.engine.handle(
        h.now,
        Event::WsMessage {
            socket: SocketId(0),
            text: &message,
        },
    );
    h.collect();
}

#[test]
fn review_a_late_unknown_entry_link_stops_cascade_after_the_entry_cancel() {
    let mut placed = Placed::new('s');
    placed.cancel(&[ENTRY]);
    import_link_change(&mut placed.h, |links| {
        for row in links["placed"].as_array_mut().unwrap() {
            if row[0] == ENTRY {
                row[1] = serde_json::Value::Null;
            }
        }
    });
    placed.reply(&order_reply(
        &entry_row("CANCELLED", "0", SETTLED).replace(&format!("{STEM}eb"), &format!("{STEM}es")),
    ));
    assert!(placed.h.requests.is_empty(), "{:?}", placed.h.requests);
    assert!(failure(&placed.h).contains("may still be open"));
}

#[test]
fn review_live_leg_authority_is_rechecked_after_its_read() {
    for change in ["pending", "overflow", "entry", "conflict"] {
        let mut placed = Placed::new('s');
        placed.cancel(&[ENTRY]);
        placed.reply(&order_reply(
            &entry_row("CANCELLED", "0", SETTLED)
                .replace(&format!("{STEM}eb"), &format!("{STEM}es")),
        ));
        assert!(url(&placed.h).contains("orderId=701"));
        let leg_client = format!("{}s", placed.stem);
        import_link_change(&mut placed.h, |links| match change {
            "pending" => links["pending"] = serde_json::json!([leg_client]),
            "overflow" => links["pending_incomplete"] = true.into(),
            "entry" => {
                for row in links["placed"].as_array_mut().unwrap() {
                    if row[0] == ENTRY {
                        row[1] = serde_json::Value::Null;
                    }
                }
            }
            _ => links["placed"]
                .as_array_mut()
                .unwrap()
                .push(serde_json::json!(["702", leg_client])),
        });
        placed.reply(&order_reply(
            &leg_row('s', 701, "SELL", "NEW")
                .replace(&format!(",\"clientOrderId\":\"{STEM}s\""), ""),
        ));
        assert!(
            placed.h.requests.is_empty(),
            "{change}: {:?}",
            placed.h.requests
        );
        assert!(failure(&placed.h).contains("may still be open"));
    }
}

#[test]
fn review_a_restricted_plain_replacement_after_aging_keeps_its_confirmed_result() {
    for status in ["NEW", "PENDING"] {
        for aged in [false, true] {
            let mut h = Harness::with_status(Some((order(), "LIMIT")), status);
            if aged {
                for index in 0..257 {
                    h.place(vec![PlaceOrderOpts {
                        stop_loss: Some(90.0),
                        take_profit: Some(110.0),
                        ..opts()
                    }]);
                    for id in [10000 + index, 20000 + index, 30000 + index] {
                        h.reply(&format!(r#"{{"code":0,"data":{{"orderId":{id}}}}}"#));
                    }
                }
            }
            h.command(Command::AmendOrder {
                command: 2,
                id: ENTRY.into(),
                price: Some(96.0),
                amount: None,
            });
            assert!(h.body().contains(if status == "NEW" {
                "ONLY_NEW"
            } else {
                "ONLY_PENDING"
            }));
            let client =
                serde_json::from_str::<serde_json::Value>(h.body()).unwrap()["clientOrderId"]
                    .as_str()
                    .unwrap()
                    .to_owned();
            h.reply(r#"{"code":0,"data":{"cancelResult":"SUCCESS","newOrderResult":"SUCCESS","newOrderId":"900"}}"#);
            assert_eq!(
                h.done.last().unwrap().as_ref().unwrap(),
                "[\"900\"]",
                "{status} aged={aged}"
            );
            if aged {
                h.engine.store_mut().set_orders(vec![Order {
                    id: "900".into(),
                    client_order_id: Some(client.clone()),
                    ..order()
                }]);
                h.command(Command::CancelOrders {
                    command: 3,
                    ids: vec!["900".into()],
                });
                h.reply(&order_reply(
                    &entry_row("CANCELLED", "0", SETTLED)
                        .replace(ENTRY, "900")
                        .replace(&format!("{STEM}eb"), &client),
                ));
                assert_open_orders_read(&h);
                h.reply(&open_orders(&[open_row(701, "STOP_MARKET", "SELL")]));
                assert!(h.requests.is_empty());
                assert!(failure(&h).contains("may still be open") && failure(&h).contains("701"));
            }
        }
    }
}

#[test]
fn a_single_lot_bracket_links_both_legs_to_its_entry() {
    let mut h = Harness::new(None);
    h.place(vec![PlaceOrderOpts {
        stop_loss: Some(90.0),
        take_profit: Some(110.0),
        ..opts()
    }]);
    let entry = serde_json::from_str::<serde_json::Value>(h.body()).unwrap()["clientOrderId"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(entry.len(), 38, "{entry}");
    assert!(
        entry.starts_with("tslk") && entry.ends_with("eb"),
        "{entry}"
    );
    assert!(
        entry[4..36]
            .bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    );
    let stem = &entry[..36];
    h.reply(r#"{"code":0,"data":{"orderId":1}}"#);
    for (id, mark) in [(2, 's'), (3, 't')] {
        assert!(h.body().contains("\"type\":\"TRIGGER_MARKET\""));
        assert!(
            h.body()
                .contains(&format!("\"clientOrderId\":\"{stem}{mark}\""))
        );
        h.reply(&format!(r#"{{"code":0,"data":{{"orderId":{id}}}}}"#));
    }
    assert_eq!(h.done[0].as_ref().unwrap(), "[\"1\",\"2\",\"3\"]");

    let mut h = Harness::new(None);
    h.place(vec![PlaceOrderOpts {
        take_profit: Some(110.0),
        ..opts()
    }]);
    assert!(h.body().contains("et\""), "{}", h.body());
}

#[test]
fn a_split_entry_and_a_plain_order_stay_unlinked() {
    let mut h = Harness::new(None);
    h.place(vec![PlaceOrderOpts {
        amount: 11.0,
        stop_loss: Some(90.0),
        ..opts()
    }]);
    let first_client =
        serde_json::from_str::<serde_json::Value>(h.body()).unwrap()["clientOrderId"]
            .as_str()
            .unwrap()
            .to_owned();
    // Lots 5, 5 and the remainder 1 (`split`), then the leg.
    for id in 1..=3 {
        assert!(h.body().contains("\"clientOrderId\":\"ts"));
        assert!(!h.body().contains("tslk"), "{}", h.body());
        h.reply(&format!(r#"{{"code":0,"data":{{"orderId":{id}}}}}"#));
    }
    assert!(!h.body().contains("clientOrderId"), "{}", h.body());
    h.reply(r#"{"code":0,"data":{"orderId":701}}"#);
    h.engine.store_mut().set_orders(vec![Order {
        id: "1".into(),
        client_order_id: Some(first_client.clone()),
        ..order()
    }]);
    h.command(Command::CancelOrders {
        command: 2,
        ids: vec!["1".into()],
    });
    h.reply(&order_reply(
        &entry_row("CANCELLED", "0", SETTLED)
            .replace(ENTRY, "1")
            .replace(&format!("{STEM}eb"), &first_client),
    ));
    assert!(h.requests.is_empty());
    assert!(h.done[1].is_ok(), "{:?}", h.done);

    let mut h = Harness::new(None);
    h.place(vec![opts()]);
    assert!(!h.body().contains("tslk"), "{}", h.body());
}

#[test]
fn a_caller_id_in_the_link_namespace_is_refused_before_any_write() {
    // Claude FINDINGS on e50fa2d5: padding must not slip a link past the refusal.
    for id in [
        STEM.to_owned(),
        format!("{STEM}e"),
        format!("{STEM}mine"),
        format!(" {STEM}eb"),
        format!("{STEM}eb\t"),
    ] {
        let mut h = Harness::new(None);
        h.place(vec![PlaceOrderOpts {
            client_order_id: Some(id.clone()),
            ..opts()
        }]);
        assert!(h.requests.is_empty(), "{id:?}");
        assert!(h.done[0].is_err(), "{id:?}");
    }
}

/// TEAL-1272: `ts` and 21 random characters start with `tslk` once in 961 mints.
const PLAIN_TSLK: &str = "tslk7n0qv5x2m9d4c8w1zkb";

#[test]
fn a_plain_caller_id_that_only_starts_like_a_link_is_sent_verbatim() {
    let almost = format!("{}g", &STEM[..35]);
    for id in [
        PLAIN_TSLK,
        "tslk",
        "tslkmine",
        "tslk0123456789abcdef",
        &almost,
    ] {
        let mut h = Harness::new(None);
        h.place(vec![PlaceOrderOpts {
            client_order_id: Some(id.into()),
            ..opts()
        }]);
        assert_eq!(h.requests.len(), 1, "{id}: {:?}", h.done);
        assert!(
            h.body().contains(&format!("\"clientOrderId\":\"{id}\"")),
            "{id}: {}",
            h.body()
        );
    }
}

#[test]
fn a_plain_id_that_only_starts_like_a_link_cancels_without_a_leg_warning() {
    for (store, reply) in [
        (None, PLAIN_TSLK),
        (Some(PLAIN_TSLK.to_owned()), ""),
        (Some(PLAIN_TSLK.to_owned()), PLAIN_TSLK),
    ] {
        let mut h = harness(vec![Order {
            client_order_id: store.clone(),
            ..order()
        }]);
        cancel(&mut h, &[ENTRY]);
        h.reply(&order_reply(
            &entry_row("CANCELLED", "0.0000", SETTLED).replace(&format!("{STEM}eb"), reply),
        ));
        assert!(h.requests.is_empty(), "{store:?} {reply:?}");
        assert!(h.done[0].is_ok(), "{store:?} {reply:?}: {:?}", h.done);
    }
}

#[test]
fn cancelling_an_unfilled_linked_entry_cancels_both_legs_in_the_same_command() {
    let mut p = Placed::new('b');
    p.cancel(&[ENTRY]);
    assert!(url(&p.h).contains(&format!("orderId={ENTRY}")));
    p.reply(&order_reply(&entry_row("CANCELLED", "0.0000", SETTLED)));
    for (mark, id) in [('s', 701), ('t', 702)] {
        assert_eq!(p.h.requests[0].method, safe_cex_engine::Method::Get);
        assert!(
            url(&p.h).contains(&format!("orderId={id}")),
            "{}",
            url(&p.h)
        );
        p.reply(&order_reply(&leg_row(mark, id, "SELL", "NEW")));
        assert_eq!(p.h.requests[0].method, safe_cex_engine::Method::Delete);
        assert!(
            url(&p.h).contains(&format!("orderId={id}")),
            "{}",
            url(&p.h)
        );
        p.reply(&leg_cancelled(id));
    }
    assert!(p.h.requests.is_empty());
    assert!(p.h.done[1].is_ok(), "{:?}", p.h.done);
}

#[test]
fn a_fill_already_in_the_store_keeps_the_legs_without_a_read() {
    let mut h = harness(vec![Order {
        filled: 0.4,
        remaining: 0.6,
        ..linked('b')
    }]);
    cancel(&mut h, &[ENTRY]);
    h.reply(&order_reply(&entry_row("CANCELLED", "0.4000", SETTLED)));
    assert!(h.requests.is_empty());
    assert!(h.done[0].is_ok(), "{:?}", h.done);
}

#[test]
fn a_fill_seen_only_in_the_cancel_reply_keeps_the_legs() {
    let mut h = harness(vec![linked('b')]);
    cancel(&mut h, &[ENTRY]);
    h.reply(&order_reply(&entry_row("CANCELLED", "0.4000", SETTLED)));
    assert!(h.requests.is_empty());
    assert!(h.done[0].is_ok(), "{:?}", h.done);
}

#[test]
fn an_entry_already_gone_is_read_back_before_its_legs() {
    let mut p = Placed::new('s');
    p.cancel(&[ENTRY]);
    p.reply(r#"{"code":80016,"msg":"order does not exist"}"#);
    assert_eq!(p.h.requests[0].method, safe_cex_engine::Method::Get);
    assert!(
        url(&p.h).contains(&format!("orderId={ENTRY}")),
        "{}",
        url(&p.h)
    );
    let mut row = entry_row("CANCELLED", "0.0000", SETTLED);
    row = row.replace(&format!("{STEM}eb"), &format!("{STEM}es"));
    p.reply(&order_reply(&row));
    assert!(url(&p.h).contains("orderId=701"), "{}", url(&p.h));
    p.reply(&order_reply(&leg_row('s', 701, "SELL", "NEW")));
    p.reply(&leg_cancelled(701));
    assert!(p.h.requests.is_empty());
    assert!(p.h.done[1].is_ok(), "{:?}", p.h.done);

    // Filled elsewhere: the legs protect the position and stay.
    let mut h = harness(vec![linked('s')]);
    cancel(&mut h, &[ENTRY]);
    h.reply(r#"{"code":80016,"msg":"order does not exist"}"#);
    h.reply(&order_reply(
        &entry_row("FILLED", "1.0000", SETTLED).replace("eb\"", "es\""),
    ));
    assert!(h.requests.is_empty());
    assert!(failure(&h).contains("already filled"), "{}", failure(&h));
}

#[test]
fn a_refused_leg_cancel_ends_visibly_and_names_that_leg() {
    let mut p = Placed::new('b');
    p.cancel(&[ENTRY]);
    p.reply(&order_reply(&entry_row("CANCELLED", "0.0000", SETTLED)));
    p.reply(&order_reply(&leg_row('s', 701, "SELL", "NEW")));
    p.reply(&leg_cancelled(701));
    p.reply(&order_reply(&leg_row('t', 702, "SELL", "NEW")));
    p.reply(r#"{"code":101290,"msg":"scripted refusal"}"#);
    assert!(p.h.requests.is_empty());
    let message = failure(&p.h);
    assert!(
        message.contains(&format!("take-profit 702 of cancelled entry {ENTRY}")),
        "{message}"
    );
    assert!(message.contains("may still be open"), "{message}");
    assert!(message.contains("101290"), "{message}");
    assert!(!message.contains("stop-loss 701"), "{message}");
}

#[test]
fn a_lost_leg_read_names_that_leg_and_the_unchecked_one() {
    let mut p = Placed::new('b');
    p.cancel(&[ENTRY]);
    p.reply(&order_reply(&entry_row("CANCELLED", "0.0000", SETTLED)));
    p.h.failed();
    assert!(p.h.requests.is_empty());
    let message = failure(&p.h);
    assert!(
        message.contains(&format!("stop-loss 701 of cancelled entry {ENTRY}")),
        "{message}"
    );
    assert!(
        message.contains(&format!("take-profit 702 of cancelled entry {ENTRY}")),
        "{message}"
    );
    assert!(message.contains("may still be open"), "{message}");
}

#[test]
fn a_lost_leg_cancel_stays_unknown_and_names_that_leg() {
    let mut p = Placed::new('s');
    p.cancel(&[ENTRY]);
    p.reply(&order_reply(
        &entry_row("CANCELLED", "0.0000", SETTLED).replace("eb\"", "es\""),
    ));
    p.reply(&order_reply(&leg_row('s', 701, "SELL", "NEW")));
    p.h.failed();
    assert!(p.h.requests.is_empty());
    let error = p.h.failures.last().unwrap();
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
    assert!(
        error
            .message
            .contains(&format!("stop-loss 701 of cancelled entry {ENTRY}")),
        "{}",
        error.message
    );
}

/// Lead, after e2c76997: BingX's not-found for a leg it gave an order ID never
/// proves it gone, at any entry age: the leg is named.
#[test]
fn a_placed_leg_bingx_cannot_find_may_still_be_open_at_any_age() {
    for (update, code) in [(20_000, 109421), (SETTLED, 109421), (SETTLED, 80016)] {
        let mut p = Placed::new('s');
        p.cancel(&[ENTRY]);
        p.reply(&order_reply(
            &entry_row("CANCELLED", "0.0000", update).replace("eb\"", "es\""),
        ));
        p.reply(&format!(r#"{{"code":{code},"msg":"order not exist"}}"#));
        assert!(p.h.requests.is_empty());
        let message = failure(&p.h);
        assert!(
            message.contains(&format!(
                "stop-loss 701 of cancelled entry {ENTRY} may still be open"
            )),
            "{update} {code}: {message}"
        );
    }
}

#[test]
fn a_leg_row_that_does_not_close_the_entry_is_left_and_named() {
    for row in [
        leg_row('s', 701, "BUY", "NEW"),
        // Another order's row, or a plain client ID, is not this leg.
        leg_row('s', 703, "SELL", "NEW"),
        leg_row('s', 701, "SELL", "NEW").replace(&format!("{STEM}s"), "plain"),
    ] {
        let mut p = Placed::new('s');
        p.cancel(&[ENTRY]);
        p.reply(&order_reply(
            &entry_row("CANCELLED", "0.0000", SETTLED).replace("eb\"", "es\""),
        ));
        p.reply(&order_reply(&row));
        assert!(p.h.requests.is_empty(), "{row}");
        let message = failure(&p.h);
        assert!(
            message.contains(&format!("stop-loss 701 of cancelled entry {ENTRY}")),
            "{row}: {message}"
        );
    }
}

#[test]
fn a_leg_this_command_already_cancels_is_not_cancelled_twice() {
    let leg = Order {
        id: "701".into(),
        kind: OrderType::StopLoss,
        side: OrderSide::Sell,
        client_order_id: None,
        ..order()
    };
    let mut p = Placed::new('s');
    let entry = p.h.engine.store_mut().order(ENTRY).unwrap().clone();
    p.h.engine.store_mut().set_orders(vec![entry, leg]);
    p.cancel(&[ENTRY, "701"]);
    p.reply(&order_reply(
        &entry_row("CANCELLED", "0.0000", SETTLED).replace("eb\"", "es\""),
    ));
    p.reply(&order_reply(&leg_row('s', 701, "SELL", "NEW")));
    // Only the command's own cancel of 701 follows.
    assert_eq!(p.h.requests.len(), 1);
    assert!(url(&p.h).contains("orderId=701"));
    p.reply(&leg_cancelled(701));
    assert!(p.h.requests.is_empty());
    assert!(p.h.done[1].is_ok(), "{:?}", p.h.done);
}

/// TEAL-1361: BingX drops a stop's client ID, so only this client's own placement ties it to its
/// entry. An entry that filled before its cancel still keeps that stop.
#[test]
fn a_named_leg_known_only_from_its_placement_stays_with_a_filled_entry() {
    let leg = Order {
        id: "701".into(),
        kind: OrderType::StopLoss,
        side: OrderSide::Sell,
        client_order_id: None,
        ..order()
    };
    let mut p = Placed::new('s');
    let entry = p.h.engine.store_mut().order(ENTRY).unwrap().clone();
    p.h.engine.store_mut().set_orders(vec![entry, leg]);
    p.cancel(&["701", ENTRY]);
    p.reply(r#"{"code":80016,"msg":"order not exist"}"#);
    p.reply(&order_reply(
        &entry_row("FILLED", "1", SETTLED).replace("eb\"", "es\""),
    ));
    assert!(p.h.requests.is_empty(), "{}", url(&p.h));
    let message = failure(&p.h);
    assert!(message.contains("already filled"), "{message}");
    assert!(message.contains("it was kept"), "{message}");
}

#[test]
fn an_unlinked_entry_is_cancelled_alone() {
    let mut h = harness(vec![order()]);
    cancel(&mut h, &[ENTRY]);
    h.reply(&order_reply(
        &entry_row("CANCELLED", "0.0000", SETTLED).replace(&format!("{STEM}eb"), "original"),
    ));
    assert!(h.requests.is_empty());
    assert!(h.done[0].is_ok(), "{:?}", h.done);
}

#[test]
fn a_hedge_mode_leg_closes_through_the_entry_position_side() {
    let hedged = |side: &str| {
        leg_row('s', 701, "SELL", "NEW")
            .replace(
                "\"positionSide\":\"BOTH\"",
                &format!("\"positionSide\":\"{side}\""),
            )
            .replace("\"reduceOnly\":true", "\"reduceOnly\":false")
    };
    let mut p = Placed::new('s');
    p.cancel(&[ENTRY]);
    p.reply(&order_reply(
        &entry_row("CANCELLED", "0.0000", SETTLED).replace("eb\"", "es\""),
    ));
    p.reply(&order_reply(&hedged("LONG")));
    assert_eq!(p.h.requests[0].method, safe_cex_engine::Method::Delete);
    assert!(url(&p.h).contains("orderId=701"), "{}", url(&p.h));
    p.reply(&leg_cancelled(701));
    assert!(p.h.done[1].is_ok(), "{:?}", p.h.done);

    // A SHORT sell opens a position: it is not this long entry's leg.
    let mut p = Placed::new('s');
    p.cancel(&[ENTRY]);
    p.reply(&order_reply(
        &entry_row("CANCELLED", "0.0000", SETTLED).replace("eb\"", "es\""),
    ));
    p.reply(&order_reply(&hedged("SHORT")));
    assert!(p.h.requests.is_empty());
    assert!(
        failure(&p.h).contains("may still be open"),
        "{}",
        failure(&p.h)
    );
}

/// Codex FINDINGS on 9453540b: a store row whose update omitted the client ID
/// still cascades, because this client remembers the links it placed.
#[test]
fn an_entry_this_client_placed_cascades_after_its_row_lost_the_client_id() {
    let mut h = Harness::new(None);
    h.place(vec![PlaceOrderOpts {
        stop_loss: Some(90.0),
        ..opts()
    }]);
    let client = serde_json::from_str::<serde_json::Value>(h.body()).unwrap()["clientOrderId"]
        .as_str()
        .unwrap()
        .to_owned();
    h.reply(&format!(r#"{{"code":0,"data":{{"orderId":{ENTRY}}}}}"#));
    h.reply(r#"{"code":0,"data":{"orderId":701}}"#);
    assert!(h.done[0].is_ok(), "{:?}", h.done);
    h.engine.store_mut().set_orders(vec![Order {
        client_order_id: None,
        ..order()
    }]);
    h.command(Command::CancelOrders {
        command: 2,
        ids: vec![ENTRY.into()],
    });
    h.reply(&order_reply(
        &entry_row("CANCELLED", "0.0000", SETTLED).replace(&format!("{STEM}eb"), &client),
    ));
    assert!(
        url(&h).contains("orderId=701") && !url(&h).contains("clientOrderId"),
        "{}",
        url(&h)
    );
}

/// Codex FINDINGS on 507bf193: a row that never carried its client ID can't be
/// followed, but the cancel reply reveals the link, so its legs are named.
#[test]
fn an_entry_whose_link_only_the_reply_reveals_names_its_legs() {
    let mut h = harness(vec![Order {
        client_order_id: None,
        ..order()
    }]);
    cancel(&mut h, &[ENTRY]);
    h.reply(&order_reply(&entry_row("CANCELLED", "0.0000", SETTLED)));
    assert!(h.requests.is_empty());
    let message = failure(&h);
    assert!(
        message.contains(&format!("Entry {ENTRY} was cancelled"))
            && message.contains("may still be open"),
        "{message}"
    );

    // A fill keeps the legs: nothing to name.
    let mut h = harness(vec![Order {
        client_order_id: None,
        ..order()
    }]);
    cancel(&mut h, &[ENTRY]);
    h.reply(&order_reply(&entry_row("CANCELLED", "0.4000", SETTLED)));
    assert!(h.done[0].is_ok(), "{:?}", h.done);
}

/// Claude FINDINGS on 507bf193: the engine seals a 408/5xx on a cascade write
/// itself, and its text is the plan's presentation words, which carry the report.
#[test]
fn an_engine_sealed_leg_cancel_still_names_every_leg_and_skipped_cancel() {
    use safe_cex_engine::write_plan::ElementResult;
    let plain = Order {
        id: "555".into(),
        client_order_id: Some("original".into()),
        ..order()
    };
    let mut p = Placed::new('b');
    let entry = p.h.engine.store_mut().order(ENTRY).unwrap().clone();
    p.h.engine.store_mut().set_orders(vec![entry, plain]);
    p.cancel(&[ENTRY, "555"]);
    p.reply(&order_reply(&entry_row("CANCELLED", "0.0000", SETTLED)));
    p.reply(&order_reply(&leg_row('s', 701, "SELL", "NEW")));
    p.h.reply_status(503, "upstream unavailable");
    assert_eq!(p.h.requests.len(), 1, "TP cleanup is pending");
    p.h.requests.clear();
    p.h.now += 120_000.;
    p.h.engine.prepare_dispatch(p.h.now);
    p.h.collect();
    let error = p.h.failures.last().expect("a visible failure");
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
    for expected in [
        format!("stop-loss 701 of cancelled entry {ENTRY} may still be open"),
        format!("take-profit 702 of cancelled entry {ENTRY} may still be open"),
        ": 555".to_owned(),
    ] {
        assert!(
            error.message.contains(&expected),
            "{expected}: {}",
            error.message
        );
    }
    let elements = error.elements.as_ref().expect("both cancel outcomes");
    assert!(
        matches!(&elements[1].result, ElementResult::NotSent { error: Some(e) }
            if e.message.contains("Not attempted")),
        "{:?}",
        elements[1].result
    );

    // A 503 on the entry's own cancel names its legs and the skipped cancel too.
    let mut h = harness(vec![
        linked('b'),
        Order {
            id: "555".into(),
            ..order()
        },
    ]);
    cancel(&mut h, &[ENTRY, "555"]);
    h.reply_status(503, "upstream unavailable");
    let error = h.failures.last().expect("a visible failure");
    assert!(
        error
            .message
            .contains(&format!("entry {ENTRY} was cancelled unfilled"))
            && error.message.contains(": 555"),
        "{}",
        error.message
    );
}

/// Lead, after e2c76997: a cancel reply without `clientOrderId`, for an entry
/// the store never knew an ID for, can't rule out a link: its legs are named.
#[test]
fn a_cancel_reply_without_a_client_id_for_an_unknown_entry_fails_closed() {
    let id_less = || Order {
        client_order_id: None,
        ..order()
    };
    let mut h = harness(vec![id_less()]);
    cancel(&mut h, &[ENTRY]);
    h.reply(&order_reply(
        &entry_row("CANCELLED", "0.0000", SETTLED)
            .replace(&format!(",\"clientOrderId\":\"{STEM}eb\""), ""),
    ));
    answer_open_conditional(&mut h);
    assert!(h.requests.is_empty());
    let message = failure(&h);
    assert!(
        message.contains(&format!("Entry {ENTRY} was cancelled"))
            && message.contains("may still be open")
            && message.contains("didn’t report its client ID"),
        "{message}"
    );

    // Codex FINDINGS on 2cb98526: a null client ID is no more proof than an absent one.
    let mut h = harness(vec![id_less()]);
    cancel(&mut h, &[ENTRY]);
    h.reply(&order_reply(
        &entry_row("CANCELLED", "0.0000", SETTLED).replace(
            &format!("\"clientOrderId\":\"{STEM}eb\""),
            "\"clientOrderId\":null",
        ),
    ));
    answer_open_conditional(&mut h);
    assert!(h.requests.is_empty());
    assert!(
        failure(&h).contains("didn’t report its client ID"),
        "{}",
        failure(&h)
    );

    // Codex FINDINGS on 122f49eb: a field of an unexpected type, here a numeric
    // reduceOnly, or an unreadable fill no longer drops the row or the check.
    for (from, to) in [
        ("\"workingType\"", "\"reduceOnly\":0,\"workingType\""),
        ("\"executedQty\":\"0.0000\",", ""),
    ] {
        let mut h = harness(vec![id_less()]);
        cancel(&mut h, &[ENTRY]);
        h.reply(&order_reply(
            &entry_row("CANCELLED", "0.0000", SETTLED)
                .replace(&format!(",\"clientOrderId\":\"{STEM}eb\""), "")
                .replace(from, to),
        ));
        answer_open_conditional(&mut h);
        assert!(h.requests.is_empty());
        assert!(
            failure(&h).contains("may still be open"),
            "{to}: {}",
            failure(&h)
        );
    }

    // Claude FINDINGS on 122f49eb: an empty client ID in the store is no more
    // known than an absent one.
    let mut h = harness(vec![Order {
        client_order_id: Some(String::new()),
        ..order()
    }]);
    cancel(&mut h, &[ENTRY]);
    h.reply(&order_reply(
        &entry_row("CANCELLED", "0.0000", SETTLED).replace(&format!("{STEM}eb"), ""),
    ));
    answer_open_conditional(&mut h);
    assert!(failure(&h).contains("may still be open"), "{}", failure(&h));

    // Codex FINDINGS on 899f0068: an `orderID` alias, or an ack with no row at
    // all, can't rule the link out either.
    for reply in [
        order_reply(
            &entry_row("CANCELLED", "0.0000", SETTLED)
                .replace(&format!(",\"clientOrderId\":\"{STEM}eb\""), "")
                .replace("\"orderId\"", "\"orderID\""),
        ),
        format!(r#"{{"code":0,"data":{{"orderId":{ENTRY}}}}}"#),
    ] {
        let mut h = harness(vec![id_less()]);
        cancel(&mut h, &[ENTRY]);
        h.reply(&reply);
        answer_open_conditional(&mut h);
        assert!(h.requests.is_empty());
        assert!(
            failure(&h).contains("may still be open"),
            "{reply}: {}",
            failure(&h)
        );
    }
    // Claude FINDINGS on 899f0068: a row with no status, or an empty one, proves
    // nothing either, with or without the link in it.
    for (status, client) in [
        ("", String::new()),
        ("\"status\":\"\",", String::new()),
        ("", format!("{STEM}eb")),
        ("\"status\":\"\",", format!("{STEM}eb")),
    ] {
        let mut h = harness(vec![id_less()]);
        cancel(&mut h, &[ENTRY]);
        h.reply(&order_reply(
            &entry_row("CANCELLED", "0.0000", SETTLED)
                .replace("\"status\":\"CANCELLED\",", status)
                .replace(&format!("{STEM}eb"), &client),
        ));
        answer_open_conditional(&mut h);
        assert!(h.requests.is_empty());
        assert!(
            failure(&h).contains("may still be open"),
            "{status} {client}: {}",
            failure(&h)
        );
    }
    // Claude P3 on 899f0068: the link reaching the store while the cancel is in
    // flight names the legs too.
    let mut h = harness(vec![id_less()]);
    cancel(&mut h, &[ENTRY]);
    h.engine.store_mut().set_orders(vec![linked('b')]);
    h.reply(&order_reply(
        &entry_row("CANCELLED", "0.0000", SETTLED)
            .replace(&format!(",\"clientOrderId\":\"{STEM}eb\""), ""),
    ));
    assert!(
        failure(&h).contains("hadn’t reported its link"),
        "{}",
        failure(&h)
    );
    // An ID-less entry is decided at admission: a snapshot dropping its row
    // while the cancel is in flight can't hide it.
    let mut h = harness(vec![id_less()]);
    cancel(&mut h, &[ENTRY]);
    h.engine.store_mut().set_orders(Vec::new());
    h.reply(&order_reply(
        &entry_row("CANCELLED", "0.0000", SETTLED)
            .replace(&format!(",\"clientOrderId\":\"{STEM}eb\""), ""),
    ));
    answer_open_conditional(&mut h);
    assert!(
        failure(&h).contains("didn’t report its client ID"),
        "{}",
        failure(&h)
    );
    // Codex FINDINGS on 774e27b8: a blank client ID is no plain ID, and a
    // re-cased link is still a link; a blank stored ID is no known one either.
    for (store, reply) in [
        (None, "   ".to_owned()),
        (None, format!("{STEM}eb").to_ascii_uppercase()),
        (Some("  ".to_owned()), String::new()),
    ] {
        let mut h = harness(vec![Order {
            client_order_id: store.clone(),
            ..order()
        }]);
        cancel(&mut h, &[ENTRY]);
        h.reply(&order_reply(
            &entry_row("CANCELLED", "0.0000", SETTLED).replace(&format!("{STEM}eb"), &reply),
        ));
        answer_open_conditional(&mut h);
        assert!(h.requests.is_empty());
        assert!(
            failure(&h).contains("may still be open"),
            "{store:?} {reply:?}: {}",
            failure(&h)
        );
    }
    // Codex FINDINGS on 864c4247: a malformed id in the reserved namespace, in
    // the reply or in the store, is no plain id.
    for (store, reply) in [
        (None, format!("{STEM}e")),
        (Some(format!("{STEM}e")), String::new()),
    ] {
        let mut h = harness(vec![Order {
            client_order_id: store.clone(),
            ..order()
        }]);
        cancel(&mut h, &[ENTRY]);
        h.reply(&order_reply(
            &entry_row("CANCELLED", "0.0000", SETTLED).replace(&format!("{STEM}eb"), &reply),
        ));
        answer_open_conditional(&mut h);
        assert!(h.requests.is_empty());
        assert!(
            failure(&h).contains("may still be open"),
            "{store:?} {reply:?}: {}",
            failure(&h)
        );
    }
    // Codex FINDINGS on a00898ba: an unreadable nested order (duplicate keys) is
    // no proof, and never falls back to the outer object's plain client ID.
    let mut h = harness(vec![id_less()]);
    cancel(&mut h, &[ENTRY]);
    h.reply(&format!(
        r#"{{"code":0,"msg":"","data":{{"orderId":{ENTRY},"clientOrderId":"plain","order":{{"orderId":{ENTRY},"status":"CANCELLED","executedQty":"0","clientOrderId":"{STEM}eb","clientOrderId":"{STEM}eb"}}}}}}"#
    ));
    answer_open_conditional(&mut h);
    assert!(failure(&h).contains("may still be open"), "{}", failure(&h));
    // An already-gone entry is ruling 5's residual: no warning.
    let mut h = harness(vec![id_less()]);
    cancel(&mut h, &[ENTRY]);
    h.reply(r#"{"code":80016,"msg":"order does not exist"}"#);
    assert!(h.done[0].is_ok(), "{:?}", h.done);

    // A plain client ID in the reply rules the link out.
    let mut h = harness(vec![id_less()]);
    cancel(&mut h, &[ENTRY]);
    h.reply(&order_reply(
        &entry_row("CANCELLED", "0.0000", SETTLED).replace(&format!("{STEM}eb"), "plain"),
    ));
    assert!(h.done[0].is_ok(), "{:?}", h.done);

    // So does a client ID the store already holds.
    let mut h = harness(vec![order()]);
    cancel(&mut h, &[ENTRY]);
    h.reply(&order_reply(
        &entry_row("CANCELLED", "0.0000", SETTLED)
            .replace(&format!(",\"clientOrderId\":\"{STEM}eb\""), ""),
    ));
    assert!(h.done[0].is_ok(), "{:?}", h.done);
}

/// Codex FINDINGS on 5b53ef53: a stored link in another case is still the
/// entry's link, so its cancel cascades (BingX lower-cases client IDs).
#[test]
fn a_re_cased_stored_link_still_cascades() {
    let mut h = harness(vec![Order {
        client_order_id: Some(format!("{STEM}eb").to_ascii_uppercase()),
        ..order()
    }]);
    cancel(&mut h, &[ENTRY]);
    h.reply(&order_reply(&entry_row("CANCELLED", "0.0000", SETTLED)));
    // Its legs are this client's to check: the symbol's open orders decide them.
    assert_open_orders_read(&h);
}

/// CodeRabbit on 5b53ef53: a symbol-wide cancel takes every order on the symbol,
/// legs included, so it never reports a linked entry's legs as possibly open.
#[test]
fn a_symbol_wide_cancel_never_reports_missed_legs() {
    for client in [None, Some(format!("{STEM}eb"))] {
        let mut h = harness(vec![Order {
            client_order_id: client,
            ..order()
        }]);
        h.command(Command::CancelSymbolOrders {
            command: 1,
            symbol: "BTCUSDT".into(),
        });
        h.reply(&order_reply(&entry_row("CANCELLED", "0.0000", SETTLED)));
        assert!(h.requests.is_empty());
        assert!(h.done[0].is_ok(), "{:?}", h.done);
    }
}

/// CodeRabbit on 63bab11d: BingX REST spells a partial fill PARTIALLYFILLED; a
/// leg in that state is still live and is cancelled.
#[test]
fn a_rest_partiallyfilled_leg_is_cancelled() {
    let mut p = Placed::new('s');
    p.cancel(&[ENTRY]);
    p.reply(&order_reply(
        &entry_row("CANCELLED", "0.0000", SETTLED).replace("eb\"", "es\""),
    ));
    p.reply(&order_reply(&leg_row('s', 701, "SELL", "PARTIALLYFILLED")));
    assert_eq!(p.h.requests[0].method, safe_cex_engine::Method::Delete);
    assert!(url(&p.h).contains("orderId=701"), "{}", url(&p.h));
    p.reply(&leg_cancelled(701));
    assert!(p.h.done[1].is_ok(), "{:?}", p.h.done);
}

/// Codex review of 8dfb8527: serde reads a derived struct from a JSON array
/// positionally, so an array where a row belongs is no row and fails closed.
#[test]
fn a_positional_array_is_never_read_as_an_order_row() {
    // A leg query answered with an array: the leg is named, never resolved.
    let mut p = Placed::new('s');
    p.cancel(&[ENTRY]);
    p.reply(&order_reply(
        &entry_row("CANCELLED", "0.0000", SETTLED).replace("eb\"", "es\""),
    ));
    assert!(url(&p.h).contains("orderId=701"), "{}", url(&p.h));
    // In RawRow's field order: orderId, orderID, symbol, side, positionSide, type,
    // status, executedQty, clientOrderId, reduceOnly. Read positionally, this
    // was a matching FILLED leg, resolved with no warning.
    p.reply(&format!(
        r#"{{"code":0,"msg":"","data":{{"order":["701","","BTC-USDT","SELL","BOTH","TRIGGER_MARKET","FILLED","0","{STEM}s",true]}}}}"#
    ));
    assert!(p.h.requests.is_empty());
    assert!(
        failure(&p.h).contains("may still be open"),
        "{}",
        failure(&p.h)
    );

    // The same as the whole data of an ID-less entry's cancel reply: the
    // acknowledgement decoder already refuses it, so it ends visibly Unknown.
    let mut h = harness(vec![Order {
        client_order_id: None,
        ..order()
    }]);
    cancel(&mut h, &[ENTRY]);
    h.reply(&format!(
        r#"{{"code":0,"msg":"","data":["{ENTRY}","BTC-USDT","BUY","BOTH","LIMIT","CANCELLED","0","plain"]}}"#
    ));
    assert!(h.done[0].is_err(), "{:?}", h.done);
}

/// Codex FINDINGS on 16612c4d: a present `data.order: null` decides alone, as
/// no row; the outer object never stands in for it.
#[test]
fn a_null_nested_order_never_falls_back_to_the_outer_object() {
    let mut p = Placed::new('s');
    p.cancel(&[ENTRY]);
    p.reply(&order_reply(
        &entry_row("CANCELLED", "0.0000", SETTLED).replace("eb\"", "es\""),
    ));
    assert!(url(&p.h).contains("orderId=701"), "{}", url(&p.h));
    let outer = leg_row('s', 701, "SELL", "FILLED");
    let reply = format!(
        r#"{{"code":0,"msg":"","data":{},"order":null}}}}"#,
        &outer[..outer.len() - 1]
    );
    p.reply(&reply);
    assert!(p.h.requests.is_empty());
    assert!(
        failure(&p.h).contains("may still be open"),
        "{reply}: {}",
        failure(&p.h)
    );
}

/// Answers an ID-less entry's open-orders read, if one is pending, with an open
/// conditional order: the warning then stays (TEAL-196).
fn answer_open_conditional(h: &mut Harness) {
    if h.requests
        .first()
        .is_some_and(|request| request.url.contains("/trade/openOrders"))
    {
        h.reply(&open_orders(&[open_row(701, "TRIGGER_MARKET", "SELL")]));
    }
}
/// BingX's Current All Open Orders reply.
fn open_orders(rows: &[String]) -> String {
    format!(
        r#"{{"code":0,"msg":"","data":{{"orders":[{}]}}}}"#,
        rows.join(",")
    )
}
fn open_row(id: u64, kind: &str, side: &str) -> String {
    format!(
        r#"{{"symbol":"BTC-USDT","orderId":{id},"side":"{side}","positionSide":"BOTH","type":"{kind}","origQty":"1.0000","price":"0.0","executedQty":"0.0000","stopPrice":"90.0","status":"NEW","time":1100,"updateTime":1100,"clientOrderId":"","workingType":"MARK_PRICE"}}"#
    )
}
fn id_less_reply() -> String {
    order_reply(
        &entry_row("CANCELLED", "0.0000", SETTLED)
            .replace(&format!(",\"clientOrderId\":\"{STEM}eb\""), ""),
    )
}
fn id_less() -> Order {
    Order {
        client_order_id: None,
        ..order()
    }
}
fn assert_open_orders_read(h: &Harness) {
    assert_eq!(h.requests.len(), 1, "{:?}", h.requests);
    assert!(
        url(h).contains("/openApi/swap/v2/trade/openOrders") && url(h).contains("symbol=BTC-USDT"),
        "{}",
        url(h)
    );
}

/// TEAL-196: an entry BingX never reported a client ID for (placed in the BingX
/// app, say) is decided by one read of the symbol's open orders. No conditional
/// order open: nothing can be left open, so no warning.
#[test]
fn an_id_less_entry_with_no_conditional_order_open_cancels_without_a_warning() {
    for reply in [
        open_orders(&[]),
        // A plain limit order on the symbol is no stop-loss or take-profit.
        open_orders(&[open_row(555, "LIMIT", "SELL")]),
        // BingX also answers with the bare array.
        r#"{"code":0,"msg":"","data":[]}"#.to_owned(),
    ] {
        let mut h = harness(vec![id_less()]);
        cancel(&mut h, &[ENTRY]);
        h.reply(&id_less_reply());
        assert_open_orders_read(&h);
        h.reply(&reply);
        assert!(h.requests.is_empty(), "{reply}: {:?}", h.requests);
        assert!(h.done[0].is_ok(), "{reply}: {:?}", h.done);
    }
}

/// TEAL-196: any conditional order open on the symbol may be the entry's leg, so
/// the warning stays and names each candidate.
#[test]
fn an_id_less_entry_with_a_conditional_order_open_names_the_candidates() {
    let mut h = harness(vec![id_less()]);
    cancel(&mut h, &[ENTRY]);
    h.reply(&id_less_reply());
    assert_open_orders_read(&h);
    h.reply(&open_orders(&[
        open_row(555, "LIMIT", "SELL"),
        open_row(701, "TRIGGER_MARKET", "SELL"),
        open_row(702, "TAKE_PROFIT_MARKET", "SELL"),
    ]));
    assert!(h.requests.is_empty());
    let message = failure(&h);
    assert!(
        message.contains(&format!("Entry {ENTRY} was cancelled"))
            && message.contains("may still be open")
            && message.contains("didn’t report its client ID")
            && message.contains("701")
            && message.contains("702")
            && !message.contains("555"),
        "{message}"
    );
}

/// TEAL-196: a read that fails proves nothing, so the warning stays.
#[test]
fn an_id_less_entry_whose_open_orders_read_fails_still_warns() {
    for reply in [
        Some((200, r#"{"code":100500,"msg":"internal error"}"#.to_owned())),
        Some((200, "not json".to_owned())),
        Some((
            200,
            r#"{"code":0,"msg":"","data":{"orders":"x"}}"#.to_owned(),
        )),
        // A row with no order id can't be ruled out.
        Some((
            200,
            open_orders(&[r#"{"type":"TRIGGER_MARKET"}"#.to_owned()]),
        )),
        None,
    ] {
        let mut h = harness(vec![id_less()]);
        cancel(&mut h, &[ENTRY]);
        h.reply(&id_less_reply());
        assert_open_orders_read(&h);
        match &reply {
            Some((status, body)) => h.reply_status(*status, body),
            None => h.failed(),
        }
        assert!(h.requests.is_empty(), "{reply:?}: {:?}", h.requests);
        let message = failure(&h);
        assert!(
            message.contains(&format!("Entry {ENTRY} was cancelled"))
                && message.contains("may still be open"),
            "{reply:?}: {message}"
        );
    }
}

/// TEAL-196: several ID-less entries on one symbol share ONE read, after every
/// cancel; a conditional order this command cancels itself is no candidate.
#[test]
fn id_less_entries_on_one_symbol_share_one_open_orders_read() {
    let second = Order {
        id: "556".into(),
        ..id_less()
    };
    let stop = Order {
        id: "702".into(),
        kind: OrderType::StopLoss,
        side: OrderSide::Sell,
        client_order_id: None,
        ..order()
    };
    let mut h = harness(vec![id_less(), second, stop]);
    cancel(&mut h, &[ENTRY, "556", "702"]);
    h.reply(&id_less_reply());
    assert!(url(&h).contains("orderId=556"), "{}", url(&h));
    h.reply(&id_less_reply().replace(ENTRY, "556"));
    assert!(url(&h).contains("orderId=702"), "{}", url(&h));
    h.reply(&order_reply(
        &open_row(702, "STOP_MARKET", "SELL").replace("NEW", "CANCELLED"),
    ));
    assert_open_orders_read(&h);
    h.reply(&open_orders(&[open_row(702, "STOP_MARKET", "SELL")]));
    assert!(h.requests.is_empty(), "{:?}", h.requests);
    assert!(h.done[0].is_ok(), "{:?}", h.done);
}

/// A bracket this client placed: entry `ENTRY`, stop-loss 701, take-profit 702.
struct Placed {
    h: Harness,
    stem: String,
}
impl Placed {
    fn new(mark: char) -> Self {
        let mut h = Harness::new(None);
        h.place(vec![PlaceOrderOpts {
            stop_loss: matches!(mark, 's' | 'b').then_some(90.0),
            take_profit: matches!(mark, 't' | 'b').then_some(110.0),
            ..opts()
        }]);
        let client = serde_json::from_str::<serde_json::Value>(h.body()).unwrap()["clientOrderId"]
            .as_str()
            .unwrap()
            .to_owned();
        h.reply(&format!(r#"{{"code":0,"data":{{"orderId":{ENTRY}}}}}"#));
        for (leg, id) in [('s', 701), ('t', 702)] {
            if mark == leg || mark == 'b' {
                h.reply(&format!(r#"{{"code":0,"data":{{"orderId":{id}}}}}"#));
            }
        }
        assert!(h.done[0].is_ok(), "{:?}", h.done);
        h.engine.store_mut().set_orders(vec![Order {
            client_order_id: Some(client.clone()),
            ..order()
        }]);
        Self {
            h,
            stem: client[..36].to_owned(),
        }
    }
    fn cancel(&mut self, ids: &[&str]) {
        self.h.command(Command::CancelOrders {
            command: 2,
            ids: ids.iter().map(|id| id.to_string()).collect(),
        });
    }
    /// Replies as BingX would to this bracket: its own stem, not the fixture's.
    fn reply(&mut self, body: &str) {
        self.h.reply(&body.replace(STEM, &self.stem));
    }
}

/// A stop whose cancel got no answer keeps the clean-up's bound of 120 calls for the rest of the
/// command. Each order past it is told as not cancelled, by its ID, and each before it as cancelled,
/// also where another entry was gone first.
#[test]
fn a_large_cancel_cut_short_tells_each_order_its_own_result() {
    for filled_first in [false, true] {
        let mut p = Placed::new('s');
        let mut rows = p.h.engine.store().orders().to_vec();
        let many: Vec<String> = (1_000..1_150).map(|id| id.to_string()).collect();
        rows.extend(many.iter().map(|id| Order {
            id: id.clone(),
            client_order_id: Some(format!("plain-{id}")),
            ..order()
        }));
        let gone = |id: &str, mark: &str, kind, side| Order {
            id: id.into(),
            client_order_id: Some(format!("tslk{}{mark}", "f".repeat(32))),
            kind,
            side,
            ..order()
        };
        rows.push(gone("21", "es", OrderType::Limit, OrderSide::Buy));
        rows.push(gone("22", "s", OrderType::StopLoss, OrderSide::Sell));
        p.h.engine.store_mut().set_orders(rows);
        let mut ids = if filled_first {
            vec!["21", "22"]
        } else {
            vec![]
        };
        ids.push(ENTRY);
        ids.extend(many.iter().map(String::as_str));
        p.cancel(&ids);
        let mut sent = Vec::new();
        while !p.h.requests.is_empty() {
            let read = p.h.requests[0].method == safe_cex_engine::Method::Get;
            let id = url(&p.h).split("orderId=").nth(1).unwrap_or_default();
            let id = id.split('&').next().unwrap().to_owned();
            match (&*id, read) {
                ("21", false) => p.h.reply(r#"{"code":80016,"msg":"order not exist"}"#),
                ("21", true) => {
                    let row = leg_cancelled(21).replace("CANCELLED", "FILLED");
                    p.h.reply(&row.replace("0.0000", "1"));
                }
                ("701", true) => {
                    let row = leg_row('s', 701, "SELL", "NEW");
                    p.reply(&order_reply(&row.replace(&format!("{STEM}s"), "")));
                }
                ("701", false) => p.h.failed(),
                (ENTRY, _) => {
                    let row = entry_row("CANCELLED", "0.0000", SETTLED);
                    p.reply(&order_reply(&row.replace("eb\"", "es\"")));
                }
                _ => {
                    p.h.reply(&leg_cancelled(id.parse().unwrap()));
                    sent.push(id);
                }
            }
        }
        assert!(
            (100..150).contains(&sent.len()),
            "the bound: {}",
            sent.len()
        );
        assert_eq!(p.h.failures.len(), 1);
        let error = &p.h.failures[0];
        assert_eq!(
            error.outcome,
            Some(safe_cex_engine::Outcome::Unknown),
            "{}",
            error.message
        );
        let rows = serde_json::to_value(error.elements.as_ref().unwrap()).unwrap();
        let rows = rows.as_array().unwrap();
        assert_eq!(rows.len(), ids.len());
        for (id, row) in ids.iter().zip(rows) {
            let cancelled = *id == ENTRY || sent.iter().any(|sent| sent == id);
            let expected = match *id {
                // Its read was still waiting behind the plain orders.
                "21" => "unknown",
                _ if cancelled => "applied",
                _ => "notSent",
            };
            assert_eq!(row["status"], expected, "{id} {row}");
        }
        let (_, skipped) = error.message.split_once("Not cancelled, because").unwrap();
        for id in &many[sent.len()..] {
            assert!(skipped.contains(&**id), "{id}: {}", error.message);
        }
        assert!(
            error.message.contains("The stop-loss 701 of cancelled")
                && error.message.contains("may still be open"),
            "{}",
            error.message
        );
    }
}

/// TEALSTREET-NEXT-ET2: BingX documents `clientOrderId` for LIMIT and MARKET
/// orders only, so a TRIGGER_MARKET leg never answers to its link. The leg is
/// read by the order ID BingX gave it when this client placed it.
#[test]
fn a_leg_this_client_placed_is_read_by_its_order_id() {
    let mut p = Placed::new('b');
    p.cancel(&[ENTRY]);
    p.reply(&order_reply(&entry_row("CANCELLED", "0.0000", SETTLED)));
    for (mark, id) in [('s', 701), ('t', 702)] {
        assert_eq!(p.h.requests[0].method, safe_cex_engine::Method::Get);
        assert!(
            url(&p.h).contains(&format!("orderId={id}")) && !url(&p.h).contains("clientOrderId"),
            "{}",
            url(&p.h)
        );
        // BingX keeps no client ID on a TRIGGER_MARKET order.
        p.reply(&order_reply(
            &leg_row(mark, id, "SELL", "NEW").replace(&format!("{STEM}{mark}"), ""),
        ));
        assert_eq!(p.h.requests[0].method, safe_cex_engine::Method::Delete);
        assert!(
            url(&p.h).contains(&format!("orderId={id}")),
            "{}",
            url(&p.h)
        );
        p.reply(&leg_cancelled(id));
    }
    assert!(p.h.requests.is_empty());
    assert!(p.h.done[1].is_ok(), "{:?}", p.h.done);
}

#[test]
fn placement_links_survive_a_frame_fed_engine_handoff_without_client_ids() {
    let placed = Placed::new('b');
    let state = placed.h.engine.venue().trading.export_venue_state(true);
    let entry = Order {
        client_order_id: None,
        ..order()
    };
    let mut store = safe_cex_engine::Store::default();
    store.set_orders(vec![entry.clone()]);
    let mut trading = Trading::default();
    assert!(trading.apply_venue_state(&state, &store));
    let mut h = Harness::with_trading(Some((entry, "LIMIT")), "NEW", None, None, trading);
    cancel(&mut h, &[ENTRY]);
    h.reply(&order_reply(
        &entry_row("CANCELLED", "0", SETTLED)
            .replace(&format!(",\"clientOrderId\":\"{STEM}eb\""), ""),
    ));
    for (mark, id) in [('s', 701), ('t', 702)] {
        assert!(url(&h).contains(&format!("orderId={id}")), "{}", url(&h));
        h.reply(&order_reply(
            &leg_row(mark, id, "SELL", "NEW")
                .replace(&format!(",\"clientOrderId\":\"{STEM}{mark}\""), ""),
        ));
        assert_eq!(h.requests[0].method, safe_cex_engine::Method::Delete);
        h.reply(&leg_cancelled(id));
    }
    assert!(h.requests.is_empty());
    assert!(h.done[0].is_ok(), "{:?}", h.done);
}

#[test]
fn review_known_link_aging_keeps_fresh_cascades_and_plain_cancels_working() {
    let mut h = Harness::new(None);
    let mut client = String::new();
    for index in 0..257 {
        h.place(vec![PlaceOrderOpts {
            stop_loss: Some(90.0),
            take_profit: Some(110.0),
            ..opts()
        }]);
        client = serde_json::from_str::<serde_json::Value>(h.body()).unwrap()["clientOrderId"]
            .as_str()
            .unwrap()
            .to_owned();
        for id in [10000 + index, 20000 + index, 30000 + index] {
            h.reply(&format!(r#"{{"code":0,"data":{{"orderId":{id}}}}}"#));
        }
    }
    h.engine.store_mut().set_orders(vec![Order {
        id: "10256".into(),
        client_order_id: None,
        ..order()
    }]);
    h.command(Command::CancelOrders {
        command: 2,
        ids: vec!["10256".into()],
    });
    h.reply(&order_reply(
        &entry_row("CANCELLED", "0", SETTLED)
            .replace(ENTRY, "10256")
            .replace(&format!("{STEM}eb"), &client),
    ));
    for (mark, id) in [('s', 20256), ('t', 30256)] {
        assert!(url(&h).contains(&format!("orderId={id}")), "{}", url(&h));
        h.reply(&order_reply(
            &leg_row(mark, id, "SELL", "NEW").replace(&format!("{STEM}{mark}"), ""),
        ));
        assert_eq!(h.requests[0].method, safe_cex_engine::Method::Delete);
        h.reply(&leg_cancelled(id));
    }
    assert!(h.requests.is_empty());
    assert!(h.done.last().unwrap().is_ok(), "{:?}", h.failures);
    h.engine.store_mut().set_orders(vec![Order {
        client_order_id: Some("plain-client".into()),
        ..order()
    }]);
    h.command(Command::CancelOrders {
        command: 3,
        ids: vec![ENTRY.into()],
    });
    assert_eq!(h.requests[0].method, safe_cex_engine::Method::Delete);
    assert!(url(&h).contains(&format!("orderId={ENTRY}")));
    h.reply(&order_reply(
        &entry_row("CANCELLED", "0", SETTLED).replace(&format!("{STEM}eb"), "plain-client"),
    ));
    assert_open_orders_read(&h);
    h.reply(&open_orders(&[]));
    assert!(h.requests.is_empty());
    assert!(failure(&h).contains("may still be open"));
    let elements = h.failures.last().unwrap().elements.as_ref().unwrap();
    assert!(matches!(&elements[0].result,
        safe_cex_engine::write_plan::ElementResult::Applied {
            effect: safe_cex_engine::write_plan::AppliedEffect::Cancel,
            target_order_id: Some(id), ..
        } if id == ENTRY));
}

#[test]
fn a_handoff_cannot_settle_a_bracket_whose_leg_placement_is_still_pending() {
    pending_handoff(false);
}

#[test]
fn review_pending_overflow_blocks_even_a_retained_native_leg_after_handoff() {
    let placed = Placed::new('s');
    let state = placed.h.engine.venue().trading.export_venue_state(true);
    let start = state
        .windows(b"{\"placed\"".len())
        .position(|window| window == b"{\"placed\"")
        .unwrap();
    let entry = Order {
        client_order_id: None,
        ..order()
    };
    let mut store = safe_cex_engine::Store::default();
    store.set_orders(vec![entry.clone()]);
    let mut trading = Trading::default();
    for pending in [
        (0..768)
            .map(|index| format!("tslk{index:032x}s"))
            .collect::<Vec<_>>(),
        vec![format!("{}s", placed.stem)],
    ] {
        let mut links: serde_json::Value = serde_json::from_slice(&state[start..]).unwrap();
        links["pending"] = serde_json::json!(pending);
        let payload = serde_json::to_vec(&links).unwrap();
        let mut frame = state[..start - 4].to_vec();
        frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        frame.extend_from_slice(&payload);
        assert!(trading.apply_venue_state(&frame, &store));
    }
    let mut receiver = Trading::default();
    assert!(receiver.apply_venue_state(&trading.export_venue_state(true), &store));
    let mut h = Harness::with_trading(Some((entry, "LIMIT")), "NEW", None, None, receiver);
    cancel(&mut h, &[ENTRY]);
    h.reply(&order_reply(
        &entry_row("CANCELLED", "0", SETTLED)
            .replace(&format!(",\"clientOrderId\":\"{STEM}eb\""), ""),
    ));
    if !h.requests.is_empty() {
        assert_open_orders_read(&h);
        h.reply(&open_orders(&[]));
    }
    assert!(h.requests.is_empty());
    assert!(failure(&h).contains("may still be open"));
}

#[test]
fn retired_pending_placements_only_warn_on_their_symbol_after_handoff() {
    for (symbol, legacy, warns) in [
        ("ETHUSDT", false, false),
        ("BTCUSDT", false, true),
        ("ETHUSDT", true, true),
    ] {
        let mut source = Harness::new(None);
        let mut placed_market = market();
        placed_market.id = symbol.replace("USDT", "-USDT");
        placed_market.symbol = symbol.into();
        source.engine.store_mut().set_markets(vec![placed_market]);
        source.place(vec![PlaceOrderOpts {
            symbol: symbol.into(),
            stop_loss: Some(90.0),
            ..opts()
        }]);
        source.reply(r#"{"code":0,"data":{"orderId":800}}"#);
        source.failed();
        assert!(source.requests.is_empty());
        let mut state = source.engine.venue().trading.export_venue_state(true);
        if legacy {
            state[0] = 5;
        }
        let entry = Order {
            client_order_id: None,
            ..order()
        };
        let mut store = safe_cex_engine::Store::default();
        store.set_orders(vec![entry.clone()]);
        let mut trading = Trading::default();
        assert!(trading.apply_venue_state(&state, &store));
        let mut h = Harness::with_trading(Some((entry, "LIMIT")), "NEW", None, None, trading);
        cancel(&mut h, &[ENTRY]);
        h.reply(&order_reply(
            &entry_row("CANCELLED", "0", SETTLED)
                .replace(&format!(",\"clientOrderId\":\"{STEM}eb\""), ""),
        ));
        assert_open_orders_read(&h);
        h.reply(&open_orders(&[]));
        assert!(h.requests.is_empty());
        assert_eq!(
            h.done[0].is_err(),
            warns,
            "symbol={symbol} legacy={legacy}: {:?}",
            h.done
        );
        if warns {
            assert!(failure(&h).contains("may still be open"));
        }
    }
}

#[test]
fn review_pending_survives_an_omitted_later_frame() {
    pending_handoff(true);
}

#[test]
fn review_sent_pending_leg_survives_retirement_before_handoff() {
    let mut source = Harness::new(None);
    source.place(vec![PlaceOrderOpts {
        stop_loss: Some(90.0),
        take_profit: Some(110.0),
        ..opts()
    }]);
    source.reply(&format!(r#"{{"code":0,"data":{{"orderId":{ENTRY}}}}}"#));
    source.failed();
    assert!(source.requests.is_empty());
    let state = source.engine.venue().trading.export_venue_state(true);
    let start = state
        .windows(b"{\"placed\"".len())
        .position(|window| window == b"{\"placed\"")
        .unwrap();
    let links: serde_json::Value = serde_json::from_slice(&state[start..]).unwrap();
    let pending = links["pending"].as_array().unwrap();
    assert_eq!(
        pending.len(),
        1,
        "only the sent SL, not the unsent TP: {links}"
    );
    assert!(pending[0].as_str().unwrap().ends_with('s'));
    assert!(
        links["scopes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|scope| scope[0] == pending[0] && scope[1] == "BTCUSDT")
    );
    let entry = Order {
        client_order_id: None,
        ..order()
    };
    let mut store = safe_cex_engine::Store::default();
    store.set_orders(vec![entry.clone()]);
    let mut trading = Trading::default();
    assert!(trading.apply_venue_state(&state, &store));
    let mut h = Harness::with_trading(Some((entry, "LIMIT")), "NEW", None, None, trading);
    cancel(&mut h, &[ENTRY]);
    h.reply(&order_reply(
        &entry_row("CANCELLED", "0", SETTLED)
            .replace(&format!(",\"clientOrderId\":\"{STEM}eb\""), ""),
    ));
    if !h.requests.is_empty() {
        assert_open_orders_read(&h);
        h.reply(&open_orders(&[]));
    }
    assert!(h.requests.is_empty());
    assert!(failure(&h).contains("may still be open"));
}

#[test]
fn review_blank_stored_client_uses_retained_identity() {
    for client in ["", "  "] {
        let mut placed = Placed::new('s');
        placed.h.engine.store_mut().set_orders(vec![Order {
            client_order_id: Some(client.into()),
            ..order()
        }]);
        placed.cancel(&[ENTRY]);
        placed.reply(&order_reply(
            &entry_row("CANCELLED", "0", SETTLED)
                .replace(&format!("{STEM}eb"), &format!("{STEM}es")),
        ));
        assert!(!placed.h.requests.is_empty(), "{:?}", placed.h.failures);
        assert!(url(&placed.h).contains("orderId=701"));
    }
}

#[test]
fn review_row_derived_lineage_survives_replacement() {
    for status in ["NEW", "OPEN"] {
        let mut legacy = vec![3, 1];
        legacy.extend_from_slice(&[0; 12]);
        let mut store = safe_cex_engine::Store::default();
        store.set_orders(vec![linked('s')]);
        let mut trading = Trading::default();
        assert!(trading.apply_venue_state(&legacy, &store));
        let mut h = Harness::with_trading(
            Some((linked('s'), "LIMIT")),
            status,
            None,
            Some(btc_band()),
            trading,
        );
        h.command(Command::AmendOrder {
            command: 1,
            id: ENTRY.into(),
            price: Some(96.0),
            amount: None,
        });
        assert!(url(&h).contains("cancelReplace"));
        let replacement_client =
            serde_json::from_str::<serde_json::Value>(h.body()).unwrap()["clientOrderId"]
                .as_str()
                .unwrap()
                .to_owned();
        h.reply(r#"{"code":0,"data":{"cancelResult":"SUCCESS","newOrderResult":"SUCCESS","newOrderId":"900"}}"#);
        h.engine.store_mut().set_orders(vec![Order {
            id: "900".into(),
            client_order_id: Some(replacement_client.clone()),
            price: 96.0,
            ..order()
        }]);
        h.command(Command::CancelOrders {
            command: 2,
            ids: vec!["900".into()],
        });
        h.reply(&order_reply(
            &entry_row("CANCELLED", "0", SETTLED)
                .replace(ENTRY, "900")
                .replace(&format!("{STEM}eb"), &replacement_client),
        ));
        if !h.requests.is_empty() {
            assert_open_orders_read(&h);
            h.reply(&open_orders(&[open_row(701, "STOP_MARKET", "SELL")]));
        }
        assert!(h.requests.is_empty());
        assert!(failure(&h).contains("may still be open"));
        assert_eq!(
            failure(&h).contains("replacement’s protection relationship"),
            status == "OPEN"
        );
    }
}

fn pending_handoff(omitted: bool) {
    let mut source = Harness::new(None);
    source.place(vec![PlaceOrderOpts {
        stop_loss: Some(90.0),
        ..opts()
    }]);
    source.reply(&format!(r#"{{"code":0,"data":{{"orderId":{ENTRY}}}}}"#));
    let state = source.engine.venue().trading.export_venue_state(true);
    let entry = Order {
        client_order_id: None,
        ..order()
    };
    let mut store = safe_cex_engine::Store::default();
    store.set_orders(vec![entry.clone()]);
    let mut trading = Trading::default();
    assert!(trading.apply_venue_state(&state, &store));
    if omitted {
        let empty = Trading::default().export_venue_state(true);
        assert!(trading.apply_venue_state(&empty, &store));
    }
    let mut h = Harness::with_trading(Some((entry, "LIMIT")), "NEW", None, None, trading);
    cancel(&mut h, &[ENTRY]);
    h.reply(&order_reply(
        &entry_row("CANCELLED", "0", SETTLED)
            .replace(&format!(",\"clientOrderId\":\"{STEM}eb\""), ""),
    ));
    assert!(h.requests.is_empty());
    assert!(failure(&h).contains("may still be open"), "{}", failure(&h));
}

#[test]
fn review_missing_client_rejects_conflicting_reserved_stem() {
    let placed = Placed::new('s');
    let state = placed.h.engine.venue().trading.export_venue_state(true);
    let entry = Order {
        client_order_id: None,
        ..order()
    };
    let mut store = safe_cex_engine::Store::default();
    store.set_orders(vec![entry.clone()]);
    let mut trading = Trading::default();
    assert!(trading.apply_venue_state(&state, &store));
    let mut h = Harness::with_trading(Some((entry, "LIMIT")), "NEW", None, None, trading);
    cancel(&mut h, &[ENTRY]);
    h.reply(&order_reply(
        &entry_row("CANCELLED", "0", SETTLED).replace(STEM, "tslkffffffffffffffffffffffffffffffff"),
    ));
    assert!(h.requests.is_empty());
    assert!(
        failure(&h).contains("client ID doesn’t match"),
        "{}",
        failure(&h)
    );
    assert!(failure(&h).contains("may still be open"), "{}", failure(&h));
}

#[test]
fn a_price_replacements_id_keeps_the_placed_brackets_cascade() {
    price_replacement_cascade(false);
}

#[test]
fn review_an_aged_restricted_replacement_warns_instead_of_silently_ruling_out_its_legs() {
    price_replacement_cascade(true);
}

fn price_replacement_cascade(aged: bool) {
    for status in ["NEW", "PENDING"] {
        let placed = Placed::new('s');
        let state = placed.h.engine.venue().trading.export_venue_state(true);
        let mut store = safe_cex_engine::Store::default();
        store.set_orders(vec![order()]);
        let mut trading = Trading::default();
        assert!(trading.apply_venue_state(&state, &store));
        let mut h = Harness::with_trading(
            Some((order(), "LIMIT")),
            status,
            None,
            Some(btc_band()),
            trading,
        );
        h.command(Command::AmendOrder {
            command: 1,
            id: ENTRY.into(),
            price: Some(96.0),
            amount: None,
        });
        assert!(url(&h).contains("cancelReplace"), "{}", url(&h));
        assert!(h.body().contains(if status == "NEW" {
            "ONLY_NEW"
        } else {
            "ONLY_PENDING"
        }));
        let replacement_client =
            serde_json::from_str::<serde_json::Value>(h.body()).unwrap()["clientOrderId"]
                .as_str()
                .unwrap()
                .to_owned();
        h.reply(r#"{"code":0,"data":{"cancelResult":"SUCCESS","newOrderResult":"SUCCESS","newOrderId":"900"}}"#);
        assert!(h.done[0].is_ok(), "{:?}", h.done);
        if aged {
            for index in 0..257 {
                h.place(vec![PlaceOrderOpts {
                    stop_loss: Some(90.0),
                    take_profit: Some(110.0),
                    ..opts()
                }]);
                for id in [10000 + index, 20000 + index, 30000 + index] {
                    h.reply(&format!(r#"{{"code":0,"data":{{"orderId":{id}}}}}"#));
                }
            }
        }
        h.engine.store_mut().set_orders(vec![Order {
            id: "900".into(),
            client_order_id: Some(replacement_client.clone()),
            price: 96.0,
            ..order()
        }]);
        h.command(Command::CancelOrders {
            command: 2,
            ids: vec!["900".into()],
        });
        h.reply(&order_reply(
            &entry_row("CANCELLED", "0", SETTLED)
                .replace(ENTRY, "900")
                .replace(&format!("{STEM}eb"), &replacement_client),
        ));
        if aged {
            assert_open_orders_read(&h);
            h.reply(&open_orders(&[open_row(701, "STOP_MARKET", "SELL")]));
            assert!(h.requests.is_empty());
            assert!(failure(&h).contains("701") && failure(&h).contains("may still be open"));
            continue;
        }
        assert!(url(&h).contains("orderId=701"), "{}", url(&h));
        h.reply(&order_reply(
            &leg_row('s', 701, "SELL", "NEW")
                .replace(&format!(",\"clientOrderId\":\"{STEM}s\""), ""),
        ));
        assert_eq!(h.requests[0].method, safe_cex_engine::Method::Delete);
        h.reply(&leg_cancelled(701));
        assert!(h.requests.is_empty());
        assert!(h.done[1].is_ok(), "{:?}", h.done);
    }
}

#[test]
fn an_unrestricted_replacement_keeps_protection_for_a_racing_partial_fill() {
    for status in ["OPEN", "WORKING"] {
        for handoff in [false, true] {
            let placed = Placed::new('b');
            let state = placed.h.engine.venue().trading.export_venue_state(true);
            let mut store = safe_cex_engine::Store::default();
            store.set_orders(vec![order()]);
            let mut trading = Trading::default();
            assert!(trading.apply_venue_state(&state, &store));
            let mut h = Harness::with_trading(
                Some((order(), "LIMIT")),
                status,
                None,
                Some(btc_band()),
                trading,
            );
            h.command(Command::AmendOrder {
                command: 1,
                id: ENTRY.into(),
                price: Some(96.0),
                amount: None,
            });
            assert!(url(&h).contains("cancelReplace"), "{}", url(&h));
            assert!(!h.body().contains("cancelRestrictions"));
            let replacement_client =
                serde_json::from_str::<serde_json::Value>(h.body()).unwrap()["clientOrderId"]
                    .as_str()
                    .unwrap()
                    .to_owned();
            h.reply(&format!(
                r#"{{"code":0,"data":{{"cancelOrderId":"{ENTRY}","cancelResult":"SUCCESS","executedQty":"0.4","newOrderResult":"SUCCESS","newOrderId":"900"}}}}"#
            ));
            assert!(
                failure(&h).contains("Order replaced")
                    && failure(&h).contains("because its link to its TP/SL orders is unknown;"),
                "{}",
                failure(&h)
            );
            let replacement = Order {
                id: "900".into(),
                client_order_id: Some(replacement_client.clone()),
                price: 96.0,
                ..order()
            };
            h.engine.store_mut().set_orders(vec![replacement.clone()]);
            if handoff {
                let state = h.engine.venue().trading.export_venue_state(true);
                let mut trading = Trading::default();
                assert!(trading.apply_venue_state(&state, h.engine.store()));
                h = Harness::with_trading(
                    Some((replacement, "LIMIT")),
                    "NEW",
                    None,
                    Some(btc_band()),
                    trading,
                );
            }
            h.command(Command::CancelOrders {
                command: 2,
                ids: vec!["900".into()],
            });
            h.reply(&order_reply(
                &entry_row("CANCELLED", "0", SETTLED)
                    .replace(ENTRY, "900")
                    .replace(&format!("{STEM}eb"), &replacement_client),
            ));
            assert_open_orders_read(&h);
            h.reply(&open_orders(&[
                open_row(701, "STOP_MARKET", "SELL"),
                open_row(702, "TAKE_PROFIT_MARKET", "SELL"),
            ]));
            assert!(h.requests.is_empty(), "{status} handoff={handoff}");
            let message = failure(&h);
            assert!(
                message.contains("may still be open")
                    && message.contains("701")
                    && message.contains("702")
                    && message.contains("replacement’s protection relationship"),
                "{status} handoff={handoff}: {message}"
            );
        }
    }
}

/// TEALSTREET-NEXT-ET2: legs this client has no order ID for (placed before a
/// reload, or from another client) are decided by the symbol's open orders, as
/// for an entry with no client ID (TEAL-196), not by a client-ID lookup BingX
/// can never answer.
#[test]
fn legs_this_client_did_not_place_are_decided_by_the_symbol_open_orders() {
    let mut h = harness(vec![linked('b')]);
    cancel(&mut h, &[ENTRY]);
    h.reply(&order_reply(&entry_row("CANCELLED", "0.0000", SETTLED)));
    assert_open_orders_read(&h);
    h.reply(&open_orders(&[open_row(555, "LIMIT", "SELL")]));
    assert!(h.requests.is_empty(), "{:?}", h.requests);
    assert!(h.done[0].is_ok(), "{:?}", h.done);

    let mut h = harness(vec![linked('b')]);
    cancel(&mut h, &[ENTRY]);
    h.reply(&order_reply(&entry_row("CANCELLED", "0.0000", SETTLED)));
    assert_open_orders_read(&h);
    h.reply(&open_orders(&[
        open_row(701, "TRIGGER_MARKET", "SELL"),
        open_row(702, "TRIGGER_MARKET", "SELL"),
    ]));
    assert!(h.requests.is_empty(), "{:?}", h.requests);
    let message = failure(&h);
    assert!(
        message.contains(&format!("Entry {ENTRY} was cancelled"))
            && message.contains("may still be open")
            && message.contains("701 (TRIGGER_MARKET SELL)")
            && message.contains("702 (TRIGGER_MARKET SELL)")
            && !message.contains("has no record"),
        "{message}"
    );
}

/// A leg whose placement BingX refused has no order ID: it joins the symbol's
/// open-orders read, which follows every cancel in the command and never counts
/// the placed leg the cascade reads and cancels itself.
#[test]
fn a_leg_bingx_refused_at_placement_is_decided_after_every_cancel() {
    let mut h = Harness::new(None);
    h.place(vec![PlaceOrderOpts {
        stop_loss: Some(90.0),
        take_profit: Some(110.0),
        ..opts()
    }]);
    let client = serde_json::from_str::<serde_json::Value>(h.body()).unwrap()["clientOrderId"]
        .as_str()
        .unwrap()
        .to_owned();
    h.reply(&format!(r#"{{"code":0,"data":{{"orderId":{ENTRY}}}}}"#));
    h.reply(r#"{"code":0,"data":{"orderId":701}}"#);
    h.reply(r#"{"code":101204,"msg":"scripted refusal"}"#);
    assert!(h.requests.is_empty());
    let plain = Order {
        id: "556".into(),
        ..order()
    };
    h.engine.store_mut().set_orders(vec![
        Order {
            client_order_id: Some(client.clone()),
            ..order()
        },
        plain,
    ]);
    let mut p = Placed {
        h,
        stem: client[..36].to_owned(),
    };
    p.cancel(&[ENTRY, "556"]);
    p.reply(&order_reply(&entry_row("CANCELLED", "0.0000", SETTLED)));
    assert!(url(&p.h).contains("orderId=701"), "{}", url(&p.h));
    p.reply(&order_reply(&leg_row('s', 701, "SELL", "NEW")));
    assert_eq!(p.h.requests[0].method, safe_cex_engine::Method::Delete);
    p.reply(&leg_cancelled(701));
    assert!(url(&p.h).contains("orderId=556"), "{}", url(&p.h));
    p.reply(&order_reply(
        &entry_row("CANCELLED", "0.0000", SETTLED)
            .replace(ENTRY, "556")
            .replace(&format!("{STEM}eb"), "original"),
    ));
    assert_open_orders_read(&p.h);
    // BingX's open orders still list the stop-loss read before its cancel landed.
    p.reply(&open_orders(&[open_row(701, "TRIGGER_MARKET", "SELL")]));
    assert!(p.h.requests.is_empty(), "{:?}", p.h.requests);
    assert!(p.h.done[1].is_ok(), "{:?}", p.h.done);
}

/// An open-orders read for legs this client has no order ID for that fails or
/// is lost proves nothing: the entry is named.
#[test]
fn legs_with_no_order_id_whose_open_orders_read_fails_are_named() {
    for lost in [false, true] {
        let mut h = harness(vec![linked('t')]);
        cancel(&mut h, &[ENTRY]);
        h.reply(&order_reply(
            &entry_row("CANCELLED", "0.0000", SETTLED).replace("eb\"", "et\""),
        ));
        assert_open_orders_read(&h);
        if lost {
            h.failed();
        } else {
            h.reply(r#"{"code":100500,"msg":"internal error"}"#);
        }
        assert!(h.requests.is_empty());
        let message = failure(&h);
        assert!(
            message.contains(&format!("Entry {ENTRY} was cancelled"))
                && message.contains("may still be open")
                && message.contains("their order IDs aren’t known here"),
            "{lost}: {message}"
        );
    }
}

/// Codex FINDINGS on ab4e6c3c: a leg BingX just reported open whose cancel then
/// answers "order not exist" is not proven gone, so it is named, never settled.
#[test]
fn a_leg_read_open_whose_cancel_finds_no_order_is_named() {
    for reply in [
        r#"{"code":80016,"msg":"order does not exist"}"#,
        r#"{"code":109421,"msg":"order not exist"}"#,
    ] {
        let mut p = Placed::new('s');
        p.cancel(&[ENTRY]);
        p.reply(&order_reply(
            &entry_row("CANCELLED", "0.0000", SETTLED).replace("eb\"", "es\""),
        ));
        p.reply(&order_reply(&leg_row('s', 701, "SELL", "NEW")));
        assert_eq!(p.h.requests[0].method, safe_cex_engine::Method::Delete);
        p.reply(reply);
        assert!(p.h.requests.is_empty(), "{reply}");
        let message = failure(&p.h);
        assert!(
            message.contains(&format!(
                "stop-loss 701 of cancelled entry {ENTRY} may still be open"
            )),
            "{reply}: {message}"
        );
    }
}

/// Claude FINDINGS on ab4e6c3c: a remembered leg cancelled elsewhere (moved in
/// the BingX app, say) may have a replacement open, so it is not settled quietly:
/// the symbol's open orders decide, as for a leg with no order ID.
#[test]
fn a_placed_leg_cancelled_elsewhere_is_decided_by_the_symbol_open_orders() {
    for (open, warns) in [
        (vec![], false),
        (vec![open_row(990, "STOP_MARKET", "SELL")], true),
    ] {
        let mut p = Placed::new('s');
        p.cancel(&[ENTRY]);
        p.reply(&order_reply(
            &entry_row("CANCELLED", "0.0000", SETTLED).replace("eb\"", "es\""),
        ));
        assert!(url(&p.h).contains("orderId=701"), "{}", url(&p.h));
        p.reply(&order_reply(&leg_row('s', 701, "SELL", "CANCELLED")));
        assert_open_orders_read(&p.h);
        p.reply(&open_orders(&open));
        assert!(p.h.requests.is_empty(), "{:?}", p.h.requests);
        if warns {
            let message = failure(&p.h);
            assert!(
                message.contains(&format!("Entry {ENTRY} was cancelled"))
                    && message.contains("may still be open")
                    && message.contains("990 (STOP_MARKET SELL)"),
                "{message}"
            );
        } else {
            assert!(p.h.done[1].is_ok(), "{:?}", p.h.done);
        }
    }
}

/// Claude FINDINGS on ab4e6c3c: an entry cancelled while this client is still
/// placing its legs can't rule them out with an open-orders read: each leg whose
/// placement is in flight or still queued is named.
#[test]
fn a_leg_this_client_is_still_placing_is_named() {
    let mut h = Harness::new(None);
    h.place(vec![PlaceOrderOpts {
        stop_loss: Some(90.0),
        take_profit: Some(110.0),
        ..opts()
    }]);
    let client = serde_json::from_str::<serde_json::Value>(h.body()).unwrap()["clientOrderId"]
        .as_str()
        .unwrap()
        .to_owned();
    h.reply(&format!(r#"{{"code":0,"data":{{"orderId":{ENTRY}}}}}"#));
    // The stop-loss placement is in flight; the take-profit is still queued.
    assert!(
        h.body().contains("\"type\":\"TRIGGER_MARKET\""),
        "{}",
        h.body()
    );
    let in_flight = h.requests.remove(0);
    h.engine.store_mut().set_orders(vec![Order {
        client_order_id: Some(client.clone()),
        ..order()
    }]);
    h.command(Command::CancelOrders {
        command: 2,
        ids: vec![ENTRY.into()],
    });
    assert!(url(&h).contains(&format!("orderId={ENTRY}")), "{}", url(&h));
    h.reply(&order_reply(
        &entry_row("CANCELLED", "0.0000", SETTLED).replace(&format!("{STEM}eb"), &client),
    ));
    assert!(h.requests.is_empty(), "{:?}", h.requests);
    let message = failure(&h);
    for leg in ["stop-loss", "take-profit"] {
        assert!(
            message.contains(&format!(
                "{leg} of cancelled entry {ENTRY} may still be open (its placement hasn’t been confirmed yet)"
            )),
            "{leg}: {message}"
        );
    }
    h.requests.push(in_flight);
}

/// Claude FINDINGS on ab4e6c3c: moving a leg this client placed cancels it and
/// places a replacement with no client ID; the link follows the replacement, so
/// cancelling the entry cancels the moved leg.
#[test]
fn a_moved_leg_is_followed_to_its_replacement() {
    moved_leg_handoff(false, false);
}

#[test]
fn a_moved_leg_supersedes_the_imported_predecessor_after_handoff() {
    moved_leg_handoff(true, false);
}

#[test]
fn a_moved_leg_keeps_cleanup_after_full_proof_history_and_handoff() {
    moved_leg_handoff(true, true);
}

fn moved_leg_handoff(handoff: bool, full_history: bool) {
    let mut leg = order();
    leg.kind = OrderType::StopLoss;
    leg.side = OrderSide::Sell;
    leg.price = 90.0;
    leg.reduce_only = true;
    leg.client_order_id = None;
    leg.trigger_type = Some(StopTriggerType::MarkPrice);
    let mut h = Harness::new(Some((leg, "TRIGGER_MARKET")));
    h.place(vec![PlaceOrderOpts {
        stop_loss: Some(90.0),
        ..opts()
    }]);
    let client = serde_json::from_str::<serde_json::Value>(h.body()).unwrap()["clientOrderId"]
        .as_str()
        .unwrap()
        .to_owned();
    h.reply(r#"{"code":0,"data":{"orderId":800}}"#);
    h.reply(&format!(r#"{{"code":0,"data":{{"orderId":{ENTRY}}}}}"#));
    assert!(h.done[0].is_ok(), "{:?}", h.done);

    if full_history {
        let leg_client = format!("{}s", &client[..client.len() - 2]);
        import_link_change(&mut h, |links| {
            links["superseded"] = serde_json::json!(
                (0..768)
                    .map(|index| {
                        let old = (10000 + index).to_string();
                        let new = if index == 767 {
                            ENTRY.to_owned()
                        } else {
                            (10001 + index).to_string()
                        };
                        (old, new, leg_client.clone())
                    })
                    .collect::<Vec<_>>()
            );
        });
        h.engine.handle(
            h.now,
            Event::WsMessage {
                socket: SocketId(0),
                text: "[100,100,100]",
            },
        );
        h.collect();
    }

    let mut receiver = Trading::default();
    assert!(receiver.apply_venue_state(
        &h.engine.venue().trading.export_venue_state(true),
        h.engine.store()
    ));

    // The stop-loss moves; a position on its side lets the move through.
    h.engine.store_mut().set_positions(vec![position()]);
    h.command(Command::AmendOrder {
        command: 2,
        id: ENTRY.into(),
        price: Some(91.0),
        amount: None,
    });
    if handoff {
        assert!(receiver.apply_venue_state(
            &h.engine.venue().trading.export_venue_state(true),
            h.engine.store()
        ));
    }
    assert!(
        url(&h).contains(&format!("orderId={ENTRY}")),
        "{:?}",
        h.done
    );
    h.reply(&serde_json::json!({"code":0,"data":{"orderId":ENTRY,"status":"CANCELED","executedQty":"0"}}).to_string());
    h.reply(r#"{"code":0,"data":{"order":{"orderId":"5","status":"NEW"}}}"#);
    assert!(h.done[1].is_ok(), "{:?}", h.done);

    h.engine.store_mut().set_orders(vec![Order {
        id: "800".into(),
        client_order_id: Some(client.clone()),
        ..order()
    }]);
    if handoff {
        let state = h.engine.venue().trading.export_venue_state(true);
        let entry = h.engine.store().order("800").unwrap().clone();
        assert!(receiver.apply_venue_state(&state, h.engine.store()));
        let mut next = Trading::default();
        assert!(next.apply_venue_state(&receiver.export_venue_state(true), h.engine.store()));
        h = Harness::with_trading(Some((entry, "LIMIT")), "NEW", None, None, next);
    }
    h.command(Command::CancelOrders {
        command: 3,
        ids: vec!["800".into()],
    });
    h.reply(&order_reply(
        &entry_row("CANCELLED", "0.0000", SETTLED)
            .replace(ENTRY, "800")
            .replace(&format!("{STEM}es"), &client)
            .replace(&format!("{STEM}eb"), &client),
    ));
    assert!(url(&h).contains("orderId=5"), "{}", url(&h));
    h.reply(&order_reply(
        &leg_row('s', 5, "SELL", "NEW")
            .replace("TRIGGER_MARKET", "STOP_MARKET")
            .replace(&format!("{STEM}s"), ""),
    ));
    assert_eq!(h.requests[0].method, safe_cex_engine::Method::Delete);
    assert!(url(&h).contains("orderId=5"), "{}", url(&h));
    h.reply(&leg_cancelled(5));
    assert!(h.requests.is_empty(), "{:?}", h.requests);
    assert!(h.done.last().unwrap().is_ok(), "{:?}", h.done);
}

/// A stop-loss order `ENTRY` (seeded, reconciled TRIGGER_MARKET) moving under a
/// position: its cancel is answered and its replacement is left in flight.
fn stop_move_in_flight() -> (Harness, safe_cex_engine::HttpRequest) {
    let mut leg = order();
    leg.kind = OrderType::StopLoss;
    leg.side = OrderSide::Sell;
    leg.price = 90.0;
    leg.reduce_only = true;
    leg.client_order_id = None;
    leg.trigger_type = Some(StopTriggerType::MarkPrice);
    let mut h = Harness::new(Some((leg, "TRIGGER_MARKET")));
    h.engine.store_mut().set_positions(vec![position()]);
    h.command(Command::AmendOrder {
        command: 1,
        id: ENTRY.into(),
        price: Some(91.0),
        amount: None,
    });
    assert!(
        url(&h).contains(&format!("orderId={ENTRY}")),
        "{:?}",
        h.done
    );
    h.reply(&serde_json::json!({"code":0,"data":{"orderId":ENTRY,"status":"CANCELED","executedQty":"0"}}).to_string());
    assert!(h.body().contains("\"stopPrice\":91"), "{}", h.body());
    let replacement = h.requests.remove(0);
    (h, replacement)
}

/// Codex FINDINGS on 156e8fb4: a leg this client is moving reads cancelled while
/// its replacement is still landing, so an open-orders read can't rule it out:
/// the leg is named.
#[test]
fn a_leg_cancelled_by_a_move_still_in_flight_is_named() {
    // The bracket's stop-loss is the order being moved.
    let mut leg = order();
    leg.kind = OrderType::StopLoss;
    leg.side = OrderSide::Sell;
    leg.price = 90.0;
    leg.reduce_only = true;
    leg.client_order_id = None;
    leg.trigger_type = Some(StopTriggerType::MarkPrice);
    let mut h = Harness::new(Some((leg, "TRIGGER_MARKET")));
    h.place(vec![PlaceOrderOpts {
        stop_loss: Some(90.0),
        ..opts()
    }]);
    let client = serde_json::from_str::<serde_json::Value>(h.body()).unwrap()["clientOrderId"]
        .as_str()
        .unwrap()
        .to_owned();
    h.reply(r#"{"code":0,"data":{"orderId":800}}"#);
    h.reply(&format!(r#"{{"code":0,"data":{{"orderId":{ENTRY}}}}}"#));
    assert!(h.done[0].is_ok(), "{:?}", h.done);
    h.engine.store_mut().set_positions(vec![position()]);
    h.command(Command::AmendOrder {
        command: 2,
        id: ENTRY.into(),
        price: Some(91.0),
        amount: None,
    });
    h.reply(&serde_json::json!({"code":0,"data":{"orderId":ENTRY,"status":"CANCELED","executedQty":"0"}}).to_string());
    let replacement = h.requests.remove(0);

    h.engine.store_mut().set_orders(vec![Order {
        id: "800".into(),
        client_order_id: Some(client.clone()),
        ..order()
    }]);
    h.command(Command::CancelOrders {
        command: 3,
        ids: vec!["800".into()],
    });
    h.reply(&order_reply(
        &entry_row("CANCELLED", "0.0000", SETTLED)
            .replace(ENTRY, "800")
            .replace(&format!("{STEM}eb"), &client),
    ));
    assert!(url(&h).contains(&format!("orderId={ENTRY}")), "{}", url(&h));
    h.reply(&order_reply(
        &leg_row('s', 0, "SELL", "CANCELLED")
            .replace("\"orderId\":0", &format!("\"orderId\":{ENTRY}"))
            .replace(&format!("{STEM}s"), ""),
    ));
    assert!(h.requests.is_empty(), "{:?}", h.requests);
    let message = failure(&h);
    assert!(
        message.contains(&format!(
            "stop-loss {ENTRY} of cancelled entry 800 may still be open (it is being moved)"
        )),
        "{message}"
    );
    h.requests.push(replacement);
}

/// Codex FINDINGS on 156e8fb4: an open-orders read that finds nothing while a
/// stop move on the symbol is still landing proves nothing: the warning stays.
#[test]
fn an_open_orders_read_during_a_stop_move_on_the_symbol_still_warns() {
    let (mut h, replacement) = stop_move_in_flight();
    h.engine.store_mut().set_orders(vec![Order {
        id: "800".into(),
        ..linked('b')
    }]);
    h.command(Command::CancelOrders {
        command: 2,
        ids: vec!["800".into()],
    });
    h.reply(&order_reply(
        &entry_row("CANCELLED", "0.0000", SETTLED).replace(ENTRY, "800"),
    ));
    assert_open_orders_read(&h);
    h.reply(&open_orders(&[]));
    assert!(h.requests.is_empty(), "{:?}", h.requests);
    let message = failure(&h);
    assert!(
        message.contains("Entry 800 was cancelled")
            && message.contains("may still be open")
            && message.contains("was being moved during the check"),
        "{message}"
    );
    h.requests.push(replacement);
}

/// Codex FINDINGS on 7734d80d: an open-orders snapshot taken mid-move can be
/// answered only after the move's replacement landed and the move settled. A
/// move admitted while the read was outstanding keeps the warning.
#[test]
fn a_stop_move_that_settles_while_the_open_orders_read_is_out_still_warns() {
    let mut leg = order();
    leg.kind = OrderType::StopLoss;
    leg.side = OrderSide::Sell;
    leg.price = 90.0;
    leg.reduce_only = true;
    leg.client_order_id = None;
    leg.trigger_type = Some(StopTriggerType::MarkPrice);
    let mut h = Harness::new(Some((leg.clone(), "TRIGGER_MARKET")));
    h.engine.store_mut().set_positions(vec![position()]);
    h.engine.store_mut().set_orders(vec![
        leg,
        Order {
            id: "800".into(),
            ..linked('b')
        },
    ]);
    h.command(Command::CancelOrders {
        command: 1,
        ids: vec!["800".into()],
    });
    h.reply(&order_reply(
        &entry_row("CANCELLED", "0.0000", SETTLED).replace(ENTRY, "800"),
    ));
    assert_open_orders_read(&h);
    let read = h.requests.remove(0);

    // The whole move runs while the read is out.
    h.command(Command::AmendOrder {
        command: 2,
        id: ENTRY.into(),
        price: Some(91.0),
        amount: None,
    });
    assert!(
        url(&h).contains(&format!("orderId={ENTRY}")),
        "{:?}",
        h.done
    );
    h.reply(&serde_json::json!({"code":0,"data":{"orderId":ENTRY,"status":"CANCELED","executedQty":"0"}}).to_string());
    h.reply(r#"{"code":0,"data":{"order":{"orderId":"5","status":"NEW"}}}"#);
    assert!(h.done[0].is_ok(), "{:?}", h.done);

    h.requests.push(read);
    h.reply(&open_orders(&[]));
    assert!(h.requests.is_empty(), "{:?}", h.requests);
    let message = failure(&h);
    assert!(
        message.contains("Entry 800 was cancelled")
            && message.contains("may still be open")
            && message.contains("was being moved during the check"),
        "{message}"
    );
}

#[test]
fn independent_cleanup_survives_a_503_leg_cancel() {
    let mut p = Placed::new('b');
    p.cancel(&[ENTRY]);
    p.reply(&order_reply(&entry_row("CANCELLED", "0.0000", SETTLED)));
    p.reply(&order_reply(&leg_row('s', 701, "SELL", "NEW")));
    p.h.reply_status(503, "upstream unavailable");
    assert!(p.h.failures.is_empty(), "{:?}", p.h.failures);
    p.reply(&order_reply(&leg_row('t', 702, "SELL", "NEW")));
    p.reply(&leg_cancelled(702));
    let error = p.h.failures.last().expect("original Unknown remains");
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
    assert!(error.message.contains("stop-loss"), "{}", error.message);
    assert!(!error.message.contains("take-profit"), "{}", error.message);
}

/// TEAL-501: the account scope a host seals restart state for.
const SCOPE: &str = "bingx:account-a";
use safe_cex_engine::restart_state::Refusal;

fn restart_links(record: &[u8]) -> serde_json::Value {
    let payload = safe_cex_engine::restart_state::open(SCOPE, record).expect("own scope");
    assert_eq!(payload[0], 2, "restart record version");
    let record: serde_json::Value = serde_json::from_slice(&payload[1..]).unwrap();
    record["links"].clone()
}
/// A fresh engine, as after a sleep-wake or reload, holding the bracket's entry
/// with its client ID (BingX keeps it on LIMIT) and no links of its own.
fn restarted(stem: &str) -> Harness {
    let entry = Order {
        client_order_id: Some(format!("{stem}eb")),
        ..order()
    };
    Harness::with_trading(
        Some((entry, "LIMIT")),
        "NEW",
        None,
        None,
        Trading::default(),
    )
}
fn cancel_restarted_entry(h: &mut Harness, stem: &str) {
    cancel(h, &[ENTRY]);
    h.reply(&order_reply(
        &entry_row("CANCELLED", "0", SETTLED).replace(STEM, stem),
    ));
}

/// TEALSTREET-NEXT-F5X: links used to live only in engine memory and handoffs,
/// so after a restart an entry cancel could only name its legs. Restored, the
/// cascade reads and cancels each leg by the exact order ID it was placed with.
#[test]
fn a_bracket_placed_before_an_engine_restart_cascades_after_it() {
    let mut placed = Placed::new('b');
    let record = placed.h.engine.export_restart_state(SCOPE).unwrap();
    let stem = placed.stem.clone();
    drop(placed);

    // Control: without the record the restarted engine can only probe the symbol.
    let mut control = restarted(&stem);
    cancel_restarted_entry(&mut control, &stem);
    assert_open_orders_read(&control);

    let mut h = restarted(&stem);
    assert_eq!(h.engine.restore_restart_state(SCOPE, &record), Ok(()));
    cancel_restarted_entry(&mut h, &stem);
    for (mark, id) in [('s', 701), ('t', 702)] {
        assert_eq!(h.requests[0].method, safe_cex_engine::Method::Get);
        assert!(url(&h).contains(&format!("orderId={id}")), "{}", url(&h));
        h.reply(&order_reply(
            &leg_row(mark, id, "SELL", "NEW")
                .replace(&format!(",\"clientOrderId\":\"{STEM}{mark}\""), ""),
        ));
        assert_eq!(h.requests[0].method, safe_cex_engine::Method::Delete);
        assert!(url(&h).contains(&format!("orderId={id}")), "{}", url(&h));
        h.reply(&leg_cancelled(id));
    }
    assert!(h.requests.is_empty(), "{:?}", h.requests);
    assert!(h.done[0].is_ok(), "{:?}", h.done);

    // The restored engine exports the links again, so a second restart keeps them.
    let again = h.engine.export_restart_state(SCOPE).unwrap();
    let mut third = restarted(&stem);
    assert_eq!(third.engine.restart_link_count(), Some(0));
    assert_eq!(third.engine.restore_restart_state(SCOPE, &again), Ok(()));
    assert_eq!(third.engine.restart_link_count(), Some(2));
}

/// A record from another account is refused before any link is read: the
/// restarted engine behaves exactly as with no record.
#[test]
fn restart_links_never_cross_accounts() {
    let mut placed = Placed::new('b');
    let record = placed.h.engine.export_restart_state(SCOPE).unwrap();
    let stem = placed.stem.clone();
    let mut h = restarted(&stem);
    for scope in ["bingx:account-b", ""] {
        assert_eq!(
            h.engine.restore_restart_state(scope, &record),
            Err(Refusal::Account)
        );
    }
    assert_eq!(h.engine.restart_link_count(), Some(0));
    cancel_restarted_entry(&mut h, &stem);
    assert_open_orders_read(&h);
    assert!(
        !h.requests
            .iter()
            .any(|request| request.url.contains("orderId=701")),
        "{:?}",
        h.requests
    );
}

/// A corrupt, truncated, other-version or oversized record applies nothing.
#[test]
fn a_corrupt_or_old_restart_record_fails_closed() {
    let mut placed = Placed::new('b');
    let record = placed.h.engine.export_restart_state(SCOPE).unwrap();
    let stem = placed.stem.clone();
    let payload = safe_cex_engine::restart_state::open(SCOPE, &record).unwrap();
    let mut other_version = payload.to_vec();
    other_version[0] = 3;
    let mut bad_json = payload.to_vec();
    bad_json.truncate(payload.len() - 1);
    let too_many: Vec<_> = (0..769)
        .map(|id| serde_json::json!([id.to_string(), null]))
        .collect();
    let mut oversized = vec![1];
    oversized.extend(
        serde_json::to_vec(&serde_json::json!({
            "placed": too_many, "pending": [], "pending_incomplete": false
        }))
        .unwrap(),
    );
    let invalid_client = [1]
        .into_iter()
        .chain(
            serde_json::to_vec(&serde_json::json!({
                "placed": [["701", "not-a-link"]], "pending": [], "pending_incomplete": false
            }))
            .unwrap(),
        )
        .collect::<Vec<_>>();
    for (refusal, bytes) in [
        (Refusal::Version, other_version),
        (Refusal::Malformed, bad_json),
        (Refusal::TooLarge, oversized),
        (Refusal::Malformed, invalid_client),
        (Refusal::Malformed, Vec::new()),
    ] {
        let sealed = safe_cex_engine::restart_state::seal(SCOPE, &bytes).unwrap();
        let mut h = restarted(&stem);
        assert_eq!(h.engine.restore_restart_state(SCOPE, &sealed), Err(refusal));
        cancel_restarted_entry(&mut h, &stem);
        assert_open_orders_read(&h);
    }
    let mut h = restarted(&stem);
    assert_eq!(
        h.engine
            .restore_restart_state(SCOPE, &record[..record.len() - 1]),
        Err(Refusal::Malformed)
    );
}

/// The bracket's rows as the source lists them, each with its own status.
fn bracket_rows(stem: &str, statuses: [OrderStatus; 3]) -> Vec<Order> {
    let [entry, stop, target] = statuses;
    let leg = |id: &str, kind, status| Order {
        id: id.into(),
        client_order_id: None,
        kind,
        status,
        side: OrderSide::Sell,
        reduce_only: true,
        ..order()
    };
    vec![
        Order {
            client_order_id: Some(format!("{stem}eb")),
            status: entry,
            ..order()
        },
        leg("701", OrderType::StopLoss, stop),
        leg("702", OrderType::TakeProfit, target),
    ]
}
fn placed_count(h: &mut Harness) -> usize {
    let record = h.engine.export_restart_state(SCOPE).unwrap();
    restart_links(&record)["placed"].as_array().unwrap().len()
}
/// A source frame carrying the store's orders beside a complete order read sent at `sent`.
fn orders_read(h: &mut Harness, now: f64, sent: f64) {
    h.now = now;
    h.engine.handle(
        now,
        Event::WsMessage {
            socket: SocketId(0),
            text: &format!("orders-read:{sent}"),
        },
    );
    h.collect();
}

/// A bracket leaves the shared record only when its entry and both its legs are
/// known filled or cancelled: a closed entry's legs may still be open.
#[test]
fn a_bracket_leaves_the_record_only_when_its_entry_and_legs_are_closed() {
    use OrderStatus::{Canceled, Canceling, Closed, Creating, Open, Updating};
    let mut placed = Placed::new('b');
    let stem = placed.stem.clone();
    for statuses in [
        [Open, Open, Open],
        [Closed, Open, Open],
        [Closed, Closed, Open],
        [Closed, Canceling, Canceled],
        [Closed, Updating, Canceled],
        [Creating, Canceled, Canceled],
        [Open, Canceled, Canceled],
    ] {
        placed
            .h
            .engine
            .store_mut()
            .set_orders(bracket_rows(&stem, statuses));
        assert_eq!(placed_count(&mut placed.h), 3, "{statuses:?}");
    }
    placed
        .h
        .engine
        .store_mut()
        .set_orders(bracket_rows(&stem, [Closed, Closed, Canceled]));
    assert_eq!(placed_count(&mut placed.h), 0);
}

/// Missing from the order list is closed only when BingX listed the whole
/// account after this engine last knew the order, with no stream gap since.
#[test]
fn an_order_missing_from_the_list_is_closed_only_by_a_later_complete_read() {
    let mut placed = Placed::new('b');
    placed.h.engine.store_mut().set_orders(vec![]);
    assert_eq!(placed_count(&mut placed.h), 3, "no read says so");
    let known = placed.h.now;
    // However long ago, a read sent before the bracket was known proves nothing,
    // though the store's clock still stands where the placement was sent.
    orders_read(&mut placed.h, known + 1e9, known - 1.);
    assert_eq!(placed_count(&mut placed.h), 3);
    // Its legs are still listed.
    let stem = placed.stem.clone();
    let rows = bracket_rows(&stem, [OrderStatus::Open; 3]);
    placed.h.engine.store_mut().set_orders(rows[1..].to_vec());
    orders_read(&mut placed.h, known + 2e9, known + 2e9 - 1.);
    assert_eq!(placed_count(&mut placed.h), 3);
    placed.h.engine.store_mut().set_orders(vec![]);
    orders_read(&mut placed.h, known + 3e9, known + 2e9 + 1.);
    assert_eq!(placed_count(&mut placed.h), 0);
}

/// Links restored for orders that closed while no engine ran: this one never saw
/// them listed, and the next complete read after it started proves them closed.
#[test]
fn restored_links_of_orders_closed_before_this_engine_leave_the_record() {
    let mut placed = Placed::new('b');
    let record = placed.h.engine.export_restart_state(SCOPE).unwrap();
    let mut h = Harness::new(None);
    h.engine.store_mut().set_orders(vec![]);
    assert_eq!(h.engine.restore_restart_state(SCOPE, &record), Ok(()));
    // The start's own read may have been sent before the links were known.
    let started = h.now;
    orders_read(&mut h, started + 100., started);
    assert_eq!(placed_count(&mut h), 3);
    orders_read(&mut h, started + 300., started + 200.);
    assert_eq!(placed_count(&mut h), 0);
}

/// A second bracket, as another tab of the same account would write it.
fn other_bracket() -> Harness {
    let other = Placed::new('b');
    let stem = format!("tslk{:0>32}", "b0b");
    let mut source = other.h;
    let record = source.engine.export_restart_state(SCOPE).unwrap();
    let payload = safe_cex_engine::restart_state::open(SCOPE, &record).unwrap();
    let text = String::from_utf8(payload[1..].to_vec())
        .unwrap()
        .replace(&format!("\"{ENTRY}\""), "\"800\"")
        .replace("\"701\"", "\"801\"")
        .replace("\"702\"", "\"802\"")
        .replace(&other.stem, &stem);
    let mut bytes = vec![2];
    bytes.extend_from_slice(text.as_bytes());
    let sealed = safe_cex_engine::restart_state::seal(SCOPE, &bytes).unwrap();
    let mut h = Harness::new(None);
    assert_eq!(h.engine.restore_restart_state(SCOPE, &sealed), Ok(()));
    h
}

/// Two tabs merge per bracket, and then write the same bytes, so neither
/// rewrites the other's record.
#[test]
fn two_tabs_keep_each_others_brackets_and_agree() {
    let mut a = Placed::new('b');
    let mut b = other_bracket();
    let from_a = a.h.engine.export_restart_state(SCOPE).unwrap();
    assert_eq!(b.engine.restore_restart_state(SCOPE, &from_a), Ok(()));
    let merged = b.engine.export_restart_state(SCOPE).unwrap();
    assert_eq!(placed_count(&mut b), 6);
    assert_eq!(a.h.engine.restore_restart_state(SCOPE, &merged), Ok(()));
    assert_eq!(a.h.engine.export_restart_state(SCOPE).unwrap(), merged);
    assert_eq!(b.engine.export_restart_state(SCOPE).unwrap(), merged);
}

/// A tab that never saw a bracket close cannot bring it back when it writes later.
#[test]
fn a_removed_bracket_stays_removed_when_an_old_tab_writes_later() {
    let mut a = Placed::new('b');
    let stem = a.stem.clone();
    let shared = a.h.engine.export_restart_state(SCOPE).unwrap();
    let mut old = other_bracket();
    assert_eq!(old.engine.restore_restart_state(SCOPE, &shared), Ok(()));
    assert_eq!(placed_count(&mut old), 6);
    a.h.engine.store_mut().set_orders(bracket_rows(
        &stem,
        [
            OrderStatus::Closed,
            OrderStatus::Closed,
            OrderStatus::Canceled,
        ],
    ));
    let removed = a.h.engine.export_restart_state(SCOPE).unwrap();
    // The old tab merges what is stored before it writes.
    assert_eq!(old.engine.restore_restart_state(SCOPE, &removed), Ok(()));
    let late = old.engine.export_restart_state(SCOPE).unwrap();
    let kept = restart_links(&late).to_string();
    assert!(kept.contains("801") && !kept.contains("701"), "{kept}");
    // And one that writes without merging is undone by the next to merge.
    assert_eq!(a.h.engine.restore_restart_state(SCOPE, &shared), Ok(()));
    assert_eq!(placed_count(&mut a.h), 0);
}

/// A leg that was still being placed when another tab read the record settles
/// for both once its order ID is known: a stale copy never fences it again.
#[test]
fn a_leg_that_settles_is_not_made_pending_again_by_another_tab() {
    let mut a = Harness::new(None);
    a.place(vec![PlaceOrderOpts {
        stop_loss: Some(90.0),
        ..opts()
    }]);
    a.reply(&format!(r#"{{"code":0,"data":{{"orderId":{ENTRY}}}}}"#));
    let mid = a.engine.export_restart_state(SCOPE).unwrap();
    let pending = |record: &[u8]| restart_links(record)["pending"].as_array().unwrap().len();
    assert_eq!(pending(&mid), 1);
    let mut b = other_bracket();
    assert_eq!(b.engine.restore_restart_state(SCOPE, &mid), Ok(()));
    let from_b = b.engine.export_restart_state(SCOPE).unwrap();
    assert_eq!(pending(&from_b), 1);

    a.reply(r#"{"code":0,"data":{"orderId":701}}"#);
    assert!(a.done[0].is_ok(), "{:?}", a.done);
    assert_eq!(pending(&a.engine.export_restart_state(SCOPE).unwrap()), 0);
    assert_eq!(a.engine.restore_restart_state(SCOPE, &from_b), Ok(()));
    let settled = a.engine.export_restart_state(SCOPE).unwrap();
    assert_eq!(pending(&settled), 0);
    assert_eq!(b.engine.restore_restart_state(SCOPE, &settled), Ok(()));
    assert_eq!(b.engine.export_restart_state(SCOPE).unwrap(), settled);
}

/// The record one tab kept for itself, from before tabs shared one.
#[test]
fn a_tabs_own_earlier_record_is_taken_in() {
    let mut placed = Placed::new('b');
    let links = restart_links(&placed.h.engine.export_restart_state(SCOPE).unwrap());
    let mut payload = vec![1];
    payload.extend(serde_json::to_vec(&links).unwrap());
    let earlier = safe_cex_engine::restart_state::seal(SCOPE, &payload).unwrap();
    let mut h = restarted(&placed.stem);
    assert_eq!(h.engine.restore_restart_state(SCOPE, &earlier), Ok(()));
    assert_eq!(h.engine.restart_link_count(), Some(2));
    assert_eq!(h.engine.restart_links_dropped(), Some(0));
    assert_eq!(placed_count(&mut h), 3);
}

/// A restored link is still only a pointer: a leg BingX reports cancelled since
/// (moved in the BingX app, say) is named, never deleted by its old ID.
#[test]
fn a_stale_restored_leg_is_never_deleted() {
    let mut placed = Placed::new('b');
    let record = placed.h.engine.export_restart_state(SCOPE).unwrap();
    let stem = placed.stem.clone();
    let mut h = restarted(&stem);
    assert_eq!(h.engine.restore_restart_state(SCOPE, &record), Ok(()));
    cancel_restarted_entry(&mut h, &stem);
    while let Some(request) = h.requests.first() {
        assert_ne!(
            request.method,
            safe_cex_engine::Method::Delete,
            "{}",
            request.url
        );
        if request.url.contains("/trade/openOrders") {
            h.reply(&open_orders(&[open_row(799, "TRIGGER_MARKET", "SELL")]));
        } else {
            let id = if request.url.contains("orderId=701") {
                701
            } else {
                702
            };
            let mark = if id == 701 { 's' } else { 't' };
            h.reply(&order_reply(&leg_row(mark, id, "SELL", "CANCELLED")));
        }
    }
    assert!(failure(&h).contains("may still be open"), "{}", failure(&h));
}

/// A session that lost pending-placement evidence exports no links, so a
/// restarted engine cannot delete by an exact ID that evidence would fence.
#[test]
fn a_session_that_lost_pending_evidence_keeps_no_restart_links() {
    let mut placed = Placed::new('b');
    let record = placed.h.engine.export_restart_state(SCOPE).unwrap();
    let mut links = restart_links(&record);
    links["pending_incomplete"] = true.into();
    let mut payload = vec![1];
    payload.extend(serde_json::to_vec(&links).unwrap());
    let forged = safe_cex_engine::restart_state::seal(SCOPE, &payload).unwrap();
    let stem = placed.stem.clone();
    let mut h = restarted(&stem);
    assert_eq!(
        h.engine.restore_restart_state(SCOPE, &forged),
        Err(Refusal::LostEvidence)
    );
    cancel_restarted_entry(&mut h, &stem);
    assert_open_orders_read(&h);

    // The same holds for a live session: importing overflowed state fences it,
    // and it writes nothing over what the account's other engines keep.
    import_link_change(&mut placed.h, |links| {
        links["pending_incomplete"] = true.into()
    });
    assert_eq!(placed.h.engine.export_restart_state(SCOPE), None);
}

/// An entry this engine has not yet seen open (its row not in the store yet) is
/// not proven closed by its absence, so its links stay.
#[test]
fn an_entry_never_seen_open_keeps_its_restart_links() {
    let mut placed = Placed::new('b');
    placed.h.engine.store_mut().set_orders(vec![]);
    let links = restart_links(&placed.h.engine.export_restart_state(SCOPE).unwrap());
    assert_eq!(links["placed"].as_array().unwrap().len(), 3, "{links}");
}

/// A leg placement the old engine never saw confirmed stays pending after the
/// restart: its entry's cancel names it, never settling it quietly.
#[test]
fn a_pending_leg_survives_a_restart_and_is_named() {
    let mut source = Harness::new(None);
    source.place(vec![PlaceOrderOpts {
        stop_loss: Some(90.0),
        take_profit: Some(110.0),
        ..opts()
    }]);
    let client = serde_json::from_str::<serde_json::Value>(source.body()).unwrap()["clientOrderId"]
        .as_str()
        .unwrap()
        .to_owned();
    source.reply(&format!(r#"{{"code":0,"data":{{"orderId":{ENTRY}}}}}"#));
    source.failed();
    let record = source.engine.export_restart_state(SCOPE).unwrap();
    let links = restart_links(&record);
    assert_eq!(links["pending"].as_array().unwrap().len(), 1, "{links}");
    let stem = &client[..36];
    // Control: a fresh engine without the record settles it on an empty probe.
    let mut control = restarted(stem);
    cancel_restarted_entry(&mut control, stem);
    assert_open_orders_read(&control);
    control.reply(&open_orders(&[]));
    assert!(control.done[0].is_ok(), "{:?}", control.done);

    let mut h = restarted(stem);
    assert_eq!(h.engine.restore_restart_state(SCOPE, &record), Ok(()));
    cancel_restarted_entry(&mut h, stem);
    // The unsent take-profit has no ID, so the symbol is read; the pending
    // stop-loss still keeps the warning when that read finds nothing.
    assert_open_orders_read(&h);
    h.reply(&open_orders(&[]));
    assert!(h.requests.is_empty(), "{:?}", h.requests);
    assert!(failure(&h).contains("may still be open"), "{}", failure(&h));
}

/// TEALSTREET-NEXT-F5X recurrence (2026-12-16): a ladder placed by a build before
/// restart links existed has no record anywhere, so a fresh engine knows the entry's
/// link from its client ID but none of its legs' order IDs. Twenty open conditional
/// orders on the symbol are named as candidates (twelve, then a count); none is read
/// by a guessed ID or cancelled, and the entry's own confirmed cancel is kept.
#[test]
fn a_bracket_with_no_restart_record_names_its_candidates_and_cancels_none() {
    let mut h = restarted(STEM);
    cancel_restarted_entry(&mut h, STEM);
    assert_open_orders_read(&h);
    let rows: Vec<String> = (0..20)
        .map(|n| open_row(2130063519084920833 + n, "TRIGGER_MARKET", "SELL"))
        .collect();
    h.reply(&open_orders(&rows));
    assert!(h.requests.is_empty(), "{:?}", h.requests);
    assert!(
        h.sent.iter().all(
            |(method, url, _)| *method != safe_cex_engine::Method::Delete
                || url.contains(&format!("orderId={ENTRY}"))
        ),
        "only the entry itself is cancelled: {:?}",
        h.sent
    );
    let warning = failure(&h);
    assert!(
        warning.contains(&format!("Entry {ENTRY} was cancelled")),
        "{warning}"
    );
    assert!(warning.contains("may still be open"), "{warning}");
    assert!(
        warning.contains("their order IDs aren’t known here"),
        "{warning}"
    );
    assert!(
        warning.contains("2130063519084920833 (TRIGGER_MARKET SELL)")
            && warning.contains("and 8 more"),
        "{warning}"
    );
}
