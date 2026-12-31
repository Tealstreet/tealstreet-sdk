//! A key the venue definitively rejects must fail startup instead of leaving
//! `start()` waiting for an account that never loads.
mod support;

use safe_cex_engine::{ErrorKind, Event, Method};
use safe_cex_venue_bybit::{Endpoints, Variant};
use support::Harness;
use support::Options;

fn private() -> Harness {
    Harness::started(Options {
        key: Some("api-key".into()),
        secret: Some("secret".into()),
        ..Options::default()
    })
}

fn with_read_key() -> Harness {
    Harness::started(Options {
        key: Some("api-key".into()),
        secret: Some("secret".into()),
        read_credentials: Some(safe_cex_engine::ReadCredentials {
            key: "read-key".into(),
            secret: "read-secret".into(),
            passphrase: None,
        }),
        ..Options::default()
    })
}

fn rejection(code: i64, message: &str) -> String {
    format!(
        r#"{{"retCode":{code},"retMsg":"{message}","result":{{}},"retExtInfo":{{}},"time":1676360412576}}"#
    )
}

#[test]
fn definitive_key_rejections_fail_startup_and_deactivate() {
    for (code, kind) in [
        (10003, ErrorKind::AuthInvalid),
        (33004, ErrorKind::AuthExpired),
    ] {
        let mut h = private();
        h.respond(
            "/v5/account/fee-rate",
            200,
            &rejection(code, "API key is invalid."),
        );
        if code == 10003 {
            h.respond(
                "/v5/user/query-api",
                200,
                &rejection(10003, "invalid on both hosts"),
            );
        }
        let [failure] = h.startup_failures.as_slice() else {
            panic!(
                "{code}: one startup failure expected, got {:?}; logs {:?}",
                h.startup_failures, h.logs
            );
        };
        assert_eq!(failure.kind, Some(kind), "{code}");
        assert_eq!(
            failure.venue_code.as_deref(),
            Some(code.to_string().as_str())
        );
        assert_eq!(
            failure.venue_message.as_deref(),
            Some("API key is invalid.")
        );
        assert_eq!(
            failure.message,
            format!("Bybit rejected the API key ({code}): API key is invalid.")
        );
        assert!(h.deactivated, "{code}");
        assert!(h.logs.contains(&failure.message), "{code}: {:?}", h.logs);
        let notice = h
            .notices
            .iter()
            .find_map(|notice| match notice {
                safe_cex_engine::Notice::Event(event) if event.message == failure.message => {
                    Some(event)
                }
                _ => None,
            })
            .expect("startup auth notice");
        assert!(
            notice
                .fields
                .contains(&("venueCode", code.to_string().into())),
            "{notice:?}"
        );
    }
}

#[test]
fn a_bad_signature_fails_only_after_the_resigned_resend() {
    let mut h = private();
    h.respond(
        "/v5/account/fee-rate",
        200,
        &rejection(10004, "error sign!"),
    );
    assert!(h.startup_failures.is_empty());
    assert!(!h.deactivated);
    h.respond(
        "/v5/account/fee-rate",
        200,
        &rejection(10004, "error sign!"),
    );
    assert_eq!(h.startup_failures.len(), 1);
    assert_eq!(h.startup_failures[0].kind, Some(ErrorKind::AuthInvalid));
    assert!(h.deactivated);
}

#[test]
fn permission_and_transient_fee_failures_keep_starting() {
    let mut h = private();
    h.respond(
        "/v5/account/fee-rate",
        200,
        &rejection(10005, "Permission denied"),
    );
    assert!(h.startup_failures.is_empty());
    assert!(!h.deactivated);
    assert!(
        h.logs.iter().any(|log| log.starts_with("Bybit fee rates:")),
        "{:?}",
        h.logs
    );

    let mut h = private();
    let fees = h.take("/v5/account/fee-rate");
    h.event(Event::HttpFailed {
        request: fees.id,
        error: "connection reset",
    });
    let mut h2 = private();
    h2.respond("/v5/account/fee-rate", 503, "Service Unavailable");
    for h in [h, h2] {
        assert!(h.startup_failures.is_empty());
        assert!(!h.deactivated);
    }
}

#[test]
fn an_ip_mismatch_fails_startup_without_deactivating_the_key() {
    let mut h = private();
    h.respond(
        "/v5/account/fee-rate",
        200,
        &rejection(
            10010,
            "Unmatched IP, please check your API key's bound IP addresses.",
        ),
    );
    assert_eq!(h.startup_failures.len(), 1);
    assert_eq!(h.startup_failures[0].kind, Some(ErrorKind::AuthPermission));
    assert!(!h.deactivated);
}

#[test]
fn a_rejected_read_only_key_is_named_and_leaves_the_trading_key_active() {
    let mut h = with_read_key();
    h.respond(
        "/v5/account/fee-rate",
        200,
        &rejection(10003, "API key is invalid."),
    );
    h.respond(
        "/v5/user/query-api",
        200,
        &rejection(10003, "invalid on both hosts"),
    );
    let [failure] = h.startup_failures.as_slice() else {
        panic!("one startup failure expected: {:?}", h.startup_failures);
    };
    assert_eq!(
        failure.message,
        "Bybit rejected the read-only API key (10003): API key is invalid."
    );
    assert!(!h.deactivated);
}

#[test]
fn a_rejected_key_is_reported_once_and_never_reread() {
    let mut h = private();
    h.respond(
        "/v5/account/fee-rate",
        200,
        &rejection(10003, "API key is invalid."),
    );
    h.respond(
        "/v5/user/query-api",
        200,
        &rejection(10003, "invalid on both hosts"),
    );
    h.respond("/v5/market/tickers", 503, "Service Unavailable");
    h.advance(60_000.0);
    assert!(
        h.has_request("/v5/market/tickers"),
        "startup retried: {:?}",
        h.paths()
    );
    assert!(!h.has_request("/v5/account/fee-rate"), "{:?}", h.paths());
    assert_eq!(h.startup_failures.len(), 1);
}

#[test]
fn trading_commands_fail_instead_of_hanging_when_options_are_invalid() {
    use safe_cex_engine::{Command, Outcome};
    // Custom endpoints are rejected for non-HyroTrader accounts, so no request can be sent.
    let mut h = Harness::started(Options {
        key: Some("api-key".into()),
        secret: Some("secret".into()),
        endpoints: Some(safe_cex_venue_bybit::Endpoints {
            rest: "https://example.invalid".into(),
            public_ws: "wss://example.invalid".into(),
            private_ws: "wss://example.invalid".into(),
        }),
        ..Options::default()
    });
    h.event(Event::Command(Command::CancelOrders {
        command: 5,
        ids: vec!["1".into()],
    }));
    assert!(h.requests.is_empty());
    assert_eq!(h.outcomes, [(5, Some(Outcome::NotSent))]);
}

const INVALID_KEY: &str = "API key is invalid.";
const LIVE_HINT: &str = "Bybit API key environment mismatch: this key is valid for Bybit Demo Trading, but this account is configured for live Bybit. Create a live Bybit API key or switch the account to Bybit Demo Trading.";
const DEMO_HINT: &str = "Bybit API key environment mismatch: this key is valid for live Bybit, but this account is configured for Bybit Demo Trading. Create a Demo Trading API key or switch the account to live Bybit.";

fn local_options() -> Options {
    Options {
        key: Some("api-key".into()),
        secret: Some("secret".into()),
        ..Options::default()
    }
}

fn rejected_fee(h: &mut Harness) {
    h.respond("/v5/account/fee-rate", 200, &rejection(10003, INVALID_KEY));
}

fn assert_original_failure(h: &Harness, read_key: bool) {
    let [failure] = h.startup_failures.as_slice() else {
        panic!("one original failure expected: {:?}", h.startup_failures);
    };
    let which = if read_key {
        "read-only API key"
    } else {
        "API key"
    };
    assert_eq!(
        failure.message,
        format!("Bybit rejected the {which} (10003): {INVALID_KEY}")
    );
    assert_eq!(failure.kind, Some(ErrorKind::AuthInvalid));
    assert_eq!(failure.venue_code.as_deref(), Some("10003"));
    assert_eq!(failure.venue_message.as_deref(), Some(INVALID_KEY));
    assert_eq!(h.deactivated, !read_key);
}

#[test]
fn environment_probe_uses_the_rejected_get_credential_and_exact_ts_hint_in_both_directions() {
    for variant in [Variant::Linear, Variant::Demo] {
        for read_key in [false, true] {
            let mut options = local_options();
            options.variant = variant;
            options.recv_window = Some(5_000);
            if read_key {
                options.read_credentials = Some(safe_cex_engine::ReadCredentials {
                    key: "read-key".into(),
                    secret: "read-secret".into(),
                    passphrase: None,
                });
            }
            let mut h = Harness::started(options);
            let original = h.take("/v5/account/fee-rate");
            h.reply(original.id, 200, &rejection(10003, INVALID_KEY));
            assert!(h.startup_failures.is_empty());
            assert!(!h.deactivated);
            let probe = h.take("/v5/user/query-api");
            assert_eq!(probe.method, Method::Get);
            assert_eq!(probe.body, None);
            assert_eq!(probe.timeout_ms, Some(2_000));
            let origin = if variant == Variant::Demo {
                "https://api.bybit.com"
            } else {
                "https://api-demo.bybit.com"
            };
            assert_eq!(probe.url, format!("{origin}/v5/user/query-api"));
            assert_eq!(
                Harness::header(&probe, "X-BAPI-API-KEY"),
                Harness::header(&original, "X-BAPI-API-KEY")
            );
            let key = if read_key { "read-key" } else { "api-key" };
            let secret = if read_key { "read-secret" } else { "secret" };
            let timestamp = Harness::header(&probe, "X-BAPI-TIMESTAMP").unwrap();
            let window = Harness::header(&probe, "X-BAPI-RECV-WINDOW").unwrap();
            assert_eq!(window, "5000");
            let signature = safe_cex_crypto::hmac_sha256(
                secret.as_bytes(),
                format!("{timestamp}{key}{window}").as_bytes(),
                safe_cex_crypto::Encoding::Hex,
            );
            assert_eq!(Harness::header(&probe, "X-BAPI-SIGN"), Some(signature));
            h.reply(
                probe.id,
                200,
                r#"{"retCode":0,"retMsg":"OK","result":{"apiKey":"must-not-log-probe-key"}}"#,
            );
            let [failure] = h.startup_failures.as_slice() else {
                panic!("one failure");
            };
            let which = if read_key {
                "read-only API key"
            } else {
                "API key"
            };
            let hint = if variant == Variant::Demo {
                DEMO_HINT
            } else {
                LIVE_HINT
            };
            assert_eq!(
                failure.message,
                format!("Bybit rejected the {which} (10003): {hint} [{INVALID_KEY}]")
            );
            assert_eq!(failure.kind, Some(ErrorKind::AuthInvalid));
            assert_eq!(failure.venue_code.as_deref(), Some("10003"));
            assert_eq!(failure.venue_message.as_deref(), Some(INVALID_KEY));
            assert_eq!(h.deactivated, !read_key);
            assert!(!h.has_request("/v5/account/fee-rate"));
            assert!(!h.has_request("/v5/user/query-api"));
            assert!(
                h.requests
                    .iter()
                    .all(|request| request.method == Method::Get)
            );
            assert!(
                !h.logs
                    .iter()
                    .any(|log| log.contains("must-not-log-probe-key") || log.contains(secret))
            );
        }
    }
}

#[test]
fn unproven_opposite_environment_answers_preserve_the_original_rejection_without_retries() {
    for (status, body) in [
        (200, r#"{"retCode":10003,"retMsg":"probe-key-echo"}"#),
        (
            200,
            r#"{"retCode":10004,"retMsg":"error sign! probe-key-echo"}"#,
        ),
        (200, r#"{"retCode":10005,"retMsg":"probe-key-echo"}"#),
        (401, r#"{"retCode":0,"retMsg":"OK"}"#),
        (403, r#"{"retCode":0,"retMsg":"OK"}"#),
        (503, "probe-key-echo"),
        (200, "{}"),
        (200, "not JSON probe-key-echo"),
    ] {
        let mut h = private();
        rejected_fee(&mut h);
        h.respond("/v5/user/query-api", status, body);
        assert_original_failure(&h, false);
        assert!(!h.has_request("/v5/user/query-api"));
        assert!(!h.has_request("/v5/account/fee-rate"));
        assert!(!h.logs.iter().any(|log| log.contains("probe-key-echo")));
    }
}

#[test]
fn noninteger_probe_codes_preserve_the_original_rejected_credential() {
    for read_key in [false, true] {
        for code in [
            "0.5",
            "-0.5",
            "0.0000000000000000001",
            "-0.0000000000000000001",
            "1e-400",
            "-1e-400",
            "0.0",
            r#""0""#,
        ] {
            let mut h = if read_key { with_read_key() } else { private() };
            rejected_fee(&mut h);
            h.respond(
                "/v5/user/query-api",
                200,
                &format!(r#"{{"retCode":{code},"retMsg":"OK"}}"#),
            );
            assert_original_failure(&h, read_key);
            assert!(!h.has_request("/v5/user/query-api"));
            assert!(!h.has_request("/v5/account/fee-rate"));
        }
    }
}

#[test]
fn probe_failure_and_timeout_finish_once_and_ignore_late_opposite_host_success() {
    for transport_failure in [false, true] {
        let mut h = with_read_key();
        rejected_fee(&mut h);
        let probe = h.take("/v5/user/query-api");
        if transport_failure {
            h.event(Event::HttpFailed {
                request: probe.id,
                error: "https://api-demo.bybit.com/key-sensitive-probe-url",
            });
        } else {
            h.advance(2_000.0);
        }
        assert_original_failure(&h, true);
        h.reply(
            probe.id,
            200,
            r#"{"retCode":0,"retMsg":"OK","result":{"apiKey":"probe-key-echo"}}"#,
        );
        h.advance(5_000.0);
        assert_original_failure(&h, true);
        assert!(!h.has_request("/v5/user/query-api"));
        assert!(!h.has_request("/v5/account/fee-rate"));
        assert!(
            !h.logs
                .iter()
                .any(|log| log.contains("sensitive-probe-url") || log.contains("probe-key-echo"))
        );
    }
}

#[test]
fn concurrent_product_fee_rejections_share_one_probe_and_one_terminal_failure() {
    let mut options = local_options();
    options.enable_inverse_markets = true;
    let mut h = Harness::started(options);
    let mut fees = Vec::new();
    while h.has_request("/v5/account/fee-rate") {
        fees.push(h.take("/v5/account/fee-rate").id);
    }
    assert_eq!(fees.len(), 2);
    for fee in fees {
        h.reply(fee, 200, &rejection(10003, INVALID_KEY));
    }
    assert!(h.startup_failures.is_empty());
    assert_eq!(
        h.requests
            .iter()
            .filter(|request| request.url.contains("/v5/user/query-api"))
            .count(),
        1
    );
    h.respond(
        "/v5/user/query-api",
        200,
        r#"{"retCode":0,"retMsg":"OK","result":{}}"#,
    );
    assert_eq!(h.startup_failures.len(), 1);
    assert!(h.startup_failures[0].message.contains(LIVE_HINT));
    h.advance(5_000.0);
    assert_eq!(h.startup_failures.len(), 1);
    assert!(!h.has_request("/v5/account/fee-rate"));
}

#[test]
fn another_definitive_failure_retires_the_probe_before_its_late_success() {
    let mut options = local_options();
    options.enable_inverse_markets = true;
    let mut h = Harness::started(options);
    rejected_fee(&mut h);
    let probe = h.take("/v5/user/query-api");
    h.respond(
        "/v5/account/fee-rate",
        200,
        &rejection(33004, "key expired"),
    );
    h.reply(probe.id, 200, r#"{"retCode":0,"retMsg":"OK","result":{}}"#);
    h.advance(2_000.0);
    assert_eq!(h.startup_failures.len(), 1);
    assert_eq!(h.startup_failures[0].kind, Some(ErrorKind::AuthExpired));
    assert_eq!(h.startup_failures[0].venue_code.as_deref(), Some("33004"));
    assert!(
        !h.startup_failures[0]
            .message
            .contains("environment mismatch")
    );
}

#[test]
fn environment_probe_never_runs_for_excluded_networks_products_or_signing_contexts() {
    let mut excluded = vec![];
    for variant in [Variant::Linear, Variant::Demo] {
        let mut options = local_options();
        options.variant = variant;
        options.testnet = true;
        excluded.push(options);
    }
    let mut options = local_options();
    options.bybit_site_id = Some("BRA_BTL".into());
    excluded.push(options);
    let mut options = local_options();
    options.remote_signing = true;
    excluded.push(options);
    let mut options = local_options();
    options.secret = Some(String::new());
    excluded.push(options);
    let mut options = local_options();
    options.public_data_only = true;
    excluded.push(options);
    excluded.push(Options::default());
    for variant in [
        Variant::Inverse,
        Variant::Spot,
        Variant::Hyrotrader,
        Variant::Linear,
    ] {
        let mut options = local_options();
        options.variant = variant;
        if matches!(variant, Variant::Hyrotrader | Variant::Linear) {
            options.endpoints = Some(Endpoints {
                rest: "https://custom.example".into(),
                public_ws: "wss://custom.example/public".into(),
                private_ws: "wss://custom.example/private".into(),
            });
        }
        excluded.push(options);
    }
    for options in excluded {
        let mut h = Harness::started(options);
        if h.has_request("/v5/account/fee-rate") {
            rejected_fee(&mut h);
        }
        assert!(!h.has_request("/v5/user/query-api"));
    }
}

/// Every error-level event's (code, message).
fn errors(h: &Harness) -> Vec<(&'static str, String)> {
    h.notices
        .iter()
        .filter_map(|notice| match notice {
            safe_cex_engine::Notice::Event(event)
                if event.level == safe_cex_engine::Level::Error =>
            {
                Some((event.code, event.message.clone()))
            }
            _ => None,
        })
        .collect()
}

const UNMATCHED_IP: &str = "Unmatched IP, please check your API key's bound IP addresses.";

#[test]
fn an_account_info_ip_refusal_fails_startup_visibly_with_the_allowlist_hint() {
    let mut h = private();
    h.respond("/v5/account/fee-rate", 200, support::FEE_RATES);
    h.respond("/v5/account/info", 200, &rejection(10010, UNMATCHED_IP));
    let [failure] = h.startup_failures.as_slice() else {
        panic!(
            "one startup failure expected: {:?}; logs {:?}",
            h.startup_failures, h.logs
        );
    };
    assert_eq!(failure.kind, Some(ErrorKind::AuthPermission));
    assert!(
        failure.message.contains("IP allowlist"),
        "{}",
        failure.message
    );
    assert!(
        failure.message.contains(UNMATCHED_IP),
        "{}",
        failure.message
    );
    assert!(
        errors(&h)
            .iter()
            .any(|(code, message)| *code == "auth.rejected" && message == &failure.message),
        "an error-level auth.rejected event is required: {:?}",
        errors(&h)
    );
    // An IP mismatch is not a dead key.
    assert!(!h.deactivated);
}

// A deployed report: a relay timeout during start read as a refused key, beside
// "market data is ready" with markets still outstanding.
#[test]
fn a_relay_timeout_on_account_info_says_so_and_claims_no_refusal() {
    let mut h = private();
    h.respond("/v5/account/fee-rate", 200, support::FEE_RATES);
    let request = h.take("/v5/account/info").id;
    h.event(Event::HttpFailed {
        request,
        error: "Relay or network request timed out",
    });
    let logged = errors(&h);
    let (_, message) = logged
        .iter()
        .find(|(_, message)| message.contains("could not read this account"))
        .unwrap_or_else(|| panic!("{:?}", h.logs));
    assert!(message.contains("timed out"), "{message}");
    for false_claim in ["rejected", "trading is unavailable", "market data is ready"] {
        assert!(!message.contains(false_claim), "{message}");
    }
}

const CLASSIC_ISOLATED: &str = r#"{"retCode":0,"retMsg":"OK","result":{"marginMode":"ISOLATED_MARGIN","unifiedMarginStatus":1}}"#;

/// The account info read got no answer, so its margin mode and type are unknown.
fn started_after_a_relay_timeout() -> Harness {
    let mut h = private();
    h.respond("/v5/account/fee-rate", 200, support::FEE_RATES);
    h.load_public();
    let request = h.take("/v5/account/info").id;
    h.event(Event::HttpFailed {
        request,
        error: "Relay or network request timed out",
    });
    h
}

/// The same start, with Bybit's servers answering an error that gives no reason.
fn started_after_a_server_error(body: &str) -> Harness {
    let mut h = private();
    h.respond("/v5/account/fee-rate", 200, support::FEE_RATES);
    h.load_public();
    h.respond("/v5/account/info", 503, body);
    h
}

const ACCOUNT_READS: [&str; 3] = [
    "/v5/account/wallet-balance",
    "/v5/order/realtime",
    "/v5/position/list",
];

fn unread_notices(h: &Harness) -> usize {
    errors(h)
        .iter()
        .filter(|(_, message)| message.contains("Bybit could not read this account"))
        .count()
}

/// An assumed mode reads the wrong wallet and settle coins, so nothing is read until it is known.
#[test]
fn nothing_of_the_account_loads_before_its_mode_is_read() {
    for mut h in [
        started_after_a_relay_timeout(),
        started_after_a_server_error("Service Unavailable"),
        started_after_a_server_error(r#"{"retCode":0,"retMsg":""}"#),
        started_after_a_server_error(r#"{"retCode":10000,"retMsg":"Server Timeout"}"#),
        started_after_a_server_error(r#"{"retCode":10016,"retMsg":"Server error"}"#),
    ] {
        for path in ACCOUNT_READS {
            assert!(!h.has_request(path), "{path}: {:?}", h.paths());
        }
        assert!(!h.has_request("/v5/account/info"));
        h.advance(5_000.0);
        for path in ACCOUNT_READS {
            assert!(!h.has_request(path), "{path}: {:?}", h.paths());
        }
        h.respond("/v5/account/info", 200, CLASSIC_ISOLATED);
        let wallet = h.take("/v5/account/wallet-balance");
        assert!(
            wallet.url.contains("accountType=CONTRACT"),
            "{}",
            wallet.url
        );
        let positions = h.take("/v5/position/list");
        assert!(
            positions.url.contains("settleCoin=USDT"),
            "{}",
            positions.url
        );
        h.advance(120_000.0);
        assert!(!h.has_request("/v5/account/info"), "{:?}", h.paths());
        assert_eq!(unread_notices(&h), 1);
    }
}

/// A leverage read answers with the account's margin mode, so it waits for a known one too.
#[test]
fn a_leverage_read_is_refused_while_the_account_mode_is_unknown() {
    let mut h = started_after_a_server_error("Service Unavailable");
    let read = |command| safe_cex_engine::Command::FetchLeverage {
        command,
        symbol: "BTCUSDT".into(),
    };
    h.command(read(94));
    let Some(Err(error)) = h.result(94) else {
        panic!("the read must be refused: {:?}", h.result(94));
    };
    assert!(error.contains("could not read this account yet"), "{error}");
    assert!(!h.has_request("/v5/position/list"), "{:?}", h.paths());
    h.advance(5_000.0);
    h.respond("/v5/account/info", 200, CLASSIC_ISOLATED);
    h.command(read(95));
    assert!(h.result(95).is_none(), "{:?}", h.result(95));
}

const LEVERAGE: &str = r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"symbol":"BTCUSDT","side":"","size":"0","positionIdx":0,"leverage":"50","avgPrice":"0"}],"nextPageCursor":"","category":"linear"}}"#;

/// Every normal start: the leverage answer comes while the first account read is on its way.
fn leverage_answered_before_the_account() -> Harness {
    let mut h = private();
    h.respond("/v5/account/fee-rate", 200, support::FEE_RATES);
    h.load_public();
    h.command(safe_cex_engine::Command::FetchLeverage {
        command: 94,
        symbol: "BTCUSDT".into(),
    });
    h.respond("/v5/position/list", 200, LEVERAGE);
    assert!(h.result(94).is_none(), "{:?}", h.result(94));
    let setting = h.engine.store().setting("BTCUSDT");
    assert!(setting.is_none_or(|setting| setting.leverage != 50.0));
    h
}

#[test]
fn a_leverage_answer_waits_for_the_accounts_own_margin_mode() {
    for (account, mode) in [
        (support::ACCOUNT_INFO, "cross"),
        (CLASSIC_ISOLATED, "isolated"),
    ] {
        let mut h = leverage_answered_before_the_account();
        h.respond("/v5/account/info", 200, account);
        let Some(Ok(result)) = h.result(94) else {
            panic!("answered with the account: {:?}", h.result(94));
        };
        let fetched: serde_json::Value = serde_json::from_str(result).unwrap();
        assert_eq!(fetched["marginType"], mode);
        assert_eq!(fetched["buyLeverage"], 50.0);
        assert_eq!(h.engine.store().setting("BTCUSDT").unwrap().leverage, 50.0);
    }
}

#[test]
fn a_held_leverage_answer_is_refused_when_the_account_read_fails_or_is_slow() {
    let mut failed = leverage_answered_before_the_account();
    failed.respond("/v5/account/info", 503, "Service Unavailable");
    let mut slow = leverage_answered_before_the_account();
    slow.advance(4_999.0);
    assert!(slow.result(94).is_none(), "{:?}", slow.result(94));
    slow.advance(1.0);
    for h in [failed, slow] {
        let Some(Err(error)) = h.result(94) else {
            panic!("refused: {:?}", h.result(94));
        };
        assert!(error.contains("could not read this account yet"), "{error}");
    }
}

/// One notice per outage, whatever fails during it.
#[test]
fn an_outage_is_told_once() {
    let mut h = started_after_a_server_error("Service Unavailable");
    let mut wait = 5_000.0;
    for answer in [
        Some((502, "Bad Gateway")),
        None,
        Some((200, r#"{"retCode":10016,"retMsg":"Server error"}"#)),
        None,
        Some((503, "Service Unavailable")),
    ] {
        h.advance(wait);
        wait = (wait * 2.0_f64).min(60_000.0);
        let request = h.take("/v5/account/info").id;
        match answer {
            Some((status, body)) => h.reply(request, status, body),
            None => h.event(Event::HttpFailed {
                request,
                error: "Relay or network request timed out",
            }),
        }
    }
    assert_eq!(unread_notices(&h), 1);
    assert_unread_notice(&h, "HTTP 503");
}

/// The notice names the reason and says what may be missing, and claims no refusal.
fn assert_unread_notice(h: &Harness, reason: &str) {
    let told = format!(
        "Bybit could not read this account: {reason}. Your positions and open orders may be missing until this works."
    );
    let errors = errors(h);
    assert!(
        errors.iter().any(|(_, message)| *message == told),
        "{errors:?}"
    );
    for false_claim in ["rejected", "trading is unavailable"] {
        assert!(
            errors
                .iter()
                .all(|(_, message)| !message.contains(false_claim)),
            "{errors:?}"
        );
    }
}

/// Our server starts many accounts from one address, so a limit is no answer about the account.
/// Asking during Bybit's ten-minute IP ban can prolong it.
#[test]
fn a_rate_limited_account_read_waits_and_is_made_again() {
    for (status, body, reason, pause) in [
        (
            200,
            r#"{"retCode":10006,"retMsg":"Too many visits!"}"#,
            "Too many visits",
            10_000.0,
        ),
        (
            200,
            r#"{"retCode":10018,"retMsg":"Exceeded the IP Rate Limit."}"#,
            "Exceeded the IP Rate Limit",
            10_000.0,
        ),
        (429, "Too Many Requests", "HTTP 429", 10_000.0),
        (403, "Forbidden", "HTTP 403", 600_000.0),
    ] {
        let mut h = private();
        h.respond("/v5/account/fee-rate", 200, support::FEE_RATES);
        h.load_public();
        h.respond("/v5/account/info", status, body);
        assert_unread_notice(&h, reason);
        h.advance(pause - 1.0);
        for path in ACCOUNT_READS {
            assert!(!h.has_request(path), "{status} {body}: {path}");
        }
        assert!(!h.has_request("/v5/account/info"), "{status} {body}");
        h.advance(1.0);
        h.respond("/v5/account/info", 200, CLASSIC_ISOLATED);
        let wallet = h.take("/v5/account/wallet-balance");
        assert!(
            wallet.url.contains("accountType=CONTRACT"),
            "{}",
            wallet.url
        );
        assert_eq!(unread_notices(&h), 1);
    }
}

#[test]
fn account_info_read_again_keeps_trying_until_answered() {
    let mut h = started_after_a_relay_timeout();
    h.advance(5_000.0);
    let request = h.take("/v5/account/info").id;
    h.event(Event::HttpFailed {
        request,
        error: "Relay or network request timed out",
    });
    h.advance(10_000.0);
    assert!(h.has_request("/v5/account/info"), "{:?}", h.paths());
}

// These three used a bare 503 until TEAL-1463. A server error refuses nothing, so a 5xx without a reason and Bybit's own
// 10000 and 10016 are now read again like no answer; a 4xx, or a refusal Bybit names, still ends the read.
const REFUSED_ACCOUNT_INFO: [(u16, &str); 2] = [
    (400, "Bad Request"),
    (
        503,
        r#"{"retCode":10005,"retMsg":"Permission denied, please check your API key permissions."}"#,
    ),
];

#[test]
fn an_answered_account_info_failure_is_not_read_again() {
    for (status, body) in REFUSED_ACCOUNT_INFO {
        let mut h = private();
        h.respond("/v5/account/fee-rate", 200, support::FEE_RATES);
        h.respond("/v5/account/info", status, body);
        h.advance(60_000.0);
        assert!(!h.has_request("/v5/account/info"), "{:?}", h.paths());
    }
}

#[test]
fn a_refused_account_info_does_not_call_market_data_ready_while_markets_are_out() {
    let mut h = private();
    h.respond("/v5/account/fee-rate", 200, support::FEE_RATES);
    h.respond("/v5/account/info", 400, "Bad Request");
    assert!(
        errors(&h)
            .iter()
            .all(|(_, message)| !message.contains("market data is ready")),
        "{:?}",
        h.logs
    );
}

#[test]
fn any_other_account_info_failure_is_an_error_not_a_warning() {
    let mut h = private();
    h.respond("/v5/account/fee-rate", 200, support::FEE_RATES);
    h.respond("/v5/account/info", 400, "Bad Request");
    assert!(h.startup_failures.is_empty());
    assert!(
        errors(&h)
            .iter()
            .any(|(_, message)| message.contains("the private API was rejected")),
        "{:?}",
        h.logs
    );
}

#[test]
fn an_account_read_refused_for_the_key_is_an_auth_rejected_error() {
    let mut h = private();
    h.respond("/v5/account/fee-rate", 200, support::FEE_RATES);
    h.respond("/v5/account/info", 200, support::ACCOUNT_INFO);
    h.load_public();
    h.respond(
        "/v5/account/wallet-balance",
        200,
        &rejection(10010, UNMATCHED_IP),
    );
    assert!(
        errors(&h)
            .iter()
            .any(|(code, message)| *code == "auth.rejected" && message.contains(UNMATCHED_IP)),
        "{:?}",
        errors(&h)
    );
}

#[test]
fn a_refused_key_is_never_used_for_private_reads_or_the_private_feed() {
    let mut h = private();
    h.respond("/v5/account/fee-rate", 200, support::FEE_RATES);
    h.respond("/v5/account/info", 200, &rejection(10010, UNMATCHED_IP));
    h.load_public();
    h.advance(60_000.0);
    for path in [
        "/v5/order/realtime",
        "/v5/position/list",
        "/v5/account/wallet-balance",
    ] {
        assert!(!h.has_request(path), "{path}: {:?}", h.paths());
    }
    assert!(
        h.sockets
            .iter()
            .all(|(_, url)| !url.contains("/v5/private")),
        "{:?}",
        h.sockets
    );
}

#[test]
fn a_refusal_ends_the_start_however_it_arrives() {
    for (status, body) in [
        (200, rejection(10010, UNMATCHED_IP)),
        (401, rejection(10010, UNMATCHED_IP)),
        (403, rejection(10003, "API key is invalid.")),
    ] {
        let mut h = private();
        h.respond("/v5/account/fee-rate", 200, support::FEE_RATES);
        h.respond("/v5/account/info", status, &body);
        assert_eq!(h.startup_failures.len(), 1, "{status} {body}");
    }
}

/// Wave Bybit tunnel account: the startup markets and fee reads were lost to the
/// tunnel; once the link is back, the retried reads must load markets.
#[test]
fn startup_reads_lost_to_the_tunnel_load_markets_once_retried() {
    let mut h = private();
    for path in [
        "/v5/account/fee-rate",
        "status=PreLaunch",
        "/v5/market/instruments-info",
    ] {
        if let Some(request) = h
            .requests
            .iter()
            .find(|r| r.url.contains(path))
            .map(|r| r.id)
        {
            h.event(Event::HttpFailed {
                request,
                error: "TradeTunnel connection lost",
            });
        }
    }
    h.requests.retain(|r| {
        !r.url.contains("/v5/market/instruments-info") && !r.url.contains("/v5/account/fee-rate")
    });
    for _ in 0..12 {
        h.advance(60_000.0);
        if h.has_request("/v5/market/instruments-info") {
            break;
        }
    }
    assert!(
        h.has_request("/v5/market/instruments-info"),
        "{:?}",
        h.paths()
    );
    if h.has_request("/v5/account/fee-rate") {
        h.respond("/v5/account/fee-rate", 200, support::FEE_RATES);
    }
    for _ in 0..12 {
        for (path, body) in [
            ("/v5/market/instruments-info", support::INSTRUMENTS),
            ("status=PreLaunch", support::PRELAUNCH),
            ("/v5/account/fee-rate", support::FEE_RATES),
        ] {
            while h.has_request(path) {
                h.respond(path, 200, body);
            }
        }
        if h.engine.store().loaded().markets {
            break;
        }
        h.advance(60_000.0);
    }
    assert!(h.engine.store().loaded().markets, "{:?}", h.paths());
}
