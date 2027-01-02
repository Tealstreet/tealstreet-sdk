use super::*;
use crate::write_plan::{Element, WritePlan};
use crate::{UNKNOWN_HTTP_OUTCOME_TEXT, UNKNOWN_OUTCOME_TEXT};

fn unknown() -> VenueError {
    VenueError::new(UNKNOWN_OUTCOME_TEXT).outcome(Outcome::Unknown)
}

fn named(mut error: VenueError) -> String {
    let before = error.clone();
    name(&mut error);
    let message = std::mem::replace(&mut error.message, before.message.clone());
    assert_eq!(error, before, "only the message may change");
    message
}

fn with(cause: &str) -> String {
    format!("We couldn’t confirm this change: {cause}. Check your open orders before trying again.")
}

fn with_rows(error: VenueError, rows: Vec<ElementResult>) -> VenueError {
    let mut plan = WritePlan::new(
        (0..rows.len())
            .map(|index| Element {
                index,
                client_order_id: None,
                role: None,
            })
            .collect(),
    );
    for (index, row) in rows.into_iter().enumerate() {
        plan.record(index, row).unwrap();
    }
    plan.attach(error)
}

#[test]
fn an_unconfirmed_change_names_what_the_exchange_said() {
    let busy = unknown()
        .venue_code("50026")
        .venue_message("System error, please try again later.");
    let cause = "the exchange said \"System error, please try again later\" (50026)";
    assert_eq!(named(busy.clone()), with(cause));
    let mut http = busy;
    http.message = UNKNOWN_HTTP_OUTCOME_TEXT.into();
    assert_eq!(
        named(http),
        with(cause).replace("We couldn’t", "The exchange reply didn’t")
    );
    assert_eq!(
        named(unknown().venue_code("999999")),
        with("exchange code 999999")
    );
    // A text that holds its own code, and a quote inside the quote.
    assert_eq!(
        named(
            unknown()
                .venue_code("7")
                .venue_message("Code 7: \"qty\" unread")
        ),
        with("the exchange said \"Code 7: 'qty' unread\"")
    );
    // A reply without a code is still the exchange's; a lost or unread one says nothing.
    let said = |kind| {
        named(
            unknown()
                .kind(kind)
                .venue_message("Venue HTTP 429: slow down"),
        )
    };
    for kind in [ErrorKind::RateLimited, ErrorKind::Rejected] {
        let leg = ElementResult::Unknown {
            error: Box::new(unknown().kind(kind).venue_message("slow down")),
        };
        let cause = with("the exchange said \"slow down\"");
        assert_eq!(named(with_rows(unknown(), vec![leg])), cause);
    }
    assert_eq!(
        said(ErrorKind::RateLimited),
        with("the exchange said \"slow down\"")
    );
    for kind in [ErrorKind::Network, ErrorKind::Internal, ErrorKind::Timeout] {
        assert_eq!(said(kind), UNKNOWN_OUTCOME_TEXT);
    }
}

#[test]
fn every_other_message_stays_as_it_is() {
    for message in [
        crate::error::UNCONFIRMED_ORDER,
        "We couldn’t confirm this change: busy. Check your open orders before trying again.",
        "We couldn’t confirm this change. Your stop may still be open",
        "OKX target 2: other (code 1). We couldn’t confirm this change. Check your open orders before trying again.",
    ] {
        let mut error = unknown().venue_code("1").venue_message("other");
        error.message = message.into();
        assert_eq!(named(error), message);
    }
    for outcome in [None, Some(Outcome::NotSent), Some(Outcome::Rejected)] {
        let mut error = unknown().venue_code("1").venue_message("other");
        error.outcome = outcome;
        assert_eq!(named(error), UNKNOWN_OUTCOME_TEXT);
    }
    for nothing in [
        unknown(),
        unknown().venue_code("0").venue_message("success"),
        unknown().venue_code("200000").venue_message("no order ID"),
        unknown().venue_message("<html>502</html>"),
        unknown().venue_message(r#"HTTP 502: {"raw":"body"}"#),
        unknown().venue_message(UNKNOWN_HTTP_OUTCOME_TEXT),
        unknown().venue_message("  "),
        unknown().venue_message("Invalid Venue response: expected ident"),
    ] {
        assert_eq!(named(nothing), UNKNOWN_OUTCOME_TEXT);
    }
}

#[test]
fn the_exchange_text_is_cleaned_and_bounded() {
    let message = named(unknown().venue_code("7").venue_message(
        "bad request GET https://venue.example/order?signature=madeupsig apiKey=madeupkey",
    ));
    assert!(message.contains("bad request GET"), "{message}");
    assert!(!message.contains("madeup"), "{message}");
    let long = named(unknown().venue_code("7").venue_message("é ".repeat(4_000)));
    assert!(long.chars().count() < 400, "{long}");
    assert!(long.ends_with("(7). Check your open orders before trying again."));
}

#[test]
fn a_refused_order_never_explains_an_unconfirmed_one() {
    let refused = VenueError::new("no margin")
        .outcome(Outcome::Rejected)
        .venue_code("51008")
        .venue_message("no margin");
    let sibling = || ElementResult::NotSent {
        error: Some(Box::new(refused.clone())),
    };
    let lost = |error: VenueError| ElementResult::Unknown {
        error: Box::new(error),
    };
    let aggregate = || unknown().venue_code("51008").venue_message("no margin");
    assert_eq!(
        named(with_rows(aggregate(), vec![sibling(), lost(unknown())])),
        UNKNOWN_OUTCOME_TEXT
    );
    let busy = unknown().venue_code("50001").venue_message("busy");
    assert_eq!(
        named(with_rows(aggregate(), vec![sibling(), lost(busy)])),
        with("the exchange said \"busy\" (50001)")
    );
    assert_eq!(
        named(aggregate().kind(ErrorKind::InsufficientBalance)),
        UNKNOWN_OUTCOME_TEXT
    );
}

#[test]
fn a_reply_no_venue_read_gives_its_code_and_text() {
    for (body, code, text) in [
        (
            r#"{"code":"50001","msg":"busy."}"#,
            Some("50001"),
            Some("busy"),
        ),
        (
            r#"{"success":false,"code":-1000,"message":"busy"}"#,
            Some("-1000"),
            Some("busy"),
        ),
        (
            r#"{"retCode":10016,"retMsg":"busy"}"#,
            Some("10016"),
            Some("busy"),
        ),
        (
            r#"{"id":"1","error":{"code":-32603,"message":"busy"}}"#,
            Some("-32603"),
            Some("busy"),
        ),
        (
            r#"{"error":"BUSY","message":"busy"}"#,
            Some("BUSY"),
            Some("busy"),
        ),
        (r#"{"error":"busy"}"#, None, Some("busy")),
        (r#"{"code":0,"message":null,"error":null}"#, None, None),
        (
            r#"{"error":"GET /order?signature=madeup","message":"busy"}"#,
            None,
            Some("busy"),
        ),
        (r#"["50001","busy"]"#, None, None),
        ("<html>502</html>", None, None),
        ("", None, None),
    ] {
        let (read_code, read_text) = reply(body);
        assert_eq!(read_code.as_deref(), code, "{body}");
        assert_eq!(read_text.as_deref(), text, "{body}");
    }
}
