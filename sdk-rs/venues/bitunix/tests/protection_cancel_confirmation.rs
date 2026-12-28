//! TEAL-919: Bitunix answers a TP/SL cancel with a typed receipt that only acknowledges the
//! request. The cancel is Applied only when TP/SL history shows that exact order CANCELED, or,
//! for a command that places nothing afterwards, SYSTEM_CANCELED. A clean `20007` answer needs
//! the same history row (TEAL-1262).
//! Anything else stays Unknown, as #11959's positive-only rule requires. History can list the
//! cancelled order late (live, TEAL-1104), so an unproven answer is read again, a few times.
mod support;
use safe_cex_engine::model::*;
use safe_cex_engine::test_support::prepared_now;
use safe_cex_engine::write_plan::ElementResult;
use safe_cex_engine::{Action, Command, Event, HttpRequest, Method, Notice, Outcome, VenueError};
use support::*;

const STOP: &str = "4810970689340136311";
/// Captured live from prod `POST /api/v1/futures/tpsl/cancel_order` (TEAL-919).
const RAW_RECEIPT: &str =
    r#"{"code":0,"data":{"orderId":"4810970689340136311","clientId":null},"msg":"Success"}"#;

fn history(id: &str, symbol: &str, status: &str) -> String {
    format!(
        r#"{{"code":0,"data":{{"total":"34","orderList":[{{"id":"{id}","positionId":"position-1","symbol":"{symbol}","base":"BTC","quote":"USDT","tpPrice":null,"tpStopType":null,"slPrice":"91000","slStopType":"MARK_PRICE","tpOrderType":null,"tpOrderPrice":null,"slOrderType":"MARKET","slOrderPrice":null,"tpQty":null,"slQty":"0.01","status":"{status}","ctime":"1766100000000","triggerTime":null}}]}},"msg":"Success"}}"#
    )
}

/// A standalone stop-loss resting at Bitunix, then a cancel of every row it shows as.
fn cancel_stop(command: u32) -> (TestEngine, Vec<String>, HttpRequest) {
    let (mut e, socket) = startup();
    event(
        &mut e,
        socket,
        &format!(
            r#"{{"ch":"tpsl","data":{{"event":"CREATE","symbol":"BTCUSDT","orderId":"{STOP}","positionId":"position-1","side":"Sell","type":"TPSL","status":"NEW","slPrice":"91000","slQty":"0.01","slStopType":"MARK_PRICE"}}}}"#
        ),
    );
    prepared_now(&mut e);
    let ids: Vec<String> = e
        .store()
        .orders()
        .iter()
        .filter(|row| row.id.starts_with(STOP) && row.status == OrderStatus::Open)
        .map(|row| row.id.clone())
        .collect();
    assert!(!ids.is_empty(), "{:?}", e.store().orders());
    e.handle(
        1.0,
        Event::Command(Command::CancelOrders {
            command,
            ids: ids.clone(),
        }),
    );
    let cancel = requests(&mut e)
        .into_iter()
        .find(|r| r.url.ends_with("/tpsl/cancel_order"))
        .expect("TP/SL cancel");
    assert!(cancel.body.as_deref().unwrap().contains(STOP));
    (e, ids, cancel)
}

fn history_read(e: &mut TestEngine) -> Option<HttpRequest> {
    requests(e)
        .into_iter()
        .find(|r| r.method == Method::Get && r.url.contains("/tpsl/get_history_orders?"))
}

/// Fires the wait before the next history read, and returns that read.
fn read_again(e: &mut TestEngine, now: &mut f64) -> Option<HttpRequest> {
    let actions = prepared_now(e);
    let timer = actions.iter().find_map(|a| match a {
        Action::SetTimer { timer, at_ms } if *at_ms == *now + 500.0 => Some(*timer),
        _ => None,
    })?;
    *now += 500.0;
    e.handle(*now, Event::TimerFired { timer });
    safe_cex_engine::test_support::prepared_actions(e, *now)
        .into_iter()
        .find_map(|a| match a {
            Action::Http(r) if r.url.contains("/tpsl/get_history_orders?") => Some(r),
            _ => None,
        })
}

fn reply_at(e: &mut TestEngine, now: f64, id: safe_cex_engine::RequestId, body: &str) {
    e.handle(
        now,
        Event::HttpResponse {
            request: id,
            response: safe_cex_engine::Response {
                status: 200,
                headers: "",
                body,
            },
        },
    );
}

fn outcome(e: &mut TestEngine, command: u32) -> (Result<String, VenueError>, Vec<Action>) {
    let actions = prepared_now(e);
    let result = actions
        .iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandDone { command: c, result }) if *c == command => {
                Some(Ok(result.clone()))
            }
            Action::Notice(Notice::CommandFailed { command: c, error }) if *c == command => {
                Some(Err(error.clone()))
            }
            _ => None,
        })
        .expect("command completion");
    (result, actions)
}

fn assert_unknown(e: &mut TestEngine, command: u32, ids: &[String]) {
    let (result, actions) = outcome(e, command);
    let error = result.expect_err("an unproven cancel never succeeds");
    assert_eq!(error.outcome, Some(Outcome::Unknown), "{error:?}");
    assert!(
        error.elements.as_ref().is_some_and(|rows| rows
            .iter()
            .all(|row| matches!(row.result, ElementResult::Unknown { .. }))),
        "{error:?}"
    );
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.method != Method::Get)),
        "an unproven cancel is never resent"
    );
    for id in ids {
        assert_ne!(e.store().order(id).unwrap().status, OrderStatus::Canceled);
    }
}

#[test]
fn raw_receipt_then_canceled_history_row_proves_the_cancel() {
    // The documented receipt omits `clientId`; the live one carries it as null.
    for receipt in [
        RAW_RECEIPT,
        r#"{"code":0,"data":{"orderId":"4810970689340136311"},"msg":"Success"}"#,
    ] {
        let (mut e, ids, cancel) = cancel_stop(1);
        reply(&mut e, cancel.id, receipt);
        let read = history_read(&mut e).expect("one TP/SL history read");
        assert!(read.url.contains("symbol=BTCUSDT"), "{}", read.url);
        reply(&mut e, read.id, &history(STOP, "BTCUSDT", "CANCELED"));
        let (result, _) = outcome(&mut e, 1);
        assert!(result.is_ok(), "{receipt}: {result:?}");
        for id in &ids {
            assert_eq!(e.store().order(id).unwrap().status, OrderStatus::Canceled);
        }
    }
}

#[test]
fn history_without_a_canceled_exact_row_stays_unknown() {
    for body in [
        // Absence is never proof.
        r#"{"code":0,"data":{"total":"0","orderList":[]},"msg":"Success"}"#.to_owned(),
        history("4810970689340136312", "BTCUSDT", "CANCELED"),
        history(STOP, "ETHUSDT", "CANCELED"),
        history(STOP, "BTCUSDT", "NEW"),
        history(STOP, "BTCUSDT", "TRIGGERED"),
        history(STOP, "BTCUSDT", "canceled"),
        // Two rows for one ID are ambiguous, even when both read CANCELED.
        history(STOP, "BTCUSDT", "CANCELED").replace(
            r#""orderList":[{"#,
            &format!(r#""orderList":[{{"id":"{STOP}","symbol":"BTCUSDT","status":"CANCELED"}},{{"#),
        ),
        // One unreadable row proves nothing.
        history(STOP, "BTCUSDT", "CANCELED").replace(r#""orderList":["#, r#""orderList":[7,"#),
        r#"{"code":10001,"msg":"Network error"}"#.to_owned(),
        r#"{"code":0,"data":[],"msg":"Success"}"#.to_owned(),
        "not json".to_owned(),
    ] {
        let (mut e, ids, cancel) = cancel_stop(2);
        reply(&mut e, cancel.id, RAW_RECEIPT);
        let mut now = 100.0;
        let mut read = history_read(&mut e).expect("a TP/SL history read");
        for _ in 0..3 {
            reply_at(&mut e, now, read.id, &body);
            read = read_again(&mut e, &mut now).expect("another history read");
        }
        reply_at(&mut e, now, read.id, &body);
        assert_unknown(&mut e, 2, &ids);
    }
}

/// Live 2026-12-23: the first history read after a cancel did not list the order yet.
#[test]
fn a_late_history_row_still_proves_the_cancel() {
    let (mut e, ids, cancel) = cancel_stop(5);
    reply(&mut e, cancel.id, RAW_RECEIPT);
    let mut now = 100.0;
    let read = history_read(&mut e).expect("a TP/SL history read");
    let older = history("4810970689340136299", "BTCUSDT", "CANCELED");
    reply_at(&mut e, now, read.id, &older);
    let read = read_again(&mut e, &mut now).expect("another history read");
    reply_at(&mut e, now, read.id, &history(STOP, "BTCUSDT", "CANCELED"));
    assert!(outcome(&mut e, 5).0.is_ok());
    for id in &ids {
        assert_eq!(e.store().order(id).unwrap().status, OrderStatus::Canceled);
    }
}

#[test]
fn unknown_or_contradictory_receipts_stay_unknown_without_a_read() {
    for receipt in [
        // Another order's receipt.
        r#"{"code":0,"data":{"orderId":"4810970689340136312","clientId":null},"msg":"Success"}"#,
        // TP/SL orders take no caller ID.
        r#"{"code":0,"data":{"orderId":"4810970689340136311","clientId":"caller"},"msg":"Success"}"#,
        // An unknown field.
        r#"{"code":0,"data":{"orderId":"4810970689340136311","clientId":null,"status":"NEW"},"msg":"Success"}"#,
        // A duplicate ID.
        r#"{"code":0,"data":{"orderId":"4810970689340136311","orderId":"4810970689340136312","clientId":null},"msg":"Success"}"#,
        r#"{"code":0,"data":{"orderId":null,"clientId":null},"msg":"Success"}"#,
    ] {
        let (mut e, ids, cancel) = cancel_stop(3);
        reply(&mut e, cancel.id, receipt);
        let actions = prepared_now(&mut e);
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, Action::Http(r) if r.url.contains("get_history_orders"))),
            "{receipt}"
        );
        let error = actions
            .iter()
            .find_map(|a| match a {
                Action::Notice(Notice::CommandFailed { command: 3, error }) => Some(error.clone()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("{receipt}: {actions:?}"));
        assert_eq!(error.outcome, Some(Outcome::Unknown), "{receipt}");
        for id in &ids {
            assert_ne!(e.store().order(id).unwrap().status, OrderStatus::Canceled);
        }
    }
}

#[test]
fn a_lost_history_read_stays_unknown() {
    let (mut e, ids, cancel) = cancel_stop(4);
    reply(&mut e, cancel.id, RAW_RECEIPT);
    let read = history_read(&mut e).expect("one TP/SL history read");
    e.handle(
        5.0,
        Event::HttpFailed {
            request: read.id,
            error: "timeout",
        },
    );
    assert_unknown(&mut e, 4, &ids);
}

/// Live: closing a position ends its TP/SL itself, so cancelling one right after answers `20007`.
#[test]
fn a_stop_already_gone_at_bitunix_counts_as_cancelled() {
    for body in [
        r#"{"code":20007,"msg":"Order not found. It may have been filled or canceled"}"#.to_owned(),
        format!(
            r#"{{"code":0,"data":{{"successList":[],"failureList":[{{"orderId":"{STOP}","errorCode":20007,"errorMsg":"Order not found"}}]}}}}"#
        ),
    ] {
        let (mut e, ids, cancel) = cancel_stop(5);
        reply(&mut e, cancel.id, &body);
        let mut actions = prepared_now(&mut e);
        // Each display leg of the one order is settled by its own read.
        for _ in &ids {
            let read = actions
                .iter()
                .find_map(|a| match a {
                    Action::Http(r) if r.url.contains("/tpsl/get_history_orders?") => {
                        Some(r.clone())
                    }
                    _ => None,
                })
                .expect("held until the TP/SL history says how it ended");
            actions.retain(|a| !matches!(a, Action::Http(r) if r.id == read.id));
            reply(
                &mut e,
                read.id,
                &history(STOP, "BTCUSDT", "SYSTEM_CANCELED"),
            );
            actions.extend(prepared_now(&mut e));
        }
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 5, .. }))),
            "{body}: {actions:?}"
        );
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, Action::Http(r) if r.method != Method::Get)),
            "nothing is sent again"
        );
        // 20007 does not say how the order ended, so an order read settles the rows.
        for id in &ids {
            assert_ne!(e.store().order(id).unwrap().status, OrderStatus::Canceled);
        }
        let timers: Vec<_> = actions
            .iter()
            .filter_map(|a| match a {
                Action::SetTimer { timer, at_ms } => Some((*timer, *at_ms)),
                _ => None,
            })
            .collect();
        for (timer, at_ms) in timers {
            e.handle(at_ms, Event::TimerFired { timer });
        }
        assert!(
            requests(&mut e)
                .iter()
                .any(|r| r.url.contains("get_pending_orders")),
            "an order read is queued"
        );
    }
}

/// A receipt whose stop then ended with its position.
#[test]
fn a_stop_its_position_close_ended_proves_the_cancel() {
    let (mut e, ids, cancel) = cancel_stop(6);
    reply(&mut e, cancel.id, RAW_RECEIPT);
    let read = history_read(&mut e).expect("one TP/SL history read");
    reply(
        &mut e,
        read.id,
        &history(STOP, "BTCUSDT", "SYSTEM_CANCELED"),
    );
    let (result, _) = outcome(&mut e, 6);
    assert!(result.is_ok(), "{result:?}");
    for id in &ids {
        assert_eq!(e.store().order(id).unwrap().status, OrderStatus::Canceled);
    }
}

/// Any other refusal, and the same code under a failed HTTP status, still fails.
#[test]
fn only_a_clean_not_found_counts_as_cancelled() {
    for (status, body, expected) in [
        (200, r#"{"code":20003,"msg":"refused"}"#, Outcome::Rejected),
        (
            503,
            r#"{"code":20007,"msg":"Order not found"}"#,
            Outcome::Unknown,
        ),
        (
            429,
            r#"{"code":20007,"msg":"Order not found"}"#,
            Outcome::Unknown,
        ),
    ] {
        let (mut e, ids, cancel) = cancel_stop(7);
        e.handle(
            5.0,
            Event::HttpResponse {
                request: cancel.id,
                response: safe_cex_engine::Response {
                    status,
                    headers: "",
                    body,
                },
            },
        );
        let (result, _) = outcome(&mut e, 7);
        assert_eq!(
            result.unwrap_err().outcome,
            Some(expected),
            "{status} {body}"
        );
        for id in &ids {
            assert_ne!(e.store().order(id).unwrap().status, OrderStatus::Canceled);
        }
    }
}
