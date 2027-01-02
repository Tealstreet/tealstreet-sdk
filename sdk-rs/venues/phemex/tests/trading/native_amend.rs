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
fn every_clear_refusal_of_an_edit_says_the_order_was_not_changed() {
    let unproven = UNPROVEN.map(|code| (code, false));
    for (code, refused) in (REFUSED.into_iter().flatten())
        .map(|code| (code, true))
        .chain(unproven)
    {
        let mut e = engine();
        plain(&mut e);
        let a = amend(&mut e, Some(67900.), None);
        let sent = writes(&a)[0].clone();
        let a = respond(&mut e, &sent, json!({"code":code,"msg":"x","data":null}));
        assert!(writes(&a).is_empty(), "{code}: nothing follows");
        let error = failure(&a);
        let outcome = if refused {
            safe_cex_engine::Outcome::Rejected
        } else {
            safe_cex_engine::Outcome::Unknown
        };
        assert_eq!(error.outcome, Some(outcome), "{code}");
        assert_eq!(
            error.message.contains("limit order was not changed"),
            refused,
            "{code}: {}",
            error.message
        );
        if refused {
            assert_eq!(e.store().order("old").unwrap().status, OrderStatus::Open);
        }
    }
}

#[test]
fn an_edit_refused_by_a_full_market_says_so() {
    let mut e = engine();
    plain(&mut e);
    let a = amend(&mut e, Some(67900.), None);
    let a = respond(
        &mut e,
        &writes(&a)[0],
        json!({"code":11150,"msg":"TE_OI_LIMIT_REDUCE_ONLY","data":null}),
    );
    let error = failure(&a);
    assert_eq!(
        error.message,
        "Your BTCUSDT limit order was not changed: Phemex says this market is full right now \
         and only takes orders that reduce a position (11150)"
    );
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Rejected));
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

/// The amended order as `/g-orders/activeList` lists it.
fn listed(price: &str) -> String {
    rows(vec![json!({
        "orderID":"old","clOrdID":"old","symbol":"BTCUSDT","side":"Buy","posSide":"Merged",
        "orderType":"Limit","ordStatus":"New","orderQtyRq":"0.1","cumQtyRq":"0",
        "leavesQtyRq":"0.1","priceRp":price,"timeInForce":"GoodTillCancel",
        "transactTimeNs":1_950_000_100_u64
    })])
}

/// The census and confirming census an ack answered at `acked` schedules.
fn census_timers(
    actions: &[Action],
    acked: f64,
) -> (safe_cex_engine::TimerId, safe_cex_engine::TimerId) {
    let timer = |due: f64| {
        actions
            .iter()
            .find_map(|a| match a {
                Action::SetTimer { timer, at_ms } if *at_ms == due => Some(*timer),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no census timer at {due}: {actions:?}"))
    };
    (timer(acked + 250.), timer(acked + 2_000.))
}

/// The live ack is `PendingReplace`: accepted, not applied. Taken as proof, an edit
/// the venue then refused would show a price it never had (TEAL-226).
#[test]
fn an_accepted_replace_moves_no_row_until_its_census() {
    let mut e = engine();
    plain(&mut e);
    let a = amend(&mut e, Some(67900.), None);
    let w = writes(&a);
    let a = respond(&mut e, &w[0], replaced("67900", "0.1"));
    assert_eq!(done(&a).as_deref(), Ok(r#"["old"]"#));
    assert_eq!(e.store().order("old").unwrap().price, 69000.);
    assert!(
        open_order_reads(&a).is_empty(),
        "the census waits out replica lag"
    );
    let (census, _) = census_timers(&a, 1001.);
    let read = open_order_reads(&at(&mut e, 1251., Event::TimerFired { timer: census }));
    assert_eq!(read.len(), 1);
    assert_eq!(p(&read[0], "symbol").as_deref(), Some("BTCUSDT"));
    reply(&mut e, 1300., &read[0], 200, &listed("67900"));
    let stored = e.store().order("old").unwrap();
    assert_eq!(stored.price, 67900.);
    assert_eq!(stored.status, OrderStatus::Open);
}

/// A replica that lagged past the first census still shows the old price; the
/// confirming census at 2 s moves the row.
#[test]
fn the_confirming_census_moves_a_row_the_first_found_unchanged() {
    let mut e = engine();
    plain(&mut e);
    let w = writes(&amend(&mut e, Some(67900.), None));
    let a = respond(&mut e, &w[0], replaced("67900", "0.1"));
    let (census, confirm) = census_timers(&a, 1001.);
    let read = open_order_reads(&at(&mut e, 1251., Event::TimerFired { timer: census }));
    reply(&mut e, 1300., &read[0], 200, &listed("69000"));
    assert_eq!(e.store().order("old").unwrap().price, 69000.);
    // The lagging row left the amend owed, so its re-read's backoff may hold this one.
    let seen = at(&mut e, 3001., Event::TimerFired { timer: confirm });
    let (read, _) = next_read(&mut e, seen);
    assert_eq!(read.len(), 1);
    reply(&mut e, 4000., &read[0], 200, &listed("67900"));
    assert_eq!(e.store().order("old").unwrap().price, 67900.);
}

/// TEAL-212: the census only moves a listed row. An amended order it does not list
/// stays in view; frames and the resting-order checks decide whether it is gone.
#[test]
fn a_census_that_misses_the_amended_order_never_hides_it() {
    let mut e = engine();
    plain(&mut e);
    let w = writes(&amend(&mut e, Some(67900.), None));
    let a = respond(&mut e, &w[0], replaced("67900", "0.1"));
    let (census, _) = census_timers(&a, 1001.);
    let read = open_order_reads(&at(&mut e, 1251., Event::TimerFired { timer: census }));
    reply(
        &mut e,
        1300.,
        &read[0],
        200,
        r#"{"code":10002,"msg":"OM_ORDER_NOT_FOUND","data":null}"#,
    );
    let stored = e
        .store()
        .order("old")
        .expect("the amended order stays in view");
    assert_eq!(stored.status, OrderStatus::Open);
    assert_eq!(stored.price, 69000.);
}

/// A frame that lands after the census went out is newer than its rows: the stale
/// listed price never overwrites it.
#[test]
fn a_frame_after_the_census_went_out_outranks_it() {
    let (mut e, socket) = authenticated("Merged");
    resting(&mut e, socket);
    let w = writes(&amend(&mut e, Some(67900.), None));
    let a = respond(&mut e, &w[0], replaced("67900", "0.1"));
    assert_open_at(&e, 69000.);
    let (census, _) = census_timers(&a, 1001.);
    let read = open_order_reads(&at(&mut e, 1251., Event::TimerFired { timer: census }));
    let text = json!({
        "type":"incremental","timestamp":2_000_000_000_u64,
        "orders_p":replace_rows("69000", "67900")
    })
    .to_string();
    at(
        &mut e,
        1260.,
        Event::WsMessage {
            socket,
            text: &text,
        },
    );
    assert_open_at(&e, 67900.);
    reply(&mut e, 1300., &read[0], 200, &listed("69000"));
    assert_open_at(&e, 67900.);
}

/// A burst of acks on one symbol shares one census and one confirming census.
#[test]
fn a_burst_of_replaces_shares_its_censuses() {
    let mut e = engine();
    plain(&mut e);
    let w = writes(&amend(&mut e, Some(67900.), None));
    let first = respond(&mut e, &w[0], replaced("67900", "0.1"));
    let (census, confirm) = census_timers(&first, 1001.);
    let a = at(
        &mut e,
        1100.,
        Event::Command(Command::AmendOrder {
            command: 2,
            id: "old".into(),
            price: Some(67800.),
            amount: None,
        }),
    );
    let a = reply(
        &mut e,
        1150.,
        &writes(&a)[0],
        200,
        &replaced("67800", "0.1").to_string(),
    );
    assert_eq!(done(&a).as_deref(), Ok(r#"["old"]"#));
    for timer in [census, confirm] {
        assert!(
            a.iter()
                .any(|action| matches!(action, Action::ClearTimer { timer: t } if *t == timer)),
            "the later ack pushes the burst's censuses out: {a:?}"
        );
    }
    let (census, _) = census_timers(&a, 1150.);
    let read = open_order_reads(&at(&mut e, 1400., Event::TimerFired { timer: census }));
    assert_eq!(read.len(), 1);
    reply(&mut e, 1450., &read[0], 200, &listed("67800"));
    assert_eq!(e.store().order("old").unwrap().price, 67800.);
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

/// Review on #4042 at f1b98ee4: a whole private snapshot that lands while the census
/// is out is newer than its rows, so the stale listed price never overwrites it.
#[test]
fn a_snapshot_after_the_census_went_out_outranks_it() {
    let mut e = engine();
    plain(&mut e);
    let w = writes(&amend(&mut e, Some(67900.), None));
    let a = respond(&mut e, &w[0], replaced("67900", "0.1"));
    let (census, _) = census_timers(&a, 1001.);
    let read = open_order_reads(&at(&mut e, 1251., Event::TimerFired { timer: census }));
    let mut amended = e.store().order("old").unwrap().clone();
    amended.price = 67900.;
    e.store_mut().set_orders(vec![amended]);
    let mut seen = reply(&mut e, 1300., &read[0], 200, &listed("69000"));
    assert_eq!(e.store().order("old").unwrap().price, 67900.);
    // The outrun census settled nothing, so the order is asked again.
    for _ in 0..4 {
        if !open_order_reads(&seen).is_empty() {
            break;
        }
        let Some((timer, at_ms)) = latest_timer(&seen) else {
            break;
        };
        e.handle(at_ms, Event::TimerFired { timer });
        seen = e.drain_actions().collect();
    }
    let again = open_order_reads(&seen);
    assert_eq!(again.len(), 1, "{seen:?}");
    reply(&mut e, 1500., &again[0], 200, &listed("67900"));
    assert_eq!(e.store().order("old").unwrap().price, 67900.);
}

/// Review on #4042 at f1b98ee4: the confirming census that comes due while the first
/// read is out still owes the amended order, so the read after it can correct it.
#[test]
fn a_confirming_census_due_during_the_first_read_still_moves_the_row() {
    let mut e = engine();
    plain(&mut e);
    let w = writes(&amend(&mut e, Some(67900.), None));
    let a = respond(&mut e, &w[0], replaced("67900", "0.1"));
    let (census, confirm) = census_timers(&a, 1001.);
    let first = open_order_reads(&at(&mut e, 1251., Event::TimerFired { timer: census }));
    assert!(
        open_order_reads(&at(&mut e, 3001., Event::TimerFired { timer: confirm })).is_empty(),
        "one read at a time"
    );
    let a = reply(&mut e, 3050., &first[0], 200, &listed("69000"));
    assert_eq!(e.store().order("old").unwrap().price, 69000.);
    let mut seen = a;
    for _ in 0..4 {
        if !open_order_reads(&seen).is_empty() {
            break;
        }
        let Some((timer, at_ms)) = latest_timer(&seen) else {
            break;
        };
        e.handle(at_ms, Event::TimerFired { timer });
        seen = e.drain_actions().collect();
    }
    let follow = open_order_reads(&seen);
    assert_eq!(follow.len(), 1, "{seen:?}");
    reply(&mut e, 3200., &follow[0], 200, &listed("67900"));
    assert_eq!(e.store().order("old").unwrap().price, 67900.);
}

/// Drives the symbol's reconcile timers until an open-order read goes out.
fn next_read(
    e: &mut Engine<PhemexPerpetuals>,
    mut seen: Vec<Action>,
) -> (Vec<HttpRequest>, Vec<Action>) {
    for _ in 0..6 {
        let reads = open_order_reads(&seen);
        if !reads.is_empty() {
            return (reads, seen);
        }
        let Some((timer, at_ms)) = latest_timer(&seen) else {
            break;
        };
        e.handle(at_ms, Event::TimerFired { timer });
        seen = e.drain_actions().collect();
    }
    (open_order_reads(&seen), seen)
}

/// Review on #4042 at be52daf6: a read with another symbol's rows can't prove the
/// amended order's price, so it stays owed and a later read corrects it.
#[test]
fn a_census_with_foreign_rows_still_owes_the_amended_order() {
    let mut e = engine();
    plain(&mut e);
    let w = writes(&amend(&mut e, Some(67900.), None));
    let a = respond(&mut e, &w[0], replaced("67900", "0.1"));
    let (census, confirm) = census_timers(&a, 1001.);
    let read = open_order_reads(&at(&mut e, 1251., Event::TimerFired { timer: census }));
    reply(&mut e, 1300., &read[0], 200, &listed("69000"));
    let seen = at(&mut e, 3001., Event::TimerFired { timer: confirm });
    let (read, _) = next_read(&mut e, seen);
    let foreign = rows(vec![json!({
        "orderID":"eth","clOrdID":"eth","symbol":"ETHUSDT","side":"Buy","posSide":"Merged",
        "orderType":"Limit","ordStatus":"New","orderQtyRq":"1","cumQtyRq":"0",
        "leavesQtyRq":"1","priceRp":"3000","timeInForce":"GoodTillCancel",
        "transactTimeNs":1_950_000_100_u64
    })]);
    let a = reply(&mut e, 4000., &read[0], 200, &foreign);
    assert_eq!(e.store().order("old").unwrap().price, 69000.);
    let (again, _) = next_read(&mut e, a);
    assert_eq!(again.len(), 1, "the amended order is still owed a read");
    reply(&mut e, 9000., &again[0], 200, &listed("67900"));
    assert_eq!(e.store().order("old").unwrap().price, 67900.);
}

/// Review on #4042 at be52daf6: a symbol whose open orders can't be read never
/// runs a census, so the amended order is reported unconfirmed instead of waiting.
#[test]
fn an_amend_on_an_unreadable_symbol_is_reported_unconfirmed() {
    let mut e = engine();
    plain(&mut e);
    let w = writes(&amend(&mut e, Some(67900.), None));
    let a = respond(&mut e, &w[0], replaced("67900", "0.1"));
    let (census, _) = census_timers(&a, 1001.);
    let mut seen = at(&mut e, 1251., Event::TimerFired { timer: census });
    let mut reported = false;
    for round in 0..6 {
        let (reads, _) = next_read(&mut e, seen);
        let Some(read) = reads.first() else { break };
        seen = reply(
            &mut e,
            1300. + f64::from(round) * 10_000.,
            read,
            200,
            r#"{"code":0,"msg":"","data":{"rows":[{"orderID":7}]}}"#,
        );
        reported |= seen.iter().any(|a| matches!(a, Action::Notice(Notice::Event(event)) if event.message.contains("order old was amended")));
        if reported {
            break;
        }
    }
    assert!(
        reported,
        "the owed census is surfaced once the symbol is abandoned"
    );
    assert_eq!(e.store().order("old").unwrap().status, OrderStatus::Open);
}

/// Twenty other BTCUSDT rows: a list at the 20-row cut that never names `old`.
fn cut_list() -> String {
    rows(
        (0..20)
            .map(|n| {
                json!({
                    "orderID":format!("o{n}"),"clOrdID":format!("o{n}"),"symbol":"BTCUSDT",
                    "side":"Buy","posSide":"Merged","orderType":"Limit","ordStatus":"New",
                    "orderQtyRq":"0.1","cumQtyRq":"0","leavesQtyRq":"0.1","priceRp":"60000",
                    "timeInForce":"GoodTillCancel","transactTimeNs":1_950_000_100_u64
                })
            })
            .collect(),
    )
}

/// Fires timers in order until `until`, answering each open-order read with `body`.
/// Returns when each read went out, and every action seen.
fn drive(
    e: &mut Engine<PhemexPerpetuals>,
    seen: Vec<Action>,
    now: f64,
    body: &str,
    until: f64,
) -> (Vec<f64>, Vec<Action>) {
    drive_answering(e, seen, now, until, |e, now, read| {
        reply(e, now, read, 200, body)
    })
}

/// `drive`, with each open-order read answered by `answer`.
fn drive_answering(
    e: &mut Engine<PhemexPerpetuals>,
    seen: Vec<Action>,
    mut now: f64,
    until: f64,
    mut answer: impl FnMut(&mut Engine<PhemexPerpetuals>, f64, &HttpRequest) -> Vec<Action>,
) -> (Vec<f64>, Vec<Action>) {
    let mut timers: Vec<(safe_cex_engine::TimerId, f64)> = Vec::new();
    let mut reads = Vec::new();
    let mut all = Vec::new();
    let mut queue = seen;
    loop {
        for action in &queue {
            match action {
                Action::SetTimer { timer, at_ms } => timers.push((*timer, *at_ms)),
                Action::ClearTimer { timer } => timers.retain(|(t, _)| t != timer),
                _ => {}
            }
        }
        let sent = open_order_reads(&queue);
        all.append(&mut queue);
        if !sent.is_empty() {
            for read in sent {
                reads.push(now);
                now += 1.;
                queue.extend(answer(e, now, &read));
            }
            continue;
        }
        let Some(next) = timers
            .iter()
            .enumerate()
            .min_by(|a, b| a.1.1.total_cmp(&b.1.1))
            .map(|(index, _)| index)
        else {
            break;
        };
        let (timer, at_ms) = timers.remove(next);
        if at_ms > until {
            break;
        }
        now = now.max(at_ms);
        queue = at(e, now, Event::TimerFired { timer });
    }
    (reads, all)
}

fn amend_unconfirmed(actions: &[Action]) -> bool {
    actions.iter().any(|a| {
        matches!(a, Action::Notice(Notice::Event(event)) if event.message.contains("order old was amended"))
    })
}

/// Review on #4042 at d2fea077: a symbol at the 20-row cut never lists the amended
/// order, so no read can prove its price. It reads a bounded number of times on a
/// growing backoff, then reports the amend unconfirmed instead of polling forever.
#[test]
fn an_amend_no_read_can_prove_is_read_a_bounded_number_of_times() {
    let mut e = engine();
    plain(&mut e);
    let w = writes(&amend(&mut e, Some(67900.), None));
    let a = respond(&mut e, &w[0], replaced("67900", "0.1"));
    let (reads, seen) = drive(&mut e, a, 1001., &cut_list(), 50_000.);
    assert!(
        (2..=5).contains(&reads.len()),
        "the census and confirming census, then a bounded few: {reads:?}"
    );
    let gaps: Vec<f64> = reads.windows(2).map(|pair| pair[1] - pair[0]).collect();
    assert!(
        gaps.last() > gaps.first(),
        "the re-reads back off: {reads:?}"
    );
    assert!(amend_unconfirmed(&seen), "the unproven amend is reported");
    let stored = e
        .store()
        .order("old")
        .expect("an unlisted order stays in view");
    assert_eq!(stored.status, OrderStatus::Open);
    assert_eq!(stored.price, 69000.);
}

/// Review on #4042 at d2fea077: an amended order that filled on the replace has no
/// price left to prove. The fill outran the census already out, so the symbol reads
/// once more, as after any outrun read; the amend owes nothing, so that read is the last.
#[test]
fn an_amended_order_that_filled_during_its_census_is_read_no_more() {
    let mut e = engine();
    plain(&mut e);
    let w = writes(&amend(&mut e, Some(67900.), None));
    let a = respond(&mut e, &w[0], replaced("67900", "0.1"));
    let (census, confirm) = census_timers(&a, 1001.);
    let read = open_order_reads(&at(&mut e, 1251., Event::TimerFired { timer: census }));
    assert_eq!(read.len(), 1);
    e.store_mut().remove_orders(&["old"]);
    let mut seen = reply(&mut e, 1300., &read[0], 200, &cut_list());
    seen.extend(at(&mut e, 3001., Event::TimerFired { timer: confirm }));
    let (reads, seen) = drive(&mut e, seen, 3001., &cut_list(), 50_000.);
    assert_eq!(
        reads.len(),
        1,
        "only the outrun read's own re-read: {reads:?}"
    );
    assert!(!amend_unconfirmed(&seen));
}

/// An amended order a fill ended before its census runs no census at all, whether
/// the fill removed it or left it closed.
#[test]
fn an_amended_order_that_ended_before_its_census_runs_none() {
    let ends: [fn(&mut Engine<PhemexPerpetuals>); 2] = [
        |e| e.store_mut().remove_orders(&["old"]),
        |e| {
            e.store_mut().update_order("old", |order| {
                order.status = OrderStatus::Closed;
                order.filled = order.amount;
                order.remaining = 0.0;
            });
        },
    ];
    for end in ends {
        let mut e = engine();
        plain(&mut e);
        let w = writes(&amend(&mut e, Some(67900.), None));
        let a = respond(&mut e, &w[0], replaced("67900", "0.1"));
        end(&mut e);
        let (reads, seen) = drive(&mut e, a, 1001., &cut_list(), 50_000.);
        assert!(reads.is_empty(), "no census is owed: {reads:?}");
        assert!(!amend_unconfirmed(&seen));
    }
}

/// Sends a cancel of the amended order at `now`.
fn cancel_old(e: &mut Engine<PhemexPerpetuals>, now: f64) -> HttpRequest {
    let a = at(
        e,
        now,
        Event::Command(Command::CancelOrders {
            command: 2,
            ids: vec!["old".into()],
        }),
    );
    let w = writes(&a);
    assert_eq!(w.len(), 1, "{a:?}");
    assert!(w[0].url.contains("/g-orders/cancel?"), "{}", w[0].url);
    assert_eq!(
        e.store().order("old").unwrap().status,
        OrderStatus::Canceling
    );
    w[0].clone()
}

const CANCEL_REFUSED: &str = r#"{"code":0,"data":{"orderID":"old","bizError":11001}}"#;

/// Fires one census timer, answering its read (if any) with the amended price.
fn census_at(
    e: &mut Engine<PhemexPerpetuals>,
    now: f64,
    timer: safe_cex_engine::TimerId,
) -> Vec<Action> {
    let mut seen = at(e, now, Event::TimerFired { timer });
    for read in open_order_reads(&seen) {
        seen.extend(reply(e, now + 49., &read, 200, &listed("67900")));
    }
    seen
}

/// Timers and notices only: their reads are already answered.
fn unanswered(actions: Vec<Action>) -> Vec<Action> {
    actions
        .into_iter()
        .filter(|a| !matches!(a, Action::Http(_)))
        .collect()
}

/// Review on #4042 at 6b4e0c79: a pending cancel marks the amended row Canceling, and
/// a refused cancel reopens it. Both censuses that came due meanwhile still owe its
/// price, so it ends proven, or reported unconfirmed, never silently stale.
#[test]
fn an_amend_survives_a_cancel_pending_across_both_censuses() {
    let mut e = engine();
    plain(&mut e);
    let w = writes(&amend(&mut e, Some(67900.), None));
    let a = respond(&mut e, &w[0], replaced("67900", "0.1"));
    let (census, confirm) = census_timers(&a, 1001.);
    let cancel = cancel_old(&mut e, 1100.);
    let mut seen = census_at(&mut e, 1251., census);
    seen.extend(census_at(&mut e, 3001., confirm));
    let refused = reply(&mut e, 3100., &cancel, 200, CANCEL_REFUSED);
    assert!(done(&refused).is_err());
    assert_eq!(e.store().order("old").unwrap().status, OrderStatus::Open);
    seen.extend(refused);
    let (reads, after) = drive(&mut e, unanswered(seen), 3100., &listed("67900"), 60_000.);
    assert_eq!(reads.len(), 1, "one bounded re-read proves it: {reads:?}");
    assert!(writes(&after).is_empty(), "no write is resent: {after:?}");
    let stored = e.store().order("old").unwrap();
    assert_eq!(stored.status, OrderStatus::Open);
    assert_eq!(stored.price, 67900., "never silently stale");
    assert!(!amend_unconfirmed(&after));
}

/// The control: a cancel refused before either census leaves the censuses to move it.
#[test]
fn an_amend_whose_cancel_was_refused_before_its_census_is_moved() {
    let mut e = engine();
    plain(&mut e);
    let w = writes(&amend(&mut e, Some(67900.), None));
    let mut seen = respond(&mut e, &w[0], replaced("67900", "0.1"));
    let cancel = cancel_old(&mut e, 1100.);
    seen.extend(reply(&mut e, 1200., &cancel, 200, CANCEL_REFUSED));
    assert_eq!(e.store().order("old").unwrap().status, OrderStatus::Open);
    let (reads, after) = drive(&mut e, seen, 1200., &listed("67900"), 60_000.);
    assert!(!reads.is_empty());
    assert!(writes(&after).is_empty(), "no write is resent: {after:?}");
    let stored = e.store().order("old").unwrap();
    assert_eq!(stored.status, OrderStatus::Open);
    assert_eq!(stored.price, 67900.);
    assert!(!amend_unconfirmed(&after));
}

/// A cancel accepted while the amend is owed ends it: no price is left to prove.
#[test]
fn an_accepted_cancel_ends_the_amend_census() {
    let mut e = engine();
    plain(&mut e);
    let w = writes(&amend(&mut e, Some(67900.), None));
    let a = respond(&mut e, &w[0], replaced("67900", "0.1"));
    let (census, confirm) = census_timers(&a, 1001.);
    let cancel = cancel_old(&mut e, 1100.);
    let mut seen = census_at(&mut e, 1251., census);
    let accepted = reply(
        &mut e,
        2000.,
        &cancel,
        200,
        r#"{"code":0,"data":{"orderID":"old","ordStatus":"Canceled","bizError":0}}"#,
    );
    assert!(done(&accepted).is_ok(), "{accepted:?}");
    seen.extend(accepted);
    seen.extend(census_at(&mut e, 3001., confirm));
    let (reads, after) = drive(&mut e, unanswered(seen), 3001., &listed("67900"), 60_000.);
    assert!(
        reads.len() <= 1,
        "nothing is owed after the cancel: {reads:?}"
    );
    assert!(!amend_unconfirmed(&after));
    assert!(writes(&after).is_empty());
    assert!(
        e.store()
            .order("old")
            .is_none_or(|order| order.status == OrderStatus::Canceled)
    );
}

/// Review on #4042 at 6b4e0c79: the `ReAdded` frame lands before the census goes
/// out, so the read is not outrun, yet a lagging replica lists the older row. Its
/// version is older than the frame's, so it never puts back the pre-replace price.
#[test]
fn a_census_listing_a_row_older_than_its_frame_keeps_the_frame_price() {
    let (mut e, socket) = authenticated("Merged");
    resting(&mut e, socket);
    let w = writes(&amend(&mut e, Some(67900.), None));
    let a = respond(&mut e, &w[0], replaced("67900", "0.1"));
    let (census, confirm) = census_timers(&a, 1001.);
    let text = json!({
        "type":"incremental","timestamp":2_000_000_000_u64,
        "orders_p":replace_rows("69000", "67900")
    })
    .to_string();
    at(
        &mut e,
        1100.,
        Event::WsMessage {
            socket,
            text: &text,
        },
    );
    assert_open_at(&e, 67900.);
    let lagging = rows(vec![json!({
        "orderID":"old","clOrdID":"old","symbol":"BTCUSDT","side":"Buy","posSide":"Merged",
        "orderType":"Limit","ordStatus":"New","orderQtyRq":"0.1","cumQtyRq":"0",
        "leavesQtyRq":"0.1","priceRp":"69000","timeInForce":"GoodTillCancel",
        "transactTimeNs":1_900_000_000_u64
    })]);
    let read = open_order_reads(&at(&mut e, 1251., Event::TimerFired { timer: census }));
    assert_eq!(read.len(), 1);
    reply(&mut e, 1300., &read[0], 200, &lagging);
    assert_open_at(&e, 67900.);
    for read in open_order_reads(&at(&mut e, 3001., Event::TimerFired { timer: confirm })) {
        reply(&mut e, 3050., &read, 200, &lagging);
    }
    assert_open_at(&e, 67900.);
}

/// Review on #4042 at 7dea5d31: a census that moves the row holds the listed row's
/// version, so a delayed frame from an earlier replace never puts its price back.
#[test]
fn a_frame_older_than_the_census_row_keeps_the_census_price() {
    let (mut e, socket) = authenticated("Merged");
    resting(&mut e, socket);
    let w = writes(&amend(&mut e, Some(67900.), None));
    let a = respond(&mut e, &w[0], replaced("67900", "0.1"));
    let (census, _) = census_timers(&a, 1001.);
    let read = open_order_reads(&at(&mut e, 1251., Event::TimerFired { timer: census }));
    reply(&mut e, 1300., &read[0], 200, &listed("67900"));
    assert_open_at(&e, 67900.);
    let mut earlier = replace_rows("69000", "68500")[1].clone();
    earlier["transactTimeNs"] = json!(1_920_000_000_u64);
    let text = json!({
        "type":"incremental","timestamp":1_920_000_000_u64,"orders_p":[earlier]
    })
    .to_string();
    at(
        &mut e,
        1400.,
        Event::WsMessage {
            socket,
            text: &text,
        },
    );
    assert_open_at(&e, 67900.);
}

fn resize(e: &mut Engine<PhemexPerpetuals>, now: f64) -> Vec<Action> {
    at(
        e,
        now,
        Event::Command(Command::AmendOrder {
            command: 2,
            id: "old".into(),
            price: None,
            amount: Some(0.2),
        }),
    )
}

/// Review on #4042 at 7dea5d31: a resize re-places the order at its stored price, and
/// until a census shows the accepted replace that is still the old one. It waits
/// rather than silently reverse the price move; once the census lands it proceeds.
#[test]
fn a_resize_waits_for_the_census_of_an_accepted_price_move() {
    let mut e = engine();
    plain(&mut e);
    let w = writes(&amend(&mut e, Some(67900.), None));
    let a = respond(&mut e, &w[0], replaced("67900", "0.1"));
    let (census, _) = census_timers(&a, 1001.);
    let early = resize(&mut e, 1100.);
    assert!(writes(&early).is_empty(), "{early:?}");
    assert!(
        failure(&early).message.contains("still confirming"),
        "{early:?}"
    );
    let read = open_order_reads(&at(&mut e, 1251., Event::TimerFired { timer: census }));
    reply(&mut e, 1300., &read[0], 200, &listed("67900"));
    let cancel = writes(&resize(&mut e, 1400.));
    assert_eq!(cancel.len(), 1, "the proven price lifts the wait");
    assert!(
        cancel[0].url.contains("/g-orders/cancel?"),
        "{}",
        cancel[0].url
    );
    let a = reply(
        &mut e,
        1450.,
        &cancel[0],
        200,
        r#"{"code":0,"data":{"orderID":"old","ordStatus":"Canceled"}}"#,
    );
    let place = writes(&a);
    assert_eq!(place.len(), 1, "{a:?}");
    assert_eq!(p(&place[0], "priceRp").as_deref(), Some("67900"));
    assert_eq!(p(&place[0], "orderQtyRq").as_deref(), Some("0.2"));
}

/// Review on #4042 at 7dea5d31: on a symbol already abandoned, the census reports the
/// amend once and ends its burst; the confirming census reports nothing more.
#[test]
fn an_amend_on_an_abandoned_symbol_is_reported_once() {
    let mut e = engine();
    plain(&mut e);
    let w = writes(&amend(&mut e, Some(67900.), None));
    let a = respond(&mut e, &w[0], replaced("67900", "0.1"));
    let (census, _) = census_timers(&a, 1001.);
    let mut seen = at(&mut e, 1251., Event::TimerFired { timer: census });
    let mut abandoned = false;
    for round in 0..6 {
        let (reads, _) = next_read(&mut e, seen);
        let Some(read) = reads.first() else { break };
        seen = reply(
            &mut e,
            1300. + f64::from(round) * 10_000.,
            read,
            200,
            r#"{"code":0,"msg":"","data":{"rows":[{"orderID":7}]}}"#,
        );
        abandoned |= amend_unconfirmed(&seen);
        if abandoned {
            break;
        }
    }
    assert!(abandoned, "the symbol is abandoned first");
    let a = at(
        &mut e,
        100_000.,
        Event::Command(Command::AmendOrder {
            command: 2,
            id: "old".into(),
            price: Some(67800.),
            amount: None,
        }),
    );
    let a = reply(
        &mut e,
        100_050.,
        &writes(&a)[0],
        200,
        &replaced("67800", "0.1").to_string(),
    );
    let (census, confirm) = census_timers(&a, 100_050.);
    let first = at(&mut e, 100_300., Event::TimerFired { timer: census });
    assert!(amend_unconfirmed(&first), "{first:?}");
    assert!(
        first
            .iter()
            .any(|a| matches!(a, Action::ClearTimer { timer } if *timer == confirm)),
        "the reported burst ends: {first:?}"
    );
    let second = at(&mut e, 102_050., Event::TimerFired { timer: confirm });
    assert!(!amend_unconfirmed(&second), "reported once: {second:?}");
}

/// The replace frame's census row once 0.04 of the order filled before the replace.
fn listed_after_fill() -> String {
    rows(vec![json!({
        "orderID":"old","clOrdID":"old","symbol":"BTCUSDT","side":"Buy","posSide":"Merged",
        "orderType":"Limit","ordStatus":"PartiallyFilled","orderQtyRq":"0.1","cumQtyRq":"0.04",
        "leavesQtyRq":"0.06","priceRp":"67900","timeInForce":"GoodTillCancel",
        "transactTimeNs":1_950_000_300_u64
    })])
}

/// Review on #4042 at b255b2b4: a census that moves the row holds the listed row's
/// version, so it moves that row's fill quantities too. With only its price copied, the
/// delayed frame of a fill before the replace was fenced out and its fill never stored.
#[test]
fn a_census_holding_the_row_version_moves_its_fill_quantities() {
    let (mut e, socket) = authenticated("Merged");
    resting(&mut e, socket);
    let w = writes(&amend(&mut e, Some(67900.), None));
    let a = respond(&mut e, &w[0], replaced("67900", "0.1"));
    let (census, _) = census_timers(&a, 1001.);
    let read = open_order_reads(&at(&mut e, 1251., Event::TimerFired { timer: census }));
    reply(&mut e, 1300., &read[0], 200, &listed_after_fill());
    let fill = json!({
        "orderID":"old","clOrdID":"old","symbol":"BTCUSDT","side":"Buy","posSide":"Merged",
        "ordType":"Limit","ordStatus":"PartiallyFilled","execStatus":"MakerFill",
        "action":"New","tradeType":"Trade","execID":"fill-1","execQty":"0.04",
        "execPriceRp":"69000","orderQty":"0.1","cumQty":"0.04","leavesQty":"0.06",
        "priceRp":"69000","timeInForce":"GoodTillCancel","transactTimeNs":1_950_000_200_u64
    });
    ws_orders(&mut e, socket, vec![fill]);
    let stored = e.store().order("old").unwrap();
    assert_eq!(stored.status, OrderStatus::Open);
    assert_eq!(
        stored.price, 67900.,
        "the older frame's price stays fenced out"
    );
    assert_eq!(stored.filled, 0.04, "{stored:?}");
    assert_eq!(stored.remaining, 0.06, "{stored:?}");
}

fn amend_reports(actions: &[Action]) -> usize {
    actions
        .iter()
        .filter(|a| {
            matches!(a, Action::Notice(Notice::Event(event)) if event.message.contains("order old was amended"))
        })
        .count()
}

/// The accepted amend's deadline, set by the ack answered at 1001.
const AMEND_DEADLINE: f64 = 1001. + 30_000.;

/// Asserts the amend was reported once, its reads stopped at its deadline, and a
/// resize after it no longer waits on the accepted price.
fn assert_amend_retired(e: &mut Engine<PhemexPerpetuals>, reads: &[f64], seen: &[Action]) {
    assert_eq!(
        amend_reports(seen),
        1,
        "reported unconfirmed once: {reads:?}"
    );
    assert!(
        reads.iter().all(|at| *at <= AMEND_DEADLINE),
        "no read is owed past the deadline: {reads:?}"
    );
    let cancel = writes(&resize(e, 600_001.));
    assert_eq!(
        cancel.len(),
        1,
        "the retired amend no longer holds the resize"
    );
    assert!(
        cancel[0].url.contains("/g-orders/cancel?"),
        "{}",
        cancel[0].url
    );
}

/// Review on #4042 at b255b2b4: a failed census read proves nothing and owes another,
/// without spending the clean-read budget. The amend's deadline bounds it: reported
/// unconfirmed once, its reads end and the resize it held proceeds.
#[test]
fn an_amend_whose_census_reads_keep_failing_retires_at_its_deadline() {
    let mut e = engine();
    plain(&mut e);
    let w = writes(&amend(&mut e, Some(67900.), None));
    let a = respond(&mut e, &w[0], replaced("67900", "0.1"));
    let (reads, seen) = drive_answering(&mut e, a, 1001., 600_000., |e, now, read| {
        at(
            e,
            now,
            Event::HttpFailed {
                request: read.id,
                error: "connection reset",
            },
        )
    });
    assert!(reads.len() >= 3, "the failures were read again: {reads:?}");
    assert_amend_retired(&mut e, &reads, &seen);
}

/// Review on #4042 at b255b2b4: a census another BTCUSDT order's change outran proves
/// nothing, and each outrun asked again without spending the clean-read budget, though
/// every read listed a valid row. The deadline bounds it as it bounds failures.
#[test]
fn an_amend_whose_censuses_keep_being_outrun_retires_at_its_deadline() {
    let mut e = engine();
    plain(&mut e);
    let w = writes(&amend(&mut e, Some(67900.), None));
    let a = respond(&mut e, &w[0], replaced("67900", "0.1"));
    let mut change = 0.;
    let (reads, seen) = drive_answering(&mut e, a, 1001., 600_000., |e, now, read| {
        change += 1.;
        let mut other = order("other");
        other.client_order_id = Some("other".into());
        other.price = 60_000. + change;
        e.store_mut().upsert_order(other);
        reply(e, now, read, 200, &listed("67900"))
    });
    assert!(
        reads.len() >= 3,
        "the outrun reads were asked again: {reads:?}"
    );
    assert_eq!(
        e.store().order("old").unwrap().price,
        69000.,
        "an outrun read moves nothing"
    );
    assert_amend_retired(&mut e, &reads, &seen);
}

/// Review on #4042 at 3c2bba5c: a census listing a lagging price writes the row but
/// does not prove the accepted one. With both censuses lagging, a resize at 3100 ms
/// still waits instead of re-placing the order at the old price.
#[test]
fn a_resize_waits_while_both_censuses_list_the_old_price() {
    let mut e = engine();
    plain(&mut e);
    let w = writes(&amend(&mut e, Some(67900.), None));
    let a = respond(&mut e, &w[0], replaced("67900", "0.1"));
    let (reads, _) = drive(&mut e, a, 1001., &listed("69000"), 3099.);
    assert!(!reads.is_empty(), "the census lagged: {reads:?}");
    assert_open_at(&e, 69000.);
    let early = resize(&mut e, 3100.);
    assert!(writes(&early).is_empty(), "{early:?}");
    assert!(
        failure(&early).message.contains("still confirming"),
        "{early:?}"
    );
}

/// Review on #4042 at 3c2bba5c: when no census ever shows the accepted price, the
/// amend is read a bounded number of times and reported unconfirmed exactly once.
#[test]
fn an_amend_every_census_lists_at_the_old_price_is_reported_unconfirmed() {
    let mut e = engine();
    plain(&mut e);
    let w = writes(&amend(&mut e, Some(67900.), None));
    let a = respond(&mut e, &w[0], replaced("67900", "0.1"));
    let (reads, seen) = drive(&mut e, a, 1001., &listed("69000"), 600_000.);
    assert_open_at(&e, 69000.);
    assert_amend_retired(&mut e, &reads, &seen);
}

/// Control for the above: a later census that shows the accepted price settles the
/// amend. The resize proceeds at that price and nothing is reported.
#[test]
fn a_census_showing_the_accepted_price_after_a_lagging_one_settles_it() {
    let mut e = engine();
    plain(&mut e);
    let w = writes(&amend(&mut e, Some(67900.), None));
    let a = respond(&mut e, &w[0], replaced("67900", "0.1"));
    let mut answered = 0;
    let (reads, seen) = drive_answering(&mut e, a, 1001., 600_000., |e, now, read| {
        answered += 1;
        let price = if answered == 1 { "69000" } else { "67900" };
        reply(e, now, read, 200, &listed(price))
    });
    assert_eq!(reads.len(), 2, "the second census settles it: {reads:?}");
    assert_eq!(amend_reports(&seen), 0, "{seen:?}");
    assert_open_at(&e, 67900.);
    let cancel = writes(&resize(&mut e, 600_001.));
    assert_eq!(cancel.len(), 1, "the proven price lifts the wait");
    let a = reply(
        &mut e,
        600_050.,
        &cancel[0],
        200,
        r#"{"code":0,"data":{"orderID":"old","ordStatus":"Canceled"}}"#,
    );
    let place = writes(&a);
    assert_eq!(place.len(), 1, "{a:?}");
    assert_eq!(p(&place[0], "priceRp").as_deref(), Some("67900"));
}

/// Review on #4042 at 78965fc5: the replica can omit an amended order between its
/// `ReplaceToCanceled` and `ReAdded` rows, so a read that omits it proves no price
/// while the stored row stays open. Two empty censuses leave the resize waiting;
/// the amend is then reported unconfirmed once and read no more after its deadline.
#[test]
fn a_resize_waits_while_both_censuses_omit_the_amended_order() {
    let mut e = engine();
    plain(&mut e);
    let w = writes(&amend(&mut e, Some(67900.), None));
    let a = respond(&mut e, &w[0], replaced("67900", "0.1"));
    let mut early = None;
    let (reads, seen) = drive_answering(&mut e, a, 1001., 600_000., |e, now, read| {
        let mut seen = reply(e, now, read, 200, &rows(vec![]));
        if now > 3001. && early.is_none() {
            let attempt = resize(e, now);
            early = Some(attempt.clone());
            seen.extend(attempt);
        }
        seen
    });
    let early = early.expect("a read after the confirming census");
    assert!(writes(&early).is_empty(), "{early:?}");
    assert!(
        failure(&early).message.contains("still confirming"),
        "{early:?}"
    );
    assert_open_at(&e, 69000.);
    assert_amend_retired(&mut e, &reads, &seen);
}

/// Control for the above: a frame that cancels the amended order ends it, which
/// settles the amend. Its reads stop and nothing is reported.
#[test]
fn an_omitted_amend_whose_order_a_frame_ends_is_settled() {
    let (mut e, socket) = authenticated("Merged");
    resting(&mut e, socket);
    let w = writes(&amend(&mut e, Some(67900.), None));
    let a = respond(&mut e, &w[0], replaced("67900", "0.1"));
    let mut answered = 0;
    let (reads, seen) = drive_answering(&mut e, a, 1001., 600_000., |e, now, read| {
        answered += 1;
        let seen = reply(e, now, read, 200, &rows(vec![]));
        if answered == 1 {
            ws_orders(
                e,
                socket,
                vec![json!({
                    "orderID":"old","clOrdID":"old","symbol":"BTCUSDT","side":"Buy",
                    "posSide":"Merged","ordType":"Limit","ordStatus":"Canceled",
                    "execStatus":"Canceled","action":"Cancel","orderQty":"0.1","cumQty":"0",
                    "leavesQty":"0","priceRp":"69000","timeInForce":"GoodTillCancel",
                    "transactTimeNs":1_960_000_000_u64
                })],
            );
        }
        seen
    });
    assert!(
        e.store()
            .order("old")
            .is_none_or(|order| order.status == OrderStatus::Canceled),
        "the frame ended the order"
    );
    assert!(reads.len() <= 3, "the ended amend owes no reads: {reads:?}");
    assert_eq!(amend_reports(&seen), 0, "{seen:?}");
}

fn private_snapshot(e: &mut Engine<PhemexPerpetuals>, socket: SocketId, now: f64, rows: Value) {
    let text = json!({"type":"snapshot","orders_p":rows}).to_string();
    at(
        e,
        now,
        Event::WsMessage {
            socket,
            text: &text,
        },
    );
}

/// Accepts a replace to 67900, reconnects the private socket, then answers the census
/// with `census` and delivers the fresh socket's snapshot of the pre-replace row.
fn census_before_reconnect_snapshot(census: &str) -> Engine<PhemexPerpetuals> {
    let (mut e, socket) = authenticated("Merged");
    let pre_replace = json!({
        "orderID":"old","clOrdID":"old","symbol":"BTCUSDT","side":"Buy","posSide":"Merged",
        "ordType":"Limit","ordStatus":"New","execStatus":"New","orderQty":"0.1","cumQty":"0",
        "leavesQty":"0.1","priceRp":"69000","timeInForce":"GoodTillCancel",
        "transactTimeNs":1_900_000_000_u64
    });
    private_snapshot(&mut e, socket, 1000., json!([pre_replace]));
    assert_open_at(&e, 69000.);
    let w = writes(&amend(&mut e, Some(67900.), None));
    let a = respond(&mut e, &w[0], replaced("67900", "0.1"));
    let (census_timer, _) = census_timers(&a, 1001.);
    let closed = at(&mut e, 1010., Event::WsClosed { socket, code: 1006 });
    let (retry, retry_at) = latest_timer(&closed).expect("reconnect timer");
    let fresh = at(&mut e, retry_at, Event::TimerFired { timer: retry })
        .into_iter()
        .find_map(|a| match a {
            Action::WsConnect {
                socket,
                channel: Some(safe_cex_engine::SocketChannel::Private),
                ..
            } => Some(socket),
            _ => None,
        })
        .expect("private reconnect");
    let now = retry_at.max(1251.);
    e.handle(now, Event::WsOpened { socket: fresh });
    e.handle(
        now,
        Event::WsMessage {
            socket: fresh,
            text: r#"{"id":999,"result":{"status":"success"}}"#,
        },
    );
    e.drain_actions().for_each(drop);
    let seen = at(
        &mut e,
        now + 1.,
        Event::TimerFired {
            timer: census_timer,
        },
    );
    let (read, _) = next_read(&mut e, seen);
    assert_eq!(read.len(), 1);
    reply(&mut e, now + 2., &read[0], 200, census);
    private_snapshot(&mut e, fresh, now + 3., json!([pre_replace]));
    e
}

/// Review on #4042 at ad9f4993: a census that moves the row after the private socket
/// reconnected leaves that socket's snapshot older than the row, so the snapshot
/// never drops the order still resting on Phemex.
#[test]
fn a_snapshot_older_than_the_census_row_keeps_the_amended_order() {
    let e = census_before_reconnect_snapshot(&listed("67900"));
    assert_open_at(&e, 67900.);
}

/// Control: a census listing the snapshot's own row moves no version, and the
/// snapshot keeps the order at its listed price.
#[test]
fn a_snapshot_matching_the_census_row_keeps_the_order() {
    let lagging = rows(vec![json!({
        "orderID":"old","clOrdID":"old","symbol":"BTCUSDT","side":"Buy","posSide":"Merged",
        "orderType":"Limit","ordStatus":"New","orderQtyRq":"0.1","cumQtyRq":"0",
        "leavesQtyRq":"0.1","priceRp":"69000","timeInForce":"GoodTillCancel",
        "transactTimeNs":1_900_000_000_u64
    })]);
    let e = census_before_reconnect_snapshot(&lagging);
    assert_open_at(&e, 69000.);
}

/// Review on #4042 at ad9f4993: the census that shows the accepted price settles the
/// amend, so a later price from another source neither re-owes it to the confirming
/// census nor holds a resize.
#[test]
fn a_census_showing_the_accepted_price_settles_the_amend() {
    let (mut e, socket) = authenticated("OneWay");
    resting(&mut e, socket);
    let w = writes(&amend(&mut e, Some(67900.), None));
    let a = respond(&mut e, &w[0], replaced("67900", "0.1"));
    let (census, confirm) = census_timers(&a, 1001.);
    let read = open_order_reads(&at(&mut e, 1251., Event::TimerFired { timer: census }));
    reply(&mut e, 1300., &read[0], 200, &listed("67900"));
    assert_open_at(&e, 67900.);
    let mut moved = replace_rows("67900", "68500")[1].clone();
    moved["transactTimeNs"] = json!(1_990_000_000_u64);
    ws_orders(&mut e, socket, vec![moved]);
    assert_open_at(&e, 68500.);
    let seen = at(&mut e, 3001., Event::TimerFired { timer: confirm });
    assert!(open_order_reads(&seen).is_empty(), "{seen:?}");
    let held = resize(&mut e, 3100.);
    let cancel = writes(&held);
    assert_eq!(
        cancel.len(),
        1,
        "the settled amend holds no resize: {held:?}"
    );
    assert!(
        cancel[0].url.contains("/g-orders/cancel?"),
        "{}",
        cancel[0].url
    );
}

/// A resting mark-price stop on a long, 0.1 or the whole position (0).
fn stop(e: &mut Engine<PhemexPerpetuals>, kind: OrderType, amount: f64) {
    let mut old = order("old");
    old.kind = kind;
    old.side = OrderSide::Sell;
    old.reduce_only = true;
    old.trigger_type = Some(StopTriggerType::MarkPrice);
    old.price = if kind == OrderType::StopLoss {
        68000.
    } else {
        71000.
    };
    old.amount = amount;
    old.remaining = 0.;
    e.store_mut().upsert_order(old);
    protected_long(e);
}

/// The live accepted answer to a stop's replace (2026-12-24): a blank template.
fn blank_ack() -> Value {
    json!({"code":0,"msg":"","data":{"bizError":0,"orderID":"","clOrdID":"","symbol":"UNSPECIFIED","side":"None","actionTimeNs":0,"transactTimeNs":0,"orderType":"UNSPECIFIED","priceRp":"","orderQtyRq":"","timeInForce":"UNSPECIFIED","cumQtyRq":"","leavesQtyRq":"","stopDirection":"UNSPECIFIED","stopPxRp":"","trigger":"UNSPECIFIED","execStatus":"Init","ordStatus":"Created","execInst":"None"}})
}

fn listed_stop(trigger: &str) -> String {
    rows(vec![json!({
        "orderID":"old","clOrdID":"old","symbol":"BTCUSDT","side":"Sell","posSide":"Merged",
        "orderType":"Stop","ordStatus":"Untriggered","execStatus":"Registered","orderQtyRq":"0.1",
        "cumQtyRq":"0","leavesQtyRq":"0","priceRp":"0","stopPxRp":trigger,
        "stopDirection":"Falling","trigger":"ByMarkPrice","execInst":"CloseOnTrigger",
        "timeInForce":"ImmediateOrCancel","transactTimeNs":1_950_000_100_u64
    })])
}

/// The live frame a refused replace sends: the same id, Rejected, with no order type.
fn replace_rejected(socket: SocketId, e: &mut Engine<PhemexPerpetuals>) -> Vec<Action> {
    let text = json!({"type":"incremental","timestamp":1_960_000_000_u64,"orders_p":[{
        "orderID":"old","clOrdID":"old","symbol":"BTCUSDT","side":"None","posSide":"Merged",
        "ordStatus":"Rejected","execStatus":"ReplaceRejected","action":"Replace","code":11044,
        "orderQty":"0","cumQty":"0","leavesQty":"0","execQty":"0","execPriceRp":"0",
        "priceRp":"0","stopPxRp":"70000",
        "actionTimeNs":1_960_000_100_u64,"transactTimeNs":1_960_000_000_u64
    }]})
    .to_string();
    at(
        e,
        1003.,
        Event::WsMessage {
            socket,
            text: &text,
        },
    )
}

/// A cancelled stop leaves the position bare while its replacement travels (TEAL-1158).
#[test]
fn a_stops_trigger_moves_in_place_and_is_never_cancelled() {
    for (kind, amount, to) in [
        (OrderType::StopLoss, 0.1, 67900.),
        (OrderType::StopLoss, 0., 67900.),
        (OrderType::TakeProfit, 0.1, 71100.),
    ] {
        for restated in [None, Some(amount)] {
            let mut e = engine();
            stop(&mut e, kind, amount);
            let w = writes(&amend(&mut e, Some(to), restated));
            assert_eq!(w.len(), 1, "{kind:?} {amount} {restated:?}");
            assert_eq!(w[0].method, Method::Put);
            assert!(w[0].url.contains("/g-orders/replace?"), "{}", w[0].url);
            assert_eq!(p(&w[0], "orderID").as_deref(), Some("old"));
            assert_eq!(p(&w[0], "posSide").as_deref(), Some("Merged"));
            assert_eq!(p(&w[0], "stopPxRp"), Some(to.to_string()));
            assert_eq!(p(&w[0], "priceRp"), None, "a trigger is not a limit price");
            assert_eq!(p(&w[0], "orderQtyRq"), None, "a move keeps the size");
        }
    }
}

/// The blank answer proves only that Phemex took the edit; the census proves the trigger.
#[test]
fn a_stops_blank_answer_is_accepted_and_its_census_proves_the_trigger() {
    let mut e = engine();
    stop(&mut e, OrderType::StopLoss, 0.1);
    let w = writes(&amend(&mut e, Some(67900.), None));
    let a = respond(&mut e, &w[0], blank_ack());
    assert!(!answered(&a), "no answer before the trigger shows: {a:?}");
    assert!(writes(&a).is_empty());
    assert_eq!(e.store().order("old").unwrap().price, 68000.);
    let (census, _) = census_timers(&a, 1001.);
    let read = open_order_reads(&at(&mut e, 1251., Event::TimerFired { timer: census }));
    let a = reply(&mut e, 1300., &read[0], 200, &listed_stop("67900"));
    assert_eq!(done(&a).as_deref(), Ok(r#"["old"]"#));
    let stored = e.store().order("old").unwrap();
    assert_eq!(stored.price, 67900.);
    assert_eq!(stored.status, OrderStatus::Open);
    assert_eq!(stored.trigger_type, Some(StopTriggerType::MarkPrice));
}

/// A trigger Phemex accepted but never shows is reported, not taken as moved.
#[test]
fn a_stop_every_census_lists_at_its_old_trigger_is_reported_unconfirmed() {
    let mut e = engine();
    stop(&mut e, OrderType::StopLoss, 0.1);
    let w = writes(&amend(&mut e, Some(67900.), None));
    let a = respond(&mut e, &w[0], blank_ack());
    let (_, seen) = drive(&mut e, a, 1001., &listed_stop("68000"), 40_000.);
    assert!(amend_unconfirmed(&seen));
    assert_eq!(e.store().order("old").unwrap().price, 68000.);
}

/// Live: 11044 with data null, a `ReplaceRejected` frame, and the stop still resting.
#[test]
fn a_refused_stop_move_leaves_the_stop_resting() {
    let (mut e, socket) = authenticated("OneWay");
    stop(&mut e, OrderType::StopLoss, 0.1);
    let w = writes(&amend(&mut e, Some(67900.), None));
    let a = replace_rejected(socket, &mut e);
    assert!(
        !a.iter().any(|a| matches!(a, Action::Notice(Notice::Event(event)) if event.message.contains("skipped"))),
        "{a:?}"
    );
    let a = respond(
        &mut e,
        &w[0],
        json!({"code":11044,"msg":"TE_FALLING_TRIGGER_DIRECTLY","data":null}),
    );
    assert!(writes(&a).is_empty(), "nothing follows a refusal");
    let error = failure(&a);
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Rejected));
    assert_eq!(error.protection, None);
    assert!(
        error.message.contains("BTCUSDT stop loss was not changed"),
        "{}",
        error.message
    );
    let stored = e.store().order("old").unwrap();
    assert_eq!((stored.price, stored.status), (68000., OrderStatus::Open));
}

/// Only the live template counts as a blank acceptance.
#[test]
fn a_stop_answer_that_is_not_the_blank_template_is_unknown() {
    for (field, value) in [
        ("bizError", json!(11044)),
        ("ordStatus", json!("Rejected")),
        ("execStatus", json!("ReplaceRejected")),
        ("symbol", json!("ETHUSDT")),
        ("stopPxRp", json!("68000")),
        ("orderID", json!("someone-else")),
    ] {
        let mut e = engine();
        stop(&mut e, OrderType::StopLoss, 0.1);
        let w = writes(&amend(&mut e, Some(67900.), None));
        let mut ack = blank_ack();
        ack["data"][field] = value;
        let a = respond(&mut e, &w[0], ack);
        assert!(writes(&a).is_empty(), "{field}: never resent");
        assert_eq!(
            failure(&a).outcome,
            Some(safe_cex_engine::Outcome::Unknown),
            "{field}"
        );
    }
    // A limit's answer always names it, so a blank one proves nothing.
    let mut e = engine();
    plain(&mut e);
    let w = writes(&amend(&mut e, Some(67900.), None));
    let a = respond(&mut e, &w[0], blank_ack());
    assert_eq!(failure(&a).outcome, Some(safe_cex_engine::Outcome::Unknown));
}

/// Whether command 1 has its answer, success or failure.
fn answered(actions: &[Action]) -> bool {
    actions.iter().any(|a| {
        matches!(
            a,
            Action::Notice(
                Notice::CommandDone { command: 1, .. } | Notice::CommandFailed { command: 1, .. }
            )
        )
    })
}

/// Live order rows (2026-12-24) of a hedged long's stops: created, moved by a replace, and
/// ended by the position closing. Ids are replaced, account fields dropped, and the symbol,
/// size, triggers and times are the tests' own.
fn stop_frame(kind: &str, step: &str) -> Value {
    let frames: Value = serde_json::from_str(include_str!("stop_move_frames.json")).unwrap();
    let row = frames[kind][step].clone();
    assert!(row.is_object(), "{kind} {step}");
    row
}

const LIVE_STOPS: [(&str, f64, f64); 3] = [
    ("sized", 68000., 67900.),
    ("wholePosition", 68000., 67900.),
    ("takeProfit", 71000., 71100.),
];

fn push_stop(
    e: &mut Engine<PhemexPerpetuals>,
    socket: SocketId,
    now: f64,
    row: &Value,
) -> Vec<Action> {
    let text =
        json!({"type":"incremental","timestamp":2_000_000_000_u64,"orders_p":[row]}).to_string();
    at(
        e,
        now,
        Event::WsMessage {
            socket,
            text: &text,
        },
    )
}

/// A hedged long whose stop arrived on the stream, as Phemex sent it.
fn live_stop(kind: &str) -> (Engine<PhemexPerpetuals>, SocketId) {
    let (mut e, socket) = authenticated("Hedged");
    protected_long(&mut e);
    let mut long = e.store().positions()[0].clone();
    long.position_mode = Some(PositionMode::Hedged);
    e.store_mut().set_positions(vec![long]);
    push_stop(&mut e, socket, 1000., &stop_frame(kind, "created"));
    (e, socket)
}

#[track_caller]
fn assert_one_open_stop(e: &Engine<PhemexPerpetuals>, trigger: f64) {
    let rows: Vec<_> = e
        .store()
        .orders()
        .iter()
        .map(|order| (order.id.as_str(), order.status, order.price))
        .collect();
    assert_eq!(rows, [("old", OrderStatus::Open, trigger)]);
}

/// The one live frame a move sends proves it alone, before or after the answer: one open
/// row under one id throughout, no read answered, nothing reported and nothing sent again.
#[test]
fn a_moved_stops_live_frame_alone_proves_it() {
    for (kind, from, to) in LIVE_STOPS {
        for frame_first in [false, true] {
            let (mut e, socket) = live_stop(kind);
            assert_one_open_stop(&e, from);
            let w = writes(&amend(&mut e, Some(to), None));
            assert_eq!(w.len(), 1, "{kind}");
            assert!(w[0].url.contains("/g-orders/replace?"), "{}", w[0].url);
            assert_eq!(p(&w[0], "posSide").as_deref(), Some("Long"));
            assert_one_open_stop(&e, from);
            let moved = stop_frame(kind, "moved");
            let mut seen = Vec::new();
            if frame_first {
                seen.extend(push_stop(&mut e, socket, 1001., &moved));
                assert_one_open_stop(&e, to);
                assert!(!answered(&seen), "{kind}: the answer is still due");
                seen.extend(respond(&mut e, &w[0], blank_ack()));
            } else {
                seen.extend(respond(&mut e, &w[0], blank_ack()));
                assert_one_open_stop(&e, from);
                assert!(!answered(&seen), "{kind}: the old trigger still shows");
                seen.extend(push_stop(&mut e, socket, 1002., &moved));
            }
            assert_eq!(done(&seen).as_deref(), Ok(r#"["old"]"#), "{kind}");
            assert_one_open_stop(&e, to);
            // A repeated move sends the same frame again.
            seen.extend(push_stop(&mut e, socket, 1003., &moved));
            assert_one_open_stop(&e, to);
            let (_, later) = drive_answering(&mut e, seen, 1003., 60_000., |_, _, _| vec![]);
            assert!(!amend_unconfirmed(&later), "{kind} {frame_first}");
            assert!(writes(&later).is_empty(), "{kind} {frame_first}");
            assert_one_open_stop(&e, to);
        }
    }
}

/// The position closing ends a moved stop, and ends one whose move still waits: that
/// answers the command, since nothing is left to prove.
#[test]
fn a_moved_stop_that_ends_leaves_no_open_row_and_no_waiting_command() {
    for (kind, _, to) in LIVE_STOPS {
        for shown in [false, true] {
            let (mut e, socket) = live_stop(kind);
            let w = writes(&amend(&mut e, Some(to), None));
            let mut seen = respond(&mut e, &w[0], blank_ack());
            assert!(!answered(&seen), "{kind}");
            if shown {
                seen.extend(push_stop(&mut e, socket, 1002., &stop_frame(kind, "moved")));
                assert_one_open_stop(&e, to);
            }
            seen.extend(push_stop(&mut e, socket, 1003., &stop_frame(kind, "ended")));
            assert!(answered(&seen), "{kind} {shown}");
            assert!(writes(&seen).is_empty(), "{kind} {shown}");
            assert!(
                (e.store().order("old")).is_none_or(|order| order.status != OrderStatus::Open),
                "{kind} {shown}"
            );
        }
    }
}

/// A read sent before the answer may still list the old trigger, so it releases nothing;
/// the next one, asked for after the answer, does, whatever it lists.
#[test]
fn only_a_read_asked_for_after_the_answer_releases_a_moved_stop() {
    let mut e = engine();
    plain(&mut e);
    let mut limit = e.store().order("old").unwrap().clone();
    limit.id = "limit".into();
    limit.client_order_id = None;
    e.store_mut().upsert_order(limit);
    stop(&mut e, OrderType::StopLoss, 0.1);
    let w = writes(&command(
        &mut e,
        Command::AmendOrder {
            command: 2,
            id: "limit".into(),
            price: Some(67800.),
            amount: None,
        },
    ));
    let mut ack = replaced("67800", "0.1");
    ack["data"]["orderID"] = json!("limit");
    ack["data"]["clOrdID"] = json!("");
    let a = respond(&mut e, &w[0], ack);
    let (census, _) = census_timers(&a, 1001.);
    let early = open_order_reads(&at(&mut e, 1251., Event::TimerFired { timer: census }));
    assert_eq!(early.len(), 1, "a read is in flight before the move");

    let w = writes(&at(
        &mut e,
        1252.,
        Event::Command(Command::AmendOrder {
            command: 1,
            id: "old".into(),
            price: Some(67900.),
            amount: None,
        }),
    ));
    let mut seen = reply(&mut e, 1300., &w[0], 200, &blank_ack().to_string());
    seen.extend(reply(&mut e, 1301., &early[0], 200, &listed_stop("68000")));
    assert!(!answered(&seen), "the earlier read proves nothing");
    let mut released = 0;
    let (reads, seen) = drive_answering(&mut e, seen, 1301., 60_000., |e, now, read| {
        let a = reply(e, now, read, 200, &listed_stop("68000"));
        released += usize::from(answered(&a));
        a
    });
    assert!(!reads.is_empty());
    assert_eq!(released, 1, "a later read answers it, once");
    assert!(writes(&seen).is_empty(), "never sent again");
}

/// With no frame and no read, the command ends as unknown at the amend's deadline.
#[test]
fn a_moved_stop_nothing_shows_ends_at_its_deadline() {
    let (mut e, _) = live_stop("sized");
    let w = writes(&amend(&mut e, Some(67900.), None));
    let a = respond(&mut e, &w[0], blank_ack());
    let (_, seen) = drive_answering(&mut e, a, 1001., 60_000., |_, _, _| vec![]);
    assert!(answered(&seen), "the command never hangs");
    assert!(amend_unconfirmed(&seen));
    assert!(writes(&seen).is_empty(), "never sent again");
    assert_one_open_stop(&e, 68000.);
}

/// Only a Rejected row is a refused replace; a live one is the order itself.
#[test]
fn a_live_row_after_a_refused_replace_is_still_read() {
    let (mut e, socket) = live_stop("sized");
    let mut row = stop_frame("sized", "moved");
    row["execStatus"] = json!("ReplaceRejected");
    push_stop(&mut e, socket, 1001., &row);
    assert_one_open_stop(&e, 67900.);
}
