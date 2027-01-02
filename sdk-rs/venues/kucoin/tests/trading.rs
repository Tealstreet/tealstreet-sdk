// Rule 5 (Sam, 2026-11-20): display wording only; outcome and no-retry checks stay.
//! Oracles: KuCoin Classic Futures Add Order, Add TP/SL Order, Cancel Order,
//! Switch Position Mode; safe-cex native-lot and client-ID contracts.
use safe_cex_engine::error::Protection;
use safe_cex_engine::model::*;
use safe_cex_engine::{
    Action, Command, Engine, Event, HttpRequest, Method, Notice, Outcome, Response,
};
mod support;
use safe_cex_venue_kucoin::Kucoin;
use support::credentials::Options;

#[path = "trading/allocation.rs"]
mod allocation;
#[path = "trading/limit_band.rs"]
mod limit_band;

#[path = "trading/unknown_hook.rs"]
mod unknown_hook;

struct Harness {
    engine: Engine<Kucoin>,
    actions: Vec<Action>,
    failures: Vec<safe_cex_engine::VenueError>,
    now: f64,
    quote_socket: Option<safe_cex_engine::SocketId>,
}
/// Records a failure and renders it as the plain text the host shows.
fn plain(action: Action, failures: &mut Vec<safe_cex_engine::VenueError>) -> Action {
    match action {
        Action::Notice(Notice::CommandFailed { command, error }) => {
            failures.push(error.clone());
            Action::Notice(Notice::CommandFailed { command, error })
        }
        action => action,
    }
}

impl Harness {
    fn new() -> Self {
        Self::with_source(17)
    }
    fn with_source(seed: u64) -> Self {
        let mut engine = support::credentials::with_seed(
            Options {
                key: Some("documented-test-key".into()),
                secret: Some("documented-test-secret".into()),
                passphrase: Some("documented-test-passphrase".into()),
                ..Default::default()
            },
            Kucoin::new,
            seed,
        );
        engine.store_mut().set_markets(vec![Market {
            id: "XBTUSDTM".into(),
            symbol: "BTCUSDT".into(),
            pretty_symbol: None,
            base: "BTC".into(),
            quote: "USDT".into(),
            active: true,
            precision: Precision {
                amount: 1.0,
                price: 0.1,
            },
            limits: Limits {
                amount: MinMax {
                    min: 1.0,
                    max: 1000.0,
                },
                leverage: MinMax {
                    min: 1.0,
                    max: 100.0,
                },
                price: None,
            },
            contract_size: Some(0.001),
            is_expiring: Some(false),
            is_inverse: Some(false),
            is_spot: None,
            is_perpetual: None,
            is_read_only: None,
            isolated_only: None,
            reduce_only_market: false,
            taker_fee: None,
            maker_fee: None,
        }]);
        Self {
            engine,
            actions: vec![],
            failures: vec![],
            now: 1_700_000_000_000.0,
            quote_socket: None,
        }
    }
    fn event(&mut self, event: Event<'_>) {
        self.engine.handle(self.now, event);
        let mut receipts = Vec::new();
        for action in
            safe_cex_engine::test_support::prepared_actions(&mut self.engine, self.now).into_iter()
        {
            if let Action::Notice(Notice::CommandProgress {
                receipts: actual, ..
            }) = &action
            {
                receipts.extend(actual.clone());
            }
            if let Action::Http(request) = &action {
                // a host refuses a write it cannot match to its command (TEAL-1617)
                #[cfg(not(target_arch = "wasm32"))]
                if request.method != Method::Get {
                    let named = !self.engine.http_write_commands(request.id).is_empty();
                    let token = request.url.contains("/bullet-");
                    assert_ne!(named, token, "{}", request.url);
                    assert!(!self.engine.http_write_unnamed(request.id));
                }
                let body = request
                    .body
                    .as_deref()
                    .and_then(|body| serde_json::from_str::<serde_json::Value>(body).ok());
                let expected: Vec<_> = body
                    .as_ref()
                    .and_then(|body| body["clientOid"].as_str())
                    .map(|id| OrderIdentityReceipt {
                        symbol: "BTCUSDT".into(),
                        kind: OrderIdentityKind::ClientOrderId,
                        identity: id.into(),
                    })
                    .into_iter()
                    .collect();
                assert_eq!(
                    std::mem::take(&mut receipts),
                    expected,
                    "actual KuCoin clientOid must be receipted before dispatch"
                );
            }
            let action = plain(action, &mut self.failures);
            self.actions.push(action);
        }
    }
    fn command(&mut self, command: Command) {
        self.event(Event::Command(command));
    }
    fn take(&mut self, path: &str) -> HttpRequest {
        let index = self
            .actions
            .iter()
            .position(|a| matches!(a,Action::Http(r) if r.url.contains(path)))
            .unwrap_or_else(|| panic!("missing {path}: {:?}", self.actions));
        let Action::Http(request) = self.actions.remove(index) else {
            unreachable!()
        };
        request
    }
    fn has(&self, path: &str) -> bool {
        self.actions
            .iter()
            .any(|a| matches!(a,Action::Http(r) if r.url.contains(path)))
    }
    fn response(&mut self, request: &HttpRequest, status: u16, body: &str) {
        self.event(Event::HttpResponse {
            request: request.id,
            response: Response {
                status,
                headers: "",
                body,
            },
        });
    }
    fn reply(&mut self, path: &str, body: &str) {
        let request = self.take(path);
        self.response(&request, 200, body);
    }
    fn pace(&mut self) {
        if !self
            .actions
            .iter()
            .any(|a| matches!(a, Action::SetTimer { at_ms, .. } if *at_ms == self.now + 20.0))
            && self.actions.iter().any(|a| {
                matches!(
                    a,
                    Action::Notice(Notice::CommandDone { .. } | Notice::CommandFailed { .. })
                )
            })
        {
            return; // Managed Plan terminals finish in their final callback.
        }
        self.advance(20.0);
    }
    fn advance(&mut self, delay: f64) {
        let index = self
            .actions
            .iter()
            .position(|a| matches!(a,Action::SetTimer{at_ms,..} if *at_ms==self.now+delay))
            .unwrap_or_else(|| panic!("missing pacing timer: {:?}", self.actions));
        let Action::SetTimer { timer, at_ms } = self.actions.remove(index) else {
            unreachable!()
        };
        self.now = at_ms;
        self.event(Event::TimerFired { timer });
    }
    fn metadata(&mut self, hedged: bool, margin: &str) {
        self.metadata_replies(hedged, margin);
        self.pace();
    }
    /// The metadata reads answered; the write they gate is paced next.
    fn metadata_replies(&mut self, hedged: bool, margin: &str) {
        assert!(!self.has("/api/v1/orders"));
        self.reply(
            "getMarginMode",
            &format!(r#"{{"code":"200000","data":{{"marginMode":"{margin}"}}}}"#),
        );
        self.reply(
            "getPositionMode",
            if hedged {
                r#"{"code":"200000","data":{"positionMode":1}}"#
            } else {
                r#"{"code":"200000","data":{"positionMode":0}}"#
            },
        );
        if margin == "CROSS" {
            self.reply(
                "getCrossUserLeverage",
                r#"{"code":"200000","data":{"leverage":5}}"#,
            );
        }
    }
    fn done(&self, command: u32) -> Result<String, String> {
        self.actions
            .iter()
            .find_map(|a| match a {
                Action::Notice(Notice::CommandDone {
                    command: id,
                    result,
                }) if *id == command => Some(Ok(result.clone())),
                Action::Notice(Notice::CommandFailed { command: id, error }) if *id == command => {
                    Some(Err(error.legacy_text()))
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("no result for {command}: {:?}", self.actions))
    }
    fn set_order(&mut self, id: &str, kind: OrderType, remaining_native: f64) {
        self.engine.store_mut().upsert_order(Order {
            id: id.into(),
            parent_id: None,
            status: OrderStatus::Open,
            symbol: "BTCUSDT".into(),
            kind,
            side: OrderSide::Buy,
            price: 100.0,
            amount: 0.01,
            filled: 0.004,
            remaining: remaining_native * 0.001,
            reduce_only: false,
            close: Some(false),
            client_order_id: Some("original-caller".into()),
            time_in_force: Some(TimeInForce::GoodTillCancel),
            last_update: self.now,
            trigger_type: Some(StopTriggerType::MarkPrice),
            take_profit: None,
            stop_loss: None,
            extra: Some(OrderExtra {
                remaining_native: Some(remaining_native),
                ..Default::default()
            }),
        });
    }
    /// Real native field receipts, including unchanged prices, on a public socket.
    fn fresh_ticker(&mut self, price: f64) {
        if self.quote_socket.is_none() {
            let orders = self.engine.store().orders().to_vec();
            let positions = self.engine.store().positions().to_vec();
            let setting = self.engine.store().setting("BTCUSDT");
            *self.engine.store_mut() = safe_cex_engine::Store::default();
            self.engine.start(self.now);
            self.event(Event::PollCeilingChanged { ceiling_ms: None });
            self.reply("/contracts/active", r#"{"code":"200000","data":[{"symbol":"XBTUSDTM","baseCurrency":"BTC","quoteCurrency":"USDT","settleCurrency":"USDT","status":"Open","lotSize":1,"tickSize":0.1,"multiplier":0.001,"maxOrderQty":1000,"maxLeverage":100}]}"#);
            self.reply(
                "/allTickers",
                r#"{"code":"200000","data":[{"symbol":"XBTUSDTM","price":"100"}]}"#,
            );
            let request = self.take("/bullet-public");
            self.response(&request, 200, r#"{"code":"200000","data":{"token":"public-test-token","instanceServers":[{"endpoint":"wss://example.test/public","pingInterval":18000,"pingTimeout":10000}]}}"#);
            let socket = self
                .actions
                .iter()
                .find_map(|a| match a {
                    Action::WsConnect { socket, .. } => Some(*socket),
                    _ => None,
                })
                .expect("real public socket");
            self.event(Event::WsOpened { socket });
            self.event(Event::WsMessage {
                socket,
                text: r#"{"type":"welcome"}"#,
            });
            self.quote_socket = Some(socket);
            for order in orders {
                self.engine.store_mut().upsert_order(order);
            }
            self.engine.store_mut().set_positions(positions);
            if let Some(setting) = setting {
                self.engine
                    .store_mut()
                    .replace_settings([("BTCUSDT", setting)]);
            }
            self.actions.clear();
        }
        let socket = self.quote_socket.unwrap();
        let instrument = format!(
            r#"{{"type":"message","topic":"/contract/instrument:XBTUSDTM","data":{{"markPrice":{price},"indexPrice":{price}}}}}"#
        );
        self.event(Event::WsMessage {
            socket,
            text: &instrument,
        });
        let snapshot = format!(
            r#"{{"type":"message","topic":"/contractMarket/snapshot:XBTUSDTM","data":{{"symbol":"XBTUSDTM","lastPrice":{price}}}}}"#
        );
        self.event(Event::WsMessage {
            socket,
            text: &snapshot,
        });
    }
    fn confirm_cancel(&mut self, id: &str, size: f64, filled: f64) {
        let request = self.take(&format!("/api/v1/orders/{id}"));
        assert_eq!(request.method, Method::Get);
        self.response(&request, 200, &format!(
            r#"{{"code":"200000","data":{{"id":"{id}","isActive":false,"cancelExist":true,"status":"done","size":{size},"filledSize":{filled}}}}}"#
        ));
        self.pace();
    }
    /// KuCoin's live band, read before a limit amend's cancel, admits its replacement.
    fn in_band(&mut self) {
        self.band(
            200,
            r#"{"code":"200000","data":{"symbol":"XBTUSDTM","buyLimit":1000000,"sellLimit":0.1}}"#,
        );
    }
    fn band(&mut self, status: u16, body: &str) {
        assert!(
            !self.has("/api/v1/orders/"),
            "nothing is cancelled before the band read"
        );
        let request = self.take("/api/v1/contracts/XBTUSDTM");
        assert_eq!(request.method, Method::Get);
        self.response(&request, status, body);
        if self
            .actions
            .iter()
            .any(|a| matches!(a, Action::SetTimer { at_ms, .. } if *at_ms == self.now + 20.0))
        {
            self.advance(20.0);
        }
    }
}
fn order() -> PlaceOrderOpts {
    serde_json::from_str(r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":10,"price":100.04,"clientOrderId":"caller_ABC-123"}"#).unwrap()
}
fn place(h: &mut Harness, orders: Vec<PlaceOrderOpts>) {
    h.command(Command::PlaceOrders { command: 1, orders });
}

#[test]
fn provider_refusal_is_not_sent_and_releases_the_native_write_job() {
    let mut h = Harness::new();
    let provider = h.engine.signer().unwrap();
    h.engine
        .set_signer(Some(std::sync::Arc::new(
            support::credentials::RefuseWrites(provider.clone()),
        )))
        .unwrap();
    place(&mut h, vec![order()]);
    h.metadata(true, "CROSS");
    h.pace();
    assert!(!h.has("/api/v1/orders"));
    assert_eq!(
        h.failures.last().unwrap().outcome,
        Some(safe_cex_engine::Outcome::NotSent)
    );
    h.engine.set_signer(Some(provider)).unwrap();
    h.command(Command::PlaceOrders {
        command: 2,
        orders: vec![order()],
    });
    assert_eq!(h.take("/api/v1/orders").method, Method::Post);
}

#[test]
fn caller_id_native_lots_and_headless_metadata_are_preserved() {
    let mut h = Harness::new();
    place(&mut h, vec![order()]);
    h.metadata(true, "CROSS");
    let request = h.take("/api/v1/orders");
    let body = request.body.as_deref().unwrap();
    assert_eq!(request.method, Method::Post);
    for expected in [
        r#""symbol":"XBTUSDTM""#,
        r#""clientOid":"caller_ABC-123""#,
        r#""size":"10""#,
        r#""price":"100""#,
        r#""marginMode":"CROSS""#,
        r#""positionSide":"LONG""#,
        r#""leverage":5"#,
    ] {
        assert!(body.contains(expected), "{body} missing {expected}");
    }
    h.response(
        &request,
        200,
        r#"{"code":"200000","data":{"orderId":"9007199254740993"}}"#,
    );
    h.pace();
    assert_eq!(h.done(1), Ok(r#"["9007199254740993"]"#.into()));
}
#[test]
fn futures_native_alias_and_caller_or_generated_oid_have_exact_receipt_ownership() {
    for generated in [false, true] {
        let mut h = Harness::new();
        let mut opts = order();
        if generated {
            opts.client_order_id = None;
        }
        h.command(Command::PlaceOrders {
            command: 91,
            orders: vec![opts],
        });
        h.metadata(true, "CROSS");
        let receipt_at = h
            .actions
            .iter()
            .position(|action| {
                matches!(
                    action,
                    Action::Notice(Notice::CommandProgress { command: 91, .. })
                )
            })
            .unwrap();
        let write_at = h.actions.iter().position(|action| matches!(action, Action::Http(request) if request.url.ends_with("/api/v1/orders"))).unwrap();
        assert!(receipt_at < write_at);
        let Action::Notice(Notice::CommandProgress { receipts, .. }) = &h.actions[receipt_at]
        else {
            unreachable!()
        };
        let Action::Http(request) = &h.actions[write_at] else {
            unreachable!()
        };
        let payload: serde_json::Value =
            serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
        assert_eq!(payload["symbol"], "XBTUSDTM");
        assert_eq!(receipts.len(), 1);
        assert_eq!(receipts[0].symbol, "BTCUSDT");
        assert_eq!(receipts[0].identity, payload["clientOid"].as_str().unwrap());
        assert_eq!(receipts[0].kind, OrderIdentityKind::ClientOrderId);
    }
}
#[test]
fn caller_id_preflight_rejects_the_whole_batch_before_any_transport() {
    for invalid in [
        "",
        "bad space",
        "é",
        "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        "caller_ABC-123",
    ] {
        let mut h = Harness::new();
        let mut second = order();
        second.client_order_id = Some(invalid.into());
        place(&mut h, vec![order(), second]);
        assert!(!h.actions.iter().any(|a| matches!(a, Action::Http(_))));
        assert!(h.done(1).is_err());
    }
    let mut h = Harness::new();
    let mut second = order();
    second.stop_loss = Some(90.0);
    place(&mut h, vec![order(), second]);
    assert!(!h.actions.iter().any(|a| matches!(a, Action::Http(_))));
    assert!(h.done(1).is_err());
}
#[test]
fn unsupported_slippage_protection_rejects_the_entire_batch_before_transport() {
    for kind in [OrderType::Market, OrderType::Limit] {
        let mut h = Harness::new();
        let mut protected = order();
        protected.kind = kind;
        protected.client_order_id = None;
        protected.max_slippage_pct = Some(1.0);
        place(&mut h, vec![order(), protected]);
        assert!(!h.actions.iter().any(|a| matches!(a, Action::Http(_))));
        assert!(h.done(1).as_ref().unwrap_err().contains("slippage"));
    }
}
#[test]
fn bybit_execution_controls_reject_the_whole_batch_before_transport() {
    for bbo in [true, false] {
        let mut h = Harness::new();
        let mut protected = order();
        protected.client_order_id = None;
        if bbo {
            protected.bybit_bbo = Some(BybitBbo {
                side_type: "Queue".into(),
                level: 1.0,
            });
        } else {
            protected.bybit_slippage_tolerance_ticks = Some(5.0);
        }
        place(&mut h, vec![order(), protected]);
        assert!(!h.actions.iter().any(|a| matches!(a, Action::Http(_))));
        assert!(h.done(1).as_ref().unwrap_err().contains("Bybit"));
    }
}
#[test]
fn late_batch_format_failure_sends_no_writes() {
    let mut h = Harness::new();
    let mut second = order();
    second.client_order_id = None;
    second.amount = 0.1; // Nothing is left of it; above-max sizes are sent for TS parity.
    place(&mut h, vec![order(), second]);
    assert!(!h.has("/api/v1/orders"));
    assert!(h.done(1).is_err());
}
#[test]
fn bracket_post_only_uses_st_orders_and_one_trigger_source() {
    let mut h = Harness::new();
    let mut opts = order();
    opts.client_order_id = None;
    opts.stop_loss = Some(90.0);
    opts.take_profit = Some(110.0);
    opts.sl_trigger_type = Some(StopTriggerType::MarkPrice);
    opts.tp_trigger_type = Some(StopTriggerType::MarkPrice);
    opts.time_in_force = Some(TimeInForce::PostOnly);
    place(&mut h, vec![opts]);
    h.metadata(false, "ISOLATED");
    let request = h.take("/api/v1/st-orders");
    let body = request.body.unwrap();
    for expected in [
        r#""triggerStopUpPrice":"110""#,
        r#""triggerStopDownPrice":"90""#,
        r#""stopPriceType":"MP""#,
        r#""postOnly":true"#,
        r#""timeInForce":"GTC""#,
    ] {
        assert!(body.contains(expected), "{body}");
    }
    assert!(!body.contains("positionSide"));
}
#[test]
fn mixed_bracket_trigger_sources_fail_before_cancellation_or_placement() {
    let mut h = Harness::new();
    let mut opts = order();
    opts.client_order_id = None;
    opts.stop_loss = Some(90.0);
    opts.take_profit = Some(110.0);
    opts.sl_trigger_type = Some(StopTriggerType::MarkPrice);
    opts.tp_trigger_type = Some(StopTriggerType::IndexPrice);
    place(&mut h, vec![opts]);
    assert!(!h.actions.iter().any(|a| matches!(a, Action::Http(_))));
    assert!(h.done(1).is_err());
}
#[test]
fn full_position_stop_omits_size_and_closes_the_correct_hedged_side() {
    let mut h = Harness::new();
    let mut opts = order();
    opts.client_order_id = None;
    opts.kind = OrderType::StopLoss;
    opts.amount = 0.0;
    opts.price = Some(110.0);
    opts.sl_trigger_type = Some(StopTriggerType::IndexPrice);
    place(&mut h, vec![opts]);
    h.metadata(true, "CROSS");
    let request = h.take("/api/v1/orders");
    let body = request.body.unwrap();
    for expected in [
        r#""type":"market""#,
        r#""closeOrder":true"#,
        r#""reduceOnly":true"#,
        r#""stop":"up""#,
        r#""stopPriceType":"IP""#,
        r#""positionSide":"SHORT""#,
    ] {
        assert!(body.contains(expected), "{body}");
    }
    assert!(!body.contains("\"size\""));
}
#[test]
fn ambiguous_order_response_is_not_retried_and_fails_the_job() {
    let mut h = Harness::new();
    place(&mut h, vec![order()]);
    h.metadata(false, "CROSS");
    let request = h.take("/api/v1/orders");
    h.event(Event::HttpFailed {
        request: request.id,
        error: "connection reset after acceptance",
    });
    h.pace();
    assert!(!h.has("/api/v1/orders"));
    assert!(h.done(1).is_err());
}
#[test]
fn explicit_signature_rejection_retries_only_once() {
    let mut h = Harness::new();
    place(&mut h, vec![order()]);
    h.metadata(false, "CROSS");
    let first = h.take("/api/v1/orders");
    h.now += 1.0;
    h.response(
        &first,
        400,
        r#"{"code":"400005","msg":"Invalid KC-API-SIGN"}"#,
    );
    let second = h.take("/api/v1/orders");
    assert_eq!(first.body, second.body);
    assert_ne!(first.headers, second.headers);
    h.response(
        &second,
        400,
        r#"{"code":"400005","msg":"Invalid KC-API-SIGN"}"#,
    );
    h.pace();
    assert!(!h.has("/api/v1/orders"));
    assert!(h.done(1).is_err());
}
fn outcome_unknown_events(h: &Harness) -> Vec<&safe_cex_engine::LogEvent> {
    h.actions
        .iter()
        .filter_map(|a| match a {
            Action::Notice(Notice::Event(event)) if event.code == "order.outcome_unknown" => {
                Some(event)
            }
            _ => None,
        })
        .collect()
}
fn refuse_writes(h: &mut Harness) {
    let provider = h.engine.signer().unwrap();
    h.engine
        .set_signer(Some(std::sync::Arc::new(
            support::credentials::RefuseWrites(provider),
        )))
        .unwrap();
}
/// Drives one legacy write type up to its first released write.
fn first_write(h: &mut Harness, write: &str) -> HttpRequest {
    match write {
        "place" => {
            place(h, vec![order()]);
            h.metadata(false, "CROSS");
            h.take("/api/v1/orders")
        }
        "cancel" => {
            h.command(Command::CancelOrders {
                command: 1,
                ids: vec!["one".into()],
            });
            h.take("/api/v1/orders/one")
        }
        "amend cancel" | "amend replacement" => {
            h.set_order("old", OrderType::Limit, 6.0);
            h.command(Command::AmendOrder {
                command: 1,
                id: "old".into(),
                price: Some(101.0),
                amount: None,
            });
            h.metadata(false, "CROSS");
            h.in_band();
            let cancel = h.take("/api/v1/orders/old");
            if write == "amend cancel" {
                return cancel;
            }
            h.response(
                &cancel,
                200,
                r#"{"code":"200000","data":{"cancelledOrderIds":["old"]}}"#,
            );
            h.pace();
            h.confirm_cancel("old", 10.0, 4.0);
            h.take("/api/v1/orders")
        }
        "leverage" => {
            h.command(Command::SetLeverage {
                command: 1,
                symbol: "BTCUSDT".into(),
                leverage: 5.0,
                side: None,
            });
            h.metadata(false, "CROSS");
            h.take("changeCrossUserLeverage")
        }
        "margin" => {
            h.command(Command::SetMarginType {
                command: 1,
                symbol: "BTCUSDT".into(),
                isolated: true,
            });
            h.take("changeMarginMode")
        }
        "mode" => {
            h.command(Command::SetPositionMode {
                command: 1,
                hedged: true,
                symbol: None,
            });
            h.reply("/api/v1/positions", r#"{"code":"200000","data":[]}"#);
            h.pace();
            h.take("switchPositionMode")
        }
        _ => unreachable!(),
    }
}
const LEGACY_WRITES: [&str; 7] = [
    "place",
    "cancel",
    "amend cancel",
    "amend replacement",
    "leverage",
    "margin",
    "mode",
];

/// KuCoin's docs never say 400005 precedes order acceptance. A released
/// write's resend that the signer refuses leaves the command Unknown, not
/// NotSent, and reports that once with closed fields.
#[test]
fn released_signature_refusal_then_signer_refused_resend_is_unknown() {
    for write in LEGACY_WRITES {
        for status in [200u16, 400] {
            let mut h = Harness::new();
            let first = first_write(&mut h, write);
            refuse_writes(&mut h);
            h.now += 1.0;
            h.response(
                &first,
                status,
                r#"{"code":"400005","msg":"Invalid KC-API-SIGN"}"#,
            );
            h.pace();
            assert!(
                !h.actions
                    .iter()
                    .any(|a| matches!(a, Action::Http(r) if r.method != Method::Get)),
                "{write} at {status}: the refused resend never sends: {:?}",
                h.actions
            );
            assert!(h.done(1).is_err(), "{write} at {status}");
            let error = h.failures.last().unwrap();
            assert_eq!(error.outcome, Some(Outcome::Unknown), "{write} at {status}");
            // A setting is no order, so its guidance names the setting (TEALSTREET-NEXT-ESS).
            let guidance = if matches!(write, "leverage" | "margin" | "mode") {
                "Check the setting before trying again"
            } else {
                "Check your open orders"
            };
            assert!(
                error.message.contains(guidance),
                "{write} at {status}: {}",
                error.message
            );
            let events = outcome_unknown_events(&h);
            assert_eq!(events.len(), 1, "{write} at {status}: {events:?}");
            let keys: Vec<_> = events[0].fields.iter().map(|(key, _)| *key).collect();
            assert_eq!(keys, ["command", "outcome", "request", "status"], "{write}");
            let fields = &events[0].fields;
            assert!(fields.contains(&("command", 1u32.into())), "{fields:?}");
            assert!(
                fields.contains(&("request", first.id.0.to_string().into())),
                "{write}: {fields:?}"
            );
            assert!(fields.contains(&("status", status.into())), "{fields:?}");
        }
    }
}

/// The control: a write the signer refuses before any release stays NotSent
/// and reports no Unknown outcome.
#[test]
fn signer_refusal_without_a_prior_release_stays_not_sent_and_silent() {
    for write in ["place", "cancel", "leverage", "margin"] {
        let mut h = Harness::new();
        refuse_writes(&mut h);
        match write {
            "place" => {
                place(&mut h, vec![order()]);
                h.metadata(false, "CROSS");
            }
            "cancel" => h.command(Command::CancelOrders {
                command: 1,
                ids: vec!["one".into()],
            }),
            "leverage" => {
                h.command(Command::SetLeverage {
                    command: 1,
                    symbol: "BTCUSDT".into(),
                    leverage: 5.0,
                    side: None,
                });
                h.metadata(false, "CROSS");
            }
            _ => h.command(Command::SetMarginType {
                command: 1,
                symbol: "BTCUSDT".into(),
                isolated: true,
            }),
        }
        h.pace();
        assert!(h.done(1).is_err(), "{write}");
        assert_eq!(
            h.failures.last().unwrap().outcome,
            Some(Outcome::NotSent),
            "{write}"
        );
        assert!(outcome_unknown_events(&h).is_empty(), "{write}");
    }
}

/// Refuses every request, reads included.
struct RefuseAll(safe_cex_engine::signing::Provider);
impl safe_cex_engine::signing::Signer for RefuseAll {
    fn sign(
        &self,
        _: safe_cex_engine::signing::SignRequest,
    ) -> safe_cex_engine::signing::SignFuture {
        Box::pin(std::future::ready(Err(
            safe_cex_engine::signing::SignError::Refused,
        )))
    }
    fn sign_ready(
        &self,
        _: &safe_cex_engine::signing::SignRequest,
    ) -> Option<Result<safe_cex_engine::signing::SignResult, safe_cex_engine::signing::SignError>>
    {
        Some(Err(safe_cex_engine::signing::SignError::Refused))
    }
    fn can_sign(
        &self,
        key: &safe_cex_engine::signing::KeyRef,
        algorithm: safe_cex_engine::signing::Algorithm,
    ) -> safe_cex_engine::signing::Capability {
        self.0.can_sign(key, algorithm)
    }
}

/// Signs everything except a cancel.
struct RefuseCancels(safe_cex_engine::signing::Provider);
impl safe_cex_engine::signing::Signer for RefuseCancels {
    fn sign(
        &self,
        request: safe_cex_engine::signing::SignRequest,
    ) -> safe_cex_engine::signing::SignFuture {
        if request.context.method == "DELETE" {
            return Box::pin(std::future::ready(Err(
                safe_cex_engine::signing::SignError::Refused,
            )));
        }
        self.0.sign(request)
    }
    fn sign_ready(
        &self,
        request: &safe_cex_engine::signing::SignRequest,
    ) -> Option<Result<safe_cex_engine::signing::SignResult, safe_cex_engine::signing::SignError>>
    {
        if request.context.method == "DELETE" {
            return Some(Err(safe_cex_engine::signing::SignError::Refused));
        }
        self.0.sign_ready(request)
    }
    fn can_sign(
        &self,
        key: &safe_cex_engine::signing::KeyRef,
        algorithm: safe_cex_engine::signing::Algorithm,
    ) -> safe_cex_engine::signing::Capability {
        self.0.can_sign(key, algorithm)
    }
}

/// A read's 400005 resend refused by the signer marks no released write:
/// the mode switch was never sent, so it stays NotSent and reports nothing.
#[test]
fn a_refused_read_resend_after_400005_stays_not_sent_and_silent() {
    for status in [200u16, 400] {
        let mut h = Harness::new();
        h.command(Command::SetPositionMode {
            command: 1,
            hedged: true,
            symbol: None,
        });
        let positions = h.take("/api/v1/positions");
        let provider = h.engine.signer().unwrap();
        h.engine
            .set_signer(Some(std::sync::Arc::new(RefuseAll(provider))))
            .unwrap();
        h.now += 1.0;
        h.response(
            &positions,
            status,
            r#"{"code":"400005","msg":"Invalid KC-API-SIGN"}"#,
        );
        if !h
            .actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 1, .. })))
        {
            h.pace();
        }
        assert!(!h.has("switchPositionMode"), "at {status}");
        assert!(h.done(1).is_err(), "at {status}");
        assert_eq!(
            h.failures.last().unwrap().outcome,
            Some(Outcome::NotSent),
            "at {status}"
        );
        assert!(outcome_unknown_events(&h).is_empty(), "at {status}");
    }
}

/// A resend that is released and refused again is a definitive answer: no Unknown.
#[test]
fn a_released_resend_refused_again_reports_no_unknown() {
    let mut h = Harness::new();
    let first = first_write(&mut h, "place");
    h.now += 1.0;
    let refusal = r#"{"code":"400005","msg":"Invalid KC-API-SIGN"}"#;
    h.response(&first, 400, refusal);
    let second = h.take("/api/v1/orders");
    h.response(&second, 400, refusal);
    h.pace();
    assert!(h.done(1).is_err());
    assert_eq!(h.failures.last().unwrap().outcome, Some(Outcome::Rejected));
    assert!(outcome_unknown_events(&h).is_empty());
}

#[test]
fn timestamp_refusal_does_not_resend_a_placement_or_cancel() {
    let mut h = Harness::new();
    place(&mut h, vec![order()]);
    h.metadata(false, "CROSS");
    let request = h.take("/api/v1/orders");
    assert_eq!(request.method, Method::Post);
    h.response(
        &request,
        400,
        r#"{"code":"400002","msg":"Invalid KC-API-TIMESTAMP"}"#,
    );
    h.pace();
    assert!(h.done(1).is_err());
    assert!(!h.has("/timestamp") && !h.has("/api/v1/orders"));

    let mut h = Harness::new();
    h.command(Command::CancelOrders {
        command: 1,
        ids: vec!["unknown".into()],
    });
    let request = h.take("/api/v1/orders/unknown");
    assert_eq!(request.method, Method::Delete);
    h.response(
        &request,
        400,
        r#"{"code":"400002","msg":"Invalid KC-API-TIMESTAMP"}"#,
    );
    h.pace();
    assert!(h.done(1).is_err());
    assert!(!h.has("/timestamp") && !h.has("/api/v1/orders"));
}
#[test]
fn cancel_replace_uses_remaining_native_once_and_a_new_client_id() {
    let mut h = Harness::new();
    h.set_order("old", OrderType::Limit, 6.0);
    h.command(Command::AmendOrder {
        command: 1,
        id: "old".into(),
        price: Some(101.0),
        amount: None,
    });
    h.metadata(false, "CROSS");
    h.in_band();
    let cancel = h.take("/api/v1/orders/old");
    assert_eq!(cancel.method, Method::Delete);
    assert!(!h.has("/api/v1/orders"));
    h.response(
        &cancel,
        200,
        r#"{"code":"200000","data":{"cancelledOrderIds":["old"]}}"#,
    );
    h.pace();
    h.confirm_cancel("old", 10.0, 4.0);
    let create = h.take("/api/v1/orders");
    let body = create.body.unwrap();
    assert!(body.contains(r#""size":"6""#));
    assert!(body.contains(r#""price":"101""#));
    assert!(!body.contains("original-caller"));
}
#[test]
fn a_limit_whose_replacement_is_refused_says_the_order_is_gone() {
    let mut h = Harness::new();
    h.set_order("old", OrderType::Limit, 6.0);
    h.command(Command::AmendOrder {
        command: 1,
        id: "old".into(),
        price: Some(101.0),
        amount: None,
    });
    h.metadata(false, "CROSS");
    h.in_band();
    let cancel = h.take("/api/v1/orders/old");
    h.response(
        &cancel,
        200,
        r#"{"code":"200000","data":{"cancelledOrderIds":["old"]}}"#,
    );
    h.pace();
    h.confirm_cancel("old", 10.0, 4.0);
    let create = h.take("/api/v1/orders");
    h.response(
        &create,
        200,
        r#"{"code":"300003","msg":"Balance insufficient"}"#,
    );
    h.pace();
    let error = h.done(1).unwrap_err();
    assert!(
        error.contains("order was cancelled and its replacement was declined"),
        "{error}"
    );
}
#[test]
fn a_partly_filled_standalone_stop_is_refused_before_any_cancel() {
    let mut h = Harness::new();
    resting_stop(&mut h);
    h.engine
        .store_mut()
        .update_order("old", |o| o.filled = 0.001);
    amend_stop(&mut h, "old", 120.0);
    h.metadata(false, "CROSS");
    assert!(writes(&h).is_empty());
    assert_eq!(failure(&h).outcome, Some(Outcome::NotSent));
    assert_eq!(failure(&h).protection, None);
    assert!(h.engine.store().order("old").is_some());
}

#[test]
fn ambiguous_cancel_prevents_replacement() {
    let mut h = Harness::new();
    h.set_order("old", OrderType::Limit, 6.0);
    h.command(Command::AmendOrder {
        command: 1,
        id: "old".into(),
        price: Some(101.0),
        amount: None,
    });
    h.metadata(false, "CROSS");
    h.in_band();
    let cancel = h.take("/api/v1/orders/old");
    h.event(Event::HttpFailed {
        request: cancel.id,
        error: "lost cancel response",
    });
    h.pace();
    assert!(!h.has("/api/v1/orders"));
    assert!(h.done(1).is_err());
}
#[test]
fn virtual_leg_amend_keeps_both_protections_and_uses_st_orders() {
    let mut h = Harness::new();
    h.set_order("parent", OrderType::Limit, 6.0);
    h.set_order("parent__stop_loss", OrderType::StopLoss, 6.0);
    let mut position = short_position();
    position.side = PositionSide::Long;
    h.engine.store_mut().set_positions(vec![position]);
    h.set_order("parent__take_profit", OrderType::TakeProfit, 6.0);
    h.engine
        .store_mut()
        .update_order("parent__take_profit", |o| o.side = OrderSide::Sell);
    h.engine
        .store_mut()
        .update_order("parent__stop_loss", |o| o.side = OrderSide::Sell);
    h.fresh_ticker(95.0);
    h.command(Command::AmendOrder {
        command: 1,
        id: "parent__stop_loss".into(),
        price: Some(90.0),
        amount: None,
    });
    h.metadata(false, "CROSS");
    h.in_band();
    h.reply(
        "/api/v1/orders/parent",
        r#"{"code":"200000","data":{"cancelledOrderIds":["parent"]}}"#,
    );
    h.pace();
    h.confirm_cancel("parent", 10.0, 4.0);
    let request = h.take("/api/v1/st-orders");
    let body = request.body.unwrap();
    for expected in [
        r#""triggerStopDownPrice":"90""#,
        r#""triggerStopUpPrice":"100""#,
        r#""stopPriceType":"MP""#,
        r#""size":"6""#,
    ] {
        assert!(body.contains(expected), "{body}");
    }
}
#[test]
fn virtual_cancel_deduplicates_parent_and_falls_back_only_on_404() {
    let mut h = Harness::new();
    h.set_order("parent", OrderType::Limit, 6.0);
    h.set_order("parent__stop_loss", OrderType::StopLoss, 6.0);
    let mut position = short_position();
    position.side = PositionSide::Long;
    h.engine.store_mut().set_positions(vec![position]);
    h.command(Command::CancelOrders {
        command: 1,
        ids: vec!["parent".into(), "parent__stop_loss".into()],
    });
    let first = h.take("/api/v1/orders/parent");
    h.response(&first, 404, r#"{"code":"404000","msg":"Not found"}"#);
    let second = h.take("/api/v1/stopOrders/parent");
    h.response(
        &second,
        200,
        r#"{"code":"200000","data":{"cancelledOrderIds":["parent"]}}"#,
    );
    h.pace();
    assert_eq!(h.done(1), Ok("[]".into()));
    assert!(!h.has("/orders/parent"));
}
#[test]
fn symbol_cancel_uses_v3_and_account_cancel_covers_both_families() {
    let mut h = Harness::new();
    h.command(Command::CancelSymbolOrders {
        command: 1,
        symbol: "BTCUSDT".into(),
    });
    let request = h.take("/api/v3/orders?symbol=XBTUSDTM");
    assert_eq!(request.method, Method::Delete);
    h.response(&request, 200, r#"{"code":"200000","data":[]}"#);
    h.pace();
    h.reply(
        "/api/v1/stopOrders?symbol=XBTUSDTM",
        r#"{"code":"200000","data":[]}"#,
    );
    h.pace();
    assert_eq!(h.done(1), Ok("[]".into()));
    h.command(Command::CancelSymbolOrders {
        command: 2,
        symbol: "".into(),
    });
    h.reply("/api/v3/orders", r#"{"code":"200000","data":[]}"#);
    h.pace();
    h.reply("/api/v1/stopOrders", r#"{"code":"200000","data":[]}"#);
    h.pace();
    assert_eq!(h.done(2), Ok("[]".into()));
}

#[test]
fn account_cancel_cannot_report_success_when_the_stop_family_rejects() {
    let mut h = Harness::new();
    h.command(Command::CancelSymbolOrders {
        command: 1,
        symbol: "".into(),
    });
    h.reply("/api/v3/orders", r#"{"code":"200000","data":[]}"#);
    h.pace();
    let stop = h.take("/api/v1/stopOrders");
    h.response(
        &stop,
        400,
        r#"{"code":"100001","msg":"Stop cancellation rejected"}"#,
    );
    h.pace();
    assert!(h.done(1).is_err());
    assert!(!h.has("/api/v1/stopOrders"));
}
#[test]
fn leverage_requires_cross_metadata_and_clamps_to_market_limits() {
    let mut h = Harness::new();
    h.command(Command::SetLeverage {
        command: 1,
        symbol: "BTCUSDT".into(),
        leverage: 150.0,
        side: None,
    });
    h.metadata(false, "CROSS");
    let request = h.take("changeCrossUserLeverage");
    assert!(
        request
            .body
            .as_deref()
            .unwrap()
            .contains(r#""leverage":"100""#)
    );
    h.response(&request, 200, r#"{"code":"200000","data":true}"#);
    h.pace();
    assert_eq!(h.engine.store().setting("BTCUSDT").unwrap().leverage, 100.0);
    let mut h = Harness::new();
    h.command(Command::SetLeverage {
        command: 1,
        symbol: "BTCUSDT".into(),
        leverage: 5.0,
        side: None,
    });
    h.metadata(false, "ISOLATED");
    assert!(!h.has("changeCrossUserLeverage"));
    assert!(h.done(1).is_err());
}
#[test]
fn margin_requires_symbol_and_updates_only_after_success() {
    let mut h = Harness::new();
    h.command(Command::SetMarginType {
        command: 1,
        symbol: "".into(),
        isolated: true,
    });
    assert!(h.done(1).is_err());
    assert!(!h.has("changeMarginMode"));
    h.command(Command::SetMarginType {
        command: 2,
        symbol: "BTCUSDT".into(),
        isolated: true,
    });
    let request = h.take("changeMarginMode");
    assert!(
        request
            .body
            .as_deref()
            .unwrap()
            .contains(r#""marginMode":"ISOLATED""#)
    );
    h.response(&request, 400, r#"{"code":"100001","msg":"rejected"}"#);
    h.pace();
    assert!(h.done(2).is_err());
    assert!(h.engine.store().setting("BTCUSDT").is_none());
}
#[test]
fn mode_switch_reads_current_positions_and_rejects_open_or_malformed_quantities() {
    for quantity in ["2", "null", r#""invalid""#] {
        let mut h = Harness::new();
        h.command(Command::SetPositionMode {
            command: 1,
            hedged: true,
            symbol: None,
        });
        h.reply(
            "/api/v1/positions",
            &format!(r#"{{"code":"200000","data":[{{"currentQty":{quantity}}}]}}"#),
        );
        h.pace();
        assert!(!h.has("switchPositionMode"));
        assert!(h.done(1).is_err());
    }
    let mut h = Harness::new();
    h.command(Command::SetPositionMode {
        command: 1,
        hedged: true,
        symbol: None,
    });
    h.reply("/api/v1/positions", r#"{"code":"200000","data":[]}"#);
    h.pace();
    let request = h.take("switchPositionMode");
    assert_eq!(request.body.as_deref(), Some(r#"{"positionMode":"1"}"#));
    h.response(&request, 200, r#"{"code":"200000","data":true}"#);
    h.pace();
    assert!(h.engine.store().hedged());
    assert_eq!(h.done(1), Ok("[]".into()));
}
#[test]
fn malformed_success_without_order_id_is_a_failure() {
    let mut h = Harness::new();
    place(&mut h, vec![order()]);
    h.metadata(false, "CROSS");
    h.reply("/api/v1/orders", r#"{"code":"200000","data":{}}"#);
    h.pace();
    assert!(h.done(1).is_err());
}
#[test]
fn opening_triggers_are_refused_before_writes_instead_of_silently_dropped() {
    let mut h = Harness::new();
    let mut opts = order();
    opts.client_order_id = None;
    opts.trigger_price = Some(110.0);
    place(&mut h, vec![opts]);
    assert!(h.done(1).is_err());
    assert!(!h.actions.iter().any(|a| matches!(a, Action::Http(_))));
}

#[test]
fn standalone_stop_honors_the_generic_trigger_source() {
    let mut h = Harness::new();
    let mut opts = order();
    opts.client_order_id = None;
    opts.kind = OrderType::TakeProfit;
    opts.trigger_type = Some(StopTriggerType::MarkPrice);
    place(&mut h, vec![opts]);
    h.metadata(false, "CROSS");
    let request = h.take("/api/v1/orders");
    assert!(request.body.unwrap().contains(r#""stopPriceType":"MP""#));
}

#[test]
fn confirmed_margin_change_invalidates_leverage_before_the_next_order() {
    let mut h = Harness::new();
    h.command(Command::SetMarginType {
        command: 2,
        symbol: "BTCUSDT".into(),
        isolated: false,
    });
    h.reply("changeMarginMode", r#"{"code":"200000","data":true}"#);
    h.pace();
    assert!(
        h.engine
            .store()
            .setting("BTCUSDT")
            .unwrap()
            .leverage
            .is_nan()
    );
    place(&mut h, vec![order()]);
    h.metadata(false, "CROSS");
    let request = h.take("/api/v1/orders");
    assert!(request.body.unwrap().contains(r#""leverage":5"#));
}

#[test]
fn replacement_rejects_a_trigger_rounded_to_zero_before_cancelling() {
    let mut h = Harness::new();
    h.set_order("old", OrderType::StopLoss, 6.0);
    h.command(Command::AmendOrder {
        command: 1,
        id: "old".into(),
        price: Some(0.01),
        amount: None,
    });
    h.metadata(false, "CROSS");
    assert!(h.done(1).is_err());
    assert!(!h.has("/api/v1/orders"));
}

#[test]
fn isolated_hedged_placement_uses_the_target_sides_leverage() {
    for (side, reduce_only, expected) in [
        (OrderSide::Buy, false, 10),
        (OrderSide::Sell, false, 20),
        (OrderSide::Buy, true, 20),
    ] {
        let mut h = Harness::new();
        h.engine.store_mut().set_positions(
            [PositionSide::Long, PositionSide::Short]
                .into_iter()
                .map(|side| Position {
                    id: format!("BTCUSDT:{side:?}"),
                    symbol: "BTCUSDT".into(),
                    side,
                    entry_price: 100.0,
                    notional: 1.0,
                    leverage: if side == PositionSide::Long {
                        10.0
                    } else {
                        20.0
                    },
                    margin_type: Some(MarginType::Isolated),
                    position_mode: Some(PositionMode::Hedged),
                    unrealized_pnl: 0.0,
                    realized_pnl: None,
                    contracts: 0.01,
                    liquidation_price: 0.0,
                    margin_size: None,
                    last_update: None,
                })
                .collect(),
        );
        let mut opts = order();
        opts.side = side;
        opts.reduce_only = Some(reduce_only);
        place(&mut h, vec![opts]);
        h.metadata(true, "ISOLATED");
        let request = h.take("/api/v1/orders");
        assert!(
            request
                .body
                .unwrap()
                .contains(&format!(r#""leverage":{expected}"#))
        );
    }
}

#[test]
fn cancel_replace_waits_for_terminal_proof_and_subtracts_intervening_fills() {
    for (amount, expected) in [(None, "2"), (Some(9.0), "1")] {
        let mut h = Harness::new();
        h.set_order("old", OrderType::Limit, 6.0);
        h.command(Command::AmendOrder {
            command: 1,
            id: "old".into(),
            price: Some(101.0),
            amount,
        });
        h.metadata(false, "CROSS");
        h.in_band();
        h.reply(
            "/orders/old",
            r#"{"code":"200000","data":{"cancelledOrderIds":["old"]}}"#,
        );
        h.pace();
        let pending = h.take("/orders/old");
        assert_eq!(pending.method, Method::Get);
        assert!(!h.has("/api/v1/orders"));
        h.response(&pending, 200, r#"{"code":"200000","data":{"id":"old","isActive":true,"cancelExist":false,"status":"open","size":10,"filledSize":6}}"#);
        assert!(!h.has("/api/v1/orders"));
        h.advance(100.0);
        h.confirm_cancel("old", 10.0, 8.0);
        let request = h.take("/api/v1/orders");
        assert_eq!(request.method, Method::Post);
        assert!(
            request
                .body
                .unwrap()
                .contains(&format!(r#""size":"{expected}""#))
        );
        assert!(h.engine.store().order("old").is_none());
    }
}

#[test]
fn fully_filled_order_during_cancel_is_not_replaced_by_price_only_amend() {
    let mut h = Harness::new();
    h.set_order("old", OrderType::Limit, 6.0);
    h.command(Command::AmendOrder {
        command: 1,
        id: "old".into(),
        price: Some(101.0),
        amount: None,
    });
    h.metadata(false, "CROSS");
    h.in_band();
    h.reply(
        "/orders/old",
        r#"{"code":"200000","data":{"cancelledOrderIds":["old"]}}"#,
    );
    h.pace();
    h.confirm_cancel("old", 10.0, 10.0);
    assert!(!h.has("/api/v1/orders"));
    assert_eq!(h.done(1), Ok("[]".into()));
}

#[test]
fn failed_confirmation_reads_retry_without_sending_a_replacement() {
    let mut h = Harness::new();
    h.set_order("old", OrderType::Limit, 6.0);
    h.command(Command::AmendOrder {
        command: 1,
        id: "old".into(),
        price: Some(101.0),
        amount: None,
    });
    h.metadata(false, "CROSS");
    h.in_band();
    h.reply(
        "/orders/old",
        r#"{"code":"200000","data":{"cancelledOrderIds":["old"]}}"#,
    );
    h.pace();
    for attempt in 0..3 {
        let request = h.take("/orders/old");
        assert_eq!(request.method, Method::Get);
        h.event(Event::HttpFailed {
            request: request.id,
            error: "read failed",
        });
        assert!(!h.has("/api/v1/orders"));
        if attempt < 2 {
            h.advance(100.0);
        } else {
            h.pace();
        }
    }
    assert!(h.done(1).is_err());
}

#[test]
fn active_cancellation_proof_has_a_bounded_poll_count() {
    let mut h = Harness::new();
    h.set_order("old", OrderType::Limit, 6.0);
    h.command(Command::AmendOrder {
        command: 1,
        id: "old".into(),
        price: Some(101.0),
        amount: None,
    });
    h.metadata(false, "CROSS");
    h.in_band();
    h.reply(
        "/orders/old",
        r#"{"code":"200000","data":{"cancelledOrderIds":["old"]}}"#,
    );
    h.pace();
    for attempt in 0..33 {
        let request = h.take("/orders/old");
        assert_eq!(request.method, Method::Get);
        h.response(
            &request,
            200,
            r#"{"code":"200000","data":{"id":"old","isActive":true,"size":10,"filledSize":4}}"#,
        );
        assert!(!h.has("/api/v1/orders"));
        if attempt < 32 {
            h.advance(100.0);
        } else {
            h.pace();
        }
    }
    assert!(h.done(1).is_err());
}

/// KuCoin denies a just cancelled order for up to 0.9 s, on and off, before it shows it cancelled.
#[test]
fn an_edit_waits_while_kucoin_denies_the_order_it_just_cancelled() {
    let denied = r#"{"code":"100001","msg":"error.getOrder.orderNotExist"}"#;
    for (denials, replaced) in [(12, true), (31, false)] {
        let mut h = Harness::new();
        h.set_order("old", OrderType::Limit, 6.0);
        h.command(Command::AmendOrder {
            command: 1,
            id: "old".into(),
            price: Some(101.0),
            amount: None,
        });
        h.metadata(false, "CROSS");
        h.in_band();
        h.reply(
            "/orders/old",
            r#"{"code":"200000","data":{"cancelledOrderIds":["old"]}}"#,
        );
        h.pace();
        for attempt in 1..=denials {
            let read = h.take("/orders/old");
            assert_eq!(read.method, Method::Get);
            h.response(&read, 200, denied);
            assert!(!h.has("/api/v1/orders"), "nothing is placed unproven");
            if attempt <= 30 {
                h.advance(100.0);
            } else {
                h.pace();
            }
        }
        if replaced {
            h.confirm_cancel("old", 10.0, 4.0);
            assert!(h.has("/api/v1/orders"), "the replacement goes out");
        } else {
            let error = failure(&h);
            assert_eq!(error.outcome, Some(Outcome::Unknown));
            assert_eq!(
                error.message,
                "Your BTCUSDT order was cancelled, but its replacement was not placed, because KuCoin didn’t confirm how much had already filled: KuCoin API Error 100001: error.getOrder.orderNotExist (HTTP 200). Check Open Orders and Positions before trying again."
            );
            assert!(writes(&h).is_empty(), "{:?}", writes(&h));
            assert!(!h.has("/orders/old"), "no further reads");
        }
    }
}

/// An order last seen resting, or not named as cancelled, may still rest: a denial doesn't prove it gone.
#[test]
fn an_edit_does_not_call_an_order_cancelled_that_still_rested_after_the_cancel() {
    let denied = (
        200,
        r#"{"code":"100001","msg":"error.getOrder.orderNotExist"}"#,
    );
    let active = (
        200,
        r#"{"code":"200000","data":{"id":"old","isActive":true,"size":10,"filledSize":4}}"#,
    );
    let failed = (500, "{}");
    let named = r#"{"code":"200000","data":{"cancelledOrderIds":["old"]}}"#;
    let other = r#"{"code":"200000","data":{"cancelledOrderIds":["other"]}}"#;
    let none = r#"{"code":"200000","data":{"cancelledOrderIds":[]}}"#;
    let missing = r#"{"code":"200000"}"#;
    for (cancelled, before, other_read, count, denials) in [
        (named, 0, active, 30, 1),
        (named, 0, active, 31, 1),
        (named, 0, active, 29, 2),
        (named, 0, active, 1, 30),
        (named, 1, active, 1, 29),
        (named, 0, failed, 1, 31),
        (other, 0, denied, 0, 31),
        (none, 0, denied, 0, 31),
        (missing, 0, denied, 0, 31),
    ] {
        let mut h = Harness::new();
        h.set_order("old", OrderType::Limit, 6.0);
        h.command(Command::AmendOrder {
            command: 1,
            id: "old".into(),
            price: Some(101.0),
            amount: None,
        });
        h.metadata(false, "CROSS");
        h.in_band();
        h.reply("/orders/old", cancelled);
        h.pace();
        let reads = before + count + denials;
        for attempt in 1..=reads {
            let (status, body) = if attempt > before && attempt <= before + count {
                other_read
            } else {
                denied
            };
            let read = h.take("/orders/old");
            h.response(&read, status, body);
            if attempt < reads {
                h.advance(100.0);
            } else {
                h.pace();
            }
        }
        let error = failure(&h);
        assert_eq!(error.outcome, Some(Outcome::Unknown));
        assert!(
            error
                .message
                .contains("whether the order still stands is unknown"),
            "{}",
            error.message
        );
        assert!(
            !error.message.contains("was cancelled"),
            "{}",
            error.message
        );
        assert!(writes(&h).is_empty(), "{:?}", writes(&h));
        assert!(!h.has("/orders/old"), "no further reads");
    }
}

#[test]
fn explicit_active_flag_overrides_a_contradictory_canceled_status() {
    let mut h = Harness::new();
    h.set_order("old", OrderType::Limit, 6.0);
    h.command(Command::AmendOrder {
        command: 1,
        id: "old".into(),
        price: Some(101.0),
        amount: None,
    });
    h.metadata(false, "CROSS");
    h.in_band();
    h.reply(
        "/orders/old",
        r#"{"code":"200000","data":{"cancelledOrderIds":["old"]}}"#,
    );
    h.pace();
    let request = h.take("/orders/old");
    h.response(&request, 200, r#"{"code":"200000","data":{"id":"old","status":"canceled","isActive":true,"cancelExist":true,"size":10,"filledSize":4}}"#);
    assert!(!h.has("/api/v1/orders"));
    h.advance(100.0);
    h.confirm_cancel("old", 10.0, 4.0);
    let body = h.take("/api/v1/orders").body.unwrap();
    assert!(body.contains(r#""size":"6""#), "{body}");
}

#[test]
fn generated_client_ids_do_not_collide_across_instances_at_the_same_timestamp() {
    let mut ids = std::collections::HashSet::new();
    // Model the independent entropy of production hosts with distinct explicit sources.
    for seed in 1..=16 {
        let mut h = Harness::with_source(seed);
        let mut o = order();
        o.client_order_id = None;
        place(&mut h, vec![o]);
        h.metadata(false, "CROSS");
        let r = h.take("/api/v1/orders");
        let body: serde_json::Value = serde_json::from_str(r.body.as_deref().unwrap()).unwrap();
        let id = body["clientOid"].as_str().unwrap();
        assert!(!id.is_empty() && id.len() <= 40);
        assert!(
            ids.insert(id.to_owned()),
            "new sessions must not reuse an exchange idempotency key"
        );
    }
}

#[test]
fn uncached_cancel_ids_send_directly_and_do_not_block_known_ids_after_rejection() {
    for reject_unknown in [false, true] {
        let mut h = Harness::new();
        h.set_order("known", OrderType::Limit, 2.0);
        h.command(Command::CancelOrders {
            command: 1,
            ids: vec!["unknown".into(), "known".into()],
        });
        let unknown = h.take("/api/v1/orders/unknown");
        assert!(unknown.url.ends_with("/api/v1/orders/unknown"));
        assert_eq!(unknown.method, Method::Delete);
        if reject_unknown {
            h.response(&unknown, 400, r#"{"code":"100001","msg":"Unknown order"}"#);
        } else {
            h.response(
                &unknown,
                200,
                r#"{"code":"200000","data":{"cancelledOrderIds":["unknown"]}}"#,
            );
        }
        h.pace();
        let known = h.take("/api/v1/orders/known?symbol=XBTUSDTM");
        h.response(
            &known,
            200,
            r#"{"code":"200000","data":{"cancelledOrderIds":["known"]}}"#,
        );
        h.pace();
        assert_eq!(h.done(1).is_err(), reject_unknown);
        assert!(!h.has("/api/v1/orders/unknown"));
    }
}

#[test]
fn an_empty_native_cancel_id_never_becomes_a_bulk_delete() {
    for id in ["", "__stop_loss"] {
        let mut h = Harness::new();
        h.command(Command::CancelOrders {
            command: 1,
            ids: vec![id.into()],
        });
        assert!(!h.has("/api/v1/orders"));
        assert!(h.done(1).is_err());
    }
}

#[test]
fn invalid_dynamic_leverage_limits_reject_without_native_write() {
    for (min, max) in [
        (30.0, 20.0),
        (f64::NAN, 20.0),
        (1.0, 0.0),
        (1.0, f64::INFINITY),
    ] {
        let mut h = Harness::new();
        h.engine.store_mut().update_markets(|market| {
            market.limits.leverage.min = min;
            market.limits.leverage.max = max;
        });
        h.command(Command::SetLeverage {
            command: 99,
            symbol: "BTCUSDT".into(),
            leverage: 5.0,
            side: None,
        });
        h.metadata(false, "CROSS");
        assert!(!h.actions.iter().any(
            |action| matches!(action, Action::Http(request) if request.method != Method::Get)
        ));
        assert!(h.done(99).as_ref().unwrap_err().contains("leverage limits"));
    }
}

#[test]
fn write_failures_preserve_definitive_refusals_and_explain_ambiguity() {
    use safe_cex_engine::{ErrorKind, Outcome};
    let rejected = |kind| (Some(kind), Some(Outcome::Rejected));
    let unknown = (None, Some(Outcome::Unknown));
    for (status, body, classified, text) in [
        (
            503,
            "<html>",
            (Some(ErrorKind::VenueUnavailable), Some(Outcome::Unknown)),
            "KuCoin didn’t confirm this change. Check your open orders before trying again.",
        ),
        (
            503,
            r#"{"code":"500000","msg":"busy"}"#,
            (Some(ErrorKind::VenueUnavailable), Some(Outcome::Unknown)),
            "KuCoin didn’t confirm this change. Check your open orders before trying again.",
        ),
        (
            429,
            r#"{"code":"429000","msg":"too many"}"#,
            (Some(ErrorKind::RateLimited), Some(Outcome::Unknown)),
            "KuCoin didn’t confirm this change. Check your open orders before trying again.",
        ),
        (
            200,
            r#"{"code":"300003","msg":"Balance insufficient"}"#,
            rejected(ErrorKind::Rejected),
            "KuCoin API Error 300003: Balance insufficient (HTTP 200)",
        ),
        (
            200,
            r#"{"code":"400007","msg":"Access denied"}"#,
            rejected(ErrorKind::AuthPermission),
            "KuCoin API Error 400007: Access denied (HTTP 200)",
        ),
        // An IP the key's whitelist excludes, at any 4xx: what to do, as an auth refusal.
        (
            400,
            r#"{"code":"400006","msg":"The requested IP address is not in the API whitelist"}"#,
            rejected(ErrorKind::AuthPermission),
            "KuCoin API Error 400006: The requested IP address is not in the API whitelist (HTTP 400). The API key's IP whitelist does not include this server: add the new Tealstreet IPs to the key on the exchange",
        ),
        (
            200,
            r#"{"code":"999999","msg":"new"}"#,
            (None, None),
            "KuCoin API Error 999999: new (HTTP 200)",
        ),
        (
            200,
            r#"{"code":"200000","data":{}}"#,
            unknown,
            "KuCoin didn’t confirm this change. Check your open orders before trying again.",
        ),
    ] {
        let mut h = Harness::new();
        place(&mut h, vec![order()]);
        h.metadata(false, "CROSS");
        let request = h.take("/api/v1/orders");
        h.response(&request, status, body);
        h.pace();
        let [error] = std::mem::take(&mut h.failures).try_into().unwrap();
        assert_eq!(
            ((error.kind, error.outcome), error.legacy_text().as_str()),
            (classified, text),
            "{status} {body}"
        );
        if status == 200 && body.contains("300003") {
            assert_eq!(error.venue_code.as_deref(), Some("300003"));
        }
    }
    // Transport loss on a write is Unknown.
    let mut h = Harness::new();
    place(&mut h, vec![order()]);
    h.metadata(false, "CROSS");
    let request = h.take("/api/v1/orders");
    h.event(Event::HttpFailed {
        request: request.id,
        error: "reset",
    });
    h.pace();
    assert_eq!(
        (h.failures[0].kind, h.failures[0].outcome),
        (Some(ErrorKind::Network), Some(Outcome::Unknown))
    );
    // Preflight refusals were never sent.
    let mut h = Harness::new();
    let mut invalid = order();
    invalid.client_order_id = Some("bad id!".into());
    place(&mut h, vec![invalid]);
    assert_eq!(h.failures[0].outcome, Some(Outcome::NotSent));
}

/// KuCoin's answer to a reduce-only order on a flat symbol, captured live (TEAL-42).
fn reduce_only_capture() -> (u16, String) {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/reduce-only-refusal.json")).unwrap();
    (
        fixture["response"]["status"].as_u64().unwrap() as u16,
        fixture["response"]["body"].as_str().unwrap().to_owned(),
    )
}
fn reduce_only_failure(status: u16, body: &str) -> (safe_cex_engine::VenueError, Harness) {
    let mut h = Harness::new();
    let mut reducing = order();
    reducing.reduce_only = Some(true);
    place(&mut h, vec![reducing]);
    h.metadata(false, "CROSS");
    let request = h.take("/api/v1/orders");
    assert!(
        request
            .body
            .as_deref()
            .unwrap()
            .contains(r#""reduceOnly":true"#)
    );
    h.response(&request, status, body);
    h.pace();
    let [error] = std::mem::take(&mut h.failures).try_into().unwrap();
    (error, h)
}

#[test]
fn a_reduce_only_order_with_nothing_to_reduce_is_the_engine_refusal() {
    use safe_cex_engine::{ErrorKind, Outcome, error::REDUCE_ONLY_REFUSED};
    let (status, body) = reduce_only_capture();
    let (error, h) = reduce_only_failure(status, &body);
    assert_eq!(error.message, REDUCE_ONLY_REFUSED);
    assert_eq!(error.kind, Some(ErrorKind::Rejected));
    assert_eq!(error.outcome, Some(Outcome::Rejected));
    assert_eq!(error.venue_code.as_deref(), Some("300009"));
    assert_eq!(
        error.venue_message.as_deref(),
        Some("No open positions to close.")
    );
    // A proven refusal is never resent.
    assert!(!h.has("/api/v1/orders"));
    // Without the exact captured pair (HTTP 200, string code 300009, this message)
    // the answer keeps master's verdict and text.
    for (status, body, outcome) in [
        (
            200,
            body.replace("No open positions to close.", "Some other 300009 refusal"),
            Outcome::Rejected,
        ),
        (200, body.replace("300009", "300010"), Outcome::Rejected),
        (200, body.replace("\"300009\"", "300009"), Outcome::Unknown),
        (400, body.clone(), Outcome::Rejected),
        (503, body.clone(), Outcome::Unknown),
    ] {
        let (error, _) = reduce_only_failure(status, &body);
        assert_eq!(error.outcome, Some(outcome), "{status} {body}");
        assert_ne!(error.message, REDUCE_ONLY_REFUSED, "{status} {body}");
    }
}

/// Cancel-then-replace with the replacement refused by `body`; the cancel took effect.
fn refused_amend_replacement(status: u16, body: &str) -> (String, safe_cex_engine::VenueError) {
    let mut h = Harness::new();
    h.set_order("old", OrderType::Limit, 6.0);
    h.command(Command::AmendOrder {
        command: 1,
        id: "old".into(),
        price: Some(101.0),
        amount: None,
    });
    h.metadata(false, "CROSS");
    h.in_band();
    let cancel = h.take("/api/v1/orders/old");
    h.response(
        &cancel,
        200,
        r#"{"code":"200000","data":{"cancelledOrderIds":["old"]}}"#,
    );
    h.pace();
    h.confirm_cancel("old", 10.0, 4.0);
    let create = h.take("/api/v1/orders");
    h.response(&create, status, body);
    h.pace();
    assert!(!h.has("/api/v1/orders"));
    let text = h.done(1).unwrap_err();
    let [error] = std::mem::take(&mut h.failures).try_into().unwrap();
    (text, error)
}

#[test]
fn a_reduce_only_refusal_of_an_amend_replacement_says_the_order_is_gone() {
    use safe_cex_engine::error::REDUCE_ONLY_REFUSED;
    let (status, body) = reduce_only_capture();
    let (text, error) = refused_amend_replacement(status, &body);
    assert!(
        text.contains("order was cancelled and its replacement was declined"),
        "{text}"
    );
    assert!(text.contains(REDUCE_ONLY_REFUSED), "{text}");
    assert_eq!(error.venue_code.as_deref(), Some("300009"));
    // The outcome is whatever master gives any refused replacement after an
    // effective cancel; only the reason text changes.
    let (_, master) =
        refused_amend_replacement(200, r#"{"code":"300003","msg":"Balance insufficient"}"#);
    assert_eq!((error.kind, error.outcome), (master.kind, master.outcome));
}

#[test]
fn the_reduce_only_body_on_a_cancel_keeps_the_ordinary_verdict() {
    use safe_cex_engine::{Outcome, error::REDUCE_ONLY_REFUSED};
    let (status, body) = reduce_only_capture();
    let mut h = Harness::new();
    h.set_order("old", OrderType::Limit, 6.0);
    h.command(Command::CancelOrders {
        command: 1,
        ids: vec!["old".into()],
    });
    let cancel = h.take("/api/v1/orders/old");
    assert_eq!(cancel.method, Method::Delete);
    h.response(&cancel, status, &body);
    h.pace();
    let [error] = std::mem::take(&mut h.failures).try_into().unwrap();
    assert_ne!(error.message, REDUCE_ONLY_REFUSED, "{error:?}");
    assert_eq!(error.outcome, Some(Outcome::Rejected), "{error:?}");
}

#[test]
fn a_refusal_after_an_accepted_placement_is_never_rejected() {
    let mut h = Harness::new();
    let mut second = order();
    second.client_order_id = Some("caller_second".into());
    place(&mut h, vec![order(), second]);
    h.metadata(false, "CROSS");
    let first = h.take("/api/v1/orders");
    h.response(&first, 200, r#"{"code":"200000","data":{"orderId":"one"}}"#);
    h.pace();
    let second = h.take("/api/v1/orders");
    h.response(
        &second,
        200,
        r#"{"code":"300003","msg":"Balance insufficient"}"#,
    );
    h.pace();
    assert_eq!(h.failures.len(), 1);
    assert_eq!(h.failures[0].outcome, None);
}

#[test]
fn cancel_legs_combine_outcomes_without_overclaiming() {
    use safe_cex_engine::{ErrorKind, Outcome};
    for (first, second, outcome) in [
        // A refused first leg then an undocumented answer: the outcome is not proven.
        (
            (400, r#"{"code":"100001","msg":"Unknown order"}"#),
            (200, r#"{"code":"999999","msg":"new"}"#),
            (Some(ErrorKind::Rejected), None),
        ),
        // A refused leg then a lost answer: Unknown, with the lost leg's kind.
        (
            (400, r#"{"code":"100001","msg":"Unknown order"}"#),
            (0, ""),
            (Some(ErrorKind::Network), Some(Outcome::Unknown)),
        ),
    ] {
        let mut h = Harness::new();
        h.command(Command::CancelOrders {
            command: 1,
            ids: vec!["a".into(), "b".into()],
        });
        let a = h.take("/api/v1/orders/a");
        h.response(&a, first.0, first.1);
        h.pace();
        let b = h.take("/api/v1/orders/b");
        if second.0 == 0 {
            h.event(Event::HttpFailed {
                request: b.id,
                error: "reset",
            });
        } else {
            h.response(&b, second.0, second.1);
        }
        h.pace();
        assert_eq!(
            h.done(1).as_ref().unwrap_err(),
            if outcome.1 == Some(Outcome::Unknown) {
                "KuCoin didn’t confirm this change. Check your open orders before trying again."
            } else {
                "KuCoin API Error 100001: Unknown order (HTTP 400)"
            }
        );
        let [error] = std::mem::take(&mut h.failures).try_into().unwrap();
        assert_eq!((error.kind, error.outcome), outcome);
        if outcome.1.is_some() {
            assert_eq!(error.venue_code, None);
        }
    }
}

#[cfg(feature = "private-adoption-originals")]
#[path = "support/trading_context.rs"]
mod trading_context;

fn leverage_result(h: &Harness, command: u32) -> serde_json::Value {
    serde_json::from_str(&h.done(command).expect("the read must succeed")).unwrap()
}

#[test]
fn a_flat_cross_symbol_reads_margin_then_leverage() {
    let mut h = Harness::new();
    assert_eq!(
        h.engine.capabilities().leverage_query,
        safe_cex_engine::LeverageQuery::OnReadAndMetadata
    );
    h.command(Command::FetchLeverage {
        command: 70,
        symbol: "BTCUSDT".into(),
    });
    let margin = h.take("/api/v2/position/getMarginMode");
    h.response(
        &margin,
        200,
        r#"{"code":"200000","data":{"symbol":"XBTUSDTM","marginMode":"CROSS"}}"#,
    );
    let leverage = h.take("/api/v2/getCrossUserLeverage");
    h.response(
        &leverage,
        200,
        r#"{"code":"200000","data":{"symbol":"XBTUSDTM","leverage":"7"}}"#,
    );
    let value = leverage_result(&h, 70);
    assert_eq!(value["buyLeverage"], 7.0);
    assert_eq!(value["sellLeverage"], 7.0);
    assert_eq!(value["marginType"], "cross");
    assert_eq!(h.engine.store().setting("BTCUSDT").unwrap().leverage, 7.0);
}

#[test]
fn a_flat_isolated_symbol_is_one_as_in_ts_with_no_cross_read() {
    let mut h = Harness::new();
    h.command(Command::FetchLeverage {
        command: 71,
        symbol: "BTCUSDT".into(),
    });
    let margin = h.take("/api/v2/position/getMarginMode");
    h.response(
        &margin,
        200,
        r#"{"code":"200000","data":{"symbol":"XBTUSDTM","marginMode":"ISOLATED"}}"#,
    );
    assert!(!h.has("getCrossUserLeverage"));
    let value = leverage_result(&h, 71);
    assert_eq!(value["buyLeverage"], 1.0);
    assert_eq!(value["marginType"], "isolated");
}

#[test]
fn a_failed_or_invalid_leverage_read_fails_its_command() {
    let mut h = Harness::new();
    h.command(Command::FetchLeverage {
        command: 72,
        symbol: "BTCUSDT".into(),
    });
    let margin = h.take("/api/v2/position/getMarginMode");
    h.response(&margin, 200, r#"{"code":"400100","msg":"denied"}"#);
    assert!(h.done(72).unwrap_err().contains("denied"));

    h.command(Command::FetchLeverage {
        command: 73,
        symbol: "BTCUSDT".into(),
    });
    let margin = h.take("/api/v2/position/getMarginMode");
    h.response(
        &margin,
        200,
        r#"{"code":"200000","data":{"marginMode":"CROSS"}}"#,
    );
    let leverage = h.take("/api/v2/getCrossUserLeverage");
    h.response(
        &leverage,
        200,
        r#"{"code":"200000","data":{"leverage":"0"}}"#,
    );
    assert!(h.done(73).unwrap_err().contains("invalid leverage"));
}

#[test]
fn an_unknown_symbol_leverage_read_sends_nothing() {
    let mut h = Harness::new();
    h.command(Command::FetchLeverage {
        command: 74,
        symbol: "NOPEUSDT".into(),
    });
    assert!(h.done(74).unwrap_err().contains("unknown market"));
    assert!(!h.has("getMarginMode"));
}

/// A buy stop of 6 lots at 100 (it closes a short), whose trigger moves to
/// 120 against a fresh mark of 110; nothing has filled, so the original can
/// be put back exactly.
fn resting_stop(h: &mut Harness) {
    h.set_order("old", OrderType::StopLoss, 6.0);
    h.engine.store_mut().update_order("old", |o| o.filled = 0.0);
    h.fresh_ticker(110.0);
    h.engine.store_mut().set_positions(vec![short_position()]);
}
fn amend_stop(h: &mut Harness, id: &str, price: f64) {
    h.command(Command::AmendOrder {
        command: 1,
        id: id.into(),
        price: Some(price),
        amount: None,
    });
}
fn writes(h: &Harness) -> Vec<String> {
    h.actions
        .iter()
        .filter_map(|a| match a {
            Action::Http(r) if r.method != Method::Get => Some(r.url.clone()),
            _ => None,
        })
        .collect()
}
/// The cancel lands, reads as cancelled with `filled` lots, and the
/// replacement is the next write.
fn to_replacement(h: &mut Harness, id: &str, filled: f64) -> HttpRequest {
    h.metadata(false, "CROSS");
    // A limit replacement's band read admits it; stops read none.
    if h.has("/api/v1/contracts/") {
        h.in_band();
    }
    let cancel = h.take(&format!("/api/v1/orders/{id}"));
    assert_eq!(cancel.method, Method::Delete);
    h.response(
        &cancel,
        200,
        &format!(r#"{{"code":"200000","data":{{"cancelledOrderIds":["{id}"]}}}}"#),
    );
    h.pace();
    h.confirm_cancel(id, 10.0, filled);
    let index = h
        .actions
        .iter()
        .position(|a| matches!(a, Action::Http(r) if r.method == Method::Post))
        .unwrap_or_else(|| panic!("no replacement: {:?}", h.actions));
    let Action::Http(request) = h.actions.remove(index) else {
        unreachable!()
    };
    request
}
fn short_position() -> Position {
    Position {
        id: "BTCUSDT".into(),
        symbol: "BTCUSDT".into(),
        side: PositionSide::Short,
        entry_price: 110.0,
        notional: 0.66,
        leverage: 5.0,
        margin_type: Some(MarginType::Cross),
        position_mode: Some(PositionMode::Oneway),
        unrealized_pnl: 0.0,
        realized_pnl: None,
        contracts: 6.0,
        liquidation_price: 0.0,
        margin_size: None,
        last_update: None,
    }
}
const REFUSED: &str = r#"{"code":"300003","msg":"Balance insufficient"}"#;
fn failure(h: &Harness) -> safe_cex_engine::VenueError {
    h.failures.last().cloned().expect("a typed failure")
}

#[test]
/// Planning rejects an unsafe edit; managed Claim checks it again at release.
fn a_stale_crossed_or_flat_stop_at_the_release_sends_nothing() {
    for case in ["stale", "crossed", "flat"] {
        let mut h = Harness::new();
        resting_stop(&mut h);
        h.engine
            .store_mut()
            .update_order("old", |o| o.reduce_only = true);
        h.engine.store_mut().set_positions(vec![short_position()]);
        if case == "stale" {
            // Fresh when planned, 5.01 s old when the new stop is sent 20 ms later.
            h.now += 4_990.0;
        }
        amend_stop(&mut h, "old", 120.0);
        h.metadata_replies(false, "CROSS");
        // The new stop is planned and sent on the next pacing tick.
        match case {
            "stale" => {}
            // The mark rose through the new trigger before the new stop left.
            "crossed" => h
                .engine
                .store_mut()
                .update_ticker("BTCUSDT", |t| t.mark = 125.0),
            _ => h.engine.store_mut().set_positions(vec![]),
        }
        h.pace();
        assert!(writes(&h).is_empty(), "{case}: {:?}", writes(&h));
        let error = failure(&h);
        let why = match case {
            "stale" => "mark price reference is stale",
            "crossed" => "already crossed the mark price",
            _ => "no position for it to protect",
        };
        assert!(
            error.message.contains("was not changed") && error.message.contains(why),
            "{case}: {}",
            error.message
        );
        assert_eq!(error.outcome, Some(Outcome::NotSent), "{case}");
        assert_eq!(error.protection, None, "{case}: the stop still stands");
        assert!(h.engine.store().order("old").is_some(), "{case}");
    }
}

#[test]
fn a_refused_replacement_puts_the_original_stop_back_once() {
    let mut h = Harness::new();
    resting_stop(&mut h);
    amend_stop(&mut h, "old", 120.0);
    let replacement = to_replacement(&mut h, "old", 0.0);
    assert!(
        replacement
            .body
            .as_deref()
            .unwrap()
            .contains(r#""stopPrice":"120""#)
    );
    h.fresh_ticker(95.0);
    h.response(&replacement, 200, REFUSED);
    h.pace();
    let restore = h.take("/api/v1/");
    let body = restore.body.clone().unwrap();
    for expected in [r#""stopPrice":"100""#, r#""size":"6""#, r#""side":"buy""#] {
        assert!(
            body.contains(expected),
            "the original, not the edit: {body}"
        );
    }
    h.response(
        &restore,
        200,
        r#"{"code":"200000","data":{"orderId":"restored"}}"#,
    );
    h.pace();
    let error = failure(&h);
    assert!(
        error.message.contains("is unchanged") && error.message.contains("put back"),
        "{}",
        error.message
    );
    assert_eq!(error.protection, Some(Protection::Restored));
    assert!(writes(&h).is_empty(), "one put-back only: {:?}", writes(&h));
}

#[test]
fn a_refused_put_back_is_typed_unprotected_and_never_retried() {
    let mut h = Harness::new();
    resting_stop(&mut h);
    amend_stop(&mut h, "old", 120.0);
    let replacement = to_replacement(&mut h, "old", 0.0);
    h.fresh_ticker(95.0);
    h.response(&replacement, 200, REFUSED);
    h.pace();
    let restore = h.take("/api/v1/");
    h.response(&restore, 200, REFUSED);
    h.pace();
    let error = failure(&h);
    assert!(
        error.message.contains("both refused") && error.message.contains("re-place"),
        "{}",
        error.message
    );
    assert_eq!(error.protection, Some(Protection::Unprotected));
    assert!(writes(&h).is_empty(), "{:?}", writes(&h));
}

const RATE_LIMITED: &str = r#"{"code":"429000","msg":"Too Many Requests"}"#;

/// A 429 may have placed the order, so it is unknown: never "refused" or Unprotected.
fn assert_unknown_stop(h: &Harness) {
    let error = failure(h);
    assert!(
        error
            .message
            .contains("wasn’t confirmed. Check your open orders"),
        "{}",
        error.message
    );
    assert!(!error.message.contains("both refused"), "{}", error.message);
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert_eq!(error.protection, None);
    assert!(writes(h).is_empty(), "{:?}", writes(h));
}

#[test]
fn a_rate_limited_put_back_is_unknown_not_unprotected() {
    for (status, body) in [(429, RATE_LIMITED), (200, RATE_LIMITED)] {
        let mut h = Harness::new();
        resting_stop(&mut h);
        amend_stop(&mut h, "old", 120.0);
        let replacement = to_replacement(&mut h, "old", 0.0);
        h.fresh_ticker(95.0);
        h.response(&replacement, 200, REFUSED);
        h.pace();
        let restore = h.take("/api/v1/");
        h.response(&restore, status, body);
        h.pace();
        assert_unknown_stop(&h);
    }
}

#[test]
fn a_rate_limited_replacement_is_unknown_and_never_put_back() {
    let mut h = Harness::new();
    resting_stop(&mut h);
    amend_stop(&mut h, "old", 120.0);
    let replacement = to_replacement(&mut h, "old", 0.0);
    h.response(&replacement, 429, RATE_LIMITED);
    h.pace();
    assert_unknown_stop(&h);
}

#[test]
fn a_stop_that_filled_during_its_cancel_is_not_put_back() {
    let mut h = Harness::new();
    resting_stop(&mut h);
    amend_stop(&mut h, "old", 120.0);
    h.metadata(false, "CROSS");
    h.reply(
        "/api/v1/orders/old",
        r#"{"code":"200000","data":{"cancelledOrderIds":["old"]}}"#,
    );
    h.pace();
    h.confirm_cancel("old", 10.0, 2.0);
    assert!(
        writes(&h).is_empty(),
        "a newly filled target never gets a replacement"
    );
    let error = failure(&h);
    assert!(
        error.message.contains("stop was removed") && error.message.contains("please re-place it"),
        "{}",
        error.message
    );
    assert_eq!(error.protection, Some(Protection::Unprotected));
    assert!(writes(&h).is_empty(), "{:?}", writes(&h));
}

#[test]
fn a_leg_of_a_partly_filled_entry_says_its_stop_was_removed() {
    let mut h = Harness::new();
    h.set_order("parent", OrderType::Limit, 6.0);
    h.set_order("parent__stop_loss", OrderType::StopLoss, 6.0);
    let mut position = short_position();
    position.side = PositionSide::Long;
    h.engine.store_mut().set_positions(vec![position]);
    h.engine
        .store_mut()
        .update_order("parent__stop_loss", |o| o.side = OrderSide::Sell);
    h.fresh_ticker(95.0);
    amend_stop(&mut h, "parent__stop_loss", 90.0);
    let replacement = to_replacement(&mut h, "parent", 4.0);
    h.response(&replacement, 200, REFUSED);
    h.pace();
    let error = failure(&h);
    assert!(
        error.message.contains("stop was removed") && error.message.contains("please re-place it"),
        "{}",
        error.message
    );
    assert_eq!(error.protection, Some(Protection::Unprotected));
    assert!(writes(&h).is_empty(), "{:?}", writes(&h));
}

#[test]
fn an_unknown_replacement_is_never_put_back_or_resent() {
    let mut h = Harness::new();
    resting_stop(&mut h);
    amend_stop(&mut h, "old", 120.0);
    let replacement = to_replacement(&mut h, "old", 0.0);
    h.event(Event::HttpFailed {
        request: replacement.id,
        error: "lost create response",
    });
    h.pace();
    let error = failure(&h);
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert_eq!(error.protection, None);
    assert!(
        writes(&h).is_empty(),
        "no put-back over an unknown: {:?}",
        writes(&h)
    );
}

/// Lost, or refused outright, a confirmation read leaves the accepted cancel
/// unproven: never a refusal that would invite a put-back.
#[test]
fn a_lost_cancel_confirmation_is_unknown_with_no_put_back_or_resend() {
    for refused in [false, true] {
        let mut h = Harness::new();
        resting_stop(&mut h);
        amend_stop(&mut h, "old", 120.0);
        h.metadata(false, "CROSS");
        h.reply(
            "/api/v1/orders/old",
            r#"{"code":"200000","data":{"cancelledOrderIds":["old"]}}"#,
        );
        h.pace();
        for attempt in 0..3 {
            let read = h.take("/api/v1/orders/old");
            assert_eq!(read.method, Method::Get);
            if refused {
                h.response(&read, 400, r#"{"code":"100001","msg":"Parameter error"}"#);
            } else {
                h.event(Event::HttpFailed {
                    request: read.id,
                    error: "lost confirmation read",
                });
            }
            if attempt < 2 {
                h.advance(100.0);
            } else {
                h.pace();
            }
        }
        let error = failure(&h);
        assert_eq!(
            error.outcome,
            Some(Outcome::Unknown),
            "refused read: {refused}"
        );
        assert_eq!(error.protection, None);
        assert!(
            error.message.contains("wasn’t confirmed")
                && error.message.contains("confirm")
                && error.message.contains("no replacement was sent"),
            "{}",
            error.message
        );
        assert!(writes(&h).is_empty(), "{:?}", writes(&h));
        assert!(!h.has("/api/v1/orders/old"), "no further reads");
    }
}

/// A leg whose row carries no source is replaced on its entry's (mark here),
/// so the veto checks the mark, not a last-price default.
#[test]
fn a_leg_crossed_on_the_mark_but_not_the_last_cancels_nothing() {
    let mut h = Harness::new();
    h.set_order("parent", OrderType::Limit, 6.0);
    h.set_order("parent__stop_loss", OrderType::StopLoss, 6.0);
    let mut position = short_position();
    position.side = PositionSide::Long;
    h.engine.store_mut().set_positions(vec![position]);
    h.engine.store_mut().update_order("parent__stop_loss", |o| {
        o.side = OrderSide::Sell;
        o.trigger_type = None;
    });
    h.fresh_ticker(95.0);
    amend_stop(&mut h, "parent__stop_loss", 90.0);
    // The mark falls through the new stop before the cancel; the last does not.
    h.engine
        .store_mut()
        .update_ticker("BTCUSDT", |t| t.mark = 89.0);
    h.metadata(false, "CROSS");
    assert!(writes(&h).is_empty(), "{:?}", writes(&h));
    let error = failure(&h);
    assert!(
        error.message.contains("already crossed the mark price"),
        "{}",
        error.message
    );
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert_eq!(error.protection, None);
}

/// A cancel refused for its signature is re-signed a round trip later; the
/// stop is checked again before that resend.
#[test]
fn a_stop_that_filled_before_its_resigned_cancel_is_left_alone() {
    let mut h = Harness::new();
    resting_stop(&mut h);
    amend_stop(&mut h, "old", 120.0);
    h.metadata(false, "CROSS");
    let cancel = h.take("/api/v1/orders/old");
    assert_eq!(cancel.method, Method::Delete);
    h.engine
        .store_mut()
        .update_order("old", |o| o.filled = 0.002);
    h.response(
        &cancel,
        400,
        r#"{"code":"400005","msg":"Invalid KC-API-SIGN"}"#,
    );
    assert!(writes(&h).is_empty(), "{:?}", writes(&h));
    h.pace();
    let error = failure(&h);
    assert!(
        error.message.contains("was not changed")
            && error
                .message
                .contains("changed or filled before cancellation"),
        "{}",
        error.message
    );
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert_eq!(error.protection, None);
}

/// A cancel answered 404 falls back to the stop family a round trip later;
/// that fallback, and its re-signed resend, are checked like the first.
#[test]
fn a_stop_family_fallback_cancel_is_vetoed_like_the_first() {
    for case in ["crossed", "filled", "resigned"] {
        let mut h = Harness::new();
        resting_stop(&mut h);
        amend_stop(&mut h, "old", 120.0);
        h.metadata(false, "CROSS");
        let cancel = h.take("/api/v1/orders/old");
        let cross = |h: &mut Harness| {
            h.engine
                .store_mut()
                .update_ticker("BTCUSDT", |t| t.mark = 125.0)
        };
        match case {
            "crossed" => cross(&mut h),
            "filled" => {
                h.engine
                    .store_mut()
                    .update_order("old", |o| o.filled = 0.002);
            }
            _ => {}
        }
        h.response(&cancel, 404, r#"{"code":"404","msg":"Not Found"}"#);
        if case == "resigned" {
            let fallback = h.take("/api/v1/stopOrders/old");
            assert_eq!(fallback.method, Method::Delete);
            cross(&mut h);
            h.response(
                &fallback,
                400,
                r#"{"code":"400005","msg":"Invalid KC-API-SIGN"}"#,
            );
        }
        assert!(!h.has("/api/v1/stopOrders"), "{case}: {:?}", writes(&h));
        h.pace();
        let error = failure(&h);
        let why = if case == "filled" {
            "changed or filled before cancellation"
        } else {
            "already crossed the mark price"
        };
        assert!(
            error.message.contains("was not changed") && error.message.contains(why),
            "{case}: {}",
            error.message
        );
        assert_eq!(
            error.outcome,
            Some(if case == "resigned" {
                Outcome::Unknown
            } else {
                Outcome::Rejected
            }),
            "{case}"
        );
        assert_eq!(error.protection, None, "{case}");
        assert!(writes(&h).is_empty(), "{case}: {:?}", writes(&h));
    }
}

fn resting_stop_limit(h: &mut Harness, kind: OrderType, close: bool) {
    resting_stop(h);
    h.engine.store_mut().update_order("old", |o| {
        o.kind = kind;
        o.close = Some(close);
        o.extra.as_mut().unwrap().conditional_order_price = Some(130.0);
    });
    h.engine.store_mut().set_positions(vec![short_position()]);
}

#[test]
fn stop_limit_replacement_preserves_price_type_and_native_lots() {
    for (kind, trigger) in [(OrderType::StopLoss, 120.0), (OrderType::TakeProfit, 90.0)] {
        let mut h = Harness::new();
        resting_stop_limit(&mut h, kind, false);
        amend_stop(&mut h, "old", trigger);
        let request = to_replacement(&mut h, "old", 0.0);
        let body: serde_json::Value =
            serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
        assert_eq!(body["type"], "limit");
        assert_eq!(body["price"], "130");
        assert_eq!(body["stopPrice"], trigger.to_string());
        assert_eq!(body["size"], "6");
        assert_ne!(
            body["closeOrder"], true,
            "omitted closeOrder defaults to false"
        );
        assert_eq!(body["stopPriceType"], "MP");
        assert_eq!(body["timeInForce"], "GTC");
    }
}

#[test]
fn stop_limit_put_back_preserves_original_type_price_trigger_and_size() {
    for kind in [OrderType::StopLoss, OrderType::TakeProfit] {
        let mut h = Harness::new();
        resting_stop_limit(&mut h, kind, false);
        h.command(Command::AmendOrder {
            command: 1,
            id: "old".into(),
            price: Some(if kind == OrderType::StopLoss {
                120.0
            } else {
                90.0
            }),
            amount: Some(8.0),
        });
        let replacement = to_replacement(&mut h, "old", 0.0);
        h.fresh_ticker(original_safe_quote(kind, OrderSide::Buy));
        h.response(&replacement, 200, REFUSED);
        h.pace();
        let restore = h.take("/api/v1/orders");
        let body: serde_json::Value =
            serde_json::from_str(restore.body.as_deref().unwrap()).unwrap();
        assert_eq!(body["type"], "limit");
        assert_eq!(body["price"], "130");
        assert_eq!(body["stopPrice"], "100");
        assert_eq!(
            body["size"], "6",
            "put-back uses original lots, not the edit"
        );
        assert_ne!(
            body["closeOrder"], true,
            "omitted closeOrder defaults to false"
        );
        h.response(
            &restore,
            200,
            r#"{"code":"200000","data":{"orderId":"restored"}}"#,
        );
        h.pace();
        assert_eq!(failure(&h).protection, Some(Protection::Restored));
        assert!(writes(&h).is_empty());
    }
}

#[test]
fn stop_close_flag_is_preserved_even_when_the_native_row_has_a_size() {
    let mut h = Harness::new();
    resting_stop_limit(&mut h, OrderType::StopLoss, true);
    amend_stop(&mut h, "old", 120.0);
    let replacement = new_first(&mut h);
    let body = json_body(&replacement);
    assert_eq!(body["closeOrder"], true);
    assert!(
        body.get("size").is_none(),
        "closeOrder owns the full-position quantity"
    );
    h.response(&replacement, 200, REFUSED);
    h.pace();
    assert_eq!(failure(&h).protection, None, "the old stop never left");
    assert!(writes(&h).is_empty(), "{:?}", writes(&h));
    assert!(h.engine.store().order("old").is_some());
}

#[test]
fn stop_limit_with_unusable_limit_price_is_refused_before_cancel() {
    for price in [0.0, f64::NAN, 0.01] {
        let mut h = Harness::new();
        resting_stop_limit(&mut h, OrderType::StopLoss, false);
        h.engine.store_mut().update_order("old", |o| {
            o.extra.as_mut().unwrap().conditional_order_price = Some(price);
        });
        amend_stop(&mut h, "old", 120.0);
        if h.has("getMarginMode") {
            h.metadata(false, "CROSS");
        }
        assert!(writes(&h).is_empty(), "invalid native limit: {price}");
        assert_eq!(failure(&h).outcome, Some(Outcome::NotSent));
        assert!(h.engine.store().order("old").is_some());
    }
}

#[test]
fn new_app_protection_with_redundant_trigger_remains_stop_market() {
    for kind in [OrderType::StopLoss, OrderType::TakeProfit] {
        let mut h = Harness::new();
        let mut opts = order();
        opts.kind = kind;
        opts.client_order_id = None;
        opts.price = Some(110.0);
        opts.trigger_price = Some(110.0);
        place(&mut h, vec![opts]);
        h.metadata(false, "CROSS");
        let request = h.take("/api/v1/orders");
        let body: serde_json::Value =
            serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
        assert_eq!(body["type"], "market");
        assert_eq!(body["stopPrice"], "110");
        assert!(body.get("price").is_none());
        assert!(body.get("timeInForce").is_none());
    }
}

#[test]
fn new_redundant_trigger_stop_cannot_bypass_post_only_refusal() {
    let mut h = Harness::new();
    let mut opts = order();
    opts.kind = OrderType::StopLoss;
    opts.client_order_id = None;
    opts.trigger_price = opts.price;
    opts.time_in_force = Some(TimeInForce::PostOnly);
    place(&mut h, vec![opts]);
    assert!(
        h.actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 1, .. }))),
        "new PostOnly stop must refuse synchronously"
    );
    assert!(writes(&h).is_empty());
    assert_eq!(failure(&h).outcome, Some(Outcome::NotSent));
}

#[test]
fn new_sized_close_market_or_stop_keeps_the_explicit_native_size() {
    for kind in [
        OrderType::Market,
        OrderType::StopLoss,
        OrderType::TakeProfit,
    ] {
        let mut h = Harness::new();
        let mut opts = order();
        opts.kind = kind;
        opts.client_order_id = None;
        opts.close = Some(true);
        opts.amount = 10.0;
        place(&mut h, vec![opts]);
        h.metadata(false, "CROSS");
        let request = h.take("/api/v1/orders");
        let body: serde_json::Value =
            serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
        assert_eq!(body["size"], "10");
        assert_ne!(body["closeOrder"], true);
        assert_eq!(body["type"], "market");
    }
}

#[test]
fn native_stop_limit_equal_to_its_trigger_stays_limit_on_replacement_and_put_back() {
    let mut h = Harness::new();
    resting_stop_limit(&mut h, OrderType::StopLoss, false);
    h.engine.store_mut().update_order("old", |o| {
        o.price = 130.0;
    });
    h.fresh_ticker(110.0);
    amend_stop(&mut h, "old", 130.0);
    let replacement = to_replacement(&mut h, "old", 0.0);
    let body: serde_json::Value =
        serde_json::from_str(replacement.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["type"], "limit");
    assert_eq!(body["price"], "130");
    assert_eq!(body["stopPrice"], "130");
    h.response(&replacement, 200, REFUSED);
    h.pace();
    let restore = h.take("/api/v1/orders");
    let body: serde_json::Value = serde_json::from_str(restore.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["type"], "limit");
    assert_eq!(body["price"], "130");
    assert_eq!(body["stopPrice"], "130");
}

#[test]
fn an_ordinary_limit_amend_keeps_the_original_close_order_wire_shape() {
    let mut h = Harness::new();
    h.set_order("old", OrderType::Limit, 6.0);
    h.command(Command::AmendOrder {
        command: 1,
        id: "old".into(),
        price: Some(101.0),
        amount: None,
    });
    h.metadata(false, "CROSS");
    h.in_band();
    h.reply(
        "/api/v1/orders/old",
        r#"{"code":"200000","data":{"cancelledOrderIds":["old"]}}"#,
    );
    h.pace();
    h.confirm_cancel("old", 10.0, 4.0);
    let replacement = h.take("/api/v1/orders");
    let body: serde_json::Value =
        serde_json::from_str(replacement.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["type"], "limit");
    assert_eq!(body["size"], "6");
    assert!(
        body.get("closeOrder").is_none(),
        "native default false needs no new field"
    );
}

fn hold_protective_cancel(h: &mut Harness) -> safe_cex_engine::request_context::Preparation {
    h.metadata_replies(false, "CROSS");
    let index = h
        .actions
        .iter()
        .position(|a| matches!(a, Action::SetTimer { at_ms, .. } if *at_ms == h.now + 20.0))
        .unwrap();
    let Action::SetTimer { timer, at_ms } = h.actions.remove(index) else {
        unreachable!()
    };
    h.now = at_ms;
    h.engine.handle(h.now, Event::TimerFired { timer });
    next_cancel_prepare(
        h,
        "https://api-futures.kucoin.com/api/v1/orders/old?symbol=XBTUSDTM",
    )
}
fn next_cancel_prepare(
    h: &mut Harness,
    expected_url: &str,
) -> safe_cex_engine::request_context::Preparation {
    use safe_cex_engine::request_context::HttpAction;
    h.engine.prepare_dispatch(h.now);
    let actions: Vec<_> = h.engine.drain_actions().collect();
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.method == Method::Delete)),
        "no legacy cancel: {actions:?}"
    );
    let preparation = actions.iter().find_map(|a| match a {
        Action::ManagedHttp(action) => match action.as_ref() {
            HttpAction::Prepare {
                preparation,
                request,
                ..
            } if request.method == Method::Delete => {
                assert_eq!(request.url, expected_url);
                Some(*preparation)
            }
            _ => None,
        },
        _ => None,
    });
    assert!(
        preparation.is_some(),
        "the genuine cancel must enter Prepare: {actions:?}"
    );
    preparation.unwrap()
}
fn release_held(h: &mut Harness, preparation: safe_cex_engine::request_context::Preparation) {
    h.engine.http_prepared(
        h.now,
        preparation,
        safe_cex_engine::request_context::Prepared {
            id: preparation.attempt().request.0,
            expires_at: None,
        },
    );
    for action in h.engine.drain_actions().collect::<Vec<_>>() {
        match action {
            Action::ManagedHttp(action) => match *action {
                safe_cex_engine::request_context::HttpAction::Bind {
                    preparation: bound,
                    permit,
                    request,
                } => {
                    assert_eq!(bound, preparation);
                    if matches!(
                        h.engine.claim_http(h.now, permit),
                        Ok(safe_cex_engine::request_context::Claim::Released(_))
                    ) {
                        h.actions.push(Action::Http(request));
                    }
                }
                other => panic!("expected exact bind, got {other:?}"),
            },
            other => h.actions.push(plain(other, &mut h.failures)),
        }
    }
    for action in safe_cex_engine::test_support::prepared_actions(&mut h.engine, h.now) {
        h.actions.push(plain(action, &mut h.failures));
    }
}
#[test]
fn managed_stop_cancel_checks_every_final_claim_after_prepare() {
    for case in ["live", "equal", "stale", "filled", "new_sibling"] {
        let mut h = Harness::new();
        resting_stop_limit(&mut h, OrderType::StopLoss, false);
        let seen = h.now;
        amend_stop(&mut h, "old", 120.0);
        let preparation = hold_protective_cancel(&mut h);
        match case {
            "live" => h.now = seen + 5_000.0,
            "equal" => h
                .engine
                .store_mut()
                .update_ticker("BTCUSDT", |t| t.mark = 120.0),
            "stale" => h.now = seen + 5_000.25,
            "filled" => {
                h.engine
                    .store_mut()
                    .update_order("old", |o| o.filled = 0.001);
            }
            _ => h.set_order("old__take_profit", OrderType::TakeProfit, 6.0),
        }
        release_held(&mut h, preparation);
        if case == "live" {
            let cancel = h.take("/api/v1/orders/old");
            assert_eq!(cancel.method, Method::Delete);
            assert!(h.failures.is_empty());
        } else {
            assert!(writes(&h).is_empty(), "{case}: {:?}", writes(&h));
            assert_eq!(h.failures.len(), 1, "{case}");
            assert_eq!(failure(&h).outcome, Some(Outcome::NotSent), "{case}");
            assert_eq!(failure(&h).protection, None, "{case}");
            assert!(h.engine.store().order("old").is_some());
        }
    }
}
#[test]
fn managed_stop_field_receipts_do_not_borrow_another_source_or_store_write() {
    for case in ["same_mark", "only_last", "only_index", "store_write"] {
        let mut h = Harness::new();
        resting_stop(&mut h);
        h.now += 4_990.0;
        let socket = h.quote_socket.unwrap();
        match case {
            "same_mark" => h.event(Event::WsMessage { socket, text: r#"{"type":"message","topic":"/contract/instrument:XBTUSDTM","data":{"markPrice":110}}"# }),
            "only_index" => h.event(Event::WsMessage { socket, text: r#"{"type":"message","topic":"/contract/instrument:XBTUSDTM","data":{"indexPrice":110}}"# }),
            "only_last" => h.event(Event::WsMessage { socket, text: r#"{"type":"message","topic":"/contractMarket/snapshot:XBTUSDTM","data":{"symbol":"XBTUSDTM","lastPrice":110}}"# }),
            _ => h.engine.store_mut().update_ticker("BTCUSDT", |t| t.mark = 111.0),
        }
        amend_stop(&mut h, "old", 120.0);
        h.metadata(false, "CROSS");
        if case == "same_mark" {
            assert!(
                h.has("/api/v1/orders/old"),
                "an actual unchanged mark event refreshes that field"
            );
            assert_eq!(h.take("/api/v1/orders/old").method, Method::Delete);
        } else {
            assert!(writes(&h).is_empty(), "{case}");
            assert_eq!(failure(&h).outcome, Some(Outcome::NotSent));
        }
    }
}
#[test]
fn managed_stop_ambiguous_writes_never_restore_or_resend() {
    for restore in [false, true] {
        for (status, body) in [
            (408, REFUSED),
            (500, REFUSED),
            (429, REFUSED),
            (200, RATE_LIMITED),
            (200, "{"),
            (200, r#"{"code":"200000","data":{}}"#),
            (200, r#"{"code":"900000","msg":"unlisted"}"#),
        ] {
            let mut h = Harness::new();
            resting_stop(&mut h);
            amend_stop(&mut h, "old", 120.0);
            let mut request = to_replacement(&mut h, "old", 0.0);
            if restore {
                h.fresh_ticker(95.0);
                h.response(&request, 200, REFUSED);
                h.pace();
                request = h.take("/api/v1/orders");
            }
            h.response(&request, status, body);
            h.pace();
            assert_eq!(
                h.failures.len(),
                1,
                "restore={restore} status={status} {body}"
            );
            assert_eq!(failure(&h).outcome, Some(Outcome::Unknown));
            assert_eq!(failure(&h).protection, None);
            assert!(writes(&h).is_empty());
            assert!(failure(&h).message.contains("confirm"));
        }
    }
}
#[test]
fn managed_stop_cancellation_proof_requires_exact_terminal_identity_and_fills() {
    for data in [
        r#"{"id":"foreign","isActive":false,"cancelExist":true,"filledSize":0}"#,
        r#"{"id":"old","isActive":false,"cancelExist":true,"filledSize":null}"#,
        r#"{"id":"old","isActive":false,"cancelExist":true,"filledSize":""}"#,
        r#"{"id":"old","isActive":false,"cancelExist":true,"filledSize":-1}"#,
        r#"{"id":"old","isActive":false,"cancelExist":true,"filledSize":0,"dealSize":1}"#,
    ] {
        let mut h = Harness::new();
        resting_stop(&mut h);
        amend_stop(&mut h, "old", 120.0);
        h.metadata(false, "CROSS");
        h.reply(
            "/api/v1/orders/old",
            r#"{"code":"200000","data":{"cancelledOrderIds":["old"]}}"#,
        );
        h.pace();
        for attempt in 0..3 {
            let read = h.take("/api/v1/orders/old");
            assert_eq!(read.method, Method::Get);
            h.response(&read, 200, &format!(r#"{{"code":"200000","data":{data}}}"#));
            if h.actions
                .iter()
                .any(|a| matches!(a, Action::SetTimer { at_ms, .. } if *at_ms == h.now + 20.0))
            {
                h.pace();
            }
            assert!(
                writes(&h).is_empty(),
                "unproven target/fills cannot authorize a create: {data}"
            );
            if attempt < 2 {
                h.advance(100.0);
            }
        }
        assert_eq!(h.failures.len(), 1, "{data}");
        assert_eq!(failure(&h).outcome, Some(Outcome::Unknown));
        assert_eq!(failure(&h).protection, None);
        assert!(h.engine.store().order("old").is_some());
        assert!(writes(&h).is_empty());
    }
}
#[test]
fn managed_stop_final_create_claim_rechecks_flatness_and_new_fills() {
    for case in ["flat", "fill", "new_order"] {
        let mut h = Harness::new();
        resting_stop(&mut h);
        let original = h.engine.store().order("old").unwrap().clone();
        amend_stop(&mut h, "old", 120.0);
        h.metadata(false, "CROSS");
        h.reply(
            "/api/v1/orders/old",
            r#"{"code":"200000","data":{"cancelledOrderIds":["old"]}}"#,
        );
        h.pace();
        let read = h.take("/api/v1/orders/old");
        h.response(&read, 200, r#"{"code":"200000","data":{"id":"old","isActive":false,"cancelExist":true,"filledSize":0}}"#);
        match case {
            "flat" => h.engine.store_mut().set_positions(vec![]),
            "new_order" => h.set_order("old", OrderType::StopLoss, 6.0),
            _ => h.engine.store_mut().upsert_order(Order {
                filled: 0.001,
                ..original
            }),
        }
        h.pace();
        assert!(writes(&h).is_empty(), "{case}");
        assert_eq!(
            failure(&h).protection,
            Some(Protection::Unprotected),
            "{case}"
        );
    }
}

#[test]
fn managed_stop_retirement_and_command_id_reuse_ignore_the_old_callback() {
    let mut h = Harness::new();
    resting_stop(&mut h);
    amend_stop(&mut h, "old", 120.0);
    let held = hold_protective_cancel(&mut h);
    h.engine.store_mut().set_positions(vec![]);
    release_held(&mut h, held);
    assert_eq!(h.failures.len(), 1);
    assert_eq!(failure(&h).outcome, Some(Outcome::NotSent));
    h.engine.store_mut().set_positions(vec![short_position()]);
    amend_stop(&mut h, "old", 120.0);
    h.pace();
    let cancel = h.take("/api/v1/orders/old");
    h.event(Event::HttpResponse {
        request: held.attempt().request,
        response: Response {
            status: 200,
            headers: "",
            body: r#"{"code":"200000","data":{"cancelledOrderIds":["old"]}}"#,
        },
    });
    assert!(
        !h.has("/api/v1/orders/old"),
        "retired generation creates no proof leg"
    );
    assert_eq!(h.failures.len(), 1);
    assert!(h.engine.store().order("old").is_some());
    h.response(
        &cancel,
        200,
        r#"{"code":"200000","data":{"cancelledOrderIds":["old"]}}"#,
    );
    h.pace();
    h.confirm_cancel("old", 10.0, 0.0);
    let replacement = h.take("/api/v1/orders");
    h.response(
        &replacement,
        200,
        r#"{"code":"200000","data":{"orderId":"replacement"}}"#,
    );
    assert_eq!(
        h.done(1),
        Err(h.failures[0].legacy_text()),
        "the earlier generation retains its own failure notice"
    );
    assert_eq!(
        h.actions
            .iter()
            .filter(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 1, .. })))
            .count(),
        1
    );
    assert!(h.actions.iter().any(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 1, result }) if result == r#"["replacement"]"#)));
}

#[test]
fn managed_stop_signature_refusals_are_bounded_and_put_back_is_one_shot() {
    let mut h = Harness::new();
    resting_stop(&mut h);
    amend_stop(&mut h, "old", 120.0);
    let first = to_replacement(&mut h, "old", 0.0);
    let bad_signature = r#"{"code":"400005","msg":"Invalid KC-API-SIGN"}"#;
    h.response(&first, 400, bad_signature);
    let second = h.take("/api/v1/orders");
    assert_eq!(
        first.body, second.body,
        "one retry preserves the exact clientOid/payload"
    );
    h.response(&second, 400, bad_signature);
    h.fresh_ticker(95.0);
    h.pace();
    let restore = h.take("/api/v1/orders");
    assert!(
        restore
            .body
            .as_deref()
            .unwrap()
            .contains(r#""stopPrice":"100""#)
    );
    h.response(&restore, 400, bad_signature);
    assert!(writes(&h).is_empty(), "the put-back is never re-sent");
    h.pace();
    assert_eq!(failure(&h).protection, Some(Protection::Unprotected));
    assert!(failure(&h).message.contains("re-place"));
    assert!(writes(&h).is_empty(), "no re-sign or second put-back");
}

#[test]
fn managed_stop_fallback_and_resign_claims_recheck_after_their_own_prepare() {
    for fallback in [false, true] {
        let mut h = Harness::new();
        resting_stop(&mut h);
        amend_stop(&mut h, "old", 120.0);
        h.metadata(false, "CROSS");
        let cancel = h.take("/api/v1/orders/old");
        let (status, body, url) = if fallback {
            (
                404,
                r#"{"code":"404000","msg":"URL Not Found"}"#,
                "https://api-futures.kucoin.com/api/v1/stopOrders/old",
            )
        } else {
            (
                400,
                r#"{"code":"400005","msg":"Invalid KC-API-SIGN"}"#,
                "https://api-futures.kucoin.com/api/v1/orders/old?symbol=XBTUSDTM",
            )
        };
        h.now += 1.0;
        h.engine.handle(
            h.now,
            Event::HttpResponse {
                request: cancel.id,
                response: Response {
                    status,
                    headers: "",
                    body,
                },
            },
        );
        let held = next_cancel_prepare(&mut h, url);
        h.engine
            .store_mut()
            .update_ticker("BTCUSDT", |t| t.mark = 120.0);
        release_held(&mut h, held);
        assert!(writes(&h).is_empty());
        assert_eq!(h.failures.len(), 1);
        assert!(failure(&h).message.contains("already crossed"));
        assert_eq!(
            failure(&h).outcome,
            Some(if fallback {
                Outcome::Rejected
            } else {
                Outcome::Unknown
            })
        );
        assert!(h.engine.store().order("old").is_some());
    }
}

#[test]
fn managed_stop_confirmed_fallback_and_resigned_cancel_complete_once() {
    for fallback in [false, true] {
        let mut h = Harness::new();
        resting_stop(&mut h);
        amend_stop(&mut h, "old", 120.0);
        h.metadata(false, "CROSS");
        let first = h.take("/api/v1/orders/old");
        h.response(
            &first,
            if fallback { 404 } else { 400 },
            if fallback {
                r#"{"code":"404000","msg":"URL Not Found"}"#
            } else {
                r#"{"code":"400005","msg":"Invalid KC-API-SIGN"}"#
            },
        );
        let cancel = h.take(if fallback {
            "/api/v1/stopOrders/old"
        } else {
            "/api/v1/orders/old"
        });
        assert_eq!(cancel.method, Method::Delete);
        h.response(
            &cancel,
            200,
            r#"{"code":"200000","data":{"cancelledOrderIds":["old"]}}"#,
        );
        h.pace();
        h.confirm_cancel("old", 10.0, 0.0);
        let replacement = h.take("/api/v1/orders");
        h.response(
            &replacement,
            200,
            r#"{"code":"200000","data":{"orderId":"replacement"}}"#,
        );
        h.pace();
        let results: Vec<_> = h
            .actions
            .iter()
            .filter_map(|a| match a {
                Action::Notice(Notice::CommandDone { command: 1, result }) => Some(result.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            results,
            [r#"["replacement"]"#],
            "fallback={fallback}: {:?}",
            h.failures
        );
        assert!(h.failures.is_empty());
        assert!(writes(&h).is_empty());
    }
}

#[test]
fn managed_stop_discovery_receipts_keep_row_time_and_require_a_valid_native_field() {
    for case in ["live", "stale", "fallback", "rejected"] {
        let mut h = Harness::new();
        *h.engine.store_mut() = safe_cex_engine::Store::default();
        h.engine.start(h.now);
        h.event(Event::PollCeilingChanged { ceiling_ms: None });
        h.reply("/contracts/active", r#"{"code":"200000","data":[{"symbol":"XBTUSDTM","baseCurrency":"BTC","quoteCurrency":"USDT","settleCurrency":"USDT","status":"Open","lotSize":1,"tickSize":0.1,"multiplier":0.001,"maxOrderQty":1000,"maxLeverage":100}]}"#);
        let tickers = h.take("/allTickers");
        assert_eq!(tickers.method, Method::Get);
        h.event(Event::HttpStart {
            request: tickers.id,
            status: 200,
            headers: "",
        });
        let body = if case == "fallback" {
            r#"{"code":"200000","data":[{"symbol":"XBTUSDTM","price":"110"}]"#
        } else if case == "rejected" {
            r#"{"code":"400100","data":[{"symbol":"XBTUSDTM","price":"110","markPrice":"110"}]"#
        } else {
            r#"{"code":"200000","data":[{"symbol":"XBTUSDTM","price":"110","markPrice":"110"}]"#
        };
        h.event(Event::HttpChunk {
            request: tickers.id,
            data: body.as_bytes(),
        });
        // The row was staged now; the end of the envelope grants no new quote age.
        h.now += if case == "stale" { 4_980.25 } else { 4_980.0 };
        h.event(Event::HttpChunk {
            request: tickers.id,
            data: b"}",
        });
        h.event(Event::HttpEnd {
            request: tickers.id,
        });
        if case == "rejected" {
            h.engine
                .store_mut()
                .update_ticker("BTCUSDT", |ticker| ticker.mark = 110.0);
        }
        h.actions.clear();
        h.set_order("old", OrderType::StopLoss, 6.0);
        h.engine.store_mut().update_order("old", |o| o.filled = 0.0);
        h.engine.store_mut().set_positions(vec![short_position()]);
        amend_stop(&mut h, "old", 120.0);
        h.metadata(false, "CROSS");
        if case == "live" {
            assert_eq!(h.take("/api/v1/orders/old").method, Method::Delete);
        } else {
            assert!(writes(&h).is_empty(), "{case}: {:?}", writes(&h));
            assert_eq!(failure(&h).outcome, Some(Outcome::NotSent), "{case}");
            assert!(h.engine.store().order("old").is_some());
        }
    }
}

fn protective_kind(h: &mut Harness, kind: OrderType, side: OrderSide) -> f64 {
    resting_stop_limit(h, kind, false);
    h.engine
        .store_mut()
        .update_order("old", |order| order.side = side);
    let mut position = short_position();
    position.side = if side == OrderSide::Buy {
        PositionSide::Short
    } else {
        PositionSide::Long
    };
    h.engine.store_mut().set_positions(vec![position]);
    if (kind == OrderType::StopLoss) == (side == OrderSide::Buy) {
        120.0
    } else {
        90.0
    }
}
fn original_safe_quote(kind: OrderType, side: OrderSide) -> f64 {
    if (kind == OrderType::StopLoss) == (side == OrderSide::Buy) {
        95.0
    } else {
        110.0
    }
}
fn confirm_protective_target(h: &mut Harness) {
    h.metadata(false, "CROSS");
    h.reply(
        "/api/v1/orders/old",
        r#"{"code":"200000","data":{"cancelledOrderIds":["old"]}}"#,
    );
    h.pace();
    let read = h.take("/api/v1/orders/old");
    assert_eq!(read.method, Method::Get);
    h.response(&read, 200, r#"{"code":"200000","data":{"id":"old","isActive":false,"cancelExist":true,"filledSize":0}}"#);
}
fn hold_protective_create(
    h: &mut Harness,
    trigger: f64,
) -> safe_cex_engine::request_context::Preparation {
    use safe_cex_engine::request_context::HttpAction;
    let index = h
        .actions
        .iter()
        .position(|a| matches!(a, Action::SetTimer { at_ms, .. } if *at_ms == h.now + 20.0))
        .unwrap();
    let Action::SetTimer { timer, at_ms } = h.actions.remove(index) else {
        unreachable!()
    };
    h.now = at_ms;
    h.engine.handle(h.now, Event::TimerFired { timer });
    h.engine.prepare_dispatch(h.now);
    let actions: Vec<_> = h.engine.drain_actions().collect();
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.method == Method::Post))
    );
    let preparation = actions.iter().find_map(|action| match action {
        Action::ManagedHttp(action) => match action.as_ref() {
            HttpAction::Prepare {
                preparation,
                request,
                ..
            } if request.method == Method::Post => {
                assert_eq!(request.url, "https://api-futures.kucoin.com/api/v1/orders");
                let body: serde_json::Value =
                    serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
                assert_eq!(body["stopPrice"], trigger.to_string());
                assert_eq!(body["type"], "limit");
                assert_eq!(body["price"], "130");
                Some(*preparation)
            }
            _ => None,
        },
        _ => None,
    });
    assert!(
        preparation.is_some(),
        "a genuine prepared create: {actions:?}"
    );
    preparation.unwrap()
}

#[test]
fn replacement_claim_checks_its_own_fresh_trigger_for_both_kinds_and_sides() {
    for kind in [OrderType::StopLoss, OrderType::TakeProfit] {
        for side in [OrderSide::Buy, OrderSide::Sell] {
            for case in ["equal", "stale", "live"] {
                let mut h = Harness::new();
                let trigger = protective_kind(&mut h, kind, side);
                let seen = h.now;
                amend_stop(&mut h, "old", trigger);
                confirm_protective_target(&mut h);
                let held = hold_protective_create(&mut h, trigger);
                match case {
                    "equal" => h.fresh_ticker(trigger),
                    "stale" => h.now = seen + 5_000.25,
                    _ => h.now = seen + 5_000.0,
                }
                release_held(&mut h, held);
                if case == "live" {
                    assert_eq!(h.take("/api/v1/orders").method, Method::Post);
                    assert!(h.failures.is_empty());
                } else {
                    assert!(
                        writes(&h).is_empty(),
                        "{kind:?} {side:?} {case}: {:?}",
                        writes(&h)
                    );
                    assert_eq!(h.failures.len(), 1);
                    assert_eq!(failure(&h).protection, Some(Protection::Unprotected));
                    assert!(failure(&h).message.contains(if case == "equal" {
                        "crossed"
                    } else {
                        "stale"
                    }));
                    assert!(h.engine.store().order("old").is_none());
                }
            }
        }
    }
}

#[test]
fn put_back_claim_checks_the_original_trigger_for_both_kinds_and_sides() {
    for kind in [OrderType::StopLoss, OrderType::TakeProfit] {
        for side in [OrderSide::Buy, OrderSide::Sell] {
            for case in ["equal", "stale", "live"] {
                let mut h = Harness::new();
                let trigger = protective_kind(&mut h, kind, side);
                amend_stop(&mut h, "old", trigger);
                let replacement = to_replacement(&mut h, "old", 0.0);
                h.fresh_ticker(original_safe_quote(kind, side));
                let seen = h.now;
                h.response(&replacement, 200, REFUSED);
                let held = hold_protective_create(&mut h, 100.0);
                match case {
                    "equal" => h.fresh_ticker(100.0),
                    "stale" => h.now = seen + 5_000.25,
                    _ => h.now = seen + 5_000.0,
                }
                release_held(&mut h, held);
                if case == "live" {
                    assert_eq!(h.take("/api/v1/orders").method, Method::Post);
                    assert!(h.failures.is_empty());
                } else {
                    assert!(
                        writes(&h).is_empty(),
                        "{kind:?} {side:?} {case}: {:?}",
                        writes(&h)
                    );
                    assert_eq!(h.failures.len(), 1);
                    assert_eq!(failure(&h).protection, Some(Protection::Unprotected));
                    assert!(failure(&h).message.contains(if case == "equal" {
                        "crossed"
                    } else {
                        "stale"
                    }));
                    assert!(h.engine.store().order("old").is_none());
                }
            }
        }
    }
}

#[test]
fn replacement_crossed_during_proof_polling_sends_no_create_or_put_back() {
    for kind in [OrderType::StopLoss, OrderType::TakeProfit] {
        let mut h = Harness::new();
        let trigger = protective_kind(&mut h, kind, OrderSide::Buy);
        amend_stop(&mut h, "old", trigger);
        h.metadata(false, "CROSS");
        h.reply(
            "/api/v1/orders/old",
            r#"{"code":"200000","data":{"cancelledOrderIds":["old"]}}"#,
        );
        h.pace();
        let first = h.take("/api/v1/orders/old");
        h.response(
            &first,
            200,
            r#"{"code":"200000","data":{"id":"old","isActive":true,"filledSize":0}}"#,
        );
        h.fresh_ticker(trigger);
        h.advance(100.0);
        let proof = h.take("/api/v1/orders/old");
        h.response(&proof, 200, r#"{"code":"200000","data":{"id":"old","isActive":false,"cancelExist":true,"filledSize":0}}"#);
        h.pace();
        assert!(writes(&h).is_empty(), "{kind:?}: {:?}", writes(&h));
        assert_eq!(h.failures.len(), 1);
        assert_eq!(failure(&h).protection, Some(Protection::Unprotected));
        assert!(failure(&h).message.contains("crossed"));
    }
}

#[test]
fn protective_failure_words_keep_the_kind_and_protected_position_side() {
    for kind in [OrderType::StopLoss, OrderType::TakeProfit] {
        for side in [OrderSide::Buy, OrderSide::Sell] {
            for result in [
                "restored",
                "refused",
                "unknown_cancel",
                "unknown_proof",
                "unknown_place",
                "unknown_restore",
            ] {
                let mut h = Harness::new();
                let trigger = protective_kind(&mut h, kind, side);
                amend_stop(&mut h, "old", trigger);
                if result == "unknown_cancel" {
                    h.metadata(false, "CROSS");
                    let cancel = h.take("/api/v1/orders/old");
                    h.event(Event::HttpFailed {
                        request: cancel.id,
                        error: "lost cancel",
                    });
                } else if result == "unknown_proof" {
                    h.metadata(false, "CROSS");
                    h.reply(
                        "/api/v1/orders/old",
                        r#"{"code":"200000","data":{"cancelledOrderIds":["old"]}}"#,
                    );
                    h.pace();
                    for attempt in 0..3 {
                        let read = h.take("/api/v1/orders/old");
                        h.event(Event::HttpFailed {
                            request: read.id,
                            error: "lost proof",
                        });
                        if attempt < 2 {
                            h.advance(100.0);
                        }
                    }
                } else {
                    let replacement = to_replacement(&mut h, "old", 0.0);
                    if result == "unknown_place" {
                        h.event(Event::HttpFailed {
                            request: replacement.id,
                            error: "lost replacement",
                        });
                    } else {
                        h.fresh_ticker(original_safe_quote(kind, side));
                        h.response(&replacement, 200, REFUSED);
                        h.pace();
                        let restore = h.take("/api/v1/orders");
                        match result {
                            "restored" => h.response(
                                &restore,
                                200,
                                r#"{"code":"200000","data":{"orderId":"restored"}}"#,
                            ),
                            "refused" => h.response(&restore, 200, REFUSED),
                            _ => h.event(Event::HttpFailed {
                                request: restore.id,
                                error: "lost put-back",
                            }),
                        }
                    }
                }
                let error = failure(&h);
                let position = if side == OrderSide::Buy {
                    "short"
                } else {
                    "long"
                };
                let label = if kind == OrderType::TakeProfit {
                    "take profit"
                } else {
                    "stop"
                };
                let prefix = match result {
                    "restored" => {
                        format!("Your BTCUSDT {position} position's {label} is unchanged")
                    }
                    "refused" => format!("Your BTCUSDT {position} position has no {label}"),
                    "unknown_cancel" => format!(
                        "The {label} edit for your BTCUSDT {position} position wasn’t confirmed"
                    ),
                    "unknown_proof" => format!(
                        "The {label} cancellation for your BTCUSDT {position} position wasn’t confirmed"
                    ),
                    "unknown_place" => {
                        format!(
                            "The replacement {label} for your BTCUSDT {position} position wasn’t confirmed"
                        )
                    }
                    _ => format!(
                        "Restoring the original {label} for your BTCUSDT {position} position wasn’t confirmed"
                    ),
                };
                assert!(
                    error.message.starts_with(&prefix),
                    "{result}: {}",
                    error.message
                );
                assert_eq!(
                    error.message.matches("BTCUSDT").count(),
                    1,
                    "{}",
                    error.message
                );
                assert_eq!(
                    error.protection,
                    match result {
                        "restored" => Some(Protection::Restored),
                        "refused" => Some(Protection::Unprotected),
                        _ => None,
                    }
                );
                assert!(writes(&h).is_empty());
            }
        }
    }
}

// Dispatched writes: transport ambiguity and native rate limits never prove refusal.
#[test]
fn dispatched_write_ambiguity_matrix() {
    for (status, body) in [
        (429, "{}"),
        (429, REFUSED),
        (429, RATE_LIMITED),
        (429, r#"{"code":"400005","msg":"signature refused"}"#),
        (200, RATE_LIMITED),
        (408, REFUSED),
        (500, REFUSED),
        (503, RATE_LIMITED),
        (408, r#"{"code":"400005","msg":"signature refused"}"#),
        (500, r#"{"code":"400005","msg":"signature refused"}"#),
        (503, r#"{"code":"400005","msg":"signature refused"}"#),
        (599, r#"{"code":"400005","msg":"signature refused"}"#),
        (400, r#"{"code":"429000","msg":"Too Many Requests"}"#),
        (404, r#"{"code":"429000","msg":"Too Many Requests"}"#),
        (200, BUSINESS_RATE_LIMITED),
        (404, BUSINESS_RATE_LIMITED),
    ] {
        for operation in [
            "create",
            "stop_create",
            "amend_cancel",
            "amend_replace",
            "stop_cancel",
            "stop_replace",
            "stop_restore",
            "cancel",
            "cancel_stop",
            "setting",
        ] {
            let mut h = Harness::new();
            let request = match operation {
                "create" | "stop_create" => {
                    let mut o = order();
                    if operation == "stop_create" {
                        o.kind = OrderType::StopLoss;
                        o.client_order_id = None;
                        o.price = Some(90.0);
                    }
                    place(&mut h, vec![o]);
                    h.metadata(false, "CROSS");
                    h.take("/api/v1/")
                }
                "amend_cancel" | "amend_replace" | "stop_cancel" | "stop_replace"
                | "stop_restore" => {
                    if operation.starts_with("stop") {
                        resting_stop(&mut h);
                    } else {
                        h.set_order("old", OrderType::Limit, 6.0);
                    }
                    amend_stop(&mut h, "old", 120.0);
                    if operation.ends_with("replace") || operation == "stop_restore" {
                        let request = to_replacement(
                            &mut h,
                            "old",
                            if operation == "amend_replace" {
                                4.0
                            } else {
                                0.0
                            },
                        );
                        if operation == "stop_restore" {
                            h.fresh_ticker(95.0);
                            h.response(&request, 200, REFUSED);
                            h.pace();
                            h.take("/api/v1/orders")
                        } else {
                            request
                        }
                    } else {
                        h.metadata(false, "CROSS");
                        if operation == "amend_cancel" {
                            h.in_band();
                        }
                        h.take("/api/v1/orders/old")
                    }
                }
                "cancel" | "cancel_stop" => {
                    h.set_order(
                        "old",
                        if operation == "cancel_stop" {
                            OrderType::StopLoss
                        } else {
                            OrderType::Limit
                        },
                        6.0,
                    );
                    h.command(Command::CancelOrders {
                        command: 1,
                        ids: vec!["old".into()],
                    });
                    h.take("/api/v1/")
                }
                _ => {
                    h.command(Command::SetLeverage {
                        command: 1,
                        symbol: "BTCUSDT".into(),
                        leverage: 10.0,
                        side: None,
                    });
                    h.metadata(false, "CROSS");
                    h.take("changeCrossUserLeverage")
                }
            };
            assert_ne!(request.method, Method::Get, "{operation}");
            h.response(&request, status, body);
            assert!(
                writes(&h).is_empty(),
                "immediate resend/put-back: {operation} {status} {body}: {:?}",
                writes(&h)
            );
            h.pace();
            let error = failure(&h);
            let case = format!("{operation} {status} {body}: {error:?}");
            assert_eq!(error.outcome, Some(Outcome::Unknown), "{case}");
            let text = error.legacy_text().to_lowercase();
            // A setting is no order, so its guidance names the setting (TEALSTREET-NEXT-ESS).
            let guidance = if operation == "setting" {
                text.contains("check the setting before trying again")
                    && !text.contains("open orders")
            } else {
                text.replace("check your open orders", "check open orders")
                    .contains("check open orders")
            };
            assert!(text.contains("confirm") && guidance, "{case}");
            assert!(
                !text.contains("refused") && !text.contains("no stop"),
                "{case}"
            );
            assert_eq!(error.protection, None, "{case}");
            assert!(writes(&h).is_empty(), "resend/put-back: {case}");
        }
    }
}

const BUSINESS_RATE_LIMITED: &str =
    r#"{"code":"200002","msg":"Too many requests in a short period of time"}"#;

#[test]
fn review_3259_futures_business_rate_create_is_unknown() {
    let mut h = Harness::new();
    place(&mut h, vec![order()]);
    h.metadata(false, "CROSS");
    let request = h.take("/api/v1/orders");
    h.response(&request, 200, BUSINESS_RATE_LIMITED);
    h.pace();
    let error = failure(&h);
    assert_eq!(error.outcome, Some(Outcome::Unknown), "{error:?}");
    assert_eq!(error.kind, Some(safe_cex_engine::ErrorKind::RateLimited));
    assert_eq!(error.venue_code.as_deref(), Some("200002"));
    assert!(
        error.message.contains("confirm")
            && error
                .message
                .replace("Check your open orders", "Check Open Orders")
                .contains("Check Open Orders")
    );
    assert!(writes(&h).is_empty());
}

#[test]
fn review_3259_futures_business_rate_cancel_never_falls_back() {
    let mut h = Harness::new();
    h.command(Command::CancelOrders {
        command: 1,
        ids: vec!["a".into()],
    });
    let request = h.take("/api/v1/orders/a");
    h.response(&request, 404, BUSINESS_RATE_LIMITED);
    assert!(
        writes(&h).is_empty(),
        "rate response released another cancel: {:?}",
        writes(&h)
    );
    h.pace();
    let error = failure(&h);
    assert_eq!(error.outcome, Some(Outcome::Unknown), "{error:?}");
    assert_eq!(error.kind, Some(safe_cex_engine::ErrorKind::RateLimited));
    assert!(
        error.message.contains("confirm")
            && error
                .message
                .replace("Check your open orders", "Check Open Orders")
                .contains("Check Open Orders")
    );
    assert!(writes(&h).is_empty());
}

#[test]
fn review_3259_cancel_job_keeps_the_unknown_legs_text() {
    for unknown_first in [false, true] {
        let mut h = Harness::new();
        h.command(Command::CancelOrders {
            command: 1,
            ids: vec!["a".into(), "b".into()],
        });
        for (index, id) in ["a", "b"].into_iter().enumerate() {
            let request = h.take(&format!("/api/v1/orders/{id}"));
            if (index == 0) == unknown_first {
                h.response(&request, 200, RATE_LIMITED);
            } else {
                h.response(
                    &request,
                    400,
                    r#"{"code":"400100","msg":"cancellation refused"}"#,
                );
            }
            h.pace();
        }
        let error = failure(&h);
        assert_eq!(error.outcome, Some(Outcome::Unknown), "{error:?}");
        assert_eq!(error.venue_code.as_deref(), Some("429000"));
        assert!(
            error.message.contains("confirm")
                && error
                    .message
                    .replace("Check your open orders", "Check Open Orders")
                    .contains("Check Open Orders"),
            "{error:?}"
        );
        assert!(!error.message.contains("refused"), "{error:?}");
        assert!(writes(&h).is_empty());
    }
}

#[test]
fn review_3259_futures_warning_is_normalized_before_the_terminal() {
    for operation in ["create", "amend", "cancel", "setting"] {
        let mut h = Harness::new();
        let request = match operation {
            "create" => {
                place(&mut h, vec![order()]);
                h.metadata(false, "CROSS");
                h.take("/api/v1/orders")
            }
            "amend" => {
                h.set_order("old", OrderType::Limit, 6.0);
                amend_stop(&mut h, "old", 120.0);
                to_replacement(&mut h, "old", 4.0)
            }
            "cancel" => {
                h.command(Command::CancelOrders {
                    command: 1,
                    ids: vec!["old".into()],
                });
                h.take("/api/v1/orders/old")
            }
            _ => {
                h.command(Command::SetLeverage {
                    command: 1,
                    symbol: "BTCUSDT".into(),
                    leverage: 10.0,
                    side: None,
                });
                h.metadata(false, "CROSS");
                h.take("changeCrossUserLeverage")
            }
        };
        h.actions.clear();
        h.response(
            &request,
            429,
            r#"{"code":"400005","msg":"signature refused"}"#,
        );
        h.pace();
        let warnings: Vec<_> = h
            .actions
            .iter()
            .enumerate()
            .filter_map(|(index, action)| match action {
                Action::Notice(Notice::CommandError {
                    command: 1,
                    message,
                }) => Some((index, message)),
                _ => None,
            })
            .collect();
        assert_eq!(warnings.len(), 1, "{operation}: {:?}", h.actions);
        let (warning_at, message) = warnings[0];
        // A setting is no order, so its guidance names the setting (TEALSTREET-NEXT-ESS).
        let guidance = if operation == "setting" {
            message.contains("Check the setting before trying again")
                && !message.contains("open orders")
        } else {
            message
                .replace("Check your open orders", "Check Open Orders")
                .contains("Check Open Orders")
        };
        assert!(
            message.contains("confirm") && guidance,
            "{operation}: {message}"
        );
        assert!(!message.contains("refused"), "{operation}: {message}");
        let terminal_at = h
            .actions
            .iter()
            .position(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 1, .. })))
            .unwrap();
        assert!(warning_at < terminal_at);
        assert_eq!(message, &failure(&h).message);
        assert!(writes(&h).is_empty());
    }
}

#[test]
fn postmerge_internal_error_does_not_grant_cancel_fallback() {
    for body in [
        r#"{"code":"500000","msg":"system error"}"#,
        r#"{"code":"future-error","msg":"unlisted error"}"#,
        r#"{"code":"200000"}"#,
        "invalid JSON",
    ] {
        let mut h = Harness::new();
        h.command(Command::CancelOrders {
            command: 1,
            ids: vec!["a".into()],
        });
        let request = h.take("/api/v1/orders/a");
        h.response(&request, 404, body);
        let extra = writes(&h);
        if !extra.is_empty() {
            let fallback = h.take("/api/v1/stopOrders/a");
            h.response(
                &fallback,
                200,
                r#"{"code":"200000","data":{"cancelledOrderIds":["a"]}}"#,
            );
        }
        h.pace();
        let terminal = h.done(1);
        assert!(
            extra.is_empty(),
            "extra physical writes: {extra:?}; terminal after successful fallback: {terminal:?}"
        );
        assert_eq!(failure(&h).outcome, Some(Outcome::Unknown));
    }
}

#[test]
fn postmerge_two_cancel_unknown_native_message_stays_actionable() {
    let mut h = Harness::new();
    h.command(Command::CancelOrders {
        command: 1,
        ids: vec!["a".into(), "b".into()],
    });
    for (id, body) in [
        ("a", r#"{"code":"500000","msg":"system error"}"#),
        ("b", r#"{"code":"429000","msg":"rate limit"}"#),
    ] {
        let request = h.take(&format!("/api/v1/orders/{id}"));
        h.response(&request, 200, body);
        h.pace();
    }
    assert!(writes(&h).is_empty());
    let error = failure(&h);
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert_eq!(error.venue_code.as_deref(), Some("500000"));
    assert_eq!(error.venue_message.as_deref(), Some("system error"));
    assert!(
        error.message.contains("confirm")
            && error
                .message
                .replace("Check your open orders", "Check Open Orders")
                .contains("Check Open Orders"),
        "{error:?}"
    );
}
#[test]
fn postmerge_accepted_cancel_proof_warning_explains_uncertainty() {
    let mut h = Harness::new();
    h.set_order("old", OrderType::Limit, 6.0);
    amend_stop(&mut h, "old", 120.0);
    h.metadata(false, "CROSS");
    h.in_band();
    let cancel = h.take("/api/v1/orders/old");
    h.response(
        &cancel,
        200,
        r#"{"code":"200000","data":{"cancelledOrderIds":["old"]}}"#,
    );
    h.pace();
    h.actions
        .retain(|a| !matches!(a, Action::Notice(Notice::CommandError { .. })));
    for attempt in 0..3 {
        let proof = h.take("/api/v1/orders/old");
        assert_eq!(proof.method, Method::Get);
        h.response(&proof, 400, r#"{"code":"400100","msg":"proof refused"}"#);
        if attempt < 2 {
            h.advance(100.);
        }
    }
    h.pace();
    let error = failure(&h);
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert!(writes(&h).is_empty());
    let warnings: Vec<_> = h
        .actions
        .iter()
        .filter_map(|a| match a {
            Action::Notice(Notice::CommandError { message, .. }) => Some(message.as_str()),
            _ => None,
        })
        .collect();
    assert!(!warnings.is_empty());
    assert!(
        warnings.iter().all(|text| text.contains("confirm")
            && text
                .replace("Check your open orders", "Check Open Orders")
                .contains("Check Open Orders")),
        "{warnings:?}"
    );
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn hosted_budget_trade_refusal_keeps_write_reserve_and_typed_reason() {
    let mut h = Harness::new();
    h.command(Command::PlaceOrders {
        command: 91,
        orders: vec![order()],
    });
    h.metadata(true, "CROSS");
    let request = h.take("/orders");
    assert_eq!(
        h.engine.legacy_http_budget_class(request.id, &request.url),
        safe_cex_engine::request_budget::RequestClass::OrderWrite
    );
    assert_eq!(h.engine.http_write_commands(request.id), [91]);
    h.engine
        .legacy_http_budget_refused(h.now, request.id, "Allowance reached. Try again shortly.");
    h.engine.drain_actions().for_each(|action| {
        let action = plain(action, &mut h.failures);
        h.actions.push(action);
    });
    h.pace();
    assert_eq!(h.failures.len(), 1);
    assert_eq!(
        h.failures[0].kind,
        Some(safe_cex_engine::ErrorKind::RateLimited)
    );
    assert_eq!(h.failures[0].outcome, Some(Outcome::NotSent));
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn metadata_prerequisites_use_write_reserve_before_any_order() {
    use safe_cex_engine::request_context::HttpAction;
    let mut h = Harness::new();
    h.engine.handle(
        h.now,
        Event::Command(Command::PlaceOrders {
            command: 1,
            orders: vec![order()],
        }),
    );
    h.engine.prepare_dispatch(h.now);
    let actions: Vec<_> = h.engine.drain_actions().collect();
    let mut reads = 0;
    for action in actions {
        if let Action::ManagedHttp(action) = action
            && let HttpAction::Prepare {
                preparation,
                request,
                ..
            } = *action
        {
            assert_eq!(request.method, Method::Get);
            assert!(
                h.engine.http_request_write_owned(preparation),
                "{}",
                request.url
            );
            reads += 1;
        }
    }
    assert_eq!(reads, 2);
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn refused_metadata_settles_waiting_placement_without_retry_or_timeout() {
    use safe_cex_engine::request_context::{Error, HttpAction};
    let mut h = Harness::new();
    h.engine.handle(
        h.now,
        Event::Command(Command::PlaceOrders {
            command: 1,
            orders: vec![order()],
        }),
    );
    h.engine.prepare_dispatch(h.now);
    let token = h
        .engine
        .drain_actions()
        .find_map(|action| match action {
            Action::ManagedHttp(a) => match *a {
                HttpAction::Prepare {
                    preparation,
                    request,
                    ..
                } if request.url.contains("getMarginMode") => Some(preparation),
                _ => None,
            },
            _ => None,
        })
        .unwrap();
    h.engine.http_preparation_failed(
        h.now,
        token,
        Error::Invalid,
        safe_cex_engine::VenueError::new("Allowance reached. Try again shortly.")
            .kind(safe_cex_engine::ErrorKind::RateLimited)
            .outcome(Outcome::NotSent),
    );
    let actions: Vec<_> = h.engine.drain_actions().collect();
    let error = actions
        .iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandFailed { command: 1, error }) => Some(error),
            _ => None,
        })
        .unwrap_or_else(|| panic!("immediate typed metadata refusal: {actions:?}"));
    assert_eq!(error.kind, Some(safe_cex_engine::ErrorKind::RateLimited));
    assert_eq!(error.outcome, Some(Outcome::NotSent));
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn refused_mode_metadata_leaves_unrelated_cancel_queued() {
    use safe_cex_engine::request_context::{Error, HttpAction};
    let mut h = Harness::new();
    h.set_order("old", OrderType::Limit, 1.);
    h.engine.handle(
        h.now,
        Event::Command(Command::PlaceOrders {
            command: 1,
            orders: vec![order()],
        }),
    );
    h.engine.handle(
        h.now,
        Event::Command(Command::CancelOrders {
            command: 2,
            ids: vec!["old".into()],
        }),
    );
    h.engine.prepare_dispatch(h.now);
    let actions: Vec<_> = h.engine.drain_actions().collect();
    let token = actions
        .iter()
        .find_map(|a| match a {
            Action::ManagedHttp(a) => match a.as_ref() {
                HttpAction::Prepare {
                    preparation,
                    request,
                    ..
                } if request.url.contains("getPositionMode") => Some(*preparation),
                _ => None,
            },
            _ => None,
        })
        .unwrap();
    let (timer, at_ms) = actions
        .iter()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms == h.now + 20. => Some((*timer, *at_ms)),
            _ => None,
        })
        .unwrap();
    let margin = actions
        .iter()
        .find_map(|a| match a {
            Action::ManagedHttp(a) => match a.as_ref() {
                HttpAction::Prepare {
                    preparation,
                    request,
                    ..
                } if request.url.contains("getMarginMode") => Some(*preparation),
                _ => None,
            },
            _ => None,
        })
        .unwrap();
    h.actions.extend(actions);
    h.engine.http_prepared(
        h.now,
        margin,
        safe_cex_engine::request_context::Prepared {
            id: margin.attempt().request.0,
            expires_at: None,
        },
    );
    let actions: Vec<_> = h.engine.drain_actions().collect();
    let margin = actions
        .into_iter()
        .find_map(|a| match a {
            Action::ManagedHttp(a) => match *a {
                HttpAction::Bind {
                    permit, request, ..
                } => {
                    h.engine.claim_http(h.now, permit).unwrap();
                    Some(request)
                }
                _ => None,
            },
            _ => None,
        })
        .unwrap();
    h.response(
        &margin,
        200,
        r#"{"code":"200000","data":{"marginMode":"ISOLATED"}}"#,
    );
    h.engine.http_preparation_failed(
        h.now,
        token,
        Error::Invalid,
        safe_cex_engine::VenueError::new("Allowance reached. Try again shortly.")
            .kind(safe_cex_engine::ErrorKind::RateLimited)
            .outcome(Outcome::NotSent),
    );
    let actions: Vec<_> = h.engine.drain_actions().collect();
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 1, .. })))
    );
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 2, .. })))
    );
    h.actions.extend(actions);
    h.now = at_ms;
    h.event(Event::TimerFired { timer });
    let cancel = h.take("/orders/old");
    h.response(
        &cancel,
        200,
        r#"{"code":"200000","data":{"cancelledOrderIds":["old"]}}"#,
    );
    h.pace();
    assert!(h.done(2).is_ok());
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn protective_metadata_refusal_keeps_original_and_typed_error() {
    use safe_cex_engine::request_context::{Error, HttpAction};
    let mut h = Harness::new();
    let price = protective_kind(&mut h, OrderType::StopLoss, OrderSide::Sell);
    h.engine.handle(
        h.now,
        Event::Command(Command::AmendOrder {
            command: 91,
            id: "old".into(),
            price: Some(price),
            amount: None,
        }),
    );
    h.engine.prepare_dispatch(h.now);
    let token = h
        .engine
        .drain_actions()
        .find_map(|a| match a {
            Action::ManagedHttp(a) => match *a {
                HttpAction::Prepare {
                    preparation,
                    request,
                    ..
                } if request.url.contains("getMarginMode") => Some(preparation),
                _ => None,
            },
            _ => None,
        })
        .unwrap();
    assert!(h.engine.http_request_write_owned(token));
    h.engine.http_preparation_failed(
        h.now,
        token,
        Error::Invalid,
        safe_cex_engine::VenueError::new("Allowance reached. Try again shortly.")
            .kind(safe_cex_engine::ErrorKind::RateLimited)
            .outcome(Outcome::NotSent),
    );
    let actions: Vec<_> = h.engine.drain_actions().collect();
    let error = actions
        .iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandFailed { command: 91, error }) => Some(error),
            _ => None,
        })
        .unwrap();
    assert_eq!(error.kind, Some(safe_cex_engine::ErrorKind::RateLimited));
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert_eq!(
        h.engine.store().order("old").unwrap().status,
        OrderStatus::Open
    );
}

/// A short of `lots`; the store keeps positions in coins.
fn short_of(h: &mut Harness, lots: f64) {
    h.engine.store_mut().set_positions(vec![Position {
        contracts: lots * 0.001,
        ..short_position()
    }]);
}
fn closing_stop(kind: OrderType, lots: f64) -> PlaceOrderOpts {
    let mut opts = order();
    opts.client_order_id = None;
    opts.kind = kind;
    opts.amount = lots;
    opts.price = Some(if kind == OrderType::StopLoss {
        120.0
    } else {
        90.0
    });
    opts.reduce_only = Some(true);
    opts
}
fn json_body(request: &HttpRequest) -> serde_json::Value {
    serde_json::from_str(request.body.as_deref().unwrap()).unwrap()
}
fn assert_whole(body: &serde_json::Value) {
    assert_eq!(body["closeOrder"], true, "{body}");
    assert_eq!(body["reduceOnly"], true, "{body}");
    assert!(body.get("size").is_none(), "{body}");
}
fn assert_sized(body: &serde_json::Value, lots: &str) {
    assert_eq!(body["size"], lots, "{body}");
    assert_ne!(body["closeOrder"], true, "{body}");
}

/// TEAL-1543: KuCoin cancels a fired stop larger than what is left of the position.
#[test]
fn a_stop_for_the_whole_position_is_sent_without_a_size() {
    for hedged in [false, true] {
        for kind in [OrderType::StopLoss, OrderType::TakeProfit] {
            for lots in [10.0, 25.0] {
                let mut h = Harness::new();
                short_of(&mut h, 10.0);
                place(&mut h, vec![closing_stop(kind, lots)]);
                h.metadata(hedged, "CROSS");
                let body = json_body(&h.take("/api/v1/orders"));
                assert_whole(&body);
                if hedged {
                    assert_eq!(body["positionSide"], "SHORT");
                }
            }
        }
    }
}

#[test]
fn a_stop_without_the_reduce_only_field_closes_the_whole_position_too() {
    let mut h = Harness::new();
    short_of(&mut h, 10.0);
    let mut opts = closing_stop(OrderType::StopLoss, 10.0);
    opts.reduce_only = None;
    place(&mut h, vec![opts]);
    h.metadata(false, "CROSS");
    assert_whole(&json_body(&h.take("/api/v1/orders")));
}

#[test]
fn a_smaller_or_order_scoped_stop_keeps_its_size() {
    for (held, lots, scope, size) in [
        (10.0, 4.0, None, "4"),
        (10.0, 10.0, Some(AttachedStopScope::Order), "10"),
        (0.0, 10.0, None, "10"),
    ] {
        let mut h = Harness::new();
        if held > 0.0 {
            short_of(&mut h, held);
        }
        let mut opts = closing_stop(OrderType::StopLoss, lots);
        opts.attached_stop_scope = scope;
        place(&mut h, vec![opts]);
        h.metadata(false, "CROSS");
        assert_sized(&json_body(&h.take("/api/v1/orders")), size);
    }
}

#[test]
fn a_size_edit_decides_again_whether_a_stop_closes_the_whole_position() {
    for (whole_before, edit, size) in [
        (true, 4.0, Some("4")),
        (true, 10.0, None),
        (false, 4.0, Some("4")),
        (false, 10.0, None),
    ] {
        let mut h = Harness::new();
        resting_stop(&mut h);
        short_of(&mut h, 10.0);
        h.engine.store_mut().update_order("old", |o| {
            o.reduce_only = true;
            o.close = Some(whole_before);
        });
        // The stop's own price, 100, is not reached yet.
        h.fresh_ticker(90.0);
        h.command(Command::AmendOrder {
            command: 1,
            id: "old".into(),
            price: None,
            amount: Some(edit),
        });
        let body = json_body(&new_first(&mut h));
        match size {
            Some(size) => assert_sized(&body, size),
            None => assert_whole(&body),
        }
    }
}

#[test]
fn a_whole_stop_limit_keeps_its_size_rule_on_a_size_edit() {
    let mut h = Harness::new();
    resting_stop(&mut h);
    h.engine.store_mut().update_order("old", |o| {
        o.reduce_only = true;
        o.close = Some(true);
        o.extra
            .get_or_insert_with(Default::default)
            .conditional_order_price = Some(121.0);
    });
    h.command(Command::AmendOrder {
        command: 1,
        id: "old".into(),
        price: None,
        amount: Some(4.0),
    });
    h.metadata(false, "CROSS");
    assert!(failure(&h).message.contains("controlled by closeOrder"));
    assert!(writes(&h).is_empty());
}

#[test]
fn a_price_move_keeps_a_sized_stop_sized() {
    let mut h = Harness::new();
    resting_stop(&mut h);
    short_of(&mut h, 6.0);
    h.engine.store_mut().update_order("old", |o| {
        o.reduce_only = true;
    });
    amend_stop(&mut h, "old", 120.0);
    assert_sized(&json_body(&new_first(&mut h)), "6");
}

/// A resting stop that can only close: its edit places the new one first (TEAL-1543).
fn closing_resting(h: &mut Harness) {
    resting_stop(h);
    h.engine
        .store_mut()
        .update_order("old", |o| o.reduce_only = true);
}
/// The first write of the edit is the new stop; the old one is not touched yet.
fn new_first(h: &mut Harness) -> HttpRequest {
    h.metadata(false, "CROSS");
    assert_eq!(writes(h).len(), 1, "{:?}", writes(h));
    let request = h.take("/api/v1/orders");
    assert_eq!(request.method, Method::Post);
    request
}
/// The new stop is accepted as "new", and the cancel of the old one is the next write.
fn then_cancel(h: &mut Harness) -> HttpRequest {
    let request = new_first(h);
    h.response(
        &request,
        200,
        r#"{"code":"200000","data":{"orderId":"new"}}"#,
    );
    h.pace();
    let cancel = h.take("/api/v1/orders/old");
    assert_eq!(cancel.method, Method::Delete);
    cancel
}
fn old_reads(h: &mut Harness, row: &str) {
    let read = h.take("/api/v1/orders/old");
    assert_eq!(read.method, Method::Get);
    h.response(&read, 200, &format!(r#"{{"code":"200000","data":{row}}}"#));
}
const OLD_CANCELLED: &str =
    r#"{"id":"old","isActive":false,"cancelExist":true,"size":6,"filledSize":0}"#;
const OLD_RESTS: &str =
    r#"{"id":"old","isActive":true,"cancelExist":false,"size":6,"filledSize":0}"#;
const NOT_CANCELLABLE: &str = r#"{"code":"100004","msg":"The order cannot be canceled."}"#;

#[test]
fn a_closing_stop_edit_places_the_new_one_before_it_cancels_the_old_one() {
    for whole in [false, true] {
        let mut h = Harness::new();
        closing_resting(&mut h);
        h.engine
            .store_mut()
            .update_order("old", |o| o.close = Some(whole));
        amend_stop(&mut h, "old", 120.0);
        let request = new_first(&mut h);
        let body = json_body(&request);
        assert_eq!(body["stopPrice"], "120");
        if whole {
            assert_whole(&body);
        } else {
            assert_sized(&body, "6");
        }
        assert!(
            writes(&h).is_empty(),
            "no cancel before the answer: {:?}",
            writes(&h)
        );
        h.response(
            &request,
            200,
            r#"{"code":"200000","data":{"orderId":"new"}}"#,
        );
        h.pace();
        let cancel = h.take("/api/v1/orders/old");
        assert_eq!(cancel.method, Method::Delete);
        h.response(
            &cancel,
            200,
            r#"{"code":"200000","data":{"cancelledOrderIds":["old"]}}"#,
        );
        h.pace();
        old_reads(&mut h, OLD_CANCELLED);
        assert_eq!(h.done(1), Ok(r#"["new"]"#.into()));
        assert!(h.failures.is_empty(), "{:?}", h.failures);
        assert!(writes(&h).is_empty(), "{:?}", writes(&h));
    }
}

#[test]
fn a_stop_that_is_not_reduce_only_still_leaves_before_its_replacement() {
    let mut h = Harness::new();
    resting_stop(&mut h);
    amend_stop(&mut h, "old", 120.0);
    h.metadata(false, "CROSS");
    assert_eq!(writes(&h).len(), 1, "{:?}", writes(&h));
    assert_eq!(h.take("/api/v1/orders/old").method, Method::Delete);
}

/// A whole-position stop given a size is an ordinary order again. Without reduce-only that one
/// could open a position, so it must never rest beside the old one.
#[test]
fn a_resized_whole_stop_without_reduce_only_leaves_before_its_replacement() {
    let mut h = Harness::new();
    resting_stop(&mut h);
    h.engine.store_mut().update_order("old", |o| {
        o.close = Some(true);
        o.reduce_only = false;
    });
    // The stop's own price, 100, is not reached yet.
    h.fresh_ticker(90.0);
    h.command(Command::AmendOrder {
        command: 1,
        id: "old".into(),
        price: None,
        amount: Some(5.0),
    });
    h.metadata(false, "CROSS");
    assert_eq!(writes(&h).len(), 1, "{:?}", writes(&h));
    assert_eq!(h.take("/api/v1/orders/old").method, Method::Delete);
}

#[test]
fn a_refused_new_stop_leaves_the_old_one_resting() {
    let mut h = Harness::new();
    closing_resting(&mut h);
    amend_stop(&mut h, "old", 120.0);
    let request = new_first(&mut h);
    h.response(&request, 200, REFUSED);
    h.pace();
    let error = failure(&h);
    assert!(
        error.message.contains("stop was not changed")
            && error.message.contains("Balance insufficient"),
        "{}",
        error.message
    );
    assert_eq!(error.outcome, Some(Outcome::Rejected));
    assert_eq!(error.protection, None);
    assert!(writes(&h).is_empty(), "{:?}", writes(&h));
    assert!(h.engine.store().order("old").is_some());
}

#[test]
fn an_unconfirmed_new_stop_never_cancels_the_old_one() {
    for lost in [false, true] {
        let mut h = Harness::new();
        closing_resting(&mut h);
        amend_stop(&mut h, "old", 120.0);
        let request = new_first(&mut h);
        if lost {
            h.event(Event::HttpFailed {
                request: request.id,
                error: "lost",
            });
        } else {
            h.response(&request, 429, RATE_LIMITED);
        }
        h.pace();
        let error = failure(&h);
        assert!(
            error.message.contains("the old one was kept")
                && error.message.contains("may still be open"),
            "{}",
            error.message
        );
        assert_eq!(error.outcome, Some(Outcome::Unknown));
        assert_eq!(error.protection, None);
        assert!(writes(&h).is_empty(), "{:?}", writes(&h));
        assert!(h.engine.store().order("old").is_some());
    }
}

#[test]
fn a_cancel_refused_because_the_old_stop_has_ended_is_a_finished_edit() {
    for fallback in [false, true] {
        let mut h = Harness::new();
        closing_resting(&mut h);
        amend_stop(&mut h, "old", 120.0);
        let cancel = then_cancel(&mut h);
        if fallback {
            let missing = r#"{"code":"404000","msg":"URL Not Found"}"#;
            h.response(&cancel, 404, missing);
            let second = h.take("/api/v1/stopOrders/old");
            assert_eq!(second.method, Method::Delete);
            h.response(&second, 404, missing);
        } else {
            h.response(&cancel, 200, NOT_CANCELLABLE);
        }
        h.pace();
        old_reads(&mut h, OLD_CANCELLED);
        h.pace();
        for look in 0..4 {
            assert!(h.failures.is_empty(), "{:?}", h.failures);
            open_stops_read(&mut h, &[stop_row("new", 6, PLACED)]);
            if look < 3 {
                h.advance(100.0);
            }
        }
        assert_eq!(h.done(1), Ok(r#"["new"]"#.into()), "{fallback}");
        assert!(h.failures.is_empty(), "{:?}", h.failures);
        assert!(writes(&h).is_empty(), "{:?}", writes(&h));
    }
}

/// A row of KuCoin's open stops: a stop loss of the short position, placed at `at` ms.
fn stop_row(id: &str, lots: u32, at: u64) -> String {
    format!(
        r#"{{"id":"{id}","symbol":"XBTUSDTM","side":"buy","type":"market","stop":"up","stopPrice":"120","size":{lots},"filledSize":0,"reduceOnly":true,"closeOrder":false,"status":"open","isActive":true,"createdAt":{at}}}"#
    )
}
/// The same as a whole-position stop, which KuCoin lists without a size and as done.
fn whole_stop_row(id: &str, at: u64) -> String {
    format!(
        r#"{{"id":"{id}","symbol":"XBTUSDTM","side":"buy","type":"market","stop":"up","stopPrice":"120","size":0,"filledSize":0,"reduceOnly":true,"closeOrder":true,"stopTriggered":false,"cancelExist":false,"status":"done","isActive":false,"createdAt":{at}}}"#
    )
}
/// When KuCoin placed the edit's own new stop.
const PLACED: u64 = 1_700_000_020_000;
fn open_stops_read(h: &mut Harness, rows: &[String]) {
    let read = h.take("/api/v1/stopOrders?status=active&symbol=XBTUSDTM");
    assert_eq!(read.method, Method::Get);
    let rows = rows.join(",");
    h.response(
        &read,
        200,
        &format!(r#"{{"code":"200000","data":{{"items":[{rows}]}}}}"#),
    );
}
/// The short position has `lots` open, and the list of positions is whole if `known`.
fn lots_open(h: &mut Harness, lots: f64, known: bool) {
    let mut position = short_position();
    position.contracts = lots * 0.001;
    let store = h.engine.store_mut();
    store.set_positions(vec![position]);
    store.reconcile_positions(known);
}
/// The old stop's cancel is refused because something else cancelled it; the open stops are next.
fn old_ended_elsewhere(h: &mut Harness, whole: bool) {
    closing_resting(h);
    h.engine
        .store_mut()
        .update_order("old", |o| o.close = Some(whole));
    amend_stop(h, "old", 120.0);
    let cancel = then_cancel(h);
    h.response(&cancel, 200, NOT_CANCELLABLE);
    h.pace();
    old_reads(h, OLD_CANCELLED);
    h.pace();
    lots_open(h, 6.0, true);
}
fn then_withdraw(h: &mut Harness) -> HttpRequest {
    h.pace();
    assert_eq!(writes(h).len(), 1, "{:?}", writes(h));
    let withdraw = h.take("/api/v1/orders/new");
    assert_eq!(withdraw.method, Method::Delete);
    withdraw
}

/// Two edits of one stop at the same moment: the one whose stop came later takes it back when
/// the other covers the whole position, so that exactly one stays.
#[test]
fn an_edit_that_lost_to_another_one_takes_its_own_new_stop_back() {
    // (whether the edit is of a whole-position stop, the other edit's stop)
    for (whole, other) in [
        (false, stop_row("other", 6, PLACED - 60)),
        (false, stop_row("other", 9, PLACED - 60)),
        (false, whole_stop_row("other", PLACED - 60)),
        (true, whole_stop_row("other", PLACED - 60)),
        // placed in the same millisecond: the ID decides, the same way for both edits
        (false, stop_row("another", 6, PLACED)),
    ] {
        let mut h = Harness::new();
        old_ended_elsewhere(&mut h, whole);
        let own = if whole {
            whole_stop_row("new", PLACED)
        } else {
            stop_row("new", 6, PLACED)
        };
        // the other one shows a moment later
        open_stops_read(&mut h, std::slice::from_ref(&own));
        assert!(writes(&h).is_empty(), "{:?}", writes(&h));
        h.advance(100.0);
        open_stops_read(&mut h, &[own, other]);
        let withdraw = then_withdraw(&mut h);
        h.response(
            &withdraw,
            200,
            r#"{"code":"200000","data":{"cancelledOrderIds":["new"]}}"#,
        );
        let error = failure(&h);
        assert!(
            error.message.contains("changed elsewhere at the same time")
                && error.message.contains("taken back"),
            "{}",
            error.message
        );
        assert_ne!(error.outcome, Some(Outcome::Unknown));
        assert!(writes(&h).is_empty(), "{:?}", writes(&h));
    }
}

#[test]
fn a_new_stop_that_could_not_be_taken_back_is_told() {
    for answer in [
        Some(NOT_CANCELLABLE),
        Some(r#"{"code":"200000","data":{"cancelledOrderIds":[]}}"#),
        None,
    ] {
        let mut h = Harness::new();
        old_ended_elsewhere(&mut h, false);
        open_stops_read(
            &mut h,
            &[
                stop_row("new", 6, PLACED),
                stop_row("other", 6, PLACED - 60),
            ],
        );
        let withdraw = then_withdraw(&mut h);
        match answer {
            Some(answer) => h.response(&withdraw, 200, answer),
            None => h.event(Event::HttpFailed {
                request: withdraw.id,
                error: "lost",
            }),
        }
        let error = failure(&h);
        assert!(
            error.message.contains("two new ones may still be open"),
            "{}",
            error.message
        );
        assert_eq!(error.outcome, Some(Outcome::Unknown));
        assert_eq!(error.partial.as_ref().unwrap().order_ids, ["new"]);
        assert!(writes(&h).is_empty(), "{:?}", writes(&h));
    }
}

/// Orders that are no part of this leave the edit as it is: done.
#[test]
fn a_new_stop_stays_beside_orders_that_no_edit_just_placed() {
    let fresh = stop_row("other", 6, PLACED - 60);
    for other in [
        // the old one, still listed for a moment
        stop_row("old", 6, PLACED - 60),
        // a farther stop the trader has had for longer
        whole_stop_row("other", PLACED - 10_001),
        // one that could open a position
        fresh.replace(r#""reduceOnly":true"#, r#""reduceOnly":false"#),
        // a take profit, and a stop loss of the other side
        fresh.replace(r#""up""#, r#""down""#),
        fresh.replace(r#""up""#, r#""down""#).replace("buy", "sell"),
    ] {
        let mut h = Harness::new();
        old_ended_elsewhere(&mut h, false);
        for look in 0..4 {
            open_stops_read(&mut h, &[stop_row("new", 6, PLACED), other.clone()]);
            assert!(writes(&h).is_empty(), "{other}: {:?}", writes(&h));
            if look < 3 {
                h.advance(100.0);
            }
        }
        assert_eq!(h.done(1), Ok(r#"["new"]"#.into()), "{other}");
        assert!(h.failures.is_empty(), "{:?}", h.failures);
    }
}

/// Losing the only stop is worse than having two: unless the other one surely covers the whole
/// position and came first, both stay and the trader is told.
#[test]
fn both_new_stops_stay_when_the_other_one_may_not_be_enough() {
    // (lots of the edit's own stop, 0 for a whole-position one; the other edit's stop; lots open;
    // whether the positions are known)
    for (own, other, lots, known) in [
        // stops for a part: the other one may be a second part the trader wants as well
        (3, stop_row("other", 3, PLACED - 60), 6.0, true),
        (3, stop_row("other", 5, PLACED - 60), 6.0, true),
        (6, stop_row("other", 5, PLACED - 60), 6.0, true),
        (6, stop_row("other", 6, PLACED - 60), 7.0, true),
        (6, stop_row("other", 6, PLACED - 60), 6.0, false),
        // only ours would grow with the position
        (0, stop_row("other", 6, PLACED - 60), 6.0, true),
        // the other edit takes its own back if it has to: ours came first
        (6, whole_stop_row("other", PLACED + 60), 6.0, true),
        (6, stop_row("other", 6, PLACED), 6.0, true),
    ] {
        let mut h = Harness::new();
        old_ended_elsewhere(&mut h, own == 0);
        lots_open(&mut h, lots, known);
        let own = match own {
            0 => whole_stop_row("new", PLACED),
            own => stop_row("new", own, PLACED),
        };
        for look in 0..11 {
            assert!(h.failures.is_empty(), "{look}: {:?}", h.failures);
            open_stops_read(&mut h, &[own.clone(), other.clone()]);
            assert!(writes(&h).is_empty(), "{other}: {:?}", writes(&h));
            if look < 10 {
                h.advance(100.0);
            }
        }
        let error = failure(&h);
        assert!(
            error.message.contains("two new ones may still be open"),
            "{}",
            error.message
        );
        assert_eq!(error.outcome, Some(Outcome::Unknown));
        assert_eq!(error.partial.as_ref().unwrap().order_ids, ["new"]);
    }
}

/// A stop for a part goes when the other edit's covers the whole position, and stays when alone.
#[test]
fn a_new_stop_for_a_part_goes_only_beside_one_for_the_whole_position() {
    for other in [
        Some(stop_row("other", 6, PLACED - 60)),
        Some(whole_stop_row("other", PLACED - 60)),
        None,
    ] {
        let mut h = Harness::new();
        old_ended_elsewhere(&mut h, false);
        let own = stop_row("new", 3, PLACED);
        if let Some(other) = other {
            open_stops_read(&mut h, &[own, other]);
            then_withdraw(&mut h);
            continue;
        }
        for look in 0..4 {
            open_stops_read(&mut h, std::slice::from_ref(&own));
            if look < 3 {
                h.advance(100.0);
            }
        }
        assert_eq!(h.done(1), Ok(r#"["new"]"#.into()));
        assert!(h.failures.is_empty(), "{:?}", h.failures);
        assert!(writes(&h).is_empty(), "{:?}", writes(&h));
    }
}

/// Somebody cancelled the old stop while two edits moved it: the later one goes, ours stays.
#[test]
fn the_earlier_of_two_new_stops_stays_when_the_later_one_is_taken_back() {
    let mut h = Harness::new();
    old_ended_elsewhere(&mut h, true);
    let own = whole_stop_row("new", PLACED);
    open_stops_read(&mut h, &[own.clone(), whole_stop_row("other", PLACED + 60)]);
    for _ in 0..3 {
        h.advance(100.0);
        open_stops_read(&mut h, std::slice::from_ref(&own));
    }
    assert_eq!(h.done(1), Ok(r#"["new"]"#.into()));
    assert!(h.failures.is_empty(), "{:?}", h.failures);
    assert!(writes(&h).is_empty(), "{:?}", writes(&h));
}

#[test]
fn open_stops_that_cannot_be_read_leave_the_new_stop_and_say_so() {
    for listed in [false, true] {
        let mut h = Harness::new();
        old_ended_elsewhere(&mut h, false);
        for look in 0..11 {
            assert!(h.failures.is_empty(), "{look}: {:?}", h.failures);
            if listed {
                // readable, but without our own stop: too old to judge by
                open_stops_read(&mut h, &[stop_row("other", 6, PLACED - 60)]);
            } else {
                let read = h.take("/api/v1/stopOrders?status=active");
                h.response(&read, 500, "");
            }
            if look < 10 {
                h.advance(100.0);
            }
        }
        let error = failure(&h);
        assert!(
            error.message.contains("two new ones may still be open"),
            "{}",
            error.message
        );
        assert_eq!(error.outcome, Some(Outcome::Unknown));
        assert!(writes(&h).is_empty(), "{:?}", writes(&h));
    }
}

/// KuCoin refuses the cancel and then denies the old stop on every read.
#[test]
fn a_refused_cancel_of_a_denied_stop_still_looks_for_another_one() {
    for other in [false, true] {
        let mut h = Harness::new();
        closing_resting(&mut h);
        amend_stop(&mut h, "old", 120.0);
        let cancel = then_cancel(&mut h);
        h.response(&cancel, 200, NOT_CANCELLABLE);
        h.pace();
        for _ in 0..30 {
            old_is_denied(&mut h, 200);
            h.advance(100.0);
        }
        old_is_denied(&mut h, 200);
        h.pace();
        lots_open(&mut h, 6.0, true);
        if other {
            open_stops_read(
                &mut h,
                &[
                    stop_row("new", 6, PLACED),
                    stop_row("other", 6, PLACED - 60),
                ],
            );
            then_withdraw(&mut h);
            continue;
        }
        for look in 0..4 {
            open_stops_read(&mut h, &[stop_row("new", 6, PLACED)]);
            if look < 3 {
                h.advance(100.0);
            }
        }
        let error = failure(&h);
        assert!(
            error.message.contains("is in place") && error.message.contains("may still be open"),
            "{}",
            error.message
        );
        assert_eq!(error.outcome, Some(Outcome::Unknown));
        assert!(writes(&h).is_empty(), "{:?}", writes(&h));
    }
}

#[test]
fn an_old_stop_that_fired_before_its_cancel_is_told_with_the_new_one() {
    for (whole, accepted, row) in [
        (
            false,
            false,
            r#"{"id":"old","isActive":false,"cancelExist":false,"size":6,"filledSize":6}"#,
        ),
        // part of it filled before the cancel took the rest
        (
            false,
            true,
            r#"{"id":"old","isActive":false,"cancelExist":true,"size":6,"filledSize":2}"#,
        ),
        // a fired whole-position stop has no size
        (
            true,
            false,
            r#"{"id":"old","isActive":false,"cancelExist":false,"size":0,"filledSize":4}"#,
        ),
    ] {
        let mut h = Harness::new();
        closing_resting(&mut h);
        h.engine
            .store_mut()
            .update_order("old", |o| o.close = Some(whole));
        amend_stop(&mut h, "old", 120.0);
        let cancel = then_cancel(&mut h);
        let answer = if accepted {
            r#"{"code":"200000","data":{"cancelledOrderIds":["old"]}}"#
        } else {
            NOT_CANCELLABLE
        };
        h.response(&cancel, 200, answer);
        h.pace();
        old_reads(&mut h, row);
        h.pace();
        let error = failure(&h);
        assert!(
            error.message.contains("fired before it could be cancelled")
                && error.message.contains("may still be open"),
            "{}",
            error.message
        );
        assert_eq!(error.message.contains("The new one for 0.006 BTC"), !whole);
        assert_ne!(error.outcome, Some(Outcome::NotSent));
        assert_eq!(error.protection, None);
        assert_eq!(error.partial.as_ref().unwrap().order_ids, ["new"]);
        assert!(writes(&h).is_empty(), "{:?}", writes(&h));
    }
}

#[test]
fn a_cancel_that_never_left_still_names_the_new_stop() {
    let mut h = Harness::new();
    let provider = h.engine.signer().unwrap();
    h.engine
        .set_signer(Some(std::sync::Arc::new(RefuseCancels(provider))))
        .unwrap();
    closing_resting(&mut h);
    amend_stop(&mut h, "old", 120.0);
    let request = new_first(&mut h);
    h.response(
        &request,
        200,
        r#"{"code":"200000","data":{"orderId":"new"}}"#,
    );
    h.pace();
    let error = failure(&h);
    assert!(
        error.message.contains("is in place") && error.message.contains("may still be open"),
        "{}",
        error.message
    );
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert_eq!(error.partial.as_ref().unwrap().order_ids, ["new"]);
    assert!(writes(&h).is_empty(), "{:?}", writes(&h));
}

#[test]
fn an_unreadable_old_stop_names_the_new_one() {
    let mut h = Harness::new();
    closing_resting(&mut h);
    amend_stop(&mut h, "old", 120.0);
    let cancel = then_cancel(&mut h);
    h.response(&cancel, 200, NOT_CANCELLABLE);
    h.pace();
    for _ in 0..3 {
        old_reads(&mut h, "null");
        if h.failures.is_empty() {
            h.advance(100.0);
        }
    }
    let error = failure(&h);
    assert!(
        error.message.contains("is in place")
            && error.message.contains("up to the sum of their sizes"),
        "{}",
        error.message
    );
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert_eq!(error.partial.as_ref().unwrap().order_ids, ["new"]);
}

#[test]
fn an_unconfirmed_cancel_names_the_new_stop_and_says_the_old_one_may_rest() {
    for lost in [false, true] {
        let mut h = Harness::new();
        closing_resting(&mut h);
        amend_stop(&mut h, "old", 120.0);
        let cancel = then_cancel(&mut h);
        if lost {
            h.event(Event::HttpFailed {
                request: cancel.id,
                error: "lost",
            });
        } else {
            h.response(&cancel, 200, NOT_CANCELLABLE);
            h.pace();
            for _ in 0..40 {
                if !h.has("/api/v1/orders/old") {
                    break;
                }
                old_reads(&mut h, OLD_RESTS);
                // the last look ends the edit, so no timer follows it
                if !h.failures.is_empty() {
                    break;
                }
                h.advance(100.0);
            }
        }
        h.pace();
        let error = failure(&h);
        assert!(
            error.message.contains("is in place") && error.message.contains("may still be open"),
            "{}",
            error.message
        );
        assert_eq!(error.outcome, Some(Outcome::Unknown));
        assert_eq!(error.protection, None);
        assert_eq!(error.partial.as_ref().unwrap().order_ids, ["new"]);
        assert!(writes(&h).is_empty(), "{:?}", writes(&h));
    }
}

/// KuCoin's answer for an order it has just cancelled, seen live for up to 0.7 s.
const NOT_LISTED_YET: &str = r#"{"msg":"error.getOrder.orderNotExist","code":"100001"}"#;
fn old_is_denied(h: &mut Harness, status: u16) {
    let read = h.take("/api/v1/orders/old");
    assert_eq!(read.method, Method::Get);
    h.response(&read, status, NOT_LISTED_YET);
}

#[test]
fn a_cancelled_stop_kucoin_denies_for_a_moment_is_read_again_until_it_shows() {
    for status in [200, 400] {
        // one that can only close: the new stop rests already
        let mut h = Harness::new();
        closing_resting(&mut h);
        amend_stop(&mut h, "old", 120.0);
        let cancel = then_cancel(&mut h);
        h.response(
            &cancel,
            200,
            r#"{"code":"200000","data":{"cancelledOrderIds":["old"]}}"#,
        );
        h.pace();
        for _ in 0..8 {
            old_is_denied(&mut h, status);
            h.advance(100.0);
        }
        old_reads(&mut h, OLD_CANCELLED);
        assert_eq!(h.done(1), Ok(r#"["new"]"#.into()));
        assert!(h.failures.is_empty(), "{:?}", h.failures);

        // one that is cancelled first: its replacement still goes out
        let mut h = Harness::new();
        resting_stop(&mut h);
        amend_stop(&mut h, "old", 120.0);
        h.metadata(false, "CROSS");
        h.reply(
            "/api/v1/orders/old",
            r#"{"code":"200000","data":{"cancelledOrderIds":["old"]}}"#,
        );
        h.pace();
        for _ in 0..8 {
            old_is_denied(&mut h, status);
            assert!(writes(&h).is_empty(), "nothing before the cancel shows");
            h.advance(100.0);
        }
        h.confirm_cancel("old", 6.0, 0.0);
        let replacement = h.take("/api/v1/orders");
        assert_eq!(replacement.method, Method::Post);
        assert_eq!(json_body(&replacement)["stopPrice"], "120");
        assert!(h.failures.is_empty(), "{:?}", h.failures);
    }
}

/// Seen live: KuCoin cancelled the old whole-position stop and then denied it on every read.
#[test]
fn a_moved_whole_stop_is_done_when_kucoin_cancels_the_old_one_and_denies_it_afterwards() {
    const NAMED: &str = r#"{"code":"200000","data":{"cancelledOrderIds":["old"]}}"#;
    const UNNAMED: &str = r#"{"code":"200000","data":{"cancelledOrderIds":[]}}"#;
    // (cancel answer, whether one read still shows the old order, whether the edit has worked)
    for (answer, shown, worked) in [
        (NAMED, false, true),
        (NAMED, true, false),
        (UNNAMED, false, false),
    ] {
        let mut h = Harness::new();
        closing_resting(&mut h);
        h.engine
            .store_mut()
            .update_order("old", |o| o.close = Some(true));
        amend_stop(&mut h, "old", 120.0);
        // the new one is accepted before the old one is touched, so a stop always rests
        let cancel = then_cancel(&mut h);
        h.response(&cancel, 200, answer);
        h.pace();
        if shown {
            old_reads(&mut h, OLD_RESTS);
            h.advance(100.0);
        }
        for _ in usize::from(shown)..30 {
            old_is_denied(&mut h, 200);
            assert!(h.failures.is_empty(), "{:?}", h.failures);
            h.advance(100.0);
        }
        old_is_denied(&mut h, 200);
        if worked {
            assert_eq!(h.done(1), Ok(r#"["new"]"#.into()));
            assert!(h.failures.is_empty(), "{:?}", h.failures);
            assert!(h.engine.store().order("old").is_none());
        } else {
            let error = failure(&h);
            assert_eq!(error.outcome, Some(Outcome::Unknown));
            assert!(
                error.message.contains("is in place")
                    && error.message.contains("may still be open"),
                "{}",
                error.message
            );
            assert_eq!(error.partial.as_ref().unwrap().order_ids, ["new"]);
        }
        assert!(writes(&h).is_empty(), "{:?}", writes(&h));
        assert!(!h.has("/api/v1/orders/old"), "no further reads");
    }
}

#[test]
fn a_stop_kucoin_keeps_denying_ends_unknown_after_thirty_more_reads() {
    let mut h = Harness::new();
    resting_stop(&mut h);
    amend_stop(&mut h, "old", 120.0);
    h.metadata(false, "CROSS");
    h.reply(
        "/api/v1/orders/old",
        r#"{"code":"200000","data":{"cancelledOrderIds":["old"]}}"#,
    );
    h.pace();
    for _ in 0..30 {
        old_is_denied(&mut h, 200);
        assert!(h.failures.is_empty(), "{:?}", h.failures);
        h.advance(100.0);
    }
    old_is_denied(&mut h, 200);
    let error = failure(&h);
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert!(
        error.message.contains("no replacement was sent"),
        "{}",
        error.message
    );
    assert!(writes(&h).is_empty(), "{:?}", writes(&h));
    assert!(!h.has("/api/v1/orders/old"), "no further reads");
}

#[test]
fn a_new_stop_is_checked_again_at_its_release() {
    for case in ["live", "equal", "stale", "filled", "flat", "new_sibling"] {
        let mut h = Harness::new();
        resting_stop_limit(&mut h, OrderType::StopLoss, false);
        h.engine
            .store_mut()
            .update_order("old", |o| o.reduce_only = true);
        let seen = h.now;
        amend_stop(&mut h, "old", 120.0);
        h.metadata_replies(false, "CROSS");
        let preparation = hold_protective_create(&mut h, 120.0);
        match case {
            "live" => h.now = seen + 5_000.0,
            "equal" => h
                .engine
                .store_mut()
                .update_ticker("BTCUSDT", |t| t.mark = 120.0),
            "stale" => h.now = seen + 5_000.25,
            "filled" => {
                h.engine
                    .store_mut()
                    .update_order("old", |o| o.filled = 0.001);
            }
            "flat" => h.engine.store_mut().set_positions(vec![]),
            _ => h.set_order("old__take_profit", OrderType::TakeProfit, 6.0),
        }
        release_held(&mut h, preparation);
        if case == "live" {
            assert_eq!(h.take("/api/v1/orders").method, Method::Post);
            assert!(h.failures.is_empty());
        } else {
            assert!(writes(&h).is_empty(), "{case}: {:?}", writes(&h));
            assert_eq!(h.failures.len(), 1, "{case}");
            assert_eq!(failure(&h).outcome, Some(Outcome::NotSent), "{case}");
            assert_eq!(failure(&h).protection, None, "{case}");
            assert!(h.engine.store().order("old").is_some(), "{case}");
        }
    }
}

/// TEAL-1370: a close goes out reduce-only, and in hedge mode on the leg it closes.
#[test]
fn a_close_order_reduces_the_held_side_in_both_position_modes() {
    for hedged in [false, true] {
        for (side, held) in [(OrderSide::Sell, "LONG"), (OrderSide::Buy, "SHORT")] {
            let mut h = Harness::new();
            let mut opts = order();
            opts.side = side;
            opts.close = Some(true);
            place(&mut h, vec![opts]);
            h.metadata(hedged, "CROSS");
            let request = h.take("/api/v1/orders");
            let body: serde_json::Value =
                serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
            assert_eq!(body["reduceOnly"], true, "{body}");
            assert_eq!(
                body["positionSide"],
                if hedged {
                    held.into()
                } else {
                    serde_json::Value::Null
                },
                "{body}"
            );
        }
    }
}
