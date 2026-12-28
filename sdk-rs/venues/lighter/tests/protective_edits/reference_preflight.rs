use super::*;
use safe_cex_engine::Method;

const MARK: &str = r#"{"code":200,"order_book_details":[{"market_id":1,"mark_price":"100"}]}"#;

fn page(robinhood: bool, take_profit: bool) -> (Engine<Lighter>, Vec<u8>) {
    page_with_status(robinhood, take_profit, "mark-price")
}

fn page_with_status(
    robinhood: bool,
    take_profit: bool,
    status: &str,
) -> (Engine<Lighter>, Vec<u8>) {
    page_with_selector(robinhood, take_profit, status, "718895")
}

fn page_with_selector(
    robinhood: bool,
    take_profit: bool,
    status: &str,
    selector: &str,
) -> (Engine<Lighter>, Vec<u8>) {
    let mut opts = Options {
        robinhood,
        testnet: true,
        ..options()
    };
    let (mut source, feeds, _) = ready_feeds(opts.clone(), true);
    let mut row = original();
    row["type"] = json!(if take_profit { 4 } else { 2 });
    row["trigger_price"] = json!(if take_profit { "120" } else { "80" });
    row["price"] = json!(if take_profit { "119" } else { "79" });
    row["trigger_status"] = json!(status);
    message(
        &mut source,
        feeds.private,
        NOW,
        &json!({"channel":"account_all_orders","orders":[row]}).to_string(),
    );
    mark(&mut source, &feeds, NOW, json!({"mark_price":"100"}));
    let frame = source.snapshot_frame(NOW).to_vec();
    opts.application_id = Some(selector.into());
    let mut e = engine(opts);
    e.set_frame_fed().unwrap();
    e.start(NOW);
    let catalogue = request(&mut e, NOW, "orderBookDetails");
    reply(&mut e, &catalogue, 200, META);
    safe_cex_engine::test_support::prepared_actions(&mut e, NOW);
    e.apply_frame(NOW, &frame, true).unwrap();
    (e, frame)
}

fn edit(e: &mut Engine<Lighter>, now: f64, tp: bool) {
    e.handle(
        now,
        Event::Command(Command::AmendOrder {
            command: 8,
            id: "42".into(),
            price: Some(if tp { 115. } else { 85. }),
            amount: Some(1.),
        }),
    );
}

fn read(e: &mut Engine<Lighter>, now: f64) -> HttpRequest {
    let out = safe_cex_engine::test_support::prepared_actions(e, now);
    let requests: Vec<_> = out
        .iter()
        .filter_map(|a| match a {
            Action::Http(r) => Some(r),
            _ => None,
        })
        .collect();
    assert_eq!(requests.len(), 1, "{out:?}");
    let r = requests[0];
    assert!(
        r.url.ends_with("/api/v1/orderBookDetails?market_id=1"),
        "{r:?}"
    );
    assert_eq!(r.method, Method::Get);
    assert!(
        r.headers
            .iter()
            .all(|(h, _)| !h.eq_ignore_ascii_case("authorization"))
    );
    assert!(!r.url.contains("auth="));
    r.clone()
}

fn refused(e: &mut Engine<Lighter>, now: f64) {
    let out = safe_cex_engine::test_support::prepared_actions(e, now);
    assert!(!out.iter().any(|a| matches!(a, Action::Http(_))), "{out:?}");
    assert_eq!(out.iter().filter(|a| matches!(a, Action::Notice(Notice::CommandFailed { command:8, error }) if error.outcome==Some(Outcome::NotSent))).count(), 1, "{out:?}");
    assert_eq!(
        e.store().order("42").unwrap().status,
        safe_cex_engine::model::OrderStatus::Open
    );
}

#[test]
fn fresh_public_mark_allows_frame_fed_sl_tp_once_on_both_deployments() {
    for robinhood in [false, true] {
        for tp in [false, true] {
            let (mut e, _) = page(robinhood, tp);
            edit(&mut e, NOW, tp);
            let reference = read(&mut e, NOW);
            reply(&mut e, &reference, 200, MARK);
            let nonce = request(&mut e, NOW, "nextNonce");
            reply(&mut e, &nonce, 200, r#"{"code":200,"nonce":10}"#);
            let write = request(&mut e, NOW, "sendTx");
            assert_eq!(tx(&write)["TriggerPrice"], if tp { 11500 } else { 8500 });
            ack(&mut e, &write, NOW);
            let out = safe_cex_engine::test_support::prepared_actions(&mut e, NOW);
            assert_eq!(
                out.iter()
                    .filter(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 8, .. })))
                    .count(),
                1,
                "{out:?}"
            );
            assert!(!out.iter().any(|a| matches!(a, Action::Http(_))), "{out:?}");
            reply(&mut e, &reference, 200, MARK);
            assert!(safe_cex_engine::test_support::prepared_actions(&mut e, NOW).is_empty());
        }
    }
}

#[test]
fn native_order_book_details_mark_can_admit_a_protective_edit() {
    let (mut engine, _) = page(false, false);
    edit(&mut engine, NOW, false);
    let reference = read(&mut engine, NOW);
    reply(
        &mut engine,
        &reference,
        200,
        r#"{"code":200,"order_book_details":[{"symbol":"ETH","market_id":1,"mark_price":"100","index_price":"99","last_trade_price":99.5}],"spot_order_book_details":[]}"#,
    );
    let nonce = request(&mut engine, NOW, "nextNonce");
    reply(&mut engine, &nonce, 200, r#"{"code":200,"nonce":10}"#);
    let write = request(&mut engine, NOW, "sendTx");
    assert_eq!(tx(&write)["TriggerPrice"], 8500);
    assert_eq!(tx(&write)["Index"], 42);
}

fn offline(e: &mut Engine<Lighter>, now: f64, r: &HttpRequest) {
    e.handle(
        now,
        Event::HttpFailed {
            request: r.id,
            error: "offline",
        },
    );
}

fn unusable(scenario: &str) -> &'static str {
    match scenario {
        "legacy-stats" => {
            r#"{"code":200,"order_book_stats":[{"symbol":"ETH","last_trade_price":100,"daily_trades_count":1,"daily_base_token_volume":2,"daily_quote_token_volume":200,"daily_price_change":0}]}"#
        }
        "missing" => r#"{"code":200,"order_book_details":[]}"#,
        "failed" => r#"{"code":500,"order_book_details":[]}"#,
        "invalid" => r#"{"code":200,"order_book_details":[{"market_id":1,"mark_price":"0"}]}"#,
        _ => unreachable!(),
    }
}

/// The price-read failures logged in `out`, and the refusal text when the edit ended.
fn price_read_log(out: &[Action]) -> (Vec<String>, Option<String>) {
    let logged = out
        .iter()
        .filter_map(|a| match a {
            Action::Notice(Notice::Event(event))
                if event.message.starts_with("Lighter mark price read failed") =>
            {
                assert_eq!(event.level, safe_cex_engine::Level::Warn);
                Some(format!("{} {:?}", event.message, event.fields))
            }
            _ => None,
        })
        .collect();
    let refusal = out.iter().find_map(|a| match a {
        Action::Notice(Notice::CommandFailed { command: 8, error }) => Some(error.message.clone()),
        _ => None,
    });
    (logged, refusal)
}

/// Prepare the next managed request and ask to send it at `now`.
fn claim(e: &mut Engine<Lighter>, now: f64) -> safe_cex_engine::request_context::Claim {
    use safe_cex_engine::request_context::{HttpAction, Prepared};
    e.prepare_dispatch(now);
    let prep = e
        .drain_actions()
        .find_map(|a| match a {
            Action::ManagedHttp(a) => match *a {
                HttpAction::Prepare { preparation, .. } => Some(preparation),
                _ => None,
            },
            _ => None,
        })
        .expect("a second read");
    e.http_prepared(
        now,
        prep,
        Prepared {
            id: prep.attempt().request.0,
            expires_at: None,
        },
    );
    let permit = e
        .drain_actions()
        .find_map(|a| match a {
            Action::ManagedHttp(a) => match *a {
                HttpAction::Bind { permit, .. } => Some(permit),
                _ => None,
            },
            _ => None,
        })
        .unwrap();
    e.claim_http(now, permit).unwrap()
}

#[test]
fn a_failed_price_read_is_made_again_and_the_edit_goes_out_once() {
    for scenario in ["transport", "http", "page", "missing", "failed", "invalid"] {
        let (mut e, _) = page(false, false);
        edit(&mut e, NOW, false);
        let first = read(&mut e, NOW);
        match scenario {
            "transport" => offline(&mut e, NOW, &first),
            "http" => reply(&mut e, &first, 503, "busy"),
            "page" => reply(&mut e, &first, 200, "<html>a proxy page</html>"),
            _ => reply(&mut e, &first, 200, unusable(scenario)),
        }
        // `read` allows exactly one request: nothing is written before a good price.
        let second = read(&mut e, NOW + 1_000.);
        assert_ne!(first.id, second.id);
        reply_at(&mut e, NOW + 1_000., &first, 200, MARK);
        assert!(
            safe_cex_engine::test_support::prepared_actions(&mut e, NOW + 1_000.).is_empty(),
            "{scenario}: an answer to the first read decides nothing now"
        );
        reply_at(&mut e, NOW + 1_000., &second, 200, MARK);
        let nonce = request(&mut e, NOW + 1_000., "nextNonce");
        reply_at(
            &mut e,
            NOW + 1_000.,
            &nonce,
            200,
            r#"{"code":200,"nonce":10}"#,
        );
        let write = request(&mut e, NOW + 1_000., "sendTx");
        assert_eq!(tx(&write)["TriggerPrice"], 8500);
        ack(&mut e, &write, NOW + 1_000.);
        let out = safe_cex_engine::test_support::prepared_actions(&mut e, NOW + 1_000.);
        assert!(!out.iter().any(|a| matches!(a, Action::Http(_))), "{out:?}");
        assert!(
            out.iter()
                .any(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 8, .. }))),
            "{scenario}: {out:?}"
        );
    }
}

#[test]
fn the_second_price_read_waits_a_second() {
    let (mut e, _) = page(false, false);
    edit(&mut e, NOW, false);
    let first = read(&mut e, NOW);
    reply(&mut e, &first, 503, "busy");
    match claim(&mut e, NOW + 10.) {
        safe_cex_engine::request_context::Claim::WaitUntil(at) => {
            assert_eq!(at, NOW + 1_000.);
        }
        claim => panic!("sent at once: {claim:?}"),
    }
}

#[test]
fn no_price_read_starts_more_than_four_seconds_after_the_first() {
    // The third read has to wait a second after the second one went out.
    for (first_fails, second_fails, third) in
        [(3_500., 3_600., None), (3_000., 3_100., Some(4_000.))]
    {
        let (mut e, _) = page(false, false);
        edit(&mut e, NOW, false);
        let r = read(&mut e, NOW);
        reply_at(&mut e, NOW + first_fails, &r, 503, "busy");
        let r = read(&mut e, NOW + first_fails);
        reply_at(&mut e, NOW + second_fails, &r, 503, "busy");
        match third {
            None => refused(&mut e, NOW + second_fails),
            Some(at) => match claim(&mut e, NOW + second_fails) {
                safe_cex_engine::request_context::Claim::WaitUntil(until) => {
                    assert_eq!(until, NOW + at);
                }
                claim => panic!("sent at once: {claim:?}"),
            },
        }
    }
}

#[test]
fn the_four_seconds_count_from_when_the_first_read_could_go_out() {
    let (mut e, _) = page(false, false);
    edit(&mut e, NOW, false);
    let r = read(&mut e, NOW);
    reply(&mut e, &r, 429, "");
    refused(&mut e, NOW);
    // The next edit's first read is held until a second after that one.
    e.handle(
        NOW + 100.,
        Event::Command(Command::AmendOrder {
            command: 9,
            id: "42".into(),
            price: Some(85.),
            amount: Some(1.),
        }),
    );
    let r = read(&mut e, NOW + 1_000.);
    reply_at(&mut e, NOW + 4_500., &r, 503, "busy");
    let r = read(&mut e, NOW + 4_500.);
    reply_at(&mut e, NOW + 4_600., &r, 503, "busy");
    let out = safe_cex_engine::test_support::prepared_actions(&mut e, NOW + 4_600.);
    assert!(!out.iter().any(|a| matches!(a, Action::Http(_))), "{out:?}");
    assert!(
        out.iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 9, .. }))),
        "{out:?}"
    );
}

#[test]
fn a_rate_limited_or_slow_price_read_is_not_repeated() {
    for (at, status, body, said) in [
        (NOW, 429, "", "the price read was refused, HTTP 429"),
        (
            NOW,
            429,
            "<html>slow down</html>",
            "the price read was refused, HTTP 429",
        ),
        (NOW, 405, "", "the price read was refused, HTTP 405"),
        (
            NOW,
            200,
            r#"{"code":23100,"message":"slow down"}"#,
            "the price read was refused, HTTP 200",
        ),
        (
            NOW,
            200,
            r#"{"code":23000,"message":"slow down"}"#,
            "the price read was refused, HTTP 200",
        ),
        (
            NOW + 4_001.,
            503,
            "busy",
            "the price read was refused, HTTP 503",
        ),
    ] {
        let (mut e, _) = page(false, false);
        edit(&mut e, NOW, false);
        let r = read(&mut e, NOW);
        reply_at(&mut e, at, &r, status, body);
        let out = safe_cex_engine::test_support::prepared_actions(&mut e, at);
        assert!(!out.iter().any(|a| matches!(a, Action::Http(_))), "{out:?}");
        let (logged, refusal) = price_read_log(&out);
        assert_eq!(logged.len(), 1, "{logged:?}");
        assert!(
            logged[0].contains(said) && !logged[0].contains("slow down"),
            "{logged:?}"
        );
        assert_eq!(
            refusal.as_deref(),
            Some(
                format!("Lighter stop not changed: reference stale ({said}). Refresh and check your open orders before editing it.")
                    .as_str()
            )
        );
    }
}

#[test]
fn each_failed_price_read_logs_its_reason_status_and_attempt() {
    let (mut e, _) = page(false, false);
    edit(&mut e, NOW, false);
    let r = read(&mut e, NOW);
    reply(&mut e, &r, 503, r#"{"code":21500,"message":"busy"}"#);
    let mut out = safe_cex_engine::test_support::prepared_actions(&mut e, NOW + 1_000.);
    let next = |out: &[Action]| {
        out.iter()
            .find_map(|a| match a {
                Action::Http(r) => Some(r.clone()),
                _ => None,
            })
            .expect("another read")
    };
    let r = next(&out);
    reply_at(&mut e, NOW + 1_000., &r, 200, "<html>a proxy page</html>");
    out.extend(safe_cex_engine::test_support::prepared_actions(
        &mut e,
        NOW + 2_000.,
    ));
    let r = next(&out[out.len() - 1..]);
    reply_at(&mut e, NOW + 2_000., &r, 200, unusable("missing"));
    out.extend(safe_cex_engine::test_support::prepared_actions(
        &mut e,
        NOW + 2_000.,
    ));
    let (logged, refusal) = price_read_log(&out);
    assert_eq!(logged.len(), 3, "{logged:?}");
    for (line, parts) in logged.iter().zip([
        ["refused, HTTP 503", "21500", "attempt"],
        ["unreadable answer, HTTP 200", "reason", "attempt"],
        ["no mark price in the answer, HTTP 200", "status", "attempt"],
    ]) {
        assert!(parts.iter().all(|part| line.contains(part)), "{line}");
        assert!(!line.contains("busy") && !line.contains("proxy"), "{line}");
    }
    assert!(
        refusal.is_some_and(|text| text.contains("no mark price in the answer, HTTP 200")),
        "{out:?}"
    );
}

#[test]
fn rejected_public_marks_are_terminal_typed_no_effect_refusals() {
    for robinhood in [false, true] {
        for scenario in [
            "missing",
            "failed",
            "invalid",
            "delayed",
            "transport",
            "legacy-stats",
        ] {
            let (mut engine, _) = page(robinhood, false);
            let unchanged = engine.store().order("42").unwrap().clone();
            edit(&mut engine, NOW, false);
            // A failed read is made three times; one that took five seconds is not repeated.
            let mut now = NOW;
            let mut reference = read(&mut engine, now);
            if scenario == "delayed" {
                now = NOW + 5001.;
            } else {
                for _ in 0..2 {
                    if scenario == "transport" {
                        offline(&mut engine, now, &reference);
                    } else {
                        reply_at(&mut engine, now, &reference, 200, unusable(scenario));
                    }
                    now += 1_000.;
                    reference = read(&mut engine, now);
                }
            }
            if scenario == "transport" {
                engine.handle(
                    now,
                    Event::HttpFailed {
                        request: reference.id,
                        error: "offline",
                    },
                );
            } else if scenario == "delayed" {
                engine.handle(
                    NOW,
                    Event::HttpStart {
                        request: reference.id,
                        status: 200,
                        headers: "",
                    },
                );
                engine.handle(
                    NOW,
                    Event::HttpChunk {
                        request: reference.id,
                        data: MARK.as_bytes(),
                    },
                );
                assert!(
                    safe_cex_engine::test_support::prepared_actions(&mut engine, NOW).is_empty()
                );
                engine.handle(
                    now,
                    Event::HttpEnd {
                        request: reference.id,
                    },
                );
            } else {
                reply_at(&mut engine, now, &reference, 200, unusable(scenario));
            }
            let actions = safe_cex_engine::test_support::prepared_actions(&mut engine, now);
            assert!(
                !actions
                    .iter()
                    .any(|action| matches!(action, Action::Http(_) | Action::SetTimer { .. })),
                "{robinhood}/{scenario}: {actions:?}"
            );
            let failures: Vec<_> = actions
                .iter()
                .filter_map(|action| match action {
                    Action::Notice(Notice::CommandFailed { command: 8, error }) => Some(error),
                    _ => None,
                })
                .collect();
            assert_eq!(failures.len(), 1, "{robinhood}/{scenario}: {actions:?}");
            let error = failures[0];
            assert_eq!(error.kind, Some(safe_cex_engine::ErrorKind::InvalidInput));
            assert_eq!(error.outcome, Some(Outcome::NotSent));
            assert_eq!(
                error.cause_code,
                Some(safe_cex_engine::ErrorCause::ProtectiveAmendRefused)
            );
            assert!(error.partial.is_none() && error.protection.is_none());
            assert!(error.message.contains("reference stale"));
            assert!(error.message.contains("Refresh and check your open orders"));
            assert!(!actions.iter().any(|action| matches!(action,
                Action::Notice(Notice::Event(event)) if event.level == safe_cex_engine::Level::Error
            )), "{robinhood}/{scenario}: {actions:?}");
            assert_eq!(engine.store().order("42"), Some(&unchanged));
            assert!(safe_cex_engine::test_support::prepared_actions(&mut engine, now).is_empty());
            reply_at(&mut engine, now + 1., &reference, 200, MARK);
            assert!(
                safe_cex_engine::test_support::prepared_actions(&mut engine, now + 1.).is_empty()
            );
        }
    }
}

#[test]
fn public_mark_freshness_uses_item_receipt_not_request_start() {
    for (item_at, end_at, allowed) in [(6000., 6000., true), (0., 5000., true), (0., 5001., false)]
    {
        let (mut engine, _) = page(false, false);
        edit(&mut engine, NOW, false);
        let reference = read(&mut engine, NOW);
        engine.handle(
            NOW,
            Event::HttpStart {
                request: reference.id,
                status: 200,
                headers: "",
            },
        );
        engine.handle(
            NOW + item_at,
            Event::HttpChunk {
                request: reference.id,
                data: MARK.as_bytes(),
            },
        );
        engine.handle(
            NOW + end_at,
            Event::HttpEnd {
                request: reference.id,
            },
        );
        if allowed {
            request(&mut engine, NOW + end_at, "nextNonce");
        } else {
            refused(&mut engine, NOW + end_at);
        }
    }
}

#[test]
fn failed_sparse_time_only_wrong_market_and_last_cannot_authorize_cancel() {
    for body in [
        r#"{"code":500,"order_book_details":[]}"#,
        r#"{"code":200,"order_book_details":[]}"#,
        r#"{"code":200,"order_book_details":[{"market_id":1,"timestamp":1700000000000}]}"#,
        r#"{"code":200,"order_book_details":[{"market_id":1,"last_trade_price":"100","index_price":"100"}]}"#,
        r#"{"code":200,"order_book_details":[{"market_id":2,"mark_price":"100"}]}"#,
        r#"{"code":200,"order_book_details":[{"market_id":1,"mark_price":"0"}]}"#,
        r#"{"code":200,"order_book_details":[{"market_id":1,"mark_price":"NaN"}]}"#,
        r#"{"code":200,"order_book_details":[{"market_id":1,"mark_price":"85"}]}"#,
        r#"{"code":200,"order_book_details":[{"market_id":1,"mark_price":"100"},{"market_id":1,"mark_price":"100"}]}"#,
    ] {
        let (mut e, frame) = page(false, false);
        e.apply_frame(NOW + 6000., &frame, true).unwrap();
        edit(&mut e, NOW + 6000., false);
        // A good answer whose price crosses the trigger is not a failed read.
        let reads = if body.contains(r#""mark_price":"85""#) {
            1
        } else {
            3
        };
        let mut now = NOW + 6000.;
        for left in (0..reads).rev() {
            let r = read(&mut e, now);
            reply_at(&mut e, now, &r, 200, body);
            if left > 0 {
                now += 1_000.;
            }
        }
        refused(&mut e, now);
    }
    let (mut e, _) = page(false, false);
    edit(&mut e, NOW, false);
    for at in [NOW, NOW + 1_000., NOW + 2_000.] {
        let r = read(&mut e, at);
        offline(&mut e, at, &r);
    }
    refused(&mut e, NOW + 2_000.);
}

#[test]
fn delayed_envelope_and_replayed_frame_never_redate_the_mark() {
    let (mut e, frame) = page(false, false);
    edit(&mut e, NOW, false);
    let r = read(&mut e, NOW);
    e.handle(
        NOW,
        Event::HttpStart {
            request: r.id,
            status: 200,
            headers: "",
        },
    );
    e.handle(
        NOW,
        Event::HttpChunk {
            request: r.id,
            data: MARK.as_bytes(),
        },
    );
    assert!(safe_cex_engine::test_support::prepared_actions(&mut e, NOW).is_empty());
    e.apply_frame(NOW + 5001., &frame, true).unwrap();
    e.handle(NOW + 5001., Event::HttpEnd { request: r.id });
    refused(&mut e, NOW + 5001.);
}

#[test]
fn final_send_expiry_cannot_start_a_second_reference_read() {
    let (mut e, frame) = page(false, false);
    edit(&mut e, NOW, false);
    let r = read(&mut e, NOW);
    reply(&mut e, &r, 200, MARK);
    let nonce = request(&mut e, NOW, "nextNonce");
    reply(&mut e, &nonce, 200, r#"{"code":200,"nonce":10}"#);
    e.apply_frame(NOW + 5001., &frame, true).unwrap();
    refused(&mut e, NOW + 5001.);
}

#[test]
fn changed_order_or_position_during_the_public_read_never_sends() {
    for filled in [false, true] {
        let (mut e, _) = page(false, false);
        edit(&mut e, NOW, false);
        let r = read(&mut e, NOW);
        if filled {
            e.store_mut().update_order("42", |o| {
                o.filled = 0.1;
                o.remaining -= 0.1;
            });
        } else {
            e.store_mut().set_positions(vec![]);
        }
        reply(&mut e, &r, 200, MARK);
        let out = safe_cex_engine::test_support::prepared_actions(&mut e, NOW);
        assert!(
            !out.iter()
                .any(|a| matches!(a, Action::Http(r) if r.url.contains("sendTx"))),
            "{out:?}"
        );
        // A non-destructive nonce seed may precede the unchanged final guard.
        if let Some(nonce) = out.iter().find_map(|a| match a {
            Action::Http(r) if r.url.contains("nextNonce") => Some(r),
            _ => None,
        }) {
            reply(&mut e, nonce, 200, r#"{"code":200,"nonce":10}"#);
            refused(&mut e, NOW);
        } else {
            assert!(
                out.iter()
                    .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 8, .. }))),
                "{out:?}"
            );
        }
    }
}

#[test]
fn timed_out_public_reference_cannot_resume_from_a_late_response() {
    let (mut e, _) = page(false, false);
    edit(&mut e, NOW, false);
    let r = read(&mut e, NOW);
    reply_at(&mut e, NOW + 20_001., &r, 200, MARK);
    refused(&mut e, NOW + 20_001.);
}

#[test]
fn public_snapshot_cannot_overwrite_a_newer_genuine_native_mark() {
    let (mut e, feeds, _) = boot();
    amend(&mut e, NOW + 6000.);
    let r = read(&mut e, NOW + 6000.);
    e.handle(
        NOW + 6000.,
        Event::HttpStart {
            request: r.id,
            status: 200,
            headers: "",
        },
    );
    e.handle(
        NOW + 6000.,
        Event::HttpChunk {
            request: r.id,
            data: MARK.as_bytes(),
        },
    );
    mark(&mut e, &feeds, NOW + 6001., json!({"mark_price":"85"}));
    e.handle(NOW + 6002., Event::HttpEnd { request: r.id });
    refused(&mut e, NOW + 6002.);
    assert_eq!(e.store().ticker("ETH").unwrap().mark, 85.);
}

fn frame_replacement() -> (Engine<Lighter>, HttpRequest) {
    let (mut e, _) = page_with_status(false, false, "untriggered");
    edit(&mut e, NOW, false);
    let r = read(&mut e, NOW);
    reply(&mut e, &r, 200, MARK);
    let nonce = request(&mut e, NOW, "nextNonce");
    reply(&mut e, &nonce, 200, r#"{"code":200,"nonce":10}"#);
    let cancel = request(&mut e, NOW, "sendTx");
    ack(&mut e, &cancel, NOW);
    let mut timers = vec![];
    let out = advance(&mut e, &mut timers, NOW + 100.);
    let proof = out
        .iter()
        .find_map(|a| match a {
            Action::Http(r) if r.url.contains("accountOrders") => Some(r.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("{out:?}"));
    assert!(
        proof
            .headers
            .iter()
            .any(|(h, _)| h.eq_ignore_ascii_case("authorization"))
    );
    let mut row = original();
    row["status"] = json!("canceled");
    reply_at(
        &mut e,
        NOW + 100.,
        &proof,
        200,
        &json!({"code":200,"orders":[row]}).to_string(),
    );
    let replacement = request(&mut e, NOW + 100., "sendTx");
    (e, replacement)
}

#[test]
fn frame_fed_cancel_create_keeps_authenticated_proof_and_exact_put_back() {
    let (mut e, replacement) = frame_replacement();
    assert_eq!(tx(&replacement)["BaseAmount"], 1000);
    reply_at(
        &mut e,
        NOW + 100.,
        &replacement,
        200,
        r#"{"code":21702,"message":"refused"}"#,
    );
    let nonce = request(&mut e, NOW + 100., "nextNonce");
    reply_at(
        &mut e,
        NOW + 100.,
        &nonce,
        200,
        r#"{"code":200,"nonce":20}"#,
    );
    let restore = request(&mut e, NOW + 100., "sendTx");
    assert_eq!(tx(&restore)["BaseAmount"], 2000);
    assert_eq!(tx(&restore)["TriggerPrice"], 8000);
    assert_eq!(tx(&restore)["Price"], 7900);
}

#[test]
fn stale_mark_at_frame_fed_restore_never_sends_or_refetches() {
    let (mut e, replacement) = frame_replacement();
    reply_at(
        &mut e,
        NOW + 5001.,
        &replacement,
        200,
        r#"{"code":21702,"message":"refused"}"#,
    );
    let nonce = request(&mut e, NOW + 5001., "nextNonce");
    reply_at(
        &mut e,
        NOW + 5001.,
        &nonce,
        200,
        r#"{"code":200,"nonce":20}"#,
    );
    let out = safe_cex_engine::test_support::prepared_actions(&mut e, NOW + 5001.);
    assert!(!out.iter().any(|a| matches!(a, Action::Http(_))), "{out:?}");
    assert!(
        out.iter().any(
            |a| matches!(a, Action::Notice(Notice::CommandFailed{command:8,error})
        if error.protection==Some(safe_cex_engine::error::Protection::Unprotected) && error.cause_code.is_none())
        ),
        "{out:?}"
    );
}

#[test]
fn older_native_mark_cannot_mask_a_newer_crossed_public_quote() {
    let (mut e, feeds, _) = boot();
    amend(&mut e, NOW + 6000.);
    let r = read(&mut e, NOW + 6000.);
    mark(&mut e, &feeds, NOW + 6001., json!({"mark_price":"100"}));
    reply_at(
        &mut e,
        NOW + 6002.,
        &r,
        200,
        &MARK.replace("\"100\"", "\"85\""),
    );
    refused(&mut e, NOW + 6002.);
    assert_eq!(e.store().ticker("ETH").unwrap().mark, 85.);
}

#[test]
fn contradictory_frame_after_the_public_row_cannot_be_overwritten_at_envelope_completion() {
    let (mut e, _) = page(false, false);
    edit(&mut e, NOW, false);
    let r = read(&mut e, NOW);
    e.handle(
        NOW,
        Event::HttpStart {
            request: r.id,
            status: 200,
            headers: "",
        },
    );
    e.handle(
        NOW,
        Event::HttpChunk {
            request: r.id,
            data: MARK.as_bytes(),
        },
    );
    let mut source = safe_cex_engine::Store::default();
    let mut ticker = e.store().ticker("ETH").unwrap().clone();
    ticker.mark = 85.;
    source.set_tickers(vec![ticker]);
    let pending = source.take_pending();
    let mut writer = safe_cex_engine::wire::FrameWriter::new(Vec::new(), NOW + 1.);
    source.write(&pending, &mut writer);
    e.apply_frame(NOW + 1., &writer.finish(), false).unwrap();
    e.handle(NOW + 2., Event::HttpEnd { request: r.id });
    refused(&mut e, NOW + 2.);
    assert_eq!(e.store().ticker("ETH").unwrap().mark, 85.);
}

#[test]
fn a_replayed_pre_modify_frame_cannot_regrant_retired_native_provenance() {
    for unknown in [false, true] {
        let (mut e, frame) = page(false, false);
        edit(&mut e, NOW, false);
        let r = read(&mut e, NOW);
        reply(&mut e, &r, 200, MARK);
        let nonce = request(&mut e, NOW, "nextNonce");
        reply(&mut e, &nonce, 200, r#"{"code":200,"nonce":10}"#);
        let modify = request(&mut e, NOW, "sendTx");
        if unknown {
            reply(&mut e, &modify, 429, r#"{"code":23000,"message":"rate"}"#);
        } else {
            ack(&mut e, &modify, NOW);
        }
        safe_cex_engine::test_support::prepared_actions(&mut e, NOW);
        e.apply_frame(NOW + 1., &frame, true).unwrap();
        e.handle(
            NOW + 2.,
            Event::Command(Command::AmendOrder {
                command: 9,
                id: "42".into(),
                price: Some(84.),
                amount: None,
            }),
        );
        let out = safe_cex_engine::test_support::prepared_actions(&mut e, NOW + 2.);
        assert!(
            !out.iter().any(|a| matches!(a, Action::Http(_))),
            "{unknown}: {out:?}"
        );
        assert!(
            out.iter().any(
                |a| matches!(a, Action::Notice(Notice::CommandFailed{command:9,error})
            if error.outcome==Some(Outcome::NotSent))
            ),
            "{unknown}: {out:?}"
        );
    }
}

#[test]
fn a_foreign_account_frame_cannot_grant_protective_provenance() {
    use safe_cex_engine::Venue;
    let (mut e, _) = page(false, false);
    let mut state = e.venue().export_venue_state().unwrap();
    state[2..10].copy_from_slice(&718_896_u64.to_le_bytes());
    let mut writer = safe_cex_engine::wire::FrameWriter::new(Vec::new(), NOW);
    writer.venue_state(&state);
    e.apply_frame(NOW, &writer.finish(), false).unwrap();
    edit(&mut e, NOW, false);
    refused(&mut e, NOW);
}

fn address_page() -> Engine<Lighter> {
    page_with_selector(
        false,
        false,
        "mark-price",
        "0x1111111111111111111111111111111111111111",
    )
    .0
}

fn account_frame(e: &mut Engine<Lighter>, account: u64) {
    use safe_cex_engine::Venue;
    let state = e.venue().export_venue_state().unwrap();
    account_frame_from(e, state, account);
}

fn account_frame_from(e: &mut Engine<Lighter>, mut state: Vec<u8>, account: u64) {
    state[2..10].copy_from_slice(&account.to_le_bytes());
    let mut writer = safe_cex_engine::wire::FrameWriter::new(Vec::new(), NOW);
    writer.venue_state(&state);
    e.apply_frame(NOW, &writer.finish(), false).unwrap();
}

#[test]
fn address_receiver_same_account_reference_control() {
    let mut e = address_page();
    edit(&mut e, NOW, false);
    let r = read(&mut e, NOW);
    account_frame(&mut e, 718_895);
    reply(&mut e, &r, 200, MARK);
    let nonce = request(&mut e, NOW, "nextNonce");
    reply(&mut e, &nonce, 200, r#"{"code":200,"nonce":10}"#);
    let write = request(&mut e, NOW, "sendTx");
    assert_eq!(tx(&write)["AccountIndex"], 718_895);
    ack(&mut e, &write, NOW);
    let out = safe_cex_engine::test_support::prepared_actions(&mut e, NOW);
    assert_eq!(
        out.iter()
            .filter(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 8, .. })))
            .count(),
        1,
        "{out:?}"
    );
    assert!(!out.iter().any(|a| matches!(a, Action::Http(_))), "{out:?}");
}

#[test]
fn address_receiver_foreign_frame_before_edit_cannot_rebind_account() {
    use safe_cex_engine::Venue;
    let mut e = address_page();
    account_frame(&mut e, 718_896);
    let state = e.venue().export_venue_state().unwrap();
    assert_eq!(
        u64::from_le_bytes(state[2..10].try_into().unwrap()),
        718_895
    );
    edit(&mut e, NOW, false);
    refused(&mut e, NOW);
}

#[test]
fn address_receiver_foreign_frame_during_reference_retires_edit() {
    use safe_cex_engine::Venue;
    let mut e = address_page();
    edit(&mut e, NOW, false);
    let r = read(&mut e, NOW);
    let state = e.venue().export_venue_state().unwrap();
    account_frame_from(&mut e, state.clone(), 718_896);
    account_frame_from(&mut e, state, 718_895);
    reply(&mut e, &r, 200, MARK);
    refused(&mut e, NOW);
    let state = e.venue().export_venue_state().unwrap();
    assert_eq!(
        u64::from_le_bytes(state[2..10].try_into().unwrap()),
        718_895
    );
    reply(&mut e, &r, 200, MARK);
    assert!(safe_cex_engine::test_support::prepared_actions(&mut e, NOW).is_empty());
}

#[test]
fn address_receiver_foreign_frame_after_signing_cannot_revive_final_claim() {
    use safe_cex_engine::{
        Venue,
        request_context::{HttpAction, Prepared},
    };
    let mut e = address_page();
    let state = e.venue().export_venue_state().unwrap();
    edit(&mut e, NOW, false);
    let r = read(&mut e, NOW);
    reply(&mut e, &r, 200, MARK);
    let nonce = request(&mut e, NOW, "nextNonce");
    reply(&mut e, &nonce, 200, r#"{"code":200,"nonce":10}"#);
    e.prepare_dispatch(NOW);
    let out = e.drain_actions().collect::<Vec<_>>();
    let prep = out
        .iter()
        .find_map(|a| match a {
            Action::ManagedHttp(a) => match a.as_ref() {
                HttpAction::Prepare {
                    preparation,
                    request,
                    ..
                } if request.url.contains("sendTx") => Some(*preparation),
                _ => None,
            },
            _ => None,
        })
        .unwrap_or_else(|| panic!("{out:?}"));
    e.http_prepared(
        NOW,
        prep,
        Prepared {
            id: prep.attempt().request.0,
            expires_at: None,
        },
    );
    let permit = e
        .drain_actions()
        .find_map(|a| match a {
            Action::ManagedHttp(a) => match *a {
                HttpAction::Bind { permit, .. } => Some(permit),
                _ => None,
            },
            _ => None,
        })
        .unwrap();
    account_frame_from(&mut e, state.clone(), 718_896);
    account_frame_from(&mut e, state, 718_895);
    assert!(e.claim_http(NOW, permit).is_err());
    refused(&mut e, NOW);
}

#[test]
fn address_receiver_foreign_frame_after_handoff_retains_the_accepted_write_fact() {
    use safe_cex_engine::Venue;
    let mut e = address_page();
    let state = e.venue().export_venue_state().unwrap();
    edit(&mut e, NOW, false);
    let r = read(&mut e, NOW);
    reply(&mut e, &r, 200, MARK);
    let nonce = request(&mut e, NOW, "nextNonce");
    reply(&mut e, &nonce, 200, r#"{"code":200,"nonce":10}"#);
    let write = request(&mut e, NOW, "sendTx");
    assert_eq!(tx(&write)["AccountIndex"], 718_895);
    account_frame_from(&mut e, state.clone(), 718_896);
    account_frame_from(&mut e, state, 718_895);
    ack(&mut e, &write, NOW);
    let out = safe_cex_engine::test_support::prepared_actions(&mut e, NOW);
    assert_eq!(
        out.iter()
            .filter(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 8, .. })))
            .count(),
        1,
        "{out:?}"
    );
    assert!(
        !out.iter().any(|a| matches!(
            a,
            Action::Notice(Notice::CommandFailed { .. }) | Action::Http(_)
        )),
        "{out:?}"
    );
}

fn frame_mark(e: &mut Engine<Lighter>, now: f64, mark: f64) {
    let mut source = safe_cex_engine::Store::default();
    let mut ticker = e.store().ticker("ETH").unwrap().clone();
    ticker.mark = mark;
    source.set_tickers(vec![ticker]);
    let pending = source.take_pending();
    let mut writer = safe_cex_engine::wire::FrameWriter::new(Vec::new(), now);
    source.write(&pending, &mut writer);
    e.apply_frame(now, &writer.finish(), false).unwrap();
}

#[test]
fn a_safe_mark_tick_after_the_native_proof_still_sends_the_edit() {
    // TEALSTREET-NEXT-F7M: a frame or shared quote moving the mark to a value the new
    // trigger is still safe against must not read as a stale reference.
    let (mut e, _) = page(false, false);
    edit(&mut e, NOW, false);
    let reference = read(&mut e, NOW);
    reply(&mut e, &reference, 200, MARK);
    frame_mark(&mut e, NOW + 1., 100.5);
    let nonce = request(&mut e, NOW + 1., "nextNonce");
    reply_at(&mut e, NOW + 1., &nonce, 200, r#"{"code":200,"nonce":10}"#);
    let write = request(&mut e, NOW + 1., "sendTx");
    assert_eq!(tx(&write)["TriggerPrice"], 8500);
    assert_eq!(e.store().ticker("ETH").unwrap().mark, 100.5);
}

#[test]
fn a_crossed_mark_tick_after_the_native_proof_still_refuses_before_any_write() {
    let (mut e, _) = page(false, false);
    edit(&mut e, NOW, false);
    let reference = read(&mut e, NOW);
    reply(&mut e, &reference, 200, MARK);
    frame_mark(&mut e, NOW + 1., 85.);
    let nonce = request(&mut e, NOW + 1., "nextNonce");
    reply_at(&mut e, NOW + 1., &nonce, 200, r#"{"code":200,"nonce":10}"#);
    let out = safe_cex_engine::test_support::prepared_actions(&mut e, NOW + 1.);
    assert!(
        !out.iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.contains("sendTx"))),
        "{out:?}"
    );
    assert!(
        out.iter().any(
            |a| matches!(a, Action::Notice(Notice::CommandFailed { command: 8, error })
        if error.outcome == Some(Outcome::NotSent) && error.message.contains("trigger crossed"))
        ),
        "{out:?}"
    );
}

#[test]
fn a_safe_mark_move_during_the_public_read_is_kept_and_still_sends() {
    let (mut e, _) = page(false, false);
    edit(&mut e, NOW, false);
    let r = read(&mut e, NOW);
    e.handle(
        NOW,
        Event::HttpStart {
            request: r.id,
            status: 200,
            headers: "",
        },
    );
    e.handle(
        NOW,
        Event::HttpChunk {
            request: r.id,
            data: MARK.as_bytes(),
        },
    );
    frame_mark(&mut e, NOW + 1., 90.);
    e.handle(NOW + 2., Event::HttpEnd { request: r.id });
    let nonce = request(&mut e, NOW + 2., "nextNonce");
    reply_at(&mut e, NOW + 2., &nonce, 200, r#"{"code":200,"nonce":10}"#);
    let write = request(&mut e, NOW + 2., "sendTx");
    assert_eq!(tx(&write)["TriggerPrice"], 8500);
    assert_eq!(e.store().ticker("ETH").unwrap().mark, 90.);
}

#[test]
fn a_fresh_receipt_with_a_different_stored_mark_skips_the_read_and_checks_both() {
    for (stored, sends) in [("95", true), ("84", false)] {
        let (mut e, feeds, _) = boot();
        // An index-only ticker row moves the stored mark without granting a receipt.
        message(
            &mut e,
            feeds.public,
            NOW + 1.,
            &json!({"channel":"ticker/1","ticker":{"index_price":stored}}).to_string(),
        );
        assert_ne!(e.store().ticker("ETH").unwrap().mark, 100.);
        amend(&mut e, NOW + 1.);
        let out = safe_cex_engine::test_support::prepared_actions(&mut e, NOW + 1.);
        assert!(
            !out.iter()
                .any(|a| matches!(a, Action::Http(r) if r.url.contains("orderBookDetails"))),
            "{stored}: {out:?}"
        );
        assert_eq!(
            out.iter()
                .any(|a| matches!(a, Action::Http(r) if r.url.contains("nextNonce"))),
            sends,
            "{stored}: {out:?}"
        );
        if !sends {
            assert!(
                out.iter().any(
                    |a| matches!(a, Action::Notice(Notice::CommandFailed { command: 8, error })
                if error.outcome == Some(Outcome::NotSent))
                ),
                "{out:?}"
            );
            assert_eq!(
                e.store().order("42").unwrap().status,
                safe_cex_engine::model::OrderStatus::Open
            );
        }
    }
}

#[test]
fn an_unknown_stored_mark_refuses_even_with_a_fresh_receipt() {
    for stored in [0., f64::NAN] {
        let (mut e, _) = page(false, false);
        edit(&mut e, NOW, false);
        let reference = read(&mut e, NOW);
        reply(&mut e, &reference, 200, MARK);
        frame_mark(&mut e, NOW + 1., stored);
        let nonce = request(&mut e, NOW + 1., "nextNonce");
        reply_at(&mut e, NOW + 1., &nonce, 200, r#"{"code":200,"nonce":10}"#);
        let out = safe_cex_engine::test_support::prepared_actions(&mut e, NOW + 1.);
        assert!(
            !out.iter()
                .any(|a| matches!(a, Action::Http(r) if r.url.contains("sendTx"))),
            "{stored}: {out:?}"
        );
        assert!(
            out.iter().any(
                |a| matches!(a, Action::Notice(Notice::CommandFailed { command: 8, error })
            if error.outcome == Some(Outcome::NotSent) && error.message.contains("reference stale"))
            ),
            "{stored}: {out:?}"
        );
    }
}

#[test]
fn an_unknown_stored_mark_with_a_fresh_receipt_reads_the_reference_first() {
    let (mut e, feeds, _) = boot();
    message(
        &mut e,
        feeds.public,
        NOW + 1.,
        &json!({"channel":"ticker/1","ticker":{"index_price":"0"}}).to_string(),
    );
    assert_eq!(e.store().ticker("ETH").unwrap().mark, 0.);
    amend(&mut e, NOW + 2.);
    let r = read(&mut e, NOW + 2.);
    reply_at(&mut e, NOW + 2., &r, 200, MARK);
    let nonce = request(&mut e, NOW + 2., "nextNonce");
    reply_at(&mut e, NOW + 2., &nonce, 200, r#"{"code":200,"nonce":10}"#);
    request(&mut e, NOW + 2., "sendTx");
    assert_eq!(e.store().ticker("ETH").unwrap().mark, 100.);
}

#[test]
fn a_later_order_frame_with_the_same_native_row_keeps_the_exact_original() {
    // TEALSTREET-NEXT-F7X: venue state is resent only when its rows change, so a frame
    // that only re-dates the order must not strand the original captured before it.
    let (mut e, _) = page(false, false);
    let order = e.store().order("42").unwrap().clone();
    order_frame(&mut e, NOW + 1., order, NOW + 500.);
    assert_eq!(e.store().order("42").unwrap().last_update, NOW + 500.);
    edit(&mut e, NOW + 2., false);
    let reference = read(&mut e, NOW + 2.);
    reply_at(&mut e, NOW + 2., &reference, 200, MARK);
    let nonce = request(&mut e, NOW + 2., "nextNonce");
    reply_at(&mut e, NOW + 2., &nonce, 200, r#"{"code":200,"nonce":10}"#);
    let write = request(&mut e, NOW + 2., "sendTx");
    assert_eq!(tx(&write)["TriggerPrice"], 8500);
}

/// An order-only frame, no venue state: the source's rows are not resent.
fn order_frame(
    e: &mut Engine<Lighter>,
    now: f64,
    mut order: safe_cex_engine::model::Order,
    at: f64,
) {
    order.last_update = at;
    let mut source = safe_cex_engine::Store::default();
    source.upsert_order(order);
    let pending = source.take_pending();
    let mut writer = safe_cex_engine::wire::FrameWriter::new(Vec::new(), now);
    source.write(&pending, &mut writer);
    e.apply_frame(now, &writer.finish(), false).unwrap();
}

#[test]
fn a_retained_row_cannot_regrant_retired_provenance_through_an_order_only_frame() {
    for unknown in [false, true] {
        let (mut e, _) = page(false, false);
        let before = e.store().order("42").unwrap().clone();
        edit(&mut e, NOW, false);
        let r = read(&mut e, NOW);
        reply(&mut e, &r, 200, MARK);
        let nonce = request(&mut e, NOW, "nextNonce");
        reply(&mut e, &nonce, 200, r#"{"code":200,"nonce":10}"#);
        let modify = request(&mut e, NOW, "sendTx");
        if unknown {
            reply(&mut e, &modify, 429, r#"{"code":23000,"message":"rate"}"#);
        } else {
            ack(&mut e, &modify, NOW);
        }
        safe_cex_engine::test_support::prepared_actions(&mut e, NOW);
        // The pre-modify order, re-dated, matches the retained pre-modify row exactly.
        order_frame(&mut e, NOW + 1., before, NOW + 500.);
        e.handle(
            NOW + 2.,
            Event::Command(Command::AmendOrder {
                command: 9,
                id: "42".into(),
                price: Some(84.),
                amount: None,
            }),
        );
        let out = safe_cex_engine::test_support::prepared_actions(&mut e, NOW + 2.);
        assert!(
            !out.iter().any(|a| matches!(a, Action::Http(_))),
            "{unknown}: {out:?}"
        );
        assert!(
            out.iter().any(
                |a| matches!(a, Action::Notice(Notice::CommandFailed { command: 9, error })
                if error.outcome == Some(Outcome::NotSent))
            ),
            "{unknown}: {out:?}"
        );
    }
}

#[test]
fn an_unreadable_venue_state_retires_the_rows_it_replaced() {
    let (mut e, _) = page(false, false);
    let mut writer = safe_cex_engine::wire::FrameWriter::new(Vec::new(), NOW + 1.);
    writer.venue_state(&[0xff, 0xff, 0xff]);
    e.apply_frame(NOW + 1., &writer.finish(), false).unwrap();
    let order = e.store().order("42").unwrap().clone();
    order_frame(&mut e, NOW + 2., order, NOW + 500.);
    edit(&mut e, NOW + 3., false);
    let out = safe_cex_engine::test_support::prepared_actions(&mut e, NOW + 3.);
    assert!(!out.iter().any(|a| matches!(a, Action::Http(_))), "{out:?}");
    assert!(
        out.iter().any(
            |a| matches!(a, Action::Notice(Notice::CommandFailed { command: 8, error })
            if error.message.contains("exact standalone original unavailable"))
        ),
        "{out:?}"
    );
}

#[test]
fn an_unreadable_venue_state_retires_the_originals_even_for_an_unchanged_order() {
    // A native-only change (expiry, slippage price) never moves the stored order.
    let (mut e, _) = page(false, false);
    let mut writer = safe_cex_engine::wire::FrameWriter::new(Vec::new(), NOW + 1.);
    writer.venue_state(&[0xff, 0xff, 0xff]);
    e.apply_frame(NOW + 1., &writer.finish(), false).unwrap();
    edit(&mut e, NOW + 2., false);
    let out = safe_cex_engine::test_support::prepared_actions(&mut e, NOW + 2.);
    assert!(!out.iter().any(|a| matches!(a, Action::Http(_))), "{out:?}");
    assert!(
        out.iter().any(
            |a| matches!(a, Action::Notice(Notice::CommandFailed { command: 8, error })
            if error.message.contains("exact standalone original unavailable"))
        ),
        "{out:?}"
    );
}

#[test]
fn a_venue_state_before_the_modify_outcome_cannot_unretire_its_original() {
    // 0 acked; 1 Unknown through job retirement; 2 Unknown through submission_uncertain.
    for outcome in 0..3 {
        for unreadable in [false, true] {
            let (mut e, frame) = page(false, false);
            edit(&mut e, NOW, false);
            let r = read(&mut e, NOW);
            reply(&mut e, &r, 200, MARK);
            let nonce = request(&mut e, NOW, "nextNonce");
            reply(&mut e, &nonce, 200, r#"{"code":200,"nonce":10}"#);
            let modify = request(&mut e, NOW, "sendTx");
            // Venue state lands between the send and its outcome, clearing the cache.
            if unreadable {
                let mut writer = safe_cex_engine::wire::FrameWriter::new(Vec::new(), NOW);
                writer.venue_state(&[0xff, 0xff, 0xff]);
                e.apply_frame(NOW, &writer.finish(), false).unwrap();
            } else {
                e.apply_frame(NOW, &frame, true).unwrap();
            }
            match outcome {
                0 => ack(&mut e, &modify, NOW),
                1 => reply(&mut e, &modify, 429, r#"{"code":23000,"message":"rate"}"#),
                _ => reply(&mut e, &modify, 200, r#"{"code":200}"#),
            }
            safe_cex_engine::test_support::prepared_actions(&mut e, NOW);
            // Replay the pre-modify row, then a later account read that settles an
            // Unknown modify's fence, so only the retirement can refuse the edit.
            let later = NOW + 40_000.;
            let order = e.store().order("42").unwrap().clone();
            e.apply_frame(later, &frame, true).unwrap();
            read_cover_frame(&mut e, later, order);
            e.handle(
                later + 1.,
                Event::Command(Command::AmendOrder {
                    command: 9,
                    id: "42".into(),
                    price: Some(84.),
                    amount: None,
                }),
            );
            let out = safe_cex_engine::test_support::prepared_actions(&mut e, later + 1.);
            assert!(
                !out.iter().any(|a| matches!(a, Action::Http(_))),
                "{outcome}/{unreadable}: {out:?}"
            );
            assert!(
                out.iter().any(
                    |a| matches!(a, Action::Notice(Notice::CommandFailed { command: 9, error })
                    if error.message.contains("exact standalone original unavailable"))
                ),
                "{outcome}/{unreadable}: {out:?}"
            );
        }
    }
}

/// The source's complete account orders read, sent at `sent`, still listing `order`.
fn read_cover_frame(e: &mut Engine<Lighter>, sent: f64, order: safe_cex_engine::model::Order) {
    use safe_cex_engine::order_read_cover::{OrderReadMark, OrderReadScope};
    let mut source = safe_cex_engine::Store::default();
    let read = OrderReadMark {
        seq: source.order_read_sequence(),
        sent,
        epoch: 0,
    };
    let scope = OrderReadScope::Account {
        key: "orders",
        account: &["orders"],
    };
    source.commit_orders_read(read, scope, |_| true, vec![order], &[]);
    let pending = source.take_pending();
    let mut writer = safe_cex_engine::wire::FrameWriter::new(Vec::new(), sent);
    source.write(&pending, &mut writer);
    e.apply_frame(sent, &writer.finish(), false).unwrap();
}
