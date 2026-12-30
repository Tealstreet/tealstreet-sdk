mod trusted;
// Payload shapes: docs.blofin.com, instruments, tickers and WS order book.
use safe_cex_engine::{Action, Command, Engine, Event, RequestId, Response, SocketId};
use safe_cex_venue_blofin::{Blofin, Options};
const INSTRUMENT: &str = r#"{"code":"0","data":[{"instId":"BTC-USDT","instType":"SWAP","contractType":"linear","baseCurrency":"BTC","quoteCurrency":"USDT","state":"live","contractValue":"0.001","minSize":"0.1","lotSize":"0.1","tickSize":"0.1","maxLimitSize":"1000","maxMarketSize":"500","maxLeverage":"150"}]}"#;
fn request(engine: &mut Engine<Blofin>) -> RequestId {
    safe_cex_engine::test_support::prepared_actions(engine, 0.)
        .into_iter()
        .find_map(|a| {
            if let Action::Http(r) = a {
                Some(r.id)
            } else {
                None
            }
        })
        .unwrap()
}
fn reply(engine: &mut Engine<Blofin>, id: RequestId, body: &str) {
    engine.handle(
        0.0,
        Event::HttpResponse {
            request: id,
            response: Response {
                status: 200,
                headers: "",
                body,
            },
        },
    );
}
fn seeded() -> (Engine<Blofin>, SocketId) {
    let mut engine = trusted::trusted_engine(Options {
        public_data_only: true,
        ..Options::default()
    });
    engine.start(0.0);
    let id = request(&mut engine);
    reply(&mut engine, id, INSTRUMENT);
    let actions = safe_cex_engine::test_support::prepared_actions(&mut engine, 0.);
    let socket = actions
        .iter()
        .find_map(|a| {
            if let Action::WsConnect { socket, .. } = a {
                Some(*socket)
            } else {
                None
            }
        })
        .unwrap();
    let id = actions
        .iter()
        .find_map(|a| {
            if let Action::Http(r) = a {
                Some(r.id)
            } else {
                None
            }
        })
        .unwrap();
    reply(
        &mut engine,
        id,
        r#"{"code":"0","data":[{"instId":"BTC-USDT","last":"100","open24h":"80","bidPrice":"99","askPrice":"101","volCurrency24h":"42","vol24h":"4200"}]}"#,
    );
    engine.handle(0.0, Event::WsOpened { socket });
    engine.handle(
        0.0,
        Event::Command(Command::SubscribeOrderBook {
            symbol: "BTCUSDT".into(),
        }),
    );
    engine.drain_actions().for_each(drop);
    (engine, socket)
}
/// TEAL-1397: `vol24h` counts contracts of 0.001 BTC. The seed and the stream both show the coin
/// volume at the last price.
#[test]
fn quote_volume_is_quote_currency_from_the_seed_and_the_stream() {
    let volumes = |e: &Engine<Blofin>| {
        let t = e.store().ticker("BTCUSDT").unwrap();
        (t.volume, t.quote_volume)
    };
    for (last, coins, expected) in [
        ("100", "42", (42.0, 4_200.0)),
        ("0", "42", (42.0, 0.0)),
        ("", "42", (42.0, 0.0)),
        ("100", "", (0.0, 0.0)),
    ] {
        let row = format!(
            r#"[{{"instId":"BTC-USDT","last":"{last}","open24h":"80","bidPrice":"99","askPrice":"101","volCurrency24h":"{coins}","vol24h":"42000"}}]"#
        );
        let mut e = trusted::trusted_engine(Options {
            public_data_only: true,
            ..Options::default()
        });
        e.start(0.0);
        let id = request(&mut e);
        reply(&mut e, id, INSTRUMENT);
        let id = request(&mut e);
        reply(&mut e, id, &format!(r#"{{"code":"0","data":{row}}}"#));
        assert_eq!(volumes(&e), expected, "seed {row}");

        let (mut e, socket) = seeded();
        let text = format!(r#"{{"arg":{{"channel":"tickers"}},"data":{row}}}"#);
        e.handle(
            1.0,
            Event::WsMessage {
                socket,
                text: &text,
            },
        );
        assert_eq!(volumes(&e), expected, "stream {row}");
    }
}
/// A null price marks a corrupt row, which is reported and skipped. The market returns, with its
/// quote volume, on its next valid live row; a null live row keeps the last good values.
#[test]
fn a_null_price_row_keeps_or_later_restores_the_quote_volume() {
    let mut e = trusted::trusted_engine(Options {
        public_data_only: true,
        ..Options::default()
    });
    e.start(0.0);
    let id = request(&mut e);
    let eth = INSTRUMENT.replace("BTC", "ETH");
    let eth = &eth[eth.find('[').unwrap() + 1..];
    let both = format!("{},{eth}", INSTRUMENT.strip_suffix("]}").unwrap());
    reply(&mut e, id, &both);
    let actions = safe_cex_engine::test_support::prepared_actions(&mut e, 0.);
    let socket = actions
        .iter()
        .find_map(|a| match a {
            Action::WsConnect { socket, .. } => Some(*socket),
            _ => None,
        })
        .unwrap();
    let id = actions
        .iter()
        .find_map(|a| match a {
            Action::Http(r) => Some(r.id),
            _ => None,
        })
        .unwrap();
    reply(
        &mut e,
        id,
        r#"{"code":"0","data":[{"instId":"BTC-USDT","last":null,"open24h":"80","volCurrency24h":"42","vol24h":"42000"},{"instId":"ETH-USDT","last":"10","open24h":"8","volCurrency24h":"5","vol24h":"5000"}]}"#,
    );
    assert!(e.store().ticker("BTCUSDT").is_none());
    assert_eq!(e.store().ticker("ETHUSDT").unwrap().quote_volume, 50.0);
    e.handle(0.0, Event::WsOpened { socket });
    for last in [r#""100""#, "null"] {
        let text = format!(
            r#"{{"arg":{{"channel":"tickers"}},"data":[{{"instId":"BTC-USDT","last":{last},"open24h":"80","volCurrency24h":"42","vol24h":"42000"}}]}}"#
        );
        e.handle(
            1.0,
            Event::WsMessage {
                socket,
                text: &text,
            },
        );
        let t = e.store().ticker("BTCUSDT").unwrap();
        assert_eq!((t.last, t.quote_volume), (100.0, 4_200.0), "{last}");
    }
}
#[test]
fn full_depth_snapshot_update_gap_and_recovery() {
    let (mut e, s) = seeded();
    let mut send = |text| e.handle(100.0, Event::WsMessage { socket: s, text });
    send(
        r#"{"arg":{"channel":"books","instId":"BTC-USDT"},"action":"snapshot","data":[{"seqId":"10","bids":[["99","2"],["98","3"]],"asks":[["101","4"]]}]}"#,
    );
    send(
        r#"{"arg":{"channel":"books","instId":"BTC-USDT"},"action":"update","data":[{"prevSeqId":"10","seqId":"11","bids":[["99","0"],["97","5"]],"asks":[]}]}"#,
    );
    assert_eq!(
        e.book("BTCUSDT").unwrap().bids(),
        [(98.0, 3.0), (97.0, 5.0)]
    );
    e.handle(200.0,Event::WsMessage { socket:s,text:r#"{"arg":{"channel":"books","instId":"BTC-USDT"},"action":"update","data":{"prevSeqId":"9","seqId":"12","bids":[],"asks":[]}}"# });
    assert!(e.book("BTCUSDT").unwrap().is_empty());
    assert_eq!(
        e.drain_actions()
            .filter(|a| matches!(a, Action::WsSend { .. }))
            .count(),
        2
    );
    e.handle(201.0,Event::WsMessage { socket:s,text:r#"{"arg":{"channel":"books","instId":"BTC-USDT"},"action":"snapshot","data":{"seqId":"20","bids":[["99","1"]],"asks":[["101","1"]]}}"# });
    assert_eq!(e.book("BTCUSDT").unwrap().best_bid(), Some(99.0));
}
#[test]
fn http_200_api_error_does_not_load_markets() {
    let mut e = trusted::trusted_engine(Options::default());
    e.start(0.0);
    let id = request(&mut e);
    reply(
        &mut e,
        id,
        r#"{"data":[],"code":"152401","msg":"Access key does not exist"}"#,
    );
    assert!(!e.store().loaded().markets);
    assert!(e.drain_actions().any(|a| matches!(a, Action::Notice(_))));
}
#[test]
fn watchdog_closes_silent_socket_but_accepts_inbound_traffic() {
    let (mut e, s) = seeded();
    e.handle(
        1000.0,
        Event::WsClosed {
            socket: s,
            code: 1006,
        },
    );
    let reconnect = e
        .drain_actions()
        .find_map(|a| {
            if let Action::SetTimer { timer, .. } = a {
                Some(timer)
            } else {
                None
            }
        })
        .unwrap();
    e.handle(2000.0, Event::TimerFired { timer: reconnect });
    let actions: Vec<_> = e.drain_actions().collect();
    let timer = actions
        .iter()
        .find_map(|a| {
            if let Action::SetTimer { timer, .. } = a {
                Some(*timer)
            } else {
                None
            }
        })
        .unwrap();
    e.handle(23_000.0, Event::TimerFired { timer });
    assert!(
        e.drain_actions()
            .any(|a| matches!(a, Action::WsClose { .. }))
    );
}

/// BloFin can stop sending `books5` for minutes while `books` keeps going, so nothing from it may
/// stay in the book (TEAL-1384).
#[test]
fn only_the_books_channel_writes_the_book() {
    let (mut e, s) = seeded();
    e.handle(100.0, Event::WsMessage {socket:s,text:r#"{"arg":{"channel":"books","instId":"BTC-USDT"},"action":"snapshot","data":{"seqId":"1","bids":[["99","1"],["98","2"]],"asks":[["101","1"],["102","2"]]}}"#});
    e.handle(101.0, Event::WsMessage {socket:s,text:r#"{"arg":{"channel":"books","instId":"BTC-USDT"},"action":"update","data":{"prevSeqId":"1","seqId":"2","bids":[["99","0"]],"asks":[["101","0"]]}}"#});
    // Late: it still holds the two levels `books` has removed, and `books` will not remove them again.
    e.handle(102.0, Event::WsMessage {socket:s,text:r#"{"arg":{"channel":"books5","instId":"BTC-USDT"},"data":{"bids":[["99","1"],["98","2"]],"asks":[["101","1"],["102","2"]]}}"#});
    e.handle(103.0, Event::WsMessage {socket:s,text:r#"{"arg":{"channel":"books","instId":"BTC-USDT"},"action":"update","data":{"prevSeqId":"2","seqId":"3","bids":[["97","4"]],"asks":[]}}"#});
    assert_eq!(
        e.book("BTCUSDT").unwrap().bids(),
        [(98.0, 2.0), (97.0, 4.0)]
    );
    assert_eq!(e.book("BTCUSDT").unwrap().asks(), [(102.0, 2.0)]);
}

/// Best bid and ask of the one BOOK section `frame` publishes; `None` when a side is empty.
fn published_book(frame: &[u8]) -> Option<(f64, f64)> {
    use safe_cex_engine::wire::{book_top, section, sections};
    let mut books = sections(frame).filter(|(kind, _)| *kind == section::BOOK);
    let (_, payload) = books.next().expect("the frame publishes the book");
    assert!(books.next().is_none());
    book_top(payload).map(|(_, bid, ask)| (bid, ask))
}

/// An account engine on the shared public feed, with its market loaded.
fn shared_account() -> Engine<Blofin> {
    let mut account = trusted::trusted_engine(Options {
        public_data_only: true,
        ..Options::default()
    });
    account
        .set_public_feed_policy(safe_cex_engine::PublicFeedPolicy::Shared)
        .unwrap();
    account.start(0.0);
    let id = request(&mut account);
    reply(&mut account, id, INSTRUMENT);
    account
}

/// Hands the source engine's book to the shared feed, as its provider does for each published book.
fn share_book(source: &Engine<Blofin>, account: &mut Engine<Blofin>, now: f64) {
    let book = source.book("BTCUSDT").unwrap();
    let update = serde_json::from_value(serde_json::json!({
        "books": [{"symbol": "BTCUSDT", "bids": book.bids(), "asks": book.asks()}]
    }))
    .unwrap();
    account.apply_public_feed(now, update).unwrap();
}

#[test]
fn after_a_gap_the_published_book_is_empty_until_the_new_snapshot() {
    let (mut e, s) = seeded();
    let mut account = shared_account();
    e.handle(100.0, Event::WsMessage {socket:s,text:r#"{"arg":{"channel":"books","instId":"BTC-USDT"},"action":"snapshot","data":{"seqId":"1","bids":[["99","1"]],"asks":[["101","1"]]}}"#});
    assert_eq!(
        published_book(e.take_frame(100.0).unwrap()),
        Some((99.0, 101.0))
    );
    share_book(&e, &mut account, 100.0);
    assert_eq!(
        published_book(account.take_frame(100.0).unwrap()),
        Some((99.0, 101.0))
    );

    e.handle(200.0, Event::WsMessage {socket:s,text:r#"{"arg":{"channel":"books","instId":"BTC-USDT"},"action":"update","data":{"prevSeqId":"5","seqId":"6","bids":[["98","1"]],"asks":[]}}"#});
    assert_eq!(published_book(e.take_frame(200.0).unwrap()), None);
    share_book(&e, &mut account, 200.0);
    assert!(account.book("BTCUSDT").unwrap().is_empty());
    assert_eq!(published_book(account.take_frame(200.0).unwrap()), None);

    // An update before the snapshot cannot bring anything back.
    e.handle(300.0, Event::WsMessage {socket:s,text:r#"{"arg":{"channel":"books","instId":"BTC-USDT"},"action":"update","data":{"prevSeqId":"6","seqId":"7","bids":[["97","1"]],"asks":[["103","1"]]}}"#});
    assert!(e.book("BTCUSDT").unwrap().is_empty());

    e.handle(400.0, Event::WsMessage {socket:s,text:r#"{"arg":{"channel":"books","instId":"BTC-USDT"},"action":"snapshot","data":{"seqId":"20","bids":[["98","1"]],"asks":[["102","1"]]}}"#});
    assert_eq!(
        published_book(e.take_frame(400.0).unwrap()),
        Some((98.0, 102.0))
    );
    share_book(&e, &mut account, 400.0);
    assert_eq!(
        published_book(account.take_frame(400.0).unwrap()),
        Some((98.0, 102.0))
    );
}

/// How many new `books` snapshots the engine asked for since the last call.
fn book_asks(e: &mut Engine<Blofin>) -> usize {
    e.drain_actions()
        .filter(|a| {
            matches!(a, Action::WsSend { text, .. }
                if text.contains(r#""op":"subscribe""#) && text.contains(r#""channel":"books""#))
        })
        .count()
}

#[test]
fn a_crossed_book_is_emptied_and_asks_for_a_snapshot_at_most_every_five_seconds() {
    let snapshot = |bid: &str| {
        format!(
            r#"{{"arg":{{"channel":"books","instId":"BTC-USDT"}},"action":"snapshot","data":{{"seqId":"1","bids":[["{bid}","1"]],"asks":[["101","1"]]}}}}"#
        )
    };
    let update = |bid: &str| {
        format!(
            r#"{{"arg":{{"channel":"books","instId":"BTC-USDT"}},"action":"update","data":{{"prevSeqId":"1","seqId":"2","bids":[["{bid}","1"]],"asks":[]}}}}"#
        )
    };
    for crossed in ["101", "102"] {
        let (mut e, s) = seeded();
        let send = |e: &mut Engine<Blofin>, now, text: &str| {
            e.handle(now, Event::WsMessage { socket: s, text });
        };
        send(&mut e, 100.0, &snapshot("99"));
        assert!(e.take_frame(100.0).is_some());
        assert_eq!(book_asks(&mut e), 0);
        send(&mut e, 200.0, &update(crossed));
        assert_eq!(published_book(e.take_frame(200.0).unwrap()), None);
        assert_eq!(book_asks(&mut e), 1);

        // A snapshot that is crossed itself waits; later updates ask once it is due.
        send(&mut e, 300.0, &snapshot(crossed));
        assert!(e.book("BTCUSDT").unwrap().is_empty());
        send(&mut e, 5_199.0, &update("99"));
        assert_eq!(book_asks(&mut e), 0);
        send(&mut e, 5_200.0, &update("99"));
        send(&mut e, 5_201.0, &update("99"));
        assert_eq!(book_asks(&mut e), 1);
        assert!(e.book("BTCUSDT").unwrap().is_empty());

        send(&mut e, 5_300.0, &snapshot("99"));
        assert_eq!(
            published_book(e.take_frame(5_300.0).unwrap()),
            Some((99.0, 101.0))
        );
    }
}

/// The last trade is no bound on the book: bids above it and asks below it are real, and `books`
/// sends a level again only when it changes (TEAL-1384).
#[test]
fn the_book_keeps_levels_past_the_last_trade() {
    let (mut e, s) = seeded();
    assert_eq!(e.store().ticker("BTCUSDT").unwrap().last, 100.0);
    e.handle(100.0, Event::WsMessage {socket:s,text:r#"{"arg":{"channel":"books","instId":"BTC-USDT"},"action":"snapshot","data":{"seqId":"1","bids":[["102","1"],["101","2"],["99","3"]],"asks":[["103","1"]]}}"#});
    assert_eq!(e.book("BTCUSDT").unwrap().best_bid(), Some(102.0));
    e.handle(101.0, Event::WsMessage {socket:s,text:r#"{"arg":{"channel":"books","instId":"BTC-USDT"},"action":"update","data":{"prevSeqId":"1","seqId":"2","bids":[["102","0"],["101","0"],["99","0"],["98","3"]],"asks":[["98.5","1"],["99.5","2"]]}}"#});
    assert_eq!(
        e.book("BTCUSDT").unwrap().asks(),
        [(98.5, 1.0), (99.5, 2.0), (103.0, 1.0)]
    );
}

#[test]
fn candles_use_documented_volume_and_request_window() {
    let (mut e, s) = seeded();
    e.handle(
        0.0,
        Event::Command(Command::SubscribeCandles {
            symbol: "BTCUSDT".into(),
            interval: safe_cex_engine::model::Interval::M1,
        }),
    );
    e.drain_actions().for_each(drop);
    for now in [10_000., 20_000., 30_000., 40_000., 50_000.] {
        e.handle(
            now,
            Event::WsMessage {
                socket: s,
                text: "pong",
            },
        );
        e.drain_actions().for_each(drop);
    }
    e.handle(60_000.0,Event::WsMessage {socket:s,text:r#"{"arg":{"channel":"candle1m","instId":"BTC-USDT"},"data":[["60000","99","102","98","100","9","10","42"]]}"#});
    assert!(e.take_frame(60_000.0).is_some());
    e.handle(60_001.0,Event::WsMessage {socket:s,text:r#"{"arg":{"channel":"books5","instId":"BTC-USDT"},"data":{"ts":"60001","bids":[["99","1"]],"asks":[["101","1"]]}}"#});
    // Its median did not change the candle, and it never writes the book.
    assert!(e.take_frame(60_001.0).is_none());
    e.handle(
        120_000.0,
        Event::Command(Command::FetchCandles {
            command: 7,
            symbol: "BTCUSDT".into(),
            interval: safe_cex_engine::model::Interval::M1,
            limit: Some(2),
            from_ms: Some(1.0),
            to_ms: None,
        }),
    );
    let r = safe_cex_engine::test_support::prepared_actions(&mut e, 120_000.)
        .into_iter()
        .find_map(|a| {
            if let Action::Http(r) = a {
                Some(r)
            } else {
                None
            }
        })
        .unwrap();
    assert!(
        r.url
            .ends_with("instId=BTC-USDT&bar=1m&before=0&after=120000")
    );
    reply(
        &mut e,
        r.id,
        r#"{"code":"0","data":[["60000","99","102","98","100","9","10","42"],["0","90","100","89","99","1","2","3"]]}"#,
    );
    let result = e
        .drain_actions()
        .find_map(|a| match a {
            Action::Notice(safe_cex_engine::Notice::CommandDone { command: 7, result }) => {
                Some(result)
            }
            _ => None,
        })
        .unwrap();
    assert!(result.starts_with("[{\"timestamp\":0.0"));
    assert!(result.contains("\"volume\":42.0"));
}
#[test]
fn reconnect_restores_active_subscriptions_and_traffic_satisfies_watchdog() {
    let (mut e, s) = seeded();
    e.handle(
        0.0,
        Event::Command(Command::SubscribeCandles {
            symbol: "BTCUSDT".into(),
            interval: safe_cex_engine::model::Interval::M1,
        }),
    );
    e.drain_actions().for_each(drop);
    e.handle(
        1.0,
        Event::WsClosed {
            socket: s,
            code: 1006,
        },
    );
    let timer = e
        .drain_actions()
        .find_map(|a| {
            if let Action::SetTimer { timer, .. } = a {
                Some(timer)
            } else {
                None
            }
        })
        .unwrap();
    e.handle(1001.0, Event::TimerFired { timer });
    let actions: Vec<_> = e.drain_actions().collect();
    let socket = actions
        .iter()
        .find_map(|a| {
            if let Action::WsConnect { socket, .. } = a {
                Some(*socket)
            } else {
                None
            }
        })
        .unwrap();
    let timer = actions
        .iter()
        .find_map(|a| {
            if let Action::SetTimer { timer, .. } = a {
                Some(*timer)
            } else {
                None
            }
        })
        .unwrap();
    e.handle(1002.0, Event::WsOpened { socket });
    let subscriptions: Vec<_> = e
        .drain_actions()
        .filter_map(|a| {
            if let Action::WsSend { text, .. } = a {
                Some(text)
            } else {
                None
            }
        })
        .collect();
    assert!(subscriptions.iter().any(|t| t.contains("candle1m")));
    assert!(subscriptions.iter().any(|t| t.contains("\"books\"")));
    e.handle(
        20_999.0,
        Event::WsMessage {
            socket,
            text: "{\"event\":\"subscribe\"}",
        },
    );
    e.handle(21_001.0, Event::TimerFired { timer });
    assert!(
        !e.drain_actions()
            .any(|a| matches!(a, Action::WsClose { .. }))
    );
}

#[test]
fn all_market_subscriptions_fit_4096_bytes() {
    let row = INSTRUMENT
        .split("\"data\":[")
        .nth(1)
        .unwrap()
        .trim_end_matches("]}");
    let rows = (0..200)
        .map(|i| row.replace("BTC-USDT", &format!("COIN{i}-USDT")))
        .collect::<Vec<_>>()
        .join(",");
    let mut e = trusted::trusted_engine(Options {
        public_data_only: true,
        ..Options::default()
    });
    e.start(0.0);
    let id = request(&mut e);
    reply(&mut e, id, &format!("{{\"code\":\"0\",\"data\":[{rows}]}}"));
    let socket = e
        .drain_actions()
        .find_map(|a| {
            if let Action::WsConnect { socket, .. } = a {
                Some(socket)
            } else {
                None
            }
        })
        .unwrap();
    e.handle(0.0, Event::WsOpened { socket });
    let sends = e
        .drain_actions()
        .filter_map(|a| {
            if let Action::WsSend { text, .. } = a {
                Some(text)
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    assert!(sends.len() > 3);
    assert!(sends.iter().all(|s| s.len() <= 4096));
    assert_eq!(
        sends
            .iter()
            .map(|s| s.matches("\"instId\"").count())
            .sum::<usize>(),
        400
    );
}

#[test]
fn a_gap_between_sequences_past_js_integers_clears_the_book() {
    let (mut e, s) = seeded();
    let bids = (90..100).rev().map(|p| vec![p, 1]).collect::<Vec<_>>();
    let text=serde_json::json!({"arg":{"channel":"books","instId":"BTC-USDT"},"action":"snapshot","data":{"seqId":"9007199254740993","bids":bids,"asks":[[101,1]]}}).to_string();
    e.handle(
        1.0,
        Event::WsMessage {
            socket: s,
            text: &text,
        },
    );
    assert_eq!(e.book("BTCUSDT").unwrap().bids().len(), 10);
    e.handle(3.0,Event::WsMessage{socket:s,text:r#"{"arg":{"channel":"books","instId":"BTC-USDT"},"action":"update","data":{"prevSeqId":"9007199254740992","seqId":"9007199254740994","bids":[],"asks":[]}}"#});
    assert!(e.book("BTCUSDT").unwrap().is_empty());
}

#[test]
fn null_ticker_row_is_reported_without_hiding_other_symbols_or_halting_private_startup() {
    let mut engine = trusted::trusted_engine_with(
        Options::default(),
        Some(trusted::Keys::new("key", "secret", "pass")),
    );
    engine.start(0.0);
    let id = request(&mut engine);
    reply(&mut engine, id, INSTRUMENT);
    // Private startup begins at markets, before the ticker response.
    let mut actions = safe_cex_engine::test_support::prepared_actions(&mut engine, 0.);
    let id = actions
        .iter()
        .find_map(|a| match a {
            Action::Http(r) if r.url.contains("tickers") => Some(r.id),
            _ => None,
        })
        .unwrap();
    reply(
        &mut engine,
        id,
        r#"{"code":"0","data":[{"instId":"UNKNOWN-USDT","last":null},{"instId":"BTC-USDT","last":"60000","open24h":"59000"}]}"#,
    );
    assert_eq!(engine.store().ticker("BTCUSDT").unwrap().last, 60000.0);
    assert!(engine.store().loaded().tickers);
    actions.extend(safe_cex_engine::test_support::prepared_actions(
        &mut engine,
        0.,
    ));
    assert!(
        actions.iter().any(
            |action| matches!(action, Action::WsConnect{url, ..} if url.ends_with("/private"))
        )
    );
    assert!(actions.iter().any(|action| matches!(action,
        Action::Notice(safe_cex_engine::Notice::Event(event)) if event.message.contains("Malformed BloFin ticker row"))));
}
