// Rule 5 (Sam, 2026-11-20): display wording only; outcome and no-retry checks stay.
//! A Classic cancel-plan-order answered with empty success and failure lists
//! (Bitget's answer for a position TP/SL it already removed with the position)
//! reads the plan back once: a clean, complete page without it proves it gone.
mod support;
use safe_cex_engine::model::OrderStatus;
use safe_cex_engine::{Command, Event, Outcome};
use support::*;

const EMPTY_ACK: &str = r#"{"code":"00000","data":{"successList":[],"failureList":[]}}"#;
const LISTED: &str = r#"{"code":"00000","data":{"entrustedList":[{"orderId":"target","symbol":"BTCUSDT","size":"0","triggerPrice":"120","side":"buy","holdSide":"short","planType":"pos_loss","planStatus":"live"}],"endId":"target"}}"#;
const UNACKNOWLEDGED: &str = "Bitget didn’t confirm cancellation of these orders, which may still be open: BTCUSDT buy stoploss target (confirmed [], planType pos_loss). Check your open orders before trying again.";

fn ready() -> Harness {
    let mut h = Harness::classic();
    while h.requests.iter().any(|r| r.url.contains("/orders-pending")) {
        h.orders(OPEN_ORDER);
    }
    h.private_message(r#"{"arg":{"channel":"orders-algo"},"data":[{"orderId":"target","symbol":"BTCUSDT","size":"0","triggerPrice":"120","side":"buy","holdSide":"short","planType":"pos_loss","status":"live"},{"orderId":"sibling","symbol":"BTCUSDT","size":"0","triggerPrice":"80","side":"buy","holdSide":"short","planType":"pos_profit","status":"live"}]}"#);
    h
}

fn cancel(h: &mut Harness, reply: &str) {
    h.command(Command::CancelOrders {
        command: 7,
        ids: vec!["target".into()],
    });
    let request = h.take("/cancel-plan-order");
    h.reply(request.id, 200, reply);
}

/// The confirming read, with the documented pending-plan selector.
fn confirming_read(h: &mut Harness) -> safe_cex_engine::RequestId {
    let read = h.take("/orders-plan-pending?");
    assert_eq!(
        read.url,
        "https://api.bitget.com/api/v2/mix/order/orders-plan-pending?symbol=BTCUSDT&productType=usdt-futures&planType=profit_loss&orderId=target"
    );
    read.id
}

/// Answers the one history read that says how the gone plan ended.
fn answer_history(h: &mut Harness, status: &str) {
    assert!(h.done.is_empty(), "held until the plan's history");
    let read = h.take("/orders-plan-history?");
    assert_eq!(
        read.url,
        "https://api.bitget.com/api/v2/mix/order/orders-plan-history?symbol=BTCUSDT&productType=usdt-futures&planType=profit_loss&orderId=target"
    );
    h.reply(
        read.id,
        200,
        &format!(
            r#"{{"code":"00000","data":{{"entrustedList":[{{"orderId":"target","symbol":"BTCUSDT","planType":"pos_loss","planStatus":"{status}"}}],"endId":"target"}}}}"#
        ),
    );
}

/// Fires the earliest pending timer.
fn next_timer(h: &mut Harness) {
    let (timer, at) = h
        .timers
        .iter()
        .copied()
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .expect("a pending timer");
    h.timers.retain(|(t, _)| *t != timer);
    h.now = h.now.max(at);
    h.event(Event::TimerFired { timer });
}

fn result(h: &Harness) -> &Result<String, String> {
    &h.done
        .iter()
        .find(|(id, _)| *id == 7)
        .expect("command 7 answered")
        .1
}

fn absent_events(h: &Harness) -> usize {
    h.events
        .iter()
        .filter(|e| {
            e.code == "bitget.cancel.confirmed"
                && e.fields.iter().any(|(key, value)| {
                    *key == "result"
                        && matches!(value, safe_cex_engine::Value::Str(s) if s == "absent")
                })
        })
        .count()
}

#[test]
fn a_clean_page_without_the_plan_proves_it_gone() {
    for page in [
        r#"{"code":"00000","data":{"entrustedList":[],"endId":null}}"#,
        // A real Classic capture of an empty pending list.
        r#"{"code":"00000","msg":"success","requestTime":1793543514194,"data":{"entrustedList":null,"endId":null}}"#,
        r#"{"code":"00000","data":{"entrustedList":[{"orderId":"sibling","symbol":"BTCUSDT","planType":"pos_profit","planStatus":"live"}],"endId":"sibling"}}"#,
    ] {
        let mut h = ready();
        cancel(&mut h, EMPTY_ACK);
        assert!(h.done.is_empty(), "the cancel waits for its read");
        let read = confirming_read(&mut h);
        h.reply(read, 200, page);
        answer_history(&mut h, "cancelled");
        assert!(result(&h).is_ok(), "{page}: {:?}", h.done);
        assert!(h.failures.is_empty(), "{page}: {:?}", h.failures);
        assert!(
            h.engine.store().order("target").is_none(),
            "removed, not marked Canceled: {page}"
        );
        assert_eq!(
            h.engine.store().order("sibling").unwrap().status,
            OrderStatus::Open
        );
        assert_eq!(absent_events(&h), 1, "{page}");
        assert!(
            !h.requests
                .iter()
                .any(|r| r.url.contains("/cancel-plan-order")),
            "never resent"
        );
    }
}

/// Gone from the pending list covers a fired stop too, so its history decides (TEAL-1262).
#[test]
fn a_plan_that_fired_is_not_reported_cancelled() {
    let mut h = ready();
    cancel(&mut h, EMPTY_ACK);
    let read = confirming_read(&mut h);
    h.reply(
        read,
        200,
        r#"{"code":"00000","data":{"entrustedList":[],"endId":null}}"#,
    );
    answer_history(&mut h, "executed");
    let error = h.failures.last().unwrap();
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert!(
        error.message.contains("already triggered"),
        "{}",
        error.message
    );
}

#[test]
fn a_page_still_listing_the_plan_keeps_the_cancel_unknown() {
    let mut h = ready();
    cancel(&mut h, EMPTY_ACK);
    let read = confirming_read(&mut h);
    h.reply(read, 200, LISTED);
    let error = h.failures.last().unwrap();
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert_eq!(error.message, UNACKNOWLEDGED);
    assert!(result(&h).is_err());
    assert_eq!(
        h.engine.store().order("target").unwrap().status,
        OrderStatus::Open
    );
    assert_eq!(absent_events(&h), 0);
    assert!(
        !h.requests
            .iter()
            .any(|r| r.url.contains("/cancel-plan-order"))
    );
}

#[test]
fn failed_busy_malformed_or_truncated_reads_keep_the_cancel_unknown() {
    let truncated = format!(
        r#"{{"code":"00000","data":{{"entrustedList":[{}],"endId":"p99"}}}}"#,
        (0..100)
            .map(|i| format!(r#"{{"orderId":"p{i}","symbol":"BTCUSDT","planStatus":"live"}}"#))
            .collect::<Vec<_>>()
            .join(",")
    );
    for (status, page) in [
        (429, r#"{"code":"429","msg":"Too Many Requests"}"#),
        (503, "unavailable"),
        (
            200,
            r#"{"code":"40010","msg":"Request timed out","data":null}"#,
        ),
        (200, r#"{"code":"00000","data":{}}"#),
        (200, r#"{"code":"00000","data":null}"#),
        (
            200,
            r#"{"code":"00000","data":{"entrustedList":{"orderId":"target"}}}"#,
        ),
        (
            200,
            r#"{"code":"00000","data":{"entrustedList":[{"symbol":"BTCUSDT"}]}}"#,
        ),
        (200, "not json"),
        (200, truncated.as_str()),
    ] {
        let mut h = ready();
        cancel(&mut h, EMPTY_ACK);
        let read = confirming_read(&mut h);
        h.reply(read, status, page);
        let error = h.failures.last().unwrap();
        assert_eq!(error.outcome, Some(Outcome::Unknown), "{status} {page}");
        assert_eq!(error.message, UNACKNOWLEDGED, "{status} {page}");
        assert_eq!(
            h.engine.store().order("target").unwrap().status,
            OrderStatus::Open,
            "{status} {page}"
        );
        assert_eq!(absent_events(&h), 0, "{status} {page}");
        assert!(
            !h.requests
                .iter()
                .any(|r| r.url.contains("/cancel-plan-order"))
        );
    }
}

#[test]
fn a_lost_read_keeps_the_cancel_unknown() {
    let mut h = ready();
    cancel(&mut h, EMPTY_ACK);
    let mut read = confirming_read(&mut h);
    // Reads retry a lost transport; each retry is the same selector.
    while h.done.is_empty() {
        h.event(Event::HttpFailed {
            request: read,
            error: "connection reset",
        });
        while h.done.is_empty() && !h.requests.iter().any(|r| r.url.contains("orderId=target")) {
            next_timer(&mut h);
        }
        if h.done.is_empty() {
            read = confirming_read(&mut h);
        }
    }
    assert_eq!(h.failures.last().unwrap().outcome, Some(Outcome::Unknown));
    assert_eq!(
        h.engine.store().order("target").unwrap().status,
        OrderStatus::Open
    );
    assert!(
        !h.requests
            .iter()
            .any(|r| r.url.contains("/cancel-plan-order"))
    );
}

// Controls: every other answer takes the path it took before.
#[test]
fn failure_lists_coded_and_lost_cancels_never_read_the_plan_back() {
    for (status, reply, outcome) in [
        (
            200,
            r#"{"code":"00000","data":{"successList":[],"failureList":[{"orderId":"target","errorMsg":"notExistend"}]}}"#,
            Some(Outcome::Rejected),
        ),
        (
            200,
            r#"{"code":"40034","msg":"Parameter verification exception","data":null}"#,
            Some(Outcome::Rejected),
        ),
        (
            200,
            r#"{"code":"00000","data":{"orderId":"unrelated"}}"#,
            Some(Outcome::Unknown),
        ),
        (503, "unavailable", Some(Outcome::Unknown)),
    ] {
        let mut h = ready();
        h.command(Command::CancelOrders {
            command: 7,
            ids: vec!["target".into()],
        });
        let request = h.take("/cancel-plan-order");
        h.reply(request.id, status, reply);
        assert!(result(&h).is_err(), "{reply}");
        assert_eq!(h.failures.last().unwrap().outcome, outcome, "{reply}");
        assert!(
            !h.requests.iter().any(|r| r.url.contains("orderId=target")),
            "{reply}: {:?}",
            h.requests
        );
    }
    let mut h = ready();
    h.command(Command::CancelOrders {
        command: 7,
        ids: vec!["target".into()],
    });
    let request = h.take("/cancel-plan-order");
    h.event(Event::HttpFailed {
        request: request.id,
        error: "connection reset",
    });
    assert_eq!(h.failures.last().unwrap().outcome, Some(Outcome::Unknown));
    assert!(!h.requests.iter().any(|r| r.url.contains("orderId=target")));
}

#[test]
fn an_acknowledged_plan_cancel_is_unchanged() {
    let mut h = ready();
    cancel(
        &mut h,
        r#"{"code":"00000","data":{"successList":[{"orderId":"target"}],"failureList":[]}}"#,
    );
    assert!(result(&h).is_ok());
    assert_eq!(
        h.engine.store().order("target").map(|o| o.status),
        Some(OrderStatus::Canceled)
    );
    assert!(!h.requests.iter().any(|r| r.url.contains("orderId=target")));
}

// Review probes (#3202): contradictory evidence, a mode change and a loose ack.
#[test]
fn duplicate_keys_never_prove_absence() {
    for page in [
        r#"{"code":"00000","data":{"entrustedList":[{"orderId":"target"}],"entrustedList":[]}}"#,
        r#"{"code":"40010","code":"00000","data":{"entrustedList":[]}}"#,
        r#"{"code":"00000","data":{"entrustedList":[]},"data":{"entrustedList":[]}}"#,
        r#"{"code":"00000","data":{"entrustedList":[{"orderId":"target","orderId":"sibling"}]}}"#,
    ] {
        let mut h = ready();
        cancel(&mut h, EMPTY_ACK);
        let read = confirming_read(&mut h);
        h.reply(read, 200, page);
        assert!(result(&h).is_err(), "{page}: {:?}", h.done);
        assert_eq!(
            h.failures.last().unwrap().outcome,
            Some(Outcome::Unknown),
            "{page}"
        );
        assert_eq!(
            h.engine.store().order("target").unwrap().status,
            OrderStatus::Open,
            "{page}"
        );
    }
}

#[test]
fn a_mode_change_answering_the_read_never_resends_the_cancel() {
    let mut h = ready();
    cancel(&mut h, EMPTY_ACK);
    let read = confirming_read(&mut h);
    h.reply(
        read,
        200,
        r#"{"code":"40085","msg":"account upgraded","data":null}"#,
    );
    for _ in 0..10 {
        if !h
            .requests
            .iter()
            .any(|r| r.url.contains("/account/settings"))
        {
            break;
        }
        h.respond(
            "/account/settings",
            200,
            r#"{"code":"00000","data":{"holdMode":"one_way_mode"}}"#,
        );
    }
    assert!(
        !h.requests.iter().any(|r| r.url.contains("cancel")),
        "{:?}",
        h.requests.iter().map(|r| &r.url).collect::<Vec<_>>()
    );
    assert!(result(&h).is_err());
    let error = h.failures.last().unwrap();
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert_eq!(error.message, UNACKNOWLEDGED);
}

#[test]
fn only_exactly_empty_lists_enter_confirmation() {
    for ack in [
        r#"{"code":"00000","data":{"unexpected":{"orderId":"target","status":"failed"}}}"#,
        r#"{"code":"00000","data":{"successList":[],"failureList":[],"unexpected":1}}"#,
        r#"{"code":"00000","data":{"successList":[]}}"#,
        r#"{"code":"00000","data":{"failureList":[]}}"#,
        r#"{"code":"00000","data":{}}"#,
        r#"{"code":"00000","data":{"successList":[],"successList":[],"failureList":[]}}"#,
    ] {
        let mut h = ready();
        cancel(&mut h, ack);
        assert!(result(&h).is_err(), "{ack}: {:?}", h.done);
        assert_eq!(
            h.failures.last().unwrap().outcome,
            Some(Outcome::Unknown),
            "{ack}"
        );
        assert!(
            !h.requests.iter().any(|r| r.url.contains("orderId=target")),
            "{ack}"
        );
    }
}

// Review probes (#3202, second round): literal success codes and object shapes.
#[test]
fn only_the_literal_success_code_proves_absence() {
    for code in [
        r#""1e-999""#,
        r#""0e9""#,
        r#""0""#,
        r#""-0""#,
        "0",
        r#""00000.0""#,
    ] {
        let mut h = ready();
        cancel(&mut h, EMPTY_ACK);
        let read = confirming_read(&mut h);
        let body = format!(r#"{{"code":{code},"data":{{"entrustedList":[]}}}}"#);
        h.reply(read, 200, &body);
        assert!(result(&h).is_err(), "{body}: {:?}", h.done);
        assert_eq!(
            h.failures.last().unwrap().outcome,
            Some(Outcome::Unknown),
            "{body}"
        );
    }
    for code in [r#""1e-999""#, r#""0""#, "0"] {
        let mut h = ready();
        cancel(
            &mut h,
            &format!(r#"{{"code":{code},"data":{{"successList":[],"failureList":[]}}}}"#),
        );
        assert!(
            !h.requests.iter().any(|r| r.url.contains("orderId=target")),
            "{code}"
        );
    }
}

#[test]
fn non_object_pages_rows_or_acks_prove_nothing() {
    for page in [
        r#"{"code":"00000","data":[[]]}"#,
        r#"{"code":"00000","data":{"entrustedList":[["sibling"]]}}"#,
        r#"["00000",{"entrustedList":[]}]"#,
    ] {
        let mut h = ready();
        cancel(&mut h, EMPTY_ACK);
        let read = confirming_read(&mut h);
        h.reply(read, 200, page);
        assert!(result(&h).is_err(), "{page}: {:?}", h.done);
        assert_eq!(
            h.failures.last().unwrap().outcome,
            Some(Outcome::Unknown),
            "{page}"
        );
    }
    for ack in [r#"{"code":"00000","data":[[],[]]}"#, r#"["00000",[[],[]]]"#] {
        let mut h = ready();
        cancel(&mut h, ack);
        assert!(
            !h.requests.iter().any(|r| r.url.contains("orderId=target")),
            "{ack}"
        );
        assert!(result(&h).is_err(), "{ack}");
    }
}

fn unknown_events(h: &Harness) -> Vec<&safe_cex_engine::log::LogEvent> {
    h.events
        .iter()
        .filter(|e| e.code == "order.outcome_unknown")
        .collect()
}

#[test]
fn an_unproven_plan_cancel_reports_its_acknowledged_cancel_once() {
    // Every case runs before asserting, so a regression names all it breaks.
    let mut counts = Vec::new();
    for case in [
        "listed",
        "503",
        "empty-data",
        "not-json",
        "lost",
        "mode-change",
    ] {
        let mut h = ready();
        h.command(Command::CancelOrders {
            command: 7,
            ids: vec!["target".into()],
        });
        let cancel = h.take("/cancel-plan-order");
        h.reply(cancel.id, 200, EMPTY_ACK);
        let mut read = confirming_read(&mut h);
        match case {
            "listed" => h.reply(read, 200, LISTED),
            "503" => h.reply(read, 503, "unavailable"),
            "empty-data" => h.reply(read, 200, r#"{"code":"00000","data":{}}"#),
            "not-json" => h.reply(read, 200, "not json"),
            "lost" => {
                while h.done.is_empty() {
                    h.event(Event::HttpFailed {
                        request: read,
                        error: "connection reset",
                    });
                    while h.done.is_empty()
                        && !h.requests.iter().any(|r| r.url.contains("orderId=target"))
                    {
                        next_timer(&mut h);
                    }
                    if h.done.is_empty() {
                        read = confirming_read(&mut h);
                    }
                }
            }
            "mode-change" => {
                h.reply(
                    read,
                    200,
                    r#"{"code":"40085","msg":"account upgraded","data":null}"#,
                );
                while h
                    .requests
                    .iter()
                    .any(|r| r.url.contains("/account/settings"))
                {
                    h.respond(
                        "/account/settings",
                        200,
                        r#"{"code":"00000","data":{"holdMode":"one_way_mode"}}"#,
                    );
                }
            }
            _ => unreachable!(),
        }
        assert_eq!(
            h.failures.last().unwrap().outcome,
            Some(Outcome::Unknown),
            "{case}"
        );
        let events = unknown_events(&h);
        if let [event] = events.as_slice() {
            let request = cancel.id.0.to_string();
            assert!(
                event.fields.contains(&("request", request.as_str().into())),
                "{case}: {:?}",
                event.fields
            );
            assert!(
                event.fields.contains(&("status", 200u16.into())),
                "{case}: {:?}",
                event.fields
            );
        }
        counts.push((case, events.len()));
    }
    assert!(counts.iter().all(|(_, count)| *count == 1), "{counts:?}");
}

#[test]
fn a_plan_cancel_proven_gone_reports_nothing() {
    let mut h = ready();
    cancel(&mut h, EMPTY_ACK);
    let read = confirming_read(&mut h);
    h.reply(
        read,
        200,
        r#"{"code":"00000","data":{"entrustedList":[],"endId":null}}"#,
    );
    answer_history(&mut h, "cancelled");
    assert!(result(&h).is_ok());
    assert!(unknown_events(&h).is_empty(), "{:?}", h.events);
}
