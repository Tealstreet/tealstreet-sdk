//! Binance feeds run on the engine's managed sockets: retirement reasons, a
//! single replay on reopen, and nothing reduced outside an open, live epoch.
use support::Options;
mod support;
use safe_cex_engine::{Command, Event, Method, SocketId};
use safe_cex_venue_binance::Variant;
use support::Harness;

const NEW_ORDER: &str = r#"{"e":"ORDER_TRADE_UPDATE","E":1,"T":1,"o":{"s":"BTCUSDT","c":"late","S":"SELL","o":"LIMIT","f":"GTC","q":"0.002","p":"97000","ap":"0","sp":"0","x":"NEW","X":"NEW","i":4242,"l":"0","z":"0","L":"0","T":1,"t":0,"b":"0","a":"0","m":false,"R":false,"wt":"CONTRACT_PRICE","ot":"LIMIT","ps":"BOTH","cp":false,"rp":"0"}}"#;

/// A USD-M account with every startup read answered and all three feeds open.
fn ready() -> Harness {
    let mut h = Harness::started(Options {
        key: Some("api-key".into()),
        secret: Some("secret".into()),
        ..Options::default()
    });
    h.respond("/fapi/v1/exchangeInfo", 200, support::EXCHANGE_INFO);
    h.respond("/fapi/v1/leverageBracket", 200, "[]");
    h.respond("/fapi/v1/ticker/24hr", 200, support::DAILY);
    h.respond("/fapi/v1/ticker/bookTicker", 200, support::BOOK_TICKERS);
    h.respond("/fapi/v1/premiumIndex", 200, support::PREMIUM);
    h.respond("/fapi/v1/listenKey", 200, r#"{"listenKey":"first"}"#);
    h.respond(
        "/fapi/v1/positionSide/dual",
        200,
        r#"{"dualSidePosition":false}"#,
    );
    h.respond("/fapi/v3/positionRisk", 200, "[]");
    h.respond("/fapi/v1/symbolConfig", 200, "[]");
    h.respond(
        "/fapi/v3/account",
        200,
        r#"{"assets":[{"asset":"USDT","walletBalance":"100","availableBalance":"100","initialMargin":"0","unrealizedProfit":"0"}]}"#,
    );
    h.respond("/fapi/v1/openOrders", 200, "[]");
    h.respond("/fapi/v1/openAlgoOrders", 200, "[]");
    for path in ["/public/ws", "/market/ws", "/private/ws"] {
        let socket = h.socket(path).unwrap();
        h.event(Event::WsOpened { socket });
    }
    h.answer_open_reads();
    h
}

fn sent_on(h: &Harness, socket: SocketId) -> Vec<&str> {
    h.sent
        .iter()
        .filter(|(s, _)| *s == socket)
        .map(|(_, t)| t.as_str())
        .collect()
}

fn logged(h: &Harness, message: &str) -> bool {
    h.logs.iter().any(|log| log == message)
}

#[test]
fn an_expired_listen_key_retires_the_user_stream_for_authentication_and_resyncs_orders() {
    let mut h = ready();
    let private = h.socket("/private/ws").unwrap();
    h.message(
        "/private/ws",
        r#"{"e":"listenKeyExpired","E":1,"listenKey":"first"}"#,
    );
    assert!(h.closed.contains(&private));
    assert!(
        logged(&h, "Binance socket authentication failed; reconnecting"),
        "{:?}",
        h.logs
    );
    h.event(Event::WsMessage {
        socket: private,
        text: NEW_ORDER,
    });
    assert!(h.engine.store().order("4242").is_none(), "retired epoch");

    // The engine's backoff grants the reconnect; the venue fetches a fresh key.
    h.advance(500.0);
    let create = h.take("/fapi/v1/listenKey");
    assert_eq!(create.method, Method::Post);
    h.reply(create.id, 200, "", r#"{"listenKey":"fresh"}"#);
    let socket = h.socket("/private/ws").unwrap();
    assert_ne!(socket, private);
    assert!(h.url_of(socket).ends_with("?listenKey=fresh"));

    h.event(Event::WsMessage {
        socket,
        text: NEW_ORDER,
    });
    assert!(
        h.engine.store().order("4242").is_none(),
        "a frame before the open is not reduced"
    );
    assert!(!h.has_request("/fapi/v1/openOrders"));
    h.event(Event::WsOpened { socket });
    h.advance(10_000.0);
    assert!(
        h.has_request("/fapi/v1/openOrders"),
        "the reopened stream resyncs orders: {:?}",
        h.paths()
    );
}

/// The reconnect notice names the venue's close code, as the legacy socket did.
#[test]
fn a_close_names_its_code_in_the_reconnect_notice() {
    let mut h = Harness::new();
    let socket = h.socket("/public/ws").unwrap();
    h.event(Event::WsClosed { socket, code: 1013 });
    assert!(
        logged(&h, "Binance socket closed (1013); reconnecting"),
        "{:?}",
        h.logs
    );
}

#[test]
fn a_dropped_public_feed_replays_its_current_streams_once_on_reopen() {
    let mut h = Harness::new();
    let old = h.socket("/public/ws").unwrap();
    h.event(Event::WsClosed {
        socket: old,
        code: 1006,
    });
    assert!(
        logged(&h, "Binance socket closed (1006); reconnecting"),
        "{:?}",
        h.logs
    );
    // Streams change while the feed is down; nothing is sent until it reopens.
    h.event(Event::Command(Command::SubscribeOrderBook {
        symbol: "ETHUSDT".into(),
    }));
    h.event(Event::Command(Command::UnsubscribeOrderBook {
        symbol: "BTCUSDT".into(),
    }));
    let before = h.sent.len();
    h.advance(500.0);
    let socket = h.socket("/public/ws").unwrap();
    assert_ne!(socket, old);
    assert_eq!(h.sent.len(), before);

    let snapshots = h.snapshot_requests();
    h.event(Event::WsMessage {
        socket,
        text: r#"{"e":"depthUpdate","E":1,"T":1,"s":"ETHUSDT","U":1,"u":2,"pu":0,"b":[["100","1"]],"a":[]}"#,
    });
    assert_eq!(h.snapshot_requests(), snapshots, "unopened frames ignored");

    h.event(Event::WsOpened { socket });
    h.event(Event::WsOpened { socket });
    let frames = sent_on(&h, socket);
    assert_eq!(
        frames.len(),
        1,
        "one replay, even on a duplicate open: {frames:?}"
    );
    assert!(frames[0].contains("\"method\":\"SUBSCRIBE\""));
    assert!(frames[0].contains("ethusdt@depth"));
    assert!(!frames[0].contains("btcusdt@depth"));
}

#[test]
fn a_frame_at_the_idle_deadline_retires_the_feed_instead_of_publishing() {
    let mut h = Harness::new();
    let market = h.socket("/market/ws").unwrap();
    // The watchdog timer has not been delivered yet when this frame arrives.
    h.now += 20_000.0;
    h.message(
        "/market/ws",
        r#"[{"e":"24hrTicker","s":"BTCUSDT","c":"123","P":"1","v":"1","q":"1"}]"#,
    );
    assert_eq!(h.engine.store().tickers()[0].last, 100.0, "stale frame");
    assert!(h.closed.contains(&market));
    assert!(
        logged(&h, "Binance socket closed (idle timeout); reconnecting"),
        "{:?}",
        h.logs
    );
    h.advance(500.0);
    assert_ne!(
        h.socket("/market/ws"),
        Some(market),
        "the engine reconnects"
    );
}

#[test]
fn a_rejected_spot_user_data_subscription_retires_for_authentication_and_resubscribes() {
    let mut h = Harness::started(Options {
        variant: Variant::Spot,
        key: Some("api-key".into()),
        secret: Some("secret".into()),
        ..Options::default()
    });
    h.respond(
        "/api/v3/exchangeInfo",
        200,
        r#"{"symbols":[{"symbol":"BTCUSDT","status":"TRADING","baseAsset":"BTC","quoteAsset":"USDT","baseAssetPrecision":8,"quoteAssetPrecision":8,"filters":[{"filterType":"PRICE_FILTER","tickSize":"0.01"},{"filterType":"LOT_SIZE","stepSize":"0.00001","minQty":"0.00001","maxQty":"9000"}]}]}"#,
    );
    h.respond("/api/v3/ticker/24hr", 200, r#"[{"symbol":"BTCUSDT","lastPrice":"100","bidPrice":"99","askPrice":"101","priceChangePercent":"2","volume":"10","quoteVolume":"1000"}]"#);
    let private = h.socket("ws-api/v3").unwrap();
    h.event(Event::WsOpened { socket: private });
    assert!(sent_on(&h, private)[0].contains("\"id\":\"tealstreet-user-data-10\""));

    h.message(
        "ws-api/v3",
        r#"{"id":"tealstreet-user-data-10","status":401,"error":{"code":-2015,"msg":"Invalid API-key"}}"#,
    );
    assert!(h.closed.contains(&private));
    assert!(
        logged(&h, "Binance socket authentication failed; reconnecting"),
        "{:?}",
        h.logs
    );

    h.advance(500.0);
    let socket = h.socket("ws-api/v3").unwrap();
    assert_ne!(socket, private);
    h.event(Event::WsOpened { socket });
    let sent = sent_on(&h, socket);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(sent[0].contains("userDataStream.subscribe.signature"));
    assert!(sent[0].contains("\"id\":\"tealstreet-user-data-11\""));
}

/// A spot account whose private WS API socket has just sent its subscription.
fn spot_subscribing() -> (Harness, SocketId) {
    let mut h = Harness::started(Options {
        variant: Variant::Spot,
        key: Some("api-key".into()),
        secret: Some("secret".into()),
        ..Options::default()
    });
    h.respond(
        "/api/v3/exchangeInfo",
        200,
        r#"{"symbols":[{"symbol":"BTCUSDT","status":"TRADING","baseAsset":"BTC","quoteAsset":"USDT","baseAssetPrecision":8,"quoteAssetPrecision":8,"filters":[{"filterType":"PRICE_FILTER","tickSize":"0.01"},{"filterType":"LOT_SIZE","stepSize":"0.00001","minQty":"0.00001","maxQty":"9000"}]}]}"#,
    );
    h.respond("/api/v3/ticker/24hr", 200, r#"[{"symbol":"BTCUSDT","lastPrice":"100","bidPrice":"99","askPrice":"101","priceChangePercent":"2","volume":"10","quoteVolume":"1000"}]"#);
    let private = h.socket("ws-api/v3").unwrap();
    h.event(Event::WsOpened { socket: private });
    (h, private)
}

fn subscription_errors(h: &Harness) -> Vec<String> {
    h.errors
        .iter()
        .filter(|e| e.starts_with("Binance Spot user-data subscription"))
        .cloned()
        .collect()
}

const CLOCK_AHEAD: &str = r#""status":400,"error":{"code":-1021,"msg":"Timestamp for this request was 1000ms ahead of the server's time."}}"#;

/// TEALSTREET-NEXT-EFC: the error said only "rejected", hiding Binance's cause.
#[test]
fn a_rejected_spot_user_data_subscription_reports_the_venue_cause() {
    let rejected = |reply: &str| {
        let (mut h, private) = spot_subscribing();
        h.message("ws-api/v3", reply);
        assert!(h.closed.contains(&private), "{reply} must still retire");
        assert!(
            !h.has_request("/api/v3/time"),
            "{reply} is not a clock fault"
        );
        subscription_errors(&h)
    };
    assert_eq!(
        rejected(
            r#"{"id":"tealstreet-user-data-10","status":401,"error":{"code":-2015,"msg":"Invalid API-key, IP, or permissions for action."}}"#
        ),
        [
            "Binance Spot user-data subscription rejected: -2015 Invalid API-key, IP, or permissions for action."
        ]
    );
    // The caller's IP identifies the account holder; never forward it.
    assert_eq!(
        rejected(
            r#"{"id":"tealstreet-user-data-10","status":401,"error":{"code":-2015,"msg":"Invalid API-key, IP, or permissions for action, request ip: 203.0.113.7"}}"#
        ),
        [
            "Binance Spot user-data subscription rejected: -2015 Invalid API-key, IP, or permissions for action"
        ]
    );
    assert_eq!(
        rejected(r#"{"id":"tealstreet-user-data-10","status":503}"#),
        ["Binance Spot user-data subscription rejected: status 503 without a Binance error"]
    );
    assert_eq!(
        rejected(
            r#"{"id":"tealstreet-user-data-10","status":200,"result":{"subscriptionId":"wrong"}}"#
        ),
        ["Binance Spot user-data subscription rejected: status 200 without a subscription id"]
    );
}

/// A device waking from sleep signs with a drifted clock; one server-time read
/// and one resubscribe on the same socket recover without an error.
#[test]
fn a_spot_subscription_clock_rejection_resyncs_server_time_and_retries_once() {
    let (mut h, private) = spot_subscribing();
    h.message(
        "ws-api/v3",
        &format!(r#"{{"id":"tealstreet-user-data-10",{CLOCK_AHEAD}"#),
    );
    assert!(h.closed.is_empty(), "{:?}", h.logs);
    h.respond("/api/v3/time", 200, r#"{"serverTime":1700000000000}"#);
    let sent = sent_on(&h, private);
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert!(
        sent[1].contains("\"id\":\"tealstreet-user-data-11\""),
        "{sent:?}"
    );
    assert!(
        sent[1].contains("\"timestamp\":1700000000000,"),
        "{}",
        sent[1]
    );
    h.message(
        "ws-api/v3",
        r#"{"id":"tealstreet-user-data-11","status":200,"result":{"subscriptionId":0}}"#,
    );
    assert!(h.closed.is_empty());
    assert!(subscription_errors(&h).is_empty(), "{:?}", h.errors);
}

#[test]
fn a_repeated_spot_subscription_clock_rejection_retires_with_its_cause() {
    let (mut h, private) = spot_subscribing();
    h.message(
        "ws-api/v3",
        &format!(r#"{{"id":"tealstreet-user-data-10",{CLOCK_AHEAD}"#),
    );
    h.respond("/api/v3/time", 200, r#"{"serverTime":1700000000000}"#);
    h.message(
        "ws-api/v3",
        &format!(r#"{{"id":"tealstreet-user-data-11",{CLOCK_AHEAD}"#),
    );
    assert!(h.closed.contains(&private));
    assert!(!h.has_request("/api/v3/time"), "only one resync per socket");
    assert_eq!(
        subscription_errors(&h),
        [
            "Binance Spot user-data subscription rejected: -1021 Timestamp for this request was 1000ms ahead of the server's time."
        ]
    );
}

#[test]
fn a_failed_spot_server_time_read_retires_with_the_clock_rejection() {
    let (mut h, private) = spot_subscribing();
    h.message(
        "ws-api/v3",
        &format!(r#"{{"id":"tealstreet-user-data-10",{CLOCK_AHEAD}"#),
    );
    h.respond("/api/v3/time", 200, r#"{"serverTime":"soon"}"#);
    assert!(h.closed.contains(&private));
    assert_eq!(
        subscription_errors(&h),
        [
            "Binance Spot user-data subscription rejected: -1021 Timestamp for this request was 1000ms ahead of the server's time.; Binance server time was unreadable"
        ]
    );
}

/// The server-time failure text is Binance's or a proxy's, so it is scrubbed
/// like the WebSocket refusal it extends.
#[test]
fn a_refused_spot_server_time_read_scrubs_its_failure_text() {
    let (mut h, private) = spot_subscribing();
    h.message(
        "ws-api/v3",
        &format!(r#"{{"id":"tealstreet-user-data-10",{CLOCK_AHEAD}"#),
    );
    h.respond(
        "/api/v3/time",
        502,
        "upstream failed for https://api.binance.com/api/v3/time?signature=0f3a9c&apiKey=leaked",
    );
    assert!(h.closed.contains(&private));
    let errors = subscription_errors(&h);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        errors[0].contains("https://api.binance.com/api/v3/time?[redacted]"),
        "{errors:?}"
    );
    assert!(!errors[0].contains("leaked"), "{errors:?}");
    assert!(!errors[0].contains("0f3a9c"), "{errors:?}");
}

#[test]
fn public_data_only_streams_live_bid_and_ask() {
    let mut h = Harness::started(Options {
        public_data_only: true,
        ..Options::default()
    });
    h.respond("/fapi/v1/exchangeInfo", 200, support::EXCHANGE_INFO);
    h.respond("/fapi/v1/ticker/24hr", 200, support::DAILY);
    h.respond("/fapi/v1/ticker/bookTicker", 200, support::BOOK_TICKERS);
    h.respond("/fapi/v1/premiumIndex", 200, support::PREMIUM);
    let socket = h.socket("/public/ws").unwrap();
    h.event(Event::WsOpened { socket });
    assert!(
        h.sent
            .iter()
            .any(|(s, text)| *s == socket && text.contains("!bookTicker"))
    );
}

fn subscription_receipts(frame: &[u8]) -> Vec<(String, u32, f64)> {
    use safe_cex_engine::wire::{section, sections};
    let stats = sections(frame)
        .find(|(kind, _)| *kind == section::MESSAGE_HANDLER_STATS)
        .unwrap()
        .1;
    let strings = sections(frame)
        .find(|(kind, _)| *kind == section::STRINGS)
        .unwrap()
        .1;
    let count = u32::from_le_bytes(strings[..4].try_into().unwrap()) as usize;
    let text = |index: usize| {
        let start =
            u32::from_le_bytes(strings[4 + index * 4..8 + index * 4].try_into().unwrap()) as usize;
        let end =
            u32::from_le_bytes(strings[8 + index * 4..12 + index * 4].try_into().unwrap()) as usize;
        let base = 4 + (count + 1) * 4;
        std::str::from_utf8(&strings[base + start..base + end])
            .unwrap()
            .to_owned()
    };
    let rows: Vec<_> = stats[8..]
        .as_chunks::<24>()
        .0
        .iter()
        .map(|row| {
            (
                text(u32::from_le_bytes(row[4..8].try_into().unwrap()) as usize),
                u32::from_le_bytes(row[8..12].try_into().unwrap()),
                f64::from_le_bytes(row[16..24].try_into().unwrap()),
            )
        })
        .collect();
    assert_eq!(
        rows.len(),
        u32::from_le_bytes(stats[..4].try_into().unwrap()) as usize
    );
    rows
}

#[test]
fn subscription_receipt_observes_aggregate_and_portfolio_book_tickers() {
    for portfolio in [true, false] {
        let mut h = if portfolio {
            let mut h = Harness::started(Options {
                variant: Variant::PortfolioMargin,
                public_data_only: true,
                ..Options::default()
            });
            h.load_public();
            h
        } else {
            ready()
        };
        let key = "!bookTicker";
        let socket = h.socket("/public/ws").unwrap();
        assert!(
            h.sent
                .iter()
                .any(|(s, text)| *s == socket && text.contains(key))
        );
        h.event(Event::WsMessage {
            socket,
            text: r#"{"e":"bookTicker","s":"BTCUSDT","b":"98","a":"102"}"#,
        });
        assert_eq!(h.engine.store().tickers()[0].bid, 98.);
        let rows = subscription_receipts(h.engine.snapshot_frame(h.now + 1.));
        let book = rows.iter().find(|r| r.0.ends_with(key)).unwrap();
        let receipt = (book.1, book.2);
        let ticker = rows.iter().find(|r| r.0.ends_with("!ticker@arr")).unwrap();
        assert_eq!(ticker.1, 1);
        assert!(ticker.2.is_nan());
        assert_eq!(receipt, (3, 1.), "portfolio={portfolio}");
    }
}

/// AGT-175: only a PM symbol with an open book has its own real-time quote topic.
#[test]
fn portfolio_book_symbol_receipt_lands_on_its_own_quote_topic() {
    let mut h = Harness::started(Options {
        variant: Variant::PortfolioMargin,
        public_data_only: true,
        ..Options::default()
    });
    h.load_public();
    h.event(Event::Command(Command::SubscribeOrderBook {
        symbol: "BTCUSDT".into(),
    }));
    let socket = h.socket("/public/ws").unwrap();
    h.event(Event::WsMessage {
        socket,
        text: r#"{"e":"bookTicker","u":5,"s":"BTCUSDT","b":"98","a":"102"}"#,
    });
    let rows = subscription_receipts(h.engine.snapshot_frame(h.now + 1.));
    let symbol = rows
        .iter()
        .find(|r| r.0.ends_with("btcusdt@bookTicker"))
        .unwrap();
    assert_eq!((symbol.1, symbol.2), (3, 1.));
    let aggregate = rows.iter().find(|r| r.0.ends_with("!bookTicker")).unwrap();
    assert!(
        aggregate.2.is_nan(),
        "a book symbol's quote is its own topic"
    );
}

/// TEAL-192: Binance's WS API refuses `"timestamp":1700000000000.0` with -1100
/// "Illegal characters found in parameter 'timestamp'" (live, 2026-12-02).
#[test]
fn the_spot_user_data_subscription_sends_an_integer_timestamp() {
    let mut h = Harness::started(Options {
        variant: Variant::Spot,
        key: Some("api-key".into()),
        secret: Some("secret".into()),
        ..Options::default()
    });
    h.respond(
        "/api/v3/exchangeInfo",
        200,
        r#"{"symbols":[{"symbol":"BTCUSDT","status":"TRADING","baseAsset":"BTC","quoteAsset":"USDT","baseAssetPrecision":8,"quoteAssetPrecision":8,"filters":[{"filterType":"PRICE_FILTER","tickSize":"0.01"},{"filterType":"LOT_SIZE","stepSize":"0.00001","minQty":"0.00001","maxQty":"9000"}]}]}"#,
    );
    h.respond("/api/v3/ticker/24hr", 200, r#"[{"symbol":"BTCUSDT","lastPrice":"100","bidPrice":"99","askPrice":"101","priceChangePercent":"2","volume":"10","quoteVolume":"1000"}]"#);
    let private = h.socket("ws-api/v3").unwrap();
    h.event(Event::WsOpened { socket: private });
    let sent = sent_on(&h, private);
    let frame = sent
        .iter()
        .find(|text| text.contains("userDataStream.subscribe.signature"))
        .expect("subscription frame");
    let stamp = frame
        .split(r#""timestamp":"#)
        .nth(1)
        .and_then(|rest| rest.split([',', '}']).next())
        .expect("timestamp");
    assert!(stamp.bytes().all(|b| b.is_ascii_digit()), "{frame}");
}
