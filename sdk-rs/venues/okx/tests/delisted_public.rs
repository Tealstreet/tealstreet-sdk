#![allow(dead_code)]
mod support;
use safe_cex_engine::log::code;
use safe_cex_engine::model::{Order, OrderSide, OrderStatus, OrderType};
use safe_cex_engine::{Action, Engine, Event, Level, Notice, SocketId, TimerId};
use safe_cex_venue_okx::Okx;
use support::*;

const RVN: &str = "RVN-USDT-SWAP";

/// OKX's own 60018 frame, as TEALSTREET-NEXT-E76 recorded it: no `arg`, and
/// the topic inside a message that does not end at "doesn't exist".
fn native_refusal(channel: &str) -> String {
    format!(
        r#"{{"event":"error","code":"60018","msg":"Subscribe failed, wrong URL or channel:{channel},instId:{RVN} doesn't exist. Please use the correct URL, channel and parameters referring to API document.","connId":"a4d3ae55"}}"#
    )
}

fn rejections(out: &[Action]) -> Vec<(Level, String)> {
    out.iter()
        .filter_map(|a| match a {
            Action::Notice(Notice::Event(event)) if event.code == code::SUBSCRIPTION_REJECTED => {
                Some((event.level, event.message.clone()))
            }
            _ => None,
        })
        .collect()
}

fn markets_refresh(out: &[Action]) -> bool {
    out.iter()
        .any(|a| is_get(a, "/api/v5/public/instruments?instType=SWAP"))
}

fn subscribed() -> (Engine<Okx>, SocketId, SocketId) {
    let mut e = engine(FixtureOptions::default());
    e.start(0.0);
    let request = take_http(&mut prepared(&mut e, 0.0));
    let markets = format!("{MARKET},{}", MARKET.replace("BTC", "RVN"));
    reply(&mut e, &request, &envelope(&markets), 1.0);
    let request = take_http(&mut prepared(&mut e, 1.0));
    let tickers = format!("{TICKER},{}", TICKER.replace("BTC", "RVN"));
    reply(&mut e, &request, &envelope(&tickers), 2.0);
    let sockets = prepared(&mut e, 2.0);
    let socket = |suffix: &str| {
        sockets
            .iter()
            .find_map(|a| match a {
                Action::WsConnect { socket, url, .. } if url.ends_with(suffix) => Some(*socket),
                _ => None,
            })
            .unwrap()
    };
    let public = socket("/public");
    let business = socket("/business");
    e.handle(3.0, Event::WsOpened { socket: public });
    e.handle(3.0, Event::WsOpened { socket: business });
    let out = prepared(&mut e, 3.0);
    assert!(has_topic(&out, "subscribe", "funding-rate", RVN));
    (e, public, business)
}

fn has_topic(out: &[Action], op: &str, channel: &str, id: &str) -> bool {
    out.iter().any(|a| match a {
        Action::WsSend { text, .. } => {
            let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
                return false;
            };
            value["op"] == op
                && value["args"].as_array().is_some_and(|args| {
                    args.iter()
                        .any(|arg| arg["channel"] == channel && arg["instId"] == id)
                })
        }
        _ => false,
    })
}

fn reconnect(e: &mut Engine<Okx>, socket: SocketId) -> Vec<Action> {
    reconnect_at(e, socket, 10.0).1
}

/// The replacement public socket and what it subscribes.
fn reconnect_at(e: &mut Engine<Okx>, socket: SocketId, now: f64) -> (SocketId, Vec<Action>) {
    e.handle(now, Event::WsClosed { socket, code: 1006 });
    let out = prepared(e, now);
    let out = release_paced(e, now, out);
    let socket = out
        .iter()
        .find_map(|a| match a {
            Action::WsConnect { socket, url, .. } if url.ends_with("/public") => Some(*socket),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no replacement public socket at {now}: {out:?}"));
    e.handle(now + 5_990.0, Event::WsOpened { socket });
    (socket, prepared(e, now + 5_990.0))
}

fn missing_topic_refreshes_and_stays_retired(error: &str) {
    let (mut e, public, _) = subscribed();
    ws(&mut e, public, error);
    let mut out = prepared(&mut e, 4.0);
    assert!(
        markets_refresh(&out),
        "exact missing public topic must refresh instruments: {out:?}"
    );
    assert!(has_topic(&out, "unsubscribe", "funding-rate", RVN));
    let reported = rejections(&out);
    assert_eq!(reported.len(), 1, "{reported:?}");
    assert_eq!(reported[0].0, Level::Warn, "{reported:?}");
    let request = take_http(&mut out);
    // OKX still lists the instrument: only the refused stream is retired.
    let markets = format!("{MARKET},{}", MARKET.replace("BTC", "RVN"));
    reply(&mut e, &request, &envelope(&markets), 5.0);
    prepared(&mut e, 5.0);
    assert!(e.store().market_by_id(RVN).is_some());
    e.handle(
        6.0,
        Event::WsMessage {
            socket: public,
            text: error,
        },
    );
    let repeat = prepared(&mut e, 6.0);
    assert!(repeat.iter().all(|a| !matches!(a, Action::Http(_))));
    assert!(rejections(&repeat).is_empty(), "reported once: {repeat:?}");
    let replay = reconnect(&mut e, public);
    assert!(!has_topic(&replay, "subscribe", "funding-rate", RVN));
    assert!(has_topic(
        &replay,
        "subscribe",
        "funding-rate",
        "BTC-USDT-SWAP"
    ));
    assert!(has_topic(&replay, "subscribe", "tickers", RVN));
}

#[test]
fn missing_public_topic_with_arg_refreshes_and_is_not_replayed() {
    missing_topic_refreshes_and_stays_retired(
        r#"{"event":"error","code":"60018","msg":"Wrong URL or channel doesn't exist. Please check the URL and channel","arg":{"channel":"funding-rate","instId":"RVN-USDT-SWAP"}}"#,
    );
}

#[test]
fn missing_public_topic_from_exact_native_message_is_not_replayed() {
    missing_topic_refreshes_and_stays_retired(
        r#"{"event":"error","code":"60018","msg":"funding-rate subscribe for RVN-USDT-SWAP doesn't exist"}"#,
    );
}

#[test]
fn native_missing_topic_message_retires_each_named_channel() {
    for channel in ["funding-rate", "open-interest"] {
        let (mut e, public, _) = subscribed();
        ws(&mut e, public, &native_refusal(channel));
        let out = prepared(&mut e, 4.0);
        assert!(markets_refresh(&out), "{channel}: {out:?}");
        assert!(has_topic(&out, "unsubscribe", channel, RVN), "{channel}");
        assert_eq!(
            rejections(&out),
            [(
                Level::Warn,
                format!(
                    "OKX 60018: Subscribe failed, wrong URL or channel:{channel},instId:{RVN} doesn't exist. Please use the correct URL, channel and parameters referring to API document."
                )
            )]
        );
        let replay = reconnect(&mut e, public);
        assert!(!has_topic(&replay, "subscribe", channel, RVN), "{channel}");
        assert!(has_topic(&replay, "subscribe", channel, "BTC-USDT-SWAP"));
    }
}

#[test]
fn a_burst_of_refusals_for_one_instrument_refreshes_the_catalogue_once() {
    let (mut e, public, _) = subscribed();
    ws(&mut e, public, &native_refusal("funding-rate"));
    ws(&mut e, public, &native_refusal("open-interest"));
    let out = prepared(&mut e, 4.0);
    let reads = out
        .iter()
        .filter(|a| is_get(a, "/api/v5/public/instruments?instType=SWAP"))
        .count();
    assert_eq!(reads, 1, "{out:?}");
    // One warning per instrument, not per channel (TEALSTREET-NEXT-E76).
    assert_eq!(rejections(&out).len(), 1, "{out:?}");
}

/// TEALSTREET-NEXT-E76: OKX delisted the instrument, the first refusal's refresh
/// dropped it, and the refusals of its other channels arrive after that.
#[test]
fn refusals_arriving_after_the_refresh_dropped_the_instrument_are_not_reported() {
    let (mut e, public, _) = subscribed();
    ws(&mut e, public, &native_refusal("tickers"));
    let mut out = prepared(&mut e, 4.0);
    assert_eq!(rejections(&out).len(), 1, "{out:?}");
    let request = take_http(&mut out);
    reply(&mut e, &request, &envelope(MARKET), 5.0);
    let settled = prepared(&mut e, 5.0);
    release_paced(&mut e, 5.0, settled);
    assert!(e.store().market_by_id(RVN).is_none());
    for channel in ["funding-rate", "mark-price", "open-interest"] {
        ws(&mut e, public, &native_refusal(channel));
        let out = prepared(&mut e, 6.0);
        assert!(rejections(&out).is_empty(), "{channel}: {out:?}");
        assert!(
            out.iter().all(|a| !matches!(a, Action::Http(_))),
            "{channel}: {out:?}"
        );
    }
    ws(
        &mut e,
        public,
        &native_refusal("index-tickers").replace(RVN, "RVN-USDT"),
    );
    assert!(rejections(&prepared(&mut e, 6.0)).is_empty());
}

/// A departed instrument OKX lists again streams again, and a refusal of one
/// of its streamed topics retires and warns like any other.
#[test]
fn a_relisted_instruments_refusal_is_reported_again() {
    let (mut e, public, _) = subscribed();
    refuse_and_refresh(&mut e, public, "tickers", RVN, MARKET, 4.0);
    assert!(e.store().market_by_id(RVN).is_none());
    let (public, _) = reconnect_at(&mut e, public, 60_000.0);
    let markets = format!("{MARKET},{}", MARKET.replace("BTC", "RVN"));
    let out = refuse_and_refresh(
        &mut e,
        public,
        "funding-rate",
        "BTC-USDT-SWAP",
        &markets,
        70_000.0,
    );
    assert!(e.store().market_by_id(RVN).is_some());
    assert!(has_topic(&out, "subscribe", "tickers", RVN), "{out:?}");
    assert!(
        has_topic(&out, "subscribe", "index-tickers", "RVN-USDT"),
        "{out:?}"
    );
    for (channel, id) in [("tickers", RVN), ("index-tickers", "RVN-USDT")] {
        let text = native_refusal(channel).replace(RVN, id);
        e.handle(
            70_002.0,
            Event::WsMessage {
                socket: public,
                text: &text,
            },
        );
        let out = prepared(&mut e, 70_002.0);
        let reported = rejections(&out);
        assert_eq!(reported.len(), 1, "{channel}: {out:?}");
        assert_eq!(reported[0].0, Level::Warn, "{channel}");
    }
    // Not streamed, and no longer departed: OKX refusing it is still unexplained.
    let text = native_refusal("books");
    e.handle(
        70_003.0,
        Event::WsMessage {
            socket: public,
            text: &text,
        },
    );
    let reported = rejections(&prepared(&mut e, 70_003.0));
    assert_eq!(reported.len(), 1, "{reported:?}");
    assert_eq!(reported[0].0, Level::Error, "{reported:?}");
    let (_, replay) = reconnect_at(&mut e, public, 80_000.0);
    assert!(
        !has_topic(&replay, "subscribe", "tickers", RVN),
        "{replay:?}"
    );
    assert!(!has_topic(
        &replay,
        "subscribe",
        "index-tickers",
        "RVN-USDT"
    ));
    assert!(has_topic(&replay, "subscribe", "mark-price", RVN));
}

#[test]
fn a_refusal_of_an_instrument_never_in_the_catalogue_stays_an_error() {
    let (mut e, public, _) = subscribed();
    ws(
        &mut e,
        public,
        &native_refusal("tickers").replace(RVN, "ZZZ-USDT-SWAP"),
    );
    let reported = rejections(&prepared(&mut e, 4.0));
    assert_eq!(reported.len(), 1, "{reported:?}");
    assert_eq!(reported[0].0, Level::Error, "{reported:?}");
}

#[test]
fn a_delisted_instrument_leaves_the_catalogue_on_the_refresh() {
    let (mut e, public, _) = subscribed();
    ws(&mut e, public, &native_refusal("open-interest"));
    let mut out = prepared(&mut e, 4.0);
    let request = take_http(&mut out);
    reply(&mut e, &request, &envelope(MARKET), 5.0);
    let settled = prepared(&mut e, 5.0);
    let out = release_paced(&mut e, 5.0, settled);
    assert!(e.store().market_by_id(RVN).is_none());
    assert!(e.store().market_by_id("BTC-USDT-SWAP").is_some());
    assert!(has_topic(&out, "unsubscribe", "tickers", RVN), "{out:?}");
    let replay = reconnect(&mut e, public);
    for channel in ["tickers", "mark-price", "open-interest", "funding-rate"] {
        assert!(!has_topic(&replay, "subscribe", channel, RVN), "{channel}");
    }
    assert!(has_topic(&replay, "subscribe", "tickers", "BTC-USDT-SWAP"));
}

#[test]
fn an_unlisted_instrument_the_account_holds_stays_in_the_catalogue() {
    let (mut e, public, _) = subscribed();
    hold_rvn(&mut e);
    ws(&mut e, public, &native_refusal("open-interest"));
    let mut out = prepared(&mut e, 4.0);
    let request = take_http(&mut out);
    reply(&mut e, &request, &envelope(MARKET), 5.0);
    prepared(&mut e, 5.0);
    assert!(e.store().market_by_id(RVN).is_some());
    // Kept for the order: only its refused channel stays retired.
    let replay = reconnect(&mut e, public);
    assert!(!has_topic(&replay, "subscribe", "open-interest", RVN));
    for channel in ["tickers", "mark-price", "funding-rate"] {
        assert!(has_topic(&replay, "subscribe", channel, RVN), "{channel}");
    }
}

/// An open order on RVN keeps its market row through a delisting.
fn hold_rvn(e: &mut Engine<Okx>) {
    let symbol = e.store().market_by_id(RVN).unwrap().symbol.clone();
    e.store_mut().set_orders(vec![Order {
        id: "1".into(),
        parent_id: None,
        status: OrderStatus::Open,
        symbol,
        kind: OrderType::Limit,
        side: OrderSide::Buy,
        price: 1.,
        amount: 1.,
        filled: 0.,
        remaining: 1.,
        reduce_only: false,
        close: None,
        client_order_id: None,
        time_in_force: None,
        last_update: 0.,
        trigger_type: None,
        take_profit: None,
        stop_loss: None,
        extra: None,
    }]);
}

#[test]
fn unrelated_or_unbound_errors_preserve_desired_topics_without_refresh() {
    for error in [
        r#"{"event":"error","code":"60012","msg":"funding-rate subscribe for RVN-USDT-SWAP doesn't exist","arg":{"channel":"funding-rate","instId":"RVN-USDT-SWAP"}}"#,
        r#"{"event":"error","code":"60018","msg":"channel doesn't exist"}"#,
        r#"{"event":"error","code":"60018","msg":"channel doesn't exist","arg":{"channel":"funding-rate","instId":"UNKNOWN-USDT-SWAP"}}"#,
        r#"{"event":"error","code":"60018","msg":"prefix funding-rate subscribe for RVN-USDT-SWAP doesn't exist suffix"}"#,
        r#"{"event":"error","code":"60018","msg":"Wrong URL or channel:funding-rate,instId:UNKNOWN-USDT-SWAP doesn't exist."}"#,
        r#"{"event":"error","code":"60018","msg":"Wrong URL or channel:funding rate,instId:RVN-USDT-SWAP doesn't exist."}"#,
    ] {
        let (mut e, public, _) = subscribed();
        ws(&mut e, public, error);
        let out = prepared(&mut e, 4.0);
        assert!(out.iter().all(|a| !matches!(a, Action::Http(_))), "{error}");
        assert!(
            rejections(&out)
                .iter()
                .all(|(level, _)| *level == Level::Error),
            "{error}"
        );
        assert!(!has_topic(&out, "unsubscribe", "funding-rate", RVN));
        assert!(has_topic(
            &reconnect(&mut e, public),
            "subscribe",
            "funding-rate",
            RVN
        ));
    }
}

#[test]
fn business_error_cannot_retire_a_public_topic() {
    let (mut e, public, business) = subscribed();
    ws(
        &mut e,
        business,
        r#"{"event":"error","code":"60018","msg":"funding-rate subscribe for RVN-USDT-SWAP doesn't exist","arg":{"channel":"funding-rate","instId":"RVN-USDT-SWAP"}}"#,
    );
    assert!(
        prepared(&mut e, 4.0)
            .iter()
            .all(|a| !matches!(a, Action::Http(_)))
    );
    assert!(has_topic(
        &reconnect(&mut e, public),
        "subscribe",
        "funding-rate",
        RVN
    ));
}

/// Refuse `channel` for `inst_id`, then answer the refresh it asks for with `markets`.
fn refuse_and_refresh(
    e: &mut Engine<Okx>,
    public: SocketId,
    channel: &str,
    inst_id: &str,
    markets: &str,
    now: f64,
) -> Vec<Action> {
    let text = native_refusal(channel).replace(RVN, inst_id);
    e.handle(
        now,
        Event::WsMessage {
            socket: public,
            text: &text,
        },
    );
    let mut out = prepared(e, now);
    assert!(markets_refresh(&out), "{channel} {inst_id}: {out:?}");
    let request = take_http(&mut out);
    reply(e, &request, &envelope(markets), now + 1.0);
    let settled = prepared(e, now + 1.0);
    release_paced(e, now + 1.0, settled)
}

#[test]
fn a_relisted_instrument_subscribes_its_retired_channels_again() {
    let listed = format!("{MARKET},{}", MARKET.replace("BTC", "RVN"));
    // The control's first refresh comes from an unrelated refusal; both must recover.
    for refused in [false, true] {
        let (mut e, public, _) = subscribed();
        let first = if refused { RVN } else { "BTC-USDT-SWAP" };
        let removal = refuse_and_refresh(&mut e, public, "open-interest", first, MARKET, 4.0);
        assert!(e.store().market_by_id(RVN).is_none(), "{refused}");
        assert!(!has_topic(&removal, "subscribe", "open-interest", RVN));
        let (public, replay) = reconnect_at(&mut e, public, 60_000.0);
        assert!(!has_topic(&replay, "subscribe", "open-interest", RVN));
        // A later delisting elsewhere refreshes the catalogue, which lists RVN again.
        let relisting = refuse_and_refresh(
            &mut e,
            public,
            "funding-rate",
            "BTC-USDT-SWAP",
            &listed,
            70_000.0,
        );
        assert!(e.store().market_by_id(RVN).is_some(), "{refused}");
        assert!(
            has_topic(&relisting, "subscribe", "open-interest", RVN),
            "{refused}: {relisting:?}"
        );
        let (_, replay) = reconnect_at(&mut e, public, 80_000.0);
        assert!(
            has_topic(&replay, "subscribe", "open-interest", RVN),
            "{refused}: {replay:?}"
        );
        // BTC stays listed, so its refused channel stays retired.
        assert!(!has_topic(
            &replay,
            "subscribe",
            "funding-rate",
            "BTC-USDT-SWAP"
        ));
    }
}

/// Claude #4089: a refusal inside the one-minute window is not dropped; it
/// reads the catalogue once the window ends.
#[test]
fn a_refusal_inside_the_refresh_window_refreshes_when_it_ends() {
    let listed = format!("{MARKET},{}", MARKET.replace("BTC", "RVN"));
    let (mut e, public, _) = subscribed();
    refuse_and_refresh(&mut e, public, "open-interest", RVN, &listed, 4.0);
    let (public, _) = reconnect_at(&mut e, public, 10_000.0);
    let text = native_refusal("funding-rate").replace(RVN, "BTC-USDT-SWAP");
    e.handle(
        20_000.0,
        Event::WsMessage {
            socket: public,
            text: &text,
        },
    );
    let out = prepared(&mut e, 20_000.0);
    assert!(!markets_refresh(&out), "{out:?}");
    let (timer, at) = out
        .iter()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms == 60_004.0 => Some((*timer, *at_ms)),
            _ => None,
        })
        .expect("a refresh at the window's end");
    e.handle(at, Event::TimerFired { timer });
    assert!(markets_refresh(&prepared(&mut e, at)));
}

/// Codex #4089: a catalogue omitting a held instrument is no refusal of its
/// streams; nothing OKX did not refuse is unsubscribed or left out of replay.
#[test]
fn a_held_instrument_a_catalogue_omits_keeps_its_unrefused_streams() {
    for omitted in [false, true] {
        let (mut e, public, _) = subscribed();
        hold_rvn(&mut e);
        e.handle(
            4.0,
            Event::Command(safe_cex_engine::Command::SubscribeOrderBook {
                symbol: e.store().market_by_id(RVN).unwrap().symbol.clone(),
            }),
        );
        let opened = prepared(&mut e, 4.0);
        let opened = release_paced(&mut e, 4.0, opened);
        assert!(has_topic(&opened, "subscribe", "books", RVN), "{opened:?}");
        // Only BTC is refused; the still-listed control keeps RVN in the catalogue.
        let listed = format!("{MARKET},{}", MARKET.replace("BTC", "RVN"));
        let markets = if omitted { MARKET } else { listed.as_str() };
        let out = refuse_and_refresh(
            &mut e,
            public,
            "open-interest",
            "BTC-USDT-SWAP",
            markets,
            4.0,
        );
        assert!(e.store().market_by_id(RVN).is_some(), "{omitted}");
        for channel in [
            "tickers",
            "mark-price",
            "open-interest",
            "funding-rate",
            "books",
        ] {
            assert!(
                !has_topic(&out, "unsubscribe", channel, RVN),
                "{omitted} {channel}"
            );
        }
        let replay = reconnect(&mut e, public);
        for channel in [
            "tickers",
            "mark-price",
            "open-interest",
            "funding-rate",
            "books",
        ] {
            assert!(
                has_topic(&replay, "subscribe", channel, RVN),
                "{omitted} {channel}"
            );
        }
    }
}

/// Codex #4089: a held instrument OKX stops listing keeps a refused topic
/// retired, never retried per refresh, until OKX lists it again.
#[test]
fn a_held_instrument_relisted_after_its_absence_streams_its_refused_topic() {
    let listed = format!("{MARKET},{}", MARKET.replace("BTC", "RVN"));
    // The control's refreshes come from unrelated refusals; RVN streams throughout.
    for refused in [false, true] {
        let (mut e, public, _) = subscribed();
        hold_rvn(&mut e);
        let first = if refused { RVN } else { "BTC-USDT-SWAP" };
        refuse_and_refresh(&mut e, public, "tickers", first, MARKET, 4.0);
        assert!(e.store().market_by_id(RVN).is_some(), "{refused}");
        let (public, replay) = reconnect_at(&mut e, public, 60_000.0);
        assert_eq!(has_topic(&replay, "subscribe", "tickers", RVN), !refused);

        // Another refresh still omitting RVN neither retries nor reports it.
        let again = refuse_and_refresh(
            &mut e,
            public,
            "mark-price",
            "BTC-USDT-SWAP",
            MARKET,
            70_000.0,
        );
        assert!(!has_topic(&again, "subscribe", "tickers", RVN), "{refused}");
        assert!(
            rejections(&again).iter().all(|(_, m)| !m.contains(RVN)),
            "{refused}: {again:?}"
        );

        e.store_mut().set_orders(Vec::new());
        let (public, _) = reconnect_at(&mut e, public, 130_000.0);
        let relisting = refuse_and_refresh(
            &mut e,
            public,
            "funding-rate",
            "BTC-USDT-SWAP",
            &listed,
            140_000.0,
        );
        if refused {
            assert!(
                has_topic(&relisting, "subscribe", "tickers", RVN),
                "{relisting:?}"
            );
        }
        let (_, replay) = reconnect_at(&mut e, public, 150_000.0);
        assert!(
            has_topic(&replay, "subscribe", "tickers", RVN),
            "{refused}: {replay:?}"
        );
        // BTC stayed listed, so its refused channels stay retired.
        for channel in ["funding-rate", "mark-price"] {
            assert!(!has_topic(&replay, "subscribe", channel, "BTC-USDT-SWAP"));
        }
    }
}

/// CodeRabbit #4089: a delisted instrument's last ticker leaves with its market.
#[test]
fn a_delisted_instruments_ticker_leaves_with_its_market() {
    let (mut e, public, _) = subscribed();
    let symbol = e.store().market_by_id(RVN).unwrap().symbol.clone();
    assert!(e.store().ticker(&symbol).is_some());
    let btc = e
        .store()
        .market_by_id("BTC-USDT-SWAP")
        .unwrap()
        .symbol
        .clone();
    let kept = e.store().ticker(&btc).cloned().unwrap();
    refuse_and_refresh(&mut e, public, "open-interest", RVN, MARKET, 4.0);
    assert!(e.store().market_by_id(RVN).is_none());
    assert!(
        e.store().ticker(&symbol).is_none(),
        "{:?}",
        e.store().tickers()
    );
    assert_eq!(e.store().ticker(&btc), Some(&kept));
}

/// CodeRabbit #4089: a catalogue chain a newer load superseded must not prune
/// with the newer chain's partial state. Its first page rejected RVN's row.
#[test]
fn a_superseded_catalogue_chain_never_prunes_what_it_rejected() {
    let mut e = engine(FixtureOptions {
        eea: true,
        ..FixtureOptions::default()
    });
    e.start(0.0);
    let listed = format!("{MARKET},{}", MARKET.replace("BTC", "RVN"));
    let request = take_http(&mut prepared(&mut e, 0.0));
    reply(&mut e, &request, &envelope(&listed), 1.0);
    let request = take_http(&mut prepared(&mut e, 1.0));
    reply(&mut e, &request, &envelope(""), 1.5);
    let tickers = format!("{TICKER},{}", TICKER.replace("BTC", "RVN"));
    let request = take_http(&mut prepared(&mut e, 1.5));
    reply(&mut e, &request, &envelope(&tickers), 2.0);
    let request = take_http(&mut prepared(&mut e, 2.0));
    reply(&mut e, &request, &envelope(""), 2.5);
    let sockets = prepared(&mut e, 2.5);
    let public = sockets
        .iter()
        .find_map(|a| match a {
            Action::WsConnect { socket, url, .. } if url.ends_with("/public") => Some(*socket),
            _ => None,
        })
        .unwrap();
    e.handle(3.0, Event::WsOpened { socket: public });
    prepared(&mut e, 3.0);
    assert!(e.store().market_by_id(RVN).is_some());

    // The first refusal reads the catalogue; one inside the window waits for its end.
    let refusal = native_refusal("funding-rate").replace(RVN, "BTC-USDT-SWAP");
    ws(&mut e, public, &refusal);
    let mut out = prepared(&mut e, 4.0);
    let stale_swap = take_http(&mut out);
    ws(
        &mut e,
        public,
        &native_refusal("open-interest").replace(RVN, "BTC-USDT-SWAP"),
    );
    let (timer, at) = prepared(&mut e, 5.0)
        .iter()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } => Some((*timer, *at_ms)),
            _ => None,
        })
        .expect("a refresh at the window's end");
    let malformed = MARKET
        .replace("BTC", "RVN")
        .replace(r#""ctType":"linear""#, r#""ctType":"""#);
    reply(
        &mut e,
        &stale_swap,
        &envelope(&format!("{MARKET},{malformed}")),
        at - 2.0,
    );
    let stale_futures = take_http(&mut prepared(&mut e, at - 2.0));
    assert!(is_get(&stale_futures, "instType=FUTURES"));
    e.handle(at, Event::TimerFired { timer });
    assert!(markets_refresh(&prepared(&mut e, at)));
    reply(&mut e, &stale_futures, &envelope(""), at + 1.0);
    prepared(&mut e, at + 1.0);
    assert!(
        e.store().market_by_id(RVN).is_some(),
        "{:?}",
        e.store().markets()
    );
}

/// Codex #4089: an older complete catalogue chain settling after a newer
/// complete one must not prune a market only the newer chain listed.
#[test]
fn a_superseded_complete_catalogue_chain_never_prunes_what_a_newer_one_listed() {
    let mut e = engine(FixtureOptions {
        eea: true,
        ..FixtureOptions::default()
    });
    e.start(0.0);
    let listed = format!("{MARKET},{}", MARKET.replace("BTC", "RVN"));
    // A malformed ETH row makes the first catalogue partial, so it is re-read.
    let malformed = MARKET
        .replace("BTC", "ETH")
        .replace(r#""ctType":"linear""#, r#""ctType":"""#);
    let request = take_http(&mut prepared(&mut e, 0.0));
    reply(
        &mut e,
        &request,
        &envelope(&format!("{listed},{malformed}")),
        1.0,
    );
    let request = take_http(&mut prepared(&mut e, 1.0));
    reply(&mut e, &request, &envelope(""), 1.5);
    let mut out = prepared(&mut e, 1.5);
    let retry = out
        .iter()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } => Some((*timer, *at_ms)),
            _ => None,
        })
        .expect("the partial catalogue's retry");
    let tickers = format!("{TICKER},{}", TICKER.replace("BTC", "RVN"));
    let request = take_http(&mut out);
    reply(&mut e, &request, &envelope(&tickers), 2.0);
    let request = take_http(&mut prepared(&mut e, 2.0));
    reply(&mut e, &request, &envelope(""), 2.5);
    let sockets = prepared(&mut e, 2.5);
    let public = sockets
        .iter()
        .find_map(|a| match a {
            Action::WsConnect { socket, url, .. } if url.ends_with("/public") => Some(*socket),
            _ => None,
        })
        .unwrap();
    e.handle(3.0, Event::WsOpened { socket: public });
    prepared(&mut e, 3.0);
    let symbol = e.store().market_by_id(RVN).unwrap().symbol.clone();
    assert!(e.store().ticker(&symbol).is_some());

    // The older chain: the retry's complete SWAP page lists only BTC.
    let (timer, at) = retry;
    e.handle(at, Event::TimerFired { timer });
    let mut out = prepared(&mut e, at);
    let older_swap = take_http(&mut out);
    assert!(is_get(&older_swap, "instType=SWAP"), "{older_swap:?}");
    reply(&mut e, &older_swap, &envelope(MARKET), at + 1.0);
    let older_futures = take_http(&mut prepared(&mut e, at + 1.0));
    assert!(is_get(&older_futures, "instType=FUTURES"));

    // The newer chain: a refusal reads the catalogue, which lists BTC and RVN.
    ws(
        &mut e,
        public,
        &native_refusal("funding-rate").replace(RVN, "BTC-USDT-SWAP"),
    );
    let mut out = prepared(&mut e, at + 2.0);
    let newer_swap = take_http(&mut out);
    assert!(is_get(&newer_swap, "instType=SWAP"), "{newer_swap:?}");
    reply(&mut e, &newer_swap, &envelope(&listed), at + 3.0);
    let newer_futures = take_http(&mut prepared(&mut e, at + 3.0));
    reply(&mut e, &newer_futures, &envelope(""), at + 4.0);
    prepared(&mut e, at + 4.0);
    assert!(e.store().market_by_id(RVN).is_some());

    reply(&mut e, &older_futures, &envelope(""), at + 5.0);
    prepared(&mut e, at + 5.0);
    assert!(
        e.store().market_by_id(RVN).is_some(),
        "{:?}",
        e.store().markets()
    );
    assert!(
        e.store().ticker(&symbol).is_some(),
        "{:?}",
        e.store().tickers()
    );
}

/// An EEA engine whose first catalogue is partial: a malformed ETH row beside
/// BTC and RVN. Returns its open public socket and the catalogue's re-read.
fn eea_after_partial_catalogue() -> (Engine<Okx>, SocketId, TimerId, f64) {
    let mut e = engine(FixtureOptions {
        eea: true,
        ..FixtureOptions::default()
    });
    e.start(0.0);
    let listed = format!("{MARKET},{}", MARKET.replace("BTC", "RVN"));
    let malformed = MARKET
        .replace("BTC", "ETH")
        .replace(r#""ctType":"linear""#, r#""ctType":"""#);
    let request = take_http(&mut prepared(&mut e, 0.0));
    reply(
        &mut e,
        &request,
        &envelope(&format!("{listed},{malformed}")),
        1.0,
    );
    let request = take_http(&mut prepared(&mut e, 1.0));
    reply(&mut e, &request, &envelope(""), 1.5);
    let mut out = prepared(&mut e, 1.5);
    let (retry, at) = out
        .iter()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } => Some((*timer, *at_ms)),
            _ => None,
        })
        .expect("the partial catalogue's retry");
    let tickers = format!("{TICKER},{}", TICKER.replace("BTC", "RVN"));
    let request = take_http(&mut out);
    reply(&mut e, &request, &envelope(&tickers), 2.0);
    let request = take_http(&mut prepared(&mut e, 2.0));
    reply(&mut e, &request, &envelope(""), 2.5);
    let sockets = prepared(&mut e, 2.5);
    let public = sockets
        .iter()
        .find_map(|a| match a {
            Action::WsConnect { socket, url, .. } if url.ends_with("/public") => Some(*socket),
            _ => None,
        })
        .unwrap();
    e.handle(3.0, Event::WsOpened { socket: public });
    prepared(&mut e, 3.0);
    assert!(e.store().market_by_id(RVN).is_some());
    (e, public, retry, at)
}

/// The older chain: the re-read's SWAP page lists BTC and RVN. Returns its
/// FUTURES read, still unanswered.
fn older_chain_listing_rvn(e: &mut Engine<Okx>, retry: TimerId, at: f64) -> Action {
    e.handle(at, Event::TimerFired { timer: retry });
    let mut out = prepared(e, at);
    let swap = take_http(&mut out);
    assert!(is_get(&swap, "instType=SWAP"), "{swap:?}");
    let listed = format!("{MARKET},{}", MARKET.replace("BTC", "RVN"));
    reply(e, &swap, &envelope(&listed), at + 1.0);
    let futures = take_http(&mut prepared(e, at + 1.0));
    assert!(is_get(&futures, "instType=FUTURES"));
    futures
}

/// The newer chain: refusing `channel` for `inst_id` reads the catalogue,
/// answered with `swap`.
fn newer_chain(
    e: &mut Engine<Okx>,
    public: SocketId,
    (channel, inst_id): (&str, &str),
    swap: &str,
    at: f64,
) -> Vec<Action> {
    let refusal = format!(
        r#"{{"event":"error","code":"60018","msg":"Wrong URL or channel doesn't exist.","arg":{{"channel":"{channel}","instId":"{inst_id}"}}}}"#
    );
    ws(e, public, &refusal);
    let mut out = prepared(e, at + 2.0);
    let request = take_http(&mut out);
    assert!(is_get(&request, "instType=SWAP"), "{request:?}");
    reply(e, &request, &envelope(swap), at + 3.0);
    let request = take_http(&mut prepared(e, at + 3.0));
    reply(e, &request, &envelope(""), at + 4.0);
    prepared(e, at + 4.0)
}

/// CodeRabbit #4089: an older complete chain settling after a newer partial
/// one must not cancel the newer chain's re-read.
#[test]
fn a_superseded_complete_catalogue_never_cancels_a_newer_partial_ones_reread() {
    let (mut e, public, retry, at) = eea_after_partial_catalogue();
    let older_futures = older_chain_listing_rvn(&mut e, retry, at);
    let malformed = MARKET
        .replace("BTC", "ETH")
        .replace(r#""ctType":"linear""#, r#""ctType":"""#);
    let listed = format!("{MARKET},{},{malformed}", MARKET.replace("BTC", "RVN"));
    let out = newer_chain(
        &mut e,
        public,
        ("funding-rate", "BTC-USDT-SWAP"),
        &listed,
        at,
    );
    let timers: Vec<(TimerId, f64)> = out
        .iter()
        .filter_map(|a| match a {
            Action::SetTimer { timer, at_ms } => Some((*timer, *at_ms)),
            _ => None,
        })
        .collect();
    assert!(
        !timers.is_empty(),
        "the partial catalogue's re-read: {out:?}"
    );

    reply(&mut e, &older_futures, &envelope(""), at + 5.0);
    prepared(&mut e, at + 5.0);
    let mut reread = false;
    for (timer, due) in timers {
        e.handle(due, Event::TimerFired { timer });
        reread |= markets_refresh(&prepared(&mut e, due));
    }
    assert!(reread, "the newer partial catalogue was never re-read");
}

/// CodeRabbit #4089: product metadata stays with its chain's rows, so a
/// superseded chain re-adding a market a newer one pruned keeps its routing.
#[test]
fn a_superseded_catalogue_re_adds_a_market_with_its_product() {
    let (mut e, public, retry, at) = eea_after_partial_catalogue();
    let older_futures = older_chain_listing_rvn(&mut e, retry, at);
    newer_chain(&mut e, public, ("open-interest", RVN), MARKET, at);
    reply(&mut e, &older_futures, &envelope(""), at + 5.0);
    prepared(&mut e, at + 5.0);
    let (_, replay) = reconnect_at(&mut e, public, at + 10.0);
    assert!(e.store().market_by_id(RVN).is_some());
    assert!(
        has_topic(&replay, "subscribe", "index-tickers", "RVN-USDT"),
        "{replay:?}"
    );
    assert!(!has_topic(&replay, "subscribe", "index-tickers", RVN));
}

/// CodeRabbit #4089: an older chain listing a held instrument a newer complete
/// chain omitted is stale; it relists nothing, so the refusal stays retired.
#[test]
fn a_superseded_catalogue_never_relists_what_a_newer_one_omits() {
    let (mut e, public, retry, at) = eea_after_partial_catalogue();
    hold_rvn(&mut e);
    let older_futures = older_chain_listing_rvn(&mut e, retry, at);
    newer_chain(&mut e, public, ("tickers", RVN), MARKET, at);
    assert!(e.store().market_by_id(RVN).is_some());

    reply(&mut e, &older_futures, &envelope(""), at + 5.0);
    let settled = prepared(&mut e, at + 5.0);
    let out = release_paced(&mut e, at + 5.0, settled);
    assert!(!has_topic(&out, "subscribe", "tickers", RVN), "{out:?}");
    let (_, replay) = reconnect_at(&mut e, public, at + 10.0);
    assert!(
        !has_topic(&replay, "subscribe", "tickers", RVN),
        "{replay:?}"
    );
    assert!(has_topic(&replay, "subscribe", "mark-price", RVN));
}

/// OKX's answer to unsubscribing a topic it does not know, as TEALSTREET-NEXT-F8K
/// recorded it (TEAL-588): code 60035, no `arg`.
fn unsubscribe_refusal(channel: &str, inst_id: &str) -> String {
    format!(
        r#"{{"event":"error","code":"60035","msg":"Unsubscribe failed, wrong URL or channel:{channel},instId:{inst_id} doesn't exist. Please use the correct URL, channel and parameters referring to API document.","connId":"a4d3ae55"}}"#
    )
}

#[test]
fn a_retired_index_topic_unsubscribe_refusal_is_not_reported() {
    let (mut e, public, _) = subscribed();
    ws(
        &mut e,
        public,
        &native_refusal("index-tickers").replace(RVN, "RVN-USDT"),
    );
    let out = prepared(&mut e, 4.0);
    assert!(
        has_topic(&out, "unsubscribe", "index-tickers", "RVN-USDT"),
        "{out:?}"
    );
    assert_eq!(rejections(&out).len(), 1, "{out:?}");
    // The unsubscribe the retirement sent is refused in turn: nothing was live.
    for refusal in [
        unsubscribe_refusal("index-tickers", "RVN-USDT"),
        r#"{"event":"error","code":"60035","msg":"Unsubscribe failed","arg":{"channel":"index-tickers","instId":"RVN-USDT"}}"#.into(),
    ] {
        ws(&mut e, public, &refusal);
        let out = prepared(&mut e, 5.0);
        assert!(rejections(&out).is_empty(), "{refusal}: {out:?}");
        assert!(out.iter().all(|a| !matches!(a, Action::WsSend { .. })), "{out:?}");
    }
    let replay = reconnect(&mut e, public);
    assert!(!has_topic(
        &replay,
        "subscribe",
        "index-tickers",
        "RVN-USDT"
    ));
    assert!(has_topic(&replay, "subscribe", "tickers", RVN));
}

#[test]
fn a_departed_instrument_unsubscribe_refusal_is_not_reported() {
    let (mut e, public, _) = subscribed();
    ws(&mut e, public, &native_refusal("open-interest"));
    let mut out = prepared(&mut e, 4.0);
    let request = take_http(&mut out);
    reply(&mut e, &request, &envelope(MARKET), 5.0);
    let settled = prepared(&mut e, 5.0);
    let out = release_paced(&mut e, 5.0, settled);
    assert!(
        has_topic(&out, "unsubscribe", "index-tickers", "RVN-USDT"),
        "{out:?}"
    );
    for (channel, id) in [("index-tickers", "RVN-USDT"), ("tickers", RVN)] {
        ws(&mut e, public, &unsubscribe_refusal(channel, id));
        assert!(rejections(&prepared(&mut e, 6.0)).is_empty(), "{channel}");
    }
}

#[test]
fn an_unsubscribe_refusal_of_a_live_topic_stays_an_error() {
    let (mut e, public, _) = subscribed();
    for (channel, id) in [("index-tickers", "BTC-USDT"), ("tickers", "BTC-USDT-SWAP")] {
        ws(&mut e, public, &unsubscribe_refusal(channel, id));
        let reported = rejections(&prepared(&mut e, 4.0));
        assert_eq!(reported.len(), 1, "{channel} {id}: {reported:?}");
        assert_eq!(reported[0].0, Level::Error, "{channel} {id}");
    }
}
