use super::Okx;
use super::freshness_test_support::*;
use safe_cex_engine::{Action, Command, Engine, Event, Notice, SocketId, VenueAction};

const LOGIN: &str = r#"{"event":"login","code":"0","msg":""}"#;
const UNREADABLE_STOP: &str = r#"{"instId":"BTC-USDT-SWAP","algoId":"42","ordType":"conditional","state":"live","side":"sell","sz":"1","slTriggerPx":"bad","slOrdPx":"-1"}"#;

fn subscription_ack(e: &mut Engine<Okx>, socket: SocketId, at: f64, channel: &str) -> Vec<Action> {
    let text =
        format!(r#"{{"event":"subscribe","arg":{{"channel":"{channel}","instType":"SWAP"}}}}"#);
    e.handle(
        at,
        Event::WsMessage {
            socket,
            text: &text,
        },
    );
    prepared(e, at)
}

fn census(e: &mut Engine<Okx>, now: f64, actions: Vec<Action>, stop: &str) -> Vec<Action> {
    let mut pending = std::collections::VecDeque::from(actions);
    let mut effects = Vec::new();
    while let Some(action) = pending.pop_front() {
        if let Action::Http(http) = &action {
            let row = if http.url.contains("ordType=conditional") {
                stop
            } else {
                ""
            };
            reply(e, &action, &envelope(row), now);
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

fn engine_with_business() -> (Engine<Okx>, SocketId) {
    let mut e = engine(trading_options());
    e.start(0.);
    let markets = take_http(&mut prepared(&mut e, 0.));
    reply(&mut e, &markets, &envelope(MARKET), 1.);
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
    census(&mut e, 3., actions, "");
    e.handle(4., Event::WsOpened { socket: business });
    prepared(&mut e, 4.);
    e.handle(
        4.,
        Event::WsMessage {
            socket: business,
            text: LOGIN,
        },
    );
    let actions = prepared(&mut e, 4.);
    census(&mut e, 4., actions, "");
    assert!(e.store().loaded().orders);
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
    assert!(e.store().loaded().orders_stale);
    let (retry, due) = effects
        .iter()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms == at + 2_000. => Some((*timer, *at_ms)),
            _ => None,
        })
        .expect("covering retry");
    e.handle(due, Event::TimerFired { timer: retry });
    let actions = prepared(&mut e, due);
    census(&mut e, due, actions, "");
    assert!(!e.store().loaded().orders_stale);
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
    assert!(prepared(&mut e, 6.).iter().any(|action| matches!(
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
