// Rule 5 (Sam, 2026-11-20): display wording only; outcome and no-retry checks stay.
//! Offline regression oracles for legacy Advanced Trade codecs and trading.
//! Production INTX startup is covered by private_drb; this unit fixture alone
//! explicitly selects the old protocol so Spot/CFM shared-code coverage remains.
use crate::hosted_parity;
use crate::{Coinbase, Options};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use safe_cex_engine::model::*;
use safe_cex_engine::signing::{
    Algorithm, Capability, KeyRef, Provider, SignError, SignFuture, SignRequest, SignResult, Signer,
};
use safe_cex_engine::{Action, Command, Engine, Event, HttpRequest, Response, SocketId, TimerId};
use serde::Deserialize;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

struct DeferredSigner {
    local: Provider,
    deferred: Arc<AtomicBool>,
}
impl Signer for DeferredSigner {
    fn immediate(&self) -> bool {
        !self.deferred.load(Ordering::Relaxed)
    }
    fn sign_ready(&self, request: &SignRequest) -> Option<Result<SignResult, SignError>> {
        (!self.deferred.load(Ordering::Relaxed)).then(|| self.local.sign_ready(request).unwrap())
    }
    fn sign(&self, _: SignRequest) -> SignFuture {
        Box::pin(std::future::pending())
    }
    fn can_sign(&self, key: &KeyRef, algorithm: Algorithm) -> Capability {
        self.local.can_sign(key, algorithm)
    }
}

#[path = "unknown_fields.rs"]
mod unknown_fields;

#[test]
fn unknown_telemetry_preserves_native_prefix_ids_in_results_and_filters_opaque_ids() {
    for accepted_id in ["9007199254740993", "e338d359-05b3-43ca-869d-c4a219f7e045"] {
        let mut s = Session::new("DEFAULT", true).ready();
        s.command(Command::PlaceOrders {
            command: 502,
            orders: vec![opts("BTC-USD", OrderType::Limit, OrderSide::Buy, 1.0); 3],
        });
        let first = s.write();
        s.reply(
            first,
            200,
            &format!(r#"{{"success":true,"order_id":"{accepted_id}"}}"#),
        );
        let second = s.write();
        let attempt_id = second.id;
        s.reply(second, 200, r#"{"error":"RESOURCE_EXHAUSTED"}"#);
        assert!(s.done(502).is_err());
        assert_eq!(
            s.failures[&502].partial.as_ref().unwrap().order_ids,
            [accepted_id]
        );
        let events: Vec<_> = s
            .events
            .iter()
            .filter(|e| e.code == "order.outcome_unknown")
            .collect();
        assert_eq!(events.len(), 1);
        unknown_fields::assert_field_rules(events[0]);
        assert!(
            events[0]
                .fields
                .contains(&("request", attempt_id.0.to_string().into()))
        );
        assert!(events[0].fields.contains(&("unknownIndices", "1".into())));
        let expected = if accepted_id.bytes().all(|b| b.is_ascii_digit()) {
            accepted_id
        } else {
            ""
        };
        assert!(
            events[0]
                .fields
                .contains(&("placedOrderIds", expected.into()))
        );
        assert_eq!(
            s.requests
                .iter()
                .filter(|r| r.method == safe_cex_engine::Method::Post)
                .count(),
            2
        );
    }
}

#[test]
fn definite_native_refusal_emits_no_unknown_telemetry() {
    let (mut s, attempt) = advanced_write(AdvancedWrite::Create);
    s.reply(attempt, 200, r#"{"success":false,"error_response":{"error":"INSUFFICIENT_FUND","message":"fixture refusal"}}"#);
    assert!(s.done(501).is_err());
    assert_eq!(
        s.failures[&501].outcome,
        Some(safe_cex_engine::Outcome::Rejected)
    );
    assert!(s.events.iter().all(|e| e.code != "order.outcome_unknown"));
}

#[test]
fn unknown_telemetry_covers_each_native_write_once_and_omits_transport_status() {
    for operation in ADVANCED_WRITES {
        for status in [Some(200), Some(408), Some(429), Some(503), None] {
            let (mut s, attempt) = advanced_write(operation);
            if let Some(status) = status {
                s.reply(attempt.clone(), status, r#"{"error":"RESOURCE_EXHAUSTED","message":"https://fixture.invalid/orders?api_key=fixture&signature=body"}"#);
            } else {
                s.e.handle(
                    s.now,
                    Event::HttpFailed {
                        request: attempt.id,
                        error: "https://fixture.invalid/orders?api_key=fixture&signature=body",
                    },
                );
            }
            assert!(s.done(501).is_err());
            assert_eq!(
                s.failures[&501].outcome,
                Some(safe_cex_engine::Outcome::Unknown)
            );
            let events: Vec<_> = s
                .events
                .iter()
                .filter(|e| e.code == "order.outcome_unknown")
                .collect();
            assert_eq!(events.len(), 1, "{operation:?} {status:?}");
            unknown_fields::assert_field_rules(events[0]);
            assert!(
                events[0]
                    .fields
                    .contains(&("request", attempt.id.0.to_string().into()))
            );
            assert_eq!(
                events[0]
                    .fields
                    .iter()
                    .find(|(k, _)| *k == "status")
                    .map(|(_, v)| v),
                status
                    .map(|s| safe_cex_engine::Value::Num(f64::from(s)))
                    .as_ref()
            );
            s.reply(attempt, 200, r#"{"success":true,"order_id":"123"}"#);
            s.collect();
            assert_eq!(
                s.events
                    .iter()
                    .filter(|e| e.code == "order.outcome_unknown")
                    .count(),
                1
            );
            assert_eq!(
                s.requests
                    .iter()
                    .filter(|r| r.method == safe_cex_engine::Method::Post)
                    .count(),
                1
            );
        }
    }
}

const SPOT: &str = r#"{"products":[{"product_id":"BTC-USD","product_type":"SPOT","base_currency_id":"BTC","quote_currency_id":"USD","status":"TRADING","base_increment":"0.001","price_increment":"0.01","base_min_size":"0.001","base_max_size":"100","price":"100","volume_24h":"2","price_percentage_change_24h":"1"}]}"#;
const INTX: &str = r#"{"products":[{"product_id":"BTC-PERP-INTX","product_type":"FUTURE","base_currency_id":"BTC","quote_currency_id":"USDC","status":"TRADING","base_increment":"0.001","price_increment":"0.01","base_min_size":"0.001","base_max_size":"100","price":"100","volume_24h":"2","price_percentage_change_24h":"1","future_product_details":{"contract_expiry_type":"PERPETUAL","contract_root_unit":"BTC","contract_size":"1"}}]}"#;
const CFM: &str = r#"{"products":[{"product_id":"BTC-CDE","product_type":"FUTURE","base_currency_id":"BTC","quote_currency_id":"USD","status":"TRADING","base_increment":"1","price_increment":"0.01","base_min_size":"1","base_max_size":"100","price":"100","volume_24h":"2","price_percentage_change_24h":"1","future_product_details":{"contract_expiry_type":"EXPIRING","contract_root_unit":"BTC","contract_size":"0.01"}}]}"#;
const CFM_BALANCE: &str = r#"{"balance_summary":{"total_usd_balance":{"value":"10"},"available_margin":{"value":"8"},"unrealized_pnl":{"value":"1.5"}}}"#;
const BREAKDOWN: &str = r#"{"breakdown":{"spot_positions":[{"account_type":"ACCOUNT_TYPE_WALLET","asset":"BTC","total_balance_crypto":1.5,"available_to_trade_crypto":1,"total_balance_fiat":150}]}}"#;
const INTX_BALANCE: &str =
    r#"{"summary":{"total_balance":{"value":"1000"},"buying_power":{"value":"800"}}}"#;
const INTX_POSITIONS: &str = r#"{"positions":[{"symbol":"BTC-PERP-INTX","position_side":"POSITION_SIDE_LONG","net_size":"2","entry_vwap":{"value":"100"},"mark_price":{"value":"110"},"liquidation_price":{"value":"50"},"leverage":"10"}]}"#;
const CFM_POSITIONS: &str = r#"{"positions":[{"product_id":"BTC-CDE","side":"SHORT","number_of_contracts":"2","avg_entry_price":"100","current_price":"90","unrealized_pnl":"0.2"}]}"#;

struct Session {
    details: std::collections::HashMap<String, String>,
    results: Vec<(u32, Result<String, String>)>,
    /// Commands completed with `outcome: Unknown`.
    unknown: Vec<u32>,
    outcomes: Vec<(u32, Option<safe_cex_engine::Outcome>)>,
    failures: std::collections::HashMap<u32, safe_cex_engine::VenueError>,
    e: Engine<Coinbase>,
    timers: Vec<(f64, TimerId)>,
    now: f64,
    private: Option<SocketId>,
    urls: Vec<String>,
    kind: &'static str,
    open_orders: String,
    requests: Vec<HttpRequest>,
    read_portfolio: &'static str,
    failing_positions: bool,
    reject_read_key: bool,
    read_portfolios_status: Option<u16>,
    key_permission_failures: u32,
    deactivated: bool,
    warnings: Vec<String>,
    signing: Vec<safe_cex_engine::RequestId>,
    events: Vec<safe_cex_engine::LogEvent>,
}
impl Session {
    fn new(kind: &'static str, spot: bool) -> Self {
        Self::with_options(
            kind,
            Options {
                key: "organizations/test/apiKeys/test".into(),
                secret: STANDARD.encode([7; 32]),
                spot_only: spot,
                ..Default::default()
            },
        )
    }
    fn with_options(kind: &'static str, options: Options) -> Self {
        Self::with_engine(kind, hosted_parity::engine(options, true))
    }
    fn with_engine(kind: &'static str, mut e: Engine<Coinbase>) -> Self {
        e.start(1000.0);
        Self {
            details: std::collections::HashMap::new(),
            e,
            timers: vec![],
            now: 1000.0,
            private: None,
            urls: vec![],
            results: vec![],
            unknown: vec![],
            outcomes: vec![],
            failures: std::collections::HashMap::new(),
            kind,
            open_orders: String::new(),
            requests: vec![],
            read_portfolio: "portfolio-one",
            failing_positions: false,
            reject_read_key: false,
            read_portfolios_status: None,
            key_permission_failures: 0,
            deactivated: false,
            warnings: vec![],
            signing: vec![],
            events: vec![],
        }
    }
    fn reply(&mut self, r: HttpRequest, status: u16, body: &str) {
        self.e.handle(
            self.now,
            Event::HttpResponse {
                request: r.id,
                response: Response {
                    status,
                    headers: "",
                    body,
                },
            },
        )
    }
    fn collect(&mut self) -> Vec<HttpRequest> {
        let mut requests = vec![];
        let now = safe_cex_engine::test_support::dispatch_now(&self.e);
        for a in safe_cex_engine::test_support::prepared_actions(&mut self.e, now) {
            match a {
                Action::Notice(safe_cex_engine::Notice::CommandDone { command, result }) => {
                    self.results.push((command, Ok(result)))
                }
                Action::Notice(safe_cex_engine::Notice::CommandFailed { command, error }) => {
                    self.failures.insert(command, error.clone());
                    if error.outcome == Some(safe_cex_engine::Outcome::Unknown) {
                        self.unknown.push(command);
                    }
                    self.outcomes.push((command, error.outcome));
                    self.results.push((command, Err(error.message)))
                }
                Action::Notice(safe_cex_engine::Notice::Deactivate) => self.deactivated = true,
                Action::Notice(safe_cex_engine::Notice::Event(event)) => {
                    if event.level == safe_cex_engine::Level::Warn {
                        self.warnings.push(event.message.clone());
                    }
                    self.events.push(event);
                }
                Action::Http(r) => {
                    self.urls.push(r.url.clone());
                    self.requests.push(r.clone());
                    requests.push(r)
                }
                Action::Sign { attempt, .. } => self.signing.push(attempt),
                Action::SetTimer { timer, at_ms } => self.timers.push((at_ms, timer)),
                Action::ClearTimer { timer } => self.timers.retain(|(_, t)| *t != timer),
                Action::WsConnect { socket, url, .. } if url.contains("ws-user") => {
                    self.private = Some(socket)
                }
                _ => {}
            }
        }
        requests
    }
    fn fire(&mut self) {
        self.timers.sort_by(|a, b| a.0.total_cmp(&b.0));
        let (at, t) = self.timers.remove(0);
        self.now = self.now.max(at);
        self.e.handle(self.now, Event::TimerFired { timer: t });
    }
    fn answer(&mut self, r: HttpRequest) {
        let url = &r.url;
        if self.failing_positions && url.contains("/positions") {
            return self.reply(r, 503, "unavailable");
        }
        if url.ends_with("/key_permissions") && self.key_permission_failures > 0 {
            self.key_permission_failures -= 1;
            return self.reply(r, 503, "unavailable");
        }
        if self.reject_read_key
            && !url.ends_with("/key_permissions")
            && r.headers
                .iter()
                .any(|(n, _)| n.eq_ignore_ascii_case("authorization"))
            && jwt_subject(&r).ends_with("/read")
        {
            return self.reply(r, 401, r#"{"error":"UNAUTHENTICATED"}"#);
        }
        if let Some(status) = self.read_portfolios_status
            && url.ends_with("/portfolios")
            && jwt_subject(&r).ends_with("/read")
        {
            return self.reply(r, status, r#"{"error":"PERMISSION_DENIED"}"#);
        }
        let body = if url.ends_with("/key_permissions") {
            let portfolio = if jwt_subject(&r).ends_with("/read") {
                self.read_portfolio
            } else {
                "portfolio-one"
            };
            format!(r#"{{"can_view":true,"can_trade":true,"portfolio_uuid":"{portfolio}"}}"#)
        } else if url.ends_with("/portfolios") {
            format!(
                r#"{{"portfolios":[{{"uuid":"portfolio-one","type":"{}"}}]}}"#,
                self.kind
            )
        } else if url.contains("/cfm/balance_summary") {
            CFM_BALANCE.into()
        } else if url.contains("/portfolios/portfolio-one") {
            BREAKDOWN.into()
        } else if url.contains("/intx/portfolio/") {
            INTX_BALANCE.into()
        } else if url.contains("/intx/positions/") {
            INTX_POSITIONS.into()
        } else if url.contains("/cfm/positions") {
            CFM_POSITIONS.into()
        } else if let Some(id) = url
            .split("/orders/historical/")
            .nth(1)
            .filter(|id| !id.starts_with("batch"))
        {
            self.details.get(id).cloned().unwrap_or_else(|| format!(
                r#"{{"order":{{"order_id":"{id}","product_id":"BTC-USD","order_configuration":{{"limit_limit_gtc":{{"base_size":"1","limit_price":"100"}}}}}}}}"#
            ))
        } else if url.contains("/orders/historical/batch") {
            let rows = if url.contains("order_status=OPEN") {
                self.open_orders.as_str()
            } else {
                ""
            };
            format!(r#"{{"orders":[{rows}],"has_next":false}}"#)
        } else if url.contains("/products") {
            if url.contains("contract_expiry_type=PERPETUAL") {
                INTX.into()
            } else if url.contains("product_type=FUTURE") {
                CFM.into()
            } else {
                SPOT.into()
            }
        } else if url.contains("international") {
            "[]".into()
        } else {
            panic!("unhandled {}", url)
        };
        self.reply(r, 200, &body)
    }
    fn ready(mut self) -> Self {
        for _ in 0..250 {
            let requests = self.collect();
            if !requests.is_empty() {
                for r in requests {
                    self.answer(r)
                }
                continue;
            }
            let l = self.e.store().loaded();
            if l.markets && l.balance && l.orders && l.positions {
                let socket = self.private.unwrap();
                self.e.handle(self.now, Event::WsOpened { socket });
                return self;
            }
            self.fire()
        }
        panic!("private startup did not finish")
    }
    fn message(&mut self, seq: u64, kind: &str, orders: &str) {
        let text = format!(
            r#"{{"channel":"user","sequence_num":{seq},"events":[{{"type":"{kind}","orders":{orders}}}]}}"#
        );
        self.e.handle(
            self.now + 1.0,
            Event::WsMessage {
                socket: self.private.unwrap(),
                text: &text,
            },
        );
    }
}

#[derive(Clone, Copy, Debug)]
enum AdvancedWrite {
    Create,
    StopCreate,
    Amend,
    Cancel,
    StopCancel,
}
const ADVANCED_WRITES: [AdvancedWrite; 5] = [
    AdvancedWrite::Create,
    AdvancedWrite::StopCreate,
    AdvancedWrite::Amend,
    AdvancedWrite::Cancel,
    AdvancedWrite::StopCancel,
];
fn advanced_write(operation: AdvancedWrite) -> (Session, HttpRequest) {
    let mut s = Session::new("DEFAULT", true).ready();
    let path = match operation {
        AdvancedWrite::Create | AdvancedWrite::StopCreate => {
            let kind = if matches!(operation, AdvancedWrite::StopCreate) {
                OrderType::StopLoss
            } else {
                OrderType::Limit
            };
            s.command(Command::PlaceOrders {
                command: 501,
                orders: vec![opts("BTC-USD", kind, OrderSide::Buy, 1.0)],
            });
            "/api/v3/brokerage/orders"
        }
        AdvancedWrite::Amend | AdvancedWrite::Cancel | AdvancedWrite::StopCancel => {
            s.seed("old", "BTC-USD", "1", "100");
            if matches!(operation, AdvancedWrite::StopCancel) {
                let mut orders = s.e.store().orders().to_vec();
                orders[0].kind = OrderType::StopLoss;
                s.e.store_mut().set_orders(orders);
            }
            if matches!(operation, AdvancedWrite::Amend) {
                s.command(Command::AmendOrder {
                    command: 501,
                    id: "old".into(),
                    price: Some(101.0),
                    amount: None,
                });
                "/api/v3/brokerage/orders/edit"
            } else {
                s.command(Command::CancelOrders {
                    command: 501,
                    ids: vec!["old".into()],
                });
                "/api/v3/brokerage/orders/batch_cancel"
            }
        }
    };
    let request = s.write();
    assert_eq!(request.method, safe_cex_engine::Method::Post);
    assert_eq!(request.url, format!("https://api.coinbase.com{path}"));
    (s, request)
}

fn advanced_unknown(
    operation: AdvancedWrite,
    status: u16,
    body: &str,
    kind: safe_cex_engine::ErrorKind,
) {
    use safe_cex_engine::Outcome;
    let (mut s, request) = advanced_write(operation);
    let before = serde_json::to_value(s.e.store().orders()).unwrap();
    s.reply(request, status, body);
    let message = s.done(501).unwrap_err();
    let failure = &s.failures[&501];
    assert_eq!(
        failure.outcome,
        Some(Outcome::Unknown),
        "{operation:?}, HTTP {status}"
    );
    assert_eq!(failure.kind, Some(kind), "{operation:?}, HTTP {status}");
    if let Some(code) = [
        "RESOURCE_EXHAUSTED",
        "rate_limit_exceeded",
        "resource_exhausted",
    ]
    .into_iter()
    .find(|code| body.contains(code))
    {
        assert_eq!(failure.venue_code.as_deref(), Some(code));
    }
    assert!(
        message.to_ascii_lowercase().contains("confirm"),
        "{message}"
    );
    assert!(
        message
            .replace("Check your open orders", "Check Open Orders")
            .contains("Check Open Orders"),
        "{message}"
    );
    let events: Vec<_> = s
        .events
        .iter()
        .filter(|e| e.code == "order.outcome_unknown")
        .collect();
    assert_eq!(events.len(), 1, "{operation:?}, HTTP {status}");
    unknown_fields::assert_field_rules(events[0]);
    assert_eq!(serde_json::to_value(s.e.store().orders()).unwrap(), before);
    let until = s.now + 35_000.;
    for _ in 0..1_000 {
        for request in s.collect() {
            assert_eq!(request.method, safe_cex_engine::Method::Get);
            s.answer(request);
        }
        if s.now >= until {
            break;
        }
        s.fire();
    }
    assert!(
        s.now >= until,
        "{operation:?}, HTTP {status}: timers must progress"
    );
    assert_eq!(
        s.requests
            .iter()
            .filter(|r| r.method == safe_cex_engine::Method::Post)
            .count(),
        1,
        "{operation:?}: no write retry, re-sign, replacement or fallback"
    );
}

#[test]
fn advanced_released_http_failures_stay_unknown_for_ordinary_and_protective_writes() {
    use safe_cex_engine::ErrorKind;
    for operation in ADVANCED_WRITES {
        for (status, kind) in [
            (429, ErrorKind::RateLimited),
            (408, ErrorKind::Timeout),
            (500, ErrorKind::VenueUnavailable),
            (503, ErrorKind::VenueUnavailable),
        ] {
            // Even native refusal words cannot turn these statuses into proof.
            advanced_unknown(
                operation,
                status,
                r#"{"error":"INVALID_ARGUMENT","message":"fixture refusal"}"#,
                kind,
            );
        }
    }
}

#[test]
fn advanced_native_rate_codes_do_not_prove_refusal_at_any_http_status() {
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    // Detach on timeout: joining a stalled worker would hang the test again.
    std::thread::spawn(move || {
        let result = std::panic::catch_unwind(advanced_native_rate_code_matrix);
        let _ = sender.send(result);
    });
    match receiver.recv_timeout(std::time::Duration::from_secs(30)) {
        Ok(Ok(())) => {}
        Ok(Err(panic)) => std::panic::resume_unwind(panic),
        Err(error) => {
            panic!("Coinbase native rate-code matrix did not complete within 30s: {error}")
        }
    }
}

fn advanced_native_rate_code_matrix() {
    use safe_cex_engine::ErrorKind;
    let mut cases = 0;
    for operation in ADVANCED_WRITES {
        for status in [200, 400, 401, 403, 408, 429, 503] {
            for code in [
                "RESOURCE_EXHAUSTED",
                "rate_limit_exceeded",
                "resource_exhausted",
            ] {
                let body = format!(r#"{{"error":"{code}","message":"fixture rate limit"}}"#);
                // HTTP 5xx remains VenueUnavailable regardless of the native code.
                let kind = match status {
                    408 => ErrorKind::Timeout,
                    503 => ErrorKind::VenueUnavailable,
                    _ => ErrorKind::RateLimited,
                };
                advanced_unknown(operation, status, &body, kind);
                cases += 1;
            }
        }
    }
    assert_eq!(cases, 105, "all operations, HTTP statuses and rate codes");
}

#[test]
fn advanced_endpoint_rate_errors_and_generic_error_arrays_stay_unknown() {
    use safe_cex_engine::ErrorKind;
    for operation in ADVANCED_WRITES {
        for code in ["RESOURCE_EXHAUSTED", "rate_limit_exceeded"] {
            let body = match operation {
                AdvancedWrite::Create | AdvancedWrite::StopCreate => {
                    format!(r#"{{"success":false,"error_response":{{"error":"{code}"}}}}"#)
                }
                AdvancedWrite::Amend => {
                    format!(r#"{{"success":false,"errors":[{{"edit_failure_reason":"{code}"}}]}}"#)
                }
                AdvancedWrite::Cancel | AdvancedWrite::StopCancel => format!(
                    r#"{{"results":[{{"order_id":"old","success":false,"failure_reason":"{code}"}}]}}"#
                ),
            };
            advanced_unknown(operation, 200, &body, ErrorKind::RateLimited);
        }
        advanced_unknown(
            operation,
            400,
            r#"{"errors":[{"id":"resource_exhausted","message":"fixture rate limit"}]}"#,
            ErrorKind::RateLimited,
        );
    }
}

#[test]
fn advanced_genuine_http_refusals_remain_rejected() {
    use safe_cex_engine::{ErrorKind, Outcome};
    for operation in ADVANCED_WRITES {
        for (status, kind) in [
            (400, ErrorKind::Rejected),
            (401, ErrorKind::AuthInvalid),
            (403, ErrorKind::AuthPermission),
        ] {
            let (mut s, request) = advanced_write(operation);
            s.reply(
                request,
                status,
                r#"{"error":"INVALID_ARGUMENT","message":"fixture refusal"}"#,
            );
            assert!(s.done(501).unwrap_err().contains("fixture refusal"));
            assert_eq!(s.failures[&501].outcome, Some(Outcome::Rejected));
            assert_eq!(s.failures[&501].kind, Some(kind));
            assert!(s.events.iter().all(|e| e.code != "order.outcome_unknown"));
        }
    }
}

#[test]
fn advanced_native_rate_placement_retains_reconciliation_reservation() {
    for (status, body) in [
        (429, r#"{"error":"RESOURCE_EXHAUSTED"}"#),
        (
            200,
            r#"{"success":false,"error_response":{"error":"rate_limit_exceeded"}}"#,
        ),
    ] {
        let (mut s, request) = advanced_write(AdvancedWrite::Create);
        s.reply(request, status, body);
        assert!(s.done(501).is_err());
        assert!(s.cancel_symbol(502).unwrap_err().contains("unresolved"));
        s.advance(31_000.);
        assert!(s.cancel_symbol(503).is_ok());
    }
}

#[test]
fn advanced_mixed_cancel_keeps_confirmed_sibling_and_unknown_rate_result() {
    use safe_cex_engine::{ErrorKind, Outcome};
    let mut s = Session::new("DEFAULT", true).ready();
    s.seed("old", "BTC-USD", "1", "100");
    let mut other = s.e.store().order("old").unwrap().clone();
    other.id = "other".into();
    s.e.store_mut().upsert_order(other);
    s.command(Command::CancelOrders {
        command: 501,
        ids: vec!["old".into(), "other".into()],
    });
    let request = s.write();
    s.reply(request, 200, r#"{"results":[{"order_id":"old","success":true},{"order_id":"other","success":false,"failure_reason":"RESOURCE_EXHAUSTED"}]}"#);
    assert!(
        s.done(501)
            .unwrap_err()
            .replace("Check your open orders", "Check Open Orders")
            .contains("Check Open Orders")
    );
    assert_eq!(s.failures[&501].outcome, Some(Outcome::Unknown));
    assert_eq!(s.failures[&501].kind, Some(ErrorKind::RateLimited));
    assert_eq!(
        s.e.store().order("old").unwrap().status,
        OrderStatus::Canceling
    );
    assert_eq!(
        s.e.store().order("other").unwrap().status,
        OrderStatus::Open
    );
    s.advance(35_000.);
    assert_eq!(
        s.requests
            .iter()
            .filter(|r| r.method == safe_cex_engine::Method::Post)
            .count(),
        1
    );
}

#[test]
fn advanced_rate_words_in_messages_and_unused_errors_do_not_override_proof() {
    use safe_cex_engine::Outcome;
    let (mut s, request) = advanced_write(AdvancedWrite::Create);
    s.reply(request, 200, r#"{"success":true,"success_response":{"order_id":"accepted"},"error_response":{"error":"RESOURCE_EXHAUSTED"}}"#);
    assert!(s.done(501).is_ok());
    assert!(s.e.store().order("accepted").is_some());

    let (mut s, request) = advanced_write(AdvancedWrite::Create);
    s.reply(request, 200, r#"{"success":false,"error_response":{"error":"INSUFFICIENT_FUND","message":"RESOURCE_EXHAUSTED is only message text"}}"#);
    assert!(s.done(501).is_err());
    assert_eq!(s.failures[&501].outcome, Some(Outcome::Rejected));
}

#[test]
fn advanced_unsupported_settings_and_protective_amend_are_not_sent() {
    use safe_cex_engine::Outcome;
    for command in [
        Command::SetLeverage {
            command: 501,
            symbol: "BTC-USD".into(),
            leverage: 2.,
            side: None,
        },
        Command::SetMarginType {
            command: 501,
            symbol: "BTC-USD".into(),
            isolated: true,
        },
        Command::SetPositionMode {
            command: 501,
            hedged: true,
            symbol: None,
        },
        Command::AmendOrder {
            command: 501,
            id: "old".into(),
            price: Some(101.),
            amount: None,
        },
    ] {
        let mut s = Session::new("DEFAULT", true).ready();
        s.seed("old", "BTC-USD", "1", "100");
        let mut orders = s.e.store().orders().to_vec();
        orders[0].kind = OrderType::StopLoss;
        s.e.store_mut().set_orders(orders);
        let settings = s.e.store().setting("BTC-USD");
        s.command(command);
        assert!(s.done(501).is_err());
        assert_eq!(s.failures[&501].outcome, Some(Outcome::NotSent));
        assert_eq!(s.e.store().setting("BTC-USD"), settings);
        assert!(
            !s.requests
                .iter()
                .any(|r| r.method == safe_cex_engine::Method::Post)
        );
    }
}

fn opts(symbol: &str, kind: OrderType, side: OrderSide, amount: f64) -> PlaceOrderOpts {
    PlaceOrderOpts {
        symbol: symbol.into(),
        kind,
        side,
        amount,
        price: Some(100.0),
        trigger_price: None,
        max_slippage_pct: None,
        stop_loss: None,
        take_profit: None,
        reduce_only: None,
        time_in_force: None,
        trigger_type: None,
        tp_trigger_type: None,
        sl_trigger_type: None,
        client_order_id: None,
        close: None,
        bybit_bbo: None,
        bybit_slippage_tolerance_ticks: None,
        implied_volatility: None,
        stp_mode: None,
        attached_stop_scope: None,
        replaces_order_id: None,
    }
}
impl Session {
    fn command(&mut self, command: Command) {
        self.e.handle(self.now, Event::Command(command));
    }
    fn write(&mut self) -> HttpRequest {
        for _ in 0..100 {
            let mut writes = vec![];
            for r in self.collect() {
                if r.method == safe_cex_engine::Method::Post {
                    writes.push(r);
                } else {
                    self.answer(r);
                }
            }
            if !writes.is_empty() {
                assert_eq!(writes.len(), 1, "writes must serialize");
                return writes.remove(0);
            }
            self.fire();
        }
        panic!("no trading request");
    }
    fn done(&mut self, id: u32) -> Result<String, String> {
        for _ in 0..100 {
            let reads = self.collect();
            for r in reads {
                assert_eq!(r.method, safe_cex_engine::Method::Get);
                self.answer(r);
            }
            if let Some(at) = self.results.iter().position(|(command, _)| *command == id) {
                return self.results.remove(at).1;
            }
            self.fire();
        }
        panic!("no command result");
    }
    fn seed(&mut self, id: &str, product: &str, size: &str, price: &str) {
        self.details.insert(id.into(), format!(r#"{{"order":{{"order_id":"{id}","product_id":"{product}","order_configuration":{{"limit_limit_gtc":{{"base_size":"{size}","limit_price":"{price}"}}}}}}}}"#));
        let orders = format!(
            r#"[{{"order_id":"{id}","client_order_id":"original-client","product_id":"{product}","status":"OPEN","order_side":"BUY","order_type":"Limit","cumulative_quantity":"0","leaves_quantity":"{size}","limit_price":"{price}","stop_price":"0","avg_price":"0"}}]"#
        );
        self.message(0, "snapshot", &orders);
        self.reconcile_order(id);
    }
    fn reconcile_order(&mut self, id: &str) {
        for _ in 0..100 {
            if self.e.store().order(id).is_some() {
                return;
            }
            for r in self.collect() {
                self.answer(r);
            }
            if self.e.store().order(id).is_none() {
                self.fire();
            }
        }
        panic!("seed order did not reconcile");
    }
}

#[derive(Deserialize)]
struct CreateWire {
    client_order_id: String,
    product_id: String,
    side: String,
    order_configuration: ConfigWire,
}
#[derive(Deserialize)]
struct ConfigWire {
    market_market_ioc: Option<SizeWire>,
    limit_limit_gtc: Option<LimitWire>,
    stop_limit_stop_limit_gtc: Option<StopWire>,
}
#[derive(Deserialize)]
struct SizeWire {
    base_size: String,
}
#[derive(Deserialize)]
struct LimitWire {
    base_size: String,
    limit_price: String,
    post_only: bool,
}
#[derive(Deserialize)]
struct StopWire {
    base_size: String,
    limit_price: String,
    stop_price: String,
    stop_direction: String,
}
fn create_wire(request: &HttpRequest) -> CreateWire {
    serde_json::from_str(request.body.as_ref().unwrap()).unwrap()
}

#[test]
fn legacy_ts_above_max_create_is_one_payload_and_surfaces_venue_refusal() {
    // TS reference: packages/safe-cex/src/__tests__/reference/coinbase/coinbase.exchange.ts:1659,1772.
    // KNOWN-ISSUE: TS sends above-max; venue refuses.
    for (amount, maximum, step, expected) in [
        (26., 5., 1., "26"),
        (11., 5., 1., "11"),
        (12., 5., 1., "12"),
        (10., 5., 1., "10"),
        (7., 3., 0.5, "7"),
        (1.0005, 0.3, 0.001, "1"),
    ] {
        let mut s = Session::new("DEFAULT", false).ready();
        s.e.store_mut().update_markets(|market| {
            market.precision.amount = step;
            market.limits.amount.min = step;
            market.limits.amount.max = maximum;
        });
        s.command(Command::PlaceOrders {
            command: 91,
            orders: vec![opts("BTC-USD", OrderType::Limit, OrderSide::Buy, amount)],
        });
        let mut request = None;
        for _ in 0..100 {
            for r in s.collect() {
                if r.method == safe_cex_engine::Method::Post {
                    assert!(request.is_none(), "multiple placement payloads");
                    request = Some(r);
                } else {
                    s.answer(r);
                }
            }
            assert!(
                s.results.iter().all(|(id, _)| *id != 91),
                "pre-HTTP refusal for {amount}/{maximum}/{step}: {:?}",
                s.results
            );
            if request.is_some() {
                break;
            }
            s.fire();
        }
        let request = request.expect("one placement payload");
        assert!(request.url.ends_with("/orders"));
        let config = create_wire(&request).order_configuration;
        assert!(config.market_market_ioc.is_none());
        assert!(config.stop_limit_stop_limit_gtc.is_none());
        let sizes = [config.limit_limit_gtc.unwrap().base_size];
        assert_eq!(sizes, [expected]);
        let sum: f64 = sizes.iter().map(|s| s.parse::<f64>().unwrap()).sum();
        assert_eq!(sum, expected.parse::<f64>().unwrap());
        s.reply(
            request,
            400,
            r#"{"error":"INVALID_ARGUMENT","message":"venue maximum exceeded"}"#,
        );
        assert!(s.done(91).unwrap_err().contains("venue maximum exceeded"));
        assert_eq!(
            s.failures[&91].outcome,
            Some(safe_cex_engine::Outcome::Rejected)
        );
        s.advance(35_000.);
        assert_eq!(
            s.requests
                .iter()
                .filter(|r| r.method == safe_cex_engine::Method::Post)
                .count(),
            1
        );
    }
}

fn above_max_partial_batch(status: u16, body: &str, unknown: bool) {
    use safe_cex_engine::Outcome;
    use safe_cex_engine::write_plan::ElementResult;
    // TS serial stop: exchanges/base.ts:1111-1114; Coinbase native refusal: reference/coinbase/coinbase.exchange.ts:1614-1639.
    // KNOWN-ISSUE: TS sends above-max; venue refuses.
    let mut s = Session::new("DEFAULT", true).ready();
    s.e.store_mut().update_markets(|market| {
        market.precision.amount = 1.;
        market.limits.amount.min = 1.;
        market.limits.amount.max = 5.;
    });
    let orders = [1., 26., 1.]
        .into_iter()
        .enumerate()
        .map(|(index, amount)| {
            let mut order = opts("BTC-USD", OrderType::Limit, OrderSide::Buy, amount);
            order.client_order_id = Some(format!("prefix-row-{index}"));
            order
        })
        .collect();
    s.command(Command::PlaceOrders {
        command: 93,
        orders,
    });
    let first = s.write();
    assert_eq!(
        create_wire(&first)
            .order_configuration
            .limit_limit_gtc
            .unwrap()
            .base_size,
        "1"
    );
    s.reply(
        first,
        200,
        r#"{"success":true,"success_response":{"order_id":"accepted-prefix"}}"#,
    );
    let second = s.write();
    assert_eq!(
        create_wire(&second)
            .order_configuration
            .limit_limit_gtc
            .unwrap()
            .base_size,
        "26"
    );
    assert_eq!(create_wire(&second).client_order_id, "prefix-row-1");
    s.reply(second, status, body);
    let message = s.done(93).unwrap_err();
    assert!(s.e.store().order("accepted-prefix").is_some());
    let failure = &s.failures[&93];
    let partial = failure
        .partial
        .as_ref()
        .expect("acknowledged prefix survives terminal failure");
    assert_eq!(partial.order_ids, ["accepted-prefix"]);
    assert_eq!(partial.total, Some(3));
    assert_eq!(partial.failed_index, Some(1));
    let rows = failure.elements.as_ref().expect("indexed venue outcomes");
    assert_eq!(rows.len(), 3);
    for (index, row) in rows.iter().enumerate() {
        assert_eq!(row.element.index, index);
        assert_eq!(
            row.element.client_order_id,
            Some(format!("prefix-row-{index}"))
        );
    }
    assert_eq!(
        rows[0].result,
        ElementResult::Placed {
            order_ids: vec!["accepted-prefix".into()]
        }
    );
    assert_eq!(rows[2].result, ElementResult::NotSent { error: None });
    let telemetry: Vec<_> = s
        .events
        .iter()
        .filter(|event| event.code == "order.outcome_unknown")
        .collect();
    if unknown {
        assert_eq!(failure.outcome, Some(Outcome::Unknown));
        assert_eq!(
            message,
            "We couldn’t confirm this change. Check your open orders before trying again."
        );
        let ElementResult::Unknown { error } = &rows[1].result else {
            panic!("uncertain row must remain Unknown")
        };
        assert_eq!(error.message, message);
        assert_eq!(error.outcome, Some(Outcome::Unknown));
        assert_eq!(error.venue_code.as_deref(), Some("RESOURCE_EXHAUSTED"));
        assert_eq!(telemetry.len(), 1);
        assert_eq!(telemetry[0].message, message);
        assert_eq!(telemetry[0].level, safe_cex_engine::Level::Warn);
        unknown_fields::assert_field_rules(telemetry[0]);
        assert!(
            telemetry[0]
                .fields
                .contains(&("command", "coinbase.93".into()))
        );
        assert!(
            telemetry[0]
                .fields
                .contains(&("unknownIndices", "1".into()))
        );
        assert!(telemetry[0].fields.contains(&("placedOrderIds", "".into())));
    } else {
        assert_eq!(
            failure.outcome, None,
            "accepted effects preclude whole-command rejection"
        );
        assert!(message.contains("venue maximum exceeded"), "{message}");
        let ElementResult::NotSent { error: Some(error) } = &rows[1].result else {
            panic!("venue refusal must be reported notSent")
        };
        assert_eq!(error.outcome, Some(Outcome::Rejected));
        assert_eq!(error.message, message);
        assert!(telemetry.is_empty());
    }
    s.advance(35_000.);
    let writes: Vec<_> = s
        .requests
        .iter()
        .filter(|request| request.method == safe_cex_engine::Method::Post)
        .collect();
    assert_eq!(
        writes.len(),
        2,
        "TS stops at refusal/uncertainty; no suffix or resend"
    );
    assert_eq!(
        writes
            .iter()
            .map(|request| create_wire(request).client_order_id)
            .collect::<Vec<_>>(),
        ["prefix-row-0", "prefix-row-1"]
    );
}

#[test]
fn above_max_batch_keeps_accepted_prefix_when_next_row_is_refused() {
    for (status, body) in [
        (
            400,
            r#"{"error":"INVALID_ARGUMENT","message":"venue maximum exceeded"}"#,
        ),
        (
            200,
            r#"{"success":false,"error_response":{"new_order_failure_reason":"venue maximum exceeded"}}"#,
        ),
    ] {
        above_max_partial_batch(status, body, false);
    }
}

#[test]
fn above_max_batch_keeps_prefix_and_publishes_unknown_row_without_sending_suffix() {
    above_max_partial_batch(
        200,
        r#"{"success":false,"failure_reason":"RESOURCE_EXHAUSTED"}"#,
        true,
    );
}

#[test]
fn above_max_amendments_still_refuse_before_any_write() {
    // TS native edit bound: packages/safe-cex/src/__tests__/reference/coinbase/coinbase.exchange.ts:1573.
    let mut s = Session::new("DEFAULT", false).ready();
    s.seed("old", "BTC-USD", "1", "100");
    s.e.store_mut()
        .update_markets(|market| market.limits.amount.max = 5.);
    s.command(Command::AmendOrder {
        command: 92,
        id: "old".into(),
        price: None,
        amount: Some(26.),
    });
    assert!(s.done(92).unwrap_err().contains("outside market limits"));
    assert!(
        !s.requests
            .iter()
            .any(|r| r.method == safe_cex_engine::Method::Post)
    );
    assert_eq!(s.e.store().order("old").unwrap().status, OrderStatus::Open);
}

#[test]
fn caller_and_generated_batch_identities_precede_each_native_placement() {
    fn placement(s: &mut Session) -> HttpRequest {
        let mut receipts = Vec::new();
        for _ in 0..100 {
            let mut answered = false;
            for action in s.e.drain_actions().collect::<Vec<_>>() {
                match action {
                    Action::Notice(safe_cex_engine::Notice::CommandProgress {
                        command: 71,
                        receipts: actual,
                    }) => receipts.extend(actual),
                    Action::Http(request) if request.url.ends_with("/orders") => {
                        assert_eq!(
                            receipts,
                            vec![OrderIdentityReceipt {
                                symbol: "BTC-USD".into(),
                                kind: OrderIdentityKind::ClientOrderId,
                                identity: create_wire(&request).client_order_id,
                            }],
                            "receipt must already be available when HTTP dispatches"
                        );
                        return request;
                    }
                    Action::Http(request) => {
                        s.answer(request);
                        answered = true;
                    }
                    Action::SetTimer { timer, at_ms } => s.timers.push((at_ms, timer)),
                    Action::ClearTimer { timer } => {
                        s.timers.retain(|(_, pending)| *pending != timer)
                    }
                    _ => {}
                }
            }
            if !answered {
                s.fire();
            }
        }
        panic!("placement request")
    }
    let mut s = Session::new("DEFAULT", true).ready();
    let mut caller = opts("BTC-USD", OrderType::Limit, OrderSide::Buy, 1.);
    caller.client_order_id = Some("caller-receipt".into());
    s.command(Command::PlaceOrders {
        command: 71,
        orders: vec![
            caller,
            opts("BTC-USD", OrderType::Limit, OrderSide::Buy, 1.),
        ],
    });
    let first = placement(&mut s);
    assert_eq!(create_wire(&first).client_order_id, "caller-receipt");
    s.reply(
        first,
        200,
        r#"{"success":true,"success_response":{"order_id":"first"}}"#,
    );
    let second = placement(&mut s);
    assert!(
        create_wire(&second)
            .client_order_id
            .starts_with("tealstreet-")
    );
}

#[test]
fn native_create_payloads_preserve_caller_ids_market_ioc_and_postonly_limit() {
    let mut s = Session::new("DEFAULT", true).ready();
    let mut first = opts("BTC-USD", OrderType::Limit, OrderSide::Buy, 1.2344);
    first.time_in_force = Some(TimeInForce::PostOnly);
    first.client_order_id = Some("caller-verbatim_42".into());
    first.price = Some(101.234);
    let second = opts("BTC-USD", OrderType::Market, OrderSide::Sell, 0.5);
    s.command(Command::PlaceOrders {
        command: 1,
        orders: vec![first, second],
    });
    let r = s.write();
    assert!(r.url.ends_with("/orders"));
    let wire = create_wire(&r);
    assert_eq!(
        (
            wire.client_order_id.as_str(),
            wire.product_id.as_str(),
            wire.side.as_str()
        ),
        ("caller-verbatim_42", "BTC-USD", "BUY")
    );
    let limit = wire.order_configuration.limit_limit_gtc.unwrap();
    assert_eq!(
        (
            limit.base_size.as_str(),
            limit.limit_price.as_str(),
            limit.post_only
        ),
        ("1.234", "101.23", true)
    );
    s.reply(r,200,r#"{"success":true,"success_response":{"order_id":"limit-id","product_id":"BTC-USD","client_order_id":"caller-verbatim_42","side":"BUY"}}"#);
    let r = s.write();
    let wire = create_wire(&r);
    assert!(wire.client_order_id.starts_with("tealstreet-"));
    assert_eq!(
        wire.order_configuration
            .market_market_ioc
            .unwrap()
            .base_size,
        "0.5"
    );
    s.reply(
        r,
        200,
        r#"{"success":true,"success_response":{"order_id":"market-id"}}"#,
    );
    assert_eq!(s.done(1).unwrap(), r#"["limit-id","market-id"]"#);
}

#[test]
fn cfm_placement_amount_is_native_contracts_and_store_amount_is_base() {
    let mut s = Session::new("CFM", false).ready();
    s.command(Command::PlaceOrders {
        command: 2,
        orders: vec![opts("BTC-CDE", OrderType::Limit, OrderSide::Buy, 2.0)],
    });
    let r = s.write();
    assert_eq!(
        create_wire(&r)
            .order_configuration
            .limit_limit_gtc
            .unwrap()
            .base_size,
        "2"
    );
    s.reply(
        r,
        200,
        r#"{"success":true,"success_response":{"order_id":"cfm-created"}}"#,
    );
    assert!(s.done(2).is_ok());
    let order = s.e.store().order("cfm-created").unwrap();
    assert_eq!((order.amount, order.remaining), (0.02, 0.02));
    assert_eq!(order.extra.as_ref().unwrap().remaining_native, Some(2.0));
}

#[test]
fn stop_limit_uses_side_direction_and_one_percent_limit_offset() {
    let mut s = Session::new("INTX", false).ready();
    s.command(Command::PlaceOrders {
        command: 3,
        orders: vec![opts(
            "BTC-PERP-INTX",
            OrderType::StopLoss,
            OrderSide::Sell,
            0.5,
        )],
    });
    let r = s.write();
    let stop = create_wire(&r)
        .order_configuration
        .stop_limit_stop_limit_gtc
        .unwrap();
    assert_eq!(
        (
            stop.base_size.as_str(),
            stop.stop_price.as_str(),
            stop.limit_price.as_str(),
            stop.stop_direction.as_str()
        ),
        ("0.5", "100", "99", "STOP_DIRECTION_STOP_DOWN")
    );
    s.reply(
        r,
        200,
        r#"{"success":true,"success_response":{"order_id":"stop"}}"#,
    );
    assert!(s.done(3).is_ok());
}

#[test]
fn entire_batch_is_preflighted_before_any_write() {
    let mut s = Session::new("DEFAULT", true).ready();
    let good = opts("BTC-USD", OrderType::Limit, OrderSide::Buy, 1.0);
    let mut cases = vec![];
    let mut bad = good.clone();
    bad.client_order_id = Some("has space".into());
    cases.push(bad);
    let mut bad = good.clone();
    bad.client_order_id = Some("x".repeat(129));
    cases.push(bad);
    let mut bad = good.clone();
    bad.client_order_id = Some("é".repeat(129));
    cases.push(bad);
    let mut bad = good.clone();
    bad.take_profit = Some(200.0);
    cases.push(bad);
    let mut bad = good.clone();
    bad.kind = OrderType::TakeProfit;
    cases.push(bad);
    let mut bad = good.clone();
    bad.time_in_force = Some(TimeInForce::ImmediateOrCancel);
    cases.push(bad);
    let mut bad = good.clone();
    bad.bybit_bbo = Some(BybitBbo {
        side_type: "Counterparty".into(),
        level: 1.0,
    });
    cases.push(bad);
    let mut bad = good.clone();
    bad.bybit_slippage_tolerance_ticks = Some(2.0);
    cases.push(bad);
    let mut bad = good.clone();
    bad.stp_mode = Some(StpMode::ExpireBoth);
    cases.push(bad);
    let mut bad = good.clone();
    bad.trigger_type = Some(StopTriggerType::MarkPrice);
    cases.push(bad);
    let mut bad = good.clone();
    bad.amount = f64::NAN;
    cases.push(bad);
    for (index, bad) in cases.into_iter().enumerate() {
        let id = 100 + index as u32;
        s.command(Command::PlaceOrders {
            command: id,
            orders: vec![good.clone(), bad],
        });
        assert!(s.done(id).is_err());
    }
    let mut same = good.clone();
    same.client_order_id = Some("same".into());
    s.command(Command::PlaceOrders {
        command: 120,
        orders: vec![same.clone(), same],
    });
    assert!(s.done(120).unwrap_err().contains("duplicate"));
}

#[test]
fn caller_ids_allow_exactly_one_hundred_twenty_eight_unicode_characters() {
    let mut s = Session::new("DEFAULT", true).ready();
    let caller = "é".repeat(128);
    let mut order = opts("BTC-USD", OrderType::Limit, OrderSide::Buy, 1.0);
    order.client_order_id = Some(caller.clone());
    s.command(Command::PlaceOrders {
        command: 121,
        orders: vec![order],
    });
    let request = s.write();
    assert_eq!(create_wire(&request).client_order_id, caller);
    s.reply(
        request,
        200,
        r#"{"success":true,"success_response":{"order_id":"unicode-limit"}}"#,
    );
    assert!(s.done(121).is_ok());
}

#[test]
fn missing_create_id_is_ambiguous_and_never_retried_or_followed_by_second_order() {
    let mut s = Session::new("DEFAULT", true).ready();
    s.command(Command::PlaceOrders {
        command: 4,
        orders: vec![
            opts("BTC-USD", OrderType::Limit, OrderSide::Buy, 1.0),
            opts("BTC-USD", OrderType::Limit, OrderSide::Buy, 2.0),
        ],
    });
    let r = s.write();
    s.reply(r, 200, r#"{"success":true}"#);
    assert_eq!(
        s.done(4).unwrap_err(),
        "We couldn’t confirm this change. Check your open orders before trying again."
    );
    assert!(
        s.failures[&4]
            .venue_message
            .as_deref()
            .unwrap()
            .contains("order ID")
    );
    assert_eq!(s.unknown, [4]);
}

#[test]
fn transport_failure_never_resends_a_write() {
    let mut s = Session::new("DEFAULT", true).ready();
    s.command(Command::PlaceOrders {
        command: 5,
        orders: vec![opts("BTC-USD", OrderType::Market, OrderSide::Buy, 1.0)],
    });
    let r = s.write();
    s.e.handle(
        s.now,
        Event::HttpFailed {
            request: r.id,
            error: "response lost",
        },
    );
    let error = s.done(5).unwrap_err();
    assert_eq!(
        error,
        "We couldn’t confirm this change. Check your open orders before trying again."
    );
    assert!(
        s.failures[&5]
            .venue_message
            .as_deref()
            .unwrap()
            .starts_with("Coinbase didn’t confirm this change")
    );
    assert_eq!(s.unknown, [5]);
}

#[test]
fn server_errors_are_unknown_but_client_errors_are_rejections() {
    for (status, unknown) in [(503, true), (408, true), (400, false)] {
        let mut s = Session::new("DEFAULT", true).ready();
        s.command(Command::PlaceOrders {
            command: 9,
            orders: vec![opts("BTC-USD", OrderType::Market, OrderSide::Buy, 1.0)],
        });
        let r = s.write();
        s.reply(r, status, r#"{"error":"x","message":"failed"}"#);
        assert!(s.done(9).is_err());
        assert_eq!(s.unknown == [9], unknown, "{status}");
        if !unknown {
            assert_eq!(
                s.outcomes,
                [(9, Some(safe_cex_engine::Outcome::Rejected))],
                "{status}"
            );
        }
    }
}

#[test]
fn cancel_checks_every_native_result_and_only_successes_become_canceling() {
    let mut s = Session::new("DEFAULT", true).ready();
    s.seed("one", "BTC-USD", "1", "100");
    s.message(1,"update",r#"[{"order_id":"two","product_id":"BTC-USD","status":"OPEN","order_side":"BUY","order_type":"Limit","cumulative_quantity":"0","leaves_quantity":"2","limit_price":"100","stop_price":"0"}]"#);
    s.reconcile_order("two");
    s.command(Command::CancelOrders {
        command: 6,
        ids: vec!["one".into(), "two".into()],
    });
    let r = s.write();
    s.reply(r,200,r#"{"results":[{"order_id":"one","success":true},{"order_id":"two","success":false,"failure_reason":"ORDER_NOT_FOUND"}]}"#);
    assert!(s.done(6).unwrap_err().contains("two"));
    assert!(
        s.unknown.is_empty(),
        "an explicit cancel rejection is not unknown"
    );
    assert_eq!(
        s.e.store().order("one").unwrap().status,
        OrderStatus::Canceling
    );
    assert_eq!(s.e.store().order("two").unwrap().status, OrderStatus::Open);
}

#[test]
fn native_spot_edit_preserves_id_and_requires_documented_empty_errors() {
    for (response, success) in [
        (r#"{"success":true,"errors":[]}"#, true),
        (r#"{"success":true}"#, false),
        (
            r#"{"success":true,"errors":[{"edit_failure_reason":"ORDER_NOT_EDITABLE"}]}"#,
            false,
        ),
    ] {
        let mut s = Session::new("DEFAULT", true).ready();
        s.seed("spot", "BTC-USD", "1.2500", "100.00");
        s.command(Command::AmendOrder {
            command: 10,
            id: "spot".into(),
            price: Some(101.004),
            amount: None,
        });
        let r = s.write();
        assert!(r.url.ends_with("/edit"));
        #[derive(Deserialize)]
        struct EditWire {
            order_id: String,
            price: String,
            size: String,
        }
        let e: EditWire = serde_json::from_str(r.body.as_deref().unwrap()).unwrap();
        assert_eq!(
            (e.order_id.as_str(), e.price.as_str(), e.size.as_str()),
            ("spot", "101", "1.25")
        );
        s.reply(r, 200, response);
        let result = s.done(10);
        assert_eq!(result.is_ok(), success, "{result:?}");
        // TEAL-215: a DELEGATED receipt settles applied only on the edited order's id.
        if success {
            assert_eq!(result.unwrap(), r#"["spot"]"#);
        }
    }
}

#[test]
fn native_edit_rejects_float_aliasing_size_provenance_and_cfm() {
    let mut s = Session::new("DEFAULT", true).ready();
    s.seed("spot", "BTC-USD", "1.00000000000000000001", "100");
    s.command(Command::AmendOrder {
        command: 11,
        id: "spot".into(),
        price: Some(101.0),
        amount: None,
    });
    assert!(s.done(11).is_err());
    let mut s = Session::new("CFM", false).ready();
    s.seed("cfm", "BTC-CDE", "1", "100");
    s.command(Command::AmendOrder {
        command: 12,
        id: "cfm".into(),
        price: Some(101.0),
        amount: None,
    });
    assert!(s.done(12).is_err());
}

#[test]
fn queued_native_edit_rechecks_proof_after_private_fill() {
    let mut s = Session::new("DEFAULT", true).ready();
    s.seed("spot", "BTC-USD", "1", "100");
    s.command(Command::PlaceOrders {
        command: 13,
        orders: vec![opts("BTC-USD", OrderType::Limit, OrderSide::Buy, 1.0)],
    });
    let first = s.write();
    s.command(Command::AmendOrder {
        command: 14,
        id: "spot".into(),
        price: Some(101.0),
        amount: None,
    });
    s.message(1,"update",r#"[{"order_id":"spot","product_id":"BTC-USD","status":"OPEN","order_side":"BUY","order_type":"Limit","cumulative_quantity":"0.5","leaves_quantity":"0.5","limit_price":"100","avg_price":"100","stop_price":"0"}]"#);
    s.reply(
        first,
        200,
        r#"{"success":true,"success_response":{"order_id":"first"}}"#,
    );
    assert!(s.done(13).is_ok());
    assert!(s.done(14).is_err());
}

#[test]
fn reduce_only_batch_reserves_observed_opposite_position_before_any_write() {
    let mut s = Session::new("INTX", false).ready();
    let mut closing = opts("BTC-PERP-INTX", OrderType::Limit, OrderSide::Sell, 1.5);
    closing.reduce_only = Some(true);
    s.command(Command::PlaceOrders {
        command: 15,
        orders: vec![closing.clone(), closing],
    });
    assert!(s.done(15).is_err());
    let mut close = opts("BTC-PERP-INTX", OrderType::Limit, OrderSide::Sell, 1.0);
    close.reduce_only = Some(true);
    s.command(Command::PlaceOrders {
        command: 16,
        orders: vec![close],
    });
    let r = s.write();
    assert!(!r.body.as_ref().unwrap().contains("reduce_only"));
    s.reply(
        r,
        200,
        r#"{"success":true,"success_response":{"order_id":"reducing"}}"#,
    );
    assert!(s.done(16).is_ok());
    assert!(s.e.store().order("reducing").unwrap().reduce_only);
}

#[test]
fn queued_reduce_only_revalidates_position_before_dispatch() {
    let mut s = Session::new("INTX", false).ready();
    s.command(Command::PlaceOrders {
        command: 17,
        orders: vec![opts("BTC-PERP-INTX", OrderType::Limit, OrderSide::Buy, 1.0)],
    });
    let first = s.write();
    let mut close = opts("BTC-PERP-INTX", OrderType::StopLoss, OrderSide::Sell, 1.0);
    close.reduce_only = Some(true);
    s.command(Command::PlaceOrders {
        command: 18,
        orders: vec![close],
    });
    s.e.store_mut().set_positions(vec![]);
    s.reply(
        first,
        200,
        r#"{"success":true,"success_response":{"order_id":"first"}}"#,
    );
    assert!(s.done(17).is_ok());
    assert!(s.done(18).is_err());
    // Refused at dispatch: Coinbase received nothing.
    assert!(
        s.outcomes
            .contains(&(18, Some(safe_cex_engine::Outcome::NotSent)))
    );
}

#[test]
fn cancel_chunks_are_serial_and_never_exceed_one_hundred_native_ids() {
    let mut s = Session::new("DEFAULT", true).ready();
    let ids: Vec<_> = (0..201).map(|n| format!("order-{n}")).collect();
    s.command(Command::CancelOrders {
        command: 19,
        ids: ids.clone(),
    });
    #[derive(Deserialize)]
    struct CancelWire {
        order_ids: Vec<String>,
    }
    for (index, expected) in ids.chunks(100).enumerate() {
        let r = s.write();
        let wire: CancelWire = serde_json::from_str(r.body.as_deref().unwrap()).unwrap();
        assert_eq!(wire.order_ids, expected);
        assert_eq!(wire.order_ids.len(), if index < 2 { 100 } else { 1 });
        let rows = expected
            .iter()
            .map(|id| format!(r#"{{"order_id":"{id}","success":true}}"#))
            .collect::<Vec<_>>()
            .join(",");
        s.reply(r, 200, &format!(r#"{{"results":[{rows}]}}"#));
    }
    assert_eq!(s.done(19).unwrap(), "null");
}

#[test]
fn submitting_another_job_cannot_dispatch_the_active_jobs_next_step_early() {
    let mut s = Session::new("DEFAULT", true).ready();
    s.command(Command::PlaceOrders {
        command: 20,
        orders: vec![
            opts("BTC-USD", OrderType::Limit, OrderSide::Buy, 1.0),
            opts("BTC-USD", OrderType::Limit, OrderSide::Buy, 2.0),
        ],
    });
    let first = s.write();
    s.command(Command::PlaceOrders {
        command: 21,
        orders: vec![opts("BTC-USD", OrderType::Limit, OrderSide::Buy, 3.0)],
    });
    for r in s.collect() {
        assert_eq!(r.method, safe_cex_engine::Method::Get);
        s.answer(r);
    }
    s.reply(
        first,
        200,
        r#"{"success":true,"success_response":{"order_id":"first"}}"#,
    );
    let second = s.write();
    assert_eq!(
        create_wire(&second)
            .order_configuration
            .limit_limit_gtc
            .unwrap()
            .base_size,
        "2"
    );
    s.reply(
        second,
        200,
        r#"{"success":true,"success_response":{"order_id":"second"}}"#,
    );
    let third = s.write();
    assert_eq!(
        create_wire(&third)
            .order_configuration
            .limit_limit_gtc
            .unwrap()
            .base_size,
        "3"
    );
    s.reply(
        third,
        200,
        r#"{"success":true,"success_response":{"order_id":"third"}}"#,
    );
    assert!(s.done(20).is_ok());
    assert!(s.done(21).is_ok());
}

#[test]
fn early_terminal_stream_event_is_never_reopened_by_the_placement_response() {
    let mut s = Session::new("DEFAULT", true).ready();
    s.command(Command::PlaceOrders {
        command: 22,
        orders: vec![opts("BTC-USD", OrderType::Market, OrderSide::Buy, 1.0)],
    });
    let r = s.write();
    s.message(0,"update",r#"[{"order_id":"filled-before-ack","product_id":"BTC-USD","status":"FILLED","order_side":"BUY","order_type":"Market","cumulative_quantity":"1","leaves_quantity":"0","avg_price":"100"}]"#);
    s.reply(
        r,
        200,
        r#"{"success":true,"success_response":{"order_id":"filled-before-ack"}}"#,
    );
    assert!(s.done(22).is_ok());
    assert_eq!(
        s.e.store().order("filled-before-ack").unwrap().status,
        OrderStatus::Closed
    );
}

#[test]
fn explicit_close_uses_observed_derivative_capacity_and_rejects_caller_id_shape() {
    let mut s = Session::new("INTX", false).ready();
    let mut close = opts("BTC-PERP-INTX", OrderType::Market, OrderSide::Sell, 1.0);
    close.close = Some(true);
    let mut with_id = close.clone();
    with_id.client_order_id = Some("caller-close".into());
    s.command(Command::PlaceOrders {
        command: 23,
        orders: vec![with_id],
    });
    assert!(s.done(23).is_err());
    s.command(Command::PlaceOrders {
        command: 24,
        orders: vec![close],
    });
    let r = s.write();
    assert!(!r.body.as_ref().unwrap().contains("reduce_only"));
    assert_eq!(
        create_wire(&r)
            .order_configuration
            .market_market_ioc
            .unwrap()
            .base_size,
        "1"
    );
    s.reply(
        r,
        200,
        r#"{"success":true,"success_response":{"order_id":"closed-position"}}"#,
    );
    assert!(s.done(24).is_ok());
    assert!(s.e.store().order("closed-position").unwrap().reduce_only);
}
impl Session {
    fn next_position_read(&mut self) -> HttpRequest {
        for _ in 0..200 {
            let requests = self.collect();
            if requests.is_empty() {
                self.fire();
                continue;
            }
            for r in requests {
                if r.url.contains("/intx/positions/") {
                    return r;
                }
                assert_eq!(r.method, safe_cex_engine::Method::Get);
                self.answer(r)
            }
        }
        panic!("missing position read")
    }
    fn closing(&mut self, id: u32, amount: f64) {
        let mut order = opts("BTC-PERP-INTX", OrderType::Market, OrderSide::Sell, amount);
        order.reduce_only = Some(true);
        self.command(Command::PlaceOrders {
            command: id,
            orders: vec![order],
        });
    }
    fn filled_sell(&mut self, seq: u64, id: &str, size: &str) {
        let row = format!(
            r#"[{{"order_id":"{id}","product_id":"BTC-PERP-INTX","status":"FILLED","order_side":"SELL","order_type":"Market","cumulative_quantity":"{size}","leaves_quantity":"0","avg_price":"100"}}]"#
        );
        self.message(seq, "update", &row);
    }
}
#[test]
fn terminal_reduce_fill_remains_reserved_until_causal_position_decrease() {
    let mut s = Session::new("INTX", false).ready();
    s.message(0, "snapshot", "[]");
    s.closing(200, 2.0);
    let r = s.write();
    s.reply(
        r,
        200,
        r#"{"success":true,"success_response":{"order_id":"reduced"}}"#,
    );
    assert!(s.done(200).is_ok());
    let held = s.next_position_read();
    s.filled_sell(1, "reduced", "2");
    s.closing(201, 2.0);
    assert!(s.done(201).is_err());
    // A response enqueued before the fill cannot certify its execution, even if flat.
    s.reply(held, 200, r#"{"positions":[]}"#);
    let stale = s.next_position_read();
    s.reply(stale, 200, INTX_POSITIONS);
    s.closing(202, 2.0);
    assert!(s.done(202).is_err());
    let fresh = s.next_position_read();
    s.reply(fresh, 200, r#"{"positions":[]}"#);
    s.closing(203, 2.0);
    assert!(s.done(203).is_err());
    // Once the old leg is proven flat, a new observed leg has fresh capacity.
    let next = s.next_position_read();
    s.reply(next, 200, INTX_POSITIONS);
    s.closing(204, 2.0);
    let r = s.write();
    assert_eq!(
        create_wire(&r)
            .order_configuration
            .market_market_ioc
            .unwrap()
            .base_size,
        "2"
    );
}
#[test]
fn two_filled_closing_orders_need_aggregate_position_decrease() {
    let mut s = Session::new("INTX", false).ready();
    s.message(0, "snapshot", "[]");
    s.closing(210, 1.0);
    let first = s.write();
    s.reply(
        first,
        200,
        r#"{"success":true,"success_response":{"order_id":"reduce-one"}}"#,
    );
    assert!(s.done(210).is_ok());
    s.closing(211, 1.0);
    let second = s.write();
    s.reply(
        second,
        200,
        r#"{"success":true,"success_response":{"order_id":"reduce-two"}}"#,
    );
    assert!(s.done(211).is_ok());
    s.filled_sell(1, "reduce-one", "1");
    s.filled_sell(2, "reduce-two", "1");
    let fresh = s.next_position_read();
    s.reply(
        fresh,
        200,
        &INTX_POSITIONS.replace("\"net_size\":\"2\"", "\"net_size\":\"1\""),
    );
    s.closing(212, 1.0);
    assert!(s.done(212).is_err());
}
#[test]
fn cancel_symbol_resolves_ids_after_earlier_queued_placements() {
    let mut s = Session::new("DEFAULT", true).ready();
    s.command(Command::PlaceOrders {
        command: 220,
        orders: vec![opts("BTC-USD", OrderType::Limit, OrderSide::Buy, 1.0)],
    });
    let first = s.write();
    s.command(Command::PlaceOrders {
        command: 221,
        orders: vec![opts("BTC-USD", OrderType::Limit, OrderSide::Buy, 2.0)],
    });
    s.command(Command::CancelSymbolOrders {
        command: 222,
        symbol: "BTC-USD".into(),
    });
    s.reply(
        first,
        200,
        r#"{"success":true,"success_response":{"order_id":"first"}}"#,
    );
    let second = s.write();
    s.reply(
        second,
        200,
        r#"{"success":true,"success_response":{"order_id":"second"}}"#,
    );
    let cancel = s.write();
    assert!(cancel.url.ends_with("batch_cancel"));
    #[derive(Deserialize)]
    struct Cancel {
        order_ids: Vec<String>,
    }
    let body: Cancel = serde_json::from_str(cancel.body.as_deref().unwrap()).unwrap();
    assert_eq!(body.order_ids, vec!["first", "second"]);
    s.reply(
        cancel,
        200,
        r#"{"results":[{"order_id":"first","success":true},{"order_id":"second","success":true}]}"#,
    );
    assert!(s.done(222).is_ok());
}
#[test]
fn cancel_symbol_does_not_claim_success_for_unknown_placement_identity() {
    let mut s = Session::new("DEFAULT", true).ready();
    s.command(Command::PlaceOrders {
        command: 230,
        orders: vec![opts("BTC-USD", OrderType::Market, OrderSide::Buy, 1.0)],
    });
    let first = s.write();
    s.command(Command::CancelSymbolOrders {
        command: 231,
        symbol: "BTC-USD".into(),
    });
    s.e.handle(
        s.now,
        Event::HttpFailed {
            request: first.id,
            error: "response lost",
        },
    );
    assert!(s.done(230).is_err());
    assert!(s.done(231).unwrap_err().contains("may still be open"));
}
#[test]
fn external_partial_close_reserves_execution_until_position_repair() {
    let mut s = Session::new("INTX", false).ready();
    s.message(0,"snapshot",r#"[{"order_id":"external-close","product_id":"BTC-PERP-INTX","status":"OPEN","order_side":"SELL","order_type":"Limit","cumulative_quantity":"0","leaves_quantity":"1","limit_price":"100","avg_price":"0"}]"#);
    s.message(1,"update",r#"[{"order_id":"external-close","product_id":"BTC-PERP-INTX","status":"OPEN","order_side":"SELL","order_type":"Limit","cumulative_quantity":"0.5","leaves_quantity":"0.5","limit_price":"100","avg_price":"100"}]"#);
    s.closing(240, 2.0);
    assert!(s.done(240).is_err());
    s.closing(241, 1.5);
    let r = s.write();
    assert_eq!(
        create_wire(&r)
            .order_configuration
            .market_market_ioc
            .unwrap()
            .base_size,
        "1.5"
    );
}
#[test]
fn delayed_create_ack_cannot_resurrect_pruned_terminal_order() {
    let mut s = Session::new("DEFAULT", true).ready();
    s.command(Command::PlaceOrders {
        command: 250,
        orders: vec![opts("BTC-USD", OrderType::Market, OrderSide::Buy, 1.0)],
    });
    let r = s.write();
    s.message(0, "snapshot", "[]");
    s.message(1,"update",r#"[{"order_id":"pruned-filled","product_id":"BTC-USD","status":"FILLED","order_side":"BUY","order_type":"Market","cumulative_quantity":"1","leaves_quantity":"0","avg_price":"100"}]"#);
    s.message(2, "snapshot", "[]");
    assert!(s.e.store().order("pruned-filled").is_none());
    s.reply(
        r,
        200,
        r#"{"success":true,"success_response":{"order_id":"pruned-filled"}}"#,
    );
    assert!(s.done(250).is_ok());
    assert!(s.e.store().order("pruned-filled").is_none());
}
#[test]
fn early_fill_without_client_id_is_coalesced_with_later_ack_reservation() {
    let mut s = Session::new("INTX", false).ready();
    s.message(0, "snapshot", "[]");
    s.closing(260, 1.0);
    let r = s.write();
    s.filled_sell(1, "early-reduction", "1");
    s.reply(
        r,
        200,
        r#"{"success":true,"success_response":{"order_id":"early-reduction"}}"#,
    );
    assert!(s.done(260).is_ok());
    for _ in 0..2 {
        let r = s.next_position_read();
        s.reply(
            r,
            200,
            &INTX_POSITIONS.replace("\"net_size\":\"2\"", "\"net_size\":\"1\""),
        );
    }
    s.closing(261, 1.0);
    let r = s.write();
    assert_eq!(
        create_wire(&r)
            .order_configuration
            .market_market_ioc
            .unwrap()
            .base_size,
        "1"
    );
}

#[test]
fn lost_spot_create_response_recovers_identity_from_zero_fill_user_order() {
    for event in ["update", "snapshot"] {
        let mut s = Session::new("DEFAULT", true).ready();
        s.message(0, "snapshot", "[]");
        let mut order = opts("BTC-USD", OrderType::Limit, OrderSide::Buy, 1.0);
        order.client_order_id = Some("recover-client".into());
        s.command(Command::PlaceOrders {
            command: 270,
            orders: vec![order],
        });
        let r = s.write();
        s.e.handle(
            s.now,
            Event::HttpFailed {
                request: r.id,
                error: "response lost",
            },
        );
        assert!(s.done(270).is_err());
        s.message(1, event, r#"[{"order_id":"recovered","client_order_id":"recover-client","product_id":"BTC-USD","status":"OPEN","order_side":"BUY","order_type":"Limit","cumulative_quantity":"0","leaves_quantity":"1","limit_price":"100","avg_price":"0"}]"#);
        assert!(s.e.store().order("recovered").is_some());
        s.command(Command::CancelSymbolOrders {
            command: 271,
            symbol: "BTC-USD".into(),
        });
        let cancel = s.write();
        assert!(cancel.url.ends_with("/batch_cancel"));
        assert_eq!(
            cancel.body.as_deref(),
            Some(r#"{"order_ids":["recovered"]}"#)
        );
    }
}

#[test]
fn recovered_zero_fill_cfm_identity_keeps_closing_exposure_reserved() {
    let mut s = Session::new("DEFAULT", false).ready();
    s.message(0, "snapshot", "[]");
    let mut order = opts("BTC-CDE", OrderType::Limit, OrderSide::Buy, 1.0);
    order.client_order_id = Some("recover-cfm".into());
    order.reduce_only = Some(true);
    s.command(Command::PlaceOrders {
        command: 280,
        orders: vec![order],
    });
    let r = s.write();
    s.e.handle(
        s.now,
        Event::HttpFailed {
            request: r.id,
            error: "response lost",
        },
    );
    assert!(s.done(280).is_err());
    s.message(1,"update",r#"[{"order_id":"recovered-cfm","client_order_id":"recover-cfm","product_id":"BTC-CDE","status":"OPEN","order_side":"BUY","order_type":"Limit","cumulative_quantity":"0","leaves_quantity":"1","limit_price":"100","avg_price":"0"}]"#);
    let mut next = opts("BTC-CDE", OrderType::Limit, OrderSide::Buy, 2.0);
    next.reduce_only = Some(true);
    s.command(Command::PlaceOrders {
        command: 281,
        orders: vec![next],
    });
    assert!(s.done(281).is_err());
    s.command(Command::CancelSymbolOrders {
        command: 282,
        symbol: "BTC-CDE".into(),
    });
    let cancel = s.write();
    assert_eq!(
        cancel.body.as_deref(),
        Some(r#"{"order_ids":["recovered-cfm"]}"#)
    );
}

#[test]
fn acknowledged_spot_order_pruned_by_snapshot_has_no_stale_cancel_reservation() {
    let mut s = Session::new("DEFAULT", true).ready();
    s.message(0, "snapshot", "[]");
    s.command(Command::PlaceOrders {
        command: 290,
        orders: vec![opts("BTC-USD", OrderType::Limit, OrderSide::Buy, 1.0)],
    });
    let r = s.write();
    s.reply(
        r,
        200,
        r#"{"success":true,"success_response":{"order_id":"spot-ack"}}"#,
    );
    assert!(s.done(290).is_ok());
    s.message(1, "snapshot", "[]");
    assert!(s.e.store().order("spot-ack").is_none());
    s.command(Command::CancelSymbolOrders {
        command: 291,
        symbol: "BTC-USD".into(),
    });
    assert_eq!(s.done(291).unwrap(), "null");
}

#[test]
fn quote_sized_zero_fill_spot_user_order_never_gains_native_edit_proof() {
    let mut s = Session::new("DEFAULT", true).ready();
    s.message(0, "snapshot", "[]");
    s.details.insert("quote-order".into(), r#"{"order":{"order_id":"quote-order","product_id":"BTC-USD","order_configuration":{"limit_limit_gtc":{"quote_size":"200","limit_price":"100"}}}}"#.into());
    s.message(1,"update",r#"[{"order_id":"quote-order","product_id":"BTC-USD","status":"OPEN","order_side":"BUY","order_type":"Limit","cumulative_quantity":"0","leaves_quantity":"200","limit_price":"100","avg_price":"0"}]"#);
    s.reconcile_order("quote-order");
    assert_eq!(s.e.store().order("quote-order").unwrap().amount, 2.0);
    s.command(Command::AmendOrder {
        command: 300,
        id: "quote-order".into(),
        price: Some(101.0),
        amount: None,
    });
    assert!(
        s.done(300)
            .unwrap_err()
            .contains("requires a confirmed, unfilled spot limit order")
    );
}

#[test]
fn recovered_client_identity_coalesces_earlier_external_fill_without_create_ack() {
    let mut s = Session::new("INTX", false).ready();
    s.message(0, "snapshot", "[]");
    s.closing(310, 1.0);
    let r = s.write();
    let client = create_wire(&r).client_order_id;
    s.e.handle(
        s.now,
        Event::HttpFailed {
            request: r.id,
            error: "response lost",
        },
    );
    assert!(s.done(310).is_err());
    s.filled_sell(1, "recovered-fill", "1");
    s.message(2, "update", &format!(r#"[{{"order_id":"recovered-fill","client_order_id":"{client}","product_id":"BTC-PERP-INTX","status":"FILLED","order_side":"SELL","order_type":"Market","cumulative_quantity":"1","leaves_quantity":"0","avg_price":"100"}}]"#));
    for _ in 0..2 {
        let r = s.next_position_read();
        s.reply(
            r,
            200,
            &INTX_POSITIONS.replace("\"net_size\":\"2\"", "\"net_size\":\"1\""),
        );
    }
    s.closing(311, 1.0);
    let r = s.write();
    assert_eq!(
        create_wire(&r)
            .order_configuration
            .market_market_ioc
            .unwrap()
            .base_size,
        "1"
    );
}

#[test]
fn lost_spot_create_response_recovers_zero_fill_terminal_identity() {
    for status in ["CANCELLED", "EXPIRED", "FAILED"] {
        let mut s = Session::new("DEFAULT", true).ready();
        s.message(0, "snapshot", "[]");
        let mut order = opts("BTC-USD", OrderType::Limit, OrderSide::Buy, 1.0);
        order.client_order_id = Some("terminal-client".into());
        s.command(Command::PlaceOrders {
            command: 320,
            orders: vec![order],
        });
        let r = s.write();
        s.e.handle(
            s.now,
            Event::HttpFailed {
                request: r.id,
                error: "response lost",
            },
        );
        assert!(s.done(320).is_err());
        s.message(1, "update", &format!(r#"[{{"order_id":"terminal-zero","client_order_id":"terminal-client","product_id":"BTC-USD","status":"{status}","order_side":"BUY","order_type":"Limit","cumulative_quantity":"0","leaves_quantity":"0","limit_price":"100","avg_price":"0"}}]"#));
        let recovered = s.e.store().order("terminal-zero").unwrap();
        assert_eq!(recovered.status, OrderStatus::Canceled);
        assert_eq!(recovered.amount, 1.0);
        s.command(Command::CancelSymbolOrders {
            command: 321,
            symbol: "BTC-USD".into(),
        });
        assert_eq!(s.done(321).unwrap(), "null");
    }
}

#[test]
fn zero_fill_terminal_before_create_ack_cannot_be_resurrected_after_pruning() {
    let mut s = Session::new("DEFAULT", true).ready();
    s.message(0, "snapshot", "[]");
    s.command(Command::PlaceOrders {
        command: 330,
        orders: vec![opts("BTC-USD", OrderType::Limit, OrderSide::Buy, 1.0)],
    });
    let r = s.write();
    let client = create_wire(&r).client_order_id;
    s.message(1, "update", &format!(r#"[{{"order_id":"early-cancel","client_order_id":"{client}","product_id":"BTC-USD","status":"CANCELLED","order_side":"BUY","order_type":"Limit","cumulative_quantity":"0","leaves_quantity":"0","limit_price":"100","avg_price":"0"}}]"#));
    assert_eq!(
        s.e.store().order("early-cancel").unwrap().status,
        OrderStatus::Canceled
    );
    s.message(2, "snapshot", "[]");
    assert!(s.e.store().order("early-cancel").is_none());
    s.reply(
        r,
        200,
        r#"{"success":true,"success_response":{"order_id":"early-cancel"}}"#,
    );
    assert!(s.done(330).is_ok());
    assert!(s.e.store().order("early-cancel").is_none());
}

#[test]
fn zero_fill_terminal_without_client_id_resolves_from_create_ack() {
    let mut s = Session::new("DEFAULT", true).ready();
    s.message(0, "snapshot", "[]");
    s.command(Command::PlaceOrders {
        command: 350,
        orders: vec![opts("BTC-USD", OrderType::Limit, OrderSide::Buy, 1.0)],
    });
    let r = s.write();
    s.message(1, "update", r#"[{"order_id":"anonymous-cancel","product_id":"BTC-USD","status":"CANCELLED","order_side":"BUY","order_type":"Limit","cumulative_quantity":"0","leaves_quantity":"0","limit_price":"100","avg_price":"0"}]"#);
    s.reply(
        r,
        200,
        r#"{"success":true,"success_response":{"order_id":"anonymous-cancel"}}"#,
    );
    assert!(s.done(350).is_ok());
    assert_eq!(
        s.e.store().order("anonymous-cancel").unwrap().status,
        OrderStatus::Canceled
    );
}

#[test]
fn duplicate_client_ack_preserves_authoritative_quote_sizing_and_edit_provenance() {
    let mut s = Session::new("DEFAULT", true).ready();
    s.message(0, "snapshot", "[]");
    s.details.insert("quote-duplicate".into(), r#"{"order":{"order_id":"quote-duplicate","product_id":"BTC-USD","order_configuration":{"limit_limit_gtc":{"quote_size":"200","limit_price":"100"}}}}"#.into());
    let row = r#"[{"order_id":"quote-duplicate","client_order_id":"duplicate-client","product_id":"BTC-USD","status":"OPEN","order_side":"BUY","order_type":"Limit","cumulative_quantity":"0","leaves_quantity":"200","limit_price":"100","avg_price":"0"}]"#;
    s.message(1, "update", row);
    s.reconcile_order("quote-duplicate");
    let mut order = opts("BTC-USD", OrderType::Limit, OrderSide::Buy, 1.0);
    order.client_order_id = Some("duplicate-client".into());
    s.command(Command::PlaceOrders {
        command: 360,
        orders: vec![order],
    });
    let r = s.write();
    s.reply(
        r,
        200,
        r#"{"success":true,"success_response":{"order_id":"quote-duplicate"}}"#,
    );
    assert!(s.done(360).is_ok());
    s.message(2, "update", row);
    assert_eq!(s.e.store().order("quote-duplicate").unwrap().amount, 2.0);
    s.command(Command::AmendOrder {
        command: 361,
        id: "quote-duplicate".into(),
        price: Some(101.0),
        amount: None,
    });
    assert!(
        s.done(361)
            .unwrap_err()
            .contains("requires a confirmed, unfilled spot limit order")
    );
}

#[test]
fn lost_create_partially_filled_cancel_recovers_and_releases_only_after_position_repair() {
    let mut s = Session::new("INTX", false).ready();
    s.message(0, "snapshot", "[]");
    s.closing(340, 2.0);
    let r = s.write();
    let client = create_wire(&r).client_order_id;
    s.e.handle(
        s.now,
        Event::HttpFailed {
            request: r.id,
            error: "response lost",
        },
    );
    assert!(s.done(340).is_err());
    s.message(1, "update", &format!(r#"[{{"order_id":"partial-cancel","client_order_id":"{client}","product_id":"BTC-PERP-INTX","status":"CANCELLED","order_side":"SELL","order_type":"Market","cumulative_quantity":"1","leaves_quantity":"0","avg_price":"100"}}]"#));
    s.closing(341, 2.0);
    assert!(s.done(341).is_err());
    s.command(Command::CancelSymbolOrders {
        command: 342,
        symbol: "BTC-PERP-INTX".into(),
    });
    assert_eq!(s.done(342).unwrap(), "null");
    for _ in 0..2 {
        let r = s.next_position_read();
        s.reply(
            r,
            200,
            &INTX_POSITIONS.replace("\"net_size\":\"2\"", "\"net_size\":\"1\""),
        );
    }
    s.closing(343, 1.0);
    assert_eq!(
        create_wire(&s.write())
            .order_configuration
            .market_market_ioc
            .unwrap()
            .base_size,
        "1"
    );
}

impl Session {
    fn place(&mut self, command: u32, order: PlaceOrderOpts) -> HttpRequest {
        self.command(Command::PlaceOrders {
            command,
            orders: vec![order],
        });
        self.write()
    }
    fn cancel_symbol(&mut self, command: u32) -> Result<String, String> {
        self.command(Command::CancelSymbolOrders {
            command,
            symbol: "BTC-USD".into(),
        });
        self.done(command)
    }
    fn advance(&mut self, ms: f64) {
        let until = self.now + ms;
        while self.now < until {
            for r in self.collect() {
                assert_eq!(r.method, safe_cex_engine::Method::Get);
                self.answer(r);
            }
            self.fire();
        }
        for r in self.collect() {
            self.answer(r);
        }
    }
}

#[test]
fn cli_market_order_with_gtc_is_sent_as_ioc() {
    let mut s = Session::new("DEFAULT", true).ready();
    let mut market = opts("BTC-USD", OrderType::Market, OrderSide::Buy, 1.0);
    market.time_in_force = Some(TimeInForce::GoodTillCancel);
    let r = s.place(300, market);
    assert!(
        create_wire(&r)
            .order_configuration
            .market_market_ioc
            .is_some()
    );
    s.reply(
        r,
        200,
        r#"{"success":true,"success_response":{"order_id":"market"}}"#,
    );
    assert!(s.done(300).is_ok());
    let order = s.e.store().order("market").unwrap();
    assert_eq!(order.time_in_force, Some(TimeInForce::ImmediateOrCancel));
}

#[test]
fn definite_http_rejection_releases_reservation_and_keeps_coinbase_message() {
    let mut s = Session::new("DEFAULT", true).ready();
    let r = s.place(301, opts("BTC-USD", OrderType::Limit, OrderSide::Buy, 1.0));
    s.reply(
        r,
        400,
        r#"{"error":"INVALID_ARGUMENT","error_details":"","message":"limit price too far from market"}"#,
    );
    let error = s.done(301).unwrap_err();
    assert_eq!(
        error,
        "Coinbase HTTP 400: limit price too far from market (INVALID_ARGUMENT)"
    );
    assert!(s.cancel_symbol(302).is_ok());
}

fn deferred_session(kind: &'static str, spot: bool) -> (Session, Arc<AtomicBool>) {
    let mut e = hosted_parity::engine(
        Options {
            key: ["organizations", "test", "apiKeys", "test"].join("/"),
            secret: STANDARD.encode([7; 32]),
            spot_only: spot,
            ..Default::default()
        },
        true,
    );
    let deferred = Arc::new(AtomicBool::new(false));
    e.set_signer(Some(Arc::new(DeferredSigner {
        local: e.signer().unwrap(),
        deferred: deferred.clone(),
    })))
    .unwrap();
    let mut s = Session::with_engine(kind, e).ready();
    for request in s.collect() {
        s.answer(request);
    }
    (s, deferred)
}

fn refuse_placement(
    s: &mut Session,
    deferred: &AtomicBool,
    order: PlaceOrderOpts,
    error: SignError,
) {
    deferred.store(true, Ordering::Relaxed);
    s.command(Command::PlaceOrders {
        command: 600,
        orders: vec![order],
    });
    for _ in 0..100 {
        for request in s.collect() {
            assert_eq!(request.method, safe_cex_engine::Method::Get);
            s.answer(request);
        }
        if let Some(attempt) = s.signing.pop() {
            deferred.store(false, Ordering::Relaxed);
            s.e.handle(
                s.now,
                Event::Signed {
                    attempt,
                    result: Err(error),
                },
            );
            assert!(s.done(600).is_err());
            assert_eq!(
                s.failures[&600].outcome,
                Some(safe_cex_engine::Outcome::NotSent)
            );
            assert!(
                !s.requests
                    .iter()
                    .any(|r| r.method == safe_cex_engine::Method::Post)
            );
            return;
        }
        s.fire();
    }
    panic!("placement never reached deferred signing");
}

#[test]
fn deferred_signing_failure_releases_client_id_for_retry() {
    for error in [
        SignError::Refused,
        SignError::Unavailable,
        SignError::TimedOut,
        SignError::InvalidResult,
    ] {
        let (mut s, deferred) = deferred_session("DEFAULT", true);
        let mut order = opts("BTC-USD", OrderType::Limit, OrderSide::Buy, 1.0);
        order.client_order_id = Some("refused-client".into());
        refuse_placement(&mut s, &deferred, order.clone(), error);
        let request = s.place(601, order);
        assert_eq!(create_wire(&request).client_order_id, "refused-client");
        s.reply(
            request,
            200,
            r#"{"success":true,"success_response":{"order_id":"retry"}}"#,
        );
        assert!(s.done(601).is_ok());
    }
}

#[test]
fn deferred_signing_failure_does_not_block_cancel_all() {
    let (mut s, deferred) = deferred_session("DEFAULT", true);
    refuse_placement(
        &mut s,
        &deferred,
        opts("BTC-USD", OrderType::Limit, OrderSide::Buy, 1.0),
        SignError::Refused,
    );
    assert!(s.cancel_symbol(601).is_ok());
}

#[test]
fn deferred_signing_failure_releases_reduce_only_capacity() {
    let (mut s, deferred) = deferred_session("INTX", false);
    let mut order = opts("BTC-PERP-INTX", OrderType::Market, OrderSide::Sell, 2.0);
    order.reduce_only = Some(true);
    refuse_placement(&mut s, &deferred, order.clone(), SignError::Refused);
    let request = s.place(601, order);
    assert_eq!(
        create_wire(&request)
            .order_configuration
            .market_market_ioc
            .unwrap()
            .base_size,
        "2"
    );
}

#[test]
fn unsent_duplicate_client_does_not_release_an_older_unknown_placement() {
    let mut s = Session::new("DEFAULT", true).ready();
    let mut order = opts("BTC-USD", OrderType::Limit, OrderSide::Buy, 1.0);
    order.client_order_id = Some("unknown-client".into());
    let request = s.place(600, order.clone());
    s.e.handle(
        s.now,
        Event::HttpFailed {
            request: request.id,
            error: "response lost",
        },
    );
    assert!(s.done(600).is_err());
    assert_eq!(
        s.failures[&600].outcome,
        Some(safe_cex_engine::Outcome::Unknown)
    );
    s.advance(20_000.);
    s.command(Command::PlaceOrders {
        command: 601,
        orders: vec![order],
    });
    assert!(s.done(601).is_err());
    assert_eq!(
        s.failures[&601].outcome,
        Some(safe_cex_engine::Outcome::NotSent)
    );
    assert!(s.cancel_symbol(602).unwrap_err().contains("unresolved"));
    s.advance(11_000.);
    assert!(
        s.cancel_symbol(603).is_ok(),
        "a refused sibling must not restart Unknown reconciliation"
    );
    assert_eq!(
        s.requests
            .iter()
            .filter(|r| r.method == safe_cex_engine::Method::Post)
            .count(),
        1
    );
}

#[test]
fn ambiguous_placement_blocks_cancel_symbol_until_bounded_reconciliation() {
    let mut s = Session::new("DEFAULT", true).ready();
    let r = s.place(303, opts("BTC-USD", OrderType::Limit, OrderSide::Buy, 1.0));
    s.reply(r, 503, r#"{"error":"UNAVAILABLE","message":"try again"}"#);
    let error = s.done(303).unwrap_err();
    assert_eq!(
        error,
        "We couldn’t confirm this change. Check your open orders before trying again."
    );
    let diagnostic = s.failures[&303].venue_message.as_deref().unwrap();
    assert!(
        diagnostic.contains("didn’t confirm this change"),
        "{diagnostic}"
    );
    assert!(diagnostic.contains("try again"), "{diagnostic}");
    assert!(s.cancel_symbol(304).unwrap_err().contains("unresolved"));
    s.advance(31_000.0);
    assert!(s.cancel_symbol(305).is_ok());
}

#[test]
fn lost_placement_response_is_released_after_bounded_reconciliation() {
    let mut s = Session::new("DEFAULT", true).ready();
    let r = s.place(306, opts("BTC-USD", OrderType::Limit, OrderSide::Buy, 1.0));
    s.e.handle(
        s.now,
        Event::HttpFailed {
            request: r.id,
            error: "response lost",
        },
    );
    assert!(s.done(306).is_err());
    s.advance(10_000.0);
    assert!(s.cancel_symbol(307).unwrap_err().contains("unresolved"));
    s.advance(21_000.0);
    assert!(s.cancel_symbol(308).is_ok());
}

#[test]
fn rejected_placement_keeps_coinbase_message_and_reason() {
    let mut s = Session::new("DEFAULT", true).ready();
    let r = s.place(309, opts("BTC-USD", OrderType::Limit, OrderSide::Buy, 1.0));
    s.reply(
        r,
        200,
        r#"{"success":false,"failure_reason":"UNKNOWN_FAILURE_REASON","order_id":"","error_response":{"error":"INSUFFICIENT_FUND","message":"Insufficient balance in source account","error_details":"","preview_failure_reason":"PREVIEW_INSUFFICIENT_FUND","new_order_failure_reason":"UNKNOWN_FAILURE_REASON"}}"#,
    );
    assert_eq!(
        s.done(309).unwrap_err(),
        "Coinbase placement rejected: Insufficient balance in source account (INSUFFICIENT_FUND)"
    );
    // `success: false` is Coinbase's documented refusal.
    assert_eq!(
        s.outcomes,
        [(309, Some(safe_cex_engine::Outcome::Rejected))]
    );
    assert!(s.cancel_symbol(310).is_ok());
}

#[test]
fn protective_stop_and_take_profit_reserve_capacity_independently() {
    let mut s = Session::new("INTX", false).ready();
    let mut stop = opts("BTC-PERP-INTX", OrderType::StopLoss, OrderSide::Sell, 2.0);
    stop.reduce_only = Some(true);
    stop.trigger_price = Some(90.0);
    stop.price = Some(90.0);
    let r = s.place(311, stop.clone());
    s.reply(
        r,
        200,
        r#"{"success":true,"success_response":{"order_id":"sl"}}"#,
    );
    assert!(s.done(311).is_ok());
    let mut tp = opts("BTC-PERP-INTX", OrderType::Limit, OrderSide::Sell, 2.0);
    tp.reduce_only = Some(true);
    tp.price = Some(120.0);
    let r = s.place(312, tp.clone());
    s.reply(
        r,
        200,
        r#"{"success":true,"success_response":{"order_id":"tp"}}"#,
    );
    assert!(s.done(312).is_ok());
    tp.amount = 0.5;
    s.command(Command::PlaceOrders {
        command: 313,
        orders: vec![tp],
    });
    assert!(s.done(313).unwrap_err().contains("exceed"));
    stop.amount = 0.5;
    s.command(Command::PlaceOrders {
        command: 314,
        orders: vec![stop],
    });
    assert!(s.done(314).unwrap_err().contains("exceed"));
}

#[test]
fn reduce_only_close_is_not_blocked_by_a_resting_full_size_take_profit() {
    let mut s = Session::new("INTX", false).ready();
    let mut tp = opts("BTC-PERP-INTX", OrderType::Limit, OrderSide::Sell, 2.0);
    tp.reduce_only = Some(true);
    tp.price = Some(120.0);
    let r = s.place(330, tp);
    s.reply(
        r,
        200,
        r#"{"success":true,"success_response":{"order_id":"tp"}}"#,
    );
    assert!(s.done(330).is_ok());
    let mut half = opts("BTC-PERP-INTX", OrderType::Market, OrderSide::Sell, 1.5);
    half.reduce_only = Some(true);
    s.command(Command::PlaceOrders {
        command: 331,
        orders: vec![half.clone(), half],
    });
    assert!(s.done(331).unwrap_err().contains("exceed"));
    let mut close = opts("BTC-PERP-INTX", OrderType::Market, OrderSide::Sell, 2.0);
    close.reduce_only = Some(true);
    let r = s.place(332, close);
    assert!(
        create_wire(&r)
            .order_configuration
            .market_market_ioc
            .is_some()
    );
    assert!(
        s.warnings
            .iter()
            .any(|w| w.contains("reduce-only orders tp exceeding")),
        "{:?}",
        s.warnings
    );
    s.reply(
        r,
        200,
        r#"{"success":true,"success_response":{"order_id":"close"}}"#,
    );
    assert!(s.done(332).is_ok());
}

#[test]
fn explicit_limit_close_is_not_blocked_by_a_resting_full_size_take_profit() {
    let mut s = Session::new("INTX", false).ready();
    let mut tp = opts("BTC-PERP-INTX", OrderType::Limit, OrderSide::Sell, 2.0);
    tp.reduce_only = Some(true);
    tp.price = Some(120.0);
    let r = s.place(333, tp);
    s.reply(
        r,
        200,
        r#"{"success":true,"success_response":{"order_id":"tp"}}"#,
    );
    assert!(s.done(333).is_ok());
    let mut close = opts("BTC-PERP-INTX", OrderType::Limit, OrderSide::Sell, 2.0);
    close.close = Some(true);
    let r = s.place(334, close);
    s.reply(
        r,
        200,
        r#"{"success":true,"success_response":{"order_id":"close"}}"#,
    );
    assert!(s.done(334).is_ok());
}

#[test]
fn resting_full_size_limit_close_reserves_the_close_and_take_profit_pools() {
    let mut s = Session::new("INTX", false).ready();
    let mut close = opts("BTC-PERP-INTX", OrderType::Limit, OrderSide::Sell, 2.0);
    close.close = Some(true);
    close.price = Some(120.0);
    let r = s.place(336, close.clone());
    let client = create_wire(&r).client_order_id;
    s.reply(
        r,
        200,
        r#"{"success":true,"success_response":{"order_id":"limit-close"}}"#,
    );
    assert!(s.done(336).is_ok());
    s.message(0, "snapshot", &format!(r#"[{{"order_id":"limit-close","client_order_id":"{client}","product_id":"BTC-PERP-INTX","status":"OPEN","order_side":"SELL","order_type":"Limit","cumulative_quantity":"0","leaves_quantity":"2","limit_price":"120","avg_price":"0"}}]"#));
    assert_eq!(s.e.store().order("limit-close").unwrap().close, None);
    s.command(Command::PlaceOrders {
        command: 337,
        orders: vec![close],
    });
    assert!(s.done(337).unwrap_err().contains("exceed"));
    let mut tp = opts("BTC-PERP-INTX", OrderType::Limit, OrderSide::Sell, 0.5);
    tp.reduce_only = Some(true);
    s.command(Command::PlaceOrders {
        command: 338,
        orders: vec![tp],
    });
    assert!(s.done(338).unwrap_err().contains("exceed"));
}

#[test]
fn spot_reduce_only_sell_is_a_plain_sell() {
    let mut s = Session::new("DEFAULT", true).ready();
    let mut sell = opts("BTC-USD", OrderType::Limit, OrderSide::Sell, 1.0);
    sell.reduce_only = Some(true);
    let r = s.place(315, sell);
    assert_eq!(create_wire(&r).side, "SELL");
    s.reply(
        r,
        200,
        r#"{"success":true,"success_response":{"order_id":"spot-sell"}}"#,
    );
    assert!(s.done(315).is_ok());
    assert!(!s.e.store().order("spot-sell").unwrap().reduce_only);
}

#[test]
fn spot_reduce_only_or_close_buy_is_refused_unsent() {
    for close in [false, true] {
        let mut s = Session::new("DEFAULT", true).ready();
        let mut buy = opts("BTC-USD", OrderType::Limit, OrderSide::Buy, 1.0);
        buy.reduce_only = Some(!close);
        buy.close = Some(close);
        s.command(Command::PlaceOrders {
            command: 316,
            orders: vec![buy],
        });
        assert!(s.done(316).unwrap_err().contains("on a Spot buy"));
        assert_eq!(
            s.failures[&316].outcome,
            Some(safe_cex_engine::Outcome::NotSent)
        );
    }
}

const BRACKET_REST: &str = r#"{"order_id":"bracket-1","client_order_id":"site","product_id":"BTC-PERP-INTX","side":"SELL","status":"OPEN","order_type":"BRACKET","filled_size":"0","average_filled_price":"0","order_configuration":{"trigger_bracket_gtc":{"base_size":"1","limit_price":"120","stop_trigger_price":"90"}}}"#;

#[test]
fn external_bracket_order_neither_blocks_trading_nor_escapes_cancel_symbol() {
    let mut s = Session::new("INTX", false);
    s.open_orders = BRACKET_REST.into();
    let mut s = s.ready();
    assert!(s.e.store().orders().is_empty());
    let site = r#"{"order_id":"bracket-2","client_order_id":"","product_id":"BTC-PERP-INTX","status":"OPEN","order_side":"SELL","order_type":"Bracket","cumulative_quantity":"0","leaves_quantity":"1","limit_price":"120","stop_price":"90","avg_price":"0"}"#;
    let ours = r#"{"order_id":"ours","client_order_id":"mine","product_id":"BTC-PERP-INTX","status":"OPEN","order_side":"BUY","order_type":"Limit","cumulative_quantity":"0","leaves_quantity":"1","limit_price":"100","stop_price":"0","avg_price":"0"}"#;
    s.message(0, "snapshot", &format!("[{site},{ours}]"));
    assert!(s.e.store().order("ours").is_some());
    let r = s.place(
        316,
        opts("BTC-PERP-INTX", OrderType::Limit, OrderSide::Buy, 1.0),
    );
    s.reply(
        r,
        200,
        r#"{"success":true,"success_response":{"order_id":"placed"}}"#,
    );
    assert!(s.done(316).is_ok());
    s.command(Command::CancelSymbolOrders {
        command: 317,
        symbol: "BTC-PERP-INTX".into(),
    });
    let cancel = s.write();
    #[derive(Deserialize)]
    struct Cancel {
        order_ids: Vec<String>,
    }
    let body: Cancel = serde_json::from_str(cancel.body.as_deref().unwrap()).unwrap();
    assert_eq!(body.order_ids, vec!["bracket-2", "ours", "placed"]);
}

#[test]
fn rest_snapshot_with_external_bracket_still_loads_orders() {
    let mut s = Session::new("INTX", false);
    s.open_orders = format!(
        r#"{BRACKET_REST},{{"order_id":"ours","client_order_id":"mine","product_id":"BTC-PERP-INTX","side":"BUY","status":"OPEN","order_type":"LIMIT","filled_size":"0","average_filled_price":"0","order_configuration":{{"limit_limit_gtc":{{"base_size":"1","limit_price":"100"}}}}}}"#
    );
    let mut s = s.ready();
    assert!(s.e.store().order("ours").is_some());
    s.command(Command::CancelSymbolOrders {
        command: 318,
        symbol: "BTC-PERP-INTX".into(),
    });
    let cancel = s.write();
    assert!(cancel.body.as_deref().unwrap().contains("bracket-1"));
}

fn jwt_subject(request: &HttpRequest) -> String {
    let (_, auth) = request
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
        .unwrap();
    let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(
            auth.strip_prefix("Bearer ")
                .unwrap()
                .split('.')
                .nth(1)
                .unwrap(),
        )
        .unwrap();
    #[derive(Deserialize)]
    struct Claims {
        sub: String,
    }
    serde_json::from_slice::<Claims>(&claims).unwrap().sub
}

#[test]
fn saved_read_only_key_signs_reads_while_writes_keep_the_trading_key() {
    let read: safe_cex_engine::ReadCredentials = serde_json::from_str(&format!(
        r#"{{"key":"organizations/test/apiKeys/read","secret":"{}"}}"#,
        STANDARD.encode([9; 32])
    ))
    .unwrap();
    let mut s = Session::with_options(
        "DEFAULT",
        Options {
            key: "organizations/test/apiKeys/test".into(),
            secret: STANDARD.encode([7; 32]),
            spot_only: true,
            read_credentials: Some(read),
            ..Default::default()
        },
    )
    .ready();
    let r = s.place(319, opts("BTC-USD", OrderType::Limit, OrderSide::Buy, 1.0));
    assert_eq!(jwt_subject(&r), "organizations/test/apiKeys/test");
    s.reply(
        r,
        200,
        r#"{"success":true,"success_response":{"order_id":"signed"}}"#,
    );
    assert!(s.done(319).is_ok());
    let reads = s
        .requests
        .iter()
        .filter(|r| {
            r.method == safe_cex_engine::Method::Get
                && r.url.contains("/brokerage/")
                && !r.url.contains("/market/")
        })
        .collect::<Vec<_>>();
    assert!(reads.len() > 3);
    for read in reads {
        let catalogue = read.url.contains("/products");
        if catalogue
            || read.url.ends_with("/key_permissions") && jwt_subject(read).ends_with("/test")
        {
            assert!(jwt_subject(read).ends_with("/test"), "{}", read.url);
            assert_eq!(read.route, Some(safe_cex_engine::RequestRoute::Primary));
            continue;
        }
        assert_eq!(
            jwt_subject(read),
            "organizations/test/apiKeys/read",
            "{}",
            read.url
        );
        assert_eq!(read.route, Some(safe_cex_engine::RequestRoute::Secondary));
    }
}

fn read_key_session(read_portfolio: &'static str) -> Session {
    read_key_session_with(read_portfolio, |_| {})
}
fn read_key_session_with(
    read_portfolio: &'static str,
    setup: impl FnOnce(&mut Session),
) -> Session {
    let read: safe_cex_engine::ReadCredentials = serde_json::from_str(&format!(
        r#"{{"key":"organizations/test/apiKeys/read","secret":"{}"}}"#,
        STANDARD.encode([9; 32])
    ))
    .unwrap();
    let mut s = Session::with_options(
        "DEFAULT",
        Options {
            key: "organizations/test/apiKeys/test".into(),
            secret: STANDARD.encode([7; 32]),
            spot_only: true,
            read_credentials: Some(read),
            ..Default::default()
        },
    );
    s.read_portfolio = read_portfolio;
    setup(&mut s);
    s.ready()
}

#[test]
fn read_only_key_from_another_portfolio_is_refused_and_reads_use_the_trading_key() {
    let s = read_key_session("other-portfolio");
    let reads = s
        .requests
        .iter()
        .filter(|r| r.url.contains("/brokerage/") && !r.url.contains("/market/"))
        .skip(2)
        .collect::<Vec<_>>();
    assert!(reads.len() > 3);
    for read in reads {
        assert_eq!(
            jwt_subject(read),
            "organizations/test/apiKeys/test",
            "{}",
            read.url
        );
        assert_eq!(read.route, Some(safe_cex_engine::RequestRoute::Primary));
    }
    let mut s = s;
    s.e.handle(
        s.now,
        Event::Command(Command::FetchAccount { command: 991 }),
    );
    s.collect();
    assert!(
        s.results
            .contains(&(991, Ok(r#"{"userId":"portfolio-one"}"#.into())))
    );
}

#[test]
fn unresolved_derivative_placement_waits_for_a_later_position_read() {
    let mut s = Session::new("INTX", false).ready();
    let r = s.place(
        320,
        opts("BTC-PERP-INTX", OrderType::Market, OrderSide::Buy, 1.0),
    );
    s.e.handle(
        s.now,
        Event::HttpFailed {
            request: r.id,
            error: "response lost",
        },
    );
    assert!(s.done(320).is_err());
    s.failing_positions = true;
    s.advance(31_000.0);
    s.command(Command::CancelSymbolOrders {
        command: 321,
        symbol: "BTC-PERP-INTX".into(),
    });
    assert!(s.done(321).unwrap_err().contains("unresolved"));
    s.failing_positions = false;
    s.advance(6_000.0);
    s.command(Command::CancelSymbolOrders {
        command: 322,
        symbol: "BTC-PERP-INTX".into(),
    });
    assert!(s.done(322).is_ok());
}

#[test]
fn rejected_read_only_key_falls_back_without_deactivating_trading() {
    let mut s = read_key_session("portfolio-one");
    s.reject_read_key = true;
    let before = s.requests.len();
    s.advance(12_000.0);
    s.reject_read_key = false;
    let r = s.place(323, opts("BTC-USD", OrderType::Limit, OrderSide::Buy, 1.0));
    s.reply(
        r,
        200,
        r#"{"success":true,"success_response":{"order_id":"after-401"}}"#,
    );
    assert!(s.done(323).is_ok());
    let later = s.requests[before..]
        .iter()
        .filter(|r| {
            r.method == safe_cex_engine::Method::Get
                && r.url.contains("/brokerage/")
                && !r.url.contains("/market/")
        })
        .collect::<Vec<_>>();
    assert!(later.iter().any(|r| jwt_subject(r).ends_with("/test")
        && r.route == Some(safe_cex_engine::RequestRoute::Primary)));
}

#[test]
fn transient_key_permission_failure_retries_before_refusing_the_read_key() {
    let s = read_key_session_with("portfolio-one", |s| s.key_permission_failures = 1);
    let last = s
        .requests
        .iter()
        .rev()
        .find(|r| r.method == safe_cex_engine::Method::Get && r.url.contains("/portfolios/"))
        .unwrap();
    assert!(jwt_subject(last).ends_with("/read"));
}

#[test]
fn cancelled_foreign_orders_are_not_cancelled_again() {
    let mut s = Session::new("INTX", false);
    s.open_orders = BRACKET_REST.into();
    let mut s = s.ready();
    s.command(Command::CancelSymbolOrders {
        command: 324,
        symbol: "BTC-PERP-INTX".into(),
    });
    let cancel = s.write();
    s.reply(
        cancel,
        200,
        r#"{"results":[{"order_id":"bracket-1","success":true}]}"#,
    );
    assert!(s.done(324).is_ok());
    s.command(Command::CancelSymbolOrders {
        command: 325,
        symbol: "BTC-PERP-INTX".into(),
    });
    assert!(s.done(325).is_ok());
}

#[test]
fn concurrent_read_key_rejections_never_deactivate_the_account() {
    let mut s = read_key_session("portfolio-one");
    let mut held = vec![];
    for _ in 0..50 {
        for r in s.collect() {
            if r.method == safe_cex_engine::Method::Get
                && r.url.contains("/brokerage/")
                && !r.url.contains("/market/")
                && !r.url.contains("/products")
                && jwt_subject(&r).ends_with("/read")
            {
                held.push(r);
            } else {
                s.answer(r);
            }
        }
        if held.len() >= 2 {
            break;
        }
        s.fire();
    }
    assert!(held.len() >= 2);
    for r in held {
        s.reply(r, 401, r#"{"error":"UNAUTHENTICATED"}"#);
    }
    s.collect();
    assert!(!s.deactivated);
    let r = s.place(327, opts("BTC-USD", OrderType::Limit, OrderSide::Buy, 1.0));
    s.reply(
        r,
        200,
        r#"{"success":true,"success_response":{"order_id":"still-active"}}"#,
    );
    assert!(s.done(327).is_ok());
}

#[test]
fn read_key_refused_portfolios_falls_back_to_the_trading_key() {
    for status in [403, 404] {
        let mut s =
            read_key_session_with("portfolio-one", |s| s.read_portfolios_status = Some(status));
        s.collect();
        assert!(!s.deactivated, "HTTP {status}");
        s.e.handle(
            s.now,
            Event::Command(Command::FetchAccount { command: 992 }),
        );
        s.collect();
        assert!(
            s.results
                .contains(&(992, Ok(r#"{"userId":"portfolio-one"}"#.into()))),
            "HTTP {status}"
        );
        let listed = s
            .requests
            .iter()
            .filter(|r| r.url.ends_with("/portfolios"))
            .map(jwt_subject)
            .collect::<Vec<_>>();
        assert_eq!(
            listed,
            [
                "organizations/test/apiKeys/read",
                "organizations/test/apiKeys/test"
            ]
        );
        let r = s.place(335, opts("BTC-USD", OrderType::Limit, OrderSide::Buy, 1.0));
        s.reply(
            r,
            200,
            r#"{"success":true,"success_response":{"order_id":"after-403"}}"#,
        );
        assert!(s.done(335).is_ok());
    }
}

#[test]
fn transient_then_mismatched_key_check_still_discovers_the_portfolio() {
    let mut s = read_key_session_with("other-portfolio", |s| s.key_permission_failures = 2);
    let portfolios = s
        .requests
        .iter()
        .filter(|r| r.url.ends_with("/portfolios"))
        .count();
    assert_eq!(portfolios, 1);
    s.collect();
    assert!(!s.deactivated);
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn hosted_budget_trade_refusal_keeps_typed_rate_limit() {
    let mut s = Session::new("DEFAULT", true).ready();
    s.command(Command::PlaceOrders {
        command: 501,
        orders: vec![opts("BTC-USD", OrderType::Limit, OrderSide::Buy, 1.)],
    });
    let request = s.write();
    assert_eq!(
        s.e.legacy_http_budget_class(request.id, &request.url),
        safe_cex_engine::request_budget::RequestClass::OrderWrite
    );
    assert_eq!(s.e.http_write_commands(request.id), [501]);
    s.e.legacy_http_budget_refused(s.now, request.id, "Allowance reached. Try again shortly.");
    assert!(s.done(501).is_err());
    assert_eq!(
        s.failures[&501].kind,
        Some(safe_cex_engine::ErrorKind::RateLimited)
    );
    assert_eq!(
        s.failures[&501].outcome,
        Some(safe_cex_engine::Outcome::NotSent)
    );
}

fn stop_scope(s: &Session, id: &str) -> Option<StopScope> {
    s.e.store().order(id).unwrap().extra.as_ref()?.stop_scope
}

/// Coinbase has no native reduce-only, and its rows name the client ID as parent: the ID we mint
/// must keep reduce-only through updates and reloads, and mark the stop as the position's (TEAL-955).
#[test]
fn reduce_only_stop_keeps_reduce_only_and_reads_standalone_after_an_update() {
    let mut s = Session::new("CFM", false).ready();
    let mut stop = opts("BTC-CDE", OrderType::StopLoss, OrderSide::Buy, 2.0);
    stop.reduce_only = Some(true);
    stop.trigger_price = Some(110.0);
    stop.price = Some(110.0);
    let r = s.place(601, stop);
    assert!(!r.body.as_ref().unwrap().contains("reduce_only"));
    let client = create_wire(&r).client_order_id;
    assert!(client.starts_with("tealstreet-ro-"), "{client}");
    s.reply(
        r,
        200,
        r#"{"success":true,"success_response":{"order_id":"auto-sl"}}"#,
    );
    assert!(s.done(601).is_ok());
    assert!(s.e.store().order("auto-sl").unwrap().reduce_only);
    assert_eq!(stop_scope(&s, "auto-sl"), Some(StopScope::Standalone));
    s.message(
        1,
        "update",
        &format!(
            r#"[{{"order_id":"auto-sl","client_order_id":"{client}","product_id":"BTC-CDE","status":"OPEN","order_side":"BUY","order_type":"STOP_LIMIT","cumulative_quantity":"0","leaves_quantity":"2","limit_price":"111.1","stop_price":"110","avg_price":"0"}}]"#
        ),
    );
    let order = s.e.store().order("auto-sl").unwrap();
    assert!(order.reduce_only);
    assert_eq!(order.parent_id.as_deref(), Some(client.as_str()));
    assert_eq!(stop_scope(&s, "auto-sl"), Some(StopScope::Standalone));
}

#[test]
fn reloaded_rows_keep_reduce_only_only_for_our_reduce_only_ids() {
    let row = |id: &str, client: &str, kind: &str, config: &str| {
        format!(
            r#"{{"order_id":"{id}","client_order_id":"{client}","product_id":"BTC-CDE","side":"BUY","status":"OPEN","order_type":"{kind}","filled_size":"0","average_filled_price":"0","order_configuration":{config}}}"#
        )
    };
    let stop = r#"{"stop_limit_stop_limit_gtc":{"base_size":"2","limit_price":"111.1","stop_price":"110","stop_direction":"STOP_DIRECTION_STOP_UP"}}"#;
    let limit = r#"{"limit_limit_gtc":{"base_size":"1","limit_price":"80"}}"#;
    let mut s = Session::new("CFM", false);
    s.open_orders = [
        row("ours", "tealstreet-ro-0123", "STOP_LIMIT", stop),
        row("ours-limit", "tealstreet-ro-4567", "LIMIT", limit),
        row("site", "0e9c1d2a", "STOP_LIMIT", stop),
        row("plain", "tealstreet-89ab", "STOP_LIMIT", stop),
    ]
    .join(",");
    let s = s.ready();
    let reduce = |id: &str| s.e.store().order(id).unwrap().reduce_only;
    assert!(reduce("ours"));
    assert_eq!(stop_scope(&s, "ours"), Some(StopScope::Standalone));
    assert!(reduce("ours-limit"));
    assert_eq!(stop_scope(&s, "ours-limit"), None);
    for id in ["site", "plain"] {
        assert!(!reduce(id), "{id}");
        assert_eq!(stop_scope(&s, id), None, "{id}");
        assert!(s.e.store().order(id).unwrap().parent_id.is_some(), "{id}");
    }
}

#[test]
fn reduce_only_ids_stay_ours_and_spot_never_mints_one() {
    let mut s = Session::new("CFM", false).ready();
    let mut forged = opts("BTC-CDE", OrderType::Limit, OrderSide::Buy, 1.0);
    forged.client_order_id = Some("tealstreet-ro-caller".into());
    s.command(Command::PlaceOrders {
        command: 602,
        orders: vec![forged],
    });
    assert!(s.done(602).is_err());
    assert_eq!(
        s.failures[&602].outcome,
        Some(safe_cex_engine::Outcome::NotSent)
    );
    let mut s = Session::new("DEFAULT", true).ready();
    let mut sell = opts("BTC-USD", OrderType::Limit, OrderSide::Sell, 1.0);
    sell.reduce_only = Some(true);
    let r = s.place(603, sell.clone());
    let client = create_wire(&r).client_order_id;
    assert!(!client.starts_with("tealstreet-ro-"), "{client}");
    s.reply(
        r,
        200,
        r#"{"success":true,"success_response":{"order_id":"spot-plain"}}"#,
    );
    assert!(s.done(603).is_ok());
    // the SDK mints the prefix from intent alone; on spot it stays a plain order
    sell.client_order_id = Some("tealstreet-ro-sdk".into());
    let r = s.place(604, sell);
    assert_eq!(create_wire(&r).client_order_id, "tealstreet-ro-sdk");
    s.reply(
        r,
        200,
        r#"{"success":true,"success_response":{"order_id":"spot-ro"}}"#,
    );
    assert!(s.done(604).is_ok());
    assert!(!s.e.store().order("spot-ro").unwrap().reduce_only);
    assert_eq!(stop_scope(&s, "spot-ro"), None);
}

/// A short of 2 contracts with a full-size stop resting on it, as Auto SL places one: the resident's
/// `stop_order` and the web's `createStopLossOrder` both send these fields.
fn auto_stop(price: f64, amount: f64) -> PlaceOrderOpts {
    let mut stop = opts("BTC-CDE", OrderType::StopLoss, OrderSide::Buy, amount);
    stop.reduce_only = Some(true);
    stop.trigger_price = Some(price);
    stop.price = Some(price);
    stop.time_in_force = Some(TimeInForce::GoodTillCancel);
    stop
}

fn with_resting_auto_stop() -> Session {
    let mut s = Session::new("CFM", false).ready();
    let r = s.place(1122, auto_stop(110.0, 2.0));
    s.reply(
        r,
        200,
        r#"{"success":true,"success_response":{"order_id":"old-stop"}}"#,
    );
    assert!(s.done(1122).is_ok());
    s
}

// TEAL-1122: Coinbase is never asked. The request has no reduce-only field, so only this engine refuses.
#[test]
fn a_new_stop_is_refused_beside_a_full_size_one_it_does_not_name() {
    for amount in [2.0, 1.0] {
        let mut s = with_resting_auto_stop();
        s.command(Command::PlaceOrders {
            command: 1123,
            orders: vec![auto_stop(105.0, amount)],
        });
        let refused = s.done(1123).unwrap_err();
        assert!(refused.contains("exceed observed unreserved"), "{refused}");
    }
}

fn replacing(id: &str, price: f64, amount: f64) -> PlaceOrderOpts {
    let mut stop = auto_stop(price, amount);
    stop.replaces_order_id = Some(id.into());
    stop
}

#[test]
fn a_new_stop_that_names_the_one_it_replaces_is_sent_at_full_size() {
    for amount in [2.0, 1.0] {
        let mut s = with_resting_auto_stop();
        let r = s.place(1123, replacing("old-stop", 105.0, amount));
        assert!(!r.body.as_ref().unwrap().contains("old-stop"));
        s.reply(
            r,
            200,
            r#"{"success":true,"success_response":{"order_id":"new-stop"}}"#,
        );
        assert!(s.done(1123).is_ok());
        // both rest until the caller's cancel lands, and the next one names only the new stop
        s.command(Command::PlaceOrders {
            command: 1124,
            orders: vec![replacing("new-stop", 104.0, 2.0)],
        });
        assert!(s.done(1124).unwrap_err().contains("exceed"));
    }
}

#[test]
fn a_replacement_never_exceeds_the_position_or_the_other_stops() {
    let mut s = with_resting_auto_stop();
    s.command(Command::PlaceOrders {
        command: 1123,
        orders: vec![replacing("old-stop", 105.0, 3.0)],
    });
    assert!(s.done(1123).unwrap_err().contains("exceed"));
    // two replacements of one stop, together or queued, take its size once
    s.command(Command::PlaceOrders {
        command: 1124,
        orders: vec![
            replacing("old-stop", 105.0, 2.0),
            replacing("old-stop", 104.0, 2.0),
        ],
    });
    assert!(s.done(1124).unwrap_err().contains("exceed"));
    let first = s.place(1125, replacing("old-stop", 105.0, 2.0));
    s.command(Command::PlaceOrders {
        command: 1126,
        orders: vec![replacing("old-stop", 104.0, 2.0)],
    });
    assert!(s.done(1126).unwrap_err().contains("exceed"));
    s.reply(
        first,
        200,
        r#"{"success":true,"success_response":{"order_id":"new-stop"}}"#,
    );
    assert!(s.done(1125).is_ok());
}

#[test]
fn a_batch_that_replaces_two_stops_is_refused_before_anything_is_sent() {
    let mut s = Session::new("CFM", false).ready();
    for (command, id) in [(1122, "stop-a"), (1123, "stop-b")] {
        let r = s.place(command, auto_stop(110.0, 1.0));
        let reply = format!(r#"{{"success":true,"success_response":{{"order_id":"{id}"}}}}"#);
        s.reply(r, 200, &reply);
        assert!(s.done(command).is_ok());
    }
    s.command(Command::PlaceOrders {
        command: 1124,
        orders: vec![
            replacing("stop-a", 105.0, 1.0),
            replacing("stop-b", 104.0, 1.0),
        ],
    });
    let refused = s.done(1124).unwrap_err();
    assert!(refused.contains("only one resting stop"), "{refused}");
    // one at a time, each is accepted
    let r = s.place(1125, replacing("stop-a", 105.0, 1.0));
    s.reply(
        r,
        200,
        r#"{"success":true,"success_response":{"order_id":"new-a"}}"#,
    );
    assert!(s.done(1125).is_ok());
}

#[test]
fn a_name_that_is_not_a_resting_stop_of_that_side_gets_the_normal_refusal() {
    let mut s = with_resting_auto_stop();
    let mut take_profit = opts("BTC-CDE", OrderType::Limit, OrderSide::Buy, 2.0);
    take_profit.reduce_only = Some(true);
    take_profit.price = Some(80.0);
    let r = s.place(1123, take_profit.clone());
    s.reply(
        r,
        200,
        r#"{"success":true,"success_response":{"order_id":"take-profit"}}"#,
    );
    assert!(s.done(1123).is_ok());
    for (command, name) in [(1124, "unknown"), (1125, "take-profit"), (1126, "")] {
        s.command(Command::PlaceOrders {
            command,
            orders: vec![replacing(name, 105.0, 2.0)],
        });
        let refused = s.done(command).unwrap_err();
        assert!(refused.contains("exceed observed unreserved"), "{refused}");
    }
    // only a stop is replaced this way
    take_profit.replaces_order_id = Some("take-profit".into());
    s.command(Command::PlaceOrders {
        command: 1127,
        orders: vec![take_profit],
    });
    assert!(s.done(1127).unwrap_err().contains("exceed"));
}

/// TEAL-1219: the user reads why, and nothing has been sent.
#[test]
fn more_orders_than_coinbase_takes_are_refused_with_the_reason_before_any_request() {
    let mut s = Session::new("DEFAULT", true).ready();
    s.collect();
    s.command(Command::PlaceOrders {
        command: 77,
        orders: vec![opts("BTC-USD", OrderType::Limit, OrderSide::Buy, 1.); 101],
    });
    assert!(s.collect().is_empty());
    let failure = &s.failures[&77];
    assert_eq!(failure.outcome, Some(safe_cex_engine::Outcome::NotSent));
    assert_eq!(
        failure.message,
        "Up to 100 Coinbase orders can go at once and this needs 101. Use fewer orders."
    );
}

/// Answers reads until `done`; the requests for the open orders list seen meanwhile.
fn lists_until(s: &mut Session, done: impl Fn(&Session) -> bool) -> usize {
    let mut lists = 0;
    for _ in 0..200 {
        if done(s) {
            return lists;
        }
        let reads = s.collect();
        for r in &reads {
            lists += usize::from(r.url.contains("order_status=OPEN"));
        }
        let idle = reads.is_empty();
        for r in reads {
            s.answer(r);
        }
        if idle {
            s.fire();
        }
    }
    panic!("the list never came")
}

// TEAL-1122: this engine lists an order as its placement is accepted, so a host needs to know when the exchange did
#[test]
fn a_host_learns_when_the_list_that_shows_its_new_stop_was_asked_for() {
    let mut s = with_resting_auto_stop();
    let placed = s.now;
    assert!(s.e.store().order("old-stop").is_some(), "its own row");
    assert!(
        s.e.store()
            .account_orders_listed_at()
            .is_none_or(|asked| asked < placed)
    );
    s.open_orders = r#"{"order_id":"old-stop","client_order_id":"tealstreet-ro-1","product_id":"BTC-CDE","side":"BUY","status":"OPEN","filled_size":"0","order_type":"STOP_LIMIT","order_configuration":{"stop_limit_stop_limit_gtc":{"base_size":"2","limit_price":"111.1","stop_price":"110"}}}"#.into();
    s.now += 1_000.0;
    let asked = s.now;
    s.command(Command::Venue {
        command: 1130,
        action: safe_cex_engine::VenueAction::RefreshOrders { symbols: None },
    });
    assert!(s.done(1130).is_ok(), "answered before the list is read");
    lists_until(&mut s, |s| {
        s.e.store()
            .account_orders_listed_at()
            .is_some_and(|at| at >= asked)
    });
    assert!(s.e.store().order("old-stop").is_some());
    // one it does not list is gone from the store by then
    s.open_orders.clear();
    s.now += 1_000.0;
    let asked = s.now;
    s.command(Command::Venue {
        command: 1131,
        action: safe_cex_engine::VenueAction::RefreshOrders { symbols: None },
    });
    lists_until(&mut s, |s| {
        s.e.store()
            .account_orders_listed_at()
            .is_some_and(|at| at >= asked)
    });
    assert!(s.e.store().order("old-stop").is_none());
}

// TEAL-1122: what a list leaves out is taken as gone, so a row it skipped must not be one of ours that nobody holds
#[test]
fn a_skipped_row_keeps_a_list_from_counting_only_where_it_may_be_ours() {
    let row = |id: &str, client: &str, product: &str, configuration: &str| {
        format!(
            r#"{{"order_id":"{id}","client_order_id":"{client}","product_id":"{product}","side":"BUY","status":"OPEN","filled_size":"0","order_type":"STOP_LIMIT","order_configuration":{{{configuration}}}}}"#
        )
    };
    let bracket =
        r#""trigger_bracket_gtc":{"base_size":"1","limit_price":"90","stop_trigger_price":"120"}"#;
    let stop =
        r#""stop_limit_stop_limit_gtc":{"base_size":"2","limit_price":"111.1","stop_price":"110"}"#;
    let bad_stop =
        r#""stop_limit_stop_limit_gtc":{"base_size":"2","limit_price":"111.1","stop_price":"x"}"#;
    let last_pages = |s: &Session| {
        let last = |r: &&HttpRequest| {
            r.url.contains("order_status=EDIT_QUEUED") && !r.url.contains("=FUTURE")
        };
        s.requests.iter().filter(last).count()
    };
    let known = row("old-stop", "tealstreet-ro-1", "BTC-CDE", stop);
    for (skipped, counts) in [
        // the trader's: a bracket, and an order on a product this engine does not list
        (row("theirs", "made-on-coinbase", "BTC-CDE", bracket), true),
        (row("theirs", "made-on-coinbase", "OLD-CDE", stop), true),
        // ours, by its id or as a kind this SDK places, and in no store
        (row("lost", "tealstreet-ro-2", "BTC-CDE", bracket), false),
        (row("lost", "tealstreet-ro-2", "OLD-CDE", stop), false),
        (row("lost", "a-callers-own", "BTC-CDE", bad_stop), false),
        // no id: it could be any order
        (row("", "", "BTC-CDE", bracket), false),
    ] {
        let mut s = with_resting_auto_stop();
        s.now += 1_000.0;
        let asked = s.now;
        s.open_orders = format!("{known},{skipped}");
        let before = last_pages(&s);
        s.command(Command::Venue {
            command: 1132,
            action: safe_cex_engine::VenueAction::RefreshOrders { symbols: None },
        });
        // its last page is spot's EDIT_QUEUED one
        lists_until(&mut s, |s| last_pages(s) > before);
        let listed = s.e.store().account_orders_listed_at();
        assert_eq!(listed.is_some_and(|at| at >= asked), counts, "{skipped}");
        assert!(s.e.store().order("old-stop").is_some());
    }
}

#[test]
fn our_own_row_that_a_list_skips_is_still_there() {
    let mut s = with_resting_auto_stop();
    s.now += 1_000.0;
    let asked = s.now;
    s.open_orders = r#"{"order_id":"old-stop","client_order_id":"tealstreet-ro-1","product_id":"BTC-CDE","side":"BUY","status":"OPEN","filled_size":"0","order_type":"STOP_LIMIT","order_configuration":{"stop_limit_stop_limit_gtc":{"base_size":"2","limit_price":"111.1","stop_price":"x"}}}"#.into();
    s.command(Command::Venue {
        command: 1133,
        action: safe_cex_engine::VenueAction::RefreshOrders { symbols: None },
    });
    lists_until(&mut s, |s| {
        s.e.store()
            .account_orders_listed_at()
            .is_some_and(|at| at >= asked)
    });
    assert!(s.e.store().order("old-stop").is_some());
}

// TEAL-1122: a whole list is ten reads or more, so one begun before a stop was accepted is not waited for
#[test]
fn an_older_list_read_gives_way_to_a_hosts_ask_once() {
    let mut s = with_resting_auto_stop();
    let refresh = |s: &mut Session, command| {
        s.command(Command::Venue {
            command,
            action: safe_cex_engine::VenueAction::RefreshOrders { symbols: None },
        });
    };
    let first_page =
        |r: &HttpRequest| r.url.contains("order_status=PENDING") && r.url.contains("=FUTURE");
    let begun = |s: &mut Session| loop {
        let mut reads = s.collect();
        if let Some(at) = reads.iter().position(first_page) {
            let page = reads.remove(at);
            for r in reads {
                s.answer(r);
            }
            return page;
        }
        if reads.is_empty() {
            s.fire();
        }
        for r in reads {
            s.answer(r);
        }
    };
    let older = begun(&mut s);
    s.now += 10.0;
    let asked = s.now;
    refresh(&mut s, 1140);
    s.answer(older);
    // the next page asked for is the first of a new list, and a second ask waits for that one
    let mut next = Vec::new();
    while next.is_empty() {
        for r in s.collect() {
            if r.url.contains("/orders/historical/batch") {
                next.push(r);
            } else {
                s.answer(r);
            }
        }
        if next.is_empty() {
            s.fire();
        }
    }
    assert!(first_page(&next[0]), "{}", next[0].url);
    refresh(&mut s, 1141);
    s.answer(next.remove(0));
    let listed = |s: &Session| {
        s.e.store()
            .account_orders_listed_at()
            .is_some_and(|at| at >= asked)
    };
    assert_eq!(
        lists_until(&mut s, listed),
        2,
        "its own futures and spot pages, and no list after it"
    );
}

/// An order the exchange has and our list lacks (TEAL-1215).
#[test]
fn a_cancel_all_asks_the_exchange_what_is_open() {
    use safe_cex_engine::test_support::cancel_all_with_an_empty_list;
    let mut s = Session::new("DEFAULT", true).ready();
    cancel_all_with_an_empty_list(&mut s.e, s.now, "BTC-USD", |_| None)
        .asks_the_exchange("orders/historical/batch");
}

/// What the extra look costs when the exchange's list shows nothing either (TEAL-1215).
#[test]
fn a_cancel_all_is_done_once_the_exchange_lists_nothing() {
    use safe_cex_engine::test_support::cancel_all_with_an_empty_list;
    let mut s = Session::new("DEFAULT", true).ready();
    cancel_all_with_an_empty_list(&mut s.e, s.now, "BTC-USD", |r| {
        r.url
            .contains("orders/historical/batch")
            .then(|| r#"{"orders":[],"has_next":false,"cursor":""}"#.to_owned())
    })
    .is_done_within(20.);
}

/// An order the exchange accepted and no list shows yet: a list without it doesn't make it done (TEAL-1215).
#[test]
fn a_cancel_all_never_calls_an_unlisted_order_done() {
    use safe_cex_engine::test_support::cancel_all_beside_an_unlisted_order;
    let mut s = Session::new("DEFAULT", true).ready();
    cancel_all_beside_an_unlisted_order(
        &mut s.e,
        s.now,
        Vec::new(),
        "BTC-USD",
        "9001000001",
        |r| {
            r.url
                .contains("orders/historical/batch")
                .then(|| r#"{"orders":[],"has_next":false,"cursor":""}"#.to_owned())
        },
    )
    .cancels_by_id_first("9001000001");
}
