//! A frame-fed BingX engine: public contracts only, no sockets or account
//! reads, and writes that read the store and VENUE_STATE its data source sends.
use safe_cex_engine::model::{
    Limits, Market, MinMax, Order, OrderSide, OrderStatus, OrderType, PlaceOrderOpts, Precision,
};
use safe_cex_engine::{Action, Command, Engine, Event, HttpRequest, Notice, Response, Store};
use safe_cex_venue_bingx::Bingx;
mod support;

const MARKETS: &str = r#"{"code":0,"data":[{"symbol":"BTC-USDT","asset":"BTC","currency":"USDT","status":1,"quantityPrecision":4,"pricePrecision":1,"tradeMinLimit":"0.0001","maxLongLeverage":125}]}"#;
const ORDER_ID: &str = "8389765519993909000";

struct Harness {
    engine: Engine<Bingx>,
    now: f64,
    requests: Vec<HttpRequest>,
    sockets: usize,
    timers: Vec<safe_cex_engine::TimerId>,
    failed: Vec<(u32, String)>,
}

impl Harness {
    fn frame_fed() -> Self {
        let mut engine = support::engine(support::Options {
            key: Some("key".into()),
            secret: Some("secret".into()),
            ..Default::default()
        });
        engine.set_frame_fed().unwrap();
        let mut h = Self {
            engine,
            now: 1000.0,
            requests: Vec::new(),
            sockets: 0,
            timers: Vec::new(),
            failed: Vec::new(),
        };
        h.engine.start(h.now);
        h.collect();
        h
    }
    fn collect(&mut self) {
        for action in safe_cex_engine::test_support::prepared_actions(&mut self.engine, self.now) {
            match action {
                Action::Http(request) => self.requests.push(request),
                Action::WsConnect { .. } => self.sockets += 1,
                Action::SetTimer { timer, .. } => self.timers.push(timer),
                Action::Notice(Notice::CommandFailed { command, error }) => {
                    self.failed.push((command, error.legacy_text()))
                }
                _ => {}
            }
        }
    }
    fn event(&mut self, event: Event<'_>) {
        self.engine.handle(self.now, event);
        self.collect();
    }
    fn paths(&self) -> Vec<&str> {
        self.requests.iter().map(|r| r.url.as_str()).collect()
    }
    fn take(&mut self, path: &str) -> HttpRequest {
        let index = self
            .requests
            .iter()
            .position(|r| r.url.contains(path))
            .unwrap_or_else(|| panic!("missing {path}; have {:?}", self.paths()));
        self.requests.remove(index)
    }
    fn load(&mut self) {
        assert_eq!(self.requests.len(), 1, "only contracts: {:?}", self.paths());
        let contracts = self.take("/quote/contracts");
        self.event(Event::HttpResponse {
            request: contracts.id,
            response: Response {
                status: 200,
                headers: "",
                body: MARKETS,
            },
        });
        assert!(
            self.requests.is_empty(),
            "nothing after contracts: {:?}",
            self.paths()
        );
    }
    fn place(&mut self, command: u32) {
        let orders: Vec<PlaceOrderOpts> = serde_json::from_str(
            r#"[{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":0.01,"price":60000}]"#,
        )
        .unwrap();
        self.now += 1.;
        self.event(Event::Command(Command::PlaceOrders { command, orders }));
    }
}

fn put_str(out: &mut Vec<u8>, value: &str) {
    out.extend_from_slice(&(value.len() as u32).to_le_bytes());
    out.extend_from_slice(value.as_bytes());
}

/// A data source's snapshot: one open order and BingX's VENUE_STATE (version 2:
/// mode known, that order observed as a NEW one-way LIMIT).
fn source_frame() -> Vec<u8> {
    source_frame_with(false, true)
}

/// A one-way or hedged source snapshot, with or without its open order.
fn source_frame_with(hedged: bool, with_order: bool) -> Vec<u8> {
    source_frame_version(2, hedged, with_order)
}

fn source_frame_version(version: u8, hedged: bool, with_order: bool) -> Vec<u8> {
    let mut source = Store::default();
    source.set_hedged(hedged);
    source.set_markets(vec![Market {
        id: "BTC-USDT".into(),
        symbol: "BTCUSDT".into(),
        pretty_symbol: None,
        base: "BTC".into(),
        quote: "USDT".into(),
        active: true,
        precision: Precision {
            amount: 0.0001,
            price: 0.1,
        },
        limits: Limits {
            amount: MinMax {
                min: 0.0001,
                max: f64::INFINITY,
            },
            leverage: MinMax { min: 1., max: 125. },
            price: None,
        },
        contract_size: None,
        is_expiring: None,
        is_inverse: None,
        is_spot: None,
        is_perpetual: Some(true),
        is_read_only: None,
        isolated_only: None,
        reduce_only_market: false,
        taker_fee: None,
        maker_fee: None,
    }]);
    let orders = vec![Order {
        id: ORDER_ID.into(),
        parent_id: None,
        status: OrderStatus::Open,
        symbol: "BTCUSDT".into(),
        kind: OrderType::Limit,
        side: OrderSide::Buy,
        price: 59000.,
        amount: 0.2,
        filled: 0.,
        remaining: 0.2,
        reduce_only: false,
        close: None,
        client_order_id: None,
        time_in_force: Some(safe_cex_engine::model::TimeInForce::GoodTillCancel),
        last_update: 0.,
        trigger_type: None,
        take_profit: None,
        stop_loss: None,
        extra: None,
    }];
    source.set_orders(if with_order { orders } else { Vec::new() });
    let mut state = vec![version, 1];
    state.extend_from_slice(&u32::from(with_order).to_le_bytes());
    if with_order {
        for text in [ORDER_ID, "LIMIT", if hedged { "LONG" } else { "BOTH" }] {
            put_str(&mut state, text);
        }
        state.push(0);
        put_str(&mut state, "NEW");
        if version == 2 {
            put_str(&mut state, "");
        }
    }
    let pending = source.take_pending();
    let mut writer = safe_cex_engine::wire::FrameWriter::new(Vec::new(), 0.0);
    source.write(&pending, &mut writer);
    writer.venue_state(&state);
    writer.finish()
}

#[test]
fn a_v1_source_preserves_mode_and_ordinary_place_amend_and_cancel() {
    for hedged in [false, true] {
        for operation in ["place-empty", "place-row", "amend", "cancel"] {
            let mut h = Harness::frame_fed();
            h.load();
            h.engine
                .apply_frame(
                    h.now,
                    &source_frame_version(1, hedged, operation != "place-empty"),
                    true,
                )
                .unwrap();
            h.collect();
            assert_eq!(h.engine.store().hedged(), hedged);
            match operation {
                "amend" => h.event(Event::Command(Command::AmendOrder {
                    command: 40,
                    id: ORDER_ID.into(),
                    price: None,
                    amount: Some(0.3),
                })),
                "cancel" => h.event(Event::Command(Command::CancelOrders {
                    command: 40,
                    ids: vec![ORDER_ID.into()],
                })),
                _ => h.place(40),
            }
            assert!(h.failed.is_empty(), "{hedged}/{operation}: {:?}", h.failed);
            assert_eq!(h.requests.len(), 1, "{hedged}/{operation}: {:?}", h.paths());
            let write = &h.requests[0];
            let body: serde_json::Value =
                serde_json::from_str(write.body.as_deref().unwrap_or("{}")).unwrap();
            match operation {
                "amend" => {
                    assert!(write.url.ends_with("/trade/amend"));
                    let id = body["orderId"]
                        .as_str()
                        .map(str::to_owned)
                        .or_else(|| body["orderId"].as_u64().map(|id| id.to_string()));
                    assert_eq!(id.as_deref(), Some(ORDER_ID));
                    assert_eq!(body["quantity"].as_f64(), Some(0.3));
                }
                "cancel" => {
                    assert_eq!(write.method, safe_cex_engine::Method::Delete);
                    assert!(write.url.contains(ORDER_ID));
                }
                _ => {
                    assert_eq!(body["type"], "LIMIT");
                    assert_eq!(body["positionSide"], if hedged { "LONG" } else { "BOTH" });
                }
            }
        }
    }
}

#[test]
fn a_frame_fed_start_reads_only_public_contracts_and_opens_no_socket() {
    let mut h = Harness::frame_fed();
    h.load();
    assert!(h.engine.store().loaded().markets);
    assert_eq!(h.sockets, 0);
    for timer in std::mem::take(&mut h.timers) {
        h.now += 120_000.;
        h.event(Event::TimerFired { timer });
    }
    assert!(h.requests.is_empty(), "no polls: {:?}", h.paths());
}

#[test]
fn a_place_reads_an_unknown_mode_and_sends_only_itself_once_it_is_known() {
    let mut h = Harness::frame_fed();
    h.load();
    h.place(7);
    assert_eq!(h.requests.len(), 1, "{:?}", h.paths());
    let read = h.take("/positionSide/dual");
    h.event(Event::HttpFailed {
        request: read.id,
        error: "connection reset",
    });
    assert!(
        h.failed
            .iter()
            .any(|(command, text)| *command == 7 && text.contains("position mode")),
        "{:?}",
        h.failed
    );
    assert!(h.requests.is_empty());

    h.engine.apply_frame(h.now, &source_frame(), true).unwrap();
    h.collect();
    assert!(
        h.requests.is_empty(),
        "ingest reads nothing: {:?}",
        h.paths()
    );
    h.place(8);
    assert_eq!(h.requests.len(), 1, "{:?}", h.paths());
    let write = h.take("/openApi/swap/v2/trade/order");
    // An unknown outcome: no resend and no reconcile read; frames settle it.
    h.event(Event::HttpFailed {
        request: write.id,
        error: "connection reset",
    });
    for timer in std::mem::take(&mut h.timers) {
        h.now += 300_000.;
        h.event(Event::TimerFired { timer });
    }
    assert!(
        h.requests.is_empty(),
        "nothing after the write: {:?}",
        h.paths()
    );
}

#[test]
fn an_ingested_order_cancels_in_exactly_one_request() {
    let mut h = Harness::frame_fed();
    h.load();
    h.engine.apply_frame(h.now, &source_frame(), true).unwrap();
    h.collect();
    h.now += 1.;
    h.event(Event::Command(Command::CancelOrders {
        command: 9,
        ids: vec![ORDER_ID.into()],
    }));
    assert_eq!(h.requests.len(), 1, "{:?}", h.paths());
    assert!(h.requests[0].url.contains(ORDER_ID), "{:?}", h.paths());
}

fn switch_to_hedge(h: &mut Harness) {
    h.now += 1.;
    h.event(Event::Command(Command::SetPositionMode {
        command: 20,
        hedged: true,
        symbol: None,
    }));
    let write = h.take("/positionSide/dual");
    h.event(Event::HttpResponse {
        request: write.id,
        response: Response {
            status: 200,
            headers: "",
            body: r#"{"code":0,"msg":"","data":{}}"#,
        },
    });
    assert!(h.failed.is_empty(), "{:?}", h.failed);
    assert!(h.engine.store().hedged());
}

fn placed_side(h: &mut Harness, command: u32) -> String {
    h.place(command);
    assert_eq!(h.requests.len(), 1, "{:?}", h.paths());
    let write = h.take("/openApi/swap/v2/trade/order");
    format!("{} {}", write.url, write.body.unwrap_or_default())
}

#[test]
fn a_confirmed_position_mode_outlasts_a_stale_source_frame() {
    let mut h = Harness::frame_fed();
    h.load();
    h.engine
        .apply_frame(h.now, &source_frame_with(false, false), true)
        .unwrap();
    h.collect();
    switch_to_hedge(&mut h);

    h.now += 1.;
    h.engine
        .apply_frame(h.now, &source_frame_with(false, false), true)
        .unwrap();
    h.collect();
    assert!(h.engine.store().hedged(), "the stale frame kept the hedge");
    let sent = placed_side(&mut h, 21);
    assert!(sent.contains("LONG") && !sent.contains("BOTH"), "{sent}");
}

#[test]
fn a_source_frame_with_the_new_mode_releases_the_hold() {
    let mut h = Harness::frame_fed();
    h.load();
    h.engine
        .apply_frame(h.now, &source_frame_with(false, false), true)
        .unwrap();
    h.collect();
    switch_to_hedge(&mut h);

    h.now += 1.;
    h.engine
        .apply_frame(h.now, &source_frame_with(true, false), true)
        .unwrap();
    h.collect();
    assert!(h.engine.store().hedged());
    // Released: the source's next value applies again.
    h.now += 1.;
    h.engine
        .apply_frame(h.now, &source_frame_with(false, false), true)
        .unwrap();
    h.collect();
    assert!(!h.engine.store().hedged());
}

const SOURCE_REPLIES: [(&str, &str); 8] = [
    ("/quote/contracts", MARKETS),
    (
        "/quote/ticker",
        r#"{"code":0,"data":[{"symbol":"BTC-USDT","lastPrice":"60000","priceChangePercent":"1","volume":"12","quoteVolume":"720000"}]}"#,
    ),
    (
        "/quote/premiumIndex",
        r#"{"code":0,"data":[{"symbol":"BTC-USDT","markPrice":"60001","indexPrice":"60002","lastFundingRate":"0.01","nextFundingTime":1700000000000}]}"#,
    ),
    ("/user/auth/userDataStream", r#"{"listenKey":"key-one"}"#),
    (
        "/positionSide/dual",
        r#"{"code":0,"data":{"dualSidePosition":true}}"#,
    ),
    (
        "/user/positions",
        r#"{"code":0,"data":[{"symbol":"BTC-USDT","positionAmt":"0.1","positionSide":"LONG","avgPrice":"60000","unrealizedProfit":"10","leverage":20,"isolated":false,"liquidationPrice":50000,"initialMargin":"300"}]}"#,
    ),
    (
        "/user/balance",
        r#"{"code":0,"data":[{"asset":"USDT","balance":"1000","availableMargin":"950","usedMargin":"50","unrealizedProfit":"10"}]}"#,
    ),
    (
        "/trade/openOrders",
        r#"{"code":0,"data":{"orders":[{"orderId":8389765519993909000,"symbol":"BTC-USDT","type":"LIMIT","side":"BUY","status":"NEW","origQty":"0.2","executedQty":"0","price":"59000","positionSide":"LONG","timeInForce":"GTC","clientOrderId":"client"}]}}"#,
    ),
];

/// A real keyed, hedged BingX source, loaded through its own startup reads.
fn loaded_source(now: f64) -> (Engine<Bingx>, safe_cex_engine::SocketId) {
    let mut source = support::engine(support::Options {
        key: Some("key".into()),
        secret: Some("secret".into()),
        ..Default::default()
    });
    source.start(now);
    let mut private = None;
    let mut opened = false;
    loop {
        let actions = safe_cex_engine::test_support::prepared_actions(&mut source, now);
        let mut answered = false;
        for action in actions {
            match action {
                Action::Http(request) => {
                    let (_, body) = SOURCE_REPLIES
                        .iter()
                        .find(|(path, _)| request.url.contains(path))
                        .unwrap_or_else(|| panic!("unscripted source read {}", request.url));
                    source.handle(
                        now,
                        Event::HttpResponse {
                            request: request.id,
                            response: Response {
                                status: 200,
                                headers: "",
                                body,
                            },
                        },
                    );
                    answered = true;
                }
                Action::WsConnect { socket, url, .. } if url.contains("listenKey=") => {
                    private = Some(socket)
                }
                _ => {}
            }
        }
        if answered {
            continue;
        }
        match private {
            Some(socket) if !opened => {
                source.handle(now, Event::WsOpened { socket });
                opened = true;
            }
            _ => break,
        }
    }
    assert!(source.store().hedged() && source.store().order(ORDER_ID).is_some());
    (source, private.expect("private socket"))
}

#[test]
fn a_real_sources_frames_drive_one_request_writes() {
    let mut h = Harness::frame_fed();
    h.load();
    let (mut source, private) = loaded_source(h.now);
    let snapshot = source.snapshot_frame(h.now).to_vec();
    h.engine.apply_frame(h.now, &snapshot, true).unwrap();
    h.collect();
    assert!(
        h.requests.is_empty(),
        "ingest reads nothing: {:?}",
        h.paths()
    );
    assert!(h.engine.store().hedged());

    // A stream-only order reaches the frame-fed engine as a delta frame.
    let _ = source.take_frame(h.now);
    h.now += 1.;
    source.handle(
        h.now,
        Event::WsMessage {
            socket: private,
            text: r#"{"e":"ORDER_TRADE_UPDATE","E":1001,"o":{"i":77,"s":"BTC-USDT","o":"LIMIT","S":"SELL","X":"NEW","q":"0.1","z":"0","p":"61000","ps":"SHORT","f":"GTC"}}"#,
        },
    );
    let delta = source.take_frame(h.now).expect("delta").to_vec();
    h.engine.apply_frame(h.now, &delta, false).unwrap();
    h.collect();
    assert!(h.engine.store().order("77").is_some());

    let sent = placed_side(&mut h, 30);
    assert!(sent.contains("LONG") && !sent.contains("BOTH"), "{sent}");

    for (command, id) in [(31, ORDER_ID), (32, "77")] {
        h.now += 1.;
        h.event(Event::Command(Command::AmendOrder {
            command,
            id: id.into(),
            price: None,
            amount: Some(0.3),
        }));
        assert!(h.failed.is_empty(), "{:?}", h.failed);
        assert_eq!(h.requests.len(), 1, "{:?}", h.paths());
        let write = h.take("/trade/amend");
        let sent = format!("{} {}", write.url, write.body.unwrap_or_default());
        assert!(sent.contains(id), "{sent}");
        let body = format!(
            r#"{{"code":0,"data":{{"orderId":"{id}","symbol":"BTC-USDT","quantity":"0.3"}}}}"#
        );
        h.event(Event::HttpResponse {
            request: write.id,
            response: Response {
                status: 200,
                headers: "",
                body: &body,
            },
        });
        assert!(
            h.requests.is_empty(),
            "no read after the amend: {:?}",
            h.paths()
        );
    }

    h.now += 1.;
    h.event(Event::Command(Command::CancelOrders {
        command: 33,
        ids: vec![ORDER_ID.into()],
    }));
    assert_eq!(h.requests.len(), 1, "{:?}", h.paths());
    assert!(h.requests[0].url.contains(ORDER_ID), "{:?}", h.paths());
}

const RULES: &str = r#"{"code":0,"data":{"buyMinPrice":"0.5","buyMaxPrice":"1.5","sellMinPrice":"0.5","sellMaxPrice":"1.5"}}"#;

/// Answers the reference reads a page engine's price move asks for first.
fn answer_rules(h: &mut Harness) {
    while let Some(index) = h.requests.iter().position(|r| {
        ["/tradingRules", "/quote/premiumIndex", "/quote/ticker"]
            .iter()
            .any(|path| r.url.contains(path))
    }) {
        let read = h.requests.remove(index);
        let body = if read.url.contains("/tradingRules") {
            RULES
        } else if read.url.contains("/quote/ticker") {
            r#"{"code":0,"data":{"symbol":"BTC-USDT","lastPrice":"60000","priceChangePercent":"1","volume":"12","quoteVolume":"720000"}}"#
        } else if read.url.contains("symbol=") {
            r#"{"code":0,"data":{"symbol":"BTC-USDT","markPrice":"60001","indexPrice":"60002","lastFundingRate":"0.01","nextFundingTime":1700000000000}}"#
        } else {
            // The protective reference omits `symbol` to read BingX's list shape.
            r#"{"code":0,"data":[{"symbol":"BTC-USDT","markPrice":"60001","indexPrice":"60002","lastFundingRate":"0.01","nextFundingTime":1700000000000}]}"#
        };
        h.event(Event::HttpResponse {
            request: read.id,
            response: Response {
                status: 200,
                headers: "",
                body,
            },
        });
    }
}

/// Answers the source's reads from `SOURCE_REPLIES`, `open_orders` replacing its
/// open-orders reply, and counts its open-orders reads.
fn pump_source(source: &mut Engine<Bingx>, now: f64, open_orders: &str) -> usize {
    let mut reads = 0;
    loop {
        let mut answered = false;
        for action in safe_cex_engine::test_support::prepared_actions(source, now) {
            let Action::Http(request) = action else {
                continue;
            };
            let body = if request.url.contains("/trade/openOrders") {
                reads += 1;
                open_orders
            } else {
                SOURCE_REPLIES
                    .iter()
                    .find(|(path, _)| request.url.contains(path))
                    .unwrap_or_else(|| panic!("unscripted source read {}", request.url))
                    .1
            };
            source.handle(
                now,
                Event::HttpResponse {
                    request: request.id,
                    response: Response {
                        status: 200,
                        headers: "",
                        body,
                    },
                },
            );
            answered = true;
        }
        if !answered {
            return reads;
        }
    }
}

/// TEALSTREET-NEXT-F51: a streamed replacement has no REST proof that it carries
/// no TP/SL, so its price is fenced. Its data source reads open orders as soon as
/// the stream shows it rather than at the next poll, which the host may stretch
/// far past a user's retry, and the page engine can then move it again.
#[test]
fn a_streamed_replacement_is_read_back_before_the_next_poll() {
    let mut h = Harness::frame_fed();
    h.load();
    let (mut source, private) = loaded_source(h.now);
    let snapshot = source.snapshot_frame(h.now).to_vec();
    h.engine.apply_frame(h.now, &snapshot, true).unwrap();
    h.collect();
    let _ = source.take_frame(h.now);

    h.now += 1.;
    h.event(Event::Command(Command::AmendOrder {
        command: 40,
        id: ORDER_ID.into(),
        price: Some(59500.),
        amount: None,
    }));
    answer_rules(&mut h);
    assert!(h.failed.is_empty(), "{:?}", h.failed);
    let write = h.take("cancelReplace");
    h.event(Event::HttpResponse {
        request: write.id,
        response: Response {
            status: 200,
            headers: "",
            body: r#"{"code":0,"data":{"cancelOrderId":"8389765519993909000","cancelResult":"SUCCESS","newOrderResult":"SUCCESS","newOrderId":"900"}}"#,
        },
    });

    // The source streams the cancel and the replacement, then reads it back at once.
    h.now += 1.;
    for text in [
        r#"{"e":"ORDER_TRADE_UPDATE","E":1002,"o":{"i":8389765519993909000,"s":"BTC-USDT","o":"LIMIT","S":"BUY","X":"CANCELED","q":"0.2","z":"0","p":"59000","ps":"LONG","f":"GTC"}}"#,
        r#"{"e":"ORDER_TRADE_UPDATE","E":1003,"o":{"i":900,"s":"BTC-USDT","o":"LIMIT","S":"BUY","X":"NEW","q":"0.2","z":"0","p":"59500","ps":"LONG","f":"GTC"}}"#,
    ] {
        source.handle(
            h.now,
            Event::WsMessage {
                socket: private,
                text,
            },
        );
    }
    let reads = pump_source(
        &mut source,
        h.now,
        r#"{"code":0,"data":{"orders":[{"orderId":900,"symbol":"BTC-USDT","type":"LIMIT","side":"BUY","status":"NEW","origQty":"0.2","executedQty":"0","price":"59500","positionSide":"LONG","timeInForce":"GTC"}]}}"#,
    );
    assert_eq!(
        reads, 1,
        "one open-orders read for the streamed replacement"
    );
    let delta = source.take_frame(h.now).expect("delta").to_vec();
    h.engine.apply_frame(h.now, &delta, false).unwrap();
    h.collect();

    let failed = h.failed.len();
    h.now += 1.;
    h.event(Event::Command(Command::AmendOrder {
        command: 41,
        id: "900".into(),
        price: Some(59600.),
        amount: None,
    }));
    answer_rules(&mut h);
    assert_eq!(h.failed.len(), failed, "{:?}", h.failed);
    h.take("cancelReplace");
}

/// A row REST also cannot prove free of TP/SL stays fenced without another read:
/// the proof read runs once per newly fenced order, never in a loop.
#[test]
fn an_order_rest_cannot_prove_is_read_once() {
    let (mut source, private) = loaded_source(1000.);
    source.handle(
        1001.,
        Event::WsMessage {
            socket: private,
            text: r#"{"e":"ORDER_TRADE_UPDATE","E":1001,"o":{"i":901,"s":"BTC-USDT","o":"STOP_MARKET","S":"SELL","X":"NEW","q":"0.1","z":"0","p":"0","sp":"55000","ps":"LONG","wt":"INDEX_PRICE"}}"#,
        },
    );
    let unprovable = r#"{"code":0,"data":{"orders":[{"orderId":901,"symbol":"BTC-USDT","type":"STOP_MARKET","side":"SELL","status":"NEW","origQty":"0.1","executedQty":"0","price":"0","stopPrice":"55000","positionSide":"LONG","workingType":"INDEX_PRICE","positionID":7,"stopGuaranteed":"false"}]}}"#;
    assert_eq!(pump_source(&mut source, 1001., unprovable), 1);
    source.handle(
        1002.,
        Event::WsMessage {
            socket: private,
            text: r#"{"e":"ORDER_TRADE_UPDATE","E":1002,"o":{"i":901,"s":"BTC-USDT","o":"STOP_MARKET","S":"SELL","X":"NEW","q":"0.1","z":"0","p":"0","sp":"55000","ps":"LONG","wt":"INDEX_PRICE"}}"#,
        },
    );
    assert_eq!(pump_source(&mut source, 1002., unprovable), 0);
}

/// A full-position stop streams with quantity 0, which REST cannot prove free of
/// TP/SL either, so it waits for the poll instead of costing a read (the private
/// tape's final stop 2001).
#[test]
fn a_streamed_full_position_stop_costs_no_read() {
    let (mut source, private) = loaded_source(1000.);
    source.handle(
        1001.,
        Event::WsMessage {
            socket: private,
            text: r#"{"e":"ORDER_TRADE_UPDATE","E":1001,"o":{"i":"2001","s":"BTC-USDT","o":"STOP_MARKET","S":"SELL","X":"NEW","q":"0","p":"0","sp":"55000","cp":true,"z":"0","ps":"LONG","wt":"MARK_PRICE"}}"#,
        },
    );
    assert_eq!(pump_source(&mut source, 1001., SOURCE_REPLIES[7].1), 0);
    assert!(source.store().order("2001").is_some());
}

/// TEALSTREET-NEXT-F51 (eed6af88): a full-position stop (`closePosition`, quantity
/// 0) read over REST with BingX's always-present `positionID`/`stopGuaranteed`
/// must be movable from the page engine, not fenced as unconfirmed forever.
#[test]
fn a_rest_read_full_position_stop_can_move() {
    let mut h = Harness::frame_fed();
    h.load();
    let (mut source, private) = loaded_source(h.now);
    source.handle(
        h.now,
        Event::WsMessage {
            socket: private,
            text: r#"{"e":"ORDER_TRADE_UPDATE","E":1001,"o":{"i":77,"s":"BTC-USDT","o":"LIMIT","S":"SELL","X":"NEW","q":"0.1","z":"0","p":"61000","ps":"SHORT","f":"GTC"}}"#,
        },
    );
    let reads = pump_source(
        &mut source,
        h.now,
        r#"{"code":0,"data":{"orders":[{"orderId":77,"symbol":"BTC-USDT","type":"LIMIT","side":"SELL","status":"NEW","origQty":"0.1","executedQty":"0","price":"61000","positionSide":"SHORT","timeInForce":"GTC"},{"orderId":901,"symbol":"BTC-USDT","side":"SELL","positionSide":"LONG","type":"STOP_MARKET","origQty":"0","price":"0","executedQty":"0","avgPrice":"0","stopPrice":"55000","status":"NEW","time":1000,"updateTime":1000,"clientOrderId":"","workingType":"MARK_PRICE","closePosition":true,"reduceOnly":false,"positionID":0,"stopGuaranteed":"false","takeProfit":{"type":"","quantity":0,"stopPrice":0,"price":0,"workingType":""},"stopLoss":{"type":"","quantity":0,"stopPrice":0,"price":0,"workingType":""}}]}}"#,
    );
    let snapshot = source.snapshot_frame(h.now).to_vec();
    h.engine.apply_frame(h.now, &snapshot, true).unwrap();
    h.collect();
    assert!(h.engine.store().order("901").is_some());

    h.now += 1.;
    h.event(Event::Command(Command::AmendOrder {
        command: 50,
        id: "901".into(),
        price: Some(56000.),
        amount: None,
    }));
    answer_rules(&mut h);
    assert!(h.failed.is_empty(), "{:?}", h.failed);
    let cancel = h.take("/trade/order");
    assert!(cancel.url.contains("901"), "{}", cancel.url);
    h.event(Event::HttpResponse {
        request: cancel.id,
        response: Response {
            status: 200,
            headers: "",
            body: r#"{"code":0,"data":{"order":{"orderId":"901","symbol":"BTC-USDT","side":"SELL","positionSide":"LONG","type":"STOP_MARKET","executedQty":"0","status":"CANCELLED"}}}"#,
        },
    });
    assert!(h.failed.is_empty(), "{:?}", h.failed);
    let place = h.take("/trade/order");
    let sent = format!("{} {}", place.url, place.body.unwrap_or_default());
    assert!(
        sent.contains("closePosition=true") || sent.contains("\"closePosition\":\"true\""),
        "{sent}"
    );
    // BingX swap requires quantity beside closePosition: the held LONG 0.1.
    assert!(sent.contains("\"quantity\":0.1"), "{sent}");
    assert!(
        sent.contains("stopPrice") && sent.contains("56000"),
        "{sent}"
    );
    // EK1: this pinned the replayed `stopGuaranteed: "false"`. A disabled guarantee is
    // BingX's default, placement never sends it, and its replay drew 109400.
    assert!(!sent.contains("stopGuaranteed"), "{sent}");
    // A provable stop costs no second read on its first REST sighting.
    assert_eq!(reads, 1);
}

/// A sent JSON body without the two fields signing adds, so an extra or missing
/// parameter fails the comparison.
fn unsigned_body(request: &HttpRequest) -> serde_json::Value {
    let mut body: serde_json::Value =
        serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
    let fields = body.as_object_mut().unwrap();
    assert!(fields.remove("timestamp").is_some());
    assert!(fields.remove("signature").is_some());
    body
}

fn take_profit_body(stop_price: u32) -> serde_json::Value {
    serde_json::json!({
        "closePosition":"true", "positionSide":"LONG", "quantity":0.1, "side":"SELL",
        "stopPrice":stop_price, "symbol":"BTC-USDT", "type":"TAKE_PROFIT_MARKET",
        "workingType":"MARK_PRICE",
    })
}

/// TEALSTREET-NEXT-EK1: a full-position take profit read over REST with BingX's
/// `stopGuaranteed: false` moved by cancel then place. The replacement sends only
/// what placement sends (no disabled guarantee flag), and a definite refusal of it
/// puts the original back once, at its old trigger.
#[test]
fn a_refused_take_profit_replacement_restores_the_original() {
    const TP_ROW: &str = r#"{"orderId":905,"symbol":"BTC-USDT","side":"SELL","positionSide":"LONG","type":"TAKE_PROFIT_MARKET","origQty":"0","price":"0","executedQty":"0","avgPrice":"0","stopPrice":"65000","status":"NEW","time":1000,"updateTime":1000,"clientOrderId":"","workingType":"MARK_PRICE","closePosition":true,"reduceOnly":false,"positionID":0,"stopGuaranteed":false,"takeProfit":{"type":"","quantity":0,"stopPrice":0,"price":0,"workingType":"","stopGuaranteed":""},"stopLoss":{"type":"","quantity":0,"stopPrice":0,"price":0,"workingType":"","stopGuaranteed":""}}"#;
    const REFUSED: &str = r#"{"code":109400,"msg":"Invalid parameters, err:The request you constructed does not meet the requirements."}"#;
    for restore_refused in [false, true] {
        let mut h = Harness::frame_fed();
        h.load();
        let (mut source, private) = loaded_source(h.now);
        source.handle(
            h.now,
            Event::WsMessage {
                socket: private,
                text: r#"{"e":"ORDER_TRADE_UPDATE","E":1001,"o":{"i":77,"s":"BTC-USDT","o":"LIMIT","S":"SELL","X":"NEW","q":"0.1","z":"0","p":"61000","ps":"SHORT","f":"GTC"}}"#,
            },
        );
        pump_source(
            &mut source,
            h.now,
            &format!(
                r#"{{"code":0,"data":{{"orders":[{{"orderId":77,"symbol":"BTC-USDT","type":"LIMIT","side":"SELL","status":"NEW","origQty":"0.1","executedQty":"0","price":"61000","positionSide":"SHORT","timeInForce":"GTC"}},{TP_ROW}]}}}}"#
            ),
        );
        let snapshot = source.snapshot_frame(h.now).to_vec();
        h.engine.apply_frame(h.now, &snapshot, true).unwrap();
        h.collect();
        assert!(h.engine.store().order("905").is_some());

        h.now += 1.;
        h.event(Event::Command(Command::AmendOrder {
            command: 51,
            id: "905".into(),
            price: Some(66000.),
            amount: None,
        }));
        answer_rules(&mut h);
        assert!(h.failed.is_empty(), "{:?}", h.failed);
        let cancel = h.take("/trade/order");
        h.event(Event::HttpResponse {
            request: cancel.id,
            response: Response {
                status: 200,
                headers: "",
                body: r#"{"code":0,"data":{"order":{"orderId":"905","symbol":"BTC-USDT","side":"SELL","positionSide":"LONG","type":"TAKE_PROFIT_MARKET","executedQty":"0","status":"CANCELLED"}}}"#,
            },
        });
        assert!(h.failed.is_empty(), "{:?}", h.failed);
        let place = h.take("/trade/order");
        // Exactly placement's set, and no disabled guarantee flag.
        assert_eq!(unsigned_body(&place), take_profit_body(66000));
        h.event(Event::HttpResponse {
            request: place.id,
            response: Response {
                status: 200,
                headers: "",
                body: REFUSED,
            },
        });
        assert!(
            h.failed.is_empty(),
            "settled before the put-back: {:?}",
            h.failed
        );
        let restore = h.take("/trade/order");
        assert_eq!(unsigned_body(&restore), take_profit_body(65000));
        h.event(Event::HttpResponse {
            request: restore.id,
            response: Response {
                status: 200,
                headers: "",
                body: if restore_refused {
                    REFUSED
                } else {
                    r#"{"code":0,"data":{"order":{"orderId":"906","symbol":"BTC-USDT","side":"SELL","type":"TAKE_PROFIT_MARKET","status":"NEW"}}}"#
                },
            },
        });
        assert!(h.requests.is_empty(), "{:?}", h.paths());
        let (_, error) = h
            .failed
            .iter()
            .find(|(id, _)| *id == 51)
            .unwrap_or_else(|| panic!("no outcome: {:?}", h.failed));
        if restore_refused {
            assert!(
                error.contains("unprotected") && error.contains("putting it back failed too"),
                "{error}"
            );
        } else {
            assert!(
                error.contains("Your BTCUSDT take profit is unchanged: its replacement was refused, so the old take profit was put back as a new order")
                    && error.contains("109400"),
                "{error}"
            );
        }
    }
}
