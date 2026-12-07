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
fn credential_fields_with_quotes_or_nested_values_are_redacted() {
    let secret = concat!("fixture-", "quoted afterspace");
    for message in [
        format!(r#"passphrase="{secret}" refused"#),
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
    let id = "01234567-89ab-cdef-0123-456789abcdef";
    let error = VenueError::new(serde_json::json!({"message":"api_key=fixture-key", "outcome":"unknown", "partialOrderIds":[id]}).to_string());
    let wire = serde_json::to_value(&error).unwrap();
    let detail: serde_json::Value =
        serde_json::from_str(wire["message"].as_str().unwrap()).unwrap();
    assert_eq!(detail["partialOrderIds"], serde_json::json!([id]));
    assert!(!wire.to_string().contains("fixture-key"));
}
