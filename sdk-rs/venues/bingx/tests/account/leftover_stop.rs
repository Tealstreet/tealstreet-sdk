//! BingX answers "symbol not exist" (109425) to the cancel of a stop left over from a closed
//! position (TEALSTREET-NEXT-FK9). Only a fresh read makes that cancel done.
use super::*;

const STOP: &str = "77";
/// The account's own order reads name no symbol.
const LIST: &str = "/trade/openOrders?symbol=BTC-USDT";
const REFUSED: &str = r#"{"code":109425,"msg":"symbol not exist","data":{}}"#;
const NONE_OPEN: &str = r#"{"code":0,"data":{"orders":[]}}"#;
const COMMAND: u32 = 991;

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
fn unconfirmed(mut h: Harness, case: &str) {
    assert!(!ended(&h), "{case}: a read is tried again first");
    h.fire_at(h.now + safe_cex_engine::gone_order::GONE_BOUND_MS);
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
    assert_eq!(
        h.engine.store().order(STOP).unwrap().status,
        OrderStatus::Open
    );
}

#[test]
fn it_is_done_once_the_open_orders_do_not_list_the_stop() {
    let gone = [
        own_row("CANCELLED"),
        r#"{"code":80016,"msg":"order does not exist"}"#.to_owned(),
        r#"{"code":109421,"msg":"order not exist"}"#.to_owned(),
        REFUSED.to_owned(),
    ];
    let other = open(&[order("78", "STOP_MARKET", "NEW")]);
    for kind in ["STOP_MARKET", "TAKE_PROFIT_MARKET"] {
        for (own, list) in gone.iter().zip([NONE_OPEN, &other, NONE_OPEN, NONE_OPEN]) {
            let mut h = refused(kind, REFUSED);
            assert!(!ended(&h), "the refusal alone proves nothing");
            let read = h.take(LIST);
            h.reply(read.id, 200, list);
            assert!(!ended(&h), "it may have filled");
            let read = h.take("/trade/order");
            assert_eq!(read.method, Method::Get);
            assert!(read.url.contains("orderId=77"), "{}", read.url);
            h.reply(read.id, 200, own);
            assert!(
                matches!(h.done.as_slice(), [(COMMAND, Ok(_))]),
                "{own}: {:?}",
                h.done
            );
        }
    }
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
