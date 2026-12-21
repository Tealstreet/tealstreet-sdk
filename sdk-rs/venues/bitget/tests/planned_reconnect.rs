//! Bitget's planned-maintenance notice is a reconnect instruction, not an error.
mod support;
use safe_cex_engine::log::{Level, code};
use safe_cex_engine::{Event, SocketId, TimerId};

use support::Harness;

const UPGRADE: &str = r#"{"event":"error","code":30016,"msg":"Service upgrade in progress. Connection reset imminent. Please reconnect."}"#;
const UPGRADE_NO_CODE: &str = r#"{"event":"error","msg":"Service upgrade in progress. Connection reset imminent. Please reconnect."}"#;

fn advance(h: &mut Harness, until: f64) {
    while let Some((timer, at)) = h
        .timers
        .iter()
        .copied()
        .filter(|(_, at)| *at <= until)
        .min_by(|a, b| a.1.total_cmp(&b.1))
    {
        h.timers.retain(|(t, _)| *t != timer);
        h.now = h.now.max(at);
        h.event(Event::TimerFired { timer });
    }
    h.now = until;
}

fn feed(h: &Harness, name: &str) -> SocketId {
    h.socket_contexts
        .iter()
        .rev()
        .find(|(_, _, context)| context.as_ref().is_some_and(|c| c.feed == name))
        .unwrap()
        .0
}

fn retry_delay(h: &Harness, before: &[(TimerId, f64)]) -> f64 {
    let fresh: Vec<_> = h
        .timers
        .iter()
        .filter(|timer| !before.contains(timer))
        .map(|(_, at)| at - h.now)
        .collect();
    assert_eq!(fresh.len(), 1, "one retry timer: {fresh:?}");
    fresh[0]
}

fn assert_calm(h: &Harness) {
    let errors: Vec<_> = h
        .events
        .iter()
        .filter(|e| e.level == Level::Error)
        .map(|e| (e.code, e.message.clone()))
        .collect();
    assert!(errors.is_empty(), "no error is reported: {errors:?}");
    assert!(
        h.events
            .iter()
            .any(|e| e.code == code::WS_DISCONNECTED && e.level == Level::Info),
        "a reconnecting notice: {:?}",
        h.events
    );
}

#[test]
fn public_upgrade_notice_reconnects_with_backoff_without_an_error() {
    for frame in [UPGRADE, UPGRADE_NO_CODE] {
        let mut h = Harness::public();
        let old = feed(&h, "primary");
        h.events.clear();
        let before = h.timers.clone();
        h.event(Event::WsMessage {
            socket: old,
            text: frame,
        });
        assert_calm(&h);
        assert!(h.closed.contains(&old), "the notified socket is retired");
        let delay = retry_delay(&h, &before);
        assert!((750.0..=1_000.0).contains(&delay), "first backoff: {delay}");
        let until = h.now + delay;
        advance(&mut h, until);
        let socket = feed(&h, "primary");
        assert_ne!(socket, old, "a fresh primary socket is dialled");
        h.sent.clear();
        h.event(Event::WsOpened { socket });
        assert!(
            h.sent
                .iter()
                .any(|(s, t)| *s == socket && t.contains(r#""channel":"ticker""#)),
            "the new socket resubscribes"
        );
    }
}

#[test]
fn public_reconnect_that_never_opens_is_reported() {
    let mut h = Harness::public();
    let old = feed(&h, "primary");
    h.events.clear();
    h.event(Event::WsMessage {
        socket: old,
        text: UPGRADE,
    });
    assert_calm(&h);
    let until = h.now + 25_000.0;
    advance(&mut h, until);
    assert!(
        h.events
            .iter()
            .any(|e| e.level == Level::Error && e.code == code::PUBLIC_FEED_UNAVAILABLE),
        "a failed reconnect still reaches the error path: {:?}",
        h.events
    );
}

fn private_socket(h: &Harness) -> SocketId {
    h.sockets
        .iter()
        .rev()
        .find(|(_, u)| u.ends_with("/private"))
        .unwrap()
        .0
}

#[test]
fn private_upgrade_notice_reconnects_without_an_error() {
    let mut h = Harness::classic();
    let old = private_socket(&h);
    h.events.clear();
    let before = h.timers.clone();
    h.private_message(UPGRADE);
    assert_calm(&h);
    assert!(h.closed.contains(&old));
    let delay = retry_delay(&h, &before);
    let until = h.now + delay;
    advance(&mut h, until);
    assert_ne!(private_socket(&h), old, "a fresh private socket is dialled");
}

#[test]
fn private_upgrade_notice_before_login_is_not_a_login_rejection() {
    let mut h = Harness::private_started();
    h.respond(
        "/account/settings",
        200,
        r#"{"code":"40084","msg":"Classic Account mode","data":null}"#,
    );
    h.respond("/all-position", 200, support::POSITION);
    h.respond("/account/accounts", 200, support::ACCOUNT);
    h.orders(support::OPEN_ORDER);
    let old = private_socket(&h);
    h.event(Event::WsOpened { socket: old });
    h.events.clear();
    h.private_message(UPGRADE);
    assert_calm(&h);
    assert!(
        !h.events.iter().any(|e| e.code == code::AUTH_REJECTED),
        "{:?}",
        h.events
    );
    assert!(h.closed.contains(&old));
}

/// TEAL-933: after a reconnect the stop orders are read too, and a failed list is asked for again
/// in about ten seconds, not at the next 60 s safety read.
fn relists_after(status: u16, wait: f64) {
    let mut h = Harness::classic();
    let stale = |h: &Harness| h.engine.store().loaded().orders_stale;
    let old = private_socket(&h);
    let before = h.timers.clone();
    h.event(Event::WsClosed {
        socket: old,
        code: 1006,
    });
    let until = h.now + retry_delay(&h, &before);
    advance(&mut h, until);
    let socket = private_socket(&h);
    assert_ne!(socket, old);
    h.event(Event::WsOpened { socket });
    h.private_message(r#"{"event":"login","code":0,"msg":"","connId":"extra-field"}"#);
    assert!(stale(&h));
    let until = h.now + 2_000.;
    advance(&mut h, until);
    h.respond("/orders-pending", status, "unavailable");
    assert!(stale(&h));
    let until = h.now + wait;
    while h.now < until {
        let next = until.min(h.now + 5_000.);
        advance(&mut h, next);
        h.private_message("pong");
    }
    h.orders(support::OPEN_ORDER);
    assert!(!stale(&h));
}

#[test]
fn orders_are_listed_whole_after_a_reconnect_and_a_failed_list_is_retried() {
    relists_after(503, 12_000.);
}

/// The retry waits out the 30 s rate-limit pause instead of losing its turn to it.
#[test]
fn a_rate_limited_order_list_after_a_reconnect_is_retried_after_the_pause() {
    relists_after(429, 34_000.);
}
