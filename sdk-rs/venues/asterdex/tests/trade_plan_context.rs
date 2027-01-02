// Rule 5 (Sam, 2026-11-20): display wording only; outcome and no-retry checks stay.
//! Managed custody of Aster's trade plans (RUST_ASTERDEX_REQUEST_CONTEXT.md,
//! remaining funnel slice 3). Each independent case is its own test.
mod support;

use safe_cex_engine::model::*;
use safe_cex_engine::request_context::{Claim, HttpAction, Prepared};
use safe_cex_engine::{
    Action, Command, Engine, ErrorKind, Event, HttpRequest, Method, Notice, Outcome, Response,
};
use safe_cex_venue_asterdex::AsterDex;
use serde_json::json;
use support::Options;

const NOW: f64 = 1_700_000_000_000.0;
const COMMAND: u32 = 1;

thread_local! {
    /// Each clock answer moves the venue clock 9 s forward, so a resend that
    /// waited for the resync signs a different stamp than the first send.
    static CLOCK: std::cell::Cell<u64> = const { std::cell::Cell::new(1_700_000_000_000) };
}

#[derive(Default)]
struct Output {
    /// Every released URL in release order, the clock's included.
    released: Vec<String>,
    requests: Vec<HttpRequest>,
    actions: Vec<Action>,
    legacy: usize,
    claimed: usize,
}

// Native and managed sources through the real Prepare/Bind/Claim handoff; the
// clock is answered in place so writes can release.
fn drain(engine: &mut Engine<AsterDex>, now: f64) -> Output {
    let mut output = Output::default();
    let mut queue: std::collections::VecDeque<_> = engine.drain_actions().collect();
    while let Some(action) = queue.pop_front() {
        let (request, legacy) = match action {
            Action::Http(request) => (request, true),
            Action::ManagedHttp(action) => match *action {
                HttpAction::Prepare {
                    preparation,
                    request,
                    ..
                } => {
                    engine.http_prepared(
                        now,
                        preparation,
                        Prepared {
                            id: request.id.0,
                            expires_at: None,
                        },
                    );
                    queue.extend(engine.drain_actions());
                    continue;
                }
                HttpAction::Bind {
                    permit, request, ..
                } => {
                    let claim = engine.claim_http(now, permit);
                    assert!(matches!(claim, Ok(Claim::Released(_))), "{:?}", claim.err());
                    (request, false)
                }
                HttpAction::BindGroup { .. } => panic!("Aster plans declare no Mutation barriers"),
                HttpAction::Cancel { .. } => continue,
            },
            action => {
                output.actions.push(action);
                continue;
            }
        };
        output.released.push(request.url.clone());
        if request.url.ends_with("/time") {
            let body = format!(
                r#"{{"serverTime":{}}}"#,
                CLOCK.with(|clock| clock.replace(clock.get() + 9_000))
            );
            engine.handle(
                now,
                Event::HttpResponse {
                    request: request.id,
                    response: Response {
                        status: 200,
                        headers: "",
                        body: &body,
                    },
                },
            );
            queue.extend(engine.drain_actions());
            continue;
        }
        if legacy {
            output.legacy += 1;
        } else {
            output.claimed += 1;
        }
        output.requests.push(request);
        queue.extend(engine.drain_actions());
    }
    output
}

fn answer(engine: &mut Engine<AsterDex>, request: &HttpRequest, status: u16, body: &str) -> Output {
    engine.handle(
        NOW,
        Event::HttpResponse {
            request: request.id,
            response: Response {
                status,
                headers: "",
                body,
            },
        },
    );
    drain(engine, NOW)
}

fn lost(engine: &mut Engine<AsterDex>, request: &HttpRequest) -> Output {
    engine.handle(
        NOW,
        Event::HttpFailed {
            request: request.id,
            error: "connection reset",
        },
    );
    drain(engine, NOW)
}

/// Every write released through a plan leg; none on the native path.
fn managed(output: &Output, count: usize) {
    assert_eq!(
        (output.legacy, output.claimed),
        (0, count),
        "(legacy, Claim)"
    );
}

fn write<'a>(output: &'a Output, method: Method, path: &str) -> &'a HttpRequest {
    output
        .requests
        .iter()
        .find(|r| r.method == method && r.url.split('?').next().unwrap().ends_with(path))
        .unwrap_or_else(|| panic!("missing {method:?} {path}: {:?}", output.requests))
}

fn query<'a>(url: &'a str, name: &str) -> Option<&'a str> {
    url.split(['?', '&'])
        .find_map(|pair| pair.strip_prefix(name)?.strip_prefix('='))
}

fn stamp(url: &str) -> Option<&str> {
    query(url, "timestamp")
}

fn signature(url: &str) -> Option<&str> {
    query(url, "signature")
}

fn header<'a>(request: &'a HttpRequest, name: &str) -> Option<&'a str> {
    request
        .headers
        .iter()
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value.as_str())
}

fn terminal(output: &Output) -> Option<Result<String, safe_cex_engine::VenueError>> {
    output.actions.iter().find_map(|action| match action {
        Action::Notice(Notice::CommandDone { command, result }) if *command == COMMAND => {
            Some(Ok(result.clone()))
        }
        Action::Notice(Notice::CommandFailed { command, error }) if *command == COMMAND => {
            Some(Err(error.clone()))
        }
        _ => None,
    })
}

fn market() -> Market {
    Market {
        id: "BTCUSDT".into(),
        symbol: "BTCUSDT".into(),
        pretty_symbol: None,
        base: "BTC".into(),
        quote: "USDT".into(),
        active: true,
        precision: Precision {
            price: 0.1,
            amount: 0.001,
        },
        limits: Limits {
            amount: MinMax {
                min: 0.001,
                max: 2.0,
            },
            leverage: MinMax {
                min: 1.0,
                max: 125.0,
            },
            price: None,
        },
        contract_size: None,
        is_expiring: None,
        is_inverse: None,
        is_spot: None,
        is_perpetual: Some(true),
        is_read_only: None,
        isolated_only: None,
        reduce_only_market: false,
        taker_fee: None,
        maker_fee: None,
    }
}

fn open(id: &str) -> Order {
    Order {
        id: id.into(),
        parent_id: None,
        status: OrderStatus::Open,
        symbol: "BTCUSDT".into(),
        kind: OrderType::Limit,
        side: OrderSide::Buy,
        price: 9300.0,
        amount: 1.0,
        filled: 0.0,
        remaining: 1.0,
        reduce_only: false,
        close: None,
        // Aster rows always carry a clientOrderId (22 venue-generated characters).
        // Without one, a cancel whose reply omits it can't rule out a bracket link
        // and names possible legs (TEAL-181, Codex FINDINGS at b27ba96e).
        client_order_id: Some(format!("plain{id}")),
        time_in_force: None,
        last_update: 0.0,
        trigger_type: None,
        take_profit: None,
        stop_loss: None,
        extra: None,
    }
}

fn engine() -> Engine<AsterDex> {
    let mut engine = support::engine(Options {
        key: Some("synthetic-key".into()),
        secret: Some("synthetic-secret".into()),
        ..Options::default()
    });
    engine.store_mut().set_markets(vec![market()]);
    engine.store_mut().set_orders(vec![open("777")]);
    engine
}

fn command(engine: &mut Engine<AsterDex>, command: Command) -> Output {
    engine.handle(NOW, Event::Command(command));
    drain(engine, NOW)
}

fn place() -> Command {
    Command::PlaceOrders {
        command: COMMAND,
        orders: vec![
            serde_json::from_value(
                json!({"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1.0,"price":9300.0}),
            )
            .unwrap(),
        ],
    }
}

fn cancel() -> Command {
    Command::CancelOrders {
        command: COMMAND,
        ids: vec!["777".into()],
    }
}

fn leverage() -> Command {
    Command::SetLeverage {
        command: COMMAND,
        symbol: "BTCUSDT".into(),
        leverage: 10.0,
        side: None,
    }
}

const SIGNATURE: &str = r#"{"code":-1022,"msg":"Signature for this request is not valid."}"#;
const TIMESTAMP: &str =
    r#"{"code":-1021,"msg":"Timestamp for this request was outside of the recvWindow."}"#;

fn ambiguous_http_response_never_resends(body: &str) {
    for status in [429, 408, 500, 503] {
        for (command_of, method, path) in [
            (place as fn() -> Command, Method::Post, "/order"),
            (cancel as fn() -> Command, Method::Delete, "/order"),
            (leverage as fn() -> Command, Method::Post, "/leverage"),
        ] {
            let mut e = engine();
            let sent = command(&mut e, command_of());
            managed(&sent, 1);
            let first = write(&sent, method, path).clone();
            // drain() answers any clock resync through the real engine, so a
            // timestamp retry is counted at physical release, after resync.
            let after = answer(&mut e, &first, status, body);
            let extra_writes = after
                .requests
                .iter()
                .filter(|request| request.method != Method::Get)
                .count();
            assert_eq!(
                1 + extra_writes,
                1,
                "HTTP {status} {method:?} {path} {body}: one physical write; released {:?}",
                after.released
            );
            let error = terminal(&after).expect("one terminal").unwrap_err();
            assert_eq!(error.outcome, Some(Outcome::Unknown), "{error:?}");
        }
    }
}

#[test]
fn ambiguous_http_timestamp_response_never_resends_a_released_write() {
    ambiguous_http_response_never_resends(TIMESTAMP);
}

#[test]
fn ambiguous_http_signature_response_never_resends_a_released_write() {
    ambiguous_http_response_never_resends(SIGNATURE);
}

#[test]
fn a_placement_is_one_managed_plan_leg_with_its_native_result() {
    let mut e = engine();
    let sent = command(&mut e, place());
    managed(&sent, 1);
    let order = write(&sent, Method::Post, "/order").clone();
    assert!(order.url.contains("signature="));
    let done = answer(&mut e, &order, 200, r#"{"orderId":12345}"#);
    let result = terminal(&done).expect("one terminal");
    assert_eq!(result.unwrap(), r#"["12345"]"#);
}

#[test]
fn a_cancel_is_a_managed_plan_leg_and_an_unknown_order_ends_as_its_own_status_says() {
    let mut e = engine();
    let sent = command(&mut e, cancel());
    managed(&sent, 1);
    let delete = write(&sent, Method::Delete, "/order").clone();
    let done = answer(
        &mut e,
        &delete,
        400,
        r#"{"code":-2011,"msg":"Unknown order sent."}"#,
    );
    assert!(terminal(&done).is_none(), "held until the order's status");
    let read = write(&done, Method::Get, "/order").clone();
    let id = query(&delete.url, "orderId").unwrap();
    assert_eq!(query(&read.url, "orderId"), Some(id));
    let row = format!(
        r#"{{"orderId":{id},"symbol":"BTCUSDT","status":"CANCELED","executedQty":"0","origQty":"1","price":"1","type":"LIMIT","side":"BUY"}}"#
    );
    let done = answer(&mut e, &read, 200, &row);
    assert!(terminal(&done).expect("one terminal").is_ok());
}

#[test]
fn a_setting_write_is_a_managed_plan_leg() {
    let mut e = engine();
    let sent = command(&mut e, leverage());
    managed(&sent, 1);
    let setting = write(&sent, Method::Post, "/leverage").clone();
    let done = answer(
        &mut e,
        &setting,
        200,
        r#"{"leverage":10,"symbol":"BTCUSDT"}"#,
    );
    assert!(terminal(&done).expect("one terminal").is_ok());
}

/// V1 -1022 earns exactly one re-signed resend of the same leg, per method.
#[test]
fn a_v1_signature_rejection_resends_each_write_method_once_through_the_plan() {
    for (command_of, method, path) in [
        (place as fn() -> Command, Method::Post, "/order"),
        (cancel as fn() -> Command, Method::Delete, "/order"),
        (leverage as fn() -> Command, Method::Post, "/leverage"),
    ] {
        let mut e = engine();
        let sent = command(&mut e, command_of());
        let first = write(&sent, method, path).clone();
        let resent = answer(&mut e, &first, 400, SIGNATURE);
        managed(&resent, 1);
        let second = write(&resent, method, path).clone();
        assert_ne!(second.id, first.id);
        assert!(terminal(&resent).is_none());
        let failed = answer(&mut e, &second, 400, SIGNATURE);
        assert!(failed.requests.is_empty(), "only one resend");
        let error = terminal(&failed).expect("one terminal").unwrap_err();
        assert_eq!(error.outcome, Some(Outcome::Rejected), "{error:?}");
    }
}

/// -1021 resyncs the clock once and resends the same leg, per method.
#[test]
fn a_timestamp_rejection_resyncs_then_resends_each_write_method_once() {
    for (command_of, method, path) in [
        (place as fn() -> Command, Method::Post, "/order"),
        (cancel as fn() -> Command, Method::Delete, "/order"),
        (leverage as fn() -> Command, Method::Post, "/leverage"),
    ] {
        let mut e = engine();
        let sent = command(&mut e, command_of());
        let first = write(&sent, method, path).clone();
        let resent = answer(&mut e, &first, 400, TIMESTAMP);
        managed(&resent, 1);
        let second = write(&resent, method, path).clone();
        assert_ne!(second.id, first.id);
        // The resync runs first; the resend signs its fresh stamp after it.
        let clock = resent
            .released
            .iter()
            .position(|url| url.ends_with("/time"));
        let resend = resent.released.iter().position(|url| *url == second.url);
        assert!(clock.is_some() && clock < resend, "{:?}", resent.released);
        assert_ne!(stamp(&second.url), stamp(&first.url));
        assert_ne!(signature(&second.url), signature(&first.url));
        let failed = answer(&mut e, &second, 400, TIMESTAMP);
        assert!(failed.requests.is_empty(), "only one resend");
        let error = terminal(&failed).expect("one terminal").unwrap_err();
        assert_eq!(error.outcome, Some(Outcome::Rejected), "{error:?}");
    }
}

#[test]
fn v3_nonce_write_refusals_refresh_clock_without_resending() {
    let secret = "04".repeat(32);
    let options = Options {
        key: Some(safe_cex_crypto::ethereum::private_key_address(&secret).unwrap()),
        secret: Some(secret),
        ..Options::v3_wallet()
    };
    for message in [
        "Signature check failed",
        "Nonce used",
        "Your device time must match the actual time. If it’s incorrect, your action will fail",
    ] {
        for (command_of, method, path) in [
            (place as fn() -> Command, Method::Post, "/order"),
            (cancel as fn() -> Command, Method::Delete, "/order"),
            (leverage as fn() -> Command, Method::Post, "/leverage"),
        ] {
            let mut engine = support::engine(options.clone());
            engine.store_mut().set_markets(vec![market()]);
            engine.store_mut().set_orders(vec![open("777")]);
            let sent = command(&mut engine, command_of());
            let first = write(&sent, method, path).clone();
            let refusal = json!({"code":-1000,"msg":message}).to_string();
            let failed = answer(&mut engine, &first, 400, &refusal);
            assert!(failed.released.iter().any(|url| url.ends_with("/time")));
            assert!(
                failed
                    .requests
                    .iter()
                    .all(|request| request.method == Method::Get)
            );
            let error = terminal(&failed).unwrap().unwrap_err();
            assert_eq!(
                error.outcome,
                Some(if message == "Nonce used" {
                    Outcome::Unknown
                } else {
                    Outcome::Rejected
                })
            );
            if message != "Nonce used" {
                assert_eq!(error.kind, Some(ErrorKind::Rejected));
                assert!(error.message.contains("device clock"), "{error:?}");
            }
        }
    }
}

#[test]
fn v3_nonce_text_on_ambiguous_status_never_authorizes_a_resend() {
    let secret = "05".repeat(32);
    let options = Options {
        key: Some(safe_cex_crypto::ethereum::private_key_address(&secret).unwrap()),
        secret: Some(secret),
        ..Options::v3_wallet()
    };
    for status in [429, 503] {
        let mut engine = support::engine(options.clone());
        engine.store_mut().set_markets(vec![market()]);
        let sent = command(&mut engine, place());
        let first = write(&sent, Method::Post, "/order").clone();
        let failed = answer(
            &mut engine,
            &first,
            status,
            r#"{"code":-1000,"msg":"Signature check failed"}"#,
        );
        assert!(
            failed
                .requests
                .iter()
                .all(|request| request.method == Method::Get)
        );
        assert_eq!(
            terminal(&failed).unwrap().unwrap_err().outcome,
            Some(Outcome::Unknown)
        );
    }
}

#[test]
fn v3_clock_recovery_resigns_each_method_then_preserves_unknown_on_loss() {
    for (command_of, method, path) in [
        (place as fn() -> Command, Method::Post, "/order"),
        (cancel as fn() -> Command, Method::Delete, "/order"),
        (leverage as fn() -> Command, Method::Post, "/leverage"),
    ] {
        let mut engine = support::engine(Options::v3_wallet());
        engine.store_mut().set_markets(vec![market()]);
        engine.store_mut().set_orders(vec![open("777")]);
        let sent = command(&mut engine, command_of());
        let first = write(&sent, method, path).clone();
        let resent = answer(&mut engine, &first, 400, TIMESTAMP);
        managed(&resent, 1);
        let second = write(&resent, method, path).clone();
        assert_ne!(query(&first.url, "nonce"), query(&second.url, "nonce"));
        assert_ne!(signature(&first.url), signature(&second.url));
        assert!(stamp(&first.url).is_none());
        assert!(stamp(&second.url).is_none());
        assert!(query(&first.url, "recvWindow").is_none());
        assert!(query(&second.url, "recvWindow").is_none());
        let failed = lost(&mut engine, &second);
        assert_eq!(
            terminal(&failed).unwrap().unwrap_err().outcome,
            Some(Outcome::Unknown)
        );
        assert!(
            failed
                .requests
                .iter()
                .all(|request| request.method == Method::Get)
        );
    }
}

/// A placed order must report placed: a failure here makes the user place it again.
#[test]
fn a_write_placed_by_its_timestamp_resend_reports_success() {
    for (command_of, method, path, body) in [
        (
            place as fn() -> Command,
            Method::Post,
            "/order",
            r#"{"orderId":12345}"#,
        ),
        (
            cancel as fn() -> Command,
            Method::Delete,
            "/order",
            r#"{"status":"CANCELED"}"#,
        ),
        (
            leverage as fn() -> Command,
            Method::Post,
            "/leverage",
            r#"{"leverage":10,"symbol":"BTCUSDT"}"#,
        ),
    ] {
        let mut e = engine();
        if path == "/order" && method == Method::Delete {
            e.store_mut().set_orders(vec![open("777")]);
        }
        let sent = command(&mut e, command_of());
        let first = write(&sent, method, path).clone();
        let resent = answer(&mut e, &first, 400, TIMESTAMP);
        let second = write(&resent, method, path).clone();
        let done = answer(&mut e, &second, 200, body);
        let result = terminal(&done).expect("one terminal");
        assert!(result.is_ok(), "{path}: {result:?}");
        if method == Method::Post && path == "/order" {
            assert_eq!(
                result.unwrap(),
                r#"["12345"]"#,
                "the placed id, not a partial failure"
            );
        }
    }
}

/// Two orders, the first refused for its timestamp then placed by the resend: both report placed.
#[test]
fn a_batch_whose_first_order_needed_a_timestamp_resend_reports_every_id() {
    let mut e = engine();
    let order = |price: f64| {
        serde_json::from_value(
            json!({"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1.0,"price":price}),
        )
        .unwrap()
    };
    let sent = command(
        &mut e,
        Command::PlaceOrders {
            command: COMMAND,
            orders: vec![order(9300.0), order(9200.0)],
        },
    );
    let first = write(&sent, Method::Post, "/order").clone();
    let resent = answer(&mut e, &first, 400, TIMESTAMP);
    let second = write(&resent, Method::Post, "/order").clone();
    let next = answer(&mut e, &second, 200, r#"{"orderId":1}"#);
    let third = write(&next, Method::Post, "/order").clone();
    let done = answer(&mut e, &third, 200, r#"{"orderId":2}"#);
    assert_eq!(
        terminal(&done).expect("one terminal").unwrap(),
        r#"["1","2"]"#
    );
}

#[test]
fn a_released_gateway_failure_is_unknown_and_never_resent() {
    let mut e = engine();
    let sent = command(&mut e, place());
    let order = write(&sent, Method::Post, "/order").clone();
    let failed = answer(&mut e, &order, 503, "upstream timeout");
    // Never resent; the only request is the fresh order read that reconciles it.
    assert!(
        failed
            .requests
            .iter()
            .all(|r| r.url.contains("/openOrders")),
        "{:?}",
        failed.requests.iter().map(|r| &r.url).collect::<Vec<_>>()
    );
    assert_eq!(failed.requests.len(), 1);
    let error = terminal(&failed).expect("one terminal").unwrap_err();
    assert_eq!(error.outcome, Some(Outcome::Unknown), "{error:?}");
}

#[test]
fn a_transport_loss_after_release_is_unknown_and_never_resent() {
    let mut e = engine();
    let sent = command(&mut e, place());
    let order = write(&sent, Method::Post, "/order").clone();
    let failed = lost(&mut e, &order);
    // Never resent; the only request is the fresh order read that reconciles it.
    assert!(
        failed
            .requests
            .iter()
            .all(|r| r.url.contains("/openOrders")),
        "{:?}",
        failed.requests.iter().map(|r| &r.url).collect::<Vec<_>>()
    );
    assert_eq!(failed.requests.len(), 1);
    let error = terminal(&failed).expect("one terminal").unwrap_err();
    assert_eq!(error.outcome, Some(Outcome::Unknown), "{error:?}");
}

fn unknown_events(output: &Output) -> Vec<&safe_cex_engine::LogEvent> {
    output
        .actions
        .iter()
        .filter_map(|action| match action {
            Action::Notice(Notice::Event(event)) if event.code == "order.outcome_unknown" => {
                Some(event)
            }
            _ => None,
        })
        .collect()
}

#[test]
fn unknown_hook_engine_decoded_and_refusal_are_exactly_once() {
    for frame_fed in [false, true] {
        for (status, body, count) in [
            (408, "timeout", 1),
            (429, "rate limited", 1),
            (503, "upstream timeout", 1),
            (400, r#"{"code":-1007,"msg":"execution timeout"}"#, 1),
            (400, r#"{"code":-2010,"msg":"insufficient margin"}"#, 0),
        ] {
            let mut e = engine();
            if frame_fed {
                e.set_frame_fed().unwrap();
            }
            let sent = command(&mut e, place());
            let request = write(&sent, Method::Post, "/order").clone();
            let result = answer(&mut e, &request, status, body);
            assert_eq!(
                unknown_events(&result).len(),
                count,
                "status {status}, body {body}"
            );
            if count == 1 {
                let event = unknown_events(&result)[0];
                assert!(event.fields.iter().any(|(key, value)| *key == "request"
                    && value.as_str() == Some(request.id.0.to_string().as_str())));
            }
            let late = answer(&mut e, &request, 200, r#"{"orderId":99}"#);
            assert!(unknown_events(&late).is_empty());
        }
        let mut e = engine();
        if frame_fed {
            e.set_frame_fed().unwrap();
        }
        let sent = command(&mut e, place());
        let request = write(&sent, Method::Post, "/order").clone();
        let result = lost(&mut e, &request);
        assert_eq!(unknown_events(&result).len(), 1);
        assert!(
            !unknown_events(&result)[0]
                .fields
                .iter()
                .any(|(key, _)| *key == "status")
        );
    }
}

#[test]
fn unknown_hook_streamed_envelopes_publish_once_in_both_feed_modes() {
    for frame_fed in [false, true] {
        for status in [408, 429, 503] {
            let mut e = engine();
            if frame_fed {
                e.set_frame_fed().unwrap();
            }
            let sent = command(&mut e, place());
            let request = write(&sent, Method::Post, "/order").clone();
            let mut events = Vec::new();
            for event in [
                Event::HttpStart {
                    request: request.id,
                    status,
                    headers: "",
                },
                Event::HttpChunk {
                    request: request.id,
                    data: b"body https://signed.invalid/order?signature=fixture-signature",
                },
                Event::HttpEnd {
                    request: request.id,
                },
            ] {
                e.handle(NOW, event);
                let output = drain(&mut e, NOW);
                events.extend(unknown_events(&output).into_iter().cloned());
            }
            assert_eq!(events.len(), 1, "frame_fed={frame_fed}, status={status}");
            assert!(events[0].fields.iter().any(|(key, value)| *key == "request"
                && value.as_str() == Some(request.id.0.to_string().as_str())));
        }
    }
}

#[test]
fn unknown_hook_after_clock_resign_identifies_the_resend() {
    for (status, body) in [(503, "timeout"), (400, r#"{"code":-1007,"msg":"timeout"}"#)] {
        let mut e = engine();
        let sent = command(&mut e, place());
        let first = write(&sent, Method::Post, "/order").clone();
        let resent = answer(&mut e, &first, 400, TIMESTAMP);
        assert!(unknown_events(&resent).is_empty());
        let second = write(&resent, Method::Post, "/order").clone();
        assert_ne!(first.id, second.id);
        let result = answer(&mut e, &second, status, body);
        assert_eq!(unknown_events(&result).len(), 1);
        assert!(
            unknown_events(&result)[0]
                .fields
                .iter()
                .any(|(key, value)| *key == "request"
                    && value.as_str() == Some(second.id.0.to_string().as_str()))
        );
    }
}

#[test]
fn a_cancel_batch_continues_after_a_failure_through_one_plan() {
    let mut e = engine();
    e.store_mut().set_orders(vec![open("777"), open("778")]);
    let sent = command(
        &mut e,
        Command::CancelOrders {
            command: COMMAND,
            ids: vec!["777".into(), "778".into()],
        },
    );
    managed(&sent, 1);
    let first = write(&sent, Method::Delete, "/order").clone();
    let next = answer(&mut e, &first, 400, r#"{"code":-4000,"msg":"busy"}"#);
    managed(&next, 1);
    let second = write(&next, Method::Delete, "/order").clone();
    assert!(second.url.contains("778"));
    let done = answer(&mut e, &second, 200, r#"{"status":"CANCELED"}"#);
    assert!(terminal(&done).is_some());
}

#[test]
fn a_v3_stp_mode_read_is_a_managed_command_read() {
    // Nonces are shared process-wide per signer. Keep this independent read
    // from racing the clock-recovery test's releases on its fixture wallet.
    let secret = "03".repeat(32);
    let signer = safe_cex_crypto::ethereum::private_key_address(&secret).unwrap();
    let mut e = support::engine(Options {
        key: Some(signer),
        secret: Some(secret),
        ..Options::v3_wallet()
    });
    e.store_mut().set_markets(vec![market()]);
    let sent = command(&mut e, Command::FetchStpMode { command: COMMAND });
    managed(&sent, 1);
    let read = write(&sent, Method::Get, "/stpMode").clone();
    let done = answer(&mut e, &read, 200, r#"{"stpMode":"EXPIRE_TAKER"}"#);
    assert!(terminal(&done).expect("one terminal").is_ok());
}

#[test]
fn an_error_kind_survives_to_the_write_terminal() {
    let mut e = engine();
    let sent = command(&mut e, leverage());
    let setting = write(&sent, Method::Post, "/leverage").clone();
    let failed = answer(
        &mut e,
        &setting,
        400,
        r#"{"code":-4028,"msg":"Leverage 10 is not valid"}"#,
    );
    let error = terminal(&failed).expect("one terminal").unwrap_err();
    assert_eq!(error.outcome, Some(Outcome::Rejected), "{error:?}");
    assert_ne!(error.kind, Some(ErrorKind::Network));
}

/// With a read agent configured, every plan write carries the primary key and
/// a signed read carries the agent's.
#[test]
fn plan_writes_sign_with_the_primary_while_reads_use_the_read_agent() {
    for (command_of, method, path) in [
        (place as fn() -> Command, Method::Post, "/order"),
        (cancel as fn() -> Command, Method::Delete, "/order"),
        (leverage as fn() -> Command, Method::Post, "/leverage"),
    ] {
        let mut e = support::engine(Options::v1_with_read_agent());
        e.store_mut().set_markets(vec![market()]);
        e.store_mut().set_orders(vec![open("777")]);
        let sent = command(&mut e, command_of());
        managed(&sent, 1);
        let request = write(&sent, method, path);
        assert_eq!(
            header(request, "X-MBX-APIKEY"),
            Some("primary-key"),
            "{path}"
        );
    }
    let mut e = support::engine(Options::v1_with_read_agent());
    let sent = command(&mut e, Command::FetchAccount { command: COMMAND });
    let read = write(&sent, Method::Get, "/account");
    assert_eq!(header(read, "X-MBX-APIKEY"), Some("read-key"));
}

/// V3: the STP read signs as the read agent's signer; a plan write as the
/// primary's.
#[test]
fn a_v3_stp_read_signs_as_the_read_agent_and_a_write_as_the_primary() {
    let primary = "01".repeat(32);
    let agent = "02".repeat(32);
    let primary_address = safe_cex_crypto::ethereum::private_key_address(&primary).unwrap();
    let agent_address = safe_cex_crypto::ethereum::private_key_address(&agent).unwrap();
    let options = || Options {
        api_version: Some(safe_cex_venue_asterdex::sign::Version::V3),
        application_id: Some(primary_address.clone()),
        key: Some(primary_address.clone()),
        secret: Some(primary.clone()),
        read_key: Some(agent_address.clone()),
        read_secret: Some(agent.clone()),
        ..Options::default()
    };
    let mut e = support::engine(options());
    let sent = command(&mut e, Command::FetchStpMode { command: COMMAND });
    let read = write(&sent, Method::Get, "/stpMode");
    assert_eq!(query(&read.url, "signer"), Some(agent_address.as_str()));
    let mut e = support::engine(options());
    e.store_mut().set_markets(vec![market()]);
    let sent = command(&mut e, leverage());
    let setting = write(&sent, Method::Post, "/leverage");
    assert_eq!(
        query(&setting.url, "signer"),
        Some(primary_address.as_str())
    );
}

/// An Unknown placement fences its symbol: a retry is refused NotSent, a read
/// that started before the seal cannot release it, and the fresh read the
/// venue starts for it does.
#[test]
fn an_unknown_placement_fences_its_symbol_until_a_fresh_order_read() {
    let mut e = engine();
    // A proven placement leaves an order read in flight from before the seal.
    let sent = command(&mut e, place());
    let order = write(&sent, Method::Post, "/order").clone();
    let placed = answer(&mut e, &order, 200, r#"{"orderId":1}"#);
    let stale = placed
        .requests
        .iter()
        .find(|r| r.url.contains("/openOrders"))
        .expect("a read after the placement")
        .clone();
    // A gateway failure seals the next placement Unknown.
    let sent = command(&mut e, place());
    let lost = write(&sent, Method::Post, "/order").clone();
    let failed = answer(&mut e, &lost, 503, "upstream timeout");
    let error = terminal(&failed).expect("one terminal").unwrap_err();
    assert_eq!(error.outcome, Some(Outcome::Unknown), "{error:?}");
    let retry = |e: &mut Engine<AsterDex>| command(e, place());
    let refused = retry(&mut e);
    assert!(
        refused.requests.iter().all(|r| !r.url.contains("/order?")),
        "no second placement"
    );
    let error = terminal(&refused).expect("one terminal").unwrap_err();
    assert_eq!(error.outcome, Some(Outcome::NotSent), "{error:?}");
    assert!(error.legacy_text().contains("confirm"), "{error:?}");
    // The read started before the seal completes: still fenced.
    let after_stale = answer(&mut e, &stale, 200, "[]");
    let still = retry(&mut e);
    assert_eq!(
        terminal(&still).expect("one terminal").unwrap_err().outcome,
        Some(Outcome::NotSent)
    );
    // The venue's fresh read starts at once and releases the fence.
    let fresh = failed
        .requests
        .iter()
        .chain(&refused.requests)
        .chain(&after_stale.requests)
        .chain(&still.requests)
        .find(|r| r.url.contains("/openOrders") && r.id != stale.id)
        .expect("a fresh order read without waiting for a timer")
        .clone();
    answer(&mut e, &fresh, 200, "[]");
    let admitted = retry(&mut e);
    write(&admitted, Method::Post, "/order");
}

/// TEAL-1409: on API V3 a plain reduce-only order can only close, so it passes the fence.
/// V1 is not proven, and an order that could open waits on both.
#[test]
fn only_a_plain_v3_close_passes_an_unknown_placement() {
    // Every V3 test needs its own wallet: the process keeps one nonce sequence per wallet, so a
    // parallel test on the same one makes this test's signature stale before `drain` claims it.
    let secret = "06".repeat(32);
    let wallet = safe_cex_crypto::ethereum::private_key_address(&secret).unwrap();
    let v3 = || {
        let mut e = support::engine(Options {
            api_version: Some(safe_cex_venue_asterdex::sign::Version::V3),
            application_id: Some(wallet.clone()),
            key: Some(wallet.clone()),
            secret: Some(secret.clone()),
            ..Options::default()
        });
        e.store_mut().set_markets(vec![market()]);
        e
    };
    for (on_v3, kind, price, reduce_only, passes) in [
        (true, "market", None, true, true),
        (true, "limit", Some(9500.0), true, true),
        (true, "stop_market", Some(9000.0), true, true),
        (true, "take_profit_market", Some(9600.0), true, true),
        (true, "market", None, false, false),
        (false, "market", None, true, false),
    ] {
        let case = format!("v3 {on_v3} {kind} reduceOnly {reduce_only}");
        let mut e = if on_v3 { v3() } else { engine() };
        let sent = command(&mut e, place());
        let lost = write(&sent, Method::Post, "/order").clone();
        let failed = answer(&mut e, &lost, 503, "upstream timeout");
        let error = terminal(&failed).expect("one terminal").unwrap_err();
        assert_eq!(error.outcome, Some(Outcome::Unknown), "{case}: {error:?}");
        let mut order = json!({"symbol":"BTCUSDT","type":kind,"side":"sell","amount":1.0,"reduceOnly":reduce_only});
        if let Some(price) = price {
            order["price"] = json!(price);
        }
        let close = command(
            &mut e,
            Command::PlaceOrders {
                command: COMMAND,
                orders: vec![serde_json::from_value(order).unwrap()],
            },
        );
        let posted = close.requests.iter().any(|r| r.method == Method::Post);
        assert_eq!(posted, passes, "{case}: {:?}", close.requests);
        if passes {
            assert!(terminal(&close).is_none(), "{case}");
        } else {
            let error = terminal(&close).expect("one terminal").unwrap_err();
            assert_eq!(error.outcome, Some(Outcome::NotSent), "{case}: {error:?}");
            assert!(error.legacy_text().contains("confirm"), "{case}: {error:?}");
        }
    }
}

/// A fresh read with a rejected row is not a clean snapshot, so it cannot
/// prove the uncertain order absent; the symbol stays fenced.
#[test]
fn a_fresh_order_read_with_a_rejected_row_keeps_the_fence() {
    let mut e = engine();
    let sent = command(&mut e, place());
    let lost = write(&sent, Method::Post, "/order").clone();
    let failed = answer(&mut e, &lost, 503, "upstream timeout");
    let fresh = failed
        .requests
        .iter()
        .find(|r| r.url.contains("/openOrders"))
        .expect("the reconcile read starts at once")
        .clone();
    answer(&mut e, &fresh, 200, r#"[{"orderId":"not-a-row"}]"#);
    let retry = command(&mut e, place());
    assert!(
        retry.requests.iter().all(|r| !r.url.contains("/order?")),
        "no placement"
    );
    let error = terminal(&retry).expect("one terminal").unwrap_err();
    assert_eq!(error.outcome, Some(Outcome::NotSent), "{error:?}");
}

/// A rejected row names its market: it cannot be an uncertain order on another
/// one, so it no longer holds every symbol's fence for as long as it is listed.
#[test]
fn a_rejected_row_on_another_market_releases_the_fence() {
    let mut e = engine();
    let sent = command(&mut e, place());
    let lost = write(&sent, Method::Post, "/order").clone();
    let failed = answer(&mut e, &lost, 503, "upstream timeout");
    let fresh = failed
        .requests
        .iter()
        .find(|r| r.url.contains("/openOrders"))
        .expect("the reconcile read starts at once")
        .clone();
    answer(
        &mut e,
        &fresh,
        200,
        r#"[{"orderId":77,"symbol":"ETHUSDT"}]"#,
    );
    write(&command(&mut e, place()), Method::Post, "/order");
}

/// Neither cancel can place an order, so both go out while a placement is Unknown.
#[test]
fn an_unknown_placement_fences_neither_cancel_all_nor_cancel_by_id() {
    let mut e = engine();
    let sent = command(&mut e, place());
    let lost = write(&sent, Method::Post, "/order").clone();
    answer(&mut e, &lost, 503, "upstream timeout");
    let by_id = command(&mut e, cancel());
    let delete = write(&by_id, Method::Delete, "/order").clone();
    answer(&mut e, &delete, 200, r#"{"status":"CANCELED"}"#);
    let cancel_all = Command::CancelSymbolOrders {
        command: COMMAND,
        symbol: "BTCUSDT".into(),
    };
    let admitted = command(&mut e, cancel_all);
    let sweep = write(&admitted, Method::Delete, "/allOpenOrders").clone();
    let swept = answer(&mut e, &sweep, 200, r#"{"code":"200","msg":"done"}"#);
    // The Unknown order may still arrive, so "all cancelled" would be wrong.
    let error = terminal(&swept).expect("one terminal").unwrap_err();
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
    assert!(error.message.contains("may still be open"), "{error:?}");
}

/// Delegates admission and owned address setup to the fixture provider, so
/// setup verifies the real address; refuses every business signature and
/// counts each refusal.
struct Refusing {
    inner: std::sync::Arc<dyn safe_cex_engine::signing::Signer>,
    immediate: bool,
    refused: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}
impl Refusing {
    fn refuse(&self) -> safe_cex_engine::signing::SignError {
        self.refused
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        safe_cex_engine::signing::SignError::Refused
    }
}
impl safe_cex_engine::signing::Signer for Refusing {
    fn immediate(&self) -> bool {
        self.immediate
    }
    fn sign(
        &self,
        _: safe_cex_engine::signing::SignRequest,
    ) -> safe_cex_engine::signing::SignFuture {
        Box::pin(std::future::ready(Err(self.refuse())))
    }
    fn sign_ready(
        &self,
        _: &safe_cex_engine::signing::SignRequest,
    ) -> Option<Result<safe_cex_engine::signing::SignResult, safe_cex_engine::signing::SignError>>
    {
        self.immediate.then(|| Err(self.refuse()))
    }
    fn can_sign(
        &self,
        key: &safe_cex_engine::signing::KeyRef,
        algorithm: safe_cex_engine::signing::Algorithm,
    ) -> safe_cex_engine::signing::Capability {
        self.inner.can_sign(key, algorithm)
    }
    fn owned_public_address_capability(&self) -> safe_cex_engine::signing::Capability {
        self.inner.owned_public_address_capability()
    }
    fn create_public_address_setup(
        &self,
        request: safe_cex_engine::signing::SignRequest,
    ) -> Option<Box<dyn safe_cex_engine::signing::OwnedSetupExecution>> {
        self.inner.create_public_address_setup(request)
    }
}

/// A signer refusal happens before release, so the write is provably not sent.
/// The refusing provider is installed before setup, so V3 slots are verified
/// and the business signature itself is what refuses.
#[test]
fn a_refused_write_signature_is_not_sent() {
    let secret = "07".repeat(32);
    for (options, immediate) in [
        Options {
            key: Some("synthetic-key".into()),
            secret: Some("synthetic-secret".into()),
            ..Options::default()
        },
        Options {
            key: Some(safe_cex_crypto::ethereum::private_key_address(&secret).unwrap()),
            secret: Some(secret),
            ..Options::v3_wallet()
        },
    ]
    .into_iter()
    .flat_map(|options| [(options.clone(), true), (options, false)])
    {
        let (venue, provider, identities) = options.build_installed();
        let refused = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let signer = std::sync::Arc::new(Refusing {
            inner: provider,
            immediate,
            refused: refused.clone(),
        });
        let mut e = safe_cex_engine::test_support::seeded_engine(venue);
        e.set_signer(Some(signer.clone())).unwrap();
        e.set_identities(identities).unwrap();
        e.initialize_address_nonce(0.0).unwrap();
        assert!(e.address_nonce_setup_ready(), "setup must complete");
        e.store_mut().set_markets(vec![market()]);
        let mut failed = command(&mut e, place());
        // An asynchronous provider is the host's to drive: answer each Sign
        // with the provider's own future, as a host does.
        for _ in 0..4 {
            let mut signs = Vec::new();
            failed.actions.retain(|action| match action {
                Action::Sign { attempt, work, .. } => {
                    signs.push((*attempt, work.clone()));
                    false
                }
                _ => true,
            });
            if signs.is_empty() {
                break;
            }
            for (attempt, work) in signs {
                use safe_cex_engine::signing::Signer;
                let mut future = signer.sign(work);
                let std::task::Poll::Ready(result) = future
                    .as_mut()
                    .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
                else {
                    panic!("the refusing provider completes at once");
                };
                e.handle(NOW, Event::Signed { attempt, result });
                let more = drain(&mut e, NOW);
                failed.requests.extend(more.requests);
                failed.actions.extend(more.actions);
            }
        }
        assert!(failed.requests.is_empty());
        assert!(
            refused.load(std::sync::atomic::Ordering::SeqCst) > 0,
            "immediate {immediate}: the business signature must be what refused"
        );
        let error = terminal(&failed).expect("one terminal").unwrap_err();
        assert_eq!(
            error.outcome,
            Some(Outcome::NotSent),
            "immediate {immediate}: {error:?}"
        );
    }
}

/// A gateway throttle answers without Aster's JSON envelope; the status alone
/// still names the kind.
#[test]
fn a_non_json_throttle_on_a_write_is_rate_limited() {
    for status in [429, 418] {
        let mut e = engine();
        let sent = command(&mut e, place());
        let order = write(&sent, Method::Post, "/order").clone();
        let failed = answer(&mut e, &order, status, "Too Many Requests");
        assert!(
            failed
                .requests
                .iter()
                .all(|request| request.method == Method::Get)
        );
        let error = terminal(&failed).expect("one terminal").unwrap_err();
        assert_eq!(
            error.kind,
            Some(ErrorKind::RateLimited),
            "{status}: {error:?}"
        );
        // A released throttle cannot prove that the write was not accepted.
        assert_eq!(error.outcome, Some(Outcome::Unknown), "{status}: {error:?}");
    }
}

/// Refuses only after the switch flips, so a first attempt can be released.
struct Switchable(
    std::sync::Arc<dyn safe_cex_engine::signing::Signer>,
    std::sync::Arc<std::sync::atomic::AtomicBool>,
);
impl safe_cex_engine::signing::Signer for Switchable {
    fn immediate(&self) -> bool {
        true
    }
    fn sign(
        &self,
        request: safe_cex_engine::signing::SignRequest,
    ) -> safe_cex_engine::signing::SignFuture {
        if self.1.load(std::sync::atomic::Ordering::SeqCst) {
            Box::pin(std::future::ready(Err(
                safe_cex_engine::signing::SignError::Refused,
            )))
        } else {
            self.0.sign(request)
        }
    }
    fn sign_ready(
        &self,
        request: &safe_cex_engine::signing::SignRequest,
    ) -> Option<Result<safe_cex_engine::signing::SignResult, safe_cex_engine::signing::SignError>>
    {
        if self.1.load(std::sync::atomic::Ordering::SeqCst) {
            Some(Err(safe_cex_engine::signing::SignError::Refused))
        } else {
            self.0.sign_ready(request)
        }
    }
    fn can_sign(
        &self,
        key: &safe_cex_engine::signing::KeyRef,
        algorithm: safe_cex_engine::signing::Algorithm,
    ) -> safe_cex_engine::signing::Capability {
        self.0.can_sign(key, algorithm)
    }
}

/// P1 #26's trigger: the first write was released and refused by signature,
/// then the granted resend's signature is refused before release. The engine
/// journal keeps a released retryable refusal followed by a failed retry Unknown
/// (`earlier_released_retryable_refusal_then_failed_retry_is_unknown_*`); this
/// pins that contract until a ruling changes it.
#[test]
fn a_refused_resend_signature_after_a_signature_rejection_is_unknown() {
    let (venue, provider, identities) = Options {
        key: Some("synthetic-key".into()),
        secret: Some("synthetic-secret".into()),
        ..Options::default()
    }
    .build_installed();
    let refuse = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut e = safe_cex_engine::test_support::seeded_engine(venue);
    e.set_signer(Some(std::sync::Arc::new(Switchable(
        provider,
        refuse.clone(),
    ))))
    .unwrap();
    e.set_identities(identities).unwrap();
    e.initialize_address_nonce(0.0).unwrap();
    e.store_mut().set_markets(vec![market()]);
    let sent = command(&mut e, place());
    let first = write(&sent, Method::Post, "/order").clone();
    refuse.store(true, std::sync::atomic::Ordering::SeqCst);
    let failed = answer(&mut e, &first, 400, SIGNATURE);
    assert!(failed.requests.is_empty());
    let error = terminal(&failed).expect("one terminal").unwrap_err();
    assert_eq!(error.outcome, Some(Outcome::Unknown), "{error:?}");
}

/// The engine journal alone makes this placement Unknown, so the engine
/// reports it once, naming the released write and its reply status.
#[test]
fn a_refused_resend_signature_after_a_signature_rejection_reports_once() {
    let (venue, provider, identities) = Options {
        key: Some("synthetic-key".into()),
        secret: Some("synthetic-secret".into()),
        ..Options::default()
    }
    .build_installed();
    let refuse = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut e = safe_cex_engine::test_support::seeded_engine(venue);
    e.set_signer(Some(std::sync::Arc::new(Switchable(
        provider,
        refuse.clone(),
    ))))
    .unwrap();
    e.set_identities(identities).unwrap();
    e.initialize_address_nonce(0.0).unwrap();
    e.store_mut().set_markets(vec![market()]);
    let sent = command(&mut e, place());
    assert!(unknown_events(&sent).is_empty());
    let first = write(&sent, Method::Post, "/order").clone();
    refuse.store(true, std::sync::atomic::Ordering::SeqCst);
    let failed = answer(&mut e, &first, 400, SIGNATURE);
    let error = terminal(&failed).expect("one terminal").unwrap_err();
    assert_eq!(error.outcome, Some(Outcome::Unknown), "{error:?}");
    let events = unknown_events(&failed);
    assert_eq!(events.len(), 1, "{events:?}");
    let fields = &events[0].fields;
    assert!(
        fields.contains(&("request", first.id.0.to_string().into())),
        "{fields:?}"
    );
    assert!(fields.contains(&("status", 400u16.into())), "{fields:?}");
    let command = format!("asterdex.{COMMAND}");
    assert!(fields.contains(&("command", command.into())), "{fields:?}");
    assert!(unknown_events(&drain(&mut e, NOW)).is_empty());
}

#[test]
fn refused_cancel_resend_signature_reports_unknown_only_for_a_terminal_unknown() {
    let (venue, provider, identities) = Options {
        key: Some("synthetic-key".into()),
        secret: Some("synthetic-secret".into()),
        ..Options::default()
    }
    .build_installed();
    let refuse = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut e = safe_cex_engine::test_support::seeded_engine(venue);
    e.set_signer(Some(std::sync::Arc::new(Switchable(
        provider,
        refuse.clone(),
    ))))
    .unwrap();
    e.set_identities(identities).unwrap();
    e.initialize_address_nonce(0.0).unwrap();
    e.store_mut().set_markets(vec![market()]);
    e.store_mut().set_orders(vec![open("777"), open("778")]);
    let sent = command(
        &mut e,
        Command::CancelOrders {
            command: COMMAND,
            ids: vec!["777".into(), "778".into()],
        },
    );
    let first = write(&sent, Method::Delete, "/order").clone();
    refuse.store(true, std::sync::atomic::Ordering::SeqCst);
    let failed = answer(&mut e, &first, 400, SIGNATURE);
    assert!(failed.requests.is_empty());
    let error = terminal(&failed).expect("one terminal").unwrap_err();
    let events = unknown_events(&failed);
    // An `order.outcome_unknown` event belongs only to a terminal Unknown.
    assert_eq!(
        events.len(),
        usize::from(error.outcome == Some(Outcome::Unknown)),
        "outcome {:?}, events {:?}",
        error.outcome,
        events.iter().map(|e| &e.fields).collect::<Vec<_>>()
    );
}

#[test]
fn native_unknown_reports_reply_status() {
    let mut e = engine();
    let sent = command(&mut e, place());
    let request = write(&sent, Method::Post, "/order").clone();
    let result = answer(
        &mut e,
        &request,
        400,
        r#"{"code":-1007,"msg":"execution timeout"}"#,
    );
    let events = unknown_events(&result);
    assert_eq!(events.len(), 1);
    assert!(
        events[0].fields.contains(&("status", 400u16.into())),
        "{:?}",
        events[0].fields
    );
}

#[test]
fn review_engine_sealed_cancel_fanout_reports_no_placed_ids() {
    for second_lost in [false, true] {
        let mut e = engine();
        e.store_mut().set_orders(vec![open("777"), open("778")]);
        let sent = command(
            &mut e,
            Command::CancelOrders {
                command: COMMAND,
                ids: vec!["777".into(), "778".into()],
            },
        );
        let first = write(&sent, Method::Delete, "/order").clone();
        let next = answer(
            &mut e,
            &first,
            200,
            r#"{"orderId":777,"status":"CANCELED"}"#,
        );
        let second = write(&next, Method::Delete, "/order").clone();
        let done = if second_lost {
            lost(&mut e, &second)
        } else {
            answer(&mut e, &second, 503, "busy")
        };
        let events = unknown_events(&done);
        assert_eq!(events.len(), 1);
        assert!(
            events[0].fields.contains(&("placedOrderIds", "".into())),
            "{:?}",
            events[0].fields
        );
    }
}

#[test]
fn signature_resend_engine_sealed_reports_once() {
    for lose in [true, false] {
        let mut e = engine();
        let sent = command(&mut e, place());
        let first = write(&sent, Method::Post, "/order").clone();
        let resent = answer(&mut e, &first, 400, SIGNATURE);
        let second = write(&resent, Method::Post, "/order").clone();
        let done = if lose {
            lost(&mut e, &second)
        } else {
            answer(&mut e, &second, 503, "busy")
        };
        let error = terminal(&done).expect("one terminal").unwrap_err();
        assert_eq!(error.outcome, Some(Outcome::Unknown), "{lose}: {error:?}");
        let mut events = unknown_events(&resent);
        events.extend(unknown_events(&done));
        assert_eq!(events.len(), 1, "{lose}: {events:?}");
        assert!(
            events[0]
                .fields
                .contains(&("request", second.id.0.to_string().into())),
            "{lose}: {:?}",
            events[0].fields
        );
    }
}
