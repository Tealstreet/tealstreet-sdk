// Rule 5 (Sam, 2026-11-20): display wording only; outcome and no-retry checks stay.
//! Native request contract from the official Aster V3 New Order, Cancel Order,
//! Change Initial Leverage and STP examples. Synthetic credentials only.
use safe_cex_engine::builder_fee::BuilderFee;
use safe_cex_engine::model::*;
use safe_cex_engine::{Action, Command, Engine, Event, HttpRequest, Method, Notice, Response};
mod support;
use safe_cex_venue_asterdex::AsterDex;
use serde_json::json;
use support::Options;

struct Harness {
    engine: Engine<AsterDex>,
    requests: Vec<HttpRequest>,
    sent_requests: usize,
    sent_writes: usize,
    writes: Vec<(Method, String)>,
    done: Vec<(u32, Result<String, String>)>,
    failures: Vec<(u32, safe_cex_engine::VenueError)>,
    events: Vec<safe_cex_engine::log::LogEvent>,
}
static V3_WALLET: std::sync::Mutex<()> = std::sync::Mutex::new(());
thread_local! {
    static WALLET_HELD: std::cell::RefCell<Option<std::sync::MutexGuard<'static, ()>>> =
        const { std::cell::RefCell::new(None) };
}
/// V3 nonces come from one process-wide sequence per wallet, so parallel tests on the
/// shared fixture wallet would stale each other's nonces. A test's thread takes the
/// lock once (a test may build several harnesses) and releases it when the test ends.
fn hold_v3_wallet() {
    WALLET_HELD.with(|held| {
        held.borrow_mut().get_or_insert_with(|| {
            V3_WALLET
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        });
    });
}
impl Harness {
    fn new() -> Self {
        Self::options(Options {
            key: Some("synthetic-key".into()),
            secret: Some("synthetic-secret".into()),
            ..Options::default()
        })
    }
    fn options(options: Options) -> Self {
        if options.application_id.is_some() {
            hold_v3_wallet();
        }
        let mut engine = support::engine(options);
        engine.store_mut().set_markets(vec![Market {
            id: "BTCUSDT".into(),
            symbol: "BTCUSDT".into(),
            pretty_symbol: None,
            base: "BTC".into(),
            quote: "USDT".into(),
            active: true,
            precision: Precision {
                price: 0.1,
                amount: 0.001,
            },
            limits: Limits {
                amount: MinMax {
                    min: 0.001,
                    max: 2.0,
                },
                leverage: MinMax {
                    min: 1.0,
                    max: 125.0,
                },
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
        Self {
            engine,
            requests: Vec::new(),
            sent_requests: 0,
            sent_writes: 0,
            writes: Vec::new(),
            done: Vec::new(),
            failures: Vec::new(),
            events: Vec::new(),
        }
    }
    fn collect(&mut self) {
        for action in support::drain(&mut self.engine, 1700000000000.0).into_iter() {
            match action {
                Action::Http(request) => {
                    self.sent_requests += 1;
                    self.sent_writes += usize::from(request.method != Method::Get);
                    if request.method != Method::Get {
                        self.writes.push((request.method, request.url.clone()));
                    }
                    self.requests.push(request);
                }
                Action::Notice(Notice::Event(event)) => self.events.push(event),
                Action::Notice(Notice::CommandDone { command, result }) => {
                    self.done.push((command, Ok(result)))
                }
                Action::Notice(Notice::CommandFailed { command, error }) => {
                    self.done.push((command, Err(error.legacy_text())));
                    self.failures.push((command, error));
                }
                _ => {}
            }
        }
        if let Some(index) = self.requests.iter().position(|r| r.url.ends_with("/time")) {
            let request = self.requests.remove(index);
            self.engine.handle(
                1700000000000.0,
                Event::HttpResponse {
                    request: request.id,
                    response: Response {
                        status: 200,
                        headers: "",
                        body: r#"{"serverTime":1700000000000}"#,
                    },
                },
            );
            self.collect();
        }
    }
    fn command(&mut self, command: Command) {
        self.engine.handle(1700000000000.0, Event::Command(command));
        self.collect();
    }
    fn take(&mut self, method: Method) -> HttpRequest {
        let index = self
            .requests
            .iter()
            .position(|r| r.method == method && r.url.contains("/order?"))
            .unwrap_or_else(|| panic!("missingorder: {:?}", self.requests));
        self.requests.remove(index)
    }
    /// The by-symbol cancel that follows a symbol's row cancels, answered as Aster does.
    fn sweep(&mut self, symbol: &str) {
        let index = self
            .requests
            .iter()
            .position(|r| r.method == Method::Delete && r.url.contains("/allOpenOrders?"))
            .unwrap_or_else(|| panic!("missing allOpenOrders: {:?}", self.requests));
        let request = self.requests.remove(index);
        assert!(
            request.url.contains(&format!("symbol={symbol}&")),
            "{}",
            request.url
        );
        self.reply(
            request,
            r#"{"code":"200","msg":"The operation of cancel all open order is done."}"#,
        );
    }
    fn reply(&mut self, request: HttpRequest, body: &str) {
        self.reply_status(request, 200, body);
    }
    fn reply_status(&mut self, request: HttpRequest, status: u16, body: &str) {
        self.engine.handle(
            1700000000000.0,
            Event::HttpResponse {
                request: request.id,
                response: Response {
                    status,
                    headers: "",
                    body,
                },
            },
        );
        self.collect();
    }
    /// Starts the venue on `info` as its exchangeInfo, settling the one-way mode read.
    fn load(&mut self, info: &str) {
        self.engine.start(1700000000000.0);
        self.collect();
        for (path, body) in [
            ("/exchangeInfo", info),
            ("/positionSide/dual", r#"{"dualSidePosition":false}"#),
        ] {
            let index = self
                .requests
                .iter()
                .position(|r| r.url.contains(path))
                .unwrap_or_else(|| panic!("missing {path}: {:?}", self.requests));
            let request = self.requests.remove(index);
            self.reply(request, body);
        }
    }
    fn native_stop(&mut self) {
        if !self.requests.iter().any(|r| r.url.contains("/openOrders")) {
            self.load(r#"{"symbols":[{"symbol":"BTCUSDT","status":"TRADING","baseAsset":"BTC","quoteAsset":"USDT","pricePrecision":1,"quantityPrecision":3,"filters":[{"filterType":"PRICE_FILTER","tickSize":"0.1"},{"filterType":"LOT_SIZE","stepSize":"0.001","minQty":"0.001","maxQty":"2"}]}]}"#);
        }
        let i = self
            .requests
            .iter()
            .position(|r| r.url.contains("/openOrders"))
            .unwrap();
        let read = self.requests.remove(i);
        self.reply(read, r#"[{"orderId":283194212,"symbol":"BTCUSDT","type":"STOP_MARKET","side":"SELL","price":"0","stopPrice":"9300","origQty":"1","executedQty":"0","reduceOnly":true,"closePosition":false,"workingType":"CONTRACT_PRICE","priceProtect":false,"status":"NEW","timeInForce":"GTX"}]"#);
        self.engine.store_mut().set_tickers(vec![Ticker {
            symbol: "BTCUSDT".into(),
            last: 10000.0,
            mark: 10000.0,
            ..Ticker::default()
        }]);
    }
    fn place(&mut self, order: serde_json::Value) {
        self.command(Command::PlaceOrders {
            command: 1,
            orders: vec![serde_json::from_value(order).unwrap()],
        });
    }
    fn result(&self, id: u32) -> &Result<String, String> {
        &self
            .done
            .iter()
            .find(|(command, _)| *command == id)
            .unwrap()
            .1
    }
}
/// Aster's Query Order answer for a plain limit.
fn gone_row(id: &str, status: &str, executed: &str) -> String {
    format!(
        r#"{{"orderId":{id},"symbol":"BTCUSDT","status":"{status}","clientOrderId":"plain{id}","price":"9300","origQty":"1","executedQty":"{executed}","type":"LIMIT","side":"SELL"}}"#
    )
}
fn limit() -> serde_json::Value {
    json!({"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1.2344,"price":9300.04})
}
fn order(id: &str, kind: OrderType) -> Order {
    Order {
        id: id.into(),
        parent_id: None,
        status: OrderStatus::Open,
        symbol: "BTCUSDT".into(),
        kind,
        side: OrderSide::Sell,
        price: 9300.0,
        amount: 1.0,
        filled: 0.0,
        remaining: 1.0,
        reduce_only: true,
        close: None,
        // Aster rows always carry a clientOrderId (22 venue-generated characters).
        // Without one, a cancel whose reply omits it can't rule out a bracket link
        // and names possible legs (TEAL-181, Codex FINDINGS at b27ba96e).
        client_order_id: Some(format!("plain{id}")),
        time_in_force: Some(TimeInForce::PostOnly),
        last_update: 0.0,
        trigger_type: Some(StopTriggerType::LastPrice),
        take_profit: None,
        stop_loss: None,
        extra: None,
    }
}

#[test]
fn documented_regular_payload_and_nested_or_large_ack_ids() {
    let mut h = Harness::new();
    h.place(limit());
    let request = h.take(Method::Post);
    assert!(request.url.contains("/fapi/v1/order?symbol=BTCUSDT&side=BUY&type=LIMIT&quantity=1.234&timeInForce=GTC&price=9300"),"{}",request.url);
    assert!(!request.url.contains("positionSide"));
    assert!(!request.url.contains("builder="));
    assert!(request.body.is_none());
    h.reply(request, r#"{"data":{"orderId":"9007199254740993"}}"#);
    assert_eq!(h.result(1).as_ref().unwrap(), "[\"9007199254740993\"]");
}
#[test]
fn bracket_splits_regular_first_then_sequential_conditional_children() {
    let mut h = Harness::new();
    let mut opts = limit();
    opts["amount"] = json!(5.001);
    opts["stopLoss"] = json!(9000.09);
    opts["takeProfit"] = json!(9500.09);
    h.place(opts);
    for (index, amount) in ["2", "2", "1.001"].into_iter().enumerate() {
        let request = h.take(Method::Post);
        assert!(request.url.contains(&format!("quantity={amount}&")));
        assert!(request.url.contains("type=LIMIT"));
        h.reply(request, &format!(r#"{{"orderId":{}}}"#, index + 1));
    }
    let sl = h.take(Method::Post);
    assert!(sl.url.contains("side=SELL&type=STOP_MARKET&quantity=5.001&reduceOnly=true&stopPrice=9000.1&workingType=MARK_PRICE"),"{}",sl.url);
    h.reply(sl, r#"{"orderId":4}"#);
    let tp = h.take(Method::Post);
    assert!(tp.url.contains("type=TAKE_PROFIT_MARKET&quantity=5.001&reduceOnly=true&stopPrice=9500.1&workingType=CONTRACT_PRICE"),"{}",tp.url);
    h.reply(tp, r#"{"orderId":5}"#);
    assert_eq!(
        h.result(1).as_ref().unwrap(),
        "[\"1\",\"2\",\"3\",\"4\",\"5\"]"
    );
}
#[test]
fn full_close_conditional_has_no_quantity_reduce_only_or_tif() {
    let mut h = Harness::new();
    h.engine.store_mut().set_hedged(true);
    h.place(json!({"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":0,"triggerPrice":9300.04,"reduceOnly":true}));
    let request = h.take(Method::Post);
    assert!(
        request
            .url
            .contains("positionSide=LONG&closePosition=true&stopPrice=9300&workingType=MARK_PRICE")
    );
    for forbidden in ["quantity=", "reduceOnly=", "timeInForce="] {
        assert!(!request.url.contains(forbidden));
    }
}
#[test]
fn caller_id_anywhere_rejects_entire_batch_before_write() {
    let mut h = Harness::new();
    let mut second = limit();
    second["clientOrderId"] = json!("caller");
    h.command(Command::PlaceOrders {
        command: 1,
        orders: vec![
            serde_json::from_value(limit()).unwrap(),
            serde_json::from_value(second).unwrap(),
        ],
    });
    assert!(h.requests.is_empty());
    assert!(h.result(1).is_err());
}
#[test]
fn bybit_execution_controls_reject_entire_batch_before_clock_or_order_write() {
    for version in [
        safe_cex_venue_asterdex::sign::Version::V1,
        safe_cex_venue_asterdex::sign::Version::V3,
    ] {
        for (field, value) in [
            ("bybitBbo", json!({"sideType":"Queue","level":1})),
            ("bybitSlippageToleranceTicks", json!(1)),
            ("bybitSlippageToleranceTicks", json!(0)),
        ] {
            // V3 setup accepts only a hex wallet key.
            let secret = match version {
                safe_cex_venue_asterdex::sign::Version::V1 => "synthetic-secret".into(),
                safe_cex_venue_asterdex::sign::Version::V3 => "01".repeat(32),
            };
            let mut h = Harness::options(Options {
                api_version: Some(version),
                key: Some("synthetic-key".into()),
                secret: Some(secret),
                ..Options::default()
            });
            let mut second = limit();
            second[field] = value;
            h.command(Command::PlaceOrders {
                command: 1,
                orders: vec![
                    serde_json::from_value(limit()).unwrap(),
                    serde_json::from_value(second).unwrap(),
                ],
            });
            assert!(h.requests.is_empty(), "{version:?} {field}");
            assert!(
                h.result(1)
                    .as_ref()
                    .unwrap_err()
                    .contains("not supported by AsterDEX"),
                "{version:?} {field}"
            );
        }
    }
}

#[test]
fn trailing_and_v1_stp_fail_before_write() {
    for value in [
        json!({"symbol":"BTCUSDT","type":"trailing_stop_market","side":"sell","amount":1,"price":9000}),
        json!({"symbol":"BTCUSDT","type":"market","side":"buy","amount":1,"stpMode":"EXPIRE_TAKER"}),
    ] {
        let mut h = Harness::new();
        h.place(value);
        assert!(h.requests.is_empty());
        assert!(h.result(1).is_err());
    }
    let mut h = Harness::new();
    h.command(Command::FetchStpMode { command: 2 });
    assert!(h.requests.is_empty());
    assert!(h.result(2).is_err());
}
#[test]
fn a_refused_order_returns_the_accepted_ids_like_legacy_ts() {
    let mut h = Harness::new();
    h.command(Command::PlaceOrders {
        command: 1,
        orders: vec![
            serde_json::from_value(limit()).unwrap(),
            serde_json::from_value(limit()).unwrap(),
        ],
    });
    let first = h.take(Method::Post);
    h.reply(first, r#"{"code":-2010,"msg":"insufficient margin"}"#);
    let second = h.take(Method::Post);
    h.reply(second, r#"{"orderId":22542179}"#);
    assert_eq!(h.result(1).as_ref().unwrap(), "[\"22542179\"]");
}
/// The fill's own frame took the row before Aster's "unknown order": its symbol, kept from
/// when the cancel was sent, still lets the status prove the fill.
#[test]
fn a_gone_order_whose_row_already_left_is_still_read() {
    let mut h = Harness::new();
    h.engine
        .store_mut()
        .set_orders(vec![order("283194212", OrderType::Limit)]);
    h.command(Command::CancelOrders {
        command: 1,
        ids: vec!["283194212".into()],
    });
    let cancel = h.take(Method::Delete);
    h.engine.store_mut().remove_orders(&["283194212"]);
    h.reply(cancel, r#"{"code":-2011,"msg":"Unknown order sent."}"#);
    let read = h.take(Method::Get);
    assert!(read.url.contains("symbol=BTCUSDT&orderId=283194212"));
    h.reply(read, &gone_row("283194212", "FILLED", "1"));
    assert_eq!(
        h.failures[0].1.cause_code,
        Some(safe_cex_engine::ErrorCause::OrderGone)
    );
}
#[test]
fn cancel_unknown_does_not_replace_filled_status() {
    let mut h = Harness::new();
    h.engine
        .store_mut()
        .set_orders(vec![order("283194212", OrderType::Limit)]);
    h.command(Command::CancelOrders {
        command: 1,
        ids: vec!["283194212".into()],
    });
    let cancel = h.take(Method::Delete);
    assert!(cancel.url.contains("symbol=BTCUSDT&orderId=283194212"));
    h.engine
        .store_mut()
        .set_order_status("283194212", OrderStatus::Closed);
    h.reply(cancel, r#"{"code":-2011,"msg":"Unknown order sent."}"#);
    assert!(h.done.is_empty(), "held until the order's status");
    let read = h.take(Method::Get);
    assert!(read.url.contains("symbol=BTCUSDT&orderId=283194212"));
    h.reply(read, &gone_row("283194212", "FILLED", "1"));
    let (_, error) = &h.failures[0];
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Rejected));
    assert_eq!(
        error.cause_code,
        Some(safe_cex_engine::ErrorCause::OrderGone)
    );
    assert_eq!(
        h.engine.store().order("283194212").unwrap().status,
        OrderStatus::Closed
    );
}
/// Several gone orders are read one after another; the command says cancelled only for all
/// proven cancelled, and one it can't read leaves it unknown.
#[test]
fn gone_orders_are_read_one_at_a_time_and_never_assumed_cancelled() {
    for (second, ok) in [("CANCELED", true), ("FILLED", false), ("NEW", false)] {
        let mut h = Harness::new();
        h.engine.store_mut().set_orders(vec![
            order("1", OrderType::Limit),
            order("2", OrderType::Limit),
        ]);
        h.command(Command::CancelOrders {
            command: 1,
            ids: vec!["1".into(), "2".into()],
        });
        for _ in 0..2 {
            let cancel = h.take(Method::Delete);
            h.reply(cancel, r#"{"code":-2011,"msg":"Unknown order sent."}"#);
        }
        for (id, status) in [("1", "CANCELED"), ("2", second)] {
            let read = h.take(Method::Get);
            assert!(read.url.contains(&format!("orderId={id}&")), "{}", read.url);
            assert!(!h.requests.iter().any(|r| r.url.contains("/order?")));
            h.reply(read, &gone_row(id, status, "0"));
        }
        if ok {
            assert!(h.result(1).is_ok());
        } else if second == "FILLED" {
            let (_, error) = &h.failures[0];
            assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
            assert!(
                error.message.contains("already filled"),
                "{}",
                error.message
            );
        } else {
            assert!(h.done.is_empty(), "asked again inside the bound");
        }
    }
}
#[test]
fn an_accepted_cancel_whose_row_says_filled_is_not_a_cancel() {
    let mut h = Harness::new();
    h.engine
        .store_mut()
        .set_orders(vec![order("1", OrderType::Limit)]);
    h.command(Command::CancelOrders {
        command: 1,
        ids: vec!["1".into()],
    });
    let cancel = h.take(Method::Delete);
    h.reply(cancel, &gone_row("1", "FILLED", "1"));
    let (_, error) = &h.failures[0];
    assert_eq!(
        error.cause_code,
        Some(safe_cex_engine::ErrorCause::OrderGone)
    );
    assert!(!h.requests.iter().any(|r| r.url.contains("/order?")));
}
#[test]
fn a_stop_edit_that_finds_its_stop_gone_places_nothing_and_reads_nothing() {
    let mut h = Harness::new();
    h.native_stop();
    h.command(Command::AmendOrder {
        command: 1,
        id: "283194212".into(),
        price: Some(9200.04),
        amount: Some(0.3),
    });
    let cancel = h.take(Method::Delete);
    h.reply(cancel, r#"{"code":-2011,"msg":"Unknown order sent."}"#);
    assert!(h.result(1).is_err());
    assert!(!h.requests.iter().any(|r| r.url.contains("/order?")));
}
#[test]
fn amend_uses_cancel_then_post_preserving_trigger_basis_and_tif() {
    let mut h = Harness::new();
    h.native_stop();
    h.command(Command::AmendOrder {
        command: 1,
        id: "283194212".into(),
        price: Some(9200.04),
        amount: Some(0.3),
    });
    let cancel = h.take(Method::Delete);
    assert!(
        !h.requests
            .iter()
            .any(|r| r.method == Method::Post && r.url.contains("/order?"))
    );
    h.reply(cancel, r#"{"orderId":283194212,"status":"CANCELED"}"#);
    let place = h.take(Method::Post);
    assert!(place.url.contains(
        "type=STOP_MARKET&quantity=0.3&reduceOnly=true&stopPrice=9200&workingType=CONTRACT_PRICE"
    ));
    assert!(!place.url.contains("timeInForce"));
    h.reply(place, r#"{"orderId":283194213}"#);
    assert!(h.result(1).is_ok());
}
#[test]
fn invalid_amend_does_not_cancel_live_order_and_failed_cancel_never_replaces() {
    let mut h = Harness::new();
    h.native_stop();
    h.command(Command::AmendOrder {
        command: 1,
        id: "283194212".into(),
        price: Some(-1.0),
        amount: None,
    });
    assert!(!h.requests.iter().any(|r| r.url.contains("/order?")));
    assert!(h.result(1).is_err());
    h.command(Command::AmendOrder {
        command: 2,
        id: "283194212".into(),
        price: Some(9200.0),
        amount: None,
    });
    let cancel = h.take(Method::Delete);
    h.reply(cancel, r#"{"code":-2015,"msg":"Invalid API-key"}"#);
    assert!(
        !h.requests
            .iter()
            .any(|r| r.method == Method::Post && r.url.contains("/order?"))
    );
    assert!(h.result(2).is_err());
}
#[test]
fn native_settings_requests_round_and_clamp_leverage() {
    let mut h = Harness::new();
    h.command(Command::SetLeverage {
        command: 1,
        symbol: "BTCUSDT".into(),
        leverage: 125.6,
        side: None,
    });
    let request = h.requests.remove(0);
    assert!(
        request
            .url
            .contains("/leverage?symbol=BTCUSDT&leverage=125&")
    );
    h.reply(
        request,
        r#"{"leverage":125,"maxNotionalValue":"1000000","symbol":"BTCUSDT"}"#,
    );
    assert_eq!(h.engine.store().setting("BTCUSDT").unwrap().leverage, 125.0);
    h.command(Command::SetMarginType {
        command: 2,
        symbol: "BTCUSDT".into(),
        isolated: true,
    });
    let request = h.requests.remove(0);
    assert!(request.url.contains("marginType=ISOLATED"));
    h.reply(request, r#"{"code":200,"msg":"success"}"#);
    assert_eq!(
        h.engine.store().setting("BTCUSDT").unwrap().margin_type,
        Some(MarginType::Isolated)
    );
    h.command(Command::SetPositionMode {
        command: 3,
        hedged: true,
        symbol: None,
    });
    let request = h.requests.remove(0);
    assert!(request.url.contains("dualSidePosition=true"));
    h.reply(request, r#"{"code":200,"msg":"success"}"#);
    assert!(h.engine.store().hedged());
}

fn v3_options() -> Options {
    Options {
        key: Some("0x7E5F4552091A69125d5DfCb7b8C2659029395Bdf".into()),
        secret: Some("0000000000000000000000000000000000000000000000000000000000000001".into()),
        application_id: Some("0x1111111111111111111111111111111111111111".into()),
        builder_fee_rate_maker: Some("0.0002000".into()),
        builder_fee_rate_taker: Some("0.0003".into()),
        ..Options::default()
    }
}

#[test]
fn v3_slider_orders_sign_the_final_wire_query() {
    for (symbol, lot, tick) in [("HYPEUSDT", 0.01, 0.001), ("ZECUSDT", 0.001, 0.01)] {
        let mut harness = Harness::options(v3_options());
        let mut market = harness.engine.store().market("BTCUSDT").unwrap().clone();
        market.id = symbol.into();
        market.symbol = symbol.into();
        market.precision = Precision {
            amount: lot,
            price: tick,
        };
        market.limits.amount.max = 6000.0;
        harness.engine.store_mut().set_markets(vec![market]);
        for percent in 1..=100 {
            harness.place(json!({
                "symbol": symbol, "type": "limit", "side": "buy",
                "amount": 10.86 * f64::from(percent) / 100.0,
                "price": 57.054 + f64::from(percent) * 0.00001,
                "reduceOnly": percent % 2 == 0,
            }));
            let request = harness.take(Method::Post);
            assert!(request.body.is_none());
            let wire = request.url.split_once('?').unwrap().1;
            let (message, signature) = wire.rsplit_once("&signature=").unwrap();
            assert!(!message.contains([' ', '+', '#', '%']));
            let typed: alloy_dyn_abi::TypedData = serde_json::from_value(json!({
                "types": {
                    "EIP712Domain": [
                        {"name":"name","type":"string"},
                        {"name":"version","type":"string"},
                        {"name":"chainId","type":"uint256"},
                        {"name":"verifyingContract","type":"address"}
                    ],
                    "Message": [{"name":"msg","type":"string"}]
                },
                "primaryType":"Message",
                "domain": {"name":"AsterSignTransaction","version":"1","chainId":1666,
                    "verifyingContract":"0x0000000000000000000000000000000000000000"},
                "message":{"msg":message}
            }))
            .unwrap();
            let signature: Vec<u8> = signature
                .strip_prefix("0x")
                .unwrap()
                .as_bytes()
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
                .collect();
            assert!(
                safe_cex_crypto::ethereum::signed_by(
                    typed.eip712_signing_hash().unwrap().as_slice(),
                    &signature,
                    "0x7E5F4552091A69125d5DfCb7b8C2659029395Bdf"
                ),
                "{symbol} slider {percent}: {message}"
            );
            harness.reply(request, &format!(r#"{{"orderId":{percent}}}"#));
        }
    }
}

#[test]
fn v3_builder_maker_taker_brackets_and_per_order_stp_are_exact_decimals() {
    let mut h = Harness::options(v3_options());
    let mut opts = limit();
    opts["timeInForce"] = json!("PostOnly");
    opts["stpMode"] = json!("EXPIRE_BOTH");
    opts["stopLoss"] = json!(9000);
    h.place(opts);
    let entry = h.take(Method::Post);
    assert!(entry.url.contains("/fapi/v3/order?symbol=BTCUSDT&side=BUY&type=LIMIT&stpMode=EXPIRE_BOTH&builder=0x79a52a6658c23cF7e7Fe4fE43Ff91c5195Eb86Ca&feeRate=0.0002&quantity=1.234&timeInForce=GTX&price=9300"), "{}", entry.url);
    h.reply(entry, r#"{"orderId":1}"#);
    let bracket = h.take(Method::Post);
    assert!(bracket.url.contains("type=STOP_MARKET&builder=0x79a52a6658c23cF7e7Fe4fE43Ff91c5195Eb86Ca&feeRate=0.0003&quantity=1.234&reduceOnly=true"), "{}", bracket.url);
    assert!(!bracket.url.contains("stpMode="));
}

#[test]
fn builder_zero_rate_omits_attribution_and_testnet_placeholder_disables_it() {
    let mut options = v3_options();
    options.builder_fee_rate_maker = Some("0".into());
    let mut h = Harness::options(options);
    let mut opts = limit();
    opts["timeInForce"] = json!("PostOnly");
    h.place(opts);
    let request = h.take(Method::Post);
    assert!(!request.url.contains("builder="));
    assert!(!request.url.contains("feeRate="));
    let mut options = v3_options();
    options.testnet = true;
    let mut h = Harness::options(options);
    h.place(limit());
    assert!(!h.take(Method::Post).url.contains("builder="));
}

/// Off case: `v3_builder_maker_taker_brackets_and_per_order_stp_are_exact_decimals`.
#[test]
fn builder_fee_exempt_omits_builder_and_fee_rate_on_entry_and_bracket() {
    let mut options = v3_options();
    options.skip_builder_fee = true;
    // An exempt account never validates the fee config it does not send.
    options.builder_fee_rate_taker = Some("1e-4".into());
    let mut h = Harness::options(options);
    let mut opts = limit();
    opts["timeInForce"] = json!("PostOnly");
    opts["stopLoss"] = json!(9000);
    h.place(opts);
    let entry = h.take(Method::Post);
    assert!(entry.url.contains("/fapi/v3/order?"), "{}", entry.url);
    assert!(!entry.url.contains("builder="), "{}", entry.url);
    assert!(!entry.url.contains("feeRate="), "{}", entry.url);
    h.reply(entry, r#"{"orderId":1}"#);
    let bracket = h.take(Method::Post);
    assert!(bracket.url.contains("type=STOP_MARKET"), "{}", bracket.url);
    assert!(!bracket.url.contains("builder="), "{}", bracket.url);
    assert!(!bracket.url.contains("feeRate="), "{}", bracket.url);
}

/// The entry and its stop, for one maker order with a stop loss.
fn entry_and_bracket(h: &mut Harness) -> [String; 2] {
    let mut opts = limit();
    opts["timeInForce"] = json!("PostOnly");
    opts["stopLoss"] = json!(9000);
    h.place(opts);
    let entry = h.take(Method::Post);
    let url = entry.url.clone();
    h.reply(entry, r#"{"orderId":1}"#);
    [url, h.take(Method::Post).url]
}

#[test]
fn a_traders_own_rate_replaces_the_configured_rates_on_entry_and_bracket() {
    for (rate, sent) in [
        (1, "0.000001"),
        (25, "0.000025"),
        (100, "0.0001"),
        (250, "0.00025"),
        (1_000, "0.001"),
    ] {
        let mut options = v3_options();
        options.builder_fee = BuilderFee::Rate(rate);
        for url in entry_and_bracket(&mut Harness::options(options)) {
            assert!(
                url.contains(&format!(
                    "&builder=0x79a52a6658c23cF7e7Fe4fE43Ff91c5195Eb86Ca&feeRate={sent}&"
                )),
                "{url}"
            );
        }
    }
}

#[test]
fn a_zero_or_unknown_rate_omits_the_builder_until_a_rate_arrives() {
    for fee in [BuilderFee::Unknown, BuilderFee::Rate(0)] {
        let mut options = v3_options();
        options.builder_fee = fee;
        let mut h = Harness::options(options);
        for url in entry_and_bracket(&mut h) {
            assert!(!url.contains("builder="), "{url}");
            assert!(!url.contains("feeRate="), "{url}");
        }
        let mut options = v3_options();
        options.builder_fee = fee;
        let mut h = Harness::options(options);
        h.command(Command::SetBuilderFee {
            fee: BuilderFee::Rate(200),
        });
        h.command(Command::SetBuilderFee {
            fee: BuilderFee::Unknown,
        });
        for url in entry_and_bracket(&mut h) {
            assert!(url.contains("&feeRate=0.0002&"), "{url}");
        }
    }
}

#[test]
fn invalid_v3_builder_config_fails_before_any_order() {
    for rate in [
        "0.001000000000000001",
        "1e-4",
        "-0.1",
        "0.0000000000000000001",
    ] {
        let mut options = v3_options();
        options.builder_fee_rate_taker = Some(rate.into());
        let mut h = Harness::options(options);
        h.place(limit());
        assert!(h.requests.is_empty(), "{rate}");
        assert!(h.result(1).is_err());
    }
}

#[test]
fn documented_stp_account_read_and_write_use_v3_endpoint() {
    let mut h = Harness::options(v3_options());
    h.command(Command::FetchStpMode { command: 1 });
    let read = h.requests.remove(0);
    assert_eq!(read.method, Method::Get);
    assert!(read.url.contains("/fapi/v3/stpMode?"));
    h.reply(read, r#"{"stpMode":"EXPIRE_TAKER"}"#);
    assert_eq!(h.result(1).as_ref().unwrap(), "\"EXPIRE_TAKER\"");
    h.command(Command::SetStpMode {
        command: 2,
        mode: StpMode::ExpireBoth,
    });
    let write = h.requests.remove(0);
    assert_eq!(write.method, Method::Post);
    assert!(write.url.contains("/fapi/v3/stpMode?stpMode=EXPIRE_BOTH&"));
    h.reply(write, r#"{"code":200,"msg":"success"}"#);
    assert!(h.result(2).is_ok());
}

#[test]
fn an_unconfirmed_stp_mode_change_names_the_setting() {
    // A setting is no order, so its guidance names the setting (TEALSTREET-NEXT-ESS).
    let mut h = Harness::options(v3_options());
    h.command(Command::SetStpMode {
        command: 3,
        mode: StpMode::ExpireBoth,
    });
    let write = h.requests.remove(0);
    assert_eq!(write.method, Method::Post);
    assert!(write.url.contains("/fapi/v3/stpMode?"));
    h.reply_status(
        write,
        503,
        r#"{"msg":"Unknown error, please check your request or try again later."}"#,
    );
    let error = h.result(3).as_ref().unwrap_err();
    assert!(error.contains(safe_cex_engine::SETTING_GUIDANCE), "{error}");
    assert!(!error.contains("open orders"), "{error}");
}

#[test]
fn malformed_ack_is_not_success_and_ambiguous_write_is_never_retried() {
    let mut h = Harness::new();
    h.place(limit());
    let request = h.take(Method::Post);
    h.reply(request, r#"{"code":200,"msg":"success"}"#);
    assert!(h.result(1).is_err());
    assert!(
        !h.requests
            .iter()
            .any(|request| request.method == Method::Post)
    );
    let mut h = Harness::new();
    h.place(limit());
    let request = h.take(Method::Post);
    h.engine.handle(
        1700000000000.0,
        Event::HttpResponse {
            request: request.id,
            response: Response {
                status: 503,
                headers: "",
                body: r#"{"msg":"Unknown error, please check your request or try again later."}"#,
            },
        },
    );
    h.collect();
    assert!(h.result(1).is_err());
    assert!(
        !h.requests
            .iter()
            .any(|request| request.method == Method::Post)
    );
}

#[test]
fn a_locally_invalid_order_returns_the_valid_ids_like_legacy_ts() {
    let mut h = Harness::new();
    let mut invalid = limit();
    invalid["symbol"] = json!("UNKNOWN");
    h.command(Command::PlaceOrders {
        command: 1,
        orders: vec![
            serde_json::from_value(invalid).unwrap(),
            serde_json::from_value(limit()).unwrap(),
        ],
    });
    let valid = h.take(Method::Post);
    h.reply(valid, r#"{"orderId":22542179}"#);
    assert_eq!(h.result(1).as_ref().unwrap(), "[\"22542179\"]");
}

#[test]
fn documented_algo_capacity_rejects_new_stop_but_allows_cancel_replace_at_limit() {
    let mut h = Harness::new();
    h.engine.start(1700000000000.0);
    h.collect();
    let index = h
        .requests
        .iter()
        .position(|r| r.url.ends_with("/exchangeInfo"))
        .unwrap();
    let info = h.requests.remove(index);
    h.reply(info,r#"{"symbols":[{"symbol":"BTCUSDT","status":"TRADING","baseAsset":"BTC","quoteAsset":"USDT","pricePrecision":2,"quantityPrecision":3,"filters":[{"filterType":"PRICE_FILTER","tickSize":"0.10"},{"filterType":"LOT_SIZE","stepSize":"0.001","minQty":"0.001","maxQty":"2"},{"filterType":"MAX_NUM_ALGO_ORDERS","limit":1}]}]}"#);
    // Private startup begins at markets; settle the position-mode read that gates amends.
    let index = h
        .requests
        .iter()
        .position(|r| r.url.contains("/positionSide/dual"))
        .unwrap();
    let mode = h.requests.remove(index);
    h.reply(mode, r#"{"dualSidePosition":false}"#);
    h.native_stop();
    h.place(json!({"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":1,"triggerPrice":9200}));
    assert!(
        !h.requests
            .iter()
            .any(|r| r.method == Method::Post && r.url.contains("/order?"))
    );
    assert!(h.result(1).is_err());
    h.command(Command::AmendOrder {
        command: 2,
        id: "283194212".into(),
        price: Some(9200.0),
        amount: None,
    });
    let cancel = h.take(Method::Delete);
    h.reply(cancel, r#"{"orderId":283194212,"status":"CANCELED"}"#);
    let replacement = h.take(Method::Post);
    assert!(replacement.url.contains("stopPrice=9200"));
    h.reply(replacement, r#"{"orderId":283194213}"#);
    assert!(h.result(2).is_ok());
}

#[test]
fn missing_credentials_fail_once_before_split_requests_or_clock() {
    let mut h = Harness::options(Options::default());
    let mut opts = limit();
    opts["amount"] = json!(100);
    h.place(opts);
    assert!(h.requests.is_empty());
    assert!(h.result(1).is_err());
    assert_eq!(h.done.len(), 1);
}

#[test]
fn amend_never_replaces_an_order_that_fills_during_cancel() {
    for status in [
        OrderStatus::Closed,
        OrderStatus::Open,
        OrderStatus::Canceled,
    ] {
        let mut h = Harness::new();
        h.native_stop();
        h.command(Command::AmendOrder {
            command: 1,
            id: "283194212".into(),
            price: Some(9200.0),
            amount: None,
        });
        let cancel = h.take(Method::Delete);
        h.engine.store_mut().update_order("283194212", |order| {
            order.status = status;
            order.filled = 0.5;
            order.remaining = 0.5;
        });
        h.reply(cancel, r#"{"orderId":283194212,"status":"CANCELED"}"#);
        assert!(
            !h.requests
                .iter()
                .any(|r| r.method == Method::Post && r.url.contains("/order?"))
        );
        assert!(h.result(1).is_err());
    }
    let mut h = Harness::new();
    let mut closed = order("10", OrderType::Limit);
    closed.status = OrderStatus::Closed;
    h.engine.store_mut().set_orders(vec![closed]);
    h.command(Command::AmendOrder {
        command: 1,
        id: "10".into(),
        price: Some(9200.0),
        amount: None,
    });
    assert!(h.requests.is_empty());
    assert!(h.result(1).is_err());
}

#[test]
fn cancel_rejected_with_other_2011_message_cannot_trigger_amend_replacement() {
    let mut h = Harness::new();
    h.native_stop();
    h.command(Command::AmendOrder {
        command: 1,
        id: "283194212".into(),
        price: Some(9200.0),
        amount: None,
    });
    let cancel = h.take(Method::Delete);
    h.reply(cancel, r#"{"code":-2011,"msg":"CANCEL_REJECTED"}"#);
    assert!(
        !h.requests
            .iter()
            .any(|r| r.method == Method::Post && r.url.contains("/order?"))
    );
    assert!(h.result(1).is_err());
    assert_eq!(
        h.engine.store().order("283194212").unwrap().status,
        OrderStatus::Open
    );
}

#[test]
fn native_cancel_ack_cumulative_fill_prevents_replacement_before_ws_delivery() {
    for status in ["CANCELED", "FILLED"] {
        let mut h = Harness::new();
        h.native_stop();
        h.command(Command::AmendOrder {
            command: 1,
            id: "283194212".into(),
            price: Some(9200.0),
            amount: None,
        });
        let cancel = h.take(Method::Delete);
        h.reply(
            cancel,
            &format!(r#"{{"orderId":283194212,"status":"{status}","executedQty":"0.5"}}"#),
        );
        assert!(
            !h.requests
                .iter()
                .any(|r| r.method == Method::Post && r.url.contains("/order?"))
        );
        assert!(h.result(1).is_err());
        assert_eq!(h.engine.store().order("283194212").unwrap().filled, 0.5);
    }
}

#[test]
fn settings_ack_invalidates_older_position_risk_settings_snapshot() {
    for margin in [false, true] {
        let mut h = Harness::new();
        h.engine.start(1700000000000.0);
        h.collect();
        for (path, body) in [
            (
                "/exchangeInfo",
                r#"{"symbols":[{"symbol":"BTCUSDT","status":"TRADING","baseAsset":"BTC","quoteAsset":"USDT","pricePrecision":2,"quantityPrecision":3,"filters":[{"filterType":"PRICE_FILTER","tickSize":"0.10"},{"filterType":"LOT_SIZE","stepSize":"0.001","minQty":"0.001","maxQty":"2"}]}]}"#,
            ),
            ("/leverageBracket", "[]"),
            (
                "/ticker/24hr",
                r#"[{"symbol":"BTCUSDT","lastPrice":"9300","priceChangePercent":"1","volume":"2","quoteVolume":"18600"}]"#,
            ),
            (
                "/openInterest",
                r#"[{"symbol":"BTCUSDT","openInterest":"2"}]"#,
            ),
        ] {
            let index = h
                .requests
                .iter()
                .position(|r| r.url.split('?').next().unwrap().ends_with(path))
                .unwrap_or_else(|| panic!("missing {path}: {:?}", h.requests));
            let request = h.requests.remove(index);
            h.reply(request, body);
        }
        let index = h
            .requests
            .iter()
            .position(|r| r.url.contains("/positionRisk?"))
            .unwrap();
        let stale = h.requests.remove(index);
        let (command, endpoint) = if margin {
            (
                Command::SetMarginType {
                    command: 1,
                    symbol: "BTCUSDT".into(),
                    isolated: true,
                },
                "/marginType?",
            )
        } else {
            (
                Command::SetLeverage {
                    command: 1,
                    symbol: "BTCUSDT".into(),
                    leverage: 8.0,
                    side: None,
                },
                "/leverage?",
            )
        };
        h.command(command);
        let index = h
            .requests
            .iter()
            .position(|r| r.url.contains(endpoint))
            .unwrap();
        let write = h.requests.remove(index);
        h.reply(write, r#"{"code":200,"msg":"success"}"#);
        h.reply(stale,r#"[{"symbol":"BTCUSDT","positionSide":"BOTH","positionAmt":"0","entryPrice":"0","unRealizedProfit":"0","notional":"0","leverage":"3","liquidationPrice":"0","marginType":"cross"}]"#);
        let setting = h.engine.store().setting("BTCUSDT").unwrap();
        if margin {
            assert_eq!(setting.margin_type, Some(MarginType::Isolated));
        } else {
            assert_eq!(setting.leverage, 8.0);
        }
    }
}

#[test]
fn cancel_with_caller_symbol_works_before_reconciliation_and_for_external_orders() {
    let mut h = Harness::new();
    h.place(limit());
    let placed = h.take(Method::Post);
    h.reply(placed, r#"{"orderId":22542179}"#);
    assert!(h.result(1).is_ok());
    // Deliberately leave the openOrders refresh and the private NEW undelivered.
    assert!(h.engine.store().order("22542179").is_none());
    for (command, id) in [(2, "22542179"), (3, "22542180")] {
        h.command(Command::CancelOrdersWithSymbols {
            command,
            orders: vec![CancelOrderRef {
                id: id.into(),
                symbol: "BTCUSDT".into(),
            }],
            own_orders: false,
        });
        let cancel = h.take(Method::Delete);
        assert!(
            cancel
                .url
                .contains(&format!("symbol=BTCUSDT&orderId={id}&"))
        );
        // Live Aster cancel replies carry the order's row with its clientOrderId; a reply
        // that can't rule out a bracket link names possible legs (TEAL-181).
        h.reply(
            cancel,
            &format!(r#"{{"orderId":{id},"symbol":"BTCUSDT","status":"CANCELED","clientOrderId":"nY8xKfiVBYYj8btuDRYRQj","price":"9300","origQty":"1.234","executedQty":"0","type":"LIMIT","side":"BUY"}}"#),
        );
        assert!(h.result(command).is_ok());
        assert!(h.engine.store().order(id).is_none());
    }
}

#[test]
fn id_only_cancellation_cannot_claim_success_without_routing_context() {
    let mut h = Harness::new();
    h.command(Command::CancelOrders {
        command: 1,
        ids: vec!["unseen".into()],
    });
    assert!(h.requests.is_empty());
    assert!(
        h.result(1)
            .as_ref()
            .unwrap_err()
            .contains("requires its symbol")
    );
}

#[test]
fn symbol_cancel_includes_acknowledged_order_before_rest_or_private_new() {
    let mut h = Harness::new();
    h.place(limit());
    let placed = h.take(Method::Post);
    h.reply(placed, r#"{"orderId":22542179}"#);
    assert!(h.engine.store().order("22542179").is_none());
    h.command(Command::CancelSymbolOrders {
        command: 2,
        symbol: "BTCUSDT".into(),
    });
    let cancel = h.take(Method::Delete);
    assert!(cancel.url.contains("symbol=BTCUSDT&orderId=22542179&"));
    h.reply(cancel, r#"{"orderId":22542179,"status":"CANCELED"}"#);
    h.sweep("BTCUSDT");
    assert!(h.result(2).is_ok());
    h.command(Command::CancelSymbolOrders {
        command: 3,
        symbol: "BTCUSDT".into(),
    });
    assert!(!h.requests.iter().any(|r| r.url.contains("/order?")));
    h.sweep("BTCUSDT");
    assert!(h.result(3).is_ok());
}

#[test]
fn symbol_cancel_retires_ack_provenance_when_store_has_seen_the_order() {
    let mut h = Harness::new();
    h.place(limit());
    let placed = h.take(Method::Post);
    h.reply(placed, r#"{"orderId":22542179}"#);
    h.engine
        .store_mut()
        .set_orders(vec![order("22542179", OrderType::Limit)]);
    h.command(Command::CancelSymbolOrders {
        command: 2,
        symbol: "BTCUSDT".into(),
    });
    let cancel = h.take(Method::Delete);
    h.reply(cancel, r#"{"orderId":22542179,"status":"CANCELED"}"#);
    assert!(!h.requests.iter().any(|r| r.url.contains("/order?")));
    h.sweep("BTCUSDT");
    assert!(h.result(2).is_ok());
}

#[test]
fn unknown_order_is_ambiguous_for_amend_and_never_authorizes_replacement() {
    let mut h = Harness::new();
    h.native_stop();
    h.command(Command::AmendOrder {
        command: 1,
        id: "283194212".into(),
        price: Some(9200.0),
        amount: None,
    });
    let cancel = h.take(Method::Delete);
    // Venue may already have filled the order while the private fill is delayed.
    h.reply(cancel, r#"{"code":-2011,"msg":"Unknown order sent."}"#);
    assert!(h.result(1).is_err());
    assert!(
        !h.requests
            .iter()
            .any(|r| r.method == Method::Post && r.url.contains("/order?"))
    );
    // Do not manufacture a cancellation from the ambiguous rejection.
    assert_eq!(
        h.engine.store().order("283194212").unwrap().status,
        OrderStatus::Open
    );
}

#[test]
fn leverage_query_returns_loaded_account_leverage_instead_of_market_maximum() {
    let mut h = Harness::new();
    h.engine
        .store_mut()
        .update_setting("BTCUSDT", |s| s.leverage = 10.0);
    assert_eq!(
        h.engine
            .store()
            .market("BTCUSDT")
            .unwrap()
            .limits
            .leverage
            .max,
        125.0
    );
    h.command(Command::FetchLeverage {
        command: 1,
        symbol: "BTCUSDT".into(),
    });
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(h.result(1).as_ref().unwrap()).unwrap(),
        json!({"buyLeverage":10,"sellLeverage":10})
    );
    assert!(h.requests.is_empty());
}

#[test]
fn id_only_cancel_uses_ack_routing_before_store_sees_the_placement() {
    let mut h = Harness::new();
    h.place(limit());
    let placed = h.take(Method::Post);
    h.reply(placed, r#"{"orderId":22542179}"#);
    assert!(h.engine.store().order("22542179").is_none());
    h.command(Command::CancelOrders {
        command: 2,
        ids: vec!["22542179".into()],
    });
    let cancel = h.take(Method::Delete);
    assert!(cancel.url.contains("symbol=BTCUSDT&orderId=22542179&"));
    h.reply(cancel, r#"{"orderId":22542179,"status":"CANCELED"}"#);
    assert!(h.result(2).is_ok());
}

#[test]
fn ack_routing_capacity_rejects_oversized_and_concurrent_jobs_before_new_writes() {
    let mut h = Harness::new();
    let value: PlaceOrderOpts = serde_json::from_value(limit()).unwrap();
    h.command(Command::PlaceOrders {
        command: 1,
        orders: vec![value.clone(); 10_001],
    });
    assert!(
        h.result(1)
            .as_ref()
            .unwrap_err()
            .contains("routing capacity")
    );
    assert!(h.requests.is_empty());
    // Reserve room for every sequential split before the first write. Another
    // command must not consume that capacity while its first request is pending.
    h.command(Command::PlaceOrders {
        command: 2,
        orders: vec![value.clone(); 10_000],
    });
    let first = h.take(Method::Post);
    h.command(Command::PlaceOrders {
        command: 3,
        orders: vec![value],
    });
    assert!(
        h.result(3)
            .as_ref()
            .unwrap_err()
            .contains("routing capacity")
    );
    assert!(!h.requests.iter().any(|r| r.method == Method::Post));
    h.reply(first, r#"{"orderId":22542179}"#);
    // The existing job retains its reservation and can keep making progress.
    let _second = h.take(Method::Post);
    h.command(Command::CancelOrders {
        command: 4,
        ids: vec!["22542179".into()],
    });
    let cancel = h.take(Method::Delete);
    assert!(cancel.url.contains("orderId=22542179&"));
    h.reply(cancel, r#"{"orderId":22542179,"status":"CANCELED"}"#);
    h.command(Command::PlaceOrders {
        command: 5,
        orders: vec![serde_json::from_value(limit()).unwrap()],
    });
    let _new = h.take(Method::Post);
}

#[test]
fn unknown_id_does_not_prevent_other_cancellations_in_the_batch() {
    let mut h = Harness::new();
    h.engine
        .store_mut()
        .set_orders(vec![order("known", OrderType::Limit)]);
    h.command(Command::CancelOrders {
        command: 1,
        ids: vec!["unknown".into(), "known".into()],
    });
    let cancel = h.take(Method::Delete);
    assert!(cancel.url.contains("orderId=known&"));
    h.reply(cancel, r#"{"status":"CANCELED"}"#);
    assert!(h.result(1).is_ok());
    assert_eq!(
        h.engine.store().order("known").unwrap().status,
        OrderStatus::Canceled
    );
}

#[test]
fn trading_failures_carry_the_aster_code_kind_and_outcome() {
    use safe_cex_engine::{ErrorKind, Outcome};
    for (status, body, kind, outcome) in [
        (
            400,
            r#"{"code":-2019,"msg":"Margin is insufficient."}"#,
            Some(ErrorKind::Rejected),
            Outcome::Rejected,
        ),
        (
            400,
            r#"{"code":-1111,"msg":"Precision is over the maximum defined for this asset."}"#,
            Some(ErrorKind::InvalidInput),
            Outcome::Rejected,
        ),
        (
            503,
            r#"{"code":-2019,"msg":"Margin is insufficient."}"#,
            // The shared classifier ranks an unproven gateway status above
            // the native code.
            Some(ErrorKind::VenueUnavailable),
            Outcome::Unknown,
        ),
        (
            503,
            r#"{"msg":"Unknown error, please check your request or try again later."}"#,
            Some(ErrorKind::VenueUnavailable),
            Outcome::Unknown,
        ),
        (
            401,
            // The wording Aster answers from an IP the key's whitelist excludes.
            r#"{"code":-2015,"msg":"Ip not in whitelist"}"#,
            Some(ErrorKind::AuthInvalid),
            Outcome::Rejected,
        ),
        (
            200,
            r#"{"code":200,"msg":"success"}"#,
            // An acknowledgement without an order ID is an unproven reply.
            Some(ErrorKind::Internal),
            Outcome::Unknown,
        ),
    ] {
        let mut h = Harness::new();
        h.place(limit());
        let request = h.take(Method::Post);
        h.engine.handle(
            1700000000000.0,
            Event::HttpResponse {
                request: request.id,
                response: Response {
                    status,
                    headers: "",
                    body,
                },
            },
        );
        h.collect();
        let [(1, error)] = h.failures.as_slice() else {
            panic!("{body}: {:?}", h.failures);
        };
        assert_eq!(
            (error.kind, error.outcome),
            (kind, Some(outcome)),
            "{status} {body}"
        );
        assert_eq!(
            h.result(1),
            &Err(error.message.clone()),
            "text is unchanged"
        );
        assert_eq!(
            error
                .message
                .ends_with(safe_cex_engine::error::IP_WHITELIST_HINT),
            body.contains("whitelist"),
            "{}",
            error.message
        );
    }
}

#[test]
fn capability_profile_v1_does_not_advertise_stp() {
    let h = Harness::new();
    assert!(!h.engine.capabilities().stp_controls);
}

#[test]
fn capability_profile_v3_keeps_stp_advertised() {
    let h = Harness::options(v3_options());
    assert!(h.engine.capabilities().stp_controls);
}

#[test]
fn a_refused_stop_replacement_restores_or_says_the_stop_is_gone() {
    let mut h = Harness::new();
    h.native_stop();
    h.command(Command::AmendOrder {
        command: 1,
        id: "283194212".into(),
        price: Some(9200.04),
        amount: None,
    });
    let cancel = h.take(Method::Delete);
    h.reply(cancel, r#"{"orderId":283194212,"status":"CANCELED"}"#);
    let place = h.take(Method::Post);
    h.reply(
        place,
        r#"{"code":-2021,"msg":"Order would immediately trigger."}"#,
    );
    let restore = h.take(Method::Post);
    assert!(restore.url.contains("stopPrice=9300"));
    h.reply(
        restore,
        r#"{"code":-2021,"msg":"Order would immediately trigger."}"#,
    );
    let message = h.result(1).as_ref().unwrap_err();
    assert!(message.contains("no stop"), "{message}");
}

#[test]
fn live_1000_refusals_are_not_an_uncertain_placement() {
    for message in [
        "No agent found",
        "Signature check failed",
        "Your device time must match the actual time within 5 seconds",
    ] {
        let mut h = Harness::new();
        h.place(limit());
        let place = h.take(Method::Post);
        h.reply(place, &format!(r#"{{"code":-1000,"msg":"{message}"}}"#));
        assert!(h.result(1).is_err());
        h.place(limit());
        assert!(
            h.requests.iter().any(|r| r.method == Method::Post),
            "{message} left a fence"
        );
    }
}

/// The engine's one reduce-only refusal, keeping Aster's code and words.
fn assert_reduce_only_refused(error: &safe_cex_engine::VenueError) {
    use safe_cex_engine::error::REDUCE_ONLY_REFUSED;
    use safe_cex_engine::{ErrorKind, Outcome};
    assert_eq!(error.message, REDUCE_ONLY_REFUSED);
    assert_eq!(error.kind, Some(ErrorKind::Rejected));
    assert_eq!(error.outcome, Some(Outcome::Rejected));
    assert_eq!(error.venue_code.as_deref(), Some("-2022"));
    assert_eq!(
        error.venue_message.as_deref(),
        Some("ReduceOnly Order is rejected.")
    );
}

// -2022 reads as the engine's one reduce-only refusal, on the command and on its row.
#[test]
fn a_refused_reduce_only_order_says_there_is_no_position_to_reduce() {
    use safe_cex_engine::write_plan::ElementResult;
    let mut h = Harness::new();
    let mut close = limit();
    close["side"] = json!("sell");
    close["reduceOnly"] = json!(true);
    h.place(close);
    let refused = h.take(Method::Post);
    h.reply(
        refused,
        r#"{"code":-2022,"msg":"ReduceOnly Order is rejected."}"#,
    );
    let (_, error) = h.failures.last().expect("a refused placement");
    assert_reduce_only_refused(error);
    let rows = error.elements.as_ref().expect("the order's row");
    let ElementResult::NotSent { error: Some(row) } = &rows[0].result else {
        panic!("{:?}", rows[0].result)
    };
    assert_reduce_only_refused(row);
}

#[test]
fn symbol_cancel_hits_the_venue_with_no_order_in_the_store() {
    let mut h = Harness::new();
    h.command(Command::CancelSymbolOrders {
        command: 4,
        symbol: "BTCUSDT".into(),
    });
    h.sweep("BTCUSDT");
    assert!(h.result(4).is_ok());
}

/// Aster's Cancel All Open Orders documents its success as
/// `{"code":"200","msg":"The operation of cancel all open order is done."}`;
/// any other answer leaves orders resting, so cancel-all (and a Nuke leg) fails.
#[test]
fn a_refused_cancel_all_sweep_fails_the_command_even_after_row_cancels() {
    const LIMITED: &str = r#"{"code":-1003,"msg":"Too many requests; current limit of IP(1.2.3.4) is 2400 requests per minute. Please use the websocket for live updates to avoid polling the API."}"#;
    let refusals = [
        (429, LIMITED, "Too many requests"),
        (200, LIMITED, "Too many requests"),
        (
            400,
            r#"{"code":-1102,"msg":"Mandatory parameter 'symbol' was not sent, was empty/null, or malformed."}"#,
            "Mandatory parameter",
        ),
        (
            200,
            r#"{"code":"500","msg":"Cancel all open order failed."}"#,
            "Cancel all open order failed.",
        ),
    ];
    for v3 in [false, true] {
        for (status, body, told) in refusals {
            for with_row in [false, true] {
                let mut h = if v3 {
                    Harness::options(v3_options())
                } else {
                    Harness::new()
                };
                if with_row {
                    h.engine
                        .store_mut()
                        .set_orders(vec![order("283194212", OrderType::Limit)]);
                }
                h.command(Command::CancelSymbolOrders {
                    command: 7,
                    symbol: "BTCUSDT".into(),
                });
                if with_row {
                    let cancel = h.take(Method::Delete);
                    h.reply(cancel, r#"{"orderId":283194212,"status":"CANCELED"}"#);
                }
                let index = h
                    .requests
                    .iter()
                    .position(|r| r.url.contains("/allOpenOrders?"))
                    .expect("the sweep follows the row cancels");
                let sweep = h.requests.remove(index);
                h.reply_status(sweep, status, body);
                let message = h.result(7).as_ref().expect_err(body);
                let error = &h.failures.iter().find(|(id, _)| *id == 7).unwrap().1;
                if status == 429 {
                    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
                }
                if error.outcome == Some(safe_cex_engine::Outcome::Unknown) {
                    let text = safe_cex_engine::test_support::without_cause(&error.message);
                    assert!(
                        text.contains("The exchange reply didn’t confirm this change. Check your open orders before trying again.") || text.contains("We couldn’t confirm this change. Check your open orders before trying again.")
                    );
                } else {
                    assert!(message.contains(told), "{v3} {status} {body}: {message}");
                }
            }
        }
    }
}

/// Aster's live BTCUSDT row (2026-11-02): LOT_SIZE allows 1000 but MARKET_LOT_SIZE only 120.
const BTC_INFO: &str = r#"{"symbols":[{"symbol":"BTCUSDT","filters":[{"minPrice":"1","maxPrice":"1000000","filterType":"PRICE_FILTER","tickSize":"0.1"},{"stepSize":"0.001","filterType":"LOT_SIZE","maxQty":"1000","minQty":"0.001"},{"stepSize":"0.001","filterType":"MARKET_LOT_SIZE","maxQty":"120","minQty":"0.001"},{"limit":200,"filterType":"MAX_NUM_ORDERS"},{"limit":10,"filterType":"MAX_NUM_ALGO_ORDERS"},{"notional":"5","filterType":"MIN_NOTIONAL"},{"multiplierDown":"0.9800","multiplierUp":"1.0200","ltMultiplierDown":"0","multiplierDecimal":"4","filterType":"PERCENT_PRICE","ltMultiplierUp":"0"}],"orderTypes":["LIMIT","MARKET","STOP","STOP_MARKET","TAKE_PROFIT","TAKE_PROFIT_MARKET","TRAILING_STOP_MARKET"],"timeInForce":["GTC","IOC","GTX","HIDDEN"],"createTime":1630045468108,"pair":"BTCUSDT","contractType":"PERPETUAL","deliveryDate":4133404800000,"onboardDate":1627628400000,"status":"TRADING","maintMarginPercent":"2.5000","requiredMarginPercent":"5.0000","baseAsset":"BTC","quoteAsset":"USDT","marginAsset":"USDT","pricePrecision":1,"quantityPrecision":3,"baseAssetPrecision":8,"quotePrecision":8,"underlyingType":"COIN","underlyingSubType":["Top"],"symbolType":0,"tradingMode":0,"name":"","channel":"","sequenceNo":10,"twapMinNotional":"1000","imn":"16000.00","tags":[],"settlePlan":0,"triggerProtect":"0.0200","liquidationFee":"0.025000","marketTakeBound":"0.02"}]}"#;

fn quantities(h: &mut Harness) -> Vec<String> {
    let mut sent = Vec::new();
    while let Some(index) = h
        .requests
        .iter()
        .position(|r| r.method == Method::Post && r.url.contains("/order?"))
    {
        let request = h.requests.remove(index);
        let quantity = request
            .url
            .split('&')
            .find_map(|pair| pair.strip_prefix("quantity="))
            .unwrap_or_default()
            .to_owned();
        sent.push(quantity);
        h.reply(request, &format!(r#"{{"orderId":{}}}"#, 900 + sent.len()));
    }
    sent
}

/// Market orders, a Nuke's reduce-only close among them, split at
/// MARKET_LOT_SIZE.maxQty; a limit order keeps LOT_SIZE.maxQty.
#[test]
fn market_orders_split_at_the_market_lot_maximum_and_limits_at_the_lot_maximum() {
    for v3 in [false, true] {
        for reduce_only in [false, true] {
            let mut h = if v3 {
                Harness::options(v3_options())
            } else {
                Harness::new()
            };
            h.load(BTC_INFO);
            h.place(json!({"symbol":"BTCUSDT","type":"market","side":"sell","amount":250.0,"reduceOnly":reduce_only}));
            assert_eq!(
                quantities(&mut h),
                ["120", "120", "10"],
                "{v3} {reduce_only}"
            );
            assert!(h.result(1).is_ok());
            h.done.clear();
            h.place(json!({"symbol":"BTCUSDT","type":"limit","side":"sell","amount":250.0,"price":70000.0,"reduceOnly":reduce_only}));
            assert_eq!(quantities(&mut h), ["250"], "{v3} {reduce_only}");
        }
    }
}

/// A market remainder below MARKET_LOT_SIZE.minQty borrows from the chunk before
/// it, on MARKET_LOT_SIZE.stepSize. Live filters share LOT_SIZE's step and minimum;
/// this body changes only those two to show which filter governs.
#[test]
fn a_market_split_keeps_every_chunk_on_the_market_lot_step_and_minimum() {
    let info = BTC_INFO.replace(
        r#"{"stepSize":"0.001","filterType":"MARKET_LOT_SIZE","maxQty":"120","minQty":"0.001"}"#,
        r#"{"stepSize":"0.01","filterType":"MARKET_LOT_SIZE","maxQty":"120","minQty":"0.05"}"#,
    );
    let mut h = Harness::new();
    h.load(&info);
    h.place(json!({"symbol":"BTCUSDT","type":"market","side":"buy","amount":240.024}));
    assert_eq!(quantities(&mut h), ["120", "119.97", "0.05"]);
    h.place(
        json!({"symbol":"BTCUSDT","type":"limit","side":"buy","amount":240.0234,"price":70000.0}),
    );
    assert_eq!(quantities(&mut h), ["240.023"]);
}

/// Aster's exchangeInfo says of quantityPrecision "please do not use it as
/// stepSize"; CFXUSDT reports quantityPrecision 1 with LOT_SIZE stepSize 1.
const CFX_INFO: &str = r#"{"symbols":[{"symbol":"CFXUSDT","filters":[{"minPrice":"0.000100","maxPrice":"2000","filterType":"PRICE_FILTER","tickSize":"0.000010"},{"stepSize":"1","filterType":"LOT_SIZE","maxQty":"20000000","minQty":"1"},{"stepSize":"1","filterType":"MARKET_LOT_SIZE","maxQty":"2000000","minQty":"1"},{"limit":200,"filterType":"MAX_NUM_ORDERS"},{"limit":10,"filterType":"MAX_NUM_ALGO_ORDERS"},{"notional":"5","filterType":"MIN_NOTIONAL"},{"multiplierDown":"0.9000","multiplierUp":"1.1000","ltMultiplierDown":"0","multiplierDecimal":"4","filterType":"PERCENT_PRICE","ltMultiplierUp":"0"}],"orderTypes":["LIMIT","MARKET","STOP","STOP_MARKET","TAKE_PROFIT","TAKE_PROFIT_MARKET","TRAILING_STOP_MARKET"],"timeInForce":["GTC","IOC","GTX","HIDDEN"],"createTime":1683200686304,"pair":"CFXUSDT","contractType":"PERPETUAL","deliveryDate":4133404800000,"onboardDate":1778082000000,"status":"TRADING","maintMarginPercent":"2.5000","requiredMarginPercent":"5.0000","baseAsset":"CFX","quoteAsset":"USDT","marginAsset":"USDT","pricePrecision":6,"quantityPrecision":1,"baseAssetPrecision":8,"quotePrecision":8,"underlyingType":"COIN","underlyingSubType":[],"symbolType":0,"tradingMode":0,"name":"","channel":"{}","sequenceNo":0,"twapMinNotional":"1000","imn":"4000.00","tags":[],"settlePlan":0,"triggerProtect":"0.1000","liquidationFee":"0.025000","marketTakeBound":"0.10"}]}"#;

fn cfx_order() -> Order {
    let mut resting = order("5104447791", OrderType::Limit);
    resting.symbol = "CFXUSDT".into();
    resting.price = 0.15;
    resting.amount = 100.0;
    resting.remaining = 100.0;
    resting
}

#[test]
fn the_amount_step_is_the_lot_step_not_quantity_precision() {
    let mut h = Harness::new();
    h.load(CFX_INFO);
    let market = h.engine.store().market("CFXUSDT").unwrap();
    assert_eq!(market.precision.amount, 1.0);
    assert_eq!(market.limits.amount.min, 1.0);
}
/// An amend whose size is off the lot step is rounded onto it before the V3 modify;
/// one that rounds to nothing is refused before anything is sent.
#[test]
fn an_off_step_amend_is_rounded_or_refused_before_the_modify() {
    let mut h = Harness::options(v3_options());
    h.load(CFX_INFO);
    h.engine.store_mut().set_orders(vec![cfx_order()]);
    h.command(Command::AmendOrder {
        command: 1,
        id: "5104447791".into(),
        price: None,
        amount: Some(0.4),
    });
    assert!(!h.requests.iter().any(|r| r.url.contains("/order?")));
    assert!(h.result(1).is_err());
    h.command(Command::AmendOrder {
        command: 2,
        id: "5104447791".into(),
        price: None,
        amount: Some(150.4),
    });
    // A V3 limit amend is one native modify; it never cancels.
    let modify = h.take(Method::Put);
    assert!(modify.url.contains("&quantity=150&"), "{}", modify.url);
    assert!(!h.requests.iter().any(|r| r.method == Method::Delete));
}

/// Only limits (V3 modify) and market stops (cancel-replace) are edited; anything else
/// is refused before a write rather than cancelled into a replacement.
#[test]
fn an_amend_of_another_order_kind_is_refused_before_any_write() {
    for kind in [OrderType::Market, OrderType::TrailingStopLoss] {
        let mut h = Harness::options(v3_options());
        h.engine.store_mut().set_orders(vec![order("10", kind)]);
        h.command(Command::AmendOrder {
            command: 1,
            id: "10".into(),
            price: Some(9200.0),
            amount: None,
        });
        assert!(
            !h.requests.iter().any(|r| r.url.contains("/order?")),
            "{kind:?}"
        );
        let message = h.result(1).as_ref().unwrap_err();
        assert!(
            message.contains("order was not changed"),
            "{kind:?}: {message}"
        );
    }
}

/// Below the venue's value minimum a V3 modify is refused locally; the order stays as it is.
#[test]
fn a_v3_amend_below_the_value_minimum_is_refused_before_the_modify() {
    let mut h = Harness::options(v3_options());
    h.load(CFX_INFO);
    let mut resting = cfx_order();
    resting.reduce_only = false;
    h.engine.store_mut().set_orders(vec![resting]);
    h.command(Command::AmendOrder {
        command: 1,
        id: "5104447791".into(),
        price: Some(0.01),
        amount: None,
    });
    assert!(
        !h.requests.iter().any(|r| r.url.contains("/order?")),
        "{:?}",
        h.requests
    );
    let error = &h.failures.last().expect("a local refusal").1;
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::NotSent));
    assert_eq!(
        error.message,
        "Your CFXUSDT order was not changed: its remaining value 1 is below the 5 minimum"
    );
}

#[test]
fn engine_ambiguity_guarded_429_stays_unknown_in_journal() {
    let mut h = Harness::new();
    h.native_stop();
    h.command(Command::AmendOrder {
        command: 1,
        id: "283194212".into(),
        price: Some(9200.04),
        amount: None,
    });
    let cancel = h.take(Method::Delete);
    h.reply(cancel, r#"{"orderId":283194212,"status":"CANCELED"}"#);
    let place = h.take(Method::Post);
    h.reply_status(place, 429, r#"{"code":-1003,"msg":"Too many requests"}"#);
    assert!(
        !h.requests
            .iter()
            .any(|r| r.method == Method::Post && r.url.contains("/order?")),
        "{:?}",
        h.requests
    );
    let error = &h.failures.last().expect("terminal").1;
    assert_eq!(
        error.outcome,
        Some(safe_cex_engine::Outcome::Unknown),
        "{error:?}"
    );
}

#[test]
fn engine_ambiguity_429_timestamp_cannot_resend() {
    for status in [429, 503] {
        let mut h = Harness::new();
        h.place(limit());
        let request = h.take(Method::Post);
        h.reply_status(
            request,
            status,
            r#"{"code":-1021,"msg":"Timestamp for this request outside window"}"#,
        );
        assert!(
            !h.requests
                .iter()
                .any(|r| r.method == Method::Post && r.url.contains("/order?")),
            "{status}: {:?}",
            h.requests
        );
    }
}

#[path = "support/legacy_parity.rs"]
mod legacy_parity;

#[path = "support/unknown_exception.rs"]
mod unknown_exception;

// AGT-115: a stop entry was placed with its attached legs cleared. Any non-limit/market
// entry with a non-zero leg now refuses the whole command, a plain limit beside it too.
#[test]
fn a_stop_entry_with_attached_legs_is_refused_before_any_write() {
    let refusal = safe_cex_engine::model::stop_entry_legs_refusal("AsterDEX");
    for entry in [
        json!({"type":"stop_market","price":9500}),
        json!({"type":"take_profit_market","price":9100}),
        json!({"type":"conditional","triggerPrice":9500}),
        json!({"type":"trailing_stop_market","price":50}),
    ] {
        for legs in [
            json!({"stopLoss":9000}),
            json!({"takeProfit":9800}),
            json!({"stopLoss":0,"takeProfit":9800}),
        ] {
            let mut bracket = limit();
            for (k, v) in entry
                .as_object()
                .unwrap()
                .iter()
                .chain(legs.as_object().unwrap())
            {
                bracket[k] = v.clone();
            }
            let mut h = Harness::new();
            h.command(Command::PlaceOrders {
                command: 1,
                orders: vec![
                    serde_json::from_value(limit()).unwrap(),
                    serde_json::from_value(bracket).unwrap(),
                ],
            });
            assert!(h.requests.is_empty(), "{entry} {legs}");
            let (_, error) = h.failures.last().expect("refused");
            assert_eq!(error.legacy_text(), refusal, "{entry} {legs}");
            assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::NotSent));
        }
    }
    // A zero leg means none: the stop entry still goes out.
    let mut h = Harness::new();
    let mut stop = limit();
    stop["type"] = json!("stop_market");
    stop["stopLoss"] = json!(0);
    h.place(stop);
    let entry = h.take(Method::Post);
    assert!(entry.url.contains("type=STOP_MARKET"), "{}", entry.url);
}

// AGT-214: an entry with a stop-loss and a take-profit whose take-profit's reply is lost.
// (A refused leg completes with the placed IDs, as legacy TS does.) Each row names its leg,
// so the app can say "Entry and stop-loss placed. Take-profit not confirmed".
#[test]
fn a_split_bracket_names_each_leg_when_its_take_profit_is_unconfirmed() {
    use safe_cex_engine::write_plan::{ElementResult, LegRole};
    let mut h = Harness::new();
    let mut opts = limit();
    opts["stopLoss"] = json!(9000);
    opts["takeProfit"] = json!(9800);
    h.place(opts);
    let entry = h.take(Method::Post);
    h.reply(entry, r#"{"orderId":1}"#);
    let sl = h.take(Method::Post);
    assert!(sl.url.contains("type=STOP_MARKET"), "{}", sl.url);
    h.reply(sl, r#"{"orderId":2}"#);
    let tp = h.take(Method::Post);
    assert!(tp.url.contains("type=TAKE_PROFIT_MARKET"), "{}", tp.url);
    h.engine.handle(
        1700000000000.0,
        Event::HttpFailed {
            request: tp.id,
            error: "connection lost",
        },
    );
    h.collect();
    let (_, error) = h.failures.last().expect("an unconfirmed placement");
    let rows = error.elements.as_ref().expect("each leg's result");
    let roles: Vec<_> = rows.iter().map(|row| row.element.role).collect();
    assert_eq!(
        roles,
        [
            Some(LegRole::Entry),
            Some(LegRole::StopLoss),
            Some(LegRole::TakeProfit)
        ]
    );
    assert!(matches!(rows[0].result, ElementResult::Placed { .. }));
    assert!(matches!(rows[1].result, ElementResult::Placed { .. }));
    assert!(
        matches!(rows[2].result, ElementResult::Unknown { .. }),
        "{:?}",
        rows[2].result
    );
}

// AGT-214 review: a reduce-only order placed beside a bracket is not one of its legs,
// so only the bracketed order's own entry and legs are named.
#[test]
fn only_the_bracketed_orders_rows_are_named_in_a_mixed_batch() {
    use safe_cex_engine::write_plan::LegRole;
    let mut h = Harness::new();
    let mut bracket = limit();
    bracket["stopLoss"] = json!(9000);
    bracket["takeProfit"] = json!(9800);
    let mut close = limit();
    close["side"] = json!("sell");
    close["price"] = json!(9900);
    close["reduceOnly"] = json!(true);
    h.command(Command::PlaceOrders {
        command: 1,
        orders: vec![
            serde_json::from_value(bracket).unwrap(),
            serde_json::from_value(close).unwrap(),
        ],
    });
    for id in 1..=2 {
        let request = h.take(Method::Post);
        h.reply(request, &format!(r#"{{"orderId":{id}}}"#));
    }
    let tp = h.take(Method::Post);
    assert!(tp.url.contains("type=TAKE_PROFIT_MARKET"), "{}", tp.url);
    h.engine.handle(
        1700000000000.0,
        Event::HttpFailed {
            request: tp.id,
            error: "connection lost",
        },
    );
    h.collect();
    let rows = h
        .failures
        .last()
        .expect("an unconfirmed placement")
        .1
        .elements
        .as_ref();
    let roles: Vec<_> = rows
        .expect("each row's result")
        .iter()
        .map(|row| row.element.role)
        .collect();
    assert_eq!(
        roles,
        [
            Some(LegRole::Entry),
            Some(LegRole::StopLoss),
            Some(LegRole::TakeProfit),
            None
        ]
    );
}

/// Aster removed the V1 order routes; its router answers an HTML 404 that never
/// reached an order handler. That is a visible refusal naming the V3 key, not Unknown.
const RETIRED_ROUTE: &str =
    "<!DOCTYPE html>\n<html><head><title>404</title></head><body>Not Found</body></html>";

fn assert_retired_refusal(h: &Harness) {
    let (_, error) = h.failures.last().expect("the write fails visibly");
    assert_ne!(
        error.outcome,
        Some(safe_cex_engine::Outcome::Unknown),
        "{error:?}"
    );
    assert_eq!(
        error.kind,
        Some(safe_cex_engine::ErrorKind::AuthInvalid),
        "{error:?}"
    );
    assert!(error.message.contains("V3 API wallet"), "{}", error.message);
    assert!(
        h.requests.iter().all(|r| r.method == Method::Get),
        "never resent: {:?}",
        h.requests
    );
}

#[test]
fn v1_place_on_a_retired_route_is_refused_with_the_v3_steer() {
    let mut h = Harness::new();
    h.place(limit());
    let request = h.take(Method::Post);
    assert!(request.url.contains("/fapi/v1/order?"));
    h.reply_status(request, 404, RETIRED_ROUTE);
    assert_retired_refusal(&h);
}

#[test]
fn v1_cancel_on_a_retired_route_is_refused_with_the_v3_steer() {
    let mut h = Harness::new();
    h.engine
        .store_mut()
        .set_orders(vec![order("7", OrderType::Limit)]);
    h.command(Command::CancelOrders {
        command: 1,
        ids: vec!["7".into()],
    });
    let request = h.take(Method::Delete);
    h.reply_status(request, 404, RETIRED_ROUTE);
    assert_retired_refusal(&h);
}

#[test]
fn v3_place_404_keeps_its_existing_classification() {
    // V3 still serves its order routes; only the retired V1 routes are a known refusal.
    let mut h = Harness::options(v3_options());
    h.place(limit());
    let request = h.take(Method::Post);
    assert!(request.url.contains("/fapi/v3/order?"));
    h.reply_status(request, 404, RETIRED_ROUTE);
    let (_, error) = h.failures.last().expect("the write fails visibly");
    assert!(
        !error.message.contains("V3 API wallet"),
        "{}",
        error.message
    );
}

#[path = "trading/entry_cancel_cascade.rs"]
mod entry_cancel_cascade;

#[test]
fn the_minimum_order_value_reaches_the_order_minimum() {
    let mut h = Harness::new();
    h.load(BTC_INFO);
    let market = h.engine.store().market("BTCUSDT").unwrap();
    let minimum = h
        .engine
        .order_minimum(market, safe_cex_engine::model::OrderType::Market);
    assert_eq!(minimum.value, 5.0);
}

/// TEAL-1219: a long scaled order goes out one order at a time, inside the documented limit.
#[test]
fn a_long_scaled_order_stays_inside_the_order_limit() {
    for legs in [100, 340] {
        let mut h = Harness::new();
        let orders = (0..legs)
            .map(|_| serde_json::from_value(limit()).unwrap())
            .collect();
        let ladder =
            safe_cex_engine::test_support::ladder(&mut h.engine, 1_000., orders, |r, n| {
                r.url
                    .contains("/fapi/v1/order?")
                    .then(|| format!(r#"{{"orderId":{}}}"#, n + 1))
            });
        assert_eq!(ladder.placed(), legs);
        assert_eq!(ladder.sent.len(), legs);
        assert!(
            ladder.most_in(10_000.) <= 300,
            "{}",
            ladder.most_in(10_000.)
        );
    }
}

use safe_cex_engine::test_support::{LADDER, interrupted};
fn interrupted_ladder(
    command: safe_cex_engine::Command,
    between: bool,
) -> safe_cex_engine::test_support::Interrupted {
    let mut h = Harness::new();
    let orders = vec![serde_json::from_value(limit()).unwrap(); 200];
    let mut clock = 1_000.;
    interrupted(
        &mut h.engine,
        1_000.,
        orders,
        vec![(50, command)],
        between,
        |r, n| {
            if let Some((_, rest)) = r.url.split_once("timestamp=") {
                clock = rest.split('&').next().unwrap().parse().unwrap();
            }
            // The refused leg makes the venue read the clock again before it signs the cancel.
            if r.url.ends_with("/time") {
                return Some(format!(r#"{{"serverTime":{clock}}}"#));
            }
            if r.method == safe_cex_engine::Method::Delete {
                return Some(if r.url.contains("allOpenOrders") {
                    r#"{"code":"200","msg":"The operation of cancel all open order is done."}"#
                        .into()
                } else {
                    r#"{"orderId":1,"status":"CANCELED"}"#.into()
                });
            }
            (r.url.contains("/fapi/v1/order?")).then(|| format!(r#"{{"orderId":{}}}"#, n + 1))
        },
    )
}

/// TEAL-1219: a symbol's cancel ends a long scaled order at once; only its leg in flight goes first.
#[test]
fn a_symbol_cancel_ends_a_long_scaled_order_at_once() {
    for between in [false, true] {
        let cancel = safe_cex_engine::Command::CancelSymbolOrders {
            command: 2,
            symbol: "BTCUSDT".into(),
        };
        let run = interrupted_ladder(cancel, between);
        let (placed, words) = run.stopped(LADDER);
        assert_eq!(placed, 49, "{words}");
        assert!(
            words.contains("weren’t sent because you cancelled the orders"),
            "{words}"
        );
        let outcome = run.result(LADDER).as_ref().unwrap_err().outcome;
        assert_ne!(outcome, Some(safe_cex_engine::Outcome::Unknown));
        assert_eq!(run.count("Post"), 49);
        run.follows_at_once(50, "Delete");
        run.succeeded(2);
    }
}

/// TEAL-1219: closing positions never waits behind a long scaled order, which goes on after it.
#[test]
fn a_close_goes_ahead_of_a_long_scaled_order() {
    for between in [false, true] {
        let close = safe_cex_engine::Command::PlaceOrders {
            command: 2,
            orders: vec![
                serde_json::from_value(
                    json!({"symbol":"BTCUSDT","type":"market","side":"sell","amount":1}),
                )
                .unwrap();
                2
            ],
        };
        let run = interrupted_ladder(close, between);
        run.close_goes_first(50, "type=MARKET");
        run.succeeded(2);
        run.succeeded(LADDER);
    }
}

/// TEAL-1370: one-way mode takes `reduceOnly`; hedge mode refuses it and names the held side.
#[test]
fn a_close_order_reduces_in_both_position_modes() {
    for hedged in [false, true] {
        for (side, held) in [("sell", "LONG"), ("buy", "SHORT")] {
            let mut h = Harness::new();
            h.engine.store_mut().set_hedged(hedged);
            let mut order = limit();
            order["side"] = json!(side);
            order["close"] = json!(true);
            h.place(order);
            let url = h.take(Method::Post).url;
            let wanted = format!("positionSide={held}");
            assert_eq!(url.contains(&wanted), hedged, "{url}");
            assert_eq!(url.contains("reduceOnly=true"), !hedged, "{url}");
        }
    }
}
