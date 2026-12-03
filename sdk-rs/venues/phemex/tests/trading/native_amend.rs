//! A plain resting limit's price move is one native `PUT /g-orders/replace`, so a
//! refused edit never cancels it first (TEAL-29). Bodies follow the live
//! DOGEUSDT capture of 2026-12-01.
use super::*;

fn plain(e: &mut Engine<PhemexPerpetuals>) {
    let mut old = order("old");
    old.time_in_force = Some(TimeInForce::GoodTillCancel);
    e.store_mut().upsert_order(old);
}

fn amend(e: &mut Engine<PhemexPerpetuals>, price: Option<f64>, amount: Option<f64>) -> Vec<Action> {
    command(
        e,
        Command::AmendOrder {
            command: 1,
            id: "old".into(),
            price,
            amount,
        },
    )
}

/// The live accepted answer: the same orderID, PendingReplace.
fn replaced(price: &str, qty: &str) -> Value {
    json!({"code":0,"msg":"","data":{"bizError":0,"orderID":"old","clOrdID":"old","symbol":"BTCUSDT","side":"Buy","orderType":"Limit","priceRp":price,"orderQtyRq":qty,"timeInForce":"GoodTillCancel","cumQtyRq":"0","leavesQtyRq":qty,"execStatus":"PendingReplace","ordStatus":"New"}})
}

#[test]
fn a_plain_limit_price_move_is_one_native_replace() {
    let mut e = engine();
    plain(&mut e);
    let a = amend(&mut e, Some(67900.), None);
    let w = writes(&a);
    assert_eq!(w.len(), 1, "one write, no cancel");
    assert_eq!(w[0].method, Method::Put);
    assert!(w[0].url.contains("/g-orders/replace?"), "{}", w[0].url);
    assert_eq!(p(&w[0], "orderID").as_deref(), Some("old"));
    assert_eq!(p(&w[0], "symbol").as_deref(), Some("BTCUSDT"));
    assert_eq!(p(&w[0], "posSide").as_deref(), Some("Merged"));
    assert_eq!(p(&w[0], "priceRp").as_deref(), Some("67900"));
    assert_eq!(p(&w[0], "orderQtyRq"), None, "a price move keeps the size");
    let a = respond(&mut e, &w[0], replaced("67900", "0.1"));
    assert!(writes(&a).is_empty());
    assert!(done(&a).is_ok(), "{:?}", done(&a));
    assert_eq!(e.store().order("old").unwrap().status, OrderStatus::Open);
}

/// Live: 11001 TE_NO_ENOUGH_AVAILABLE_BALANCE with data null, and the order kept resting.
#[test]
fn a_refused_replace_leaves_the_order_and_is_rejected() {
    let mut e = engine();
    plain(&mut e);
    let a = amend(&mut e, Some(67900.), None);
    let w = writes(&a);
    assert!(w[0].url.contains("/g-orders/replace?"), "{}", w[0].url);
    let a = respond(
        &mut e,
        &w[0],
        json!({"code":11001,"msg":"TE_NO_ENOUGH_AVAILABLE_BALANCE","data":null}),
    );
    assert!(writes(&a).is_empty(), "nothing follows a refusal");
    let error = failure(&a);
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Rejected));
    assert!(
        error
            .message
            .contains("BTCUSDT limit order was not changed")
            && error.message.contains("TE_NO_ENOUGH_AVAILABLE_BALANCE"),
        "{}",
        error.message
    );
    assert_eq!(e.store().order("old").unwrap().status, OrderStatus::Open);
}

#[test]
fn an_answer_naming_another_order_is_unknown_and_never_resent() {
    let mut e = engine();
    plain(&mut e);
    let a = amend(&mut e, Some(67900.), None);
    let w = writes(&a);
    let mut other = replaced("67900", "0.1");
    other["data"]["orderID"] = json!("someone-else");
    let a = respond(&mut e, &w[0], other);
    assert!(writes(&a).is_empty());
    assert_eq!(failure(&a).outcome, Some(safe_cex_engine::Outcome::Unknown));
}

#[test]
fn a_hedged_close_replaces_on_its_position_side() {
    let (mut e, socket) = authenticated("Hedged");
    ws_orders(
        &mut e,
        socket,
        vec![json!({
            "orderID":"old","symbol":"BTCUSDT","side":"Sell","posSide":"Long","ordType":"Limit",
            "ordStatus":"New","orderQty":"0.1","cumQty":"0","leavesQty":"0.1","priceRp":"69000",
            "timeInForce":"GoodTillCancel","transactTimeNs":1_900_000_000_u64,"reduceOnly":false
        })],
    );
    let a = amend(&mut e, Some(70000.), None);
    let w = writes(&a);
    assert_eq!(w.len(), 1);
    assert!(w[0].url.contains("/g-orders/replace?"), "{}", w[0].url);
    assert_eq!(p(&w[0], "posSide").as_deref(), Some("Long"));
}

#[test]
fn a_partly_filled_limit_moves_its_price_in_place() {
    let mut e = engine();
    let mut old = order("old");
    old.filled = 0.04;
    old.remaining = 0.06;
    e.store_mut().upsert_order(old);
    let a = amend(&mut e, Some(67900.), None);
    let w = writes(&a);
    assert_eq!(w.len(), 1);
    assert!(w[0].url.contains("/g-orders/replace?"), "{}", w[0].url);
    assert_eq!(p(&w[0], "orderQtyRq"), None);
}

/// Phemex does not say whether `orderQtyRq` counts fills, and a row's fill can
/// lag, so any resize keeps the cancel and re-place rather than guess.
#[test]
fn an_unfilled_resize_keeps_the_replacement_path() {
    let mut e = engine();
    plain(&mut e);
    let a = amend(&mut e, Some(67900.), Some(0.2));
    let w = writes(&a);
    assert!(!w[0].url.contains("/g-orders/replace"), "{}", w[0].url);
}

/// The caller restating the current total is a price move, filled or not.
#[test]
fn a_price_move_restating_the_total_is_replaced_in_place() {
    for filled in [0., 0.04] {
        let mut e = engine();
        let mut old = order("old");
        old.filled = filled;
        old.remaining = 0.1 - filled;
        e.store_mut().upsert_order(old);
        let a = amend(&mut e, Some(67900.), Some(0.1));
        let w = writes(&a);
        assert_eq!(w.len(), 1, "{filled}");
        assert!(w[0].url.contains("/g-orders/replace?"), "{}", w[0].url);
        assert_eq!(p(&w[0], "orderQtyRq"), None, "{filled}");
    }
}

#[test]
fn a_partly_filled_resize_keeps_the_replacement_path_too() {
    let mut e = engine();
    let mut old = order("old");
    old.filled = 0.04;
    old.remaining = 0.06;
    e.store_mut().upsert_order(old);
    let a = amend(&mut e, Some(67900.), Some(0.2));
    let w = writes(&a);
    assert!(!w[0].url.contains("/g-orders/replace"), "{}", w[0].url);
}

/// A resize alone also keeps the replacement.
#[test]
fn a_partly_filled_resize_keeps_the_replacement_path() {
    let mut e = engine();
    let mut old = order("old");
    old.filled = 0.04;
    old.remaining = 0.06;
    e.store_mut().upsert_order(old);
    let a = amend(&mut e, None, Some(0.2));
    let w = writes(&a);
    assert!(!w[0].url.contains("/g-orders/replace"), "{}", w[0].url);
}

/// Only a full acknowledgement proves the edit: a same-id answer missing
/// bizError, ordStatus, execStatus or the new priceRp, or one that contradicts
/// itself or still shows the old price, stays Unknown.
#[test]
fn an_incomplete_or_contradictory_replace_answer_is_unknown() {
    let full = replaced("67900", "0.1");
    let mut cases = Vec::new();
    for field in ["bizError", "ordStatus", "execStatus", "priceRp"] {
        let mut body = full.clone();
        body["data"].as_object_mut().unwrap().remove(field);
        cases.push(body);
    }
    for (field, value) in [
        ("bizError", json!(11001)),
        ("code", json!(11001)),
        ("ordStatus", json!("Rejected")),
        ("ordStatus", json!("Canceled")),
        ("execStatus", json!("Rejected")),
        ("execStatus", json!("Canceled")),
        ("priceRp", json!("69000")),
        ("symbol", json!("ETHUSDT")),
    ] {
        let mut body = full.clone();
        body["data"][field] = value;
        cases.push(body);
    }
    for body in cases {
        let mut e = engine();
        plain(&mut e);
        let a = amend(&mut e, Some(67900.), None);
        let w = writes(&a);
        let a = respond(&mut e, &w[0], body.clone());
        assert!(writes(&a).is_empty(), "{body}");
        assert_eq!(
            failure(&a).outcome,
            Some(safe_cex_engine::Outcome::Unknown),
            "{body}"
        );
    }
}

/// An unknown replace may have moved the order: once its signature has expired,
/// its symbol's open orders are read.
#[test]
fn an_unknown_replace_rereads_its_open_orders() {
    let mut e = rejection_engine(vec![]);
    plain(&mut e);
    let a = amend(&mut e, Some(67900.), None);
    let w = writes(&a);
    assert!(w[0].url.contains("/g-orders/replace?"), "{}", w[0].url);
    let mut other = replaced("67900", "0.1");
    other["data"]["orderID"] = json!("someone-else");
    let mut seen = respond(&mut e, &w[0], other);
    assert_eq!(
        failure(&seen).outcome,
        Some(safe_cex_engine::Outcome::Unknown)
    );
    for _ in 0..4 {
        let Some((timer, at)) = latest_timer(&seen) else {
            break;
        };
        e.handle(at, Event::TimerFired { timer });
        seen = e.drain_actions().collect();
        if !open_order_reads(&seen).is_empty() {
            break;
        }
    }
    let reads = open_order_reads(&seen);
    assert!(
        reads.iter().any(|r| r.url.contains("symbol=BTCUSDT")),
        "{seen:?}"
    );
}

/// Review on #3954: a REST read keeps a stored row as it is, so the proven replace
/// ack itself must move the stored price, not a later socket frame.
#[test]
fn an_accepted_replace_moves_the_stored_price() {
    let mut e = engine();
    plain(&mut e);
    let old = e.store().order("old").unwrap().price;
    assert_ne!(old, 67900.);
    let a = amend(&mut e, Some(67900.), None);
    let w = writes(&a);
    let a = respond(&mut e, &w[0], replaced("67900", "0.1"));
    assert!(done(&a).is_ok(), "{:?}", done(&a));
    let stored = e.store().order("old").unwrap();
    assert_eq!(stored.price, 67900.);
    assert_eq!(stored.status, OrderStatus::Open);
}

/// Review on #3954 at 0ec65ff4: PendingReplace is accepted, not applied, so an order
/// a fill closed before the answer keeps the price it filled at.
#[test]
fn an_accepted_replace_leaves_a_closed_order_at_its_fill_price() {
    let mut e = engine();
    plain(&mut e);
    let old = e.store().order("old").unwrap().price;
    let a = amend(&mut e, Some(67900.), None);
    let w = writes(&a);
    e.store_mut().update_order("old", |order| {
        order.status = OrderStatus::Closed;
        order.filled = order.amount;
        order.remaining = 0.0;
    });
    respond(&mut e, &w[0], replaced("67900", "0.1"));
    let stored = e.store().order("old").unwrap();
    assert_eq!(stored.status, OrderStatus::Closed);
    assert_eq!(stored.price, old);
}

/// TEAL-212: an accepted replace keeps the order's id, and the command reports it.
/// The hosted DELEGATED receipt settles an ID-less ordinary amend as Unknown.
#[test]
fn an_accepted_replace_reports_the_order_it_kept() {
    let mut e = engine();
    plain(&mut e);
    let a = amend(&mut e, Some(67900.), None);
    let w = writes(&a);
    let a = respond(&mut e, &w[0], replaced("67900", "0.1"));
    assert_eq!(done(&a).as_deref(), Ok(r#"["old"]"#));
}

/// The live private frame of one replace (BTCUSDT, 2026-12-02): the replaced
/// version as `ReplaceToCanceled`/Canceled, then the same orderID `ReAdded`/New,
/// both with the same timestamps.
fn replace_rows(old_price: &str, new_price: &str) -> [Value; 2] {
    let row = |status: &str, exec: &str, price: &str, leaves: &str| {
        json!({
            "orderID":"old","clOrdID":"old","symbol":"BTCUSDT","side":"Buy","posSide":"Merged",
            "ordType":"Limit","ordStatus":status,"execStatus":exec,"action":"Replace",
            "tradeType":"Replace","execID":"00000000-0000-0000-0000-000000000000",
            "execQty":"0.1","execPriceRp":old_price,"orderQty":"0.1","cumQty":"0",
            "leavesQty":leaves,"priceRp":price,"timeInForce":"GoodTillCancel",
            "actionTimeNs":1_950_000_000_u64,"transactTimeNs":1_950_000_100_u64
        })
    };
    [
        row("Canceled", "ReplaceToCanceled", old_price, "0"),
        row("New", "ReAdded", new_price, "0.1"),
    ]
}

fn resting(e: &mut Engine<PhemexPerpetuals>, socket: SocketId) {
    ws_orders(
        e,
        socket,
        vec![json!({
            "orderID":"old","clOrdID":"old","symbol":"BTCUSDT","side":"Buy","posSide":"Merged",
            "ordType":"Limit","ordStatus":"New","execStatus":"New","orderQty":"0.1","cumQty":"0",
            "leavesQty":"0.1","priceRp":"69000","timeInForce":"GoodTillCancel",
            "transactTimeNs":1_900_000_000_u64
        })],
    );
}

fn assert_open_at(e: &Engine<PhemexPerpetuals>, price: f64) {
    let stored = e
        .store()
        .order("old")
        .expect("the replaced order stays in the store");
    assert_eq!(stored.status, OrderStatus::Open);
    assert_eq!(stored.price, price);
}

/// TEAL-212: the `ReplaceToCanceled` row is not the order ending. Taken as terminal,
/// it hid a live order and fenced out every later row for it until a re-init.
#[test]
fn a_replace_frame_keeps_the_order_open_at_its_new_price() {
    let (mut e, socket) = authenticated("Merged");
    resting(&mut e, socket);
    let a = amend(&mut e, Some(67900.), None);
    let w = writes(&a);
    let a = respond(&mut e, &w[0], replaced("67900", "0.1"));
    assert_eq!(done(&a).as_deref(), Ok(r#"["old"]"#));
    ws_orders(&mut e, socket, replace_rows("69000", "67900").to_vec());
    assert_open_at(&e, 67900.);
}

/// The two rows may arrive in separate frames: the first alone leaves the order open.
#[test]
fn a_replace_split_across_frames_never_hides_the_order() {
    let (mut e, socket) = authenticated("Merged");
    resting(&mut e, socket);
    let [replaced_out, readded] = replace_rows("69000", "67900");
    ws_orders(&mut e, socket, vec![replaced_out]);
    assert_open_at(&e, 69000.);
    ws_orders(&mut e, socket, vec![readded]);
    assert_open_at(&e, 67900.);
}

/// After a replace, a private snapshot still listing the order keeps it.
#[test]
fn a_snapshot_after_a_replace_keeps_the_order() {
    let (mut e, socket) = authenticated("Merged");
    resting(&mut e, socket);
    let [replaced_out, readded] = replace_rows("69000", "67900");
    ws_orders(&mut e, socket, vec![replaced_out, readded.clone()]);
    let text = json!({"type":"snapshot","orders_p":[readded]}).to_string();
    e.handle(
        1003.,
        Event::WsMessage {
            socket,
            text: &text,
        },
    );
    e.drain_actions().for_each(drop);
    assert_open_at(&e, 67900.);
}
