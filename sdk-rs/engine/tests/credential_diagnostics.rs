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
    assert_eq!(
        safe_cex_engine::diagnostic::venue_reason(&long)
            .chars()
            .count(),
        200
    );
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

/// The TypeScript cleaner runs the same cases (`diagnosticReadability.test.ts`).
#[test]
fn a_reason_loses_what_it_says_about_the_account() {
    let cases: Vec<(String, String)> = serde_json::from_str(include_str!(
        "../../../packages/service-telemetry/src/accountFactCases.json"
    ))
    .unwrap();
    for (said, shown) in cases {
        let shown = shown.replace("[REDACTED]", "[redacted]");
        let clean = safe_cex_engine::diagnostic::scrub_text(&said);
        assert_eq!(clean, shown);
        assert_eq!(safe_cex_engine::diagnostic::scrub_text(&clean), shown);
    }
}
