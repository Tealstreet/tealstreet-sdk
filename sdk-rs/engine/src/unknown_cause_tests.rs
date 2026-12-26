use super::*;
use crate::write_plan::{Element, WritePlan};
use crate::{ErrorKind, UNKNOWN_HTTP_OUTCOME_TEXT, UNKNOWN_OUTCOME_TEXT};

fn unknown() -> VenueError {
    VenueError::new(UNKNOWN_OUTCOME_TEXT).outcome(Outcome::Unknown)
}

fn presented(mut error: VenueError) -> VenueError {
    present(&mut error);
    error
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

fn waiting() -> ElementResult {
    ElementResult::Unknown {
        error: Box::new(unknown()),
    }
}

fn leg(error: &VenueError, index: usize) -> &VenueError {
    match &error.elements.as_ref().unwrap()[index].result {
        ElementResult::Unknown { error } | ElementResult::NotSent { error: Some(error) } => error,
        row => panic!("{row:?}"),
    }
}

#[test]
fn an_unknown_outcome_shows_the_exchange_text_and_code() {
    let native = unknown()
        .kind(ErrorKind::VenueUnavailable)
        .venue_code("50026")
        .venue_message("System error, please try again later.");
    let error = presented(native.clone());
    assert_eq!(
        error.message,
        "We couldn’t confirm this change: System error, please try again later (50026). Check your open orders before trying again."
    );
    // Only the words change.
    let mut words_undone = error.clone();
    words_undone.message = native.message.clone();
    assert_eq!(words_undone, native);
    assert_eq!(presented(error.clone()), error, "added once");

    let mut http = native;
    http.message = UNKNOWN_HTTP_OUTCOME_TEXT.into();
    assert_eq!(
        presented(http).message,
        "The exchange reply didn’t confirm this change: System error, please try again later (50026). Check your open orders before trying again."
    );
    assert_eq!(
        presented(unknown().venue_code("999999")).message,
        "We couldn’t confirm this change: exchange code 999999. Check your open orders before trying again."
    );
    // A success code is no reason, and the exchange's advice never doubles ours.
    assert_eq!(
        presented(
            unknown()
                .venue_code("0")
                .venue_message("write not proven; check Open Orders")
        )
        .message,
        "We couldn’t confirm this change: write not proven. Check your open orders before trying again."
    );
    assert_eq!(
        presented(unknown().venue_code("200")).message,
        unknown().message
    );
    // A venue's own wording gives its reason once, not our sentence inside our sentence.
    for worded in [
        "Coinbase didn’t confirm this change: response lost. Check your open orders before trying again.. We couldn’t confirm this change. Check your open orders before trying again.",
        "response lost. We couldn’t confirm this change. Check your open orders before trying again.",
    ] {
        assert_eq!(
            presented(unknown().venue_message(worded)).message,
            "We couldn’t confirm this change: response lost. Check your open orders before trying again."
        );
    }
    // A text that already carries its code does not repeat it.
    assert!(
        presented(
            unknown()
                .venue_code("50026")
                .venue_message("OKX 50026: busy")
        )
        .message
        .contains("change: OKX 50026: busy. Check")
    );
}

#[test]
fn only_an_unexplained_unknown_sentence_gains_a_cause() {
    for message in [
        crate::error::UNCONFIRMED_ORDER,
        "Your BTC stop was declined, and restoring the original wasn’t confirmed. Check your open orders before adding protection.",
        "We couldn’t confirm this change: busy. Check your open orders before trying again.",
    ] {
        let mut error = unknown().venue_code("1").venue_message("other");
        error.message = message.into();
        assert_eq!(presented(error).message, message);
    }
    // What may still be open stays, after the cause.
    let mut noted = unknown().venue_code("50026").venue_message("busy.");
    noted.message = "We couldn’t confirm this change. Your stop may still be open; check it".into();
    assert_eq!(
        presented(noted).message,
        "We couldn’t confirm this change: busy (50026). Your stop may still be open; check it"
    );
    // A message that already says what the exchange said does not say it twice.
    let mut said = unknown().venue_code("50026").venue_message("busy");
    said.message = format!("OKX target 2: busy (code 50026). {UNKNOWN_OUTCOME_TEXT}");
    assert_eq!(presented(said.clone()), said);
    for outcome in [None, Some(Outcome::NotSent), Some(Outcome::Rejected)] {
        let mut error = unknown().venue_code("1").venue_message("other");
        error.outcome = outcome;
        assert_eq!(presented(error.clone()), error);
    }
}

#[test]
fn exchange_text_is_scrubbed_bounded_and_never_a_page() {
    let error = presented(
        unknown()
            .venue_code("7")
            .venue_message("bad request apiKey=abc123 signature=deadbeef"),
    );
    assert!(
        !error.message.contains("abc123") && !error.message.contains("deadbeef"),
        "{}",
        error.message
    );
    for page in ["<html>502</html>", r#"{"raw":"body"}"#, "  "] {
        assert_eq!(
            presented(unknown().venue_message(page)).message,
            UNKNOWN_OUTCOME_TEXT,
            "{page}"
        );
    }
    // A kept reply body gives its own code and text, never the request it echoes.
    let echoed = presented(unknown().venue_message(
        r#"OKX HTTP 400: {"code":"50004","msg":"Endpoint request timeout","data":[{"clOrdId":"mine"}]}"#,
    ));
    assert_eq!(
        echoed.message,
        "We couldn’t confirm this change: Endpoint request timeout (50004). Check your open orders before trying again."
    );
    let long = presented(unknown().venue_message("é ".repeat(4_000))).message;
    assert!(long.chars().count() < 300, "{long}");
    assert!(
        long.ends_with("Check your open orders before trying again."),
        "{long}"
    );
}

#[test]
fn a_leg_waiting_for_its_answer_takes_the_commands_facts() {
    let aggregate = unknown()
        .kind(ErrorKind::Timeout)
        .venue_code("51149")
        .venue_message("Order timed out");
    let error = presented(with_rows(aggregate, vec![waiting(), waiting()]));
    for index in 0..2 {
        let leg = leg(&error, index);
        assert_eq!(leg.outcome, Some(Outcome::Unknown));
        assert_eq!(leg.kind, Some(ErrorKind::Timeout));
        assert_eq!(leg.venue_code.as_deref(), Some("51149"));
        assert!(
            leg.message.contains("Order timed out (51149)"),
            "{}",
            leg.message
        );
    }

    // A transport failure has no code, but its kind still reaches the leg.
    let error = presented(with_rows(
        unknown().kind(ErrorKind::Network),
        vec![waiting()],
    ));
    assert_eq!(leg(&error, 0).kind, Some(ErrorKind::Network));
    assert_eq!(leg(&error, 0).message, UNKNOWN_OUTCOME_TEXT);
}

#[test]
fn a_leg_never_takes_another_legs_facts_or_a_refusal() {
    let busy = unknown().venue_code("50026").venue_message("busy");
    let error = presented(with_rows(
        busy.clone(),
        vec![
            ElementResult::Unknown {
                error: Box::new(busy),
            },
            waiting(),
        ],
    ));
    assert!(leg(&error, 0).message.contains("busy (50026)"));
    assert_eq!(*leg(&error, 1), unknown());

    let refusal = VenueError::new("no margin")
        .kind(ErrorKind::InsufficientBalance)
        .outcome(Outcome::Rejected)
        .venue_code("51008")
        .venue_message("no margin");
    let refused = ElementResult::NotSent {
        error: Some(Box::new(refusal.clone())),
    };
    let mut aggregate = refusal.clone().outcome(Outcome::Unknown);
    aggregate.message = UNKNOWN_OUTCOME_TEXT.into();
    let error = presented(with_rows(aggregate.clone(), vec![refused, waiting()]));
    assert_eq!(
        error.message, UNKNOWN_OUTCOME_TEXT,
        "a refusal is not the cause"
    );
    assert_eq!(leg(&error, 0).message, refusal.message);
    assert_eq!(*leg(&error, 1), unknown());
    // Without a journal the refusal's own kind says the same.
    assert_eq!(presented(aggregate).message, UNKNOWN_OUTCOME_TEXT);
}

#[test]
fn a_command_without_a_cause_names_its_unknown_legs() {
    let row = ElementResult::Unknown {
        error: Box::new(unknown().venue_code("50026").venue_message("busy")),
    };
    let error = presented(with_rows(unknown(), vec![waiting(), row]));
    assert!(error.message.contains("busy (50026)"), "{}", error.message);
    assert_eq!(
        error.venue_code.as_deref(),
        Some("50026"),
        "the fields say what the message says"
    );
}

#[test]
fn common_error_envelopes_give_their_code_and_text() {
    for (body, code, text) in [
        (r#"{"code":"50001","msg":"down"}"#, "50001", "down"),
        (r#"{"code":429,"message":"slow"}"#, "429", "slow"),
        (r#"{"retCode":10006,"retMsg":"slow"}"#, "10006", "slow"),
        (
            r#"{"error":"rate_limited","message":"slow"}"#,
            "rate_limited",
            "slow",
        ),
        (r#"{"error":"busy"}"#, "", "busy"),
        (
            r#"{"error":{"code":-32000,"message":"busy"}}"#,
            "-32000",
            "busy",
        ),
        (r#"{"code":"00000","msg":"odd"}"#, "", "odd"),
        (r#"{"code":null,"msg":{"a":1}}"#, "", ""),
        ("<html>502 Bad Gateway</html>", "", ""),
        ("[1]", "", ""),
        ("", "", ""),
    ] {
        let (read_code, read_text) = envelope(body);
        assert_eq!(
            (read_code.unwrap_or_default(), read_text.unwrap_or_default()),
            (code.to_owned(), text.to_owned()),
            "{body}"
        );
    }
}
