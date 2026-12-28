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

fn released(writes: &mut crate::request_context::CommandWrites, id: u64) {
    writes.register(crate::RequestId(id), id).unwrap();
    writes.released(crate::RequestId(id)).unwrap();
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
    for code in ["200000", "ok", "SUCCESS"] {
        assert_eq!(
            presented(unknown().venue_code(code).venue_message("no order ID")).message,
            "We couldn’t confirm this change: no order ID. Check your open orders before trying again."
        );
    }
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
    let prefixed = presented(unknown().venue_message("OKX HTTP 502: <html>bad gateway</html>"));
    assert_eq!(
        prefixed.message,
        "We couldn’t confirm this change: OKX HTTP 502. Check your open orders before trying again."
    );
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

/// Both ways the exchange's text is kept: from a reply body, and from a replaced message.
#[test]
fn exchange_text_is_cleaned_before_it_is_kept() {
    use crate::RequestId;
    use crate::request_context::CommandWrites;
    let from_body = |text: &str| {
        let mut writes = CommandWrites::new(1).unwrap();
        let mut plan = WritePlan::new(vec![Element {
            index: 0,
            client_order_id: None,
            role: None,
        }]);
        released(&mut writes, 1);
        plan.record(0, waiting()).unwrap();
        let body = serde_json::json!({ "code": "7", "msg": text }).to_string();
        writes
            .unproven_result(RequestId(1), 503, |evidence| {
                evidence.write_plan(&plan);
                evidence.common_body(&body);
            })
            .unwrap();
        writes.failed_attempt_error(RequestId(1)).unwrap()
    };
    let from_message = |text: &str| {
        VenueError::new(text)
            .outcome(Outcome::Unknown)
            .unconfirmed(UNKNOWN_OUTCOME_TEXT)
    };
    let echoed = "Bad request GET https://venue.example/order?symbol=ABC&signature=madeupsig \
                  Authorization: Bearer madeuptoken";
    let refusal = "Order price is too far from the mark price (limit 5%).";
    for keep in [&from_body as &dyn Fn(&str) -> VenueError, &from_message] {
        let error = keep(echoed);
        let kept = error.venue_message.as_deref().unwrap();
        assert!(kept.starts_with("Bad request GET "), "{kept}");
        for secret in ["madeupsig", "madeuptoken"] {
            assert!(!kept.contains(secret), "{kept}");
        }
        assert_eq!(keep(refusal).venue_message.as_deref(), Some(refusal));
    }
    // The leg that request answered keeps the same cleaned text.
    for text in [echoed, refusal] {
        let error = from_body(text);
        assert_eq!(leg(&error, 0).venue_message, error.venue_message);
    }
}

/// TEAL-1221 ruling: the command's facts may be another leg's reply, so a leg without its
/// own never shows them, nor their kind or cause code.
#[test]
fn a_leg_without_its_own_reply_keeps_the_plain_sentence() {
    let aggregate = unknown()
        .kind(ErrorKind::RateLimited)
        .cause_code(crate::ErrorCause::OrderGone)
        .venue_code("50011")
        .venue_message("Too many requests");
    let error = presented(with_rows(aggregate, vec![waiting(), waiting()]));
    assert!(error.message.contains("Too many requests (50011)"));
    for index in 0..2 {
        assert_eq!(*leg(&error, index), unknown());
    }
}

/// One of two requests answers 429 with a body, the other times out: only the first leg
/// names the reply, whichever ends first.
#[test]
fn a_reply_names_only_the_legs_of_its_own_request() {
    use crate::RequestId;
    use crate::request_context::{CommandWrites, WriteResult};
    let timeout = || {
        VenueError::new(UNKNOWN_OUTCOME_TEXT)
            .kind(ErrorKind::Timeout)
            .outcome(Outcome::Unknown)
    };
    let body = r#"{"code":"50011","msg":"Too many requests"}"#;
    for reply_first in [true, false] {
        let mut writes = CommandWrites::new(2).unwrap();
        let mut plan = WritePlan::new(
            (0..2)
                .map(|index| Element {
                    index,
                    client_order_id: None,
                    role: None,
                })
                .collect(),
        );
        for index in 0..2 {
            released(&mut writes, index as u64 + 1);
            plan.record(index, waiting()).unwrap();
        }
        let reply = |writes: &mut CommandWrites, plan: &mut WritePlan| {
            writes
                .unproven_result(RequestId(1), 429, |evidence| {
                    evidence.write_plan(plan);
                    evidence.common_body(body);
                })
                .unwrap();
            let mut own = writes.failed_attempt_error(RequestId(1)).unwrap();
            own.elements = None;
            plan.record(
                0,
                ElementResult::Unknown {
                    error: Box::new(own),
                },
            )
            .unwrap();
        };
        let lose = |writes: &mut CommandWrites, plan: &mut WritePlan| {
            plan.record(
                1,
                ElementResult::Unknown {
                    error: Box::new(timeout()),
                },
            )
            .unwrap();
            writes
                .result(RequestId(2), WriteResult::Failed(plan.attach(timeout())))
                .unwrap();
        };
        if reply_first {
            reply(&mut writes, &mut plan);
            lose(&mut writes, &mut plan);
        } else {
            lose(&mut writes, &mut plan);
            reply(&mut writes, &mut plan);
        }
        let error = presented(writes.fail(unknown()).unwrap());
        assert!(
            leg(&error, 0).message.contains("Too many requests (50011)"),
            "{reply_first}: {:?}",
            leg(&error, 0)
        );
        assert_eq!(*leg(&error, 1), timeout(), "{reply_first}");
    }
}

/// While another request is still out, no waiting leg may borrow this reply.
#[test]
fn a_reply_names_no_leg_while_another_request_is_out() {
    use crate::RequestId;
    use crate::request_context::CommandWrites;
    for others in [false, true] {
        let mut writes = CommandWrites::new(2).unwrap();
        released(&mut writes, 1);
        if others {
            released(&mut writes, 2);
        }
        let pending = with_rows(unknown(), vec![waiting(), waiting()]);
        let mut plan = WritePlan::new(
            pending
                .elements
                .as_ref()
                .unwrap()
                .iter()
                .map(|row| row.element.clone())
                .collect(),
        );
        for index in 0..2 {
            plan.record(index, waiting()).unwrap();
        }
        writes
            .unproven_result(RequestId(1), 503, |evidence| {
                evidence.write_plan(&plan);
                evidence.common_body(r#"{"code":"7","msg":"busy"}"#);
            })
            .unwrap();
        let error = presented(writes.failed_attempt_error(RequestId(1)).unwrap());
        assert!(error.message.contains("busy (7)"));
        for index in 0..2 {
            assert_eq!(leg(&error, index).message.contains("busy (7)"), !others);
        }
    }
}

/// "Refused" inside an unknown sentence is the exchange's word, never our verdict.
#[test]
fn a_reply_that_claims_a_result_is_quoted() {
    assert_eq!(
        presented(unknown().venue_code("-1103").venue_message("refused")).message,
        "We couldn’t confirm this change: the exchange said \"refused\" (-1103). Check your open orders before trying again."
    );
    let uncoded = unknown()
        .kind(ErrorKind::VenueUnavailable)
        .venue_message("Order failed.");
    let once = presented(uncoded);
    assert_eq!(
        once.message,
        "We couldn’t confirm this change: the exchange said \"Order failed\". Check your open orders before trying again."
    );
    assert_eq!(presented(once.clone()), once);
    // A 408 body, or a reply without a code, is still the exchange's.
    for kind in [None, Some(ErrorKind::Timeout)] {
        for said in ["order refused", "Order failed"] {
            let mut error = unknown().venue_message(said);
            error.kind = kind;
            assert_eq!(
                presented(error).message,
                format!(
                    "We couldn’t confirm this change: the exchange said \"{said}\". Check your open orders before trying again."
                )
            );
        }
    }
    // What the message said can be our own text: it is the reason, but never the exchange's words.
    for said in [
        "KuCoin Spot cancel-all failed for some symbols",
        "BloFin order refused before its reply was read",
    ] {
        let error = presented(
            VenueError::new(said)
                .outcome(Outcome::Unknown)
                .unconfirmed(UNKNOWN_OUTCOME_TEXT),
        );
        assert_eq!(
            error.message,
            format!(
                "We couldn’t confirm this change: {said}. Check your open orders before trying again."
            )
        );
        // Guidance given twice, or a leg's reason shown by its command, still quotes nobody.
        assert_eq!(
            presented(error.clone().unconfirmed(UNKNOWN_OUTCOME_TEXT)).message,
            error.message
        );
        let leg = ElementResult::Unknown {
            error: Box::new(error.clone()),
        };
        assert_eq!(
            presented(with_rows(unknown(), vec![leg])).message,
            error.message
        );
        assert_eq!(presented(error.clone()), error);
    }
    // Our own account of the status stays outside the quote.
    let status = VenueError::new("Paradex HTTP 408: order refused").outcome(Outcome::Unknown);
    assert_eq!(
        presented(status.from_reply().unconfirmed(UNKNOWN_OUTCOME_TEXT)).message,
        "We couldn’t confirm this change: Paradex HTTP 408: the exchange said \"order refused\". Check your open orders before trying again."
    );
    // Our own account of a lost connection is not the exchange's.
    let ours = presented(
        unknown()
            .kind(ErrorKind::Network)
            .venue_message("connection failed"),
    );
    assert!(ours.message.contains("change: connection failed. Check"));
}

/// The venue wrote its events before the seal; they still name the cause (TEAL-1221).
#[test]
fn queued_log_events_name_their_own_commands_cause() {
    let event = |code, message: &str, command: crate::log::Value| {
        Action::Notice(Notice::Event(crate::LogEvent {
            level: crate::Level::Warn,
            code,
            message: message.into(),
            fields: vec![("command", command)],
        }))
    };
    let own = "Phemex could not cancel late-landing orders";
    let mut actions = [
        event(OUTCOME_UNKNOWN, UNKNOWN_OUTCOME_TEXT, "grvt.7".into()),
        event(
            log_code::CHILD_LEG_FAILED,
            UNKNOWN_OUTCOME_TEXT,
            7u32.into(),
        ),
        event(OUTCOME_UNKNOWN, UNKNOWN_OUTCOME_TEXT, 8u32.into()),
        event(log_code::ORDER_REJECTED, UNKNOWN_OUTCOME_TEXT, 7u32.into()),
        event(log_code::CHILD_LEG_FAILED, own, 7u32.into()),
    ];
    for _ in 0..2 {
        log_cause(&mut actions, 7, "busy (50026)");
    }
    let named = "We couldn’t confirm this change: busy (50026). Check your open orders before trying again.";
    let expected = [
        named,
        named,
        UNKNOWN_OUTCOME_TEXT,
        UNKNOWN_OUTCOME_TEXT,
        own,
    ];
    for (action, expected) in actions.iter().zip(expected) {
        let Action::Notice(Notice::Event(event)) = action else {
            unreachable!()
        };
        assert_eq!(event.message, expected);
    }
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

/// Logs name the exchange's reason, never the client order IDs a venue adds after it.
#[test]
fn a_venues_own_wording_gives_the_log_its_reason_alone() {
    let mut worded = unknown().venue_message("no identity; reconcile client order ID 42");
    worded.message =
        "We couldn’t confirm this change: no identity. Check your open orders before trying again."
            .into();
    assert_eq!(present(&mut worded.clone()).as_deref(), Some("no identity"));
    // The message leaves them out too.
    let unworded = unknown().venue_message("no identity; reconcile client order ID 42");
    assert_eq!(presented(unworded).message, worded.message);
    worded.venue_message = None;
    worded.message = worded
        .message
        .replace("no identity", "no identity; unknown: [\"caller\"]");
    assert_eq!(present(&mut worded).as_deref(), Some("no identity"));
}

#[test]
fn a_body_no_codec_read_gives_only_a_code_that_looks_like_one() {
    for (code, kept) in [
        ("\"rate_limited\"", true),
        ("\"50026\"", true),
        ("-1003", true),
        ("\"E.10-2\"", true),
        ("\"upstream timeout\"", false),
        ("\"GET/v1?word=madeupvalue\"", false),
        ("\"0123456789abcdef0123456789abcdef\"", false),
    ] {
        let (read, text) = envelope(&format!(r#"{{"code":{code},"message":"busy"}}"#));
        assert_eq!(read.is_some(), kept, "{code}");
        assert_eq!(text.as_deref(), Some("busy"));
        let (read, _) = envelope(&format!(r#"{{"error":{code},"message":"busy"}}"#));
        assert_eq!(read.is_some(), kept && !code.starts_with('-'), "{code}");
    }
}

/// An empty text beside the exchange's code does not hide what the message said.
#[test]
fn an_empty_venue_text_takes_what_the_message_said() {
    let error = VenueError::new("Phemex 100 unlisted")
        .outcome(Outcome::Unknown)
        .venue_code("100")
        .venue_message("")
        .unconfirmed(UNKNOWN_OUTCOME_TEXT);
    assert_eq!(
        presented(error).message,
        "We couldn’t confirm this change: Phemex 100 unlisted. Check your open orders before trying again."
    );
}

/// A cause taken from the message, not from the exchange's fields, is cleaned and bounded too.
#[test]
fn a_cause_only_the_message_names_is_cleaned_for_the_log() {
    let mut error = unknown().kind(ErrorKind::Network);
    error.message = "Kraken didn’t confirm this change: connection reset signature=madeupvalue. Check your open orders before trying again.".into();
    let cause = present(&mut error).unwrap();
    assert!(cause.starts_with("connection reset"), "{cause}");
    assert!(!cause.contains("madeupvalue"), "{cause}");
    error.message = format!(
        "We couldn’t confirm this change: {}. Check your open orders before trying again.",
        "long words ".repeat(200)
    );
    assert!(present(&mut error).unwrap().chars().count() <= 161);
}

/// A whole reply body kept as the text shows its own code and text, and its quoted credential
/// fields are removed wherever the text goes.
#[test]
fn a_reply_body_kept_as_text_loses_its_quoted_credentials() {
    for body in [
        r#"{"code":"7","msg":"busy","apiKey":"madeupvalue","signature": "madeupvalue"}"#,
        r#"HTTP 503: {"code":"7","msg":"busy","data":{"secret":"madeupvalue","passphrase":"madeupvalue"}}"#,
        r#"{"code":"7","msg":"busy signature=madeupvalue","token":"madeupvalue"}"#,
    ] {
        for native in [
            unknown().venue_message(body),
            unknown().venue_message(crate::diagnostic::scrub_text(body)),
            VenueError::new(body)
                .outcome(Outcome::Unknown)
                .unconfirmed(UNKNOWN_OUTCOME_TEXT),
        ] {
            let error = presented(native);
            let sent = crate::test_support::sent_without(&error, "madeupvalue");
            assert_eq!(sent["outcome"], "unknown");
            assert!(!error.message.contains("madeupvalue"), "{}", error.message);
        }
    }
}
