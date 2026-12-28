//! An unconfirmed BloFin write says why, in its text and its fields, and stays Unknown
//! and unsent (TEAL-1221).
#[allow(dead_code)]
mod support;

use safe_cex_engine::write_plan::ElementResult;
use safe_cex_engine::{Command, ErrorKind, Event, HttpRequest, Method, Outcome, VenueError};
use serde_json::json;
use support::*;

fn resting() -> Harness {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    for id in ["12", "13"] {
        h.ws(&format!(r#"{{"arg":{{"channel":"orders"}},"data":[{{"instId":"BTC-USDT","orderCategory":"normal","orderId":"{id}","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","price":"60000","state":"live"}}]}}"#));
    }
    h.requests.clear();
    h
}

fn cancel(h: &mut Harness) -> HttpRequest {
    h.handle(
        1.0,
        Event::Command(Command::CancelOrders {
            command: 7,
            ids: vec!["12".into(), "13".into()],
        }),
    );
    h.collect();
    h.take("cancel-batch-orders")
}

fn place(h: &mut Harness) -> HttpRequest {
    let order = json!({"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":60000});
    h.handle(
        1.0,
        Event::Command(Command::PlaceOrders {
            command: 7,
            orders: serde_json::from_value(json!([order, order])).unwrap(),
        }),
    );
    h.collect();
    h.take("batch-orders")
}

/// The one failure, Unknown, with nothing sent after its write.
fn unknown(h: &Harness) -> &VenueError {
    let [error] = h.failures.as_slice() else {
        panic!("{:?}", h.failures)
    };
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    let writes = h.requests.iter().filter(|(m, _)| *m == Method::Post);
    assert_eq!(writes.count(), 1, "never sent again");
    error
}

fn leg(error: &VenueError, index: usize) -> &VenueError {
    match &error.elements.as_ref().expect("journal")[index].result {
        ElementResult::Unknown { error } => {
            assert_eq!(error.outcome, Some(Outcome::Unknown));
            error
        }
        row => panic!("{row:?}"),
    }
}

#[test]
fn an_incomplete_cancel_reply_says_so_and_keeps_the_answered_rows_code() {
    let mut h = resting();
    let request = cancel(&mut h);
    h.respond(
        request,
        r#"{"code":"2","msg":"partially succeeded","data":[{"orderId":"12","code":"102014","msg":"cannot be canceled now"}]}"#,
    );
    let error = unknown(&h);
    assert_eq!(
        error.message,
        "We couldn’t confirm this change: BloFin’s cancel reply was incomplete. Check your open orders before trying again."
    );
    assert_eq!(error.kind, Some(ErrorKind::Internal));
    // The answered row's refusal proves nothing here, but what BloFin said about it is kept.
    let answered = leg(error, 0);
    assert_eq!(answered.venue_code.as_deref(), Some("102014"));
    assert_eq!(
        answered.venue_message.as_deref(),
        Some("cannot be canceled now")
    );
    let missing = leg(error, 1);
    assert_eq!(
        missing.message,
        "We couldn’t confirm this change: BloFin didn’t answer for this order. Check your open orders before trying again."
    );
    assert_eq!(missing.kind, Some(ErrorKind::Internal));
    assert_eq!(missing.venue_code, None, "never another order's code");
}

#[test]
fn a_leg_waiting_for_its_answer_takes_what_ended_the_command() {
    let mut h = resting();
    let request = place(&mut h);
    h.respond_status(request, 429, r#"{"code":"429","msg":"Too Many Requests"}"#);
    let error = unknown(&h);
    for error in [error, leg(error, 0), leg(error, 1)] {
        assert_eq!(error.kind, Some(ErrorKind::RateLimited));
        assert_eq!(error.venue_code.as_deref(), Some("429"));
        assert!(
            error
                .message
                .contains("confirm this change: Too Many Requests (429). Check"),
            "{}",
            error.message
        );
    }

    let mut h = resting();
    let request = place(&mut h);
    h.handle(
        2.0,
        Event::HttpFailed {
            request: request.id,
            error: "connection reset",
        },
    );
    h.collect();
    let error = unknown(&h);
    assert_eq!(error.kind, Some(ErrorKind::Network));
    assert_eq!(leg(error, 0).kind, Some(ErrorKind::Network));
    assert!(
        !leg(error, 0).message.contains("awaiting outcome"),
        "{}",
        leg(error, 0).message
    );
}

#[test]
fn an_unlisted_row_code_reaches_the_user_with_its_text() {
    let mut h = resting();
    let request = cancel(&mut h);
    h.respond(
        request,
        r#"{"code":"2","msg":"partially succeeded","data":[{"orderId":"12","code":"0","msg":"success"},{"orderId":"13","code":"999998","msg":"engine is busy"}]}"#,
    );
    let error = unknown(&h);
    for error in [error, leg(error, 1)] {
        assert_eq!(
            error.message,
            "We couldn’t confirm this change: engine is busy (999998). Check your open orders before trying again."
        );
    }
}

#[test]
fn an_unconfirmed_write_is_sent_with_blofins_text_cleaned() {
    use safe_cex_engine::test_support::sent_without;
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    let stop =
        json!({"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":1,"price":54000});
    h.handle(
        1.0,
        Event::Command(Command::PlaceOrders {
            command: 7,
            orders: serde_json::from_value(json!([stop])).unwrap(),
        }),
    );
    h.collect();
    let request = h.take("order-tpsl");
    h.respond(
        request,
        r#"{"code":"102114","msg":"already set signature=madeupvalue","data":null}"#,
    );
    let sent = sent_without(unknown(&h), "madeupvalue");
    assert_eq!(sent["venueCode"], "102114");
    assert!(sent["message"].contains("already set"));

    let mut h = resting();
    let request = place(&mut h);
    h.handle(
        2.0,
        Event::HttpFailed {
            request: request.id,
            error: "connection reset signature=madeupvalue",
        },
    );
    h.collect();
    let sent = sent_without(unknown(&h), "madeupvalue");
    assert_eq!(sent["outcome"], "unknown");
    assert!(sent["message"].as_str().contains("connection reset"));
    let logged = safe_cex_engine::test_support::logged_without(
        safe_cex_engine::test_support::log_events(&h.actions),
        "madeupvalue",
    );
    assert!(
        logged.iter().all(
            |text| text.contains("confirm this change: connection reset")
                && text.ends_with("Check your open orders before trying again.")
        ),
        "{logged:?}"
    );
}
