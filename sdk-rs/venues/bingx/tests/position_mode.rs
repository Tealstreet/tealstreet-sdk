//! TEAL-1164: an unread position mode is unknown, never one-way.
use safe_cex_engine::model::{OrderStatus, PlaceOrderOpts, PositionSide};
use safe_cex_engine::{
    Action, Command, Engine, Event, HttpRequest, Notice, Outcome, Response, SocketId, TimerId,
    VenueError,
};
use safe_cex_venue_bingx::Bingx;
use serde_json::Value;
mod support;

const MODE: &str = "/openApi/swap/v1/positionSide/dual";
const LEVERAGE: &str = "/openApi/swap/v2/trade/leverage";
const PLACE: &str = "/openApi/swap/v2/trade/order";
const POSITIONS: &str = "/user/positions";
const HEDGED: &str = r#"{"code":0,"msg":"","data":{"dualSidePosition":"true"}}"#;
const ONE_WAY: &str = r#"{"code":0,"msg":"","data":{"dualSidePosition":"false"}}"#;
const BLANK: &str = r#"{"code":0,"msg":"","data":{"dualSidePosition":""}}"#;
const OK: &str = r#"{"code":0,"msg":"","data":{}}"#;
const HEDGE_REFUSAL: &str = r#"{"code":109400,"msg":"In the Hedge mode, the 'side' field can only be set to LONG, SHORT or ALL","data":{}}"#;
const ONE_WAY_ORDER_REFUSAL: &str = r#"{"code":109400,"msg":"In the One-way mode, the 'PositionSide' field can only be set to BOTH.","data":{}}"#;
const HEDGE_ORDER_REFUSAL: &str = r#"{"code":109400,"msg":"In the Hedge mode, the 'PositionSide' field can only be set to LONG or SHORT.","data":{}}"#;
const PLACED: &str = r#"{"code":0,"data":{"orderId":1}}"#;
const MARKETS: &str = r#"{"code":0,"data":[{"symbol":"BTC-USDT","asset":"BTC","currency":"USDT","status":1,"quantityPrecision":4,"pricePrecision":1,"tradeMinLimit":"0.0001","maxLongLeverage":125},{"symbol":"GOLDUSD-USDT","asset":"GOLDUSD","currency":"USDT","status":1,"quantityPrecision":4,"pricePrecision":1,"tradeMinLimit":"0.0001","maxLongLeverage":125},{"symbol":"SHUT-USDT","asset":"SHUT","currency":"USDT","status":25,"quantityPrecision":4,"pricePrecision":1,"tradeMinLimit":"0.0001","maxLongLeverage":125}]}"#;
const HEDGED_LIMIT: &str = r#"{"code":0,"data":{"orders":[{"orderId":77,"symbol":"BTC-USDT","type":"LIMIT","side":"BUY","status":"NEW","origQty":"0.2","executedQty":"0","price":"59000","positionSide":"LONG","timeInForce":"GTC"}]}}"#;

struct Rig {
    engine: Engine<Bingx>,
    now: f64,
    requests: Vec<HttpRequest>,
    socket: Option<SocketId>,
    timers: Vec<(TimerId, f64)>,
    done: Vec<Result<String, VenueError>>,
    malformed: usize,
    blank_reports: usize,
    frame_fed: bool,
}

impl Rig {
    fn build(frame_fed: bool) -> Self {
        let mut engine = support::engine(support::Options {
            key: Some("key".into()),
            secret: Some("secret".into()),
            ..Default::default()
        });
        if frame_fed {
            engine.set_frame_fed().unwrap();
        }
        let mut rig = Self {
            engine,
            now: 1000.,
            requests: Vec::new(),
            socket: None,
            timers: Vec::new(),
            done: Vec::new(),
            malformed: 0,
            blank_reports: 0,
            frame_fed,
        };
        rig.engine.start(rig.now);
        rig.collect();
        rig.answer("/quote/contracts", MARKETS);
        rig
    }
    /// The browser page engine reading its own account; startup's mode read is
    /// answered with `mode`, or left waiting.
    fn account(mode: Option<&str>) -> Self {
        Self::account_with_orders(mode, r#"{"code":0,"data":{"orders":[]}}"#)
    }
    fn account_with_orders(mode: Option<&str>, orders: &str) -> Self {
        let mut rig = Self::build(false);
        rig.answer("/user/auth/userDataStream", r#"{"listenKey":"key"}"#);
        rig.answer(
            "/quote/ticker",
            r#"{"code":0,"data":[{"symbol":"BTC-USDT","lastPrice":"60000","priceChangePercent":"1","volume":"12","quoteVolume":"720000"},{"symbol":"GOLDUSD-USDT","lastPrice":"4000","priceChangePercent":"1","volume":"12","quoteVolume":"48000"}]}"#,
        );
        rig.answer(
            "/quote/premiumIndex",
            r#"{"code":0,"data":[{"symbol":"BTC-USDT","markPrice":"60001","indexPrice":"60002","lastFundingRate":"0.01","nextFundingTime":1700000000000}]}"#,
        );
        if let Some(mode) = mode {
            rig.answer(MODE, mode);
        }
        rig.answer("/trade/openOrders", orders);
        rig.requests
            .retain(|r| mode.is_none() && r.url.contains(MODE));
        rig
    }
    fn collect(&mut self) {
        for action in safe_cex_engine::test_support::prepared_actions(&mut self.engine, self.now) {
            match action {
                Action::Http(request) => self.requests.push(request),
                Action::WsConnect { socket, .. } => self.socket = Some(socket),
                Action::SetTimer { timer, at_ms } => self.timers.push((timer, at_ms)),
                Action::ClearTimer { timer } => self.timers.retain(|(id, _)| *id != timer),
                Action::Notice(Notice::Event(event))
                    if event.code == safe_cex_engine::log::code::STREAM_MALFORMED =>
                {
                    self.malformed += 1;
                }
                Action::Notice(Notice::Event(event))
                    if event.code == safe_cex_engine::log::code::SETTING_CAUTION =>
                {
                    self.blank_reports += 1;
                }
                Action::Notice(Notice::CommandDone { result, .. }) => self.done.push(Ok(result)),
                Action::Notice(Notice::CommandFailed { error, .. }) => self.done.push(Err(error)),
                _ => {}
            }
        }
    }
    fn count(&self, path: &str) -> usize {
        self.requests
            .iter()
            .filter(|r| r.url.contains(path))
            .count()
    }
    fn take_last(&mut self, path: &str) -> HttpRequest {
        let at = self
            .requests
            .iter()
            .rposition(|r| r.url.contains(path))
            .unwrap_or_else(|| {
                panic!(
                    "missing {path}; have {:?}",
                    self.requests.iter().map(|r| &r.url).collect::<Vec<_>>()
                )
            });
        self.requests.remove(at)
    }
    fn answer_status(&mut self, path: &str, status: u16, body: &str) {
        let request = self.take_last(path);
        self.now += 1.;
        self.engine.handle(
            self.now,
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
    fn answer(&mut self, path: &str, body: &str) {
        self.answer_status(path, 200, body);
    }
    fn lose(&mut self, path: &str) {
        let request = self.take_last(path);
        self.now += 1.;
        self.engine.handle(
            self.now,
            Event::HttpFailed {
                request: request.id,
                error: "connection reset",
            },
        );
        self.collect();
    }
    fn command(&mut self, command: Command) {
        self.now += 1.;
        self.engine.handle(self.now, Event::Command(command));
        self.collect();
    }
    /// The account's next poll, two seconds on.
    fn poll(&mut self) {
        let due = self.now + 2_000.;
        while let Some(at) = self.timers.iter().position(|(_, at)| *at <= due) {
            let (timer, at) = self.timers.remove(at);
            self.now = self.now.max(at);
            self.engine.handle(self.now, Event::TimerFired { timer });
            self.collect();
        }
        self.now = due;
    }
    fn leverage(&mut self, side: Option<PositionSide>) {
        self.command(Command::SetLeverage {
            command: 1,
            symbol: "BTCUSDT".into(),
            leverage: 20.,
            side,
        });
    }
    fn place(&mut self, command: u32, order: &str) {
        let order: PlaceOrderOpts = serde_json::from_str(order).unwrap();
        self.command(Command::PlaceOrders {
            command,
            orders: vec![order],
        });
    }
    /// The one write waiting on `path`, answered with `body`.
    fn write(&mut self, path: &str, body: &str) -> Value {
        assert_eq!(self.count(path), 1, "exactly one write to {path}");
        let at = self
            .requests
            .iter()
            .position(|r| r.url.contains(path))
            .unwrap();
        let sent = serde_json::from_str(self.requests[at].body.as_deref().unwrap()).unwrap();
        self.answer(path, body);
        sent
    }
    /// The account's own mode read after BingX refused the stored mode. A frame-fed
    /// engine has none.
    fn own_read(&mut self, commands: usize) -> Option<HttpRequest> {
        assert_eq!(self.count(MODE), commands + usize::from(!self.frame_fed));
        (!self.frame_fed).then(|| self.take_last(MODE))
    }
    fn read_positions(&mut self, command: u32) {
        self.command(Command::Venue {
            command,
            action: safe_cex_engine::VenueAction::ReadPositions,
        });
    }
    fn failure(&self) -> &VenueError {
        self.done.last().expect("terminal").as_ref().unwrap_err()
    }
}

const LIMIT: &str =
    r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":0.01,"price":59000}"#;

/// BingX takes API orders on a non-crypto market only in hedge mode.
const NON_CRYPTO: [(&str, &str); 3] = [
    (
        r#"{"symbol":"GOLDUSDUSDT","type":"limit","side":"buy","amount":0.1,"price":3900}"#,
        "LONG",
    ),
    (
        r#"{"symbol":"GOLDUSDUSDT","type":"market","side":"sell","amount":0.1,"reduceOnly":true}"#,
        "LONG",
    ),
    (
        r#"{"symbol":"GOLDUSDUSDT","type":"market","side":"buy","amount":0.1,"close":true}"#,
        "SHORT",
    ),
];

/// A source snapshot that knows the mode as `hedged`.
fn source_frame(hedged: bool) -> Vec<u8> {
    let mut source = safe_cex_engine::Store::default();
    source.set_hedged(hedged);
    source.set_orders(Vec::new());
    let mut state = vec![2, 1];
    state.extend_from_slice(&0u32.to_le_bytes());
    let pending = source.take_pending();
    let mut writer = safe_cex_engine::wire::FrameWriter::new(Vec::new(), 0.);
    source.write(&pending, &mut writer);
    writer.venue_state(&state);
    writer.finish()
}

#[test]
fn leverage_reads_an_unread_mode_before_choosing_its_side() {
    for frame_fed in [false, true] {
        let mut rig = if frame_fed {
            Rig::build(true)
        } else {
            Rig::account(None)
        };
        rig.leverage(None);
        assert_eq!(rig.count(LEVERAGE), 0, "no side is guessed ({frame_fed})");
        rig.answer(MODE, HEDGED);
        assert_eq!(rig.write(LEVERAGE, OK)["side"], "LONG", "{frame_fed}");
        assert_eq!(rig.write(LEVERAGE, OK)["side"], "SHORT", "{frame_fed}");
        assert!(rig.done[0].is_ok(), "{:?}", rig.done);
        assert!(rig.engine.store().hedged());
    }
}

#[test]
fn leverage_reads_the_mode_again_after_the_startup_read_failed() {
    let mut rig = Rig::account(None);
    rig.lose(MODE);
    rig.requests.clear();
    rig.leverage(Some(PositionSide::Short));
    assert_eq!(rig.count(LEVERAGE), 0);
    rig.answer(MODE, HEDGED);
    assert_eq!(rig.write(LEVERAGE, OK)["side"], "SHORT");
    assert!(rig.done[0].is_ok(), "{:?}", rig.done);
}

#[test]
fn a_mode_read_as_one_way_still_uses_both() {
    let mut rig = Rig::account(None);
    rig.leverage(None);
    rig.answer(MODE, ONE_WAY);
    assert_eq!(rig.write(LEVERAGE, OK)["side"], "BOTH");
    assert!(rig.done[0].is_ok(), "{:?}", rig.done);
}

#[test]
fn an_unreadable_mode_refuses_before_any_write() {
    for (status, body) in [
        (200, r#"{"code":100410,"msg":"rate limited","data":{}}"#),
        (200, r#"{"code":0,"msg":"","data":{}}"#),
        (503, "unavailable"),
        (0, ""),
    ] {
        for order in [false, true] {
            let mut rig = Rig::build(true);
            if order {
                rig.place(1, LIMIT);
            } else {
                rig.leverage(None);
            }
            if status == 0 {
                rig.lose(MODE);
            } else {
                rig.answer_status(MODE, status, body);
            }
            assert!(rig.requests.is_empty(), "nothing was written");
            let error = rig.failure();
            assert_eq!(error.outcome, Some(Outcome::NotSent));
            assert!(error.message.contains("position mode"), "{error:?}");
        }
    }
}

#[test]
fn a_hedge_mode_refusal_rereads_the_mode_and_repeats_leverage_once() {
    for (side, sides) in [
        (None, &["LONG", "SHORT"][..]),
        (Some(PositionSide::Short), &["SHORT"][..]),
    ] {
        for frame_fed in [false, true] {
            let mut rig = if frame_fed {
                let mut rig = Rig::build(true);
                rig.engine
                    .apply_frame(rig.now, &source_frame(false), true)
                    .unwrap();
                rig.collect();
                rig
            } else {
                Rig::account(Some(ONE_WAY))
            };
            rig.leverage(side);
            assert_eq!(rig.write(LEVERAGE, HEDGE_REFUSAL)["side"], "BOTH");
            assert_eq!(rig.count(LEVERAGE), 0, "the mode is read first");
            rig.own_read(1);
            rig.answer(MODE, HEDGED);
            for native in sides {
                assert_eq!(rig.write(LEVERAGE, OK)["side"], *native);
            }
            assert_eq!(rig.count(LEVERAGE), 0);
            assert_eq!(rig.done.len(), 1);
            assert!(rig.done[0].is_ok(), "{:?}", rig.done);
            assert!(rig.engine.store().hedged());
        }
    }
}

#[test]
fn a_repeated_leverage_refusal_is_final() {
    let mut rig = Rig::account(Some(ONE_WAY));
    rig.leverage(None);
    rig.write(LEVERAGE, HEDGE_REFUSAL);
    rig.own_read(1);
    rig.answer(MODE, HEDGED);
    rig.write(LEVERAGE, HEDGE_REFUSAL);
    assert_eq!(rig.count(LEVERAGE), 0);
    assert_eq!(rig.done.len(), 1);
    assert_eq!(rig.failure().outcome, Some(Outcome::Rejected));
}

#[test]
fn a_reread_that_fails_or_still_says_one_way_keeps_bingxs_refusal() {
    for body in [
        ONE_WAY,
        BLANK,
        r#"{"code":100410,"msg":"rate limited"}"#,
        "",
    ] {
        let mut rig = Rig::account(Some(ONE_WAY));
        rig.leverage(None);
        rig.write(LEVERAGE, HEDGE_REFUSAL);
        rig.own_read(1);
        if body.is_empty() {
            rig.lose(MODE);
        } else {
            rig.answer(MODE, body);
        }
        assert_eq!(rig.count(LEVERAGE), 0, "never repeated on a guess");
        assert_eq!(rig.done.len(), 1);
        let error = rig.failure();
        assert_eq!(error.outcome, Some(Outcome::Rejected), "{error:?}");
        assert!(error.message.contains("In the Hedge mode"), "{error:?}");
    }
}

#[test]
fn another_109400_never_rereads_or_repeats() {
    let mut rig = Rig::account(Some(ONE_WAY));
    rig.leverage(None);
    rig.write(LEVERAGE, r#"{"code":109400,"msg":"invalid symbol"}"#);
    assert_eq!((rig.count(LEVERAGE), rig.count(MODE)), (0, 0));
    assert!(rig.done[0].is_err());
}

#[test]
fn a_server_failure_carrying_the_refusal_is_not_repeated() {
    let mut rig = Rig::account(Some(ONE_WAY));
    rig.leverage(None);
    rig.answer_status(LEVERAGE, 503, HEDGE_REFUSAL);
    assert_eq!(rig.count(LEVERAGE), 0);
    assert_eq!(rig.failure().outcome, Some(Outcome::Unknown));
}

#[test]
fn an_order_with_an_unread_mode_reads_it_then_names_the_right_side() {
    for (order, side) in [
        (LIMIT, "LONG"),
        (
            r#"{"symbol":"BTCUSDT","type":"market","side":"sell","amount":0.01,"reduceOnly":true}"#,
            "LONG",
        ),
        (
            r#"{"symbol":"BTCUSDT","type":"market","side":"buy","amount":0.01,"close":true}"#,
            "SHORT",
        ),
    ] {
        let mut rig = Rig::account(None);
        rig.place(1, order);
        assert_eq!(rig.count(PLACE), 0, "{order}");
        rig.answer(MODE, HEDGED);
        let sent = rig.write(PLACE, r#"{"code":0,"data":{"orderId":1}}"#);
        assert_eq!(sent["positionSide"], side, "{sent}");
        assert!(sent.get("reduceOnly").is_none(), "{sent}");
        assert!(rig.done[0].is_ok(), "{:?}", rig.done);
    }
}

#[test]
fn attached_legs_wait_for_the_mode_with_their_entry() {
    let mut rig = Rig::account(None);
    rig.place(
        1,
        r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":0.01,"price":59000,"stopLoss":58000,"takeProfit":62000}"#,
    );
    assert_eq!(rig.count(PLACE), 0);
    rig.answer(MODE, HEDGED);
    for id in 1..=3 {
        let sent = rig.write(PLACE, &format!(r#"{{"code":0,"data":{{"orderId":{id}}}}}"#));
        assert_eq!(sent["positionSide"], "LONG", "{sent}");
        assert!(sent.get("reduceOnly").is_none(), "{sent}");
    }
}

#[test]
fn an_order_refused_for_its_mode_is_never_resent_and_the_next_one_reads_the_mode() {
    for (stored, refusal, actual, side) in [
        (ONE_WAY, HEDGE_ORDER_REFUSAL, HEDGED, "LONG"),
        (HEDGED, ONE_WAY_ORDER_REFUSAL, ONE_WAY, "BOTH"),
    ] {
        for frame_fed in [false, true] {
            let mut rig = if frame_fed {
                let mut rig = Rig::build(true);
                rig.engine
                    .apply_frame(rig.now, &source_frame(stored == HEDGED), true)
                    .unwrap();
                rig.collect();
                rig
            } else {
                Rig::account(Some(stored))
            };
            rig.place(1, LIMIT);
            rig.write(PLACE, refusal);
            assert_eq!(rig.count(PLACE), 0, "an order is never resent");
            assert_eq!(rig.failure().outcome, Some(Outcome::Rejected));
            rig.own_read(0);
            if frame_fed {
                // The source repeats the mode BingX just refused.
                rig.engine
                    .apply_frame(rig.now, &source_frame(stored == HEDGED), true)
                    .unwrap();
                rig.collect();
            }
            rig.place(2, LIMIT);
            assert_eq!(rig.count(PLACE), 0, "the refused mode is unknown");
            rig.answer(MODE, actual);
            let sent = rig.write(PLACE, r#"{"code":0,"data":{"orderId":1}}"#);
            assert_eq!(sent["positionSide"], side, "{sent}");
        }
    }
}

#[test]
fn a_moved_order_whose_side_contradicts_the_stored_mode_reads_it_first() {
    for actual in [HEDGED, ONE_WAY] {
        // The open order names LONG, so a stored one-way mode is wrong.
        let mut rig = Rig::account_with_orders(Some(ONE_WAY), HEDGED_LIMIT);
        assert_eq!(
            rig.engine.store().order("77").unwrap().status,
            OrderStatus::Open
        );
        rig.command(Command::AmendOrder {
            command: 1,
            id: "77".into(),
            price: Some(58_000.),
            amount: None,
        });
        assert_eq!((rig.count(MODE), rig.requests.len()), (1, 1));
        rig.answer(MODE, actual);
        if actual == HEDGED {
            assert_eq!(rig.count("/tradingRules"), 1, "the move goes on");
        } else {
            assert_eq!(rig.count("/trade/"), 0);
            assert_eq!(rig.failure().outcome, Some(Outcome::NotSent));
        }
    }
}

/// Engines whose saved mode is one-way: the page's own account, then frame-fed.
fn saved_one_way() -> [Rig; 2] {
    let mut fed = Rig::build(true);
    fed.engine
        .apply_frame(fed.now, &source_frame(false), true)
        .unwrap();
    fed.collect();
    [Rig::account(Some(ONE_WAY)), fed]
}

#[test]
fn a_non_crypto_order_goes_through_when_the_saved_one_way_mode_is_really_hedge() {
    for (order, side) in NON_CRYPTO {
        for mut rig in saved_one_way() {
            rig.place(1, order);
            assert_eq!((rig.count(PLACE), rig.count(MODE)), (0, 1), "{order}");
            rig.answer(MODE, HEDGED);
            let sent = rig.write(PLACE, r#"{"code":0,"data":{"orderId":1}}"#);
            assert_eq!(sent["positionSide"], side, "{sent}");
            assert_eq!(rig.count(MODE), 0, "one read");
            assert!(rig.done[0].is_ok(), "{:?}", rig.done);
        }
    }
}

#[test]
fn a_non_crypto_order_on_a_really_one_way_account_is_refused_after_one_read() {
    for (order, _) in NON_CRYPTO {
        for mut rig in saved_one_way() {
            rig.place(1, order);
            assert_eq!(rig.count(MODE), 1, "{order}");
            rig.answer(MODE, ONE_WAY);
            assert_eq!((rig.count(PLACE), rig.count(MODE)), (0, 0), "{order}");
            assert_eq!(rig.done.len(), 1);
            let error = rig.failure();
            assert_eq!(error.outcome, Some(Outcome::NotSent), "{error:?}");
            assert!(error.message.contains("non-crypto"), "{error:?}");
        }
    }
}

#[test]
fn a_non_crypto_order_is_refused_as_not_sent_when_the_mode_read_fails() {
    for (order, _) in NON_CRYPTO {
        for body in [r#"{"code":100410,"msg":"rate limited","data":{}}"#, ""] {
            for mut rig in saved_one_way() {
                rig.place(1, order);
                if body.is_empty() {
                    rig.lose(MODE);
                } else {
                    rig.answer(MODE, body);
                }
                assert_eq!((rig.count(PLACE), rig.count(MODE)), (0, 0), "{order}");
                assert_eq!(rig.done.len(), 1);
                let error = rig.failure();
                assert_eq!(error.outcome, Some(Outcome::NotSent), "{error:?}");
                assert!(error.message.contains("couldn’t be read"), "{error:?}");
            }
        }
    }
}

#[test]
fn non_crypto_leverage_goes_through_when_the_saved_one_way_mode_is_really_hedge() {
    for mut rig in saved_one_way() {
        rig.command(Command::SetLeverage {
            command: 1,
            symbol: "GOLDUSDUSDT".into(),
            leverage: 20.,
            side: None,
        });
        assert_eq!(rig.write(LEVERAGE, HEDGE_REFUSAL)["side"], "BOTH");
        rig.own_read(1);
        rig.answer(MODE, HEDGED);
        assert_eq!(rig.write(LEVERAGE, OK)["side"], "LONG");
        assert_eq!(rig.write(LEVERAGE, OK)["side"], "SHORT");
        assert_eq!(rig.count(MODE), 0);
        assert!(rig.done[0].is_ok(), "{:?}", rig.done);
    }
}

#[test]
fn only_a_saved_one_way_mode_on_a_non_crypto_market_is_read_again() {
    let mut rig = Rig::account(Some(ONE_WAY));
    rig.place(1, LIMIT);
    assert_eq!((rig.count(PLACE), rig.count(MODE)), (1, 0));
    let mut rig = Rig::account(Some(HEDGED));
    rig.place(1, NON_CRYPTO[0].0);
    assert_eq!((rig.count(PLACE), rig.count(MODE)), (1, 0));
}

#[test]
fn a_non_crypto_limit_on_a_one_way_account_is_never_cancelled_for_a_refused_move() {
    for reduce_only in [false, true] {
        let mut rig = Rig::account_with_orders(
            Some(ONE_WAY),
            &format!(
                r#"{{"code":0,"data":{{"orders":[{{"orderId":78,"symbol":"GOLDUSD-USDT","type":"LIMIT","side":"SELL","status":"NEW","origQty":"0.2","executedQty":"0","price":"4100","positionSide":"BOTH","reduceOnly":{reduce_only},"timeInForce":"GTC"}}]}}}}"#
            ),
        );
        rig.command(Command::AmendOrder {
            command: 1,
            id: "78".into(),
            price: Some(4_200.),
            amount: None,
        });
        assert_eq!((rig.count(MODE), rig.requests.len()), (1, 1));
        rig.answer(MODE, ONE_WAY);
        let sent: Vec<_> = rig.requests.iter().map(|r| &r.url).collect();
        assert!(sent.is_empty(), "reduce-only {reduce_only}: {sent:?}");
        let error = rig.failure();
        assert_eq!(error.outcome, Some(Outcome::NotSent), "{error:?}");
        assert!(error.message.contains("non-crypto"), "{error:?}");
        assert_eq!(
            rig.engine.store().order("78").unwrap().status,
            OrderStatus::Open
        );
    }
}

#[test]
fn an_account_bingx_always_answers_blank_trades_one_way_after_a_second_read() {
    for blank in [r#""""#, "null"] {
        let body = format!(r#"{{"code":0,"msg":"","data":{{"dualSidePosition":{blank}}}}}"#);
        let mut rig = Rig::account(None);
        rig.answer(MODE, &body);
        assert_eq!((rig.count(MODE), rig.blank_reports), (1, 0), "read again");
        rig.answer(MODE, &body);
        rig.answer(
            POSITIONS,
            r#"{"code":0,"data":[{"symbol":"BTC-USDT","positionAmt":"0.1","positionSide":"BOTH","avgPrice":"60000","unrealizedProfit":"10","leverage":20,"isolated":false,"liquidationPrice":50000,"initialMargin":"300"}]}"#,
        );
        assert_eq!(rig.engine.store().positions().len(), 1, "{blank}");
        assert!(!rig.engine.store().hedged());
        for _ in 0..5 {
            rig.poll();
        }
        assert_eq!((rig.malformed, rig.count(MODE)), (0, 0), "{blank}");

        rig.place(1, LIMIT);
        assert_eq!(rig.count(MODE), 0, "{blank}");
        let sent = rig.write(PLACE, PLACED);
        assert_eq!(sent["positionSide"], "BOTH", "{sent}");
        rig.leverage(None);
        assert_eq!(rig.write(LEVERAGE, OK)["side"], "BOTH");
        assert!(rig.done.iter().all(Result::is_ok), "{:?}", rig.done);
        assert_eq!(rig.blank_reports, 1);

        // After a refusal the next command's own read is blank twice too.
        rig.place(2, LIMIT);
        rig.write(PLACE, HEDGE_ORDER_REFUSAL);
        rig.place(3, LIMIT);
        assert_eq!((rig.count(PLACE), rig.count(MODE)), (0, 2));
        while rig.count(MODE) > 0 {
            rig.answer(MODE, &body);
        }
        assert_eq!(rig.write(PLACE, PLACED)["positionSide"], "BOTH");
        assert_eq!(rig.blank_reports, 1, "said once, whichever read met it");
    }
}

/// The command's own read, with no account to settle it first.
#[test]
fn a_command_reads_a_blank_mode_once_more() {
    for (second, side, reports) in [(BLANK, "BOTH", 1), (HEDGED, "LONG", 0)] {
        let mut rig = Rig::build(true);
        rig.place(1, LIMIT);
        rig.place(2, LIMIT);
        rig.answer(MODE, BLANK);
        assert_eq!((rig.count(PLACE), rig.count(MODE)), (0, 1));
        assert_eq!(rig.blank_reports, 0);
        rig.answer(MODE, second);
        assert_eq!((rig.count(PLACE), rig.count(MODE)), (2, 0));
        assert_eq!(rig.blank_reports, reports);
        while rig.count(PLACE) > 0 {
            let sent = rig.take_last(PLACE).body.unwrap();
            assert!(
                sent.contains(&format!(r#""positionSide":"{side}""#)),
                "{sent}"
            );
        }
    }
}

#[test]
fn a_blank_answer_then_a_failed_read_refuses_before_any_write() {
    let mut rig = Rig::build(true);
    rig.place(1, LIMIT);
    rig.answer(MODE, BLANK);
    rig.lose(MODE);
    assert!(rig.requests.is_empty(), "nothing was written");
    assert_eq!(rig.failure().outcome, Some(Outcome::NotSent));
}

#[test]
fn commands_share_one_mode_read() {
    for frame_fed in [false, true] {
        let mut rig = if frame_fed {
            Rig::build(true)
        } else {
            let mut rig = Rig::account(None);
            rig.lose(MODE);
            rig.requests.clear();
            rig
        };
        rig.place(2, LIMIT);
        rig.place(3, LIMIT);
        rig.leverage(Some(PositionSide::Short));
        assert_eq!((rig.count(MODE), rig.requests.len()), (1, 1), "{frame_fed}");
        rig.answer(MODE, HEDGED);
        assert_eq!((rig.count(PLACE), rig.count(MODE)), (2, 0), "{frame_fed}");
        for _ in 0..2 {
            let sent = rig.take_last(PLACE);
            assert!(sent.body.unwrap().contains(r#""positionSide":"LONG""#));
        }
        assert_eq!(rig.write(LEVERAGE, OK)["side"], "SHORT");
    }
}

#[test]
fn a_failed_shared_read_refuses_every_waiting_command_and_the_next_one_reads() {
    let mut rig = Rig::build(true);
    for command in 1..=3 {
        rig.place(command, LIMIT);
    }
    rig.lose(MODE);
    assert!(rig.requests.is_empty(), "nothing was written");
    assert_eq!(rig.done.len(), 3);
    for result in &rig.done {
        let error = result.as_ref().unwrap_err();
        assert_eq!(error.outcome, Some(Outcome::NotSent), "{error:?}");
        assert!(error.message.contains("position mode"), "{error:?}");
    }
    rig.place(4, LIMIT);
    rig.answer(MODE, HEDGED);
    assert_eq!(rig.write(PLACE, PLACED)["positionSide"], "LONG");
}

#[test]
fn a_shared_read_overtaken_by_a_mode_write_runs_every_command_with_the_written_mode() {
    let mut rig = Rig::build(true);
    rig.place(1, LIMIT);
    rig.place(2, LIMIT);
    let read = rig.take_last(MODE);
    rig.command(Command::SetPositionMode {
        command: 3,
        hedged: true,
        symbol: None,
    });
    rig.answer(MODE, OK);
    rig.requests.retain(|r| !r.url.contains(MODE));
    rig.requests.push(read);
    rig.answer(MODE, ONE_WAY);
    assert_eq!(rig.count(PLACE), 2);
    for _ in 0..2 {
        let sent = rig.take_last(PLACE);
        assert!(sent.body.unwrap().contains(r#""positionSide":"LONG""#));
    }
}

/// The read may have been answered before the refusal, so it proves nothing.
#[test]
fn a_mode_read_overtaken_by_a_refusal_never_chooses_a_side() {
    for mut rig in saved_one_way() {
        rig.place(1, LIMIT);
        rig.place(2, NON_CRYPTO[0].0);
        let read = rig.take_last(MODE);
        rig.write(PLACE, HEDGE_ORDER_REFUSAL);
        rig.own_read(0);
        rig.requests.push(read);
        // Hedge would let this market's order through if the answer were believed.
        rig.answer(MODE, HEDGED);
        assert_eq!(rig.count(PLACE), 0);
        let error = rig.failure();
        assert_eq!(error.outcome, Some(Outcome::NotSent), "{error:?}");
        assert!(error.message.contains("couldn’t be read"), "{error:?}");
    }
}

/// A close first reads its position fresh; a refused mode must not stop that.
#[test]
fn a_close_right_after_a_mode_refusal_still_reads_its_position() {
    let row = r#"{"code":0,"data":[{"symbol":"BTC-USDT","positionAmt":"0.1","positionSide":"LONG","avgPrice":"60000","unrealizedProfit":"10","leverage":20,"isolated":false,"liquidationPrice":50000,"initialMargin":"300"}]}"#;
    let mut rig = Rig::account(None);
    rig.answer(MODE, ONE_WAY);
    rig.answer(POSITIONS, r#"{"code":0,"data":[]}"#);
    rig.place(1, LIMIT);
    rig.write(PLACE, HEDGE_ORDER_REFUSAL);
    assert_eq!(rig.count(MODE), 1, "read again at once");
    rig.done.clear();
    // The second close comes after a row that contradicts the refused mode.
    for command in 2..=3 {
        rig.read_positions(command);
        assert_eq!(rig.count(POSITIONS), 1, "{:?}", rig.done);
        rig.answer(POSITIONS, row);
        assert!(rig.done.pop().expect("terminal").is_ok());
        assert_eq!(rig.count(MODE), 1);
    }
    rig.answer(MODE, HEDGED);
    rig.place(
        4,
        r#"{"symbol":"BTCUSDT","type":"market","side":"sell","amount":0.1,"close":true}"#,
    );
    assert_eq!(rig.write(PLACE, PLACED)["positionSide"], "LONG");
}

#[test]
fn a_blank_answer_never_replaces_a_stored_hedge_mode() {
    let mut rig = Rig::account(Some(HEDGED));
    rig.command(Command::Venue {
        command: 9,
        action: safe_cex_engine::VenueAction::RefreshSettings { symbol: None },
    });
    rig.answer(MODE, BLANK);
    assert!(rig.engine.store().hedged());
    rig.place(1, LIMIT);
    assert_eq!(rig.count(MODE), 0, "blank says nothing against the mode");
    let sent = rig.write(PLACE, ONE_WAY_ORDER_REFUSAL);
    assert_eq!(sent["positionSide"], "LONG", "{sent}");

    // Now BingX refused it, so the account reads it, twice when blank.
    rig.answer(MODE, BLANK);
    assert!(rig.engine.store().hedged());
    rig.place(2, LIMIT);
    assert_eq!((rig.count(PLACE), rig.count(MODE)), (0, 2), "still unread");
    rig.answer(MODE, BLANK);
    rig.answer(MODE, BLANK);
    assert!(rig.engine.store().hedged());
    let sent = rig.write(PLACE, PLACED);
    assert_eq!(sent["positionSide"], "LONG", "{sent}");
    rig.requests.retain(|r| r.url.contains(MODE));
    while rig.count(MODE) > 0 {
        rig.answer(MODE, BLANK);
    }
    assert!(rig.engine.store().hedged());
}

#[test]
fn a_mode_read_overtaken_by_a_mode_write_never_replaces_it() {
    for mut rig in saved_one_way() {
        rig.place(1, NON_CRYPTO[0].0);
        let read = rig.take_last(MODE);
        rig.command(Command::SetPositionMode {
            command: 2,
            hedged: true,
            symbol: None,
        });
        rig.answer(MODE, OK);
        rig.requests.retain(|r| !r.url.contains(MODE));
        rig.requests.push(read);
        rig.answer(MODE, ONE_WAY);
        assert!(rig.engine.store().hedged(), "the write is newer");
        let sent = rig.write(PLACE, r#"{"code":0,"data":{"orderId":1}}"#);
        assert_eq!(sent["positionSide"], "LONG", "{sent}");
        assert!(rig.done.iter().all(Result::is_ok), "{:?}", rig.done);
    }
}

#[test]
fn bingxs_non_crypto_refusal_makes_the_saved_hedge_mode_unknown() {
    for code in [100400, 109400] {
        let mut rig = Rig::account(Some(HEDGED));
        rig.place(1, NON_CRYPTO[0].0);
        rig.write(
            PLACE,
            &format!(
                r#"{{"code":{code},"msg":"Non-crypto symbol with one-way mode not support openapi and copy trade","data":{{}}}}"#
            ),
        );
        assert_eq!(rig.count(PLACE), 0, "never resent");
        assert_eq!(rig.failure().outcome, Some(Outcome::Rejected));
        rig.own_read(0);
        rig.place(2, LIMIT);
        assert_eq!((rig.count(PLACE), rig.count(MODE)), (0, 1), "{code}");
        rig.answer(MODE, ONE_WAY);
        let sent = rig.write(PLACE, r#"{"code":0,"data":{"orderId":1}}"#);
        assert_eq!(sent["positionSide"], "BOTH", "{sent}");
    }
}

#[test]
fn a_mode_the_account_learned_from_a_command_loads_positions() {
    let mut rig = Rig::account(None);
    rig.lose(MODE);
    rig.requests.clear();
    rig.leverage(None);
    rig.answer(MODE, HEDGED);
    assert_eq!(rig.count(POSITIONS), 1);
}

#[test]
fn cancels_and_size_changes_never_wait_for_the_mode() {
    let mut rig = Rig::account_with_orders(None, HEDGED_LIMIT);
    rig.requests.clear();
    rig.command(Command::AmendOrder {
        command: 1,
        id: "77".into(),
        price: None,
        amount: Some(0.3),
    });
    assert_eq!((rig.count("/trade/amend"), rig.count(MODE)), (1, 0));
}

#[test]
fn a_leverage_reread_overtaken_by_a_mode_write_uses_the_written_mode() {
    for mut rig in saved_one_way() {
        rig.leverage(None);
        rig.write(LEVERAGE, HEDGE_REFUSAL);
        rig.own_read(1);
        let read = rig.take_last(MODE);
        rig.command(Command::SetPositionMode {
            command: 2,
            hedged: true,
            symbol: None,
        });
        rig.answer(MODE, OK);
        rig.requests.retain(|r| !r.url.contains(MODE));
        rig.requests.push(read);
        rig.answer(MODE, ONE_WAY);
        assert!(rig.engine.store().hedged(), "the write is newer");
        assert_eq!(rig.write(LEVERAGE, OK)["side"], "LONG");
        assert_eq!(rig.write(LEVERAGE, OK)["side"], "SHORT");
        assert!(rig.done.iter().all(Result::is_ok), "{:?}", rig.done);
    }
}

#[test]
fn a_limit_on_a_closed_market_is_never_cancelled_for_a_refused_move() {
    let mut rig =
        Rig::account_with_orders(Some(HEDGED), &HEDGED_LIMIT.replace("BTC-USDT", "SHUT-USDT"));
    rig.command(Command::AmendOrder {
        command: 1,
        id: "77".into(),
        price: Some(58_000.),
        amount: None,
    });
    let sent: Vec<_> = rig.requests.iter().map(|r| &r.url).collect();
    assert!(sent.is_empty(), "{sent:?}");
    let error = rig.failure();
    assert_eq!(error.outcome, Some(Outcome::NotSent), "{error:?}");
    assert!(error.message.contains("not active"), "{error:?}");
}
