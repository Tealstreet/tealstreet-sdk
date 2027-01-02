//! An edit rests an order under a new ID and ends the old one as "canceled". A cancel names the
//! client ID, which an edit keeps. An order without one is never called cancelled on that word
//! alone: the open orders are read once (TEAL-1596).
use super::cancel_after_fill::{GONE, outcome, status_read};
use super::*;
use safe_cex_engine::Outcome;
use safe_cex_engine::error::ErrorCause;

const CLOID: &str = "0x00000000000000000000000000000abc";
const OTHER: &str = "0x00000000000000000000000000000def";
const CANCELLED: &str =
    r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":["success"]}}}"#;

fn row(oid: u64, cloid: Option<&str>) -> Value {
    serde_json::json!({"coin":"BTC","oid":oid,"side":"B","limitPx":"90","origSz":"1","sz":"1",
        "orderType":"Limit","tif":"Gtc","timestamp":1_000.0,"cloid":cloid})
}
fn resting(rows: &[Value]) -> Engine<Hyperliquid> {
    let (mut e, socket) = ready("disabled");
    for (at, row) in rows.iter().enumerate() {
        let update =
            serde_json::json!({"channel":"orderUpdates","data":[{"order":row,"status":"open"}]});
        message(&mut e, socket, 1900. + at as f64, &update.to_string());
    }
    e.drain_plain().for_each(drop);
    e
}
fn cancel(e: &mut Engine<Hyperliquid>, ids: &[&str]) -> HttpRequest {
    let ids = ids.iter().map(|id| (*id).into()).collect();
    e.handle(
        2000.,
        Event::Command(Command::CancelOrders { command: 7, ids }),
    );
    write(e)
}
fn action(request: &HttpRequest) -> Value {
    body(request)["action"].clone()
}
fn list_read(actions: &[Action]) -> Option<HttpRequest> {
    actions.iter().find_map(|a| match a {
        Action::Http(r) if !r.url.ends_with("/exchange") && kind(r) == "frontendOpenOrders" => {
            Some(r.clone())
        }
        _ => None,
    })
}
/// Order 9, without a client ID, whose own status then reads `canceled` as of `1500`.
fn ended() -> (Engine<Hyperliquid>, Vec<Action>) {
    let mut e = resting(&[row(9, None)]);
    let sent = cancel(&mut e, &["9"]);
    assert_eq!(
        action(&sent)["cancels"][0],
        serde_json::json!({"a":0,"o":9})
    );
    reply_at(&mut e, &sent, 2001., GONE);
    let read = status_read(&fire_timers(&mut e)).expect("its final status is read");
    let status = serde_json::json!({"status":"order","order":{
        "order":row(9, None),"status":"canceled","statusTimestamp":1_500.0}});
    reply_at(&mut e, &read, 2002., &status.to_string());
    let actions = fire_timers(&mut e);
    (e, actions)
}

#[test]
fn a_cancel_names_the_client_id() {
    let mut e = resting(&[row(9, Some(CLOID))]);
    let sent = cancel(&mut e, &["9"]);
    assert_eq!(
        action(&sent),
        serde_json::json!({"type":"cancelByCloid","cancels":[{"asset":0,"cloid":CLOID}]})
    );
    reply_at(&mut e, &sent, 2001., CANCELLED);
    let actions = fire_timers(&mut e);
    assert!(matches!(outcome(&actions, 7), Some(Ok(()))), "{actions:?}");
    assert!(status_read(&actions).is_none() && list_read(&actions).is_none());
    assert!(e.store().order("9").is_none());
}

/// Its old ID says "canceled" though the edited order filled. Its client ID tells.
#[test]
fn an_edited_order_that_filled_is_not_called_cancelled() {
    let mut e = resting(&[row(9, Some(CLOID))]);
    let sent = cancel(&mut e, &["9"]);
    reply_at(&mut e, &sent, 2001., GONE);
    let read = status_read(&fire_timers(&mut e)).expect("its final status is read");
    assert_eq!(body(&read)["oid"], CLOID);
    answer_final(&mut e, &read, "filled", 1., 0.);
    let actions = fire_timers(&mut e);
    let error = outcome(&actions, 7).unwrap().unwrap_err();
    assert_eq!(error.cause_code, Some(ErrorCause::OrderGone));
    assert!(list_read(&actions).is_none(), "no more reads than before");
}

/// Hyperliquid would end the newer of the two, which may not be the one meant.
#[test]
fn two_orders_of_one_client_id_go_by_order_id() {
    let mut e = resting(&[row(9, Some(CLOID)), row(10, Some(CLOID))]);
    let sent = cancel(&mut e, &["9"]);
    assert_eq!(
        action(&sent)["cancels"][0],
        serde_json::json!({"a":0,"o":9})
    );
}

#[test]
fn orders_with_and_without_a_client_id_all_get_their_cancel() {
    let mut e = resting(&[row(9, Some(CLOID)), row(10, None), row(11, Some(OTHER))]);
    let both =
        r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":["success","success"]}}}"#;
    let first = cancel(&mut e, &["9", "10", "11"]);
    let named = serde_json::json!([{"asset":0,"cloid":CLOID},{"asset":0,"cloid":OTHER}]);
    assert_eq!(action(&first)["cancels"], named);
    reply_at(&mut e, &first, 2001., both);
    let second = write(&mut e);
    assert_eq!(
        action(&second)["cancels"],
        serde_json::json!([{"a":0,"o":10}])
    );
    reply_at(&mut e, &second, 2002., CANCELLED);
    assert!(matches!(outcome(&fire_timers(&mut e), 7), Some(Ok(()))));
}

#[test]
fn an_order_without_a_client_id_is_looked_for_among_the_open_orders() {
    let at = |oid: u64, time: f64, cloid: Option<&str>, side: &str| {
        let mut row = row(oid, cloid);
        row["timestamp"] = time.into();
        row["side"] = side.into();
        row
    };
    let child = {
        let mut entry = at(8, 1_000., Some(OTHER), "A");
        entry["children"] = serde_json::json!([at(12, 1_500., None, "B")]);
        entry
    };
    for (open, cancelled) in [
        (vec![], true),
        // The edit's own order, one edited again after that, and one below its entry.
        (vec![at(12, 1_500., None, "B")], false),
        (vec![at(13, 1_700., None, "B")], false),
        (vec![child], false),
        // A list from before the edit proves nothing.
        (vec![at(9, 1_000., None, "B")], false),
        // Other orders: an older one, the other side, one of a client ID placed later.
        (vec![at(8, 1_000., None, "B")], true),
        (vec![at(12, 1_500., None, "A")], true),
        (vec![at(12, 1_700., Some(OTHER), "B")], true),
    ] {
        let (mut e, actions) = ended();
        assert!(outcome(&actions, 7).is_none(), "{actions:?}");
        assert!(list_read(&actions).is_some(), "the open orders are read");
        let actions = support::answer_open_orders(&mut e, &actions, &open);
        match outcome(&actions, 7).expect("the cancel ends") {
            Ok(()) => assert!(cancelled, "{open:?}"),
            Err(error) => {
                assert!(!cancelled, "{open:?}: {error:?}");
                assert_eq!(error.outcome, Some(Outcome::Unknown));
                assert!(error.message.contains("may still be open"), "{error:?}");
            }
        }
    }
}

/// An edit that leaves the client ID out drops it (live 2027-01-02), so a cancel by it finds nothing.
#[test]
fn an_edit_without_the_client_id_is_not_called_cancelled() {
    // What is listed from the same block: that edit, nothing, or an algo's next order.
    for (listed, cloid) in [(true, None), (false, None), (false, Some(OTHER))] {
        let mut e = resting(&[row(9, Some(CLOID))]);
        let sent = cancel(&mut e, &["9"]);
        reply_at(&mut e, &sent, 2001., GONE);
        let read = status_read(&fire_timers(&mut e)).expect("its final status is read");
        let status = serde_json::json!({"status":"order","order":{
            "order":row(9, Some(CLOID)),"status":"canceled","statusTimestamp":1_500.0}});
        reply_at(&mut e, &read, 2002., &status.to_string());
        let actions = fire_timers(&mut e);
        let mut new = row(12, cloid);
        new["timestamp"] = 1_500.0.into();
        let open = match listed || cloid.is_some() {
            true => vec![new],
            false => vec![],
        };
        let actions = support::answer_open_orders(&mut e, &actions, &open);
        let ended = outcome(&actions, 7).expect("the cancel ends");
        assert_eq!(ended.is_err(), listed, "{ended:?}");
    }
}

/// Live, the stream often tells of the edit before the cancel is answered.
#[test]
fn an_edit_the_stream_told_first_is_not_called_cancelled() {
    let (mut e, socket) = ready("disabled");
    let tell = |e: &mut Engine<Hyperliquid>, at, row: Value, status| {
        let update = serde_json::json!({"channel":"orderUpdates","data":[
            {"order":row,"status":status,"statusTimestamp":1_500.0}]});
        message(e, socket, at, &update.to_string());
    };
    let mut new = row(12, None);
    new["timestamp"] = 1_500.0.into();
    tell(&mut e, 1900., row(9, None), "open");
    e.drain_plain().for_each(drop);
    let sent = cancel(&mut e, &["9"]);
    tell(&mut e, 2001., row(9, None), "canceled");
    tell(&mut e, 2001., new.clone(), "open");
    reply_at(&mut e, &sent, 2002., GONE);
    let actions = fire_timers(&mut e);
    assert!(outcome(&actions, 7).is_none(), "{actions:?}");
    let read = status_read(&actions).expect("its final status is read");
    let status = serde_json::json!({"status":"order","order":{
        "order":row(9, None),"status":"canceled","statusTimestamp":1_500.0}});
    reply_at(&mut e, &read, 2003., &status.to_string());
    let actions = fire_timers(&mut e);
    let actions = support::answer_open_orders(&mut e, &actions, &[new]);
    let error = outcome(&actions, 7).expect("the cancel ends").unwrap_err();
    assert!(error.message.contains("may still be open"), "{error:?}");
}

#[test]
fn unread_open_orders_never_mean_cancelled() {
    for answers in [true, false] {
        let (mut e, mut actions) = ended();
        if answers {
            let read = list_read(&actions).unwrap();
            reply(&mut e, &read, 500, "");
            actions = fire_timers(&mut e);
        } else {
            let until = safe_cex_engine::test_support::dispatch_now(&e) + 2_000.;
            actions = support::advance_packet_timers(&mut e, actions, until);
        }
        let error = outcome(&actions, 7).expect("within 2 s").unwrap_err();
        assert_eq!(error.outcome, Some(Outcome::Unknown));
        assert!(
            error.message.contains("did not confirm the cancel"),
            "{error:?}"
        );
    }
}

/// A refused cancel is told and not sent again by itself. One that waits behind it, in the same
/// coin, still leaves after the connection is renewed in between.
#[test]
fn a_waiting_cancel_outlives_a_renewed_connection() {
    let (mut e, socket) = ready("disabled");
    for row in [row(9, Some(CLOID)), row(10, Some(OTHER))] {
        let update =
            serde_json::json!({"channel":"orderUpdates","data":[{"order":row,"status":"open"}]});
        message(&mut e, socket, 1900., &update.to_string());
    }
    e.drain_plain().for_each(drop);
    let first = cancel(&mut e, &["9"]);
    let ids = vec!["10".into()];
    e.handle(
        2001.,
        Event::Command(Command::CancelOrders { command: 8, ids }),
    );
    reconnect(&mut e, socket, 2002.);
    let now = safe_cex_engine::test_support::dispatch_now(&e);
    let response = safe_cex_engine::Response {
        status: 429,
        headers: "",
        body: "",
    };
    let request = first.id;
    e.handle(now, Event::HttpResponse { request, response });
    let actions: Vec<_> = e.drain_plain().collect();
    let actions = support::advance_packet_timers(&mut e, actions, now + 5_000.);
    let error = outcome(&actions, 7).expect("told").unwrap_err();
    assert_eq!(error.kind, Some(safe_cex_engine::ErrorKind::RateLimited));
    assert!(e.store().order("9").is_some(), "still shown as open");
    let sent: Vec<_> = (actions.iter())
        .filter_map(|a| match a {
            Action::Http(r) if r.url.ends_with("/exchange") => Some(action(r)),
            _ => None,
        })
        .collect();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0]["cancels"][0]["cloid"], OTHER);
}

/// Whatever read never gets its answer, a cancel ends once, and never as cancelled.
#[test]
fn every_plain_cancel_ends_though_a_read_is_never_answered() {
    for cloid in [Some(CLOID), None] {
        for silent in ["orderStatus", "frontendOpenOrders"] {
            let mut e = resting(&[row(9, cloid)]);
            let sent = cancel(&mut e, &["9"]);
            reply_at(&mut e, &sent, 2001., GONE);
            let mut actions = fire_timers(&mut e);
            if silent == "frontendOpenOrders" {
                let read = status_read(&actions).expect("its final status is read");
                let status = serde_json::json!({"status":"order","order":{
                    "order":row(9, cloid),"status":"canceled","statusTimestamp":1_500.0}});
                reply_at(&mut e, &read, 2002., &status.to_string());
                actions = fire_timers(&mut e);
            }
            let until = safe_cex_engine::test_support::dispatch_now(&e) + 8_000.;
            let actions = support::advance_packet_timers(&mut e, actions, until);
            let ends = actions.iter().filter(|a| {
                matches!(
                    a,
                    Action::Notice(
                        Notice::CommandDone { command: 7, .. }
                            | Notice::CommandFailed { command: 7, .. }
                    )
                )
            });
            assert_eq!(ends.count(), 1, "{cloid:?} {silent}");
            let error = outcome(&actions, 7).unwrap().unwrap_err();
            assert_eq!(error.outcome, Some(Outcome::Unknown));
            assert!(error.message.contains("may still be open"), "{error:?}");
        }
    }
}

/// One it never knew is not open either: an algo's lost stop is gone for it.
#[test]
fn an_order_hyperliquid_does_not_know_is_not_said_to_be_open() {
    let mut e = resting(&[row(9, Some(CLOID))]);
    let sent = cancel(&mut e, &["9"]);
    reply_at(&mut e, &sent, 2001., GONE);
    let mut actions = fire_timers(&mut e);
    for _ in 0..100 {
        if outcome(&actions, 7).is_some() {
            break;
        }
        if let Some(read) = status_read(&actions) {
            reply(&mut e, &read, 200, r#"{"status":"unknownOid"}"#);
        }
        let now = safe_cex_engine::test_support::dispatch_now(&e);
        let prepared = e.drain_plain().collect();
        actions = support::advance_packet_timers(&mut e, prepared, now + 300.);
    }
    let error = outcome(&actions, 7).expect("the cancel ends").unwrap_err();
    assert!(safe_cex_engine::error::says_closed(error), "{error:?}");
}
