//! EWR/F3N: an amend obtains quote evidence without requiring a UI book subscriber.
mod support;

use safe_cex_engine::{Action, Command, Engine, Event, HttpRequest, Notice, Outcome, SocketId};
use safe_cex_venue_hyperliquid::Hyperliquid;
use support::*;

fn begin(hip: bool) -> Engine<Hyperliquid> {
    setup(hip, None, 20_000).0
}

fn setup(hip: bool, quote_at: Option<f64>, timeout: u32) -> (Engine<Hyperliquid>, SocketId) {
    let (mut e, socket) = ready_with_dex("disabled", hip);
    let coin = if hip { "xyz:FOO" } else { "BTC" };
    message(
        &mut e,
        socket,
        1900.,
        &serde_json::json!({
            "channel":"orderUpdates", "data":[{"order":{
                "coin":coin,"oid":9,"side":"B","limitPx":"40","origSz":"1","sz":"1",
                "reduceOnly":false,"orderType":"Limit","tif":"Alo"
            },"status":"open"}]
        })
        .to_string(),
    );
    prepared_now(&mut e);
    if let Some(at) = quote_at {
        subscribe_amend_quote(&mut e, socket, at);
    }
    e.handle_command(
        2000.,
        Command::AmendOrder {
            command: 7,
            id: "9".into(),
            price: Some(45.),
            amount: None,
        },
        Some(timeout),
    )
    .unwrap();
    (e, socket)
}

fn quote_read(e: &mut Engine<Hyperliquid>) -> (HttpRequest, Vec<Action>) {
    let mut actions = prepared_now(e);
    if let Some(status) = read(&actions, "orderStatus") {
        answer_order_status(e, &status);
        actions.extend(prepared_now(e));
    }
    (
        read(&actions, "l2Book").unwrap_or_else(|| panic!("quote read: {actions:?}")),
        actions,
    )
}

fn quote_body(coin: &str, at: f64, ask: f64) -> String {
    serde_json::json!({"coin":coin,"time":at,"levels":[
        [{"px":"39","sz":"1","n":1}],[{"px":ask.to_string(),"sz":"1","n":1}]
    ]})
    .to_string()
}

fn assert_not_sent(e: &Engine<Hyperliquid>, actions: &[Action]) {
    use safe_cex_engine::write_plan::ElementResult;
    let failures: Vec<_> = actions
        .iter()
        .filter_map(|a| match a {
            Action::Notice(Notice::CommandFailed { command: 7, error }) => Some(error),
            _ => None,
        })
        .collect();
    assert_eq!(failures.len(), 1, "{actions:?}");
    let error = failures[0];
    assert_eq!(error.outcome, Some(Outcome::NotSent), "{error:?}");
    assert!(
        error.message.contains("fresh") || error.message.contains("post-only"),
        "{error:?}"
    );
    assert!(!error.message.contains("confirm this change"));
    assert!(
        error
            .elements
            .as_ref()
            .unwrap()
            .iter()
            .all(|row| matches!(row.result, ElementResult::NotSent { .. })),
        "{error:?}"
    );
    assert!(safe_cex_engine::test_support::outcome_unknown_events(actions).is_empty());
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange")))
    );
    assert_eq!(e.store().order("9").unwrap().price, 40.);
}

#[test]
fn failed_or_unusable_quote_reads_remain_not_sent_without_unknown_telemetry() {
    for (status, body) in [
        (503, "unavailable".into()),
        (200, "{}".into()),
        (200, quote_body("ETH", 2000., 51.)),
        (200, quote_body("BTC", -10_000., 51.)),
        (200, quote_body("BTC", 4001., 51.)),
        (200, quote_body("BTC", 2000., 44.)),
    ] {
        let mut e = begin(false);
        let (request, _) = quote_read(&mut e);
        reply(&mut e, &request, status, &body);
        let actions = prepared_now(&mut e);
        assert_not_sent(&e, &actions);
    }
}

#[test]
fn repeated_quote_refusals_do_not_fence_a_later_edit_but_a_possible_write_does() {
    let mut e = begin(false);
    for command in 7..17 {
        if command != 7 {
            e.handle_command(
                2000. + f64::from(command),
                Command::AmendOrder {
                    command,
                    id: "9".into(),
                    price: Some(45.),
                    amount: None,
                },
                Some(20_000),
            )
            .unwrap();
        }
        let (request, issued) = quote_read(&mut e);
        assert!(
            !issued
                .iter()
                .any(|action| matches!(action, Action::Notice(Notice::CommandFailed { .. }))),
            "a prior NotSent must not fence the next edit: {issued:?}"
        );
        reply(&mut e, &request, 503, "unavailable");
        let actions = prepared_now(&mut e);
        assert!(
            actions.iter().any(|action| matches!(action,
                Action::Notice(Notice::CommandFailed { command: id, error })
                    if *id == command && error.outcome == Some(Outcome::NotSent)
                        && error.message.contains("fresh opposing quote")
            )),
            "{actions:?}"
        );
        assert!(safe_cex_engine::test_support::outcome_unknown_events(&actions).is_empty());
    }
    e.handle_command(
        2100.,
        Command::AmendOrder {
            command: 17,
            id: "9".into(),
            price: Some(45.),
            amount: None,
        },
        Some(20_000),
    )
    .unwrap();
    let (request, _) = quote_read(&mut e);
    reply(&mut e, &request, 200, &quote_body("BTC", 2100., 51.));
    let actions = prepared_now(&mut e);
    let actions = advance_packet_timers(&mut e, actions, 2434.);
    let write = actions
        .iter()
        .find_map(|action| match action {
            Action::Http(request) if request.url.ends_with("/exchange") => Some(request),
            _ => None,
        })
        .expect("a fresh quote permits the edit after ten NotSent refusals");
    reply(&mut e, write, 503, "unavailable");
    let actions = prepared_now(&mut e);
    assert!(
        actions.iter().any(|action| matches!(action,
            Action::Notice(Notice::CommandFailed { command: 17, error })
                if error.outcome == Some(Outcome::Unknown)
        )),
        "a possible send retains Unknown: {actions:?}"
    );
    e.handle_command(
        2500.,
        Command::AmendOrder {
            command: 18,
            id: "9".into(),
            price: Some(46.),
            amount: None,
        },
        Some(20_000),
    )
    .unwrap();
    let actions = prepared_now(&mut e);
    assert!(
        actions.iter().any(|action| matches!(action,
            Action::Notice(Notice::CommandFailed { command: 18, error })
                if error.outcome == Some(Outcome::NotSent)
                    && error.message.contains("An earlier order hasn’t been confirmed")
        )),
        "a genuine Unknown must still fence a later edit: {actions:?}"
    );
}

#[test]
fn missing_quote_waits_only_within_the_original_amend_and_caller_bounds() {
    for wait in [1000, 20_000] {
        let (mut e, _) = setup(false, None, wait);
        let (request, actions) = quote_read(&mut e);
        let deadline = 2000. + f64::from(wait.min(5000));
        let timer = actions
            .iter()
            .rev()
            .find_map(|a| match a {
                Action::SetTimer { timer, at_ms } if *at_ms == deadline => Some(*timer),
                _ => None,
            })
            .expect("original deadline");
        e.handle(deadline, Event::TimerFired { timer });
        let actions = prepared_now(&mut e);
        // The caller's shorter bound uses the general intent-expired text.
        let failed = actions
            .iter()
            .find_map(|a| match a {
                Action::Notice(Notice::CommandFailed { command: 7, error }) => Some(error),
                _ => None,
            })
            .expect("bounded failure");
        assert_eq!(failed.outcome, Some(Outcome::NotSent));
        assert!(!failed.message.contains("confirm this change"));
        if wait == 20_000 {
            assert_eq!(
                failed.message,
                "Your BTC-PERP order was not changed: a fresh opposing quote is unavailable; load the order book and try again"
            );
        }
        assert!(safe_cex_engine::test_support::outcome_unknown_events(&actions).is_empty());
        reply(&mut e, &request, 200, &quote_body("BTC", deadline, 51.));
        let actions = prepared_now(&mut e);
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange")))
        );
        assert_eq!(e.store().order("9").unwrap().price, 40.);
    }
}

#[test]
fn a_stale_subscribed_book_gets_an_on_demand_quote_too() {
    let (mut e, _) = setup(false, Some(-10_000.), 20_000);
    let (request, _) = quote_read(&mut e);
    reply(&mut e, &request, 200, &quote_body("BTC", 2000., 51.));
    let actions = prepared_now(&mut e);
    let actions = advance_packet_timers(&mut e, actions, 2334.);
    assert_eq!(
        actions
            .iter()
            .filter(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange")))
            .count(),
        1
    );
}

#[test]
fn a_newer_stream_quote_still_vetoes_the_on_demand_snapshot() {
    let (mut e, socket) = setup(false, Some(-10_000.), 20_000);
    let (request, _) = quote_read(&mut e);
    message(
        &mut e,
        socket,
        2001.,
        &serde_json::json!({
            "channel":"bbo","data":{"coin":"BTC","time":2001.,"bbo":[
                {"px":"43","sz":"1","n":1},{"px":"44","sz":"1","n":1}
            ]}
        })
        .to_string(),
    );
    prepared_now(&mut e);
    reply(&mut e, &request, 200, &quote_body("BTC", 2000., 51.));
    let actions = prepared_now(&mut e);
    assert_not_sent(&e, &actions);
}

#[test]
fn a_retired_quote_reply_cannot_release_a_successor_amend() {
    let mut e = begin(false);
    let (old, actions) = quote_read(&mut e);
    let timer = actions
        .iter()
        .rev()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms == 7000. => Some(*timer),
            _ => None,
        })
        .unwrap();
    e.handle(7000., Event::TimerFired { timer });
    prepared_now(&mut e);
    e.handle_command(
        7001.,
        Command::AmendOrder {
            command: 8,
            id: "9".into(),
            price: Some(46.),
            amount: None,
        },
        Some(20_000),
    )
    .unwrap();
    let (current, _) = quote_read(&mut e);
    reply(&mut e, &old, 200, &quote_body("BTC", 7001., 51.));
    let actions = prepared_now(&mut e);
    assert!(!actions.iter().any(|a| matches!(a,
        Action::Http(r) if r.url.ends_with("/exchange")
    )));
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 8, .. })))
    );
    reply(&mut e, &current, 200, &quote_body("BTC", 7001., 51.));
    let actions = prepared_now(&mut e);
    let actions = advance_packet_timers(&mut e, actions, 7335.);
    assert_eq!(
        actions
            .iter()
            .filter(|a| matches!(a,
                Action::Http(r) if r.url.ends_with("/exchange")
            ))
            .count(),
        1
    );
}

#[test]
fn an_on_demand_quote_is_checked_again_at_the_final_write_claim() {
    use safe_cex_engine::request_context::{HttpAction, Prepared};
    let mut e = begin(false);
    let (read, _) = quote_read(&mut e);
    reply(&mut e, &read, 200, &quote_body("BTC", 1900., 51.));
    let (preparation, request) = e
        .drain_actions()
        .find_map(|a| match a {
            Action::ManagedHttp(a) => match *a {
                HttpAction::Prepare {
                    preparation,
                    request,
                    ..
                } if request.url.ends_with("/exchange") => Some((preparation, request)),
                _ => None,
            },
            _ => None,
        })
        .expect("prepared native modify");
    e.http_prepared(
        2001.,
        preparation,
        Prepared {
            id: request.id.0,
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
        .expect("bound native modify");
    assert!(e.claim_http(6901., permit).is_err());
    let actions = prepared_now(&mut e);
    assert_not_sent(&e, &actions);
}

fn read(actions: &[Action], name: &str) -> Option<HttpRequest> {
    actions.iter().find_map(|a| match a {
        Action::Http(r) if kind(r) == name => Some(r.clone()),
        _ => None,
    })
}

#[test]
fn an_unsubscribed_amend_reads_its_own_opposing_quote_before_writing() {
    for hip in [false, true] {
        let mut e = begin(hip);
        let mut actions = prepared_now(&mut e);
        if let Some(status) = read(&actions, "orderStatus") {
            answer_order_status(&mut e, &status);
            actions.extend(prepared_now(&mut e));
        }
        let depth = read(&actions, "l2Book")
            .unwrap_or_else(|| panic!("amend must obtain its own quote: {actions:?}"));
        assert!(!actions.iter().any(|a| matches!(a,
            Action::Http(r) if r.url.ends_with("/exchange")
        )));
        reply(
            &mut e,
            &depth,
            200,
            &serde_json::json!({
                "coin":if hip {"xyz:FOO"} else {"BTC"},"time":2000.,
                "levels":[[{"px":"49","sz":"1","n":1}],[{"px":"51","sz":"1","n":1}]]
            })
            .to_string(),
        );
        let mut actions = prepared_now(&mut e);
        if let Some(status) = read(&actions, "orderStatus") {
            answer_order_status(&mut e, &status);
            actions.extend(prepared_now(&mut e));
        }
        let actions = advance_packet_timers(&mut e, actions, 2334.);
        assert_eq!(
            actions
                .iter()
                .filter(|a| matches!(a,
                    Action::Http(r) if r.url.ends_with("/exchange")
                ))
                .count(),
            1,
            "{actions:?}"
        );
        assert!(!actions.iter().any(|a| matches!(a,
            Action::Notice(Notice::CommandFailed { command:7, error })
                if error.outcome == Some(Outcome::Unknown)
        )));
    }
}

#[test]
fn an_amend_unknown_fence_clears_once_a_fresh_orders_read_settles_it() {
    let mut e = begin(false);
    let (request, _) = quote_read(&mut e);
    reply(&mut e, &request, 200, &quote_body("BTC", 2000., 51.));
    let actions = prepared_now(&mut e);
    let actions = advance_packet_timers(&mut e, actions, 2334.);
    let write = actions
        .iter()
        .find_map(|action| match action {
            Action::Http(request) if request.url.ends_with("/exchange") => Some(request.clone()),
            _ => None,
        })
        .expect("native modify");
    reply(&mut e, &write, 503, "unavailable");
    let mut actions = prepared_now(&mut e);
    assert!(actions.iter().any(|action| matches!(action,
        Action::Notice(Notice::CommandFailed { command: 7, error })
            if error.outcome == Some(Outcome::Unknown)
    )));
    // Every owed census read answers with the order still resting, unchanged.
    let row = serde_json::json!([{
        "coin":"BTC","oid":9,"side":"B","limitPx":"40","origSz":"1","sz":"1",
        "reduceOnly":false,"orderType":"Limit","tif":"Alo","children":[],"timestamp":1
    }])
    .to_string();
    let mut now = 2400.;
    let mut settled = 0;
    for _ in 0..4 {
        let reads: Vec<_> = actions
            .iter()
            .filter_map(|action| match action {
                Action::Http(r) if kind(r) == "frontendOpenOrders" => Some(r.clone()),
                _ => None,
            })
            .collect();
        actions = Vec::new();
        for r in reads {
            settled += 1;
            now += 100.;
            e.handle(
                now,
                Event::HttpResponse {
                    request: r.id,
                    response: safe_cex_engine::Response {
                        status: 200,
                        headers: "",
                        body: &row,
                    },
                },
            );
            actions.extend(prepared_now(&mut e));
        }
        actions = advance_packet_timers(&mut e, actions, now + 2_000.);
        now += 2_000.;
    }
    e.handle_command(
        now + 100.,
        Command::AmendOrder {
            command: 8,
            id: "9".into(),
            price: Some(46.),
            amount: None,
        },
        Some(20_000),
    )
    .unwrap();
    assert!(settled > 0, "the Unknown owes a fresh orders read");
    let actions = prepared_now(&mut e);
    assert!(
        !actions.iter().any(|action| matches!(
            action,
            Action::Notice(Notice::CommandFailed { command: 8, .. })
        )),
        "a reconciled amend Unknown must not fence every later edit (F3R): {actions:?}"
    );
    assert!(
        read(&actions, "orderStatus").is_some(),
        "the next edit starts its sizing read: {actions:?}"
    );
}
