use safe_cex_engine::{Action, Command, Engine, Event, HttpRequest, Response, SocketId, Venue};
use safe_cex_venue_derive::{Derive, Options};
const NOW: f64 = 1_796_221_963_877.;
const MARKET: &str = r#"{"instrument_type":"perp","instrument_name":"ETH-PERP","is_active":true,"tick_size":"0.01","minimum_amount":"0.1","maximum_amount":"10000","amount_step":"0.001","maker_fee_rate":"0.0001","taker_fee_rate":"0.0003","base_fee":"0.01","base_currency":"ETH","quote_currency":"USDC","perp_details":{"srm_perp_margin_requirements":{"im_perp_req":"0.066","max_leverage":"15.15"}},"base_asset_address":"0xAf65752C4643E25C02F693f9D4FE19cF23a095E3","base_asset_sub_id":"0"}"#;
struct Harness {
    e: Engine<Derive>,
    now: f64,
    actions: Vec<Action>,
    requests: Vec<HttpRequest>,
}
impl Harness {
    fn new() -> Self {
        Self::with_options(false)
    }
    fn with_options(enable_option_markets: bool) -> Self {
        let mut e = safe_cex_engine::test_support::seeded_engine(Derive::new(Options {
            public_data_only: true,
            enable_option_markets,
            ..Default::default()
        }));
        e.start(NOW);
        let mut h = Self {
            e,
            now: NOW,
            actions: vec![],
            requests: vec![],
        };
        h.collect();
        h
    }
    fn collect(&mut self) {
        for a in safe_cex_engine::test_support::prepared_actions(&mut self.e, self.now) {
            match a {
                Action::Http(r) => self.requests.push(r),
                a => self.actions.push(a),
            }
        }
    }
    fn reply(&mut self, needle: &str, body: &str) -> HttpRequest {
        let i = self
            .requests
            .iter()
            .position(|r| r.url.contains(needle))
            .unwrap_or_else(|| {
                let notices: Vec<_> = self
                    .actions
                    .iter()
                    .filter_map(|action| match action {
                        Action::Notice(notice) => Some(notice),
                        _ => None,
                    })
                    .collect();
                panic!("no request matching {needle}, notices {notices:?}");
            });
        let request = self.requests.remove(i);
        self.e.handle(
            self.now,
            Event::HttpResponse {
                request: request.id,
                response: Response {
                    status: 200,
                    headers: "",
                    body,
                },
            },
        );
        self.collect();
        request
    }
    fn seed(&mut self) -> SocketId {
        let body = format!(
            r#"{{"result":{{"instruments":[{MARKET}],"pagination":{{"count":1,"num_pages":1}}}}}}"#
        );
        self.reply("get_all_instruments", &body);
        self.reply("get_tickers", r#"{"result":{"tickers":{"ETH-PERP":{"t":1796221963877,"b":"1669.57","a":"1669.58","M":"1669","f":"0.0000125","stats":{"p":"-0.018"}}}}}"#);
        let socket = self
            .actions
            .iter()
            .find_map(|a| {
                if let Action::WsConnect { socket, .. } = a {
                    Some(*socket)
                } else {
                    None
                }
            })
            .unwrap();
        self.e.handle(self.now, Event::WsOpened { socket });
        self.collect();
        socket
    }
    fn command(&mut self, command: Command) {
        self.e.handle(self.now, Event::Command(command));
        self.collect();
    }
    fn ws(&mut self, socket: SocketId, text: &str) {
        self.e.handle(self.now, Event::WsMessage { socket, text });
        self.collect();
    }
    fn sent(&self) -> Vec<&str> {
        self.actions
            .iter()
            .filter_map(|a| {
                if let Action::WsSend { text, .. } = a {
                    Some(text.as_str())
                } else {
                    None
                }
            })
            .collect()
    }
}
#[test]
fn seed_subscribe_and_ordered_books() {
    let mut h = Harness::new();
    let socket = h.seed();
    assert_eq!(h.e.store().markets()[0].symbol, "ETHUSDC");
    assert_eq!(h.e.store().ticker("ETHUSDC").unwrap().mark, 1669.);
    assert_eq!(
        h.sent(),
        [r#"{"id":1,"method":"subscribe","params":{"channels":["ticker_slim.ETH-PERP.1000"]}}"#]
    );
    h.command(Command::SubscribeOrderBook {
        symbol: "ETHUSDC".into(),
    });
    assert_eq!(
        h.sent()[1],
        r#"{"id":2,"method":"subscribe","params":{"channels":["orderbook.ETH-PERP.1.100"]}}"#
    );
    h.ws(socket, r#"{"method":"subscription","params":{"channel":"orderbook.ETH-PERP.1.100","data":{"publish_id":2,"bids":[["100","3"]],"asks":[["101","4"]]}}}"#);
    h.ws(socket, r#"{"method":"subscription","params":{"channel":"orderbook.ETH-PERP.1.100","data":{"publish_id":1,"bids":[["99","3"]],"asks":[]}}}"#);
    assert_eq!(h.e.venue().book("ETHUSDC").unwrap().best_bid(), Some(100.));
    h.ws(socket, "ping");
    assert_eq!(h.sent().last(), Some(&"pong"));
}
#[test]
fn candle_window_period_and_seconds() {
    use safe_cex_engine::{Notice, model::Interval};
    let mut h = Harness::new();
    h.seed();
    h.command(Command::FetchCandles {
        command: 23,
        symbol: "ETHUSDC".into(),
        interval: Interval::M1,
        limit: Some(2),
        from_ms: None,
        to_ms: Some(1_796_220_000_000.),
    });
    let req = h.reply("get_tradingview_chart_data", r#"{"result":[{"open_price":"2","high_price":"3","low_price":"1","close_price":"2","volume_contracts":"4","timestamp":1796219940},{"open_price":"1","high_price":"2","low_price":"1","close_price":"1","volume_contracts":"3","timestamp":1796219880}]}"#);
    assert_eq!(
        req.body.as_deref(),
        Some(
            r#"{"instrument_name":"ETH-PERP","start_timestamp":1796219880,"end_timestamp":1796220000,"period":"60"}"#
        )
    );
    let result = h
        .actions
        .iter()
        .find_map(|action| match action {
            Action::Notice(Notice::CommandDone {
                command: 23,
                result,
            }) => Some(result),
            _ => None,
        })
        .unwrap();
    let rows: Vec<serde_json::Value> = serde_json::from_str(result).unwrap();
    assert_eq!(rows[0]["timestamp"], 1796219880.);
    assert_eq!(rows[1]["timestamp"], 1796219940.);
    h.command(Command::FetchCandles {
        command: 24,
        symbol: "ETHUSDC".into(),
        interval: Interval::M3,
        limit: None,
        from_ms: None,
        to_ms: None,
    });
    assert!(h.requests.is_empty());
    assert!(
        h.actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 24, .. })))
    );
}
#[test]
fn duplicate_catalogue_refuses_seed() {
    let mut h = Harness::new();
    let body = format!(
        r#"{{"result":{{"instruments":[{MARKET},{MARKET}],"pagination":{{"count":2,"num_pages":1}}}}}}"#
    );
    h.reply("get_all_instruments", &body);
    assert!(!h.e.store().loaded().markets);
    assert!(
        !h.actions
            .iter()
            .any(|a| matches!(a, Action::WsConnect { .. }))
    );
}

#[test]
fn book_listeners_share_a_subscription_and_last_leave_unsubscribes() {
    let mut h = Harness::new();
    h.seed();
    for _ in 0..2 {
        h.command(Command::SubscribeOrderBook {
            symbol: "ETHUSDC".into(),
        });
    }
    assert_eq!(h.sent().len(), 2);
    h.command(Command::UnsubscribeOrderBook {
        symbol: "ETHUSDC".into(),
    });
    assert_eq!(h.sent().len(), 2);
    h.command(Command::UnsubscribeOrderBook {
        symbol: "ETHUSDC".into(),
    });
    assert_eq!(
        h.sent()[2],
        r#"{"id":3,"method":"unsubscribe","params":{"channels":["orderbook.ETH-PERP.1.100"]}}"#
    );
}

#[test]
fn book_listener_before_markets_subscribes_on_open() {
    let mut h = Harness::new();
    h.command(Command::SubscribeOrderBook {
        symbol: "ETHUSDC".into(),
    });
    h.seed();
    assert_eq!(
        h.sent(),
        [
            r#"{"id":1,"method":"subscribe","params":{"channels":["ticker_slim.ETH-PERP.1000"]}}"#,
            r#"{"id":2,"method":"subscribe","params":{"channels":["orderbook.ETH-PERP.1.100"]}}"#,
        ]
    );
    h.command(Command::SubscribeOrderBook {
        symbol: "BTCUSDC".into(),
    });
    assert_eq!(h.sent().len(), 2);
}

fn option_tape() -> serde_json::Value {
    serde_json::from_str(include_str!("fixtures/mainnet-options.json")).unwrap()
}

fn result(h: &Harness, id: u32) -> serde_json::Value {
    h.actions
        .iter()
        .find_map(|action| match action {
            Action::Notice(safe_cex_engine::Notice::CommandDone { command, result })
                if *command == id =>
            {
                Some(serde_json::from_str(result).unwrap())
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing completion {id}"))
}

/// This fixture holds JS-number outputs. Compare numeric values across the two JSON encoders.
fn assert_parity(actual: &serde_json::Value, expected: &serde_json::Value) {
    use serde_json::Value;
    match (actual, expected) {
        (Value::Number(a), Value::Number(b)) => assert_eq!(a.as_f64(), b.as_f64()),
        (Value::Array(a), Value::Array(b)) => {
            assert_eq!(a.len(), b.len());
            a.iter().zip(b).for_each(|(a, b)| assert_parity(a, b));
        }
        (Value::Object(a), Value::Object(b)) => {
            assert_eq!(a.len(), b.len(), "{a:?} vs {b:?}");
            for (key, value) in a {
                assert_parity(value, &b[key]);
            }
        }
        _ => assert_eq!(actual, expected),
    }
}

#[test]
fn replays_mainnet_catalogue_chain_and_slim_option_ticker() {
    use serde_json::{Value, json};
    let tape = option_tape();
    let mut h = Harness::with_options(true);
    let socket = h.seed();
    assert!(h.e.capabilities().options.unwrap().chain);
    assert_eq!(h.e.store().markets().len(), 1);
    assert_eq!(
        h.sent().len(),
        1,
        "the catalogue never subscribes all options"
    );
    let instruments = tape["instruments"].as_array().unwrap();
    let page = |rows: &[Value]| {
        json!({
        "result": { "instruments": rows, "pagination": { "count": instruments.len(), "num_pages": 2 } }
    }).to_string()
    };
    h.now += 251.;
    let first = h.reply("get_all_instruments", &page(&instruments[..2]));
    assert_eq!(
        serde_json::from_str::<Value>(first.body.as_ref().unwrap()).unwrap(),
        json!({
            "instrument_type": "option", "expired": false, "page": 1, "page_size": 1000
        })
    );
    assert_eq!(
        h.e.store().markets().len(),
        1,
        "partial listings never publish"
    );
    h.now += 251.;
    h.collect();
    let second = h.reply("get_all_instruments", &page(&instruments[2..]));
    assert_eq!(
        serde_json::from_str::<Value>(second.body.as_ref().unwrap()).unwrap()["page"],
        2
    );
    assert_eq!(h.e.store().markets().len(), instruments.len() + 1);
    assert_eq!(h.sent().len(), 1);

    h.command(Command::FetchOptionChains { command: 30 });
    let chains = result(&h, 30);
    assert_eq!(chains[0]["chain"], "BTC-USD");
    assert_eq!(chains[1]["chain"], "ETH-USD");
    assert_eq!(chains[1]["expiries"].as_array().unwrap().len(), 2);
    assert_eq!(chains[2]["chain"], "ZEC-USD@3");

    for (index, (label, snapshot)) in tape["snapshots"].as_object().unwrap().iter().enumerate() {
        let (asset, date) = label.split_once(':').unwrap();
        let expected = &tape["expected"]["snapshots"][label];
        let command = 40 + index as u32;
        let query = serde_json::from_value(json!({
            "underlying": asset, "expiry": expected[0]["market"]["option"]["expiry"],
        }))
        .unwrap();
        h.now += 251.;
        h.command(Command::FetchOptionChain { command, query });
        let request = h.reply("get_tickers", &snapshot.to_string());
        assert_eq!(
            serde_json::from_str::<Value>(request.body.as_ref().unwrap()).unwrap(),
            json!({
                "instrument_type": "option", "currency": asset, "expiry_date": date,
            })
        );
        assert_parity(&result(&h, command), expected);
    }

    let symbol = tape["expected"]["ticker"]["symbol"].as_str().unwrap();
    h.command(Command::SetTickerSymbols {
        symbols: vec![symbol.into(), "unlisted".into()],
    });
    assert_eq!(h.sent().len(), 2);
    assert!(h.sent()[1].contains(&format!("ticker_slim.{symbol}.1000")));
    h.ws(socket, &tape["notification"].to_string());
    let mut quote = serde_json::to_value(h.e.store().ticker(symbol).unwrap()).unwrap();
    quote["option"] = serde_json::to_value(h.e.store().option_ticker(symbol).unwrap()).unwrap();
    assert_parity(&quote, &tape["expected"]["ticker"]);

    let snapshot = h.e.snapshot_frame_owned(h.now);
    let wire = safe_cex_engine::wire::sections(&snapshot)
        .find_map(|(kind, body)| {
            (kind == safe_cex_engine::wire::section::OPTION_TICKERS).then_some(body)
        })
        .expect("option quote follows the ticker baseline");
    assert_eq!(wire.len(), 128);
    assert_eq!(u32::from_le_bytes(wire[..4].try_into().unwrap()), 1);
    assert_eq!(u32::from_le_bytes(wire[4..8].try_into().unwrap()), 1);
    assert_eq!(
        f64::from_le_bytes(wire[16..24].try_into().unwrap()),
        1.21541
    );

    let mut update = tape["notification"].clone();
    update["params"]["data"]["instrument_ticker"]["option_pricing"]["i"] = json!("0.92");
    h.ws(socket, &update.to_string());
    assert_eq!(
        h.e.store().option_ticker(symbol).unwrap().mark_iv,
        Some(0.92)
    );
    h.command(Command::SetTickerSymbols { symbols: vec![] });
    assert!(h.sent().last().unwrap().contains("\"unsubscribe\""));
    assert_eq!(h.e.store().ticker("ETHUSDC").unwrap().mark, 1669.);
}

#[test]
fn no_options_is_a_successful_empty_listing() {
    let mut h = Harness::with_options(true);
    h.seed();
    h.reply(
        "get_all_instruments",
        r#"{"error":{"code":12001,"message":"Instrument not found"}}"#,
    );
    h.command(Command::FetchOptionChains { command: 20 });
    assert_eq!(result(&h, 20), serde_json::json!([]));
    assert!(h.requests.is_empty());
}

#[test]
fn a_failed_option_catalogue_still_publishes_the_public_account_state() {
    let mut h = Harness::with_options(true);
    h.seed();
    assert!(!h.e.store().loaded().balance);
    h.now += 251.;
    h.collect();
    h.reply(
        "get_all_instruments",
        r#"{"error":{"code":-32603,"message":"Internal error"}}"#,
    );
    let loaded = h.e.store().loaded();
    assert!(loaded.balance && loaded.orders && loaded.positions);
    assert_eq!(h.e.store().markets().len(), 1);
}

/// `[row, flags]` of every ticker receipt in the next frame.
fn receipts(e: &mut Engine<Derive>) -> Vec<(u32, u32)> {
    let Some(frame) = e.take_frame(NOW) else {
        return Vec::new();
    };
    safe_cex_engine::wire::sections(frame)
        .filter(|(kind, _)| *kind == safe_cex_engine::wire::section::TICKER_RECEIPTS)
        .flat_map(|(_, bytes)| bytes.as_chunks::<8>().0)
        .map(|row| {
            let word = |at: usize| u32::from_le_bytes(row[at..at + 4].try_into().unwrap());
            (word(0), word(4))
        })
        .collect()
}

#[test]
fn the_mark_shown_as_last_is_never_receipted_as_a_trade() {
    let mut h = Harness::new();
    let socket = h.seed();
    h.command(Command::SetTickerReceipts {
        symbols: vec!["ETHUSDC".into()],
    });
    receipts(&mut h.e);
    h.ws(socket, r#"{"method":"subscription","params":{"channel":"ticker_slim.ETH-PERP.1000","data":{"instrument_ticker":{"M":"1700"}}}}"#);
    assert_eq!(h.e.store().ticker("ETHUSDC").unwrap().last, 1700.);
    assert_eq!(receipts(&mut h.e), [(0, 2)]);
}
