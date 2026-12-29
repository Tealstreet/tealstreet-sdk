//! BingX answers "symbol not exist" (109425) to the cancel of a stop left over from a closed
//! position (TEALSTREET-NEXT-FK9). Only a fresh read makes that cancel done.
use super::*;
use safe_cex_engine::write_plan::ElementResult;

const STOP: &str = "77";
/// The account's own order reads name no symbol.
const LIST: &str = "/trade/openOrders?symbol=BTC-USDT";
const REFUSED: &str = r#"{"code":109425,"msg":"symbol not exist","data":{}}"#;
const NONE_OPEN: &str = r#"{"code":0,"data":{"orders":[]}}"#;
const COMMAND: u32 = 991;
/// When the harness is ready, and every cancel here is sent.
const SENT: f64 = 1_000.0;

fn order(id: &str, kind: &str, status: &str) -> String {
    format!(
        r#"{{"orderId":{id},"symbol":"BTC-USDT","type":"{kind}","side":"SELL","status":"{status}","origQty":"0.1","executedQty":"0","price":"0","stopPrice":"58000","positionSide":"BOTH","reduceOnly":true}}"#
    )
}

fn open(rows: &[String]) -> String {
    format!(r#"{{"code":0,"data":{{"orders":[{}]}}}}"#, rows.join(","))
}

fn own_row(status: &str) -> String {
    let row = order(STOP, "STOP_MARKET", status);
    format!(r#"{{"code":0,"data":{{"order":{row}}}}}"#)
}

/// A resting order of this kind, whose cancel BingX refused with these words.
fn refused(kind: &str, reply: &str) -> Harness {
    let mut h = Harness::ready_with_orders(&open(&[order(STOP, kind, "NEW")]));
    assert!(h.engine.store().order(STOP).is_some());
    h.requests.clear();
    assert_eq!(h.now, SENT);
    h.event(Event::Command(Command::CancelOrders {
        command: COMMAND,
        ids: vec![STOP.into()],
    }));
    let cancel = h.take("/trade/order");
    assert_eq!(cancel.method, Method::Delete);
    h.reply(cancel.id, 200, reply);
    h
}

fn ended(h: &Harness) -> bool {
    h.done.iter().any(|(id, _)| *id == COMMAND)
}

/// Nothing more is proven before the bound: the trader reads what they read before.
fn unconfirmed(h: Harness, case: &str) {
    assert_eq!(
        h.engine.store().order(STOP).unwrap().status,
        OrderStatus::Open
    );
    not_confirmed(h, case);
}

fn not_confirmed(mut h: Harness, case: &str) {
    assert!(!ended(&h), "{case}: a read is tried again first");
    h.fire_at(SENT + safe_cex_engine::gone_order::GONE_BOUND_MS);
    let [(COMMAND, error)] = h.failures.as_slice() else {
        panic!("{case}: {:?}", h.done);
    };
    assert_eq!(
        error.outcome,
        Some(safe_cex_engine::Outcome::Unknown),
        "{case}"
    );
    assert_eq!(error.venue_code.as_deref(), Some("109425"), "{case}");
    assert_eq!(
        error.message,
        safe_cex_engine::UNKNOWN_OUTCOME_TEXT,
        "{case}"
    );
}

#[test]
fn it_is_done_once_its_own_row_says_it_was_cancelled() {
    let other = open(&[order("78", "STOP_MARKET", "NEW")]);
    for (kind, list) in [("STOP_MARKET", NONE_OPEN), ("TAKE_PROFIT_MARKET", &other)] {
        let mut h = refused(kind, REFUSED);
        assert!(!ended(&h), "the refusal alone proves nothing");
        h.respond(LIST, 200, list);
        assert!(!ended(&h), "it may have filled");
        let read = h.take("/trade/order");
        assert_eq!(read.method, Method::Get);
        assert!(read.url.contains("orderId=77"), "{}", read.url);
        h.reply(read.id, 200, &own_row("CANCELLED"));
        assert!(
            matches!(h.done.as_slice(), [(COMMAND, Ok(_))]),
            "{:?}",
            h.done
        );
    }
}

/// The stop filled, and BingX answers its own read as it answered the cancel. Nothing says that it
/// was cancelled, but it leaves the shown orders, and the position it may have changed is read.
#[test]
fn a_stop_not_open_whose_end_is_unknown_leaves_the_orders_and_reads_positions() {
    for own in [
        REFUSED,
        r#"{"code":80016,"msg":"order does not exist"}"#,
        r#"{"code":109421,"msg":"order not exist"}"#,
    ] {
        let mut h = refused("STOP_MARKET", REFUSED);
        h.requests.retain(|r| !r.url.contains(POSITIONS));
        h.respond(LIST, 200, NONE_OPEN);
        assert!(
            h.requests.iter().any(|r| r.url.contains(POSITIONS)),
            "{own}"
        );
        h.respond("/trade/order", 200, own);
        h.respond(ORDERS, 200, NONE_OPEN);
        let kept = h.engine.store().order(STOP);
        assert!(kept.is_none_or(|o| o.status != OrderStatus::Open), "{own}");
        not_confirmed(h, own);
    }
}

#[test]
fn a_lost_connection_on_either_read_proves_nothing() {
    for own_row_too in [false, true] {
        let mut h = refused("STOP_MARKET", REFUSED);
        if own_row_too {
            h.respond(LIST, 200, NONE_OPEN);
        }
        let read = h.take(if own_row_too { "/trade/order" } else { LIST });
        h.event(Event::HttpFailed {
            request: read.id,
            error: "connection lost",
        });
        // The next try answers.
        h.fire_at(h.now + 400.);
        assert!(h.requests.iter().any(|r| r.url.contains(LIST)));
        not_confirmed(h, "connection lost");
    }
}

/// Another order of the same cancel is refused, which ends the command without any read.
#[test]
fn a_refused_order_beside_it_does_not_take_its_code() {
    let rows = ["77", "78"].map(|id| order(id, "STOP_MARKET", "NEW"));
    let mut h = Harness::ready_with_orders(&open(&rows));
    h.requests.clear();
    h.event(Event::Command(Command::CancelOrders {
        command: COMMAND,
        ids: vec!["77".into(), "78".into()],
    }));
    h.respond("/trade/order", 200, REFUSED);
    let refusal = r#"{"code":101400,"msg":"not allowed","data":{}}"#;
    h.respond("/trade/order", 200, refusal);
    let [(COMMAND, error)] = h.failures.as_slice() else {
        panic!("{:?}", h.done);
    };
    let codes = error.elements.as_ref().unwrap().0.iter().map(|row| {
        let (ElementResult::Unknown { error } | ElementResult::NotSent { error: Some(error) }) =
            &row.result
        else {
            panic!("{row:?}");
        };
        error.venue_code.clone()
    });
    let codes: Vec<_> = codes.map(Option::unwrap).collect();
    assert_eq!(codes, ["109425", "101400"]);
}

#[test]
fn an_answer_after_the_wait_asks_nothing_more() {
    let mut h = refused("STOP_MARKET", REFUSED);
    let late = h.take(LIST);
    h.fire_at(h.now + safe_cex_engine::gone_order::GONE_BOUND_MS);
    assert!(ended(&h));
    h.requests.clear();
    h.reply(late.id, 200, NONE_OPEN);
    assert!(!h.requests.iter().any(|r| r.url.contains("/trade/order?")));
    assert_eq!(h.done.len(), 1);
}

/// Each order keeps its own answer, with BingX's code on the one nothing proves.
#[test]
fn several_stops_cancelled_at_once_keep_their_own_code() {
    let rows = ["77", "78"].map(|id| order(id, "STOP_MARKET", "NEW"));
    let mut h = Harness::ready_with_orders(&open(&rows));
    h.requests.clear();
    h.event(Event::Command(Command::CancelOrders {
        command: COMMAND,
        ids: vec!["77".into(), "78".into()],
    }));
    for reply in [REFUSED, REFUSED] {
        h.respond("/trade/order", 200, reply);
    }
    h.respond(LIST, 200, NONE_OPEN);
    h.respond("/trade/order", 200, &own_row("CANCELLED"));
    h.respond(LIST, 200, &open(&rows[1..]));
    h.fire_at(h.now + safe_cex_engine::gone_order::GONE_BOUND_MS);
    let [(COMMAND, error)] = h.failures.as_slice() else {
        panic!("{:?}", h.done);
    };
    assert_eq!(error.venue_code.as_deref(), Some("109425"));
    let rows = &error.elements.as_ref().unwrap().0;
    assert!(matches!(rows[0].result, ElementResult::Applied { .. }));
    let ElementResult::Unknown { error: own } = &rows[1].result else {
        panic!("{rows:?}");
    };
    assert_eq!(own.venue_code.as_deref(), Some("109425"));
    assert!(
        own.message.contains("couldn’t confirm the cancel"),
        "{}",
        own.message
    );
}

#[test]
fn a_stop_that_had_filled_is_not_reported_as_cancelled() {
    let mut h = refused("STOP_MARKET", REFUSED);
    h.respond(LIST, 200, NONE_OPEN);
    h.respond("/trade/order", 200, &own_row("FILLED"));
    let [(COMMAND, error)] = h.failures.as_slice() else {
        panic!("{:?}", h.done);
    };
    assert!(
        error.message.contains("already filled"),
        "{}",
        error.message
    );
}

#[test]
fn it_is_not_confirmed_while_the_open_orders_list_the_stop_or_cannot_be_read() {
    let listed = open(&[order(STOP, "STOP_MARKET", "NEW")]);
    for (status, list) in [
        (200, listed.as_str()),
        (200, REFUSED),
        (200, r#"{"code":0,"data":{}}"#),
        (
            200,
            r#"{"code":0,"data":{"orders":[{"symbol":"BTC-USDT"}]}}"#,
        ),
        (200, "not json"),
        (500, NONE_OPEN),
    ] {
        let mut h = refused("STOP_MARKET", REFUSED);
        h.respond(LIST, status, list);
        assert!(
            !h.requests.iter().any(|r| r.url.contains("/trade/order?")),
            "{list}"
        );
        unconfirmed(h, list);
    }
    unconfirmed(refused("STOP_MARKET", REFUSED), "no answer in time");
}

#[test]
fn an_unlisted_stop_is_not_confirmed_when_its_own_row_disagrees_or_cannot_be_read() {
    for (status, own) in [
        (200, own_row("NEW")),
        (200, r#"{"code":100500,"msg":"busy"}"#.to_owned()),
        (500, own_row("CANCELLED")),
    ] {
        let mut h = refused("STOP_MARKET", REFUSED);
        h.respond(LIST, 200, NONE_OPEN);
        h.respond("/trade/order", status, &own);
        unconfirmed(h, &own);
    }
}

#[test]
fn a_first_read_that_still_lists_the_stop_is_read_again() {
    let mut h = refused("STOP_MARKET", REFUSED);
    h.respond(LIST, 200, &open(&[order(STOP, "STOP_MARKET", "NEW")]));
    h.fire_at(h.now + 400.);
    h.respond(LIST, 200, NONE_OPEN);
    h.respond("/trade/order", 200, &own_row("CANCELLED"));
    assert!(
        matches!(h.done.as_slice(), [(COMMAND, Ok(_))]),
        "{:?}",
        h.done
    );
}

#[test]
fn any_other_order_or_code_ends_as_before() {
    let limit = refused("LIMIT", REFUSED);
    let [(COMMAND, error)] = limit.failures.as_slice() else {
        panic!("{:?}", limit.done);
    };
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
    assert_eq!(error.venue_code.as_deref(), Some("109425"));

    // BingX's own "no such order" needs only that order's row.
    let mut gone = refused("STOP_MARKET", r#"{"code":80016,"msg":"order not exist"}"#);
    gone.respond("/trade/order", 200, &own_row("CANCELLED"));
    assert!(matches!(gone.done.as_slice(), [(COMMAND, Ok(_))]));
}
