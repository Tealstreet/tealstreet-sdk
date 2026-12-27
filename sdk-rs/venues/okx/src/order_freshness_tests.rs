use super::Okx;
use super::freshness_test_support::*;
use safe_cex_engine::{Action, Command, Engine, Event, HttpRequest, Notice, SocketId, VenueAction};

const LOGIN: &str = r#"{"event":"login","code":"0","msg":""}"#;
const UNREADABLE_STOP: &str = r#"{"instId":"BTC-USDT-SWAP","algoId":"42","ordType":"conditional","state":"live","side":"sell","sz":"1","slTriggerPx":"bad","slOrdPx":"-1"}"#;

fn subscription_ack(e: &mut Engine<Okx>, socket: SocketId, at: f64, channel: &str) -> Vec<Action> {
    acknowledge_order_topic(e, socket, at, channel, "SWAP")
}

fn census(e: &mut Engine<Okx>, now: f64, actions: Vec<Action>, stop: &str) -> Vec<Action> {
    census_with(e, now, actions, |_, http| {
        if http.url.contains("ordType=conditional") {
            envelope(stop)
        } else {
            envelope("")
        }
    })
}

fn census_with(
    e: &mut Engine<Okx>,
    now: f64,
    actions: Vec<Action>,
    mut response: impl FnMut(&mut Engine<Okx>, &HttpRequest) -> String,
) -> Vec<Action> {
    let mut pending = std::collections::VecDeque::from(actions);
    let mut effects = Vec::new();
    while let Some(action) = pending.pop_front() {
        if let Action::Http(http) = &action {
            let body = if http.url.contains("account-position-risk") {
                envelope(r#"{"balData":[{"ccy":"USDT","eq":"5000"}]}"#)
            } else {
                response(e, http)
            };
            reply(e, &action, &body, now);
            pending.extend(prepared(e, now));
        } else if matches!(&action, Action::SetTimer { at_ms, .. } if *at_ms == now) {
            if let Action::SetTimer { timer, .. } = action {
                e.handle(now, Event::TimerFired { timer });
                pending.extend(prepared(e, now));
            }
        } else {
            effects.push(action);
        }
    }
    effects
}

fn opening_account() -> (Engine<Okx>, SocketId, SocketId, Vec<Action>) {
    opening_account_with(MARKET)
}

fn opening_account_with(catalogue: &str) -> (Engine<Okx>, SocketId, SocketId, Vec<Action>) {
    let mut e = engine(trading_options());
    e.start(0.);
    let markets = take_http(&mut prepared(&mut e, 0.));
    reply(&mut e, &markets, &envelope(catalogue), 1.);
    let mut setup = prepared(&mut e, 1.);
    let tickers = take_http(&mut setup);
    reply(&mut e, &tickers, &envelope(TICKER), 2.);
    setup.extend(prepared(&mut e, 2.));
    let business = business_socket(&setup).expect("Business connect");
    let config = setup
        .iter()
        .find(|a| is_get(a, "/api/v5/account/config"))
        .unwrap();
    reply(
        &mut e,
        config,
        &envelope(r#"{"posMode":"net_mode","acctLv":"2"}"#),
        3.,
    );
    let actions = prepared(&mut e, 3.);
    let private = actions
        .iter()
        .find_map(|action| match action {
            Action::WsConnect { socket, url, .. } if url.ends_with("/private") => Some(*socket),
            _ => None,
        })
        .expect("private connect");
    (e, business, private, actions)
}

fn engine_after_login(ack_business: bool) -> (Engine<Okx>, SocketId, SocketId) {
    engine_after_login_with(ack_business, MARKET)
}

fn engine_after_login_with(
    ack_business: bool,
    catalogue: &str,
) -> (Engine<Okx>, SocketId, SocketId) {
    let (mut e, business, private, actions) = opening_account_with(catalogue);
    census(&mut e, 3., actions, "");
    for socket in [private, business] {
        e.handle(4., Event::WsOpened { socket });
        prepared(&mut e, 4.);
        e.handle(
            4.,
            Event::WsMessage {
                socket,
                text: LOGIN,
            },
        );
        let actions = prepared(&mut e, 4.);
        census(&mut e, 4., actions, "");
    }
    let actions = subscription_ack(&mut e, private, 4., "orders");
    census(&mut e, 4., actions, "");
    if ack_business {
        subscription_ack(&mut e, business, 4., "orders-algo");
        let actions = subscription_ack(&mut e, business, 4., "algo-advance");
        census(&mut e, 4., actions, "");
    }
    assert!(e.store().loaded().orders);
    (e, business, private)
}

fn engine_with_business() -> (Engine<Okx>, SocketId) {
    let (e, business, _) = engine_after_login(true);
    assert!(!e.store().loaded().orders_stale);
    (e, business)
}

fn business_socket(actions: &[Action]) -> Option<SocketId> {
    actions.iter().find_map(|action| match action {
        Action::WsConnect { socket, url, .. } if url.ends_with("/business") => Some(*socket),
        _ => None,
    })
}

fn close_business(e: &mut Engine<Okx>, socket: SocketId) -> Vec<Action> {
    e.handle(5., Event::WsClosed { socket, code: 1006 });
    assert!(e.store().loaded().orders_stale);
    prepared(e, 5.)
}

fn reconnect(e: &mut Engine<Okx>, actions: Vec<Action>) -> (SocketId, f64) {
    let mut timers: Vec<_> = actions
        .into_iter()
        .filter_map(|a| match a {
            Action::SetTimer { timer, at_ms } => Some((at_ms, timer)),
            _ => None,
        })
        .collect();
    timers.sort_by(|a, b| a.0.total_cmp(&b.0));
    for (at, timer) in timers {
        e.handle(at, Event::TimerFired { timer });
        if let Some(socket) = business_socket(&prepared(e, at)) {
            e.handle(at, Event::WsOpened { socket });
            prepared(e, at);
            return (socket, at);
        }
    }
    panic!("replacement Business socket");
}

fn refresh(e: &mut Engine<Okx>, now: f64, stop: &str) -> Vec<Action> {
    e.handle(
        now,
        Event::Command(Command::Venue {
            command: 30,
            action: VenueAction::RefreshOrders { symbols: None },
        }),
    );
    let actions = prepared(e, now);
    census(e, now, actions, stop)
}

#[test]
fn first_order_census_waits_for_business_subscriptions() {
    let (mut e, business, _) = engine_after_login(false);
    assert!(
        e.store().loaded().orders_stale,
        "REST loaded before the first Business acknowledgement"
    );
    subscription_ack(&mut e, business, 4., "orders-algo");
    let actions = subscription_ack(&mut e, business, 4., "algo-advance");
    census(&mut e, 4., actions, "");
    assert!(!e.store().loaded().orders_stale);
}

#[test]
fn orders_channel_capacity_error_invalidates_an_acknowledged_subscription() {
    let (mut e, _, private) = engine_after_login(true);
    assert!(!e.store().loaded().orders_stale);
    e.handle(5., Event::WsMessage {
        socket: private,
        text: r#"{"event":"channel-conn-count-error","channel":"orders","connCount":"30","connId":"session"}"#,
    });
    assert!(
        e.store().loaded().orders_stale,
        "the channel closed even though the socket still answers"
    );
    let actions = prepared(&mut e, 5.);
    assert!(
        actions
            .iter()
            .any(|action| matches!(action, Action::WsClose { socket } if *socket == private))
    );
    refresh(&mut e, 5., "");
    assert!(e.store().loaded().orders_stale);
}

#[test]
fn an_uncovered_census_keeps_the_route_for_an_acknowledged_stop() {
    let (mut e, business) = engine_with_business();
    let order = serde_json::from_str(
        r#"{"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":0.1,"price":36000,"triggerPrice":36000}"#,
    ).unwrap();
    e.handle(
        4.,
        Event::Command(Command::PlaceOrders {
            command: 42,
            orders: vec![order],
        }),
    );
    let actions = prepared(&mut e, 4.);
    let place = actions.iter().find(|action| matches!(action, Action::Http(http) if http.url.ends_with("/trade/order-algo"))).expect("place stop");
    reply(
        &mut e,
        place,
        &envelope(r#"{"algoId":"42","sCode":"0","sMsg":""}"#),
        4.5,
    );
    assert!(prepared(&mut e, 4.5).iter().any(|action| matches!(
        action,
        Action::Notice(Notice::CommandDone { command: 42, .. })
    )));
    close_business(&mut e, business);
    refresh(&mut e, 5., "");
    assert!(e.store().loaded().orders_stale);
    e.handle(
        6.,
        Event::Command(Command::CancelOrders {
            command: 43,
            ids: vec!["42".into()],
        }),
    );
    assert!(prepared(&mut e, 6.).iter().any(|action| matches!(action, Action::Http(http) if http.url.ends_with("/trade/cancel-algos"))), "the acknowledgement still identifies the stop while the Business feed is down");
}

#[test]
fn clean_orders_census_cannot_cover_a_business_gap_before_subscription() {
    let (mut e, business) = engine_with_business();
    let reconnect_actions = close_business(&mut e, business);
    refresh(&mut e, 5., "");
    assert!(
        e.store().loaded().orders_stale,
        "Business is still disconnected"
    );
    let (socket, at) = reconnect(&mut e, reconnect_actions);
    refresh(&mut e, at, "");
    assert!(
        e.store().loaded().orders_stale,
        "Business has not authenticated"
    );
    e.handle(
        at + 1.,
        Event::WsMessage {
            socket,
            text: LOGIN,
        },
    );
    let actions = prepared(&mut e, at + 1.);
    census(&mut e, at + 1., actions, "");
    assert!(
        e.store().loaded().orders_stale,
        "login did not acknowledge the order subscriptions"
    );
    subscription_ack(&mut e, socket, at + 2., "orders-algo");
    refresh(&mut e, at + 2., "");
    assert!(
        e.store().loaded().orders_stale,
        "an advance algo acknowledgement is still due"
    );
    let actions = subscription_ack(&mut e, socket, at + 3., "algo-advance");
    census(&mut e, at + 3., actions, "");
    assert!(
        !e.store().loaded().orders_stale,
        "a covering post-reconnect census restores freshness"
    );
}

#[test]
fn unacknowledged_order_topics_reconnect_without_releasing_the_gap() {
    let (mut e, business) = engine_with_business();
    let reconnect_actions = close_business(&mut e, business);
    let (socket, at) = reconnect(&mut e, reconnect_actions);
    e.handle(
        at + 1.,
        Event::WsMessage {
            socket,
            text: LOGIN,
        },
    );
    let actions = prepared(&mut e, at + 1.);
    let timed = census(&mut e, at + 1., actions, "");
    let (timer, due) = timed
        .iter()
        .find_map(|action| match action {
            Action::SetTimer { timer, at_ms } if *at_ms == at + 10_001. => Some((*timer, *at_ms)),
            _ => None,
        })
        .expect("order subscription deadline");
    e.handle(due, Event::TimerFired { timer });
    assert!(prepared(&mut e, due).iter().any(|action| matches!(
        action, Action::WsClose { socket: closed } if *closed == socket
    )));
    assert!(e.store().loaded().orders_stale);
}

#[test]
fn unreadable_algo_census_retries_until_a_clean_census_covers_the_gap() {
    let (mut e, business) = engine_with_business();
    let reconnect_actions = close_business(&mut e, business);
    let (socket, at) = reconnect(&mut e, reconnect_actions);
    e.handle(
        at,
        Event::WsMessage {
            socket,
            text: LOGIN,
        },
    );
    let actions = prepared(&mut e, at);
    census(&mut e, at, actions, "");
    subscription_ack(&mut e, socket, at, "orders-algo");
    let actions = subscription_ack(&mut e, socket, at, "algo-advance");
    let effects = census(&mut e, at, actions, UNREADABLE_STOP);
    assert_census_retries(&mut e, at, &effects);
}

#[test]
fn a_census_started_before_the_resubscription_cannot_cover_the_gap() {
    const LIVE_STOP: &str = r#"{"instId":"BTC-USDT-SWAP","algoId":"77","ordType":"conditional","state":"live","side":"sell","sz":"1","slTriggerPx":"36000","slOrdPx":"-1","reduceOnly":"true"}"#;
    let (mut e, business) = engine_with_business();
    let reconnect_actions = close_business(&mut e, business);
    let (socket, at) = reconnect(&mut e, reconnect_actions);
    e.handle(
        at + 1.,
        Event::WsMessage {
            socket,
            text: LOGIN,
        },
    );
    let actions = prepared(&mut e, at + 1.);
    census(&mut e, at + 1., actions, "");
    e.handle(
        at + 2.,
        Event::Command(Command::Venue {
            command: 30,
            action: VenueAction::RefreshOrders { symbols: None },
        }),
    );
    let early = prepared(&mut e, at + 2.);
    subscription_ack(&mut e, socket, at + 3., "orders-algo");
    let resubscribed = subscription_ack(&mut e, socket, at + 3., "algo-advance");
    // The early read answers after the acknowledgement, without the stop placed in between.
    census(&mut e, at + 4., early, "");
    assert!(
        e.store().loaded().orders_stale,
        "a read sent before the resubscription cannot prove the stop absent"
    );
    census(&mut e, at + 5., resubscribed, LIVE_STOP);
    assert!(!e.store().loaded().orders_stale);
    assert!(
        e.store()
            .orders()
            .iter()
            .any(|order| order.id.starts_with("77"))
    );
}

/// A read sent in the same millisecond as the resubscription, but before it, saw the stream gap.
#[test]
fn a_census_sent_in_the_resubscription_millisecond_but_before_it_cannot_cover_the_gap() {
    const LIVE_STOP: &str = r#"{"instId":"BTC-USDT-SWAP","algoId":"77","ordType":"conditional","state":"live","side":"sell","sz":"1","slTriggerPx":"36000","slOrdPx":"-1","reduceOnly":"true"}"#;
    let (mut e, business) = engine_with_business();
    let reconnect_actions = close_business(&mut e, business);
    let (socket, at) = reconnect(&mut e, reconnect_actions);
    e.handle(
        at,
        Event::WsMessage {
            socket,
            text: LOGIN,
        },
    );
    let actions = prepared(&mut e, at);
    census(&mut e, at, actions, "");
    e.handle(
        at + 1.,
        Event::Command(Command::Venue {
            command: 30,
            action: VenueAction::RefreshOrders { symbols: None },
        }),
    );
    let early = prepared(&mut e, at + 1.);
    subscription_ack(&mut e, socket, at + 1., "orders-algo");
    let resubscribed = subscription_ack(&mut e, socket, at + 1., "algo-advance");
    census(&mut e, at + 2., early, "");
    assert!(
        e.store().loaded().orders_stale,
        "a read sent before the resubscription cannot prove the stop absent"
    );
    census(&mut e, at + 3., resubscribed, LIVE_STOP);
    assert!(!e.store().loaded().orders_stale);
    assert!(
        e.store()
            .orders()
            .iter()
            .any(|order| order.id.starts_with("77"))
    );
}

#[test]
fn a_post_reconnect_census_missing_an_algo_page_stays_stale() {
    let (mut e, business) = engine_with_business();
    let reconnect_actions = close_business(&mut e, business);
    let (socket, at) = reconnect(&mut e, reconnect_actions);
    e.handle(
        at,
        Event::WsMessage {
            socket,
            text: LOGIN,
        },
    );
    let actions = prepared(&mut e, at);
    census(&mut e, at, actions, "");
    subscription_ack(&mut e, socket, at, "orders-algo");
    let actions = subscription_ack(&mut e, socket, at, "algo-advance");
    census_with(&mut e, at, actions, |_, http| {
        if http.url.contains("ordType=conditional") {
            r#"{"code":"1","msg":"read refused","data":[]}"#.to_owned()
        } else {
            envelope("")
        }
    });
    assert!(
        e.store().loaded().orders_stale,
        "the stop endpoint was never read after the resubscription"
    );
}

fn first_post_ack_census() -> (Engine<Okx>, Vec<Action>) {
    let (mut e, business, private, mut actions) = opening_account();
    for socket in [private, business] {
        e.handle(4., Event::WsOpened { socket });
        actions.extend(prepared(&mut e, 4.));
        e.handle(
            4.,
            Event::WsMessage {
                socket,
                text: LOGIN,
            },
        );
        actions.extend(handoff_actions(&mut e, 4.));
    }
    actions.extend(subscription_ack(&mut e, private, 4., "orders"));
    actions.extend(subscription_ack(&mut e, business, 4., "orders-algo"));
    actions.extend(subscription_ack(&mut e, business, 4., "algo-advance"));
    assert!(!e.store().loaded().orders);
    (e, actions)
}

#[test]
fn the_first_post_ack_census_retries_when_an_algo_is_unreadable() {
    let (mut e, actions) = first_post_ack_census();
    let effects = census(&mut e, 4., actions, UNREADABLE_STOP);
    assert!(e.store().loaded().orders);
    assert_census_retries(&mut e, 4., &effects);
}

#[test]
fn the_first_census_stays_stale_when_a_newer_order_refuses_a_symbol() {
    let (mut e, actions) = first_post_ack_census();
    let order: safe_cex_engine::model::Order = serde_json::from_value(serde_json::json!({
        "id": "newer", "status": "open", "symbol": "BTCUSDT", "type": "limit",
        "side": "buy", "price": 38000, "amount": 0.04, "remaining": 0.04,
        "filled": 0, "reduceOnly": false, "lastUpdate": 5,
    }))
    .unwrap();
    let effects = census_with(&mut e, 5., actions, |e, http| {
        if http.url.contains("ordType=move_order_stop") {
            e.store_mut().upsert_order(order.clone());
        }
        envelope("")
    });
    assert!(e.store().order("newer").is_some());
    assert_census_retries(&mut e, 4., &effects);
}

#[test]
fn a_routine_census_with_an_unreadable_algo_invalidates_a_current_list() {
    let (mut e, _) = engine_with_business();
    let effects = refresh(&mut e, 7., UNREADABLE_STOP);
    assert_census_retries(&mut e, 7., &effects);
}

#[test]
fn a_failed_later_page_does_not_hide_an_unreadable_order_seen_earlier() {
    for unreadable in [false, true] {
        let (mut e, _) = engine_with_business();
        e.handle(
            7.,
            Event::Command(Command::Venue {
                command: 30,
                action: VenueAction::RefreshOrders { symbols: None },
            }),
        );
        let actions = prepared(&mut e, 7.);
        let effects = census_with(&mut e, 7., actions, |_, http| {
            if http.url.contains("ordType=conditional") && unreadable {
                envelope(UNREADABLE_STOP)
            } else if http.url.contains("ordType=move_order_stop") {
                r#"{"code":"1","msg":"read refused","data":[]}"#.to_owned()
            } else {
                envelope("")
            }
        });
        assert_eq!(e.store().loaded().orders_stale, unreadable);
        if unreadable {
            assert_census_retries_at(&mut e, 5_007., &effects);
        }
    }
}

fn assert_census_retries(e: &mut Engine<Okx>, at: f64, effects: &[Action]) {
    assert_census_retries_at(e, at + 2_000., effects);
}

fn assert_census_retries_at(e: &mut Engine<Okx>, expected_due: f64, effects: &[Action]) {
    assert!(e.store().loaded().orders_stale);
    let (retry, due) = effects
        .iter()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms == expected_due => Some((*timer, *at_ms)),
            _ => None,
        })
        .unwrap_or_else(|| {
            let timers: Vec<f64> = effects
                .iter()
                .filter_map(|action| match action {
                    Action::SetTimer { at_ms, .. } => Some(*at_ms),
                    _ => None,
                })
                .collect();
            panic!("covering retry at {expected_due} is missing from {timers:?}");
        });
    e.handle(due, Event::TimerFired { timer: retry });
    let actions = prepared(e, due);
    census(e, due, actions, "");
    assert!(!e.store().loaded().orders_stale);
}

#[test]
fn the_ready_trading_fixture_has_covering_orders_for_bulk_cancel() {
    let mut e = trading_engine();
    assert!(e.store().loaded().orders && !e.store().loaded().orders_stale);
    e.handle(
        5.,
        Event::Command(Command::CancelSymbolOrders {
            command: 51,
            symbol: "BTCUSDT".into(),
        }),
    );
    assert!(prepared(&mut e, 5.).iter().any(|action| {
        matches!(
            action,
            Action::Notice(Notice::CommandDone { command: 51, .. })
        )
    }));
}

#[test]
fn cancel_symbol_cannot_report_an_empty_stale_list_as_cleared() {
    let (mut e, business) = engine_with_business();
    close_business(&mut e, business);
    let command = 40;
    e.handle(
        6.,
        Event::Command(Command::CancelSymbolOrders {
            command,
            symbol: "BTCUSDT".into(),
        }),
    );
    let mut actions = prepared(&mut e, 6.);
    assert!(
        reads_before_cancelling(&actions),
        "a stale list is read, never reported cleared"
    );
    let read = take_http(&mut actions);
    reply(
        &mut e,
        &read,
        r#"{"code":"50001","msg":"busy","data":[]}"#,
        6.5,
    );
    assert!(prepared(&mut e, 6.5).iter().any(|action| matches!(
        action, Action::Notice(Notice::CommandFailed { command: id, .. }) if *id == command
    )));

    let order = serde_json::from_value(serde_json::json!({
        "id": "123", "status": "open", "symbol": "BTCUSDT", "type": "limit",
        "side": "buy", "price": 38000, "amount": 0.04, "remaining": 0.04,
        "filled": 0, "reduceOnly": false, "lastUpdate": 4,
    }))
    .unwrap();
    e.store_mut().upsert_order(order);
    e.handle(
        7.,
        Event::Command(Command::CancelOrders {
            command: 41,
            ids: vec!["123".into()],
        }),
    );
    assert!(
        prepared(&mut e, 7.).iter().any(|action| matches!(
            action, Action::Http(http) if http.url.ends_with("/trade/cancel-batch-orders")
        )),
        "the known ID remains cancellable"
    );
}

fn unreadable_notices(actions: &[Action]) -> Vec<&'static str> {
    actions
        .iter()
        .filter_map(|action| match action {
            Action::Notice(Notice::Event(event))
                if matches!(event.code, "orders.unreadable" | "orders.readable") =>
            {
                Some(event.code)
            }
            _ => None,
        })
        .collect()
}

/// TEAL-935: an unreadable working algo on the live stream leaves the list stale, as a census
/// does, tells the user once, and a clean census then covers the account and clears the notice.
#[test]
fn an_unreadable_working_algo_on_the_stream_holds_coverage_and_is_told_once() {
    let (mut e, business) = engine_with_business();
    let frame = format!(
        r#"{{"arg":{{"channel":"orders-algo","instType":"SWAP"}},"data":[{UNREADABLE_STOP}]}}"#
    );
    let mut told = Vec::new();
    let mut effects = Vec::new();
    for at in [6., 7.] {
        e.handle(
            at,
            Event::WsMessage {
                socket: business,
                text: &frame,
            },
        );
        let actions = prepared(&mut e, at);
        told.extend(unreadable_notices(&actions));
        effects.extend(actions);
        assert!(
            e.store().loaded().orders_stale,
            "the stream reported a stop it cannot read"
        );
    }
    assert_eq!(told, ["orders.unreadable"], "told once");
    let mut pending: Vec<_> = effects
        .into_iter()
        .filter_map(|a| match a {
            Action::SetTimer { timer, at_ms } => Some((at_ms, timer)),
            _ => None,
        })
        .collect();
    pending.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut cleared = Vec::new();
    for (at, timer) in pending {
        e.handle(at, Event::TimerFired { timer });
        let actions = prepared(&mut e, at);
        if actions.iter().any(|a| matches!(a, Action::Http(_))) {
            let effects = census(&mut e, at, actions, "");
            cleared.extend(unreadable_notices(&effects));
            break;
        }
    }
    assert!(
        !e.store().loaded().orders_stale,
        "a clean census covers the account again"
    );
    assert_eq!(cleared, ["orders.readable"]);
}

/// Runs a census whose pages answer empty and, once its conditional page has answered, the
/// stream reports `UNREADABLE_STOP`. Returns the census's effects, the actions that report
/// left, and how many censuses read the pending page.
fn census_outrun_by_an_unreadable_stop(
    e: &mut Engine<Okx>,
    business: SocketId,
    fire_follow_up: bool,
) -> (Vec<Action>, Vec<Action>, usize) {
    e.handle(
        10.,
        Event::Command(Command::Venue {
            command: 30,
            action: VenueAction::RefreshOrders { symbols: None },
        }),
    );
    let actions = prepared(e, 10.);
    let (mut conditional_seen, mut reported, mut pending_reads) = (false, Vec::new(), 0);
    let effects = census_with(e, 10., actions, |e, http| {
        if http.url.contains("orders-pending") {
            pending_reads += 1;
        }
        if conditional_seen && reported.is_empty() {
            let frame = format!(
                r#"{{"arg":{{"channel":"orders-algo","instType":"SWAP"}},"data":[{UNREADABLE_STOP}]}}"#
            );
            e.handle(
                10.,
                Event::WsMessage {
                    socket: business,
                    text: &frame,
                },
            );
            reported = prepared(e, 10.);
            if fire_follow_up {
                for action in &reported {
                    if let Action::SetTimer { timer, .. } = action {
                        e.handle(10., Event::TimerFired { timer: *timer });
                    }
                }
            }
        }
        conditional_seen |= http.url.contains("ordType=conditional");
        envelope("")
    });
    assert!(!reported.is_empty(), "the stop arrived during the census");
    (effects, reported, pending_reads)
}

/// CodeRabbit (#4482): a follow-up asked for while a census runs is owed after it, so an older
/// census that cannot cover the stream's stop is followed by one that can.
#[test]
fn a_follow_up_that_meets_a_running_census_is_owed_after_it() {
    let (mut e, business) = engine_with_business();
    let (_, _, pending_reads) = census_outrun_by_an_unreadable_stop(&mut e, business, true);
    assert_eq!(pending_reads, 2, "the follow-up was dropped");
    assert!(!e.store().loaded().orders_stale);
}

/// CodeRabbit (#4482): a census started before the stream reported an unreadable stop cannot
/// clear that stop's notice; one started after it can.
#[test]
fn a_census_older_than_an_unreadable_stop_keeps_its_notice() {
    let (mut e, business) = engine_with_business();
    let (effects, reported, _) = census_outrun_by_an_unreadable_stop(&mut e, business, false);
    assert_eq!(unreadable_notices(&reported), ["orders.unreadable"]);
    assert!(
        unreadable_notices(&effects).is_empty(),
        "an older census cleared the notice"
    );
    let follow_up = reported
        .iter()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } => Some((*at_ms, *timer)),
            _ => None,
        })
        .expect("a follow-up census");
    e.handle(follow_up.0, Event::TimerFired { timer: follow_up.1 });
    let actions = prepared(&mut e, follow_up.0);
    let effects = census(&mut e, follow_up.0, actions, "");
    assert_eq!(unreadable_notices(&effects), ["orders.readable"]);
}

/// CodeRabbit (#4482): a successor census started in the same millisecond as the stream's
/// unreadable stop still clears its notice once it omits the stop.
#[test]
fn a_census_started_in_the_observation_millisecond_clears_its_notice() {
    let (mut e, business) = engine_with_business();
    let frame = format!(
        r#"{{"arg":{{"channel":"orders-algo","instType":"SWAP"}},"data":[{UNREADABLE_STOP}]}}"#
    );
    e.handle(
        10.,
        Event::WsMessage {
            socket: business,
            text: &frame,
        },
    );
    let reported = prepared(&mut e, 10.);
    assert_eq!(unreadable_notices(&reported), ["orders.unreadable"]);
    let timer = reported
        .iter()
        .find_map(|a| match a {
            Action::SetTimer { timer, .. } => Some(*timer),
            _ => None,
        })
        .expect("a follow-up census");
    e.handle(10., Event::TimerFired { timer });
    let actions = prepared(&mut e, 10.);
    let effects = census(&mut e, 10., actions, "");
    assert_eq!(unreadable_notices(&effects), ["orders.readable"]);
}

/// CodeRabbit (#4482): a working update on an instrument whose catalogue row was malformed (one the
/// account may hold) leaves the list stale until a census covers it, as a census row would.
#[test]
fn a_working_update_on_an_uncatalogued_instrument_holds_coverage() {
    let malformed = MARKET
        .replace("BTC-USDT-SWAP", "ETH-USDT-SWAP")
        .replace(r#""ctType":"linear""#, r#""ctType":"""#);
    let (mut e, business, _) = engine_after_login_with(true, &format!("{MARKET},{malformed}"));
    assert!(!e.store().loaded().orders_stale);
    let stop = LIVE_STOP_77.replace("BTC-USDT-SWAP", "ETH-USDT-SWAP");
    let frame =
        format!(r#"{{"arg":{{"channel":"orders-algo","instType":"SWAP"}},"data":[{stop}]}}"#);
    e.handle(
        10.,
        Event::WsMessage {
            socket: business,
            text: &frame,
        },
    );
    let actions = prepared(&mut e, 10.);
    assert!(
        e.store().loaded().orders_stale,
        "a working order the catalogue cannot place left the list current"
    );
    assert!(
        actions.iter().any(|a| matches!(a, Action::SetTimer { .. })),
        "a census is asked for"
    );
}

/// Reviewer A (#4482): a working stream row with no `instId` holds coverage, as the census rejects
/// the same row. A numeric one reads as its text, an uncatalogued market, on both paths alike.
#[test]
fn review_a4482_a_working_stream_row_with_no_inst_id_holds_coverage() {
    let (mut e, business) = engine_with_business();
    let row = UNREADABLE_STOP.replace(r#""instId":"BTC-USDT-SWAP","#, "");
    let frame =
        format!(r#"{{"arg":{{"channel":"orders-algo","instType":"SWAP"}},"data":[{row}]}}"#);
    e.handle(
        6.,
        Event::WsMessage {
            socket: business,
            text: &frame,
        },
    );
    let _ = prepared(&mut e, 6.);
    assert!(e.store().loaded().orders_stale);
}

/// Reviewer B (#4482): an OKX iceberg pushed on `algo-advance` is an algo the SDK does not model,
/// skipped as before, so it neither holds coverage nor is told unreadable. The row is OKX's own
/// documented push example (docs-v5 "Advance algo orders channel", read 2026-12-22, made SWAP),
/// not a live capture: no `ordId`, no `accFillSz`, `actualSz` instead. TWAP and chase algos
/// skip alike; a type named nowhere still holds coverage.
#[test]
fn review_b4482_an_unmodelled_algo_advance_row_holds_nothing() {
    const ICEBERG: &str = r#"{"actualPx":"","actualSide":"","actualSz":"0","algoId":"355056228680335360","cTime":"1630924001545","ccy":"","clOrdId":"","count":"1","instId":"BTC-USDT-SWAP","instType":"SWAP","lever":"0","notionalUsd":"","ordPx":"","ordType":"iceberg","pTime":"1630924295204","posSide":"net","pxLimit":"10","pxSpread":"1","pxVar":"","side":"buy","slOrdPx":"","slTriggerPx":"","state":"pause","sz":"0.1","szLimit":"0.1","tdMode":"cross","timeInterval":"","tpOrdPx":"","tpTriggerPx":"","tag":"adadadadad","triggerPx":"","triggerTime":"","tradeQuoteCcy":"USDT","callbackRatio":"","callbackSpread":"","activePx":"","moveTriggerPx":"","failCode":"","algoClOrdId":"","reduceOnly":"","isTradeBorrowMode":true}"#;
    for (ord_type, held) in [
        ("iceberg", false),
        ("twap", false),
        ("chase", false),
        ("smart_iceberg", true),
    ] {
        let (mut e, business) = engine_with_business();
        assert!(!e.store().loaded().orders_stale);
        let row = ICEBERG.replace(
            r#""ordType":"iceberg""#,
            &format!(r#""ordType":"{ord_type}""#),
        );
        let frame = format!(
            r#"{{"arg":{{"channel":"algo-advance","instType":"SWAP","uid":"77982378738415879"}},"data":[{row}]}}"#
        );
        e.handle(
            6.,
            Event::WsMessage {
                socket: business,
                text: &frame,
            },
        );
        let actions = prepared(&mut e, 6.);
        assert_eq!(e.store().loaded().orders_stale, held, "{ord_type}");
        let told = unreadable_notices(&actions);
        assert_eq!(told.is_empty(), !held, "{ord_type}: {told:?}");
    }
}

/// TEAL-935: an unreadable working row in a census is told once across retries.
#[test]
fn an_unreadable_census_row_is_told_once_across_retries() {
    let (mut e, _) = engine_with_business();
    let mut told = unreadable_notices(&refresh(&mut e, 7., UNREADABLE_STOP));
    told.extend(unreadable_notices(&refresh(&mut e, 8., UNREADABLE_STOP)));
    assert_eq!(told, ["orders.unreadable"]);
    assert!(e.store().loaded().orders_stale);
}

// Reviewer B's offline fixtures from PR #4482 (TEAL-935).

const LIVE_STOP_77: &str = r#"{"instId":"BTC-USDT-SWAP","algoId":"77","ordType":"conditional","state":"live","side":"sell","sz":"1","slTriggerPx":"36000","slOrdPx":"-1","reduceOnly":"true"}"#;
const UNREADABLE_REGULAR: &str = r#"{"instId":"BTC-USDT-SWAP","ordId":"9","ordType":"mystery","state":"live","side":"buy","sz":"1","px":"1"}"#;

/// Like `census_with`, but `None` fails the request at the transport.
fn census_or_fail(
    e: &mut Engine<Okx>,
    now: f64,
    actions: Vec<Action>,
    mut response: impl FnMut(&HttpRequest) -> Option<String>,
) -> Vec<Action> {
    let mut pending = std::collections::VecDeque::from(actions);
    let mut effects = Vec::new();
    while let Some(action) = pending.pop_front() {
        if let Action::Http(http) = &action {
            let body = if http.url.contains("account-position-risk") {
                Some(envelope(r#"{"balData":[{"ccy":"USDT","eq":"5000"}]}"#))
            } else {
                response(http)
            };
            match body {
                Some(body) => reply(e, &action, &body, now),
                None => e.handle(
                    now,
                    Event::HttpFailed {
                        request: http.id,
                        error: "reset",
                    },
                ),
            }
            pending.extend(prepared(e, now));
        } else if matches!(&action, Action::SetTimer { at_ms, .. } if *at_ms == now) {
            if let Action::SetTimer { timer, .. } = action {
                e.handle(now, Event::TimerFired { timer });
                pending.extend(prepared(e, now));
            }
        } else {
            effects.push(action);
        }
    }
    effects
}

fn fire_due_timers(e: &mut Engine<Okx>, effects: &[Action], until: f64, stop: &str) {
    let mut timers: Vec<_> = effects
        .iter()
        .filter_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms <= until => Some((*at_ms, *timer)),
            _ => None,
        })
        .collect();
    timers.sort_by(|a, b| a.0.total_cmp(&b.0));
    for (at, timer) in timers {
        e.handle(at, Event::TimerFired { timer });
        let actions = prepared(e, at);
        census(e, at, actions, stop);
    }
}

fn is_regular_page(http: &HttpRequest) -> bool {
    http.url.contains("/trade/orders-pending")
}

/// Review O1: the FIRST census ever, with an unreadable regular (not algo) row, must load the
/// list but keep it stale, refuse symbol-wide cancel, and retry until a clean census covers it.
#[test]
fn review_first_census_with_unreadable_regular_row_stays_stale_and_retries() {
    let (mut e, actions) = first_post_ack_census();
    let effects = census_with(&mut e, 4., actions, |_, http| {
        if is_regular_page(http) {
            envelope(UNREADABLE_REGULAR)
        } else {
            envelope("")
        }
    });
    assert!(e.store().loaded().orders);
    assert!(
        e.store().loaded().orders_stale,
        "unreadable working order cannot prove coverage"
    );
    e.handle(
        5.,
        Event::Command(Command::CancelSymbolOrders {
            command: 90,
            symbol: "BTCUSDT".into(),
        }),
    );
    assert!(
        reads_before_cancelling(&prepared(&mut e, 5.)),
        "bulk cancel on an uncovered list reads OKX's list first"
    );
    assert_census_retries(&mut e, 4., &effects);
}

/// Review O2: an unreadable algo page followed by a TRANSPORT failure (not a venue code) on a
/// later page must still leave a current list stale and owe a covering retry.
#[test]
fn review_transport_failure_after_unreadable_page_keeps_hold() {
    let (mut e, _) = engine_with_business();
    assert!(!e.store().loaded().orders_stale);
    e.handle(
        7.,
        Event::Command(Command::Venue {
            command: 30,
            action: VenueAction::RefreshOrders { symbols: None },
        }),
    );
    let actions = prepared(&mut e, 7.);
    let effects = census_or_fail(&mut e, 7., actions, |http| {
        if http.url.contains("ordType=conditional") {
            Some(envelope(UNREADABLE_STOP))
        } else if http.url.contains("ordType=move_order_stop") {
            None
        } else {
            Some(envelope(""))
        }
    });
    assert!(
        e.store().loaded().orders_stale,
        "the unreadable stop may still rest"
    );
    // Whatever retry the failure armed, a later clean census must restore freshness.
    fire_due_timers(&mut e, &effects, 60_000., "");
    assert!(
        !e.store().loaded().orders_stale,
        "a clean retry restores coverage"
    );
}

fn private_reconnect(e: &mut Engine<Okx>, actions: Vec<Action>) -> (SocketId, f64) {
    let mut timers: Vec<_> = actions
        .into_iter()
        .filter_map(|a| match a {
            Action::SetTimer { timer, at_ms } => Some((at_ms, timer)),
            _ => None,
        })
        .collect();
    timers.sort_by(|a, b| a.0.total_cmp(&b.0));
    for (at, timer) in timers {
        e.handle(at, Event::TimerFired { timer });
        let found = prepared(e, at).into_iter().find_map(|action| match action {
            Action::WsConnect { socket, url, .. } if url.ends_with("/private") => Some(socket),
            _ => None,
        });
        if let Some(socket) = found {
            e.handle(at, Event::WsOpened { socket });
            prepared(e, at);
            return (socket, at);
        }
    }
    panic!("replacement Private socket");
}

/// Review O3: a census sent in the same millisecond in which the Private (regular orders)
/// socket then drops cannot cover; only the Private resubscription's census can.
#[test]
fn review_census_sent_in_the_millisecond_private_drops_cannot_cover() {
    let (mut e, _business, private) = engine_after_login(true);
    assert!(!e.store().loaded().orders_stale);
    e.handle(
        7.,
        Event::Command(Command::Venue {
            command: 30,
            action: VenueAction::RefreshOrders { symbols: None },
        }),
    );
    let early = prepared(&mut e, 7.);
    e.handle(
        7.,
        Event::WsClosed {
            socket: private,
            code: 1006,
        },
    );
    let reconnect_actions = prepared(&mut e, 7.);
    assert!(e.store().loaded().orders_stale);
    census(&mut e, 8., early, "");
    assert!(
        e.store().loaded().orders_stale,
        "the Private gap opened while that census was out"
    );
    let (socket, at) = private_reconnect(&mut e, reconnect_actions);
    e.handle(
        at,
        Event::WsMessage {
            socket,
            text: LOGIN,
        },
    );
    let actions = prepared(&mut e, at);
    census(&mut e, at, actions, "");
    assert!(
        e.store().loaded().orders_stale,
        "login alone is not the orders acknowledgement"
    );
    let actions = subscription_ack(&mut e, socket, at + 1., "orders");
    census(&mut e, at + 1., actions, LIVE_STOP_77);
    assert!(!e.store().loaded().orders_stale);
    assert!(e.store().orders().iter().any(|o| o.id.starts_with("77")));
}

/// Review O4: both order sockets drop; Business re-acknowledges first. A census then cannot cover
/// while Private is still down, and the census it gets after Private acks does.
#[test]
fn review_business_ack_while_private_gap_open_stays_stale() {
    let (mut e, business, private) = engine_after_login(true);
    e.handle(
        5.,
        Event::WsClosed {
            socket: private,
            code: 1006,
        },
    );
    let private_actions = prepared(&mut e, 5.);
    let business_actions = close_business(&mut e, business);
    let (bsocket, at) = reconnect(&mut e, business_actions);
    e.handle(
        at,
        Event::WsMessage {
            socket: bsocket,
            text: LOGIN,
        },
    );
    let actions = prepared(&mut e, at);
    census(&mut e, at, actions, "");
    subscription_ack(&mut e, bsocket, at, "orders-algo");
    let actions = subscription_ack(&mut e, bsocket, at, "algo-advance");
    census(&mut e, at, actions, "");
    assert!(
        e.store().loaded().orders_stale,
        "Private orders are still not streaming"
    );
    refresh(&mut e, at + 1., "");
    assert!(e.store().loaded().orders_stale);
    let (psocket, pat) = private_reconnect(&mut e, private_actions);
    let pat = pat.max(at + 2.);
    e.handle(
        pat,
        Event::WsMessage {
            socket: psocket,
            text: LOGIN,
        },
    );
    let actions = prepared(&mut e, pat);
    census(&mut e, pat, actions, "");
    let actions = subscription_ack(&mut e, psocket, pat, "orders");
    census(&mut e, pat, actions, LIVE_STOP_77);
    assert!(!e.store().loaded().orders_stale);
}

/// Review O5: a streamed stop must survive an empty census sent during a Business gap, so a
/// planner that resumes on the next covering list never places a second protective stop.
#[test]
fn review_streamed_stop_survives_an_uncovered_empty_census() {
    let (mut e, business) = engine_with_business();
    let push = format!(
        r#"{{"arg":{{"channel":"orders-algo","instType":"SWAP"}},"data":[{}]}}"#,
        LIVE_STOP_77.replace(r#""state":"live""#, r#""state":"live","uTime":"5""#)
    );
    e.handle(
        4.5,
        Event::WsMessage {
            socket: business,
            text: &push,
        },
    );
    prepared(&mut e, 4.5);
    let before: Vec<_> = e.store().orders().iter().map(|o| o.id.clone()).collect();
    assert!(
        before.iter().any(|id| id.starts_with("77")),
        "streamed stop is stored: {before:?}"
    );
    close_business(&mut e, business);
    refresh(&mut e, 5., "");
    assert!(e.store().loaded().orders_stale);
    // REST read after the push may drop the row; the list stays stale and bulk cancel reads first.
    e.handle(
        6.,
        Event::Command(Command::CancelSymbolOrders {
            command: 91,
            symbol: "BTCUSDT".into(),
        }),
    );
    assert!(reads_before_cancelling(&prepared(&mut e, 6.)));
    assert!(e.store().loaded().orders_stale);
}

/// The one symbol held back by an order of its own; `loaded.ordersStale` still says stale.
fn assert_only_btc_is_held(e: &Engine<Okx>) {
    assert!(
        e.store().loaded().orders_stale,
        "older readers still see it"
    );
    assert!(!e.store().orders_stale_everywhere());
    assert!(e.store().orders_stale_for("BTCUSDT"));
    assert!(!e.store().orders_stale_for("ETHUSDT"));
}

fn assert_the_account_is_held(e: &Engine<Okx>) {
    assert!(e.store().loaded().orders_stale);
    assert!(e.store().orders_stale_everywhere());
}

/// TEAL-992: a pushed row that can't be read holds its own symbol; one naming no market we know
/// holds the account.
#[test]
fn a_pushed_unreadable_stop_holds_only_the_symbol_it_names() {
    for (row, named) in [
        (UNREADABLE_STOP.to_owned(), true),
        (
            UNREADABLE_STOP.replace("BTC-USDT-SWAP", "NEW-USDT-SWAP"),
            false,
        ),
        (
            UNREADABLE_STOP.replace(r#""instId":"BTC-USDT-SWAP","#, ""),
            false,
        ),
        (UNREADABLE_STOP.replace(r#""algoId":"42","#, ""), false),
    ] {
        let (mut e, business) = engine_with_business();
        let push =
            format!(r#"{{"arg":{{"channel":"orders-algo","instType":"SWAP"}},"data":[{row}]}}"#);
        e.handle(
            5.,
            Event::WsMessage {
                socket: business,
                text: &push,
            },
        );
        if named {
            assert_only_btc_is_held(&e);
        } else {
            assert_the_account_is_held(&e);
        }
    }
}

/// TEAL-992: a reconnect holds the account whatever was held before it, until a covering census
/// leaves only the symbol whose stop still can't be read.
#[test]
fn a_reconnect_holds_the_account_until_a_covering_census_narrows_it() {
    let (mut e, business) = engine_with_business();
    refresh(&mut e, 4.5, UNREADABLE_STOP);
    assert_only_btc_is_held(&e);
    let reconnect_actions = close_business(&mut e, business);
    assert_the_account_is_held(&e);
    let (socket, at) = reconnect(&mut e, reconnect_actions);
    refresh(&mut e, at, UNREADABLE_STOP);
    assert_the_account_is_held(&e);
    e.handle(
        at,
        Event::WsMessage {
            socket,
            text: LOGIN,
        },
    );
    let actions = prepared(&mut e, at);
    census(&mut e, at, actions, UNREADABLE_STOP);
    subscription_ack(&mut e, socket, at, "orders-algo");
    let actions = subscription_ack(&mut e, socket, at, "algo-advance");
    census(&mut e, at, actions, UNREADABLE_STOP);
    assert_only_btc_is_held(&e);
    refresh(&mut e, at + 1., "");
    assert!(!e.store().loaded().orders_stale);
}

/// Review O6: an unreadable stop that keeps resting keeps its symbol stale on every retry, with
/// the retry capped rather than ending; no other symbol waits for it (TEAL-992).
#[test]
fn review_a_persistent_unreadable_stop_keeps_only_its_symbol_stale() {
    let (mut e, _) = engine_with_business();
    let mut pool: Vec<(f64, safe_cex_engine::TimerId)> = Vec::new();
    let track_timers = |pool: &mut Vec<(f64, safe_cex_engine::TimerId)>, effects: Vec<Action>| {
        for a in effects {
            match a {
                Action::SetTimer { timer, at_ms } => pool.push((at_ms, timer)),
                Action::ClearTimer { timer } => pool.retain(|(_, t)| *t != timer),
                _ => {}
            }
        }
    };
    let effects = refresh(&mut e, 7., UNREADABLE_STOP);
    track_timers(&mut pool, effects);
    let mut censuses = Vec::new();
    while let Some(index) = (0..pool.len()).min_by(|a, b| pool[*a].0.total_cmp(&pool[*b].0)) {
        let (at, timer) = pool.remove(index);
        if at > 400_000. {
            break;
        }
        e.handle(at, Event::TimerFired { timer });
        let actions = prepared(&mut e, at);
        if actions
            .iter()
            .any(|a| matches!(a, Action::Http(h) if is_regular_page(h)))
        {
            censuses.push(at);
        }
        let effects = census(&mut e, at, actions, UNREADABLE_STOP);
        track_timers(&mut pool, effects);
    }
    assert!(censuses.len() >= 8, "the retry chain ended: {censuses:?}");
    assert_only_btc_is_held(&e);
}

const STALE_LIST_ORDER: &str = r#"{"instId":"BTC-USDT-SWAP","ordId":"123","clOrdId":"","state":"live","side":"buy","ordType":"limit","px":"38000","sz":"4","accFillSz":"0"}"#;
const UNSTORED_ORDER: &str = r#"{"instId":"BTC-USDT-SWAP","ordId":"124","clOrdId":"","state":"live","side":"sell","ordType":"limit","px":"42000","sz":"2","accFillSz":"0"}"#;
const UNSTORED_STOP: &str = r#"{"instId":"BTC-USDT-SWAP","algoId":"77","ordType":"conditional","state":"live","side":"sell","sz":"1","slTriggerPx":"30000","slOrdPx":"-1"}"#;

fn store_open_order(e: &mut Engine<Okx>) {
    let order = serde_json::from_value(serde_json::json!({
        "id": "123", "status": "open", "symbol": "BTCUSDT", "type": "limit",
        "side": "buy", "price": 38000, "amount": 0.04, "remaining": 0.04,
        "filled": 0, "reduceOnly": false, "lastUpdate": 4,
    }))
    .unwrap();
    e.store_mut().upsert_order(order);
}

/// One row of a cancel request's body.
#[derive(serde::Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct CancelRow {
    ord_id: String,
    algo_id: String,
}

fn cancel_rows(body: &str) -> Vec<CancelRow> {
    serde_json::from_str(body).unwrap_or_default()
}

/// Answers a Cancel All's reads from `listed` and acknowledges every cancel it sends, recording
/// each request as (path, body).
fn answer_cancel_all(
    e: &mut Engine<Okx>,
    now: f64,
    actions: Vec<Action>,
    listed: impl Fn(&HttpRequest) -> Option<String>,
) -> (Vec<(String, String)>, Vec<Action>) {
    let mut sent = Vec::new();
    let effects = census_with(e, now, actions, |_, http| {
        let path = http
            .url
            .split("/api/v5")
            .nth(1)
            .unwrap_or(&http.url)
            .to_owned();
        let body = http.body.clone().unwrap_or_default();
        sent.push((path.clone(), body.clone()));
        if let Some(rows) = listed(http) {
            return rows;
        }
        let acks: Vec<String> = cancel_rows(&body)
            .iter()
            .map(|r| {
                format!(
                    r#"{{"ordId":"{}","algoId":"{}","sCode":"0","sMsg":""}}"#,
                    r.ord_id, r.algo_id
                )
            })
            .collect();
        if path.starts_with("/trade/order?") {
            envelope(&STALE_LIST_ORDER.replace(r#""state":"live""#, r#""state":"canceled""#))
        } else {
            envelope(&acks.join(","))
        }
    });
    (sent, effects)
}

fn pending_rows(http: &HttpRequest) -> Option<String> {
    if http.url.contains("/trade/orders-pending?") {
        Some(envelope(&format!("{STALE_LIST_ORDER},{UNSTORED_ORDER}")))
    } else if http.url.contains("/trade/orders-algo-pending?") {
        Some(if http.url.contains("ordType=conditional") {
            envelope(UNSTORED_STOP)
        } else {
            envelope("")
        })
    } else {
        None
    }
}

/// TEAL-935 review B: Cancel All on a stale list reads the symbol's orders from OKX, then cancels
/// every working order that read lists, known to the store or not.
#[test]
fn cancel_all_on_a_stale_list_cancels_what_okx_lists() {
    let (mut e, business) = engine_with_business();
    store_open_order(&mut e);
    close_business(&mut e, business);
    e.handle(
        6.,
        Event::Command(Command::CancelSymbolOrders {
            command: 40,
            symbol: "BTCUSDT".into(),
        }),
    );
    let actions = prepared(&mut e, 6.);
    let (sent, effects) = answer_cancel_all(&mut e, 6., actions, pending_rows);
    let paths: Vec<&str> = sent.iter().map(|(path, _)| path.as_str()).collect();
    assert_eq!(
        paths[..6],
        [
            "/trade/orders-pending?instId=BTC-USDT-SWAP",
            "/trade/orders-algo-pending?instId=BTC-USDT-SWAP&ordType=oco",
            "/trade/orders-algo-pending?instId=BTC-USDT-SWAP&ordType=conditional",
            "/trade/orders-algo-pending?instId=BTC-USDT-SWAP&ordType=trigger",
            "/trade/orders-algo-pending?instId=BTC-USDT-SWAP&ordType=move_order_stop",
            "/trade/cancel-batch-orders",
        ],
        "every list is read before any write"
    );
    let regular = cancel_rows(&sent[5].1);
    let ids: Vec<_> = regular.iter().map(|r| r.ord_id.as_str()).collect();
    assert_eq!(ids, ["123", "124"]);
    let algos: Vec<_> = sent
        .iter()
        .filter(|(path, _)| path == "/trade/cancel-algos")
        .collect();
    assert_eq!(algos.len(), 1);
    assert!(algos[0].1.contains(r#""algoId":"77""#), "{}", algos[0].1);
    assert!(
        effects
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 40, .. }))),
        "{effects:?}"
    );
}

/// A refused or lost read cancels nothing and says the orders may still be open.
#[test]
fn cancel_all_whose_read_fails_cancels_nothing_and_says_so() {
    for lost in [false, true] {
        let (mut e, business) = engine_with_business();
        store_open_order(&mut e);
        close_business(&mut e, business);
        e.handle(
            6.,
            Event::Command(Command::CancelSymbolOrders {
                command: 41,
                symbol: "BTCUSDT".into(),
            }),
        );
        let mut actions = prepared(&mut e, 6.);
        let read = take_http(&mut actions);
        let Action::Http(http) = &read else {
            unreachable!()
        };
        assert!(
            http.url
                .contains("/trade/orders-pending?instId=BTC-USDT-SWAP")
        );
        if lost {
            e.handle(
                7.,
                Event::HttpFailed {
                    request: http.id,
                    error: "timed out",
                },
            );
        } else {
            reply(
                &mut e,
                &read,
                r#"{"code":"50001","msg":"Service temporarily unavailable","data":[]}"#,
                7.,
            );
        }
        let after = prepared(&mut e, 7.);
        assert!(
            !after.iter().any(|a| matches!(a, Action::Http(_))),
            "no write follows an unread list: {after:?}"
        );
        let error = after
            .iter()
            .find_map(|a| match a {
                Action::Notice(Notice::CommandFailed { command: 41, error }) => Some(error),
                _ => None,
            })
            .expect("the command fails");
        assert_eq!(
            error.outcome,
            Some(safe_cex_engine::Outcome::NotSent),
            "{lost}"
        );
        assert!(
            error.message.contains("none were cancelled"),
            "{}",
            error.message
        );
        assert!(
            error.message.ends_with("They may still be open."),
            "{}",
            error.message
        );
        assert_eq!(
            e.store().order("123").map(|o| o.status),
            Some(safe_cex_engine::model::OrderStatus::Open)
        );
    }
}

/// Control: a current list cancels every stored order exactly once, with no read first.
#[test]
fn cancel_all_on_a_current_list_cancels_each_order_once_without_reading() {
    let (mut e, _) = engine_with_business();
    store_open_order(&mut e);
    e.handle(
        6.,
        Event::Command(Command::CancelSymbolOrders {
            command: 42,
            symbol: "BTCUSDT".into(),
        }),
    );
    let actions = prepared(&mut e, 6.);
    let (sent, effects) = answer_cancel_all(&mut e, 6., actions, |_| None);
    assert!(
        !sent.iter().any(|(path, _)| path.contains("pending")),
        "{sent:?}"
    );
    let cancels: Vec<_> = sent
        .iter()
        .filter(|(path, _)| path.starts_with("/trade/cancel"))
        .collect();
    assert_eq!(cancels.len(), 1, "{sent:?}");
    let rows = cancel_rows(&cancels[0].1);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].ord_id, "123");
    assert!(
        effects
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 42, .. })))
    );
}

/// The command's only request so far is the read of the symbol's pending orders.
fn reads_before_cancelling(actions: &[Action]) -> bool {
    let requests: Vec<_> = actions
        .iter()
        .filter_map(|a| match a {
            Action::Http(http) => Some(http.url.as_str()),
            _ => None,
        })
        .filter(|url| url.contains("/trade/"))
        .collect();
    !actions.iter().any(|a| {
        matches!(
            a,
            Action::Notice(Notice::CommandFailed { .. } | Notice::CommandDone { .. })
        )
    }) && requests.len() == 1
        && requests[0].contains("/trade/orders-pending?instId=BTC-USDT-SWAP")
}
