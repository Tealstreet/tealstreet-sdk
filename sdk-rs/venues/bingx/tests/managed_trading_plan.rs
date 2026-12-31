// Rule 5 (Sam, 2026-11-20): display wording only; outcome and no-retry checks stay.
//! Original native controls: real Bingx, trusted provider, shared host driver.
use safe_cex_engine::model::{Market, MinMax, PlaceOrderOpts, Precision};
use safe_cex_engine::request_context::HttpAction;
use safe_cex_engine::{
    Action, Command, Engine, ErrorKind, Event, HttpRequest, Method, Notice, Outcome,
    ReadCredentials, Response, VenueError,
};
use safe_cex_venue_bingx::{Bingx, paths};
use serde_json::{Value, json};
#[allow(dead_code)]
#[path = "support/oracle.rs"]
mod oracle;
mod support;

const COMMAND: u32 = 71;
const START: f64 = 1_000.;
const ORDER: &str = "/openApi/swap/v2/trade/order";

fn engine() -> Engine<Bingx> {
    let mut engine = support::engine(support::Options {
        key: Some("primary-key".into()),
        secret: Some("primary-secret".into()),
        read_credentials: Some(ReadCredentials {
            key: "secondary-key".into(),
            secret: "secondary-secret".into(),
            passphrase: None,
        }),
        ..Default::default()
    });
    engine.store_mut().set_markets(vec![Market {
        id: "BTC-USDT".into(),
        symbol: "BTCUSDT".into(),
        pretty_symbol: None,
        base: "BTC".into(),
        quote: "USDT".into(),
        active: true,
        precision: Precision {
            amount: 0.001,
            price: 0.1,
        },
        limits: safe_cex_engine::model::Limits {
            amount: MinMax {
                min: 0.001,
                max: 100.,
            },
            leverage: MinMax { min: 1., max: 100. },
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
    }]);
    support::read_one_way(&mut engine, START);
    engine
}
fn orders(count: usize) -> Vec<PlaceOrderOpts> {
    (0..count)
        .map(|index| {
            serde_json::from_value(json!({
                "symbol": "BTCUSDT", "type": "limit", "side": "buy",
                "amount": 0.01, "price": 69_000., "clientOrderId": format!("plan-{index}")
            }))
            .unwrap()
        })
        .collect()
}
fn place(engine: &mut Engine<Bingx>, count: usize) {
    engine.handle(
        START,
        Event::Command(Command::PlaceOrders {
            command: COMMAND,
            orders: orders(count),
        }),
    );
}
fn writes(actions: &[Action]) -> Vec<HttpRequest> {
    actions
        .iter()
        .filter_map(|action| match action {
            Action::Http(request)
                if request.method == Method::Post && request.url.ends_with(ORDER) =>
            {
                Some(request.clone())
            }
            _ => None,
        })
        .collect()
}
fn packet(actions: &[Action]) -> HttpRequest {
    let mut writes = writes(actions);
    assert_eq!(writes.len(), 1, "one native order at a time");
    writes.pop().unwrap()
}
fn collect(engine: &mut Engine<Bingx>, now: f64) -> Vec<Action> {
    safe_cex_engine::test_support::prepared_actions(engine, now)
}
fn body(request: &HttpRequest) -> Value {
    serde_json::from_str(request.body.as_deref().unwrap()).unwrap()
}
fn respond(
    engine: &mut Engine<Bingx>,
    request: &HttpRequest,
    now: f64,
    status: u16,
    body: &str,
) -> Vec<Action> {
    engine.handle(
        now,
        Event::HttpResponse {
            request: request.id,
            response: Response {
                status,
                headers: "",
                body,
            },
        },
    );
    collect(engine, now)
}
fn acknowledge(
    engine: &mut Engine<Bingx>,
    request: &HttpRequest,
    now: f64,
    native: u64,
) -> Vec<Action> {
    respond(
        engine,
        request,
        now,
        200,
        &json!({
            "code": 0, "msg": "", "data": { "orderId": native.to_string() }
        })
        .to_string(),
    )
}
fn signature_refusal(engine: &mut Engine<Bingx>, request: &HttpRequest, now: f64) -> Vec<Action> {
    respond(
        engine,
        request,
        now,
        200,
        r#"{"code":100001,"msg":"Signature verification failed"}"#,
    )
}
fn failures(actions: &[Action]) -> Vec<&VenueError> {
    actions
        .iter()
        .filter_map(|action| match action {
            Action::Notice(Notice::CommandFailed {
                command: COMMAND,
                error,
            }) => Some(error),
            _ => None,
        })
        .collect()
}
fn ids(actions: &[Action]) -> Vec<String> {
    let result = actions
        .iter()
        .find_map(|action| match action {
            Action::Notice(Notice::CommandDone {
                command: COMMAND,
                result,
            }) => Some(result),
            _ => None,
        })
        .expect("one native command result");
    serde_json::from_str(result).unwrap()
}
fn without_physical_signature(mut body: Value) -> Value {
    let object = body.as_object_mut().unwrap();
    object.remove("timestamp");
    object.remove("signature");
    body
}

fn telemetry_engine(frame_fed: bool) -> Engine<Bingx> {
    let mut engine = engine();
    if frame_fed {
        engine.set_frame_fed().unwrap();
        let pending = engine.store_mut().take_pending();
        let mut writer = safe_cex_engine::wire::FrameWriter::new(Vec::new(), START);
        engine.store().write(&pending, &mut writer);
        writer.venue_state(&[2, 1, 0, 0, 0, 0]);
        engine.apply_frame(START, &writer.finish(), true).unwrap();
    }
    engine
}

fn unknown_events(actions: &[Action]) -> Vec<&safe_cex_engine::LogEvent> {
    actions
        .iter()
        .filter_map(|action| match action {
            Action::Notice(Notice::Event(event)) if event.code == "order.outcome_unknown" => {
                Some(event)
            }
            _ => None,
        })
        .collect()
}

fn assert_unknown_event(actions: &[Action], request: Option<safe_cex_engine::RequestId>) {
    let events = unknown_events(actions);
    assert_eq!(events.len(), 1);
    let event = events[0];
    assert_eq!(event.level, safe_cex_engine::Level::Warn);
    assert_eq!(event.message, safe_cex_engine::UNKNOWN_OUTCOME_TEXT);
    assert!(
        event
            .fields
            .contains(&("command", format!("bingx-perp-{COMMAND}").into()))
    );
    assert!(event.fields.contains(&("outcome", "unknown".into())));
    let label = event
        .fields
        .iter()
        .find(|(key, _)| *key == "command")
        .unwrap()
        .1
        .as_str()
        .unwrap();
    assert!((1..=64).contains(&label.len()) && label.as_bytes()[0].is_ascii_alphabetic());
    assert!(
        label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
    );
    let observed_request = event
        .fields
        .iter()
        .find(|(key, _)| *key == "request")
        .map(|(_, value)| value.as_str().unwrap());
    if let Some(value) = observed_request {
        // Equivalent to ^[0-9]{1,20}$, including u64::MAX without precision loss.
        assert!((1..=20).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_digit()));
    }
    assert_eq!(
        observed_request.map(str::to_owned),
        request.map(|id| id.0.to_string())
    );
    for (key, value) in &event.fields {
        assert!(
            [
                "command",
                "outcome",
                "placedOrderIds",
                "unknownIndices",
                "request",
                "status"
            ]
            .contains(key)
        );
        if *key == "status" {
            let safe_cex_engine::Value::Num(status) = value else {
                panic!("numeric status required")
            };
            assert!(status.fract() == 0. && (100.0..=599.0).contains(status));
        }
        if matches!(*key, "placedOrderIds" | "unknownIndices") {
            let list = value.as_str().unwrap();
            let entries: Vec<_> = if list.is_empty() {
                vec![]
            } else {
                list.split(',').collect()
            };
            assert!(entries.len() <= 16);
            for entry in entries {
                assert!(!entry.is_empty() && entry.bytes().all(|b| b.is_ascii_digit()));
                if *key == "placedOrderIds" {
                    assert!(entry.len() <= 32);
                } else {
                    assert!(entry.len() <= 5 && entry.parse::<u16>().is_ok());
                }
            }
        }
        let text = format!("{key} {value:?}").to_ascii_lowercase();
        for forbidden in [
            "http",
            "/openapi",
            "?",
            "&",
            "=",
            "{",
            "}",
            "url",
            "endpoint",
            "query",
            "body",
            "payload",
            "signature",
            "apikey",
            "primary-key",
            "primary-secret",
            "hostile",
        ] {
            assert!(
                !text.contains(forbidden),
                "forbidden telemetry content: {key}"
            );
        }
    }
}

#[test]
fn unknown_hook_nx_schema_caps_lists_and_omits_invalid_status() {
    use safe_cex_engine::write_plan::{Element, ElementOutcome, ElementOutcomes, ElementResult};
    let callback = <Bingx as safe_cex_engine::Venue>::unknown_outcome_telemetry().unwrap();
    let mut error = VenueError::new("hostile https://venue.test?signature=payload body={}")
        .outcome(Outcome::Unknown);
    let ids = [
        "".into(),
        "https://venue.test?signature=payload".into(),
        "1".repeat(33),
        "7".repeat(32),
    ]
    .into_iter()
    .chain((0..20).map(|i| i.to_string()))
    .collect();
    error.partial = Some(Box::new(safe_cex_engine::Partial {
        order_ids: ids,
        total: None,
        failed_index: None,
    }));
    error.elements = Some(Box::new(ElementOutcomes(
        [65_536, 65_535]
            .into_iter()
            .chain(0..20)
            .map(|index| ElementOutcome {
                element: Element {
                    index,
                    client_order_id: Some("hostile?signature=payload".into()),
                    role: None,
                },
                result: ElementResult::Unknown {
                    error: Box::new(VenueError::new("hostile body={}")),
                },
            })
            .collect(),
    )));
    for status in [
        None,
        Some(0),
        Some(99),
        Some(100),
        Some(599),
        Some(600),
        Some(u16::MAX),
    ] {
        let event = callback(&safe_cex_engine::EngineUnknownOutcome {
            now: START,
            command: COMMAND,
            request: safe_cex_engine::RequestId(u64::MAX),
            status,
            error: &error,
        });
        assert_unknown_event(
            &[Action::Notice(Notice::Event(event.clone()))],
            Some(safe_cex_engine::RequestId(u64::MAX)),
        );
        let field = |name| &event.fields.iter().find(|(key, _)| *key == name).unwrap().1;
        let indices = field("unknownIndices")
            .as_str()
            .unwrap()
            .split(',')
            .collect::<Vec<_>>();
        assert_eq!(indices.len(), 16, "NX list cap");
        assert_eq!(indices[0], "65535");
        assert_eq!(indices[15], "14");
        let ids = field("placedOrderIds")
            .as_str()
            .unwrap()
            .split(',')
            .collect::<Vec<_>>();
        assert_eq!(ids.len(), 16, "NX list cap");
        assert_eq!(ids[0], "7".repeat(32));
        assert_eq!(ids[15], "14");
        let observed_status = event
            .fields
            .iter()
            .find(|(key, _)| *key == "status")
            .map(|(_, value)| value.clone());
        assert_eq!(
            observed_status,
            status
                .filter(|s| (100..=599).contains(s))
                .map(|s| u32::from(s).into())
        );
    }
    error.partial.as_mut().unwrap().order_ids = vec!["7".repeat(32); 20];
    let event = callback(&safe_cex_engine::EngineUnknownOutcome {
        now: START,
        command: COMMAND,
        request: safe_cex_engine::RequestId(1),
        status: None,
        error: &error,
    });
    let ids = event
        .fields
        .iter()
        .find(|(key, _)| *key == "placedOrderIds")
        .unwrap()
        .1
        .as_str()
        .unwrap();
    assert!(ids.len() <= safe_cex_engine::log::MAX_LOG_BYTES);
    assert_eq!(
        ids.split(',').count(),
        15,
        "full-width IDs must not hit log truncation"
    );
    assert_unknown_event(
        &[Action::Notice(Notice::Event(event))],
        Some(safe_cex_engine::RequestId(1)),
    );
}

#[test]
fn unknown_hook_accepted_prefix_retains_native_ids_for_both_uncertainty_sources() {
    for frame_fed in [false, true] {
        for status in [200, 503] {
            let mut engine = telemetry_engine(frame_fed);
            place(&mut engine, 2);
            let first = packet(&collect(&mut engine, START));
            let next = acknowledge(&mut engine, &first, START + 1., 901);
            let second = packet(&next);
            let actions = respond(
                &mut engine,
                &second,
                START + 2.,
                status,
                r#"{"code":80012,"msg":"hostile"}"#,
            );
            assert_eq!(failures(&actions)[0].outcome, Some(Outcome::Unknown));
            assert_unknown_event(&actions, (status == 503).then_some(second.id));
            assert!(
                unknown_events(&actions)[0]
                    .fields
                    .contains(&("placedOrderIds", "901".into()))
            );
        }
    }
}

#[test]
fn unknown_hook_engine_sealed_emits_once_in_both_modes_and_delivery_shapes() {
    for frame_fed in [false, true] {
        for split in [false, true] {
            for status in [408, 429, 503] {
                let mut engine = telemetry_engine(frame_fed);
                place(&mut engine, 1);
                let first = packet(&collect(&mut engine, START));
                assert_eq!(body(&first)["quantity"], 0.01);
                let actions = if split {
                    engine.handle(
                        START + 1.,
                        Event::HttpStart {
                            request: first.id,
                            status,
                            headers: "",
                        },
                    );
                    engine.handle(
                        START + 2.,
                        Event::HttpChunk {
                            request: first.id,
                            data: br#"{"code":0,"data":{"orderId":"hostile"}}"#,
                        },
                    );
                    engine.handle(START + 3., Event::HttpEnd { request: first.id });
                    collect(&mut engine, START + 3.)
                } else {
                    respond(
                        &mut engine,
                        &first,
                        START + 3.,
                        status,
                        r#"{"code":0,"data":{"orderId":"hostile"}}"#,
                    )
                };
                assert_eq!(failures(&actions).len(), 1);
                assert_eq!(failures(&actions)[0].outcome, Some(Outcome::Unknown));
                assert_unknown_event(&actions, Some(first.id));
                assert!(writes(&actions).is_empty());
                let late = respond(&mut engine, &first, START + 4., status, "hostile");
                assert!(unknown_events(&late).is_empty());
            }
        }
        let mut engine = telemetry_engine(frame_fed);
        place(&mut engine, 1);
        let first = packet(&collect(&mut engine, START));
        engine.handle(START + 1., Event::HttpFailed {
            request: first.id,
            error: "hostile https://venue.test/openApi?apiKey=primary-key&signature=payload body={}",
        });
        let actions = collect(&mut engine, START + 1.);
        assert_unknown_event(&actions, Some(first.id));
        assert!(writes(&actions).is_empty());
        engine.handle(
            START + 2.,
            Event::HttpFailed {
                request: first.id,
                error: "duplicate",
            },
        );
        assert!(unknown_events(&collect(&mut engine, START + 2.)).is_empty());
    }
}

#[test]
fn unknown_hook_native_unknown_is_once_and_definite_refusal_or_success_is_zero() {
    for frame_fed in [false, true] {
        for (body, unknown) in [
            (
                r#"{"code":80012,"msg":"hostile https://venue.test?signature=payload"}"#,
                true,
            ),
            ("hostile malformed body", true),
            (r#"{"code":100400,"msg":"bad parameter"}"#, false),
            (r#"{"code":0,"data":{"orderId":"accepted"}}"#, false),
        ] {
            let mut engine = telemetry_engine(frame_fed);
            place(&mut engine, 1);
            let first = packet(&collect(&mut engine, START));
            let actions = respond(&mut engine, &first, START + 1., 200, body);
            if unknown {
                assert_eq!(failures(&actions)[0].outcome, Some(Outcome::Unknown));
                assert_unknown_event(&actions, None);
            } else {
                assert!(unknown_events(&actions).is_empty());
                if let Some(error) = failures(&actions).first() {
                    assert_eq!(error.outcome, Some(Outcome::Rejected));
                }
            }
            assert!(writes(&actions).is_empty());
            assert!(
                unknown_events(&respond(&mut engine, &first, START + 2., 200, body)).is_empty()
            );
        }
    }
}

#[test]
fn unknown_hook_projection_keeps_max_request_decimal_and_discards_untrusted_error_data() {
    let callback = <Bingx as safe_cex_engine::Venue>::unknown_outcome_telemetry().unwrap();
    let error = VenueError::new("hostile https://venue.test/openApi?signature=payload body={}")
        .kind(ErrorKind::Network)
        .outcome(Outcome::Unknown);
    for request in [
        safe_cex_engine::RequestId(0),
        safe_cex_engine::RequestId(u64::MAX),
    ] {
        let event = callback(&safe_cex_engine::EngineUnknownOutcome {
            now: START,
            command: COMMAND,
            request,
            status: None,
            error: &error,
        });
        assert_unknown_event(&[Action::Notice(Notice::Event(event))], Some(request));
    }
}

// A genuine Unknown halts the action, including independent cancels (the README's
// stop-after-UNKNOWN parity exception), so each source reports once at that halt.
#[test]
fn unknown_hook_independent_cancel_halts_and_reports_each_source_once() {
    for frame_fed in [false, true] {
        for (status, body) in [(503, "hostile"), (200, r#"{"code":80012,"msg":"hostile"}"#)] {
            let mut engine = telemetry_engine(frame_fed);
            engine
                .store_mut()
                .set_orders(vec![open_order("old-a"), open_order("old-b")]);
            engine.handle(
                START,
                Event::Command(Command::CancelOrders {
                    command: COMMAND,
                    ids: vec!["old-a".into(), "old-b".into()],
                }),
            );
            let first = cancel_packet(&collect(&mut engine, START));
            let actions = respond(&mut engine, &first, START + 1., status, body);
            assert_eq!(failures(&actions)[0].outcome, Some(Outcome::Unknown));
            assert!(
                !actions.iter().any(|action| matches!(
                    action,
                    Action::Http(request)
                        if request.method == Method::Delete && request.url.contains(ORDER)
                )),
                "no independent cancel after Unknown"
            );
            assert_unknown_event(&actions, (status == 503).then_some(first.id));
        }
    }
}

#[test]
fn ordinary_write_requires_managed_preparation_before_physical_http() {
    let mut engine = engine();
    place(&mut engine, 1);
    let actions = engine.drain_actions().collect::<Vec<_>>();
    assert_eq!(
        actions
            .iter()
            .filter(|action| matches!(action,
                Action::ManagedHttp(action) if matches!(action.as_ref(), HttpAction::Prepare { .. })
            ))
            .count(),
        1,
        "ordinary write bypassed managed Prepare/Bind/Claim"
    );
    assert!(
        writes(&actions).is_empty(),
        "nothing releases before preparation"
    );
}

#[test]
fn eight_serial_calls_keep_each_native_twenty_second_attempt() {
    let mut engine = engine();
    place(&mut engine, 8);
    let mut now = START;
    let mut actions = collect(&mut engine, now);
    for index in 0..8 {
        let request = packet(&actions);
        assert_eq!(
            request.timeout_ms,
            Some(20_000),
            "call {index} physical window"
        );
        now += 19_000.;
        actions = acknowledge(&mut engine, &request, now, 9_000 + index);
    }
    assert_eq!(now - START, 152_000.);
    assert_eq!(
        ids(&actions),
        (9_000..9_008).map(|id| id.to_string()).collect::<Vec<_>>()
    );
}

#[test]
fn first_signature_resend_and_later_single_attempt_calls_keep_native_windows() {
    let mut engine = engine();
    place(&mut engine, 8);
    let mut now = START;
    let mut actions = collect(&mut engine, now);
    for index in 0..8 {
        let first = packet(&actions);
        let request = if index == 0 {
            now += 19_000.;
            actions = signature_refusal(&mut engine, &first, now);
            let second = packet(&actions);
            assert_eq!(
                without_physical_signature(body(&first)),
                without_physical_signature(body(&second))
            );
            assert_ne!(body(&first)["timestamp"], body(&second)["timestamp"]);
            second
        } else {
            first
        };
        assert_eq!(
            request.timeout_ms,
            Some(20_000),
            "fresh native window {index}"
        );
        now += 19_000.;
        actions = acknowledge(&mut engine, &request, now, 9_000 + index);
    }
    assert_eq!(now - START, 171_000.);
    assert_eq!(
        ids(&actions),
        (9_000..9_008).map(|id| id.to_string()).collect::<Vec<_>>()
    );
}

#[test]
fn released_first_attempt_expires_unknown_without_a_generic_retry() {
    let mut engine = engine();
    place(&mut engine, 1);
    let actions = collect(&mut engine, START);
    let request = packet(&actions);
    let mut expired = Vec::new();
    for action in &actions {
        if let Action::SetTimer { timer, at_ms } = action
            && *at_ms <= START + 20_000.
        {
            engine.handle(START + 20_000., Event::TimerFired { timer: *timer });
            expired.extend(collect(&mut engine, START + 20_000.));
        }
    }
    let errors = failures(&expired);
    assert_eq!(
        errors.len(),
        1,
        "released write must have an engine deadline"
    );
    assert_eq!(errors[0].kind, Some(ErrorKind::Timeout));
    assert_eq!(errors[0].outcome, Some(Outcome::Unknown));
    assert_unknown_event(&expired, Some(request.id));
    assert!(writes(&expired).is_empty());
    let late = acknowledge(&mut engine, &request, START + 20_001., 9_000);
    assert!(failures(&late).is_empty());
    assert!(!late.iter().any(|action| matches!(
        action,
        Action::Notice(Notice::CommandDone {
            command: COMMAND,
            ..
        })
    )));
}

fn assert_uncertain_response_never_resends(status: u16, body: &str) {
    let mut engine = engine();
    place(&mut engine, 1);
    let first = packet(&collect(&mut engine, START));
    let actions = respond(&mut engine, &first, START + 1., status, body);
    assert!(
        writes(&actions).is_empty(),
        "unproven or text-only response resent the mutation"
    );
    let errors = failures(&actions);
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].outcome, Some(Outcome::Unknown));
}
#[test]
fn gateway_100001_does_not_grant_a_write_resend() {
    assert_uncertain_response_never_resends(
        503,
        r#"{"code":100001,"msg":"Signature verification failed"}"#,
    );
}
#[test]
fn rate_limited_100001_does_not_grant_a_write_resend() {
    assert_uncertain_response_never_resends(
        429,
        r#"{"code":100001,"msg":"Signature verification failed"}"#,
    );
}
#[test]
fn timeout_status_100001_does_not_grant_a_write_resend() {
    assert_uncertain_response_never_resends(
        408,
        r#"{"code":100001,"msg":"Signature verification failed"}"#,
    );
}
#[test]
fn ambiguous_http_timestamp_refusal_never_resends_a_released_create() {
    for status in [429, 408, 503] {
        let mut engine = engine();
        place(&mut engine, 1);
        let sent = collect(&mut engine, START);
        let first = packet(&sent);
        assert_eq!(
            sent.iter()
                .filter(|action| matches!(action, Action::Http(request) if request.method != Method::Get))
                .count(),
            1,
            "one physically released create"
        );
        let mut after = respond(
            &mut engine,
            &first,
            START + 1.,
            status,
            r#"{"code":109400,"msg":"timestamp is invalid","data":{}}"#,
        );
        // Drive any armed attempt/pacing timer so a parked resend becomes a
        // physical HTTP action before checking that the write was sent once.
        let timers: Vec<_> = after
            .iter()
            .filter_map(|action| match action {
                Action::SetTimer { timer, at_ms } => Some((*timer, *at_ms)),
                _ => None,
            })
            .collect();
        for (timer, at_ms) in timers {
            engine.handle(at_ms, Event::TimerFired { timer });
            after.extend(collect(&mut engine, at_ms));
        }
        assert!(
            !after.iter().any(|action| matches!(action,
                Action::Http(request) if request.method != Method::Get
            )),
            "HTTP {status}/109400 must not release a resend or another write: {after:?}"
        );
        let errors = failures(&after);
        assert_eq!(errors.len(), 1, "HTTP {status}: one terminal failure");
        assert_eq!(errors[0].outcome, Some(Outcome::Unknown));
        assert!(
            errors[0].message.to_ascii_lowercase().contains("confirm"),
            "HTTP {status}: CommandFailed must describe the uncertainty: {:?}",
            errors[0]
        );
        assert!(
            errors[0]
                .message
                .replace("Check your open orders", "Check Open Orders")
                .contains("Check Open Orders"),
            "HTTP {status}: CommandFailed must direct reconciliation: {:?}",
            errors[0]
        );
        assert!(!after.iter().any(|action| matches!(
            action,
            Action::Notice(Notice::CommandDone {
                command: COMMAND,
                ..
            })
        )));
    }
}

#[test]
fn ambiguous_http_timestamp_refusal_fences_writes_until_primary_snapshot() {
    for status in [429, 408, 503] {
        let mut engine = engine();
        place(&mut engine, 1);
        let first = packet(&collect(&mut engine, START));
        let after = respond(
            &mut engine,
            &first,
            START + 1.,
            status,
            r#"{"code":109400,"msg":"timestamp is invalid","data":{}}"#,
        );
        assert_eq!(failures(&after)[0].outcome, Some(Outcome::Unknown));

        // Probe admission before a reconciliation timeout can clear the fence.
        // A distinct client ID ensures the placement hits the symbol fence.
        let mut follow_up = orders(1);
        follow_up[0].client_order_id = Some("follow-up".into());
        engine.handle(
            START + 2.,
            Event::Command(Command::PlaceOrders {
                command: COMMAND + 10,
                orders: follow_up,
            }),
        );
        let held = collect(&mut engine, START + 2.);
        assert!(
            !held.iter().any(|action| matches!(action,
                Action::Http(request) if request.method != Method::Get
            )),
            "HTTP {status}: follow-up placement must stay fenced: {held:?}"
        );
        assert!(
            held.iter().any(|action| matches!(action,
                Action::Notice(Notice::CommandFailed { command, error })
                    if *command == COMMAND + 10
                        && error.outcome == Some(Outcome::NotSent)
                        && error.message.contains("Check your open orders before placing or editing orders")
            )),
            "HTTP {status}: follow-up must be refused by the placement fence: {held:?}"
        );

        assert_fence_clears_only_on_the_primary_snapshot(&mut engine, &after);
    }
}

#[test]
fn signature_text_without_a_refusal_code_does_not_grant_a_write_resend() {
    assert_uncertain_response_never_resends(
        200,
        r#"{"code":80001,"msg":"Signature verification failed after request processing"}"#,
    );
}

#[test]
fn compatibility_primary_recipe_matches_an_independent_oracle_with_secondary_configured() {
    let mut engine = engine();
    place(&mut engine, 1);
    let request = packet(&collect(&mut engine, START));
    let actual = body(&request);
    let expected = oracle::Params::new()
        .str("symbol", "BTC-USDT")
        .str("side", "BUY")
        .str("positionSide", "BOTH")
        .str("type", "LIMIT")
        .num("price", 69_000.)
        .str("timeInForce", "GTC")
        .num("quantity", 0.01)
        .str("clientOrderId", "plan-0")
        .into_request(
            Method::Post,
            ORDER,
            Some(&oracle::Credentials {
                read: None,
                key: "primary-key".into(),
                secret: "primary-secret".into(),
            }),
            actual["timestamp"].as_f64().unwrap(),
        );
    assert_eq!((request.url, request.headers, request.body), expected);
}

#[test]
fn compatibility_one_signature_resend_preserves_identity_and_never_has_a_third_attempt() {
    let mut engine = engine();
    place(&mut engine, 1);
    let first = packet(&collect(&mut engine, START));
    let actions = signature_refusal(&mut engine, &first, START + 1.);
    let second = packet(&actions);
    assert_eq!(
        without_physical_signature(body(&first)),
        without_physical_signature(body(&second))
    );
    assert_eq!(body(&second)["clientOrderId"], "plan-0");
    assert_ne!(body(&first)["timestamp"], body(&second)["timestamp"]);
    let actions = signature_refusal(&mut engine, &second, START + 2.);
    assert!(writes(&actions).is_empty());
    assert_eq!(failures(&actions).len(), 1);
    assert_eq!(failures(&actions)[0].outcome, Some(Outcome::Rejected));
}

#[test]
fn compatibility_transport_loss_is_never_resent() {
    let mut engine = engine();
    place(&mut engine, 1);
    let first = packet(&collect(&mut engine, START));
    engine.handle(
        START + 1.,
        Event::HttpFailed {
            request: first.id,
            error: "transport lost",
        },
    );
    let actions = collect(&mut engine, START + 1.);
    assert!(writes(&actions).is_empty());
    assert_eq!(failures(&actions).len(), 1);
    assert_eq!(failures(&actions)[0].outcome, Some(Outcome::Unknown));
}

fn fail_second_after_prefix(uncertain: bool) -> Vec<Action> {
    let mut engine = engine();
    place(&mut engine, 2);
    let first = packet(&collect(&mut engine, START));
    let actions = acknowledge(&mut engine, &first, START + 1., 9_000);
    let second = packet(&actions);
    if uncertain {
        engine.handle(
            START + 2.,
            Event::HttpFailed {
                request: second.id,
                error: "transport lost",
            },
        );
        collect(&mut engine, START + 2.)
    } else {
        respond(
            &mut engine,
            &second,
            START + 2.,
            200,
            r#"{"code":80014,"msg":"Invalid parameter"}"#,
        )
    }
}
#[test]
fn compatibility_accepted_prefix_survives_a_later_uncertain_write() {
    let actions = fail_second_after_prefix(true);
    let errors = failures(&actions);
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].outcome, Some(Outcome::Unknown));
    assert_eq!(
        errors[0]
            .partial
            .as_ref()
            .map(|partial| partial.order_ids.clone()),
        Some(vec!["9000".into()])
    );
    assert!(writes(&actions).is_empty());
}
#[test]
fn compatibility_accepted_prefix_is_known_partial_after_a_proven_refusal() {
    let actions = fail_second_after_prefix(false);
    let errors = failures(&actions);
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].outcome, None);
    assert_eq!(
        errors[0]
            .partial
            .as_ref()
            .map(|partial| partial.order_ids.clone()),
        Some(vec!["9000".into()])
    );
}

#[test]
fn absent_position_state_halts_serial_placements_without_losing_accepted_prefix() {
    use safe_cex_engine::write_plan::ElementResult;
    for status in [200, 400] {
        for frame_fed in [false, true] {
            for accepted_prefix in [false, true] {
                let mut engine = telemetry_engine(frame_fed);
                place(&mut engine, 3);
                let first = packet(&collect(&mut engine, START));
                let request = if accepted_prefix {
                    packet(&acknowledge(&mut engine, &first, START + 1., 9_000))
                } else {
                    first
                };
                let actions = respond(
                    &mut engine,
                    &request,
                    START + 2.,
                    status,
                    r#"{"code":109420,"msg":"No position exists for the specified symbol"}"#,
                );
                assert!(
                    writes(&actions).is_empty(),
                    "Unknown must stop later orders"
                );
                let errors = failures(&actions);
                assert_eq!(errors.len(), 1);
                let error = errors[0];
                assert_eq!(error.outcome, Some(Outcome::Unknown));
                assert!(error.cause_code.is_none());
                let rows = error.elements.as_ref().expect("complete placement report");
                assert_eq!(rows.len(), 3);
                let failed = usize::from(accepted_prefix);
                assert!(
                    matches!(&rows[failed].result, ElementResult::Unknown { error }
                    if error.cause_code.is_none())
                );
                for row in &rows[failed + 1..] {
                    assert!(matches!(
                        &row.result,
                        ElementResult::NotSent { error: None }
                    ));
                }
                if accepted_prefix {
                    assert_eq!(
                        error.partial.as_ref().unwrap().order_ids,
                        vec!["9000".to_string()]
                    );
                }
                assert!(writes(&collect(&mut engine, START + 3.)).is_empty());
            }
        }
    }
}

#[test]
fn compatibility_invalid_later_order_refuses_before_the_first_write() {
    let mut engine = engine();
    let mut orders = orders(2);
    orders[1].amount = f64::NAN;
    engine.handle(
        START,
        Event::Command(Command::PlaceOrders {
            command: COMMAND,
            orders,
        }),
    );
    let actions = collect(&mut engine, START);
    assert!(writes(&actions).is_empty());
    assert_eq!(failures(&actions).len(), 1);
}

#[test]
fn compatibility_eight_serial_native_successes_keep_all_ids_in_order() {
    let mut engine = engine();
    place(&mut engine, 8);
    let mut actions = collect(&mut engine, START);
    for index in 0..8 {
        let request = packet(&actions);
        actions = acknowledge(
            &mut engine,
            &request,
            START + (index + 1) as f64 * 19_000.,
            9_000 + index,
        );
    }
    assert_eq!(
        ids(&actions),
        (9_000..9_008).map(|id| id.to_string()).collect::<Vec<_>>()
    );
}

fn open_order(id: &str) -> safe_cex_engine::model::Order {
    use safe_cex_engine::model::{Order, OrderSide, OrderStatus, OrderType};
    Order {
        id: id.into(),
        parent_id: None,
        status: OrderStatus::Open,
        symbol: "BTCUSDT".into(),
        kind: OrderType::Limit,
        side: OrderSide::Buy,
        price: 69000.,
        amount: 0.01,
        filled: 0.,
        remaining: 0.01,
        reduce_only: false,
        close: None,
        // TEAL-196: a plain client ID, as BingX rows carry. An ID-less entry's
        // cancel now runs serially with an open-orders read, which would turn
        // these independent-cancel pins into cascade tests.
        client_order_id: Some(format!("plain-{id}")),
        time_in_force: None,
        last_update: 0.,
        trigger_type: None,
        take_profit: None,
        stop_loss: None,
        extra: None,
    }
}
fn cancel_packet(actions: &[Action]) -> HttpRequest {
    actions
        .iter()
        .find_map(|a| match a {
            Action::Http(r) if r.method == Method::Delete && r.url.contains(ORDER) => {
                Some(r.clone())
            }
            _ => None,
        })
        .expect("one independent cancel")
}
fn status_read(actions: &[Action]) -> HttpRequest {
    let reads: Vec<_> = actions
        .iter()
        .filter_map(|action| match action {
            Action::Http(r) if r.method == Method::Get && r.url.contains("/trade/order?") => {
                Some(r.clone())
            }
            _ => None,
        })
        .collect();
    assert_eq!(reads.len(), 1, "one read of the gone order's own status");
    reads[0].clone()
}
fn order_reads(actions: &[Action]) -> Vec<HttpRequest> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Http(r) if r.method == Method::Get && r.url.contains("/trade/openOrders") => {
                Some(r.clone())
            }
            _ => None,
        })
        .collect()
}
#[test]
fn absent_cancel_keeps_the_row_until_a_fresh_managed_reconciliation_read() {
    let mut e = engine();
    e.store_mut().set_orders(vec![open_order("old")]);
    e.handle(
        START,
        Event::Command(Command::CancelOrders {
            command: COMMAND,
            ids: vec!["old".into()],
        }),
    );
    let r = cancel_packet(&collect(&mut e, START));
    let actions = respond(
        &mut e,
        &r,
        START + 1.,
        200,
        r#"{"code":80016,"msg":"order not exist"}"#,
    );
    assert_eq!(
        e.store().order("old").unwrap().status,
        safe_cex_engine::model::OrderStatus::Open,
        "Satisfied(Cancel) must not publish a cancelled row"
    );
    let reads = order_reads(&actions);
    assert_eq!(
        reads.len(),
        1,
        "absent cancel requires one fresh-owner reconciliation"
    );
    assert_eq!(reads[0].timeout_ms, Some(20_000));
    let status = status_read(&actions);
    let done = respond(
        &mut e,
        &reads[0],
        START + 2.,
        200,
        r#"{"code":0,"data":{"orders":[]}}"#,
    );
    assert!(e.store().orders().is_empty());
    assert!(failures(&done).is_empty());
    let done = respond(
        &mut e,
        &status,
        START + 3.,
        200,
        r#"{"code":0,"data":{"order":{"orderId":"old","status":"CANCELLED"}}}"#,
    );
    assert_eq!(ids(&done), Vec::<String>::new());
}
// PARITY-EXCEPTION: stop-after-UNKNOWN (Sean/daxx, 2026-11-08); TS continues at
// packages/safe-cex/src/__tests__/reference/bingx/bingx.exchange.ts:940-962.
#[test]
fn independent_cancel_unknown_halts_the_sibling_without_retry() {
    let mut e = engine();
    e.store_mut()
        .set_orders(vec![open_order("old-a"), open_order("old-b")]);
    e.handle(
        START,
        Event::Command(Command::CancelOrders {
            command: COMMAND,
            ids: vec!["old-a".into(), "old-b".into()],
        }),
    );
    let first = cancel_packet(&collect(&mut e, START));
    let next = respond(
        &mut e,
        &first,
        START + 1.,
        503,
        r#"{"code":100001,"msg":"Signature verification failed"}"#,
    );
    assert!(writes(&next).is_empty(), "Unknown halts the action");
    assert_eq!(failures(&next).len(), 1);
    let error = &failures(&next)[0];
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert!(
        error.message.contains(
            "We couldn’t confirm the cancel of your BTCUSDT order, so it may still be open."
        ),
        "{}",
        error.message
    );
    let rows = error.elements.as_ref().expect("complete cancel report");
    assert_eq!(rows.len(), 2);
    assert!(matches!(
        &rows[0].result,
        safe_cex_engine::write_plan::ElementResult::Unknown { .. }
    ));
    assert!(matches!(
        &rows[1].result,
        safe_cex_engine::write_plan::ElementResult::NotSent { .. }
    ));
    assert_eq!(
        e.store().order("old-a").unwrap().status,
        safe_cex_engine::model::OrderStatus::Open
    );
    assert_eq!(
        e.store().order("old-b").unwrap().status,
        safe_cex_engine::model::OrderStatus::Open
    );
}
#[test]
fn refused_envelope_with_an_id_is_unproven_evidence_and_never_a_clean_refusal() {
    let mut e = engine();
    place(&mut e, 1);
    let first = packet(&collect(&mut e, START));
    let done = respond(
        &mut e,
        &first,
        START + 1.,
        200,
        r#"{"code":80014,"msg":"Invalid parameter","data":{"orderId":"possible-effect"}}"#,
    );
    let errors = failures(&done);
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].outcome, Some(Outcome::Unknown));
    assert_eq!(
        errors[0].partial.as_ref().unwrap().order_ids,
        ["possible-effect"]
    );
}

#[test]
fn tuple_shaped_acknowledgements_never_prove_a_placement() {
    for body in [
        r#"[0,"",{"orderId":"tuple"}]"#,
        r#"{"code":0,"data":["tuple"]}"#,
        r#"{"code":0,"data":{"order":["tuple"]}}"#,
    ] {
        assert_uncertain_response_never_resends(200, body);
    }
}

#[test]
fn forced_reconciliation_never_reuses_or_is_cleared_by_an_older_snapshot() {
    for old_first in [true, false] {
        for old_failed in [true, false] {
            let mut e = engine();
            e.store_mut()
                .set_orders(vec![open_order("old-a"), open_order("old-b")]);
            e.handle(
                START,
                Event::Command(Command::CancelOrders {
                    command: COMMAND,
                    ids: vec!["old-a".into()],
                }),
            );
            let first = cancel_packet(&collect(&mut e, START));
            let actions = respond(
                &mut e,
                &first,
                START + 1.,
                200,
                r#"{"code":80016,"msg":"order not exist"}"#,
            );
            let old = order_reads(&actions).remove(0);
            e.handle(
                START + 2.,
                Event::Command(Command::CancelOrders {
                    command: COMMAND + 1,
                    ids: vec!["old-b".into()],
                }),
            );
            let second = cancel_packet(&collect(&mut e, START + 2.));
            let actions = respond(
                &mut e,
                &second,
                START + 3.,
                200,
                r#"{"code":80016,"msg":"order not exist"}"#,
            );
            let fresh = order_reads(&actions);
            assert_eq!(
                fresh.len(),
                1,
                "an in-flight old read must not suppress a fresh owner"
            );
            assert_ne!(fresh[0].id, old.id);
            let complete_old = |e: &mut Engine<Bingx>, now: f64| {
                if old_failed {
                    e.handle(
                        now,
                        Event::HttpFailed {
                            request: old.id,
                            error: "old read lost",
                        },
                    );
                    collect(e, now)
                } else {
                    respond(
                        e,
                        &old,
                        now,
                        200,
                        r#"{"code":0,"data":{"orders":[{"orderId":"old-a","symbol":"BTC-USDT","type":"LIMIT","side":"BUY","status":"NEW","origQty":"0.01","executedQty":"0","price":"69000","positionSide":"BOTH","timeInForce":"GTC"}]}}"#,
                    )
                }
            };
            if old_first {
                let stale = complete_old(&mut e, START + 4.);
                assert!(
                    order_reads(&stale).is_empty(),
                    "stale completion must keep the newer reservation"
                );
            }
            let done = respond(
                &mut e,
                &fresh[0],
                START + 5.,
                200,
                r#"{"code":0,"data":{"orders":[]}}"#,
            );
            assert!(order_reads(&done).is_empty());
            assert!(e.store().orders().is_empty());
            if !old_first {
                let stale = complete_old(&mut e, START + 6.);
                assert!(order_reads(&stale).is_empty());
                assert!(
                    e.store().orders().is_empty(),
                    "old snapshot resurrected a cancelled/absent row"
                );
            }
        }
    }
}

#[test]
fn an_absent_code_with_a_failed_cancel_list_is_not_satisfied() {
    let mut e = engine();
    e.store_mut().set_orders(vec![open_order("old")]);
    e.handle(
        START,
        Event::Command(Command::CancelOrders {
            command: COMMAND,
            ids: vec!["old".into()],
        }),
    );
    let r = cancel_packet(&collect(&mut e, START));
    let actions = respond(
        &mut e,
        &r,
        START + 1.,
        200,
        r#"{"code":80016,"msg":"order not exist","data":{"failed":["old"]}}"#,
    );
    assert_eq!(failures(&actions).len(), 1);
    assert_eq!(failures(&actions)[0].outcome, Some(Outcome::Unknown));
    assert_eq!(
        e.store().order("old").unwrap().status,
        safe_cex_engine::model::OrderStatus::Open
    );
}

#[test]
fn deeply_nested_object_acknowledgements_keep_the_parser_depth_limit() {
    let mut e = engine();
    place(&mut e, 1);
    let r = packet(&collect(&mut e, START));
    let nested = format!(
        "{}{}{}",
        "{\"order\":".repeat(140),
        r#"{"orderId":"too-deep"}"#,
        "}".repeat(140)
    );
    let body = format!(r#"{{"code":0,"data":{nested}}}"#);
    let actions = respond(&mut e, &r, START + 1., 200, &body);
    assert_eq!(failures(&actions).len(), 1);
    assert_eq!(failures(&actions)[0].outcome, Some(Outcome::Unknown));
    assert!(writes(&actions).is_empty());
}

#[test]
fn native_ack_state_cannot_be_used_as_a_signature_refusal_or_absence_proof() {
    let mut e = engine();
    place(&mut e, 1);
    let r = packet(&collect(&mut e, START));
    let actions = respond(
        &mut e,
        &r,
        START + 1.,
        200,
        r#"{"code":100001,"msg":"Signature verification failed","data":{"status":"NEW"}}"#,
    );
    assert!(
        writes(&actions).is_empty(),
        "acknowledged state forbids resend"
    );
    assert_eq!(failures(&actions)[0].outcome, Some(Outcome::Unknown));

    let mut e = engine();
    e.store_mut().set_orders(vec![open_order("old")]);
    e.handle(
        START,
        Event::Command(Command::CancelOrders {
            command: COMMAND,
            ids: vec!["old".into()],
        }),
    );
    let r = cancel_packet(&collect(&mut e, START));
    let actions = respond(
        &mut e,
        &r,
        START + 1.,
        200,
        r#"{"code":80016,"msg":"order not exist","data":{"status":"NEW"}}"#,
    );
    assert_eq!(failures(&actions).len(), 1);
    assert_eq!(failures(&actions)[0].outcome, Some(Outcome::Unknown));
}

fn api_key(request: &HttpRequest) -> &str {
    request
        .headers
        .iter()
        .find(|(name, _)| *name == "X-BX-APIKEY")
        .map(|(_, key)| key.as_ref())
        .expect("signed read")
}
fn cancel_all(engine: &mut Engine<Bingx>, command: u32, now: f64) -> Vec<Action> {
    engine.handle(
        now,
        Event::Command(Command::CancelSymbolOrders {
            command,
            symbol: "BTCUSDT".into(),
        }),
    );
    collect(engine, now)
}
fn cancel_all_sent(actions: &[Action]) -> bool {
    actions.iter().any(|a| {
        matches!(a, Action::Http(r) if r.method == Method::Delete && r.url.contains("/trade/allOpenOrders"))
    })
}
fn fenced(actions: &[Action], command: u32) -> bool {
    actions.iter().any(|a| {
        matches!(a, Action::Notice(Notice::CommandFailed { command: id, error })
            if *id == command
                && error.message.starts_with("An earlier order hasn’t been confirmed."))
    })
}
/// The clearing snapshot is Primary-signed even with a read key configured, and
/// another placement is refused until it commits. Cancel-all goes out meanwhile.
fn assert_fence_clears_only_on_the_primary_snapshot(
    engine: &mut Engine<Bingx>,
    actions: &[Action],
) {
    let reads = order_reads(actions);
    assert_eq!(reads.len(), 1, "one fresh reconciliation snapshot");
    assert_eq!(api_key(&reads[0]), "primary-key", "PostUnknownOrderRead");
    place(engine, 1);
    assert!(fenced(&collect(engine, START + 2.), COMMAND));
    respond(
        engine,
        &reads[0],
        START + 4.,
        200,
        r#"{"code":0,"data":{"orders":[]}}"#,
    );
    place(engine, 1);
    assert!(
        !fenced(&collect(engine, START + 5.), COMMAND),
        "a clean snapshot clears the fence"
    );
    let cancelling = cancel_all(engine, COMMAND + 1, START + 6.);
    assert!(!fenced(&cancelling, COMMAND + 1));
}

/// An Unknown create may land after the native DELETE: cancel-all goes out, and is not
/// confirmed even when BingX answers success.
#[test]
fn cancel_all_goes_out_beside_a_lost_create() {
    let mut e = engine();
    place(&mut e, 1);
    let first = packet(&collect(&mut e, START));
    e.handle(
        START + 1.,
        Event::HttpFailed {
            request: first.id,
            error: "transport lost",
        },
    );
    collect(&mut e, START + 1.);
    let actions = cancel_all(&mut e, COMMAND, START + 2.);
    let request = (actions.iter())
        .find_map(|action| match action {
            Action::Http(r) if r.url.contains("/trade/allOpenOrders") => Some(r.clone()),
            _ => None,
        })
        .expect("the cancel-all goes out");
    let answered = respond(
        &mut e,
        &request,
        START + 3.,
        200,
        r#"{"code":0,"data":{"success":[],"failed":[]}}"#,
    );
    let error = &failures(&answered)[0];
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert!(error.message.contains("may still be open"), "{error:?}");
}

#[test]
fn lost_create_fences_the_symbol_until_the_fresh_primary_read() {
    let mut e = engine();
    place(&mut e, 1);
    let first = packet(&collect(&mut e, START));
    e.handle(
        START + 1.,
        Event::HttpFailed {
            request: first.id,
            error: "transport lost",
        },
    );
    let actions = collect(&mut e, START + 1.);
    assert_eq!(failures(&actions)[0].outcome, Some(Outcome::Unknown));
    let reads = order_reads(&actions);
    assert_eq!(reads.len(), 1, "one fresh reconciliation snapshot");
    assert_eq!(api_key(&reads[0]), "primary-key", "PostUnknownOrderRead");
    assert_fence_clears_only_on_the_primary_snapshot(&mut e, &actions);
}

#[test]
fn an_absent_cancel_reads_once_and_blocks_no_new_order() {
    let mut e = engine();
    e.store_mut().set_orders(vec![open_order("old")]);
    e.handle(
        START,
        Event::Command(Command::CancelOrders {
            command: COMMAND,
            ids: vec!["old".into()],
        }),
    );
    let r = cancel_packet(&collect(&mut e, START));
    let actions = respond(
        &mut e,
        &r,
        START + 1.,
        200,
        r#"{"code":80016,"msg":"order not exist"}"#,
    );
    assert!(failures(&actions).is_empty());
    let reads = order_reads(&actions);
    assert_eq!(reads.len(), 1, "one fresh order read");
    assert_eq!(api_key(&reads[0]), "primary-key");
    // It may have filled: it stays counted until the read answers.
    assert_eq!(
        e.store().order("old").expect("still listed").status,
        safe_cex_engine::model::OrderStatus::Open
    );
    place(&mut e, 1);
    let placed = collect(&mut e, START + 2.);
    let order = packet(&placed);
    assert!(order_reads(&placed).is_empty(), "no second read");
    let mut actions = [
        actions,
        placed,
        acknowledge(&mut e, &order, START + 3., 77),
        respond(
            &mut e,
            &reads[0],
            START + 4.,
            200,
            r#"{"code":0,"data":{"orders":[]}}"#,
        ),
    ]
    .concat();
    // The placement touched the market after that read left, so the engine asks again.
    assert!(e.store().order("old").is_some());
    let mut now = START + 4.;
    while order_reads(&actions).len() < 2 {
        let (timer, at) = actions
            .iter()
            .filter_map(|action| match action {
                Action::SetTimer { timer, at_ms } if *at_ms > now => Some((*timer, *at_ms)),
                _ => None,
            })
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .expect("a re-ask is armed");
        now = at;
        assert!(now < START + 10_000., "asked again promptly");
        e.handle(now, Event::TimerFired { timer });
        actions.extend(collect(&mut e, now));
    }
    respond(
        &mut e,
        &order_reads(&actions)[1],
        now + 1.,
        200,
        r#"{"code":0,"data":{"orders":[]}}"#,
    );
    assert!(e.store().order("old").is_none(), "the read drops it");
}

#[test]
fn an_order_read_epoch_cannot_clear_a_later_concurrent_unknown_write() {
    let mut e = engine();
    place(&mut e, 1);
    let first = packet(&collect(&mut e, START));
    let mut second_orders = orders(1);
    second_orders[0].client_order_id = Some("epoch-second".into());
    e.handle(
        START + 0.5,
        Event::Command(Command::PlaceOrders {
            command: COMMAND + 1,
            orders: second_orders,
        }),
    );
    let second = packet(&collect(&mut e, START + 0.5));
    e.handle(
        START + 1.,
        Event::HttpFailed {
            request: first.id,
            error: "first unknown",
        },
    );
    let after_first = collect(&mut e, START + 1.);
    let old = order_reads(&after_first);
    assert_eq!(old.len(), 1);
    e.handle(
        START + 2.,
        Event::HttpFailed {
            request: second.id,
            error: "later unknown",
        },
    );
    let after_second = collect(&mut e, START + 2.);
    let fresh = order_reads(&after_second);
    assert_eq!(fresh.len(), 1);
    assert_ne!(old[0].id, fresh[0].id);
    assert_eq!(api_key(&old[0]), "primary-key");
    assert_eq!(api_key(&fresh[0]), "primary-key");
    respond(
        &mut e,
        &old[0],
        START + 3.,
        200,
        r#"{"code":0,"data":{"orders":[]}}"#,
    );
    let retry = |e: &mut Engine<Bingx>, command, now| {
        let mut retried = orders(1);
        retried[0].client_order_id = Some(format!("epoch-{command}"));
        let orders = retried;
        e.handle(
            now,
            Event::Command(Command::PlaceOrders { command, orders }),
        );
        fenced(&collect(e, now), command)
    };
    assert!(retry(&mut e, COMMAND + 2, START + 4.));
    respond(
        &mut e,
        &fresh[0],
        START + 5.,
        200,
        r#"{"code":0,"data":{"orders":[]}}"#,
    );
    assert!(!retry(&mut e, COMMAND + 3, START + 6.));
}

fn coded_placement(e: &mut Engine<Bingx>, code: i64) -> Vec<Action> {
    place(e, 1);
    let write = packet(&collect(e, START));
    let body = format!(r#"{{"code":{code},"msg":"native"}}"#);
    respond(e, &write, START + 1., 200, &body)
}
fn failed_outcome(actions: &[Action]) -> Option<Outcome> {
    actions.iter().find_map(|a| match a {
        Action::Notice(Notice::CommandFailed { error, .. }) => error.outcome,
        _ => None,
    })
}

#[test]
fn documented_coded_refusals_leave_no_fence() {
    for code in [
        101201, 101206, 101415, 101485, 110287, 110413, 110424, 112414,
    ] {
        let mut e = engine();
        let settled = coded_placement(&mut e, code);
        assert_eq!(failed_outcome(&settled), Some(Outcome::Rejected), "{code}");
        assert!(order_reads(&settled).is_empty(), "{code}");
        place(&mut e, 1);
        assert_eq!(writes(&collect(&mut e, START + 2.)).len(), 1, "{code}");
    }
}

#[test]
fn undocumented_duplicate_and_unlisted_codes_stay_unknown_until_the_next_read() {
    for code in [987_654, 101_481, 109_201, 102_201, 110_500] {
        let mut e = engine();
        let settled = coded_placement(&mut e, code);
        assert_eq!(failed_outcome(&settled), Some(Outcome::Unknown), "{code}");
        let read = order_reads(&settled)
            .pop()
            .expect("the read starts with the answer");
        place(&mut e, 1);
        assert!(
            writes(&collect(&mut e, START + 2.)).is_empty(),
            "{code}: fenced"
        );
        respond(
            &mut e,
            &read,
            START + 3.,
            200,
            r#"{"code":0,"data":{"orders":[]}}"#,
        );
        place(&mut e, 1);
        assert_eq!(writes(&collect(&mut e, START + 4.)).len(), 1, "{code}");
    }
}

#[test]
fn missing_order_cancel_uses_the_existing_primary_read_and_blocks_nothing() {
    for body in [
        r#"{"code":109400,"msg":"order not exist"}"#,
        r#"{"code":109421,"msg":"order does not exist"}"#,
    ] {
        let mut e = engine();
        e.store_mut().set_orders(vec![open_order("old")]);
        e.handle(
            START,
            Event::Command(Command::CancelOrders {
                command: COMMAND,
                ids: vec!["old".into()],
            }),
        );
        let cancel = cancel_packet(&collect(&mut e, START));
        let actions = respond(&mut e, &cancel, START + 1., 200, body);
        assert!(
            failures(&actions).is_empty(),
            "{body}: {:?}",
            failures(&actions)
        );
        assert_eq!(
            e.store().order("old").unwrap().status,
            safe_cex_engine::model::OrderStatus::Open
        );
        let done = respond(
            &mut e,
            &status_read(&actions),
            START + 2.,
            200,
            r#"{"code":0,"data":{"order":{"orderId":"old","status":"FILLED"}}}"#,
        );
        let error = failures(&done)[0];
        assert_eq!(error.outcome, Some(Outcome::Rejected));
        assert_eq!(
            error.cause_code,
            Some(safe_cex_engine::ErrorCause::OrderGone)
        );
        let reads = order_reads(&actions);
        assert_eq!(reads.len(), 1, "one fresh order read");
        assert_eq!(api_key(&reads[0]), "primary-key");
        let admitted = cancel_all(&mut e, COMMAND + 1, START + 3.);
        assert!(cancel_all_sent(&admitted), "a cancel blocks nothing");
    }
}

#[test]
fn generic_invalid_parameter_text_is_not_a_missing_order_cancel_or_a_resend() {
    for message in ["invalid symbol", "order not exist: invalid symbol"] {
        let mut e = engine();
        e.store_mut().set_orders(vec![open_order("old")]);
        e.handle(
            START,
            Event::Command(Command::CancelOrders {
                command: COMMAND,
                ids: vec!["old".into()],
            }),
        );
        let cancel = cancel_packet(&collect(&mut e, START));
        let actions = respond(
            &mut e,
            &cancel,
            START + 1.,
            200,
            &json!({"code":109400,"msg":message}).to_string(),
        );
        assert_eq!(failures(&actions)[0].kind, Some(ErrorKind::InvalidInput));
        assert_eq!(failures(&actions)[0].outcome, Some(Outcome::Rejected));
        assert!(writes(&actions).is_empty());
        assert!(order_reads(&actions).is_empty());
        assert_eq!(
            e.store().order("old").unwrap().status,
            safe_cex_engine::model::OrderStatus::Open
        );
    }
}

#[test]
fn engine_ambiguity_429_signature_body_cannot_resend() {
    assert_uncertain_response_never_resends(
        429,
        r#"{"code":100001,"msg":"Signature verification failed"}"#,
    );
}

/// A follow-up read after an accepted entry cancel reports Unknown only when its
/// command seals Unknown, and then exactly once.
#[test]
fn unknown_hook_follow_up_read_after_an_accepted_cancel_matches_its_outcome() {
    const ENTRY: &str = "9223372036854775806";
    let entry = format!(
        r#"{{"code":0,"msg":"","data":{{"order":{{"symbol":"BTC-USDT","orderId":{ENTRY},"side":"BUY","positionSide":"BOTH","type":"LIMIT","origQty":"0.0100","price":"69000.0","executedQty":"0.0000","avgPrice":"0.0","status":"CANCELLED","time":1000,"updateTime":900000,"workingType":"MARK_PRICE"}}}}}}"#
    );
    let mut seen = Vec::new();
    for case in ["lost", "coded", "not-json", "conditional-open"] {
        let mut e = engine();
        e.store_mut()
            .set_orders(vec![safe_cex_engine::model::Order {
                client_order_id: None,
                ..open_order(ENTRY)
            }]);
        e.handle(
            START,
            Event::Command(Command::CancelOrders {
                command: COMMAND,
                ids: vec![ENTRY.into()],
            }),
        );
        let cancel = cancel_packet(&collect(&mut e, START));
        let read = order_reads(&respond(&mut e, &cancel, START + 1., 200, &entry));
        assert_eq!(read.len(), 1, "{case}");
        let actions = match case {
            "lost" => {
                e.handle(
                    START + 2.,
                    Event::HttpFailed {
                        request: read[0].id,
                        error: "connection lost",
                    },
                );
                collect(&mut e, START + 2.)
            }
            "coded" => respond(
                &mut e,
                &read[0],
                START + 2.,
                200,
                r#"{"code":100500,"msg":"internal error"}"#,
            ),
            "not-json" => respond(&mut e, &read[0], START + 2., 200, "not json"),
            "conditional-open" => respond(
                &mut e,
                &read[0],
                START + 2.,
                200,
                r#"{"code":0,"msg":"","data":{"orders":[{"symbol":"BTC-USDT","orderId":701,"side":"SELL","positionSide":"BOTH","type":"TRIGGER_MARKET","origQty":"0.0100","price":"0.0","executedQty":"0.0000","stopPrice":"60000.0","status":"NEW","time":1100,"updateTime":1100,"clientOrderId":"","workingType":"MARK_PRICE"}]}}"#,
            ),
            _ => unreachable!(),
        };
        let outcome = failures(&actions).first().and_then(|error| error.outcome);
        assert!(!failures(&actions).is_empty(), "{case}: visible failure");
        seen.push((case, outcome, unknown_events(&actions).len()));
    }
    assert!(
        seen.iter()
            .all(|(_, outcome, count)| *count == usize::from(*outcome == Some(Outcome::Unknown))),
        "{seen:?}"
    );
}

/// An accepted reply whose order ID overflows the engine's identity budget seals
/// Unknown and reports once, with the oversized ID scrubbed; boundary IDs succeed.
#[test]
fn unknown_hook_oversized_accepted_order_id_reports_once_without_the_id() {
    for frame_fed in [false, true] {
        for (length, unknown) in [(32, false), (1024, false), (1025, true), (4096, true)] {
            let mut e = telemetry_engine(frame_fed);
            place(&mut e, 1);
            let first = packet(&collect(&mut e, START));
            let actions = respond(
                &mut e,
                &first,
                START + 1.,
                200,
                &json!({"code": 0, "msg": "", "data": {"orderId": "7".repeat(length)}}).to_string(),
            );
            let outcome = failures(&actions).first().and_then(|error| error.outcome);
            if unknown {
                assert_eq!(outcome, Some(Outcome::Unknown), "{length}");
                assert_unknown_event(&actions, None);
                assert!(
                    unknown_events(&actions)[0]
                        .fields
                        .contains(&("placedOrderIds", "".into())),
                    "{length}: oversized ID scrubbed"
                );
            } else {
                assert!(failures(&actions).is_empty(), "{length}");
                assert_eq!(ids(&actions), ["7".repeat(length)], "{length}");
                assert!(unknown_events(&actions).is_empty(), "{length}");
            }
            assert!(writes(&actions).is_empty(), "{length}");
            assert!(
                unknown_events(&respond(&mut e, &first, START + 2., 200, "{}")).is_empty(),
                "{length}: late reply"
            );
        }
    }
}
