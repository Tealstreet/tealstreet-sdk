//! A topic Bybit no longer knows (an expired dated contract still in the
//! catalogue) is retired on its refusal: reported once as a warning and not
//! replayed on reconnect while the catalogue keeps the market
//! (TEALSTREET-NEXT-EW1).
mod support;

use safe_cex_engine::log::code;
use safe_cex_engine::model::Interval;
use safe_cex_engine::{Command, Event, Level, Notice, VenueAction};
use support::{Harness, INSTRUMENTS, Options, PRELAUNCH, TICKERS};

const PUBLIC: &str = "/v5/public/linear";
const DATED: &str = "BTCUSDT-27NOV26";

fn refusal(op: &str, topic: &str) -> String {
    format!(
        r#"{{"success":false,"ret_msg":"error:handler not found, topic:{topic}","conn_id":"d266o6hqo29sqmnq4vk0-1yus1","req_id":"","op":"{op}"}}"#
    )
}

/// A public-data account whose catalogue still lists the delivered contract.
fn subscribed() -> Harness {
    let mut h = Harness::started(Options {
        public_data_only: true,
        ..Options::default()
    });
    let dated =
        |body: &str| body.replace(r#""symbol":"ETHUSDT","#, &format!(r#""symbol":"{DATED}","#));
    h.respond("status=PreLaunch", 200, PRELAUNCH);
    h.respond("/v5/market/instruments-info", 200, &dated(INSTRUMENTS));
    h.respond("/v5/market/tickers", 200, &dated(TICKERS));
    let socket = h.socket(PUBLIC).expect("public socket");
    h.event(Event::WsOpened { socket });
    h.flush_subscriptions();
    assert!(subscribes(&h.sent_on(PUBLIC), &format!("tickers.{DATED}")));
    h
}

fn subscribes(sent: &[String], topic: &str) -> bool {
    let quoted = format!(r#""{topic}""#);
    sent.iter()
        .any(|frame| frame.starts_with(r#"{"op":"subscribe""#) && frame.contains(&quoted))
}

fn rejections(h: &Harness, from: usize) -> Vec<(Level, String)> {
    h.notices[from..]
        .iter()
        .filter_map(|notice| match notice {
            Notice::Event(event) if event.code == code::SUBSCRIPTION_REJECTED => {
                Some((event.level, event.message.clone()))
            }
            _ => None,
        })
        .collect()
}

/// Drop the public socket and return what its replacement subscribes.
fn reconnect(h: &mut Harness) -> Vec<String> {
    let socket = h.socket(PUBLIC).unwrap();
    h.event(Event::WsClosed { socket, code: 1006 });
    h.advance(60_000.0);
    let socket = h.socket(PUBLIC).unwrap();
    h.event(Event::WsOpened { socket });
    h.flush_subscriptions();
    h.sent_on(PUBLIC)
}

#[test]
fn an_unknown_ticker_topic_is_reported_once_and_never_replayed() {
    let mut h = subscribed();
    let ticker = format!("tickers.{DATED}");
    let notices = h.notices.len();
    let sent = h.sent_on(PUBLIC).len();
    h.message(PUBLIC, &refusal("subscribe", &ticker));
    h.flush_subscriptions();
    assert_eq!(
        rejections(&h, notices),
        [(
            Level::Warn,
            format!("[WS]subscribe:error:handler not found, topic:{ticker}")
        )]
    );
    let released = h.sent_on(PUBLIC)[sent..].to_vec();
    assert!(
        released
            .iter()
            .any(|frame| frame.starts_with(r#"{"op":"unsubscribe""#) && frame.contains(&ticker)),
        "{released:?}"
    );

    // The unsubscribe's own refusal and a late duplicate stay quiet.
    let notices = h.notices.len();
    h.message(PUBLIC, &refusal("unsubscribe", &ticker));
    h.message(PUBLIC, &refusal("subscribe", &ticker));
    assert!(rejections(&h, notices).is_empty());

    let replay = reconnect(&mut h);
    assert!(!subscribes(&replay, &ticker), "{replay:?}");
    assert!(subscribes(&replay, "tickers.BTCUSDT"), "{replay:?}");
    assert!(rejections(&h, notices).is_empty());
}

#[test]
fn a_refusal_naming_no_desired_topic_is_still_an_error() {
    for message in [
        refusal("subscribe", "tickers.SOLUSDT"),
        r#"{"success":false,"ret_msg":"error:handler not found","op":"subscribe"}"#.to_owned(),
        r#"{"success":false,"ret_msg":"Params Error","op":"subscribe"}"#.to_owned(),
    ] {
        let mut h = subscribed();
        let notices = h.notices.len();
        h.message(PUBLIC, &message);
        let reported = rejections(&h, notices);
        assert_eq!(reported.len(), 1, "{message}: {reported:?}");
        assert_eq!(reported[0].0, Level::Error, "{message}");
        assert!(subscribes(&reconnect(&mut h), &format!("tickers.{DATED}")));
    }
}

/// The catalogue rows with the dated contract listed or dropped.
fn catalogue(listed: bool) -> String {
    let mut body: serde_json::Value = serde_json::from_str(INSTRUMENTS).unwrap();
    let list = body["result"]["list"].as_array_mut().unwrap();
    if listed {
        list[1]["symbol"] = DATED.into();
    } else {
        list.truncate(1);
    }
    body.to_string()
}

/// Complete a market refresh and return what it sent on the public socket.
fn refresh(h: &mut Harness, command: u32, listed: bool) -> Vec<String> {
    let sent = h.sent_on(PUBLIC).len();
    h.command(Command::Venue {
        command,
        action: VenueAction::RefreshMarkets,
    });
    h.respond("status=PreLaunch", 200, PRELAUNCH);
    h.respond("/v5/market/instruments-info", 200, &catalogue(listed));
    assert!(h.result(command).unwrap().is_ok());
    h.flush_subscriptions();
    h.sent_on(PUBLIC)[sent..].to_vec()
}

#[test]
fn a_relisted_contract_subscribes_again_after_its_refusal() {
    let ticker = format!("tickers.{DATED}");
    // The control never sees a refusal; both must recover identically.
    for refused in [false, true] {
        let mut h = subscribed();
        if refused {
            h.message(PUBLIC, &refusal("subscribe", &ticker));
            h.flush_subscriptions();
            assert!(!subscribes(&reconnect(&mut h), &ticker));
        }
        let removal = refresh(&mut h, 40, false);
        assert!(h.engine.store().market(DATED).is_none());
        assert!(!subscribes(&removal, &ticker), "{refused}: {removal:?}");
        let relisting = refresh(&mut h, 41, true);
        assert!(subscribes(&relisting, &ticker), "{refused}: {relisting:?}");
        let replay = reconnect(&mut h);
        assert!(subscribes(&replay, &ticker), "{refused}: {replay:?}");
    }
}

#[test]
fn a_refresh_still_listing_a_refused_contract_keeps_it_retired() {
    let mut h = subscribed();
    let ticker = format!("tickers.{DATED}");
    h.message(PUBLIC, &refusal("subscribe", &ticker));
    h.flush_subscriptions();
    let notices = h.notices.len();
    let refreshed = refresh(&mut h, 40, true);
    assert!(h.engine.store().market(DATED).is_some());
    assert!(!subscribes(&refreshed, &ticker), "{refreshed:?}");
    let replay = reconnect(&mut h);
    assert!(!subscribes(&replay, &ticker), "{replay:?}");
    assert!(subscribes(&replay, "tickers.BTCUSDT"), "{replay:?}");
    assert!(rejections(&h, notices).is_empty());
}

/// Codex #4089: views left open on a dropped contract never ask for it again,
/// across several refreshes, so Bybit never refuses it once per refresh.
#[test]
fn a_dropped_contracts_open_views_wait_unsubscribed_until_it_is_relisted() {
    let book = format!("orderbook.1000.{DATED}");
    let kline = format!("kline.60.{DATED}");
    // The control's views were never refused; both must wait and recover alike.
    for refused in [false, true] {
        let mut h = subscribed();
        h.command(Command::SubscribeOrderBook {
            symbol: DATED.into(),
        });
        h.command(Command::SubscribeCandles {
            symbol: DATED.into(),
            interval: Interval::H1,
        });
        h.flush_subscriptions();
        let opened = h.sent_on(PUBLIC);
        assert!(subscribes(&opened, &book) && subscribes(&opened, &kline));
        if refused {
            h.message(PUBLIC, &refusal("subscribe", &book));
            h.message(PUBLIC, &refusal("subscribe", &kline));
            h.flush_subscriptions();
        }
        let notices = h.notices.len();
        for command in 40..43 {
            let sent = refresh(&mut h, command, false);
            for topic in [&book, &kline] {
                assert!(!subscribes(&sent, topic), "{refused} {command}: {sent:?}");
            }
        }
        let replay = reconnect(&mut h);
        assert!(!subscribes(&replay, &book) && !subscribes(&replay, &kline));
        assert!(rejections(&h, notices).is_empty(), "{refused}");

        let relisting = refresh(&mut h, 43, true);
        for topic in [&book, &kline] {
            assert!(subscribes(&relisting, topic), "{refused}: {relisting:?}");
        }
        let replay = reconnect(&mut h);
        assert!(subscribes(&replay, &book) && subscribes(&replay, &kline));
    }
}
