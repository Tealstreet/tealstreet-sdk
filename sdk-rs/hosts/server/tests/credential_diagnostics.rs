use safe_cex_exchange_server::{
    audit,
    envelope::{AccountMsg, InitPayload},
    telemetry,
};
use serde_json::json;

const KEY: &str = concat!("fixture-", "api-key");
const SECRET: &str = concat!("fixture-", "api-secret");
const PHRASE: &str = concat!("fixture-", "passphrase");

#[test]
fn credential_fields_never_reach_envelope_debug() {
    let init = InitPayload {
        key: KEY.into(),
        passphrase: Some(PHRASE.into()),
        resume_proof: Some(SECRET.into()),
        ..Default::default()
    };
    let message = AccountMsg {
        op: "init".into(),
        data: json!({"key":KEY,"secret":SECRET,"passphrase":PHRASE}),
        account_name: None,
    };
    for debug in [format!("{init:?}"), format!("{message:?}")] {
        for credential in [KEY, SECRET, PHRASE] {
            assert!(
                !debug.contains(credential),
                "credential reached envelope Debug"
            );
        }
    }
}

#[test]
fn credential_fields_never_reach_order_audit_error_text() {
    let message = format!("api_key={KEY} secret={SECRET} passphrase={PHRASE}");
    let result = audit::result(&Err(json!({"kind":"rejected", "message":message})));
    let line = audit::line(
        &audit::Who::default(),
        "socket:1",
        &Default::default(),
        result,
    )
    .to_string();
    for credential in [KEY, SECRET, PHRASE] {
        assert!(
            !line.contains(credential),
            "credential reached serialized order audit"
        );
    }
}

#[test]
fn credential_panic_payload_never_reaches_stderr_or_sentry() {
    for sentry_enabled in [false, true] {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", "credential_panic_child", "--nocapture"])
            .env("TEALSTREET_DIAGNOSTIC_PANIC_CHILD", "1")
            .env_remove("EXCHANGE_SERVER_SENTRY_DSN")
            .env_remove("SENTRY_DSN");
        if !sentry_enabled {
            child.env("TEALSTREET_DIAGNOSTIC_PANIC_NO_SENTRY", "1");
        }
        let output = child.output().unwrap();
        assert!(output.status.success(), "panic child must catch the panic");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !stderr.contains(SECRET),
            "credential panic payload reached stderr"
        );
        assert!(
            stderr.contains("panic at "),
            "panic location must remain observable"
        );
    }
}

#[test]
fn credential_panic_child() {
    if std::env::var_os("TEALSTREET_DIAGNOSTIC_PANIC_CHILD").is_none() {
        return;
    }
    if std::env::var_os("TEALSTREET_DIAGNOSTIC_PANIC_NO_SENTRY").is_some() {
        assert!(telemetry::init_from_env().is_none());
        assert!(std::panic::catch_unwind(|| panic!("{SECRET}")).is_err());
        return;
    }
    let options = telemetry::client_options(
        "https://public@o1.ingest.us.sentry.io/2",
        Default::default(),
    )
    .unwrap();
    let events = sentry::test::with_captured_events_options(
        || {
            assert!(std::panic::catch_unwind(|| panic!("{SECRET}")).is_err());
        },
        options,
    );
    assert_eq!(events.len(), 1);
    assert!(
        !serde_json::to_string(&events).unwrap().contains(SECRET),
        "credential reached panic telemetry"
    );
}
