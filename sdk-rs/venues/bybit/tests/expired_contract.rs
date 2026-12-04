//! A topic Bybit no longer knows (an expired dated contract still in the
//! catalogue) is retired on its refusal: reported once as a warning and never
//! replayed on reconnect (TEALSTREET-NEXT-EW1).
mod support;

use safe_cex_engine::log::code;
use safe_cex_engine::{Event, Level, Notice};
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
