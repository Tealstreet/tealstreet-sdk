//! A stop that stands by itself moves by placing the new one first, so the position always has one (TEAL-1158).
use super::*;
use safe_cex_engine::Outcome;

const NEW: &str = "904952998325649712";

/// Moves the resting stop from 55000 to 56000: its placement goes out, and no cancel.
fn moving(e: &mut TestEngine, socket: SocketId) -> HttpRequest {
    moving_a(e, socket, "STOP_LIMIT")
}
fn moving_a(e: &mut TestEngine, socket: SocketId, kind: &str) -> HttpRequest {
    resting_stop_of(e, socket, 0.0, kind, true);
    amend_command(e, "stop", 56000.0);
    let sent = without_reconcile_read(requests(e));
    assert_eq!(sent.len(), 1, "one call, and no cancel");
    let place = sent.into_iter().next().unwrap();
    assert!(place.url.ends_with("/v3/order"), "{}", place.url);
    for (key, value) in [
        ("type", kind),
        ("triggerPrice", "56000"),
        ("triggerPriceType", "INDEX"),
        ("side", "SELL"),
        ("size", "10"),
        ("reduceOnly", "true"),
    ] {
        assert_eq!(form(&place)[key], value, "{key}");
    }
    place
}
/// Answers the next read of `id`, after its pause.
fn read(e: &mut TestEngine, id: &str, status: &str, filled: &str) {
    let out = actions(e);
    let timers = out.into_iter().filter_map(|action| match action {
        Action::SetTimer { timer, at_ms } => Some((timer, at_ms)),
        _ => None,
    });
    let (timer, at) = timers
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .expect("a pause before the read");
    e.handle(at, Event::TimerFired { timer });
    let read = without_reconcile_read(requests(e)).remove(0);
    assert!(
        read.url.ends_with(&format!("/v3/order?id={id}")),
        "{}",
        read.url
    );
    let body = format!(
        r#"{{"data":{{"id":"{id}","status":"{status}","size":"10","cumSuccessFillSize":"{filled}"}}}}"#
    );
    response(e, &read, at, &body);
}
/// The new stop was read as resting: the next call cancels the old one.
fn clearing(e: &mut TestEngine, socket: SocketId) -> HttpRequest {
    let place = moving(e, socket);
    response(e, &place, NOW + 20.0, REAL_PLACE);
    read(e, NEW, "UNTRIGGERED", "0");
    cancel_of(e, "stop")
}
fn cancel_of(e: &mut TestEngine, id: &str) -> HttpRequest {
    let sent = without_reconcile_read(requests(e));
    assert_eq!(sent.len(), 1);
    assert!(sent[0].url.ends_with("/v3/delete-order"), "{}", sent[0].url);
    assert_eq!(form(&sent[0])["id"], id);
    sent.into_iter().next().unwrap()
}
/// The move failed with every text in it, and nothing more was sent.
fn ended(e: &mut TestEngine, outcome: Outcome, texts: &[&str]) {
    let out = actions(e);
    let error = failure_of(&out);
    for text in texts {
        assert!(error.message.contains(text), "{text}: {}", error.message);
    }
    assert_eq!(error.outcome, Some(outcome), "{}", error.message);
    assert_eq!(error.protection, None, "a stop is always left");
    assert!(placements(&without_reconcile_read(http(out))).is_empty());
}

fn streamed(id: &str, status: &str, filled: &str, at: f64) -> String {
    format!(
        r#"{{"topic":"ws_zk_accounts_v3","type":"delta","contents":{{"orders":[{{"id":"{id}","symbol":"BTC-USDT","side":"SELL","type":"STOP_LIMIT","status":"{status}","size":"10","price":"55720","triggerPrice":"56000","triggerPriceType":"INDEX","reduceOnly":true,"cumSuccessFillSize":"{filled}","updatedAt":{at}}}]}}}}"#
    )
}

#[test]
fn the_old_stop_goes_only_once_the_new_one_rests() {
    for kind in ["STOP_LIMIT", "STOP_MARKET"] {
        let (mut e, socket) = ready_with_socket();
        let place = moving_a(&mut e, socket, kind);
        response(&mut e, &place, NOW + 20.0, REAL_PLACE);
        // PENDING does not prove that it rests.
        read(&mut e, NEW, "PENDING", "0");
        read(&mut e, NEW, "UNTRIGGERED", "0");
        let cancel = cancel_of(&mut e, "stop");
        let at = e.now;
        response(&mut e, &cancel, at, REAL_CANCEL);
        read(&mut e, "stop", "UNTRIGGERED", "0");
        read(&mut e, "stop", "CANCELED", "0");
        let out = actions(&mut e);
        let done = out.iter().any(|action| {
            matches!(action, Action::Notice(Notice::CommandDone { command: 99, result })
            if result.contains(NEW) && !result.contains("stop"))
        });
        assert!(done, "{out:?}");
        assert!(placements(&http(out)).is_empty());
    }
}

#[test]
fn a_refused_new_stop_leaves_the_old_one_alone() {
    let (mut e, socket) = ready_with_socket();
    let place = moving(&mut e, socket);
    response(&mut e, &place, NOW + 20.0, REFUSED);
    let texts = ["was not moved", "old stop at 55000 is still in place"];
    ended(&mut e, Outcome::Rejected, &texts);
}

#[test]
fn a_new_stop_apex_removes_leaves_the_old_one_alone() {
    let (mut e, socket) = ready_with_socket();
    let place = moving(&mut e, socket);
    response(&mut e, &place, NOW + 20.0, REAL_PLACE);
    read(&mut e, NEW, "CANCELED", "0");
    let out = actions(&mut e);
    let error = failure_of(&out);
    assert!(
        error
            .message
            .contains("old stop at 55000 is still in place"),
        "{}",
        error.message
    );
    assert!(placements(&without_reconcile_read(http(out))).is_empty());
}

#[test]
fn a_move_that_cannot_work_sends_nothing() {
    for (case, why) in [
        ("stale", "index price reference is stale"),
        ("crossed", "already crossed the index price"),
        ("filled", "changed or filled before cancellation"),
        ("flat", "no position for it to protect"),
    ] {
        let (mut e, socket) = ready_with_socket();
        resting_stop_of(&mut e, socket, 0.0, "STOP_LIMIT", true);
        amend_command(&mut e, "stop", 56000.0);
        match case {
            "stale" => e.now = NOW + 10.0 + 6_000.0,
            "crossed" => e
                .store_mut()
                .update_ticker("BTCUSDT", |t| t.index = 55900.0),
            "filled" => {
                e.store_mut().update_order("stop", |o| o.filled = 1.0);
            }
            _ => e.store_mut().set_positions(vec![]),
        }
        ended(&mut e, Outcome::NotSent, &["was not changed", why]);
    }
}

#[test]
fn a_lost_answer_names_both_stops_and_is_never_sent_again() {
    for clears in [false, true] {
        let (mut e, socket) = ready_with_socket();
        let call = match clears {
            true => clearing(&mut e, socket),
            false => moving(&mut e, socket),
        };
        let (at, error) = (e.now + 1.0, "lost write response");
        e.handle(
            at,
            Event::HttpFailed {
                request: call.id,
                error,
            },
        );
        ended(
            &mut e,
            Outcome::Unknown,
            &["wasn’t confirmed", "55000", "56000", "may still be open"],
        );
    }
}

#[test]
fn a_new_stop_that_never_shows_keeps_the_old_one() {
    let (mut e, socket) = ready_with_socket();
    let place = moving(&mut e, socket);
    response(&mut e, &place, NOW + 20.0, REAL_PLACE);
    let mut reads = 0;
    while e.now < NOW + 20.0 + 10_000.0 {
        read(&mut e, NEW, "PENDING", "0");
        reads += 1;
    }
    assert!((35..45).contains(&reads), "{reads}");
    ended(
        &mut e,
        Outcome::Unknown,
        &["The old stop at 55000 was kept", "56000 may still be open"],
    );
}

/// The stop can be smaller than the position, so what is left must keep the new one.
#[test]
fn an_old_stop_that_fires_meanwhile_leaves_the_new_one_for_the_rest() {
    for refused in [true, false] {
        let (mut e, socket) = ready_with_socket();
        let cancel = clearing(&mut e, socket);
        let mut position = long_position();
        position.contracts = 15.0;
        e.store_mut().set_positions(vec![position]);
        let at = e.now;
        // ApeX refuses to cancel an order that has just ended.
        response(
            &mut e,
            &cancel,
            at,
            if refused { REFUSED } else { REAL_CANCEL },
        );
        read(&mut e, "stop", "FILLED", "10");
        let out = actions(&mut e);
        let error = failure_of(&out);
        for text in [
            "55000 was reached while it was moving",
            "56000 stays for what is left",
        ] {
            assert!(error.message.contains(text), "{}", error.message);
        }
        assert_eq!(error.protection, None);
        assert!(placements(&without_reconcile_read(http(out))).is_empty());
    }
}

#[test]
fn a_new_stop_that_closes_only_part_leaves_the_old_one_alone() {
    for status in ["CANCELED", "EXPIRED"] {
        let (mut e, socket) = ready_with_socket();
        let place = moving(&mut e, socket);
        response(&mut e, &place, NOW + 20.0, REAL_PLACE);
        // Its price was reached: working on the book proves nothing yet.
        read(&mut e, NEW, "OPEN", "3");
        read(&mut e, NEW, status, "3");
        let out = actions(&mut e);
        let error = failure_of(&out);
        for text in [
            "old stop at 55000 is still in place",
            "closed only part of it",
        ] {
            assert!(error.message.contains(text), "{}", error.message);
        }
        assert!(placements(&without_reconcile_read(http(out))).is_empty());
    }
}

#[test]
fn an_old_stop_apex_will_not_cancel_is_named_as_open() {
    let (mut e, socket) = ready_with_socket();
    let cancel = clearing(&mut e, socket);
    let at = e.now;
    response(&mut e, &cancel, at, REFUSED);
    read(&mut e, "stop", "UNTRIGGERED", "0");
    let out = actions(&mut e);
    let message = failure_of(&out).message;
    for text in [
        "stop at 56000 is open",
        "55000: it was not cancelled, so it is still open too",
    ] {
        assert!(message.contains(text), "{message}");
    }
    assert!(!message.contains("may still be open"), "{message}");
    assert!(e.store().order("stop").is_some());
    assert!(placements(&without_reconcile_read(http(out))).is_empty());
}

#[test]
fn a_new_stop_that_reached_its_price_at_once_still_replaces_the_old_one() {
    let (mut e, socket) = ready_with_socket();
    let place = moving(&mut e, socket);
    response(&mut e, &place, NOW + 20.0, REAL_PLACE);
    read(&mut e, NEW, "FILLED", "10");
    cancel_of(&mut e, "stop");
}

/// The account stream can say how the new stop ended before the old one's cancel leaves.
#[test]
fn the_stream_and_the_read_judge_the_new_stop_alike() {
    for (status, filled, cancels) in [
        ("FILLED", "10", true),
        ("CANCELED", "3", false),
        // Its price was reached, and it can still end unfilled.
        ("OPEN", "0", false),
        ("OPEN", "3", false),
    ] {
        let (mut e, socket) = ready_with_socket();
        let place = moving(&mut e, socket);
        response(&mut e, &place, NOW + 20.0, REAL_PLACE);
        let (timer, at) = (actions(&mut e).into_iter())
            .filter_map(|action| match action {
                Action::SetTimer { timer, at_ms } => Some((timer, at_ms)),
                _ => None,
            })
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .unwrap();
        e.handle(at, Event::TimerFired { timer });
        let waits = without_reconcile_read(requests(&mut e)).remove(0);
        let row = streamed(NEW, status, filled, at);
        ws(&mut e, socket, at, &row);
        // The read was answered before the stop ended.
        response(&mut e, &waits, at, &order_answer(NEW, "UNTRIGGERED"));
        let out = actions(&mut e);
        let sent = http(out.clone())
            .iter()
            .any(|r| r.url.ends_with("/v3/delete-order"));
        assert_eq!(sent, cancels, "{status}");
        if !cancels {
            assert!(
                failure_of(&out)
                    .message
                    .contains("the old one at 55000 was kept")
            );
        }
    }
}

/// Once the old stop's cancel is out, the new one can still end: then nobody may hear that a stop is left.
#[test]
fn a_new_stop_that_ends_during_the_cancel_is_told() {
    let none_left = "may have no stop";
    for (new, old, filled, texts) in [
        ("FILLED", "FILLED", "10", ["has ended too", none_left]),
        ("CANCELED", "FILLED", "10", ["has ended too", none_left]),
        ("CANCELED", "CANCELED", "0", ["ended meanwhile", none_left]),
        // The old one closed part of its size before it ended; the new one stays.
        (
            "UNTRIGGERED",
            "CANCELED",
            "4",
            ["was reached", "56000 stays for what is left"],
        ),
    ] {
        let (mut e, socket) = ready_with_socket();
        let cancel = clearing(&mut e, socket);
        let at = e.now;
        let whole = if new == "FILLED" { "10" } else { "0" };
        ws(&mut e, socket, at, &streamed(NEW, new, whole, at));
        response(&mut e, &cancel, at, REAL_CANCEL);
        read(&mut e, "stop", old, filled);
        let message = failure_of(&actions(&mut e)).message;
        for text in texts {
            assert!(message.contains(text), "{new}/{old}: {message}");
        }
    }
}

#[test]
fn an_old_stop_that_is_gone_is_not_called_in_place() {
    let (mut e, socket) = ready_with_socket();
    let place = moving(&mut e, socket);
    e.store_mut().remove_orders(&["stop"]);
    response(&mut e, &place, NOW + 20.0, REFUSED);
    let message = failure_of(&actions(&mut e)).message;
    assert!(message.contains("55000 is no longer listed"), "{message}");
    assert!(!message.contains("still in place"), "{message}");
}
