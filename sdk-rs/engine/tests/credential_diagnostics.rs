#![cfg(not(target_arch = "wasm32"))]

use safe_cex_engine::{SocketSpec, VenueError};

#[test]
fn credential_fields_never_reach_socket_debug() {
    let key = concat!("fixture-", "key");
    let socket = SocketSpec::new(format!("wss://venue.invalid/private?api_key={key}"))
        .headers(vec![("X-API-KEY", key.into())]);
    assert!(
        !format!("{socket:?}").contains(key),
        "credential reached socket Debug"
    );
}

#[test]
fn credential_fields_never_reach_error_formatting() {
    let key = concat!("fixture-", "key");
    let error = VenueError::new(format!(
        "GET https://venue.invalid/order?api_key={key} secret={key}"
    ));
    for text in [format!("{error:?}"), error.to_string()] {
        assert!(!text.contains(key), "credential reached error formatting");
    }
    assert!(
        error.message.contains(key),
        "live error data stays available to its owner"
    );
}

#[test]
fn a_signature_header_loses_its_value() {
    let said = "refused ACCESS-SIGN=made/up+value= for this order";
    assert_eq!(
        safe_cex_engine::diagnostic::scrub_text(said),
        "refused ACCESS-SIGN=[redacted] for this order"
    );
}

#[test]
fn a_venue_reason_is_one_short_clean_line() {
    let page =
        "<html>\r\n<head><title>502 Bad Gateway</title></head>\r\n<body>made-up</body>\r\n</html>";
    for (said, shown) in [
        ("Request IP mismatch", "Request IP mismatch"),
        ("  bad key,\r\n\ttry\nagain \n", "bad key, try again"),
        (page, "an HTML page"),
        ("<!DOCTYPE html>\n<title>403</title>", "an HTML page"),
        ("502 <HTML><body>made-up</body>", "an HTML page"),
        (
            "refused ACCESS-SIGN=made-up",
            "refused ACCESS-SIGN=[redacted]",
        ),
        ("", ""),
    ] {
        assert_eq!(safe_cex_engine::diagnostic::venue_reason(said), shown);
    }
    let long = "a word ".repeat(100);
    let cut = safe_cex_engine::diagnostic::venue_reason(&long);
    assert!(cut.ends_with(" word") || cut.ends_with(" a"), "{cut}");
    assert!((190..=200).contains(&cut.chars().count()), "{cut}");
    assert_eq!(
        safe_cex_engine::diagnostic::bracketed("bad key"),
        " (bad key)"
    );
    assert_eq!(safe_cex_engine::diagnostic::bracketed(""), "");
}

#[test]
fn credential_fields_with_quotes_or_nested_values_are_redacted() {
    let secret = concat!("fixture-", "quoted afterspace");
    for message in [
        format!(r#"passphrase="{secret}" refused"#),
        format!(r#"passphrase=" {secret}" refused"#),
        format!(r#"request failed: {{\"passphrase\":\"{secret}\"}}"#),
        format!(r#"passphrase="alpha\" {secret}" refused"#),
        format!(r#"request failed: {{\"passphrase\":\"alpha\\\" {secret}\"}}"#),
        format!("{{\"passphrase\":\n\"{secret}\",broken}}"),
        format!(r#"{{"\u0073ecret":"{secret}",broken}}"#),
        format!(r#"request failed: {{"\u0073ecret":"{secret}"}}"#),
        format!(
            "request failed: %7B%22secret%22%3A%22{}%22%7D",
            secret.replace(' ', "%20")
        ),
        format!("request failed: {{&quot;secret&quot;:&quot;{secret}&quot;}}"),
        format!("request failed: secret%3D{}", secret.replace(' ', "%20")),
        "passphrase=alpha,afterspace;tail refused".into(),
        "private-key=afterspace signing-key=afterspace listenKey=afterspace".into(),
        format!(
            "GET https://venue.invalid/path?passphrase=alpha,{}",
            secret.replace(' ', "%20")
        ),
        format!(
            "GET https://alpha:{}@venue.invalid/path",
            secret.replace(' ', "%20")
        ),
        "GET HTTPS://alpha:afterspace@venue.invalid/path".into(),
        serde_json::json!({"passphrase":secret}).to_string(),
        serde_json::json!({"secret":{"value":secret}}).to_string(),
        serde_json::json!({"message":serde_json::json!({"passphrase":secret}).to_string()})
            .to_string(),
    ] {
        let error = VenueError::new(message);
        assert!(
            !error.to_string().contains(secret) && !error.to_string().contains("afterspace"),
            "credential fragment reached formatted diagnostic"
        );
    }
}

#[test]
fn credential_fields_never_reach_response_debug() {
    let key = concat!("fixture-", "response-key");
    let response = safe_cex_engine::Response {
        status: 401,
        headers: key,
        body: key,
    };
    assert!(
        !format!("{response:?}").contains(key),
        "credential reached response Debug"
    );
}

#[test]
fn credential_redaction_keeps_legacy_order_reconciliation_ids() {
    let ids = [
        "01234567-89ab-cdef-0123-456789abcdef".into(),
        "012345678901234567890123456789012345".into(),
        "0x0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(),
    ];
    let error = VenueError::new("api_key=fixture-key").partial_ids(&ids);
    let text = safe_cex_engine::diagnostic::scrub(&error.legacy_text());
    let detail: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(detail["partialOrderIds"], serde_json::json!(ids));
    assert!(!text.contains("fixture-key"));
}

#[test]
fn signer_correlation_keeps_null_hash_and_numeric_counts() {
    let record = serde_json::json!({
        "event":"sign.response_unmatched", "request_id_hash":null,
        "socket_id":42, "socket_age_ms":123, "unmatched_count":7,
        "coalesced_count":6, "summary":true,
    });
    let clean = safe_cex_engine::diagnostic::scrub(&record.to_string());
    let clean: serde_json::Value = serde_json::from_str(&clean).unwrap();
    assert_eq!(clean, record);
}

#[test]
fn admission_correlation_keeps_only_validated_attempt_ids_in_its_event() {
    let attempt = "0123456789abcdef0123456789abcdef";
    for id in [serde_json::json!(attempt), serde_json::Value::Null] {
        let record = serde_json::json!({
            "event":"hosted.admission_refused", "attempt_id":id,
            "venue":"bybit", "kind":"unverified", "stage":"private_read",
            "transient":false, "error_kind":"authInvalid", "venue_code":10003,
        });
        let clean = safe_cex_engine::diagnostic::scrub(&record.to_string());
        let clean: serde_json::Value = serde_json::from_str(&clean).unwrap();
        assert_eq!(clean, record);
    }
    for record in [
        serde_json::json!({"event":"other", "attempt_id":attempt}),
        serde_json::json!({"nested":{"event":"hosted.admission_refused", "attempt_id":attempt}}),
        serde_json::json!({"event":"hosted.admission_refused", "attempt_id":"f".repeat(64)}),
        serde_json::json!({"event":"hosted.admission_refused", "attempt_id":"secret=fixture-secret"}),
    ] {
        let clean = safe_cex_engine::diagnostic::scrub(&record.to_string());
        assert!(!clean.contains(attempt));
        assert!(!clean.contains(&"f".repeat(64)));
        assert!(!clean.contains("fixture-secret"));
    }
}

/// The message and the exchange's text as a host gets them.
fn sent(message: &str, venue: &str) -> (String, String) {
    let error = VenueError::new(message)
        .outcome(safe_cex_engine::Outcome::Unknown)
        .venue_code("50004")
        .venue_message(venue);
    let wire = serde_json::to_value(&error).unwrap();
    assert_eq!(wire["venueCode"], "50004");
    assert_eq!(wire["outcome"], "unknown");
    assert_eq!(wire["message"], error.host_text());
    let text = |key: &str| wire[key].as_str().unwrap().to_owned();
    (text("message"), text("venueMessage"))
}

#[test]
fn an_error_is_sent_with_its_text_cleaned() {
    let echoed = "Bad request GET https://venue.example/order?symbol=ABC&signature=madeupsig \
                  Authorization: Bearer madeuptoken";
    let clean =
        "Bad request GET https://venue.example/order?[redacted] Authorization: Bearer [redacted]";
    let (message, venue) = sent(
        &format!("{echoed} (50004). Check your open orders before trying again."),
        echoed,
    );
    assert_eq!(
        message,
        format!("{clean} (50004). Check your open orders before trying again.")
    );
    assert_eq!(venue, clean);
    let refusal = "Order price is too far from the mark price (limit 5%).";
    assert_eq!(sent(refusal, refusal), (refusal.into(), refusal.into()));

    // Both texts of a partial batch, and the IDs its fields carry.
    let id = "01234567-89ab-cdef-0123-456789abcdef".to_owned();
    let error =
        VenueError::new(format!("{echoed} for {id}")).partial(std::slice::from_ref(&id), 2, 1);
    let legacy: serde_json::Value = serde_json::from_str(&error.host_text()).unwrap();
    assert_eq!(legacy["message"], format!("{clean} for [redacted]"));
    assert_eq!(
        legacy["message"],
        serde_json::to_value(&error).unwrap()["message"]
    );
    assert_eq!(legacy["partialOrderIds"], serde_json::json!([id]));
}

#[test]
fn an_encoded_word_leaves_the_message_whole() {
    let tail = "Your order may still be open. Check your open orders before trying again.";
    for word in [
        "a\\u0062madeup",
        "%7Bmadeup%7D",
        "x&quot;madeup&quot;y",
        "\\madeup",
    ] {
        for (text, clean) in [
            (
                format!("{word} was refused. {tail}"),
                format!("was refused. {tail}"),
            ),
            (
                format!("The order {word} was refused. {tail}"),
                format!("The order was refused. {tail}"),
            ),
            (format!("{tail} Refused {word}"), format!("{tail} Refused")),
        ] {
            assert_eq!(sent(&text, "").0, clean, "{text}");
        }
    }
    // The value an encoded word opens goes with it.
    for opened in [
        r#"{"\u0073ecret":"madeup afterspace"}"#,
        "s\\u0065cret= afterspace",
        "secret%3D afterspace",
    ] {
        assert_eq!(
            sent(&format!("Refused: {opened} {tail}"), "").0,
            format!("Refused: {tail}"),
            "{opened}"
        );
    }
}

#[test]
fn text_is_one_line_and_only_the_exchanges_own_is_bounded() {
    let (message, venue) = sent(
        "Refused\r\n by\u{7} the\u{202e} ex\u{200b}change\u{1b}[31m",
        "Refused\n\tby \u{2066}it\u{0}",
    );
    assert_eq!(message, "Refused by the exchange[31m");
    assert_eq!(venue, "Refused by it");
    // A hidden character inside a name does not hide the name.
    assert_eq!(
        sent("sig\u{200b}nature=madeup", "").0,
        "signature=[redacted]"
    );

    let entries = "12345, ".repeat(100);
    let long = format!(
        "Entries {entries}and more may still be open. Check your open orders before trying again."
    );
    let (message, venue) = sent(&long, &"né ".repeat(400));
    assert_eq!(message, long);
    assert!(venue.chars().count() <= 200, "{venue}");
    assert!(venue.ends_with("né"), "{venue}");
}

#[test]
fn cleaning_twice_is_cleaning_once() {
    use safe_cex_engine::diagnostic::{clean_message, scrub, scrub_text, venue_reason};
    let run = "madeup0Run".repeat(5);
    let mut samples: Vec<String> = [
        "signature=madeup",
        "signature: madeup and more",
        "Authorization: Bearer madeup",
        "Authorization: Bearer madeup madeup",
        "token: {\"a\":1} left",
        "\"token\":\"made up\", next",
        "\"token\":\"made up",
        "GET https://user:madeup@venue.example/a?b=c#d end",
        "[10001] Order refused",
        "[\"a\"]",
        "{\"msg\":\"signature=madeup\",\"secret\":1}",
        "{\"msg\":\"a\\\\b\",\"data\":\"{\\\"a\\\":1}\"}",
        "bad \\ word",
        "50%25 word",
        "a &amp; b",
        "-----BEGIN PRIVATE KEY-----",
        " spaced \n text ",
        "",
    ]
    .map(String::from)
    .into();
    samples.push(format!("order {run} and /{run}/x="));
    samples.push(format!("token={run}"));
    // The bound falls on every part of a mark.
    samples.extend((170..=200).map(|n| {
        format!(
            "{} token={run} tail",
            "a ".repeat(n / 2) + &"b".repeat(n % 2)
        )
    }));
    samples.extend((180..=200).map(|n| format!("{}\"token\":\"{run}\"", ".".repeat(n))));
    let warnings = [
        "",
        " Check your open orders before trying again.",
        " It may still be open. Check your open orders before trying again.",
    ];
    for sample in &samples {
        for warning in warnings {
            let text = if warning.is_empty() {
                sample.clone()
            } else {
                format!("{sample}.{warning}")
            };
            let message = clean_message(&text);
            assert_eq!(clean_message(&message), message, "{text}");
            if !message.starts_with('{') {
                assert_eq!(scrub(&message), message, "{text}");
            }
            // An unclosed quote takes the words up to the closing action.
            let kept = if sample.ends_with("made up") {
                warning.rsplit(". ").next().unwrap()
            } else {
                warning
            };
            assert!(
                message.ends_with(kept.trim()) || text.contains("PRIVATE KEY"),
                "{text}: {message}"
            );
            for clean in [venue_reason, scrub_text, scrub] {
                let once = clean(&text);
                assert_eq!(clean(&once), once, "{text}");
            }
        }
    }
    for warning in &warnings[1..] {
        let text = format!("Authorization: Bearer madeup (50004).{warning}");
        assert_eq!(
            clean_message(&text),
            format!("Authorization: Bearer [redacted] (50004).{warning}")
        );
    }
}

#[test]
fn a_reason_stays_readable_after_cleaning() {
    use safe_cex_engine::diagnostic::{clean_message, scrub, scrub_text, venue_reason};
    for reason in [
        "expired",
        "Invalid signature (10003). Check your key",
        "IP isn’t allowed",
        "expired. Check your key",
    ] {
        let text = format!("BingX refused the API key: {reason}");
        for clean in [clean_message, venue_reason, scrub_text, scrub] {
            assert_eq!(clean(&text), text);
        }
    }
    for value in [
        "madeup1madeup2madeup3",
        "madeupmadeupmadeup",
        "123456789012345678",
        "madeup1",
        "123456",
        "madeup",
        "expired-madeup",
        "\"madeup\"",
    ] {
        let text = format!("BingX refused the API key: {value} is not valid");
        for clean in [clean_message, venue_reason, scrub_text, scrub] {
            let cleaned = clean(&text);
            assert!(!cleaned.contains(value.trim_matches('"')), "{cleaned}");
            assert!(cleaned.ends_with("is not valid"), "{cleaned}");
            assert_eq!(clean(&cleaned), cleaned);
        }
    }
    // Only a sentence's "key:" gives a reason; every other label still loses its value.
    for text in [
        "api_key: madeup",
        "key=madeup",
        "key:madeup",
        "secret: madeup",
    ] {
        assert!(!clean_message(text).contains("madeup"), "{text}");
    }
}

#[test]
fn an_endpoint_stays_readable_and_a_key_shaped_run_does_not() {
    use safe_cex_engine::diagnostic::{clean_message, scrub, scrub_text, venue_reason};
    for clean in [clean_message, venue_reason, scrub_text, scrub] {
        let text = "Read failed: /api/v2/position/getPositionMode; HTTP=401";
        assert_eq!(clean(text), text);
        for run in [
            "/madeUp/madeUp7/madeUp/madeUp/madeUp",
            "madeUp/v2/madeUp/madeUp/madeUp/madeUp",
        ] {
            assert_eq!(
                clean(&format!("Read failed: {run}; ")).trim(),
                "Read failed: [redacted];"
            );
        }
    }
}
