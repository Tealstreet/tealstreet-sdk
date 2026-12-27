use safe_cex_engine::{Action, Command, Engine, Event, HttpRequest, Response, SocketId, Venue};
use safe_cex_venue_derive::{Derive, Options};
const NOW: f64 = 1_796_221_963_877.;
const MARKET: &str = r#"{"instrument_type":"perp","instrument_name":"ETH-PERP","is_active":true,"tick_size":"0.01","minimum_amount":"0.1","maximum_amount":"10000","amount_step":"0.001","maker_fee_rate":"0.0001","taker_fee_rate":"0.0003","base_fee":"0.01","base_currency":"ETH","quote_currency":"USDC","perp_details":{"srm_perp_margin_requirements":{"im_perp_req":"0.066","max_leverage":"15.15"}},"base_asset_address":"0xAf65752C4643E25C02F693f9D4FE19cF23a095E3","base_asset_sub_id":"0"}"#;
struct Harness {
    e: Engine<Derive>,
    actions: Vec<Action>,
    requests: Vec<HttpRequest>,
}
impl Harness {
    fn new() -> Self {
        let mut e = safe_cex_engine::test_support::seeded_engine(Derive::new(Options {
            public_data_only: true,
            ..Default::default()
        }));
        e.start(NOW);
        let mut h = Self {
            e,
            actions: vec![],
            requests: vec![],
        };
        h.collect();
        h
    }
    fn collect(&mut self) {
        for a in safe_cex_engine::test_support::prepared_actions(&mut self.e, NOW) {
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
            .unwrap();
        let request = self.requests.remove(i);
        self.e.handle(
            NOW,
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
        self.e.handle(NOW, Event::WsOpened { socket });
        self.collect();
        socket
    }
    fn command(&mut self, command: Command) {
        self.e.handle(NOW, Event::Command(command));
        self.collect();
    }
    fn ws(&mut self, socket: SocketId, text: &str) {
        self.e.handle(NOW, Event::WsMessage { socket, text });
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
