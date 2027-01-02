// Rule 5 (Sam, 2026-11-20): display wording only; outcome and no-retry checks stay.
#[path = "trading/filled_part_stop.rs"]
mod filled_part_stop;
#[path = "trading/stop_first.rs"]
mod stop_first;
mod support;
#[path = "trading/unknown_hook.rs"]
mod unknown_hook;
use safe_cex_crypto::signer::{
    LocalExtra, LocalExtras, LocalIdentity, LocalSetup, LocalSigner, Secret,
};
use safe_cex_engine::model::PlaceOrderOpts;
use safe_cex_engine::signing::{
    Algorithm, Capability, CredentialSetupPolicy, ExtraFieldPolicy, ExtraKey, ExtraKeyPolicy,
    Identities, IdentitySetupPolicy, KeyEncoding, KeyRef, Operation, SignError, SignFuture,
    SignRequest, SignResult, Signer,
};
use safe_cex_engine::{
    Action, Command, Event, HttpRequest, Notice, Response, SocketChannel, SocketId,
};
use safe_cex_venue_apexomni::{ApexOmni, Options};
use std::collections::HashMap;
use std::sync::Arc;

use support::*;

const NOW: f64 = 1_700_000_000_123.0;
struct TestEngine {
    inner: support::TestEngine,
    now: f64,
    /// Order lists `next_write` passed over, still unanswered.
    lists: Vec<HttpRequest>,
}
impl std::ops::Deref for TestEngine {
    type Target = support::TestEngine;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}
impl std::ops::DerefMut for TestEngine {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}
impl TestEngine {
    /// Managed HTTP released at the latest event time; legacy actions pass through.
    fn drain_actions(&mut self) -> std::vec::IntoIter<Action> {
        safe_cex_engine::test_support::prepared_actions(&mut self.inner, self.now).into_iter()
    }
    fn handle(&mut self, now: f64, event: Event<'_>) {
        self.now = now;
        self.inner.handle(now, event);
    }
}
fn actions(e: &mut TestEngine) -> Vec<Action> {
    safe_cex_engine::test_support::prepared_actions(&mut e.inner, e.now)
}
fn requests(e: &mut TestEngine) -> Vec<HttpRequest> {
    http(actions(e))
}
fn response(e: &mut TestEngine, request: &HttpRequest, now: f64, body: &str) {
    e.handle(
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
}
fn response_status(e: &mut TestEngine, request: &HttpRequest, now: f64, status: u16) {
    e.handle(
        now,
        Event::HttpResponse {
            request: request.id,
            response: Response {
                status,
                headers: "",
                body: "",
            },
        },
    );
}
fn ws(e: &mut TestEngine, socket: SocketId, now: f64, text: &str) {
    e.handle(now, Event::WsMessage { socket, text });
}

fn ready() -> TestEngine {
    ready_with_socket().0
}
fn ready_with_socket() -> (TestEngine, SocketId) {
    ready_with_provider(false)
}
fn ready_with_provider(hmac_only: bool) -> (TestEngine, SocketId) {
    ready_with_provider_mode(hmac_only, false)
}
fn ready_with_provider_mode(hmac_only: bool, remote: bool) -> (TestEngine, SocketId) {
    ready_with_signer(hmac_only, |provider| {
        if remote {
            Arc::new(DelegatedHmac(provider))
        } else {
            provider
        }
    })
}
fn ready_with_signer(
    hmac_only: bool,
    wrap: impl FnOnce(Arc<dyn Signer>) -> Arc<dyn Signer>,
) -> (TestEngine, SocketId) {
    let (provider, identities) = write_provider(hmac_only);
    let provider = wrap(provider);
    let inner = safe_cex_engine::test_support::seeded_engine(ApexOmni::new(Options {
        identity: identities.primary.clone(),
        ..Options::default()
    }));
    let mut e = TestEngine {
        inner,
        now: NOW,
        lists: Vec::new(),
    };
    e.set_identities(identities).unwrap();
    e.set_signer(Some(provider)).unwrap();
    e.start(NOW);
    let symbols = requests(&mut e).remove(0);
    response(&mut e, &symbols, NOW + 1.0, MARKETS);
    let mut socket = None;
    let reads = e
        .drain_actions()
        .filter_map(|action| match action {
            Action::Http(request) => Some(request),
            Action::WsConnect {
                socket: id,
                channel: Some(SocketChannel::Private),
                ..
            } => {
                socket = Some(id);
                None
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    e.handle(
        NOW + 1.0,
        Event::WsOpened {
            socket: socket.unwrap(),
        },
    );
    e.drain_actions().for_each(drop);
    for request in reads {
        response(
            &mut e,
            &request,
            NOW + 2.0,
            if request.url.ends_with("/v3/account") {
                r#"{"code":0,"data":{"id":"611779989544632629","positions":[],"contractAccount":{"makerFeeRate":"0.0002","takerFeeRate":"0.0005"}}}"#
            } else {
                r#"{"code":0,"data":[]}"#
            },
        );
    }
    for request in requests(&mut e) {
        response(
            &mut e,
            &request,
            NOW + 3.0,
            r#"{"code":0,"data":{"totalEquityValue":"1000","initialMargin":"0","maintenanceMargin":"0"}}"#,
        );
    }
    e.store_mut().update_ticker("BTCUSDT", |t| {
        t.last = 60000.0;
        t.mark = 60000.0;
        t.index = 60000.0;
    });
    e.drain_actions().for_each(drop);
    (e, socket.unwrap())
}
fn order(extra: serde_json::Value) -> PlaceOrderOpts {
    let mut base = serde_json::json!({"symbol":"BTCUSDT","type":"limit","side":"buy","amount":0.001,"price":60000});
    for (key, value) in extra.as_object().unwrap() {
        base[key] = value.clone();
    }
    serde_json::from_value(base).unwrap()
}
fn place(e: &mut TestEngine, orders: Vec<PlaceOrderOpts>) -> Vec<Action> {
    place_with_id(e, 42, orders)
}
fn place_with_id(
    e: &mut TestEngine,
    command: safe_cex_engine::CommandId,
    orders: Vec<PlaceOrderOpts>,
) -> Vec<Action> {
    e.handle(
        NOW + 10.0,
        Event::Command(Command::PlaceOrders { command, orders }),
    );
    actions(e)
}
/// Requests other than the engine-owned reconcile read an Unknown write starts
/// at once (the uncertain-placement fence opt-in); its own control pins that read.
fn without_reconcile_read(requests: Vec<HttpRequest>) -> Vec<HttpRequest> {
    requests
        .into_iter()
        .filter(|r| !r.url.ends_with("/v3/open-orders"))
        .collect()
}
fn http(actions: Vec<Action>) -> Vec<HttpRequest> {
    actions
        .into_iter()
        .filter_map(|a| {
            if let Action::Http(r) = a {
                Some(r)
            } else {
                None
            }
        })
        .collect()
}
fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = vec![];
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            out.push(u8::from_str_radix(&text[i + 1..i + 3], 16).unwrap());
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap()
}
fn form(request: &HttpRequest) -> HashMap<String, String> {
    request
        .body
        .as_ref()
        .unwrap()
        .split('&')
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap();
            (decode(k), decode(v))
        })
        .collect()
}

#[test]
fn caller_id_is_verbatim_in_both_wire_fields_and_changes_signature() {
    let mut e = ready();
    let r = http(place(
        &mut e,
        vec![order(serde_json::json!({"clientOrderId":"caller-01/+é"}))],
    ))
    .remove(0);
    let p = form(&r);
    assert_eq!(p["clientId"], "caller-01/+é");
    assert_eq!(p["clientOrderId"], p["clientId"]);
    assert_eq!(p["symbol"], "BTC-USDT");
    assert_eq!(p["brokerId"], "6587");
    assert_eq!(p["size"], "0.001");
    assert_eq!(p["limitFee"], "0.030000");
    assert_eq!(p["signature"].len(), 128);
    assert!(!p.contains_key("reduceOnly"));
}

#[test]
fn batch_caller_id_preflight_rejects_before_any_first_write() {
    for bad in [
        serde_json::json!({"clientOrderId":""}),
        serde_json::json!({"clientOrderId":"has space"}),
        serde_json::json!({"clientOrderId":"same","stopLoss":58000}),
        serde_json::json!({"clientOrderId":"same","amount":1001}),
        serde_json::json!({"clientOrderId":"same","type":"stop_market","triggerPrice":58000}),
    ] {
        let mut e = ready();
        let actions = place(&mut e, vec![order(serde_json::json!({})), order(bad)]);
        assert!(!actions.iter().any(|a| matches!(a, Action::Http(_))));
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 42, .. })))
        );
    }
    let mut e = ready();
    let actions = place(
        &mut e,
        vec![
            order(serde_json::json!({"clientOrderId":"same"})),
            order(serde_json::json!({"clientOrderId":"same"})),
        ],
    );
    assert!(http(actions).is_empty());
}

#[test]
fn bybit_only_controls_reject_single_and_whole_batch_without_io_or_state_changes() {
    for extra in [
        serde_json::json!({"bybitBbo":{"sideType":"Counterparty","level":1}}),
        serde_json::json!({"bybitSlippageToleranceTicks":0}),
    ] {
        for batch in [false, true] {
            let mut e = ready();
            let mut orders = vec![];
            if batch {
                orders.push(order(
                    serde_json::json!({"clientOrderId":"first-must-not-place"}),
                ));
            }
            orders.push(order(extra.clone()));
            let actions = place(&mut e, orders);
            assert!(
                !actions
                    .iter()
                    .any(|action| matches!(action, Action::Http(_) | Action::WsSend { .. }))
            );
            assert!(actions.iter().any(|action| matches!(action,
                Action::Notice(Notice::CommandFailed { command: 42, error })
                    if error.message.contains("Bybit BBO and TickSize controls are not supported by ApeX Omni")
            )));
            assert!(e.store().orders().is_empty());
            // A rejected preflight must leave the sequenced trading queue usable.
            assert_eq!(
                http(place(&mut e, vec![order(serde_json::json!({}))])).len(),
                1
            );
        }
    }
}

#[test]
fn split_bracket_and_unsupported_shapes_fail_before_writes() {
    for extra in [
        serde_json::json!({"amount":1001,"takeProfit":65000}),
        serde_json::json!({"type":"conditional","triggerPrice":59000}),
        serde_json::json!({"type":"trailing_stop_market","price":100}),
        serde_json::json!({"amount":0.0001}),
        serde_json::json!({"price":0}),
    ] {
        let mut e = ready();
        let actions = place(&mut e, vec![order(extra)]);
        assert!(http(actions).is_empty());
    }
}

#[test]
fn standalone_trigger_rounds_before_slippage() {
    let mut e = ready();
    let r=http(place(&mut e,vec![order(serde_json::json!({"type":"stop_market","price":100.0498,"triggerPrice":100.0498,"slTriggerType":"last_price"}))])).remove(0);
    let p = form(&r);
    assert_eq!(p["triggerPrice"], "100");
    assert_eq!(p["price"], "100.5");
    assert_eq!(p["type"], "STOP_LIMIT");
    assert_eq!(p["triggerPriceType"], "MARKET");
}

#[test]
fn bracket_legs_reverse_side_preserve_exact_size_and_sign_independently() {
    let mut e = ready();
    let r = http(place(
        &mut e,
        vec![order(
            serde_json::json!({"amount":0.1,"price":53000,"stopLoss":50000,"takeProfit":65000}),
        )],
    ))
    .remove(0);
    let p = form(&r);
    assert_eq!(p["limitFee"], "2.650000");
    assert_eq!(p["isOpenTpslOrder"], "true");
    for prefix in ["tp", "sl"] {
        assert_eq!(p[&format!("{prefix}Size")], p["size"]);
        assert_eq!(p[&format!("{prefix}Side")], "SELL");
        assert_ne!(p[&format!("{prefix}ClientOrderId")], p["clientOrderId"]);
        assert_ne!(p[&format!("{prefix}Signature")], p["signature"]);
        assert_eq!(p[&format!("{prefix}Expiration")], p["expiration"]);
    }
    assert_eq!(p["tpPrice"], "64675");
    assert_eq!(p["slPrice"], "49750");
    assert_eq!(p["tpTriggerPriceType"], "MARKET");
    assert_eq!(p["slTriggerPriceType"], "INDEX");
}

#[test]
fn market_execution_price_uses_current_mark_and_default_tif() {
    let mut e = ready();
    let r = http(place(
        &mut e,
        vec![order(serde_json::json!({"type":"market","side":"sell"}))],
    ))
    .remove(0);
    let p = form(&r);
    assert_eq!(p["price"], "58800");
    assert_eq!(p["timeInForce"], "GOOD_TIL_CANCEL");
}

#[test]
fn network_failure_does_not_retry_an_order_and_releases_fifo() {
    let mut e = ready();
    let first = http(place(
        &mut e,
        vec![order(serde_json::json!({"clientOrderId":"first"}))],
    ))
    .remove(0);
    assert!(
        http(place_with_id(
            &mut e,
            43,
            vec![order(serde_json::json!({"clientOrderId":"second"}))]
        ))
        .is_empty()
    );
    e.handle(
        NOW + 11.0,
        Event::HttpFailed {
            request: first.id,
            error: "connection reset after write",
        },
    );
    let actions = actions(&mut e);
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { .. })))
    );
    let requests = http(actions);
    // The Unknown write's reconcile read starts at once, beside the next FIFO write.
    assert!(requests.iter().any(|r| r.url.ends_with("/v3/open-orders")));
    let second = without_reconcile_read(requests).remove(0);
    assert_eq!(form(&second)["clientOrderId"], "second");
}

#[test]
fn signature_rejection_retries_once_with_same_l2_body_and_fresh_legacy_auth() {
    let mut e = ready();
    let first = http(place(
        &mut e,
        vec![order(serde_json::json!({"clientOrderId":"legacy"}))],
    ))
    .remove(0);
    response(
        &mut e,
        &first,
        NOW + 20.0,
        r#"{"code":20016,"msg":"signature rejected"}"#,
    );
    let retry = requests(&mut e).remove(0);
    assert_eq!(first.body, retry.body);
    assert_ne!(first.headers, retry.headers);
    response(
        &mut e,
        &retry,
        NOW + 30.0,
        r#"{"code":20016,"msg":"signature rejected"}"#,
    );
    assert!(requests(&mut e).is_empty());
}

/// Real ApeX bodies (a user's key, 2026-11-02): no `code`; a cancel's `data` is the bare id.
const REAL_PLACE: &str = r#"{"data":{"id":"904952998325649712","clientId":"c1","orderId":"904952998325649712","status":"PENDING"},"timeCost":21}"#;
const REAL_CANCEL: &str = r#"{"data":"904952998325649712","timeCost":5897}"#;

fn command_failures(out: &[Action]) -> Vec<String> {
    out.iter()
        .filter_map(|action| match action {
            Action::Notice(Notice::CommandFailed { error, .. }) => Some(error.message.clone()),
            _ => None,
        })
        .collect()
}

/// ApeX's documented success has no `code`: `{"data":{...},"timeCost":3}`.
#[test]
fn a_success_with_no_code_is_a_placed_order_not_a_failure() {
    let mut e = ready();
    let first = http(place(&mut e, vec![order(serde_json::json!({}))])).remove(0);
    response(&mut e, &first, NOW + 11.0, REAL_PLACE);
    let out = actions(&mut e);
    assert_eq!(command_failures(&out), Vec::<String>::new());
}

#[test]
fn a_cancel_answered_with_no_code_succeeds() {
    let mut e = ready();
    e.handle(
        NOW + 10.0,
        Event::Command(Command::CancelOrders {
            command: 7,
            ids: vec!["abc".into()],
        }),
    );
    let cancel = requests(&mut e).remove(0);
    response(&mut e, &cancel, NOW + 11.0, REAL_CANCEL);
    assert_eq!(command_failures(&actions(&mut e)), Vec::<String>::new());
}

#[test]
fn an_amend_whose_cancel_has_no_code_still_places_the_replacement() {
    let (mut e, socket) = ready_with_socket();
    parent_update(&mut e, socket, NOW + 5.0, 6.0, "OPEN", true);
    e.drain_actions().for_each(drop);
    let cancel = amend(&mut e, "parent", None).remove(0);
    response(
        &mut e,
        &cancel,
        NOW + 15.0,
        r#"{"data":"parent","timeCost":3}"#,
    );
    prove_cancel(&mut e);
    let replacement = requests(&mut e).remove(0);
    assert_eq!(form(&replacement)["size"], "4");
}

fn done(out: &[Action], command: safe_cex_engine::CommandId) -> bool {
    out.iter().any(|action| {
        matches!(action, Action::Notice(Notice::CommandDone { command: c, .. }) if *c == command)
    })
}

/// Live replies on a user's key (2026-11-02): these writes answer only `timeCost`, or nothing.
#[test]
fn a_cancel_all_answered_with_only_time_cost_is_done() {
    let mut e = ready();
    e.handle(
        NOW + 10.0,
        Event::Command(Command::CancelSymbolOrders {
            command: 5,
            symbol: "BTCUSDT".into(),
        }),
    );
    let request = requests(&mut e)
        .into_iter()
        .find(|r| r.url.ends_with("/v3/delete-open-orders"))
        .expect("cancel-all write");
    response(&mut e, &request, NOW + 11.0, r#"{"timeCost":6476}"#);
    let out = actions(&mut e);
    assert_eq!(command_failures(&out), Vec::<String>::new());
    assert!(done(&out, 5), "{out:?}");
}

#[test]
fn a_leverage_change_answered_with_only_time_cost_is_done() {
    let mut e = ready();
    e.handle(
        NOW + 10.0,
        Event::Command(Command::SetLeverage {
            command: 9,
            symbol: "BTCUSDT".into(),
            leverage: 10.0,
            side: None,
        }),
    );
    let request = requests(&mut e).remove(0);
    response(&mut e, &request, NOW + 11.0, r#"{"timeCost":5694}"#);
    let out = actions(&mut e);
    assert_eq!(command_failures(&out), Vec::<String>::new());
    assert!(done(&out, 9), "{out:?}");
}

/// Legacy cancels an attached TP/SL by its parent's id; the venue answers an empty body.
#[test]
fn a_tpsl_cancel_answered_with_an_empty_body_is_done() {
    let mut e = ready();
    e.handle(
        NOW + 10.0,
        Event::Command(Command::CancelOrders {
            command: 7,
            ids: vec!["abc__stop_loss".into()],
        }),
    );
    let request = requests(&mut e).remove(0);
    assert_eq!(form(&request)["id"], "abc");
    response(&mut e, &request, NOW + 11.0, "");
    let out = actions(&mut e);
    assert_eq!(command_failures(&out), Vec::<String>::new());
    assert!(done(&out, 7), "{out:?}");
}

#[test]
fn a_failure_never_shows_empty_text() {
    for body in [
        r#"{"timeCost":3}"#,
        r#"{"code":10003,"msg":""}"#,
        r#"{"data":null}"#,
    ] {
        let mut e = ready();
        let first = http(place(&mut e, vec![order(serde_json::json!({}))])).remove(0);
        response(&mut e, &first, NOW + 11.0, body);
        let failures = command_failures(&actions(&mut e));
        assert_eq!(failures.len(), 1, "{body}");
        assert!(!failures[0].trim_end().ends_with(':'), "{}", failures[0]);
        if body.contains("10003") {
            assert!(failures[0].contains("no reason given"), "{}", failures[0]);
        }
    }
}

#[test]
fn http_and_business_rejections_never_cancel_replace_or_retry_writes() {
    for (status, body) in [
        (500, r#"{"msg":"server error"}"#),
        (200, r#"{"code":10003,"msg":"insufficient funds"}"#),
        (200, r#"{"code":0,"data":{}}"#),
        (200, r#"{"data":{}}"#),
        (200, r#"{"timeCost":3}"#),
        (200, r#"{"code":"broken","data":{"id":"must-not-accept"}}"#),
        (200, r#"{"code":{},"data":{"id":"must-not-accept"}}"#),
        (200, r#"{"code":0.5,"data":{"id":"must-not-accept"}}"#),
    ] {
        let mut e = ready();
        let first = http(place(&mut e, vec![order(serde_json::json!({}))])).remove(0);
        e.handle(
            NOW + 11.0,
            Event::HttpResponse {
                request: first.id,
                response: Response {
                    status,
                    headers: "",
                    body,
                },
            },
        );
        assert!(without_reconcile_read(requests(&mut e)).is_empty());
    }
}

#[test]
fn virtual_cancellation_deduplicates_parent_and_never_retries_ambiguous_write() {
    let mut e = ready();
    e.handle(
        NOW + 10.0,
        Event::Command(Command::CancelOrders {
            command: 7,
            ids: vec![
                "abc__stop_loss".into(),
                "abc__take_profit".into(),
                "abc".into(),
            ],
        }),
    );
    let first = requests(&mut e).remove(0);
    assert_eq!(form(&first)["id"], "abc");
    e.handle(
        NOW + 20.0,
        Event::HttpFailed {
            request: first.id,
            error: "reset",
        },
    );
    assert!(without_reconcile_read(requests(&mut e)).is_empty());
}

#[test]
fn leverage_uses_real_multipart_and_clamps_to_market_rails() {
    let mut e = ready();
    e.handle(
        NOW + 10.0,
        Event::Command(Command::SetLeverage {
            command: 9,
            symbol: "BTCUSDT".into(),
            leverage: 500.0,
            side: None,
        }),
    );
    let request = requests(&mut e).remove(0);
    assert!(
        request
            .headers
            .iter()
            .any(|(k, v)| *k == "Content-Type" && v.starts_with("multipart/form-data; boundary="))
    );
    let body = request.body.unwrap();
    assert!(body.contains("\r\n\r\n0.01000\r\n"));
    assert!(body.contains("\r\n\r\nBTC-USDT\r\n"));
}

fn parent_update(
    e: &mut TestEngine,
    socket: SocketId,
    at: f64,
    filled: f64,
    status: &str,
    snapshot: bool,
) {
    ws(
        e,
        socket,
        at,
        &format!(
            r#"{{"topic":"ws_zk_accounts_v3","type":"{}","contents":{{"orders":[{{"id":"parent","symbol":"BTC-USDT","side":"BUY","type":"LIMIT","status":"{status}","size":"10","price":"60000","cumSuccessFillSize":"{filled}","updatedAt":{at},"openSlParam":{{"clientOrderId":"own-sl","triggerPrice":"50000","triggerPriceType":"INDEX"}},"openTpParams":{{"clientOrderId":"own-tp","triggerPrice":"65000","triggerPriceType":"MARKET"}}}}]}}}}"#,
            if snapshot { "snapshot" } else { "delta" },
        ),
    );
}

/// The pause after an amend's cancel ends, and its proof read answers
/// `status`; a zero fill leaves the amend's own fill accounting unchanged.
fn prove_cancel_as(e: &mut TestEngine, status: &str) {
    prove_cancel_of(e, "parent", status);
}
/// Order lists a helper passes over stay to be answered.
fn keep_lists(e: &mut TestEngine, out: &[Action]) {
    let lists = http(out.to_vec()).into_iter();
    e.lists
        .extend(lists.filter(|read| read.url.ends_with("/v3/open-orders")));
}
fn prove_cancel_of(e: &mut TestEngine, id: &str, status: &str) {
    let out = actions(e);
    keep_lists(e, &out);
    let (timer, at) = out
        .into_iter()
        .find_map(|action| match action {
            Action::SetTimer { timer, at_ms } => Some((timer, at_ms)),
            _ => None,
        })
        .expect("a cancel-proof pause");
    e.handle(at, Event::TimerFired { timer });
    let out = actions(e);
    keep_lists(e, &out);
    let read = http(out)
        .into_iter()
        .find(|request| request.url.contains("/v3/order?id="))
        .expect("a cancel-proof read");
    response(
        e,
        &read,
        at,
        &format!(r#"{{"data":{{"id":"{id}","status":"{status}","cumSuccessFillSize":"0"}}}}"#),
    );
}
fn prove_cancel(e: &mut TestEngine) {
    prove_cancel_as(e, "CANCELED");
}

fn is_separate_leg(request: &HttpRequest) -> bool {
    request.url.ends_with("/v3/order") && {
        let fields = form(request);
        fields.contains_key("triggerPrice") && fields.contains_key("reduceOnly")
    }
}
/// Accepts and proves each separate leg a filled part gets, then returns what follows them.
fn past_separate_legs(e: &mut TestEngine) -> Vec<HttpRequest> {
    let mut next = past_positions(e, 10.0);
    let mut legs = 0;
    while next.first().is_some_and(is_separate_leg) {
        legs += 1;
        let id = format!("leg-{legs}");
        let at = e.now;
        response(e, &next[0], at, &format!(r#"{{"data":{{"id":"{id}"}}}}"#));
        let read = without_reconcile_read(requests(e)).remove(0);
        assert!(read.url.ends_with(&format!("/v3/order?id={id}")));
        response(e, &read, at, &order_answer(&id, "UNTRIGGERED"));
        next = past_positions(e, 10.0);
    }
    next
}
/// Answers the positions an edit reads before it sizes a leg, then returns what follows.
fn past_positions(e: &mut TestEngine, held: f64) -> Vec<HttpRequest> {
    let mut next = without_reconcile_read(requests(e));
    while next.first().is_some_and(|r| r.url.ends_with("/v3/account")) {
        let at = e.now;
        response(e, &next[0], at, &holding("LONG", held));
        next = without_reconcile_read(requests(e));
    }
    next
}
fn holding(side: &str, size: f64) -> String {
    format!(
        r#"{{"data":{{"id":"1","positions":[{{"symbol":"BTC-USDT","side":"{side}","size":"{size}"}},{{"symbol":"ETH-USDT","side":"LONG","size":"50"}}]}}}}"#
    )
}
fn order_answer(id: &str, status: &str) -> String {
    format!(r#"{{"data":{{"id":"{id}","status":"{status}","cumSuccessFillSize":"0"}}}}"#)
}

/// A take profit moves up to 66000; anything else to 59000.
fn amend(e: &mut TestEngine, id: &str, amount: Option<f64>) -> Vec<HttpRequest> {
    e.handle(
        NOW + 10.0,
        Event::Command(Command::AmendOrder {
            command: 99,
            id: id.into(),
            price: Some(if id.ends_with("__take_profit") {
                66000.0
            } else {
                59000.0
            }),
            amount,
        }),
    );
    past_separate_legs(e)
}

fn amend_fill(e: &mut TestEngine, socket: SocketId, created_at: f64, size: f64) {
    ws(
        e,
        socket,
        NOW + 12.0,
        &format!(
            r#"{{"topic":"ws_zk_accounts_v3","type":"delta","contents":{{"fills":[{{"id":"new-fill","orderId":"parent","symbol":"BTC-USDT","side":"BUY","size":"{size}","price":"60000","fee":"0","createdAt":{created_at}}}]}}}}"#,
        ),
    );
}

#[test]
fn partial_parent_and_virtual_amendments_replace_only_remaining_and_keep_siblings() {
    for id in ["parent", "parent__take_profit"] {
        let (mut e, socket) = ready_with_socket();
        parent_update(&mut e, socket, NOW + 5.0, 6.0, "OPEN", true);
        e.drain_actions().for_each(drop);
        let cancel = amend(&mut e, id, None).remove(0);
        response(&mut e, &cancel, NOW + 15.0, REAL_CANCEL);
        prove_cancel(&mut e);
        let replacement = requests(&mut e).remove(0);
        let fields = form(&replacement);
        assert_eq!(fields["size"], "4");
        assert_eq!(fields["slSize"], "4");
        assert_eq!(fields["tpSize"], "4");
        assert_eq!(fields["slTriggerPrice"], "50000");
        assert_eq!(
            fields["tpTriggerPrice"],
            if id == "parent" { "65000" } else { "66000" }
        );
    }
}

#[test]
fn amend_rechecks_remaining_when_its_fifo_turn_starts() {
    let (mut e, socket) = ready_with_socket();
    parent_update(&mut e, socket, NOW + 5.0, 6.0, "OPEN", true);
    e.drain_actions().for_each(drop);
    let first = http(place(&mut e, vec![order(serde_json::json!({}))])).remove(0);
    assert!(amend(&mut e, "parent", None).is_empty());
    parent_update(&mut e, socket, NOW + 11.0, 8.0, "OPEN", false);
    e.handle(
        NOW + 12.0,
        Event::HttpFailed {
            request: first.id,
            error: "lost placement response",
        },
    );
    let cancel = past_separate_legs(&mut e).remove(0);
    response(&mut e, &cancel, NOW + 15.0, REAL_CANCEL);
    prove_cancel(&mut e);
    assert_eq!(
        form(&without_reconcile_read(requests(&mut e)).remove(0))["size"],
        "2"
    );
}

#[test]
fn in_flight_amend_counts_same_execution_once_in_both_topic_orders() {
    for fill_first in [true, false] {
        let (mut e, socket) = ready_with_socket();
        parent_update(&mut e, socket, NOW + 5.0, 6.0, "OPEN", true);
        e.drain_actions().for_each(drop);
        let cancel = amend(&mut e, "parent", None).remove(0);
        if fill_first {
            amend_fill(&mut e, socket, NOW + 11.0, 1.0);
        }
        parent_update(&mut e, socket, NOW + 12.0, 7.0, "OPEN", false);
        if !fill_first {
            amend_fill(&mut e, socket, NOW + 11.0, 1.0);
        }
        response(&mut e, &cancel, NOW + 15.0, REAL_CANCEL);
        prove_cancel(&mut e);
        assert_eq!(form(&past_separate_legs(&mut e).remove(0))["size"], "3");
    }
}

#[test]
fn delayed_pre_amend_fill_does_not_reduce_the_captured_remaining_again() {
    let (mut e, socket) = ready_with_socket();
    parent_update(&mut e, socket, NOW + 5.0, 6.0, "OPEN", true);
    e.drain_actions().for_each(drop);
    let cancel = amend(&mut e, "parent", None).remove(0);
    amend_fill(&mut e, socket, NOW + 4.0, 6.0);
    response(&mut e, &cancel, NOW + 15.0, REAL_CANCEL);
    prove_cancel(&mut e);
    assert_eq!(form(&past_separate_legs(&mut e).remove(0))["size"], "4");
}

#[test]
fn new_genuine_amend_fill_counts_despite_outstanding_old_synthetic_coverage() {
    let (mut e, socket) = ready_with_socket();
    parent_update(&mut e, socket, NOW + 5.0, 6.0, "OPEN", true);
    parent_update(&mut e, socket, NOW + 6.0, 7.0, "OPEN", false);
    e.drain_actions().for_each(drop);
    let cancel = amend(&mut e, "parent", None).remove(0);
    amend_fill(&mut e, socket, NOW + 11.0, 1.0);
    response(&mut e, &cancel, NOW + 15.0, REAL_CANCEL);
    prove_cancel(&mut e);
    assert_eq!(form(&past_separate_legs(&mut e).remove(0))["size"], "2");
}

#[test]
fn distinct_execution_after_a_cumulative_report_reduces_remaining_again() {
    let (mut e, socket) = ready_with_socket();
    parent_update(&mut e, socket, NOW + 5.0, 6.0, "OPEN", true);
    e.drain_actions().for_each(drop);
    let cancel = amend(&mut e, "parent", None).remove(0);
    parent_update(&mut e, socket, NOW + 11.0, 7.0, "OPEN", false);
    amend_fill(&mut e, socket, NOW + 12.0, 1.0);
    response(&mut e, &cancel, NOW + 15.0, REAL_CANCEL);
    prove_cancel(&mut e);
    assert_eq!(form(&past_separate_legs(&mut e).remove(0))["size"], "2");
}

#[test]
fn genuine_full_fill_during_cancel_suppresses_explicit_replacement_quantity() {
    let (mut e, socket) = ready_with_socket();
    parent_update(&mut e, socket, NOW + 5.0, 6.0, "OPEN", true);
    e.drain_actions().for_each(drop);
    let cancel = amend(&mut e, "parent", Some(8.5)).remove(0);
    amend_fill(&mut e, socket, NOW + 11.0, 4.0);
    e.drain_actions().for_each(drop);
    response(&mut e, &cancel, NOW + 15.0, REAL_CANCEL);
    prove_cancel(&mut e);
    keep_only_native_legs(&mut e, ["leg-1", "leg-2"]);
    let actions = actions(&mut e);
    assert!(actions.iter().any(|action| matches!(action, Action::Notice(Notice::CommandDone { command: 99, result: ids }) if ids == "[]")));
    assert!(http(actions).is_empty());
}

#[test]
fn fully_filled_parent_while_amend_is_queued_never_sends_cancellation() {
    let (mut e, socket) = ready_with_socket();
    parent_update(&mut e, socket, NOW + 5.0, 6.0, "OPEN", true);
    e.drain_actions().for_each(drop);
    let first = http(place(&mut e, vec![order(serde_json::json!({}))])).remove(0);
    assert!(amend(&mut e, "parent", None).is_empty());
    parent_update(&mut e, socket, NOW + 11.0, 10.0, "FILLED", false);
    e.handle(
        NOW + 12.0,
        Event::HttpFailed {
            request: first.id,
            error: "lost placement response",
        },
    );
    let actions = actions(&mut e);
    assert!(actions.iter().any(|action| matches!(
        action,
        Action::Notice(Notice::CommandFailed { command: 99, .. })
    )));
    assert!(without_reconcile_read(http(actions)).is_empty());
}

#[test]
fn unchanged_or_invalid_amendment_rejects_before_cancellation() {
    for price in [None, Some(f64::NAN), Some(f64::INFINITY), Some(0.0)] {
        let (mut e, socket) = ready_with_socket();
        parent_update(&mut e, socket, NOW + 5.0, 6.0, "OPEN", true);
        e.drain_actions().for_each(drop);
        e.handle(
            NOW + 10.0,
            Event::Command(Command::AmendOrder {
                command: 99,
                id: "parent".into(),
                price,
                amount: None,
            }),
        );
        let actions = actions(&mut e);
        assert!(actions.iter().any(|action| matches!(
            action,
            Action::Notice(Notice::CommandFailed { command: 99, .. })
        )));
        assert!(http(actions).is_empty());
        assert_eq!(e.store().order("parent").unwrap().remaining, 4.0);
    }
}

#[test]
fn own_cancel_event_keeps_replacement_but_full_fill_suppresses_it() {
    for (status, filled) in [("CANCELED", 8.0), ("FILLED", 10.0)] {
        let (mut e, socket) = ready_with_socket();
        parent_update(&mut e, socket, NOW + 5.0, 6.0, "OPEN", true);
        e.drain_actions().for_each(drop);
        let cancel = amend(&mut e, "parent", None).remove(0);
        parent_update(&mut e, socket, NOW + 12.0, filled, status, false);
        e.drain_actions().for_each(drop);
        // The order's own update is the cancel's proof: no read is needed.
        response(&mut e, &cancel, NOW + 15.0, REAL_CANCEL);
        if status == "FILLED" {
            keep_only_native_legs(&mut e, ["leg-1", "leg-2"]);
            let actions = actions(&mut e);
            assert!(actions.iter().any(|action| matches!(action, Action::Notice(Notice::CommandDone { command: 99, result: ids }) if ids == "[]")));
            assert!(http(actions).is_empty());
        } else {
            assert_eq!(form(&past_separate_legs(&mut e).remove(0))["size"], "2");
        }
    }
}

#[test]
fn an_explicit_total_comes_down_by_an_additional_fill() {
    let (mut e, socket) = ready_with_socket();
    parent_update(&mut e, socket, NOW + 5.0, 6.0, "OPEN", true);
    e.drain_actions().for_each(drop);
    let cancel = amend(&mut e, "parent", Some(8.5)).remove(0);
    parent_update(&mut e, socket, NOW + 12.0, 7.0, "OPEN", false);
    response(&mut e, &cancel, NOW + 15.0, REAL_CANCEL);
    prove_cancel(&mut e);
    assert_eq!(form(&past_separate_legs(&mut e).remove(0))["size"], "1.5");
}

#[test]
fn unsupported_stp_rejects_single_and_mixed_batches_before_io_and_keeps_queue_usable() {
    for mode in ["EXPIRE_TAKER", "EXPIRE_MAKER", "EXPIRE_BOTH"] {
        for mixed in [false, true] {
            let mut engine = ready();
            let before_balance = engine.store().balance().clone();
            let mut orders = Vec::new();
            if mixed {
                orders.push(order(serde_json::json!({})));
            }
            orders.push(order(serde_json::json!({"stpMode": mode})));
            let actions = place(&mut engine, orders);
            assert!(
                actions
                    .iter()
                    .all(|action| matches!(action, Action::Notice(_)))
            );
            assert!(actions.iter().any(|action| matches!(action,
                Action::Notice(Notice::CommandFailed { command: 42, error })
                if error.message.contains("self-trade prevention"))));
            assert!(engine.store().orders().is_empty());
            assert!(engine.store().positions().is_empty());
            assert_eq!(engine.store().balance(), &before_balance);
            assert_eq!(
                http(place(&mut engine, vec![order(serde_json::json!({}))])).len(),
                1
            );
        }
    }
}

#[test]
fn parent_and_embedded_leg_receipts_precede_signed_request() {
    for caller in [None, Some("actual-caller")] {
        let mut e = ready();
        let mut opts = order(
            serde_json::json!({"amount":0.1,"price":53000,"stopLoss":50000,"takeProfit":65000}),
        );
        // Caller IDs with brackets are rejected by contract; generated brackets cover children.
        if let Some(caller) = caller {
            opts.client_order_id = Some(caller.into());
            opts.stop_loss = None;
            opts.take_profit = None;
        }
        let out = place(&mut e, vec![opts]);
        let write = out
            .iter()
            .position(|a| matches!(a, Action::Http(_)))
            .unwrap();
        let receipts: Vec<_> = out[..write]
            .iter()
            .filter_map(|a| match a {
                Action::Notice(Notice::CommandProgress {
                    command: 42,
                    receipts,
                }) => Some(receipts),
                _ => None,
            })
            .flatten()
            .collect();
        let Action::Http(request) = &out[write] else {
            panic!()
        };
        let p = form(request);
        let actual = if caller.is_some() {
            vec![p["clientOrderId"].as_str()]
        } else {
            vec![
                p["clientOrderId"].as_str(),
                p["tpClientOrderId"].as_str(),
                p["slClientOrderId"].as_str(),
            ]
        };
        assert_eq!(
            receipts
                .iter()
                .map(|r| r.identity.as_str())
                .collect::<Vec<_>>(),
            actual
        );
        assert!(receipts.iter().all(|r| r.symbol == "BTCUSDT"));
    }
}

#[test]
fn amendment_receipts_are_published_only_for_final_selected_replacement() {
    let (mut e, socket) = ready_with_socket();
    parent_update(&mut e, socket, NOW + 5.0, 6.0, "OPEN", true);
    e.drain_actions().for_each(drop);
    e.handle(
        NOW + 10.0,
        Event::Command(Command::AmendOrder {
            command: 99,
            id: "parent".into(),
            price: Some(59000.0),
            amount: None,
        }),
    );
    let cancel = past_separate_legs(&mut e).remove(0);
    assert!(cancel.url.ends_with("/v3/delete-order"));
    // An additional fill discards the prebuilt replacement and selects new signed IDs.
    amend_fill(&mut e, socket, NOW + 11.0, 1.0);
    e.drain_actions().for_each(drop);
    response(&mut e, &cancel, NOW + 15.0, REAL_CANCEL);
    prove_cancel(&mut e);
    // The late fill's own two legs, each with its own receipt, then the replacement.
    let mut out: Vec<_> = actions(&mut e);
    let positions = http(out).remove(0);
    assert!(positions.url.ends_with("/v3/account"));
    let at = e.now;
    response(&mut e, &positions, at, &holding("LONG", 7.0));
    out = actions(&mut e);
    for id in ["late-stop", "late-profit"] {
        let leg = http(out).remove(0);
        assert!(is_separate_leg(&leg));
        assert_eq!(form(&leg)["size"], "1");
        let at = e.now;
        response(&mut e, &leg, at, &format!(r#"{{"data":{{"id":"{id}"}}}}"#));
        let read = without_reconcile_read(requests(&mut e)).remove(0);
        response(&mut e, &read, at, &order_answer(id, "UNTRIGGERED"));
        out = actions(&mut e);
    }
    let write = out
        .iter()
        .position(|a| matches!(a, Action::Http(_)))
        .unwrap();
    let rows: Vec<_> = out[..write]
        .iter()
        .filter_map(|a| match a {
            Action::Notice(Notice::CommandProgress {
                command: 99,
                receipts,
            }) => Some(receipts),
            _ => None,
        })
        .flatten()
        .collect();
    let Action::Http(request) = &out[write] else {
        panic!()
    };
    let p = form(request);
    assert_eq!(p["size"], "3");
    assert_eq!(
        rows.iter().map(|r| r.identity.as_str()).collect::<Vec<_>>(),
        [
            p["clientOrderId"].as_str(),
            p["tpClientOrderId"].as_str(),
            p["slClientOrderId"].as_str()
        ]
    );
}

#[test]
fn a_limit_whose_replacement_is_refused_says_the_order_is_gone() {
    let (mut e, socket) = ready_with_socket();
    parent_update(&mut e, socket, NOW + 5.0, 6.0, "OPEN", true);
    e.drain_actions().for_each(drop);
    let cancel = amend(&mut e, "parent", None).remove(0);
    response(&mut e, &cancel, NOW + 15.0, REAL_CANCEL);
    prove_cancel(&mut e);
    let replacement = requests(&mut e).remove(0);
    response(&mut e, &replacement, NOW + 16.0, REFUSED);
    let error = e
        .drain_actions()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandFailed { command: 99, error }) => Some(error),
            _ => None,
        })
        .expect("a failure");
    assert!(
        error
            .message
            .contains("Your BTCUSDT order was cancelled and its replacement was declined"),
        "{}",
        error.message
    );
}

#[test]
fn a_partly_filled_entry_whose_replacement_is_refused_keeps_its_separate_legs() {
    for id in ["parent__stop_loss", "parent__take_profit"] {
        let (mut e, socket) = ready_with_socket();
        parent_update(&mut e, socket, NOW + 5.0, 6.0, "OPEN", true);
        e.drain_actions().for_each(drop);
        let cancel = amend(&mut e, id, None).remove(0);
        response(&mut e, &cancel, NOW + 15.0, REAL_CANCEL);
        prove_cancel(&mut e);
        let replacement = requests(&mut e).remove(0);
        response(&mut e, &replacement, NOW + 200.0, REFUSED);
        let error = failure_of(&actions(&mut e));
        assert!(
            error
                .message
                .contains("Your BTCUSDT order was cancelled and its replacement was declined"),
            "{}",
            error.message
        );
        assert_eq!(error.protection, None);
    }
}

#[test]
fn write_failures_use_shared_classification_and_preserve_network_text() {
    use safe_cex_engine::{ErrorKind, Outcome};
    for (status, body, kind, outcome, code) in [
        (
            500,
            r#"{"msg":"server error"}"#,
            Some(ErrorKind::VenueUnavailable),
            Some(Outcome::Unknown),
            None,
        ),
        (
            200,
            r#"{"code":10003,"msg":"insufficient funds"}"#,
            None,
            Some(Outcome::Unknown),
            Some("10003"),
        ),
        (
            429,
            r#"{"code":429,"msg":"too many requests"}"#,
            Some(ErrorKind::RateLimited),
            Some(Outcome::Unknown),
            Some("429"),
        ),
        (
            200,
            r#"{"code":0,"data":{}}"#,
            Some(ErrorKind::Internal),
            Some(Outcome::Unknown),
            None,
        ),
    ] {
        let mut e = ready();
        let first = http(place(&mut e, vec![order(serde_json::json!({}))])).remove(0);
        e.handle(
            NOW + 11.0,
            Event::HttpResponse {
                request: first.id,
                response: Response {
                    status,
                    headers: "",
                    body,
                },
            },
        );
        let error = e
            .drain_actions()
            .find_map(|a| match a {
                Action::Notice(Notice::CommandFailed { error, .. }) => Some(error),
                _ => None,
            })
            .unwrap_or_else(|| panic!("{status} {body}"));
        assert_eq!(
            (error.kind, error.outcome, error.venue_code.as_deref()),
            (kind, outcome, code),
            "{status} {body}: {}",
            error.message
        );
    }
    let mut e = ready();
    let first = http(place(&mut e, vec![order(serde_json::json!({}))])).remove(0);
    e.handle(
        NOW + 11.0,
        Event::HttpFailed {
            request: first.id,
            error: "connection reset",
        },
    );
    let error = e
        .drain_actions()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandFailed { error, .. }) => Some(error),
            _ => None,
        })
        .expect("failed command");
    assert_eq!(
        (error.kind, error.outcome),
        (Some(ErrorKind::Network), Some(Outcome::Unknown))
    );
}

#[test]
fn default_decimal_amendment_subtracts_late_fill_without_float_noise() {
    let (mut e, socket) = ready_with_socket();
    let decimal_parent = |filled: &str| {
        serde_json::json!({"topic":"ws_zk_accounts_v3","type":"delta","contents":{"orders":[{"id":"parent","symbol":"BTC-USDT","side":"BUY","type":"LIMIT","status":"OPEN","size":"0.3","price":"60000","cumSuccessFillSize":filled}]}}).to_string()
    };
    ws(&mut e, socket, NOW + 5.0, &decimal_parent("0.1"));
    e.drain_actions().for_each(drop);
    let cancel = amend(&mut e, "parent", None).remove(0);
    ws(&mut e, socket, NOW + 12.0, &decimal_parent("0.2"));
    e.drain_actions().for_each(drop);
    response(&mut e, &cancel, NOW + 15.0, REAL_CANCEL);
    prove_cancel(&mut e);
    assert_eq!(form(&past_separate_legs(&mut e).remove(0))["size"], "0.1");
}

#[test]
fn p0_write_signature_body_on_5xx_does_not_authorize_resend() {
    let mut e = ready();
    let first = http(place(&mut e, vec![order(serde_json::json!({}))])).remove(0);
    e.handle(
        NOW + 11.0,
        Event::HttpResponse {
            request: first.id,
            response: Response {
                status: 500,
                headers: "",
                body: r#"{"code":20016,"msg":"signature rejected"}"#,
            },
        },
    );
    let actions: Vec<_> = actions(&mut e);
    assert!(!actions.iter().any(|action| matches!(
        action,
        Action::Notice(Notice::CommandDone { command: 42, .. })
    )));
    assert!(
        !actions
            .iter()
            .any(|action| matches!(action, Action::Http(request)
                if request.method == first.method && request.url == first.url)),
        "an uncertain write must not be released a second time"
    );
    let failures: Vec<_> = actions
        .iter()
        .filter_map(|action| match action {
            Action::Notice(Notice::CommandFailed { command: 42, error }) => Some(error),
            _ => None,
        })
        .collect();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].outcome, Some(safe_cex_engine::Outcome::Unknown));
}

#[test]
fn p0_write_unlisted_native_code_is_explicitly_unknown() {
    let mut e = ready();
    let first = http(place(&mut e, vec![order(serde_json::json!({}))])).remove(0);
    response(
        &mut e,
        &first,
        NOW + 11.0,
        r#"{"code":987654,"msg":"unlisted native failure"}"#,
    );
    let actions: Vec<_> = actions(&mut e);
    assert!(
        !actions
            .iter()
            .any(|action| matches!(action, Action::Http(request)
        if request.method == first.method && request.url == first.url))
    );
    assert!(!actions.iter().any(|action| matches!(
        action,
        Action::Notice(Notice::CommandDone { command: 42, .. })
    )));
    let failures: Vec<_> = actions
        .iter()
        .filter_map(|action| match action {
            Action::Notice(Notice::CommandFailed { command: 42, error }) => Some(error),
            _ => None,
        })
        .collect();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].venue_code.as_deref(), Some("987654"));
    assert_eq!(failures[0].outcome, Some(safe_cex_engine::Outcome::Unknown));
}

/// ApeX's answer to a reduce-only order on a flat account, captured live (TEAL-42).
fn captured_reduce_only_refusal() -> (serde_json::Value, String) {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/reduce-only-refusal.json")).unwrap();
    let body = fixture["response"]["body"].as_str().unwrap().to_owned();
    (fixture, body)
}

fn place_failure(body: &str) -> (safe_cex_engine::VenueError, Vec<HttpRequest>) {
    let mut e = ready();
    let first = http(place(
        &mut e,
        vec![order(serde_json::json!({"reduceOnly": true}))],
    ))
    .remove(0);
    assert_eq!(form(&first)["reduceOnly"], "true");
    response(&mut e, &first, NOW + 11.0, body);
    let actions = actions(&mut e);
    let failures: Vec<_> = actions
        .iter()
        .filter_map(|action| match action {
            Action::Notice(Notice::CommandFailed { command: 42, error }) => Some(error.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(failures.len(), 1, "{actions:?}");
    (failures[0].clone(), http(actions))
}

#[test]
fn a_reduce_only_order_with_nothing_to_reduce_is_the_engine_refusal() {
    let (fixture, body) = captured_reduce_only_refusal();
    assert_eq!(fixture["response"]["status"], 200);
    assert!(
        fixture["request"]["form"]
            .as_str()
            .unwrap()
            .contains("reduceOnly=true")
    );
    let (error, requests) = place_failure(&body);
    assert_eq!(error.message, safe_cex_engine::error::REDUCE_ONLY_REFUSED);
    assert_eq!(error.kind, Some(safe_cex_engine::ErrorKind::Rejected));
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Rejected));
    assert_eq!(
        error.venue_code.as_deref(),
        Some("ORDER_WITH_THIS_PRICE_CANNOT_REDUCE_POSITION_ONLY")
    );
    assert_eq!(
        error.venue_message.as_deref(),
        Some("Order with this price 0.8347 cannot be Reduce-Only.")
    );
    // A proven refusal owes no reconciliation read and is never resent.
    assert!(requests.is_empty(), "{requests:?}");
}

#[test]
fn only_the_exact_reduce_only_key_under_code_3_is_the_refusal() {
    const KEY: &str = "\"ORDER_WITH_THIS_PRICE_CANNOT_REDUCE_POSITION_ONLY\"";
    let (_, body) = captured_reduce_only_refusal();
    let message = "Order with this price 0.8347 cannot be Reduce-Only.";
    for (other, code) in [
        (body.replace(KEY, "\"ORDER_PRICE_OUT_OF_RANGE\""), "3"),
        // Keys sharing a prefix with it, either way.
        (
            body.replace(
                KEY,
                "\"ORDER_WITH_THIS_PRICE_CANNOT_REDUCE_POSITION_ONLY_X\"",
            ),
            "3",
        ),
        (
            body.replace(KEY, "\"ORDER_WITH_THIS_PRICE_CANNOT_REDUCE\""),
            "3",
        ),
        // A key of another JSON type keeps the code and message.
        (body.replace(KEY, "42"), "3"),
        (body.replace(KEY, "null"), "3"),
        // The key under another code.
        (body.replace("\"code\":3,", "\"code\":4,"), "4"),
    ] {
        let (error, _) = place_failure(&other);
        assert_eq!(
            error.outcome,
            Some(safe_cex_engine::Outcome::Unknown),
            "{other}"
        );
        assert_eq!(error.venue_code.as_deref(), Some(code), "{other}");
        assert_eq!(error.venue_message.as_deref(), Some(message), "{other}");
        assert_ne!(
            error.message,
            safe_cex_engine::error::REDUCE_ONLY_REFUSED,
            "{other}"
        );
    }
}

/// ApeX's answer to an order the account lacks the margin for, captured live (TEAL-29).
fn captured_margin_refusal() -> String {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/margin-refusal.json")).unwrap();
    assert_eq!(fixture["response"]["status"], 200);
    fixture["response"]["body"].as_str().unwrap().to_owned()
}

#[test]
fn an_order_without_the_margin_is_the_engine_refusal() {
    let mut e = ready();
    let first = http(place(&mut e, vec![order(serde_json::json!({}))])).remove(0);
    response(&mut e, &first, NOW + 11.0, &captured_margin_refusal());
    let actions = actions(&mut e);
    let error = actions
        .iter()
        .find_map(|action| match action {
            Action::Notice(Notice::CommandFailed { command: 42, error }) => Some(error.clone()),
            _ => None,
        })
        .expect("a failure");
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Rejected));
    assert_eq!(
        error.kind,
        Some(safe_cex_engine::ErrorKind::InsufficientBalance)
    );
    assert_eq!(
        error.venue_code.as_deref(),
        Some("ORDER_THERE_IS_NOT_ENOUGH_MARGIN_TO_OPEN_POSITION")
    );
    // A proven refusal owes no reconciliation read and is never resent.
    assert!(http(actions).is_empty());
}

#[test]
fn a_limit_whose_replacement_lacks_the_margin_says_it_was_declined() {
    let (mut e, socket) = ready_with_socket();
    parent_update(&mut e, socket, NOW + 5.0, 6.0, "OPEN", true);
    e.drain_actions().for_each(drop);
    let cancel = amend(&mut e, "parent", None).remove(0);
    response(&mut e, &cancel, NOW + 15.0, REAL_CANCEL);
    prove_cancel(&mut e);
    let replacement = requests(&mut e).remove(0);
    response(&mut e, &replacement, NOW + 16.0, &captured_margin_refusal());
    let error = e
        .drain_actions()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandFailed { command: 99, error }) => Some(error),
            _ => None,
        })
        .expect("a failure");
    // The cancel landed, so the amend as a whole is not Rejected; the replacement's refusal is proven.
    assert!(
        !error.message.contains("wasn’t confirmed"),
        "{}",
        error.message
    );
    assert!(
        error
            .message
            .contains("Your BTCUSDT order was cancelled and its replacement was declined"),
        "{}",
        error.message
    );
}

fn hmac_write_failure_is_unknown(command: Command, status: u16, body: &str, code: &str) {
    let mut e = ready();
    e.handle(NOW + 10.0, Event::Command(command));
    let first = requests(&mut e).remove(0);
    e.handle(
        NOW + 11.0,
        Event::HttpResponse {
            request: first.id,
            response: Response {
                status,
                headers: "",
                body,
            },
        },
    );
    let actions: Vec<_> = actions(&mut e);
    assert!(
        !actions.iter().any(|action| matches!(action,
            Action::Http(request) if request.method == first.method && request.url == first.url)),
        "an uncertain HMAC write must not be replayed"
    );
    assert!(!actions.iter().any(|action| matches!(
        action,
        Action::Notice(Notice::CommandDone { command: 43, .. })
    )));
    let failures: Vec<_> = actions
        .iter()
        .filter_map(|action| match action {
            Action::Notice(Notice::CommandFailed { command: 43, error }) => Some(error),
            _ => None,
        })
        .collect();
    assert_eq!(failures.len(), 1, "one terminal per HMAC command");
    assert_eq!(failures[0].venue_code.as_deref(), Some(code));
    assert_eq!(failures[0].outcome, Some(safe_cex_engine::Outcome::Unknown));
}

fn hmac_cancel() -> Command {
    Command::CancelOrders {
        command: 43,
        ids: vec!["native-order".into()],
    }
}
fn hmac_setting() -> Command {
    Command::SetLeverage {
        command: 43,
        symbol: "BTCUSDT".into(),
        leverage: 10.0,
        side: None,
    }
}

#[test]
fn managed_hmac_cancel_503_signature_body_is_unknown_without_resend() {
    hmac_write_failure_is_unknown(
        hmac_cancel(),
        503,
        r#"{"code":20016,"msg":"signature rejected"}"#,
        "20016",
    );
}

#[test]
fn managed_hmac_setting_408_signature_body_is_unknown_without_resend() {
    hmac_write_failure_is_unknown(
        hmac_setting(),
        408,
        r#"{"code":20016,"msg":"signature rejected"}"#,
        "20016",
    );
}

#[test]
fn managed_hmac_cancel_unlisted_code_is_unknown_with_native_evidence() {
    hmac_write_failure_is_unknown(
        hmac_cancel(),
        200,
        r#"{"code":987654,"msg":"unlisted native failure"}"#,
        "987654",
    );
}

#[test]
fn managed_hmac_setting_unlisted_code_is_unknown_with_native_evidence() {
    hmac_write_failure_is_unknown(
        hmac_setting(),
        200,
        r#"{"code":987654,"msg":"unlisted native failure"}"#,
        "987654",
    );
}

struct HmacOnly(Arc<LocalSigner>);
impl Signer for HmacOnly {
    fn immediate(&self) -> bool {
        true
    }
    fn sign_ready(&self, work: &SignRequest) -> Option<Result<SignResult, SignError>> {
        self.0.sign_ready(work)
    }
    fn sign(&self, work: SignRequest) -> SignFuture {
        self.0.sign(work)
    }
    fn can_sign(&self, key: &KeyRef, algorithm: Algorithm) -> Capability {
        if algorithm == Algorithm::HmacSha256 {
            self.0.can_sign(key, algorithm)
        } else {
            Capability::Unsupported
        }
    }
}
fn write_provider(hmac_only: bool) -> (Arc<dyn Signer>, Identities) {
    let mut extra = LocalExtras::default();
    extra.0.insert(
        ExtraKey::ZklinkSeed,
        LocalExtra {
            value: Secret::new(format!("{}1b", "01".repeat(64))),
            encoding: KeyEncoding::Hex,
        },
    );
    let (signer, ids) = LocalSigner::from_setup_with_policy(
        LocalSetup {
            primary: Some(LocalIdentity {
                key: Secret::new("api-key".into()),
                secret: Secret::new("mysecret".into()),
                passphrase: Some(Secret::new("pass".into())),
                extra,
                ..Default::default()
            }),
            secondary: None,
        },
        CredentialSetupPolicy {
            primary: Some(IdentitySetupPolicy {
                secret_encoding: Some(KeyEncoding::Base64Text),
                extra: Some(ExtraKeyPolicy {
                    key: ExtraKey::ZklinkSeed,
                    field: ExtraFieldPolicy::RequiredForPrivate,
                    encoding: Some(KeyEncoding::Hex),
                    trim: false,
                }),
                ..Default::default()
            }),
            secondary: None,
        },
    )
    .unwrap();
    let signer = Arc::new(signer);
    (
        if hmac_only {
            Arc::new(HmacOnly(signer))
        } else {
            signer
        },
        ids,
    )
}
#[test]
fn managed_provider_cancel_stages_prepare_before_any_signed_http() {
    let mut e = ready();
    e.handle(NOW + 10., Event::Command(hmac_cancel()));
    let staged = e.inner.drain_actions().collect::<Vec<_>>();
    assert!(
        staged.iter().any(|a| matches!(a, Action::ManagedHttp(_))),
        "cancel must enter trusted preparation before signing"
    );
    assert!(
        !staged
            .iter()
            .any(|a| matches!(a, Action::Http(_) | Action::Sign { .. })),
        "no eager HTTP or provider work before Prepare"
    );
}
#[test]
fn managed_provider_without_zklink_refuses_place_before_foreground_io() {
    let (mut e, _) = ready_with_provider(true);
    let actions = place(&mut e, vec![order(serde_json::json!({}))]);
    assert!(
        !actions.iter().any(|a| matches!(
            a,
            Action::Http(_) | Action::ManagedHttp(_) | Action::Sign { .. }
        )),
        "unsupported placement must refuse before foreground I/O"
    );
    assert_eq!(actions.iter().filter(|a|matches!(a,Action::Notice(Notice::CommandFailed {command:42,error})
        if error.kind==Some(safe_cex_engine::ErrorKind::Unsupported) && error.outcome==Some(safe_cex_engine::Outcome::NotSent))).count(),1);
}
#[test]
fn managed_provider_without_zklink_refuses_entire_amend_before_cancel() {
    let (mut e, socket) = ready_with_provider(true);
    parent_update(&mut e, socket, NOW + 5., 6., "OPEN", true);
    e.drain_actions().for_each(drop);
    e.handle(
        NOW + 10.,
        Event::Command(Command::AmendOrder {
            command: 99,
            id: "parent".into(),
            price: Some(59000.),
            amount: None,
        }),
    );
    let actions = e.drain_actions().collect::<Vec<_>>();
    assert!(
        !actions.iter().any(|a| matches!(
            a,
            Action::Http(_) | Action::ManagedHttp(_) | Action::Sign { .. }
        )),
        "whole-command capability must precede the amend cancel"
    );
    assert_eq!(actions.iter().filter(|a|matches!(a,Action::Notice(Notice::CommandFailed {command:99,error})
        if error.kind==Some(safe_cex_engine::ErrorKind::Unsupported) && error.outcome==Some(safe_cex_engine::Outcome::NotSent))).count(),1);
    assert_eq!(
        e.store().order("parent").unwrap().status,
        safe_cex_engine::model::OrderStatus::Open
    );
}

#[test]
fn non_success_status_with_code_zero_never_accepts_or_changes_leverage() {
    let mut e = ready();
    let before = e.store().setting("BTCUSDT").unwrap().leverage;
    e.handle(NOW + 10., Event::Command(hmac_setting()));
    let first = requests(&mut e).remove(0);
    e.handle(
        NOW + 11.,
        Event::HttpResponse {
            request: first.id,
            response: Response {
                status: 400,
                headers: "",
                body: r#"{"code":0,"data":null}"#,
            },
        },
    );
    let out = actions(&mut e);
    assert_eq!(out.iter().filter(|action| matches!(action, Action::Notice(Notice::CommandFailed { command: 43, error }) if error.outcome == Some(safe_cex_engine::Outcome::Unknown))).count(), 1);
    assert!(
        !out.iter()
            .any(|action| matches!(action, Action::Notice(Notice::CommandDone { .. })))
    );
    assert_eq!(e.store().setting("BTCUSDT").unwrap().leverage, before);
}

#[test]
fn quoted_refusal_codes_share_the_integer_code_table_and_message() {
    for code in ["401", "429"] {
        let mut e = ready();
        e.handle(NOW + 10., Event::Command(hmac_cancel()));
        let first = requests(&mut e).remove(0);
        response(
            &mut e,
            &first,
            NOW + 11.,
            &format!(r#"{{"code":"{code}","msg":"native refusal"}}"#),
        );
        let out = actions(&mut e);
        let error = out
            .iter()
            .find_map(|action| match action {
                Action::Notice(Notice::CommandFailed { command: 43, error }) => Some(error),
                _ => None,
            })
            .unwrap();
        let outcome = if code == "429" {
            safe_cex_engine::Outcome::Unknown
        } else {
            safe_cex_engine::Outcome::Rejected
        };
        assert_eq!(error.outcome, Some(outcome));
        assert_eq!(error.venue_code.as_deref(), Some(code));
        assert_eq!(error.venue_message.as_deref(), Some("native refusal"));
        assert_eq!(
            error.message,
            format!("ApeX Omni request failed [{code}]: native refusal")
        );
    }
}

#[test]
fn accepted_cancel_ids_survive_the_next_cancel_transport_loss() {
    let mut e = ready();
    e.handle(
        NOW + 10.,
        Event::Command(Command::CancelOrders {
            command: 43,
            ids: vec!["one".into(), "two".into()],
        }),
    );
    let first = requests(&mut e).remove(0);
    response(&mut e, &first, NOW + 11., r#"{"code":0,"data":null}"#);
    let second = requests(&mut e).remove(0);
    e.handle(
        NOW + 12.,
        Event::HttpFailed {
            request: second.id,
            error: "lost after dispatch",
        },
    );
    let out = actions(&mut e);
    let error = out
        .iter()
        .find_map(|action| match action {
            Action::Notice(Notice::CommandFailed { command: 43, error }) => Some(error),
            _ => None,
        })
        .unwrap();
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
    assert_eq!(error.partial.as_ref().unwrap().order_ids, ["one"]);
}

#[test]
fn late_cancel_ack_preserves_uncertainty_without_bypassing_native_read_fences() {
    for update_after_release in [false, true] {
        let (mut e, socket) = ready_with_socket();
        parent_update(&mut e, socket, NOW + 5., 0., "OPEN", true);
        e.drain_actions().for_each(drop);
        e.handle(
            NOW + 10.,
            Event::Command(Command::CancelOrders {
                command: 43,
                ids: vec!["parent".into()],
            }),
        );
        let issued = actions(&mut e);
        let (timer, deadline) = issued
            .iter()
            .filter_map(|action| match action {
                Action::SetTimer { timer, at_ms } if *at_ms > NOW + 10. => Some((*timer, *at_ms)),
                _ => None,
            })
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .unwrap();
        let first = http(issued).remove(0);
        e.handle(deadline, Event::TimerFired { timer });
        let terminal = actions(&mut e);
        assert_eq!(
            terminal
                .iter()
                .filter(|action| matches!(
                    action,
                    Action::Notice(Notice::CommandFailed { command: 43, .. })
                ))
                .count(),
            1
        );
        if update_after_release {
            parent_update(&mut e, socket, deadline + 1., 1., "OPEN", true);
            e.drain_actions().for_each(drop);
        }
        response(&mut e, &first, deadline + 2., r#"{"code":0,"data":null}"#);
        let late = actions(&mut e);
        assert!(!late.iter().any(|action| matches!(
            action,
            Action::Notice(Notice::CommandDone { .. } | Notice::CommandFailed { .. })
        )));
        assert_eq!(
            e.store().order("parent").unwrap().status,
            safe_cex_engine::model::OrderStatus::Open
        );
    }
}

/// A remote HMAC signer for writes. Account reads and SessionAuth answer
/// inline from the installed fixture; mutation signatures await a remote reply.
struct DelegatedHmac(Arc<dyn Signer>);
impl Signer for DelegatedHmac {
    fn sign(&self, _: SignRequest) -> SignFuture {
        Box::pin(std::future::pending())
    }
    fn sign_ready(&self, work: &SignRequest) -> Option<Result<SignResult, SignError>> {
        (matches!(work.context.method.as_str(), "GET" | "WS"))
            .then(|| self.0.sign_ready(work))
            .flatten()
    }
    fn can_sign(&self, _: &KeyRef, algorithm: Algorithm) -> Capability {
        if algorithm == Algorithm::HmacSha256 {
            Capability::Supported
        } else {
            Capability::Unsupported
        }
    }
}
fn remote_actions(e: &mut TestEngine) -> Vec<Action> {
    use safe_cex_engine::request_context::{Claim, HttpAction, Prepared};
    let now = e.now;
    e.inner.prepare_dispatch(now);
    let mut queue = std::collections::VecDeque::from(e.inner.drain_actions().collect::<Vec<_>>());
    let mut out = vec![];
    while let Some(action) = queue.pop_front() {
        match action {
            Action::ManagedHttp(action) => match *action {
                HttpAction::Prepare {
                    preparation,
                    request,
                    ..
                } => {
                    assert!(
                        !request
                            .headers
                            .iter()
                            .any(|(key, _)| key.starts_with("APEX-"))
                    );
                    e.inner.http_prepared(
                        now,
                        preparation,
                        Prepared {
                            id: request.id.0,
                            expires_at: None,
                        },
                    );
                }
                HttpAction::Bind {
                    permit, request, ..
                } => {
                    assert!(matches!(
                        e.inner.claim_http(now, permit),
                        Ok(Claim::Released(_))
                    ));
                    out.push(Action::Http(request));
                }
                HttpAction::BindGroup { .. } => {
                    panic!("ApeX fixture declares no Mutation barriers")
                }
                HttpAction::Cancel { .. } => {}
            },
            action => out.push(action),
        }
        queue.extend(e.inner.drain_actions().collect::<Vec<_>>());
    }
    out
}
fn remote_hmac_answer(
    work: &SignRequest,
    identity: &safe_cex_engine::signing::Identity,
) -> safe_cex_engine::signing::SignResult {
    use safe_cex_engine::signing::{Operation, PayloadPart};
    assert_eq!(work.context.venue, "apexomni");
    assert_eq!(work.context.method, "POST");
    assert_eq!(work.operations.len(), 3);
    assert!(
        matches!(&work.operations[0], Operation::Present { key } if key == &identity.credential)
    );
    assert!(
        matches!(&work.operations[1], Operation::Present { key } if Some(key) == identity.passphrase.as_ref())
    );
    let Operation::Sign {
        algorithm: Algorithm::HmacSha256,
        payload,
        ..
    } = &work.operations[2]
    else {
        panic!("remote wire must carry HMAC only")
    };
    let payload: Vec<_> = payload
        .iter()
        .flat_map(|part| match part {
            PayloadPart::Bytes { bytes } => bytes.clone(),
            _ => panic!("unexpected interpolation in HMAC-only wire"),
        })
        .collect();
    let suffix = match work.context.path.as_str() {
        "/api/v3/delete-order" => "POST/api/v3/delete-orderid=native-order",
        "/api/v3/set-initial-margin-rate" => {
            "POST/api/v3/set-initial-margin-rateinitialMarginRate=0.10000&symbol=BTC-USDT&token=USDT"
        }
        _ => panic!("unexpected remote command scope"),
    };
    assert_eq!(work.receipt.stamp_ms, Some(1_700_000_000_133.));
    assert_eq!(payload, format!("1700000000133{suffix}").as_bytes());
    // Node22 createHmac('sha256', Buffer.from('remote-only-secret').toString('base64')).
    // Both literal vectors are independent of the venue secret and Rust crypto.
    let hex = if work.context.path.ends_with("/delete-order") {
        "c8b02f8cf2463ea0b6592a3b12860b7a2c936fe21e08d256af04de52719f1b25"
    } else {
        "b4441fc36d7bde557de84e929c6824c035b876528d2fcb13b66fecd9c7de09c9"
    };
    let mac = hex
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect();
    safe_cex_engine::signing::SignResult::new(
        vec![
            b"remote-api-key".to_vec(),
            b"remote-passphrase".to_vec(),
            mac,
        ],
        work.receipt,
    )
}
#[test]
fn delegated_hmac_cancel_and_multipart_setting_release_only_after_remote_reply() {
    for command in [hmac_cancel(), hmac_setting()] {
        let (mut e, _) = ready_with_provider_mode(true, true);
        e.handle(NOW + 10., Event::Command(command));
        let staged = remote_actions(&mut e);
        assert!(
            !staged
                .iter()
                .any(|action| matches!(action, Action::Http(_)))
        );
        let (attempt, work) = staged
            .into_iter()
            .find_map(|action| match action {
                Action::Sign { attempt, work, .. } => Some((attempt, work)),
                _ => None,
            })
            .unwrap();
        let result = remote_hmac_answer(&work, e.identities().primary.as_ref().unwrap());
        let expected_mac = if work.context.path.ends_with("/delete-order") {
            "yLAvjPJGPqC2WSo7EoYLeiyTb+IeCNJWrwTeUnGfGyU="
        } else {
            "tEQfw2173lV96E6SnGgkwDW4dlKNL8sTtm/s2cfeCck="
        };
        e.handle(
            NOW + 11.,
            Event::Signed {
                attempt,
                result: Ok(result.clone()),
            },
        );
        let released = remote_actions(&mut e);
        let mut sent = http(released);
        assert_eq!(
            sent.len(),
            1,
            "one physical request follows the remote receipt"
        );
        let first = sent.remove(0);
        let headers: HashMap<_, _> = first
            .headers
            .iter()
            .map(|(key, value)| (*key, value.as_str()))
            .collect();
        assert_eq!(headers["APEX-SIGNATURE"], expected_mac);
        assert_eq!(headers["APEX-API-KEY"], "remote-api-key");
        assert_eq!(headers["APEX-PASSPHRASE"], "remote-passphrase");
        assert_eq!(headers["APEX-TIMESTAMP"], "1700000000133");
        assert_eq!(headers.len(), 5);
        if first.url.ends_with("/delete-order") {
            assert_eq!(
                headers["Content-Type"],
                "application/x-www-form-urlencoded; charset=UTF-8"
            );
            assert_eq!(first.body.as_deref(), Some("id=native-order"));
        } else {
            assert_eq!(
                headers["Content-Type"],
                "multipart/form-data; boundary=safe-cex-apexomni"
            );
            assert_eq!(
                first.body.as_deref(),
                Some(concat!(
                    "--safe-cex-apexomni\r\nContent-Disposition: form-data; name=\"symbol\"\r\n\r\nBTC-USDT\r\n",
                    "--safe-cex-apexomni\r\nContent-Disposition: form-data; name=\"token\"\r\n\r\nUSDT\r\n",
                    "--safe-cex-apexomni\r\nContent-Disposition: form-data; name=\"initialMarginRate\"\r\n\r\n0.10000\r\n",
                    "--safe-cex-apexomni--\r\n"
                ))
            );
        }
        e.handle(
            NOW + 12.,
            Event::Signed {
                attempt,
                result: Ok(result),
            },
        );
        assert!(
            !remote_actions(&mut e)
                .iter()
                .any(|action| matches!(action, Action::Http(_)))
        );
        response(&mut e, &first, NOW + 13., r#"{"code":0,"data":null}"#);
        let terminal = remote_actions(&mut e);
        assert_eq!(terminal.iter().filter(|action| matches!(action, Action::Notice(Notice::CommandDone { command:43, result }) if result == "[]")).count(), 1);
    }
}
#[test]
fn delegated_provider_refusal_is_typed_not_sent_before_http() {
    let (mut e, _) = ready_with_provider_mode(true, true);
    e.handle(NOW + 10., Event::Command(hmac_setting()));
    let staged = remote_actions(&mut e);
    assert!(
        !staged
            .iter()
            .any(|action| matches!(action, Action::Http(_)))
    );
    let attempt = staged
        .into_iter()
        .find_map(|action| match action {
            Action::Sign { attempt, .. } => Some(attempt),
            _ => None,
        })
        .unwrap();
    e.handle(
        NOW + 11.,
        Event::Signed {
            attempt,
            result: Err(safe_cex_engine::signing::SignError::Refused),
        },
    );
    let out = remote_actions(&mut e);
    assert!(!out.iter().any(|action| matches!(action, Action::Http(_))));
    assert_eq!(out.iter().filter(|action| matches!(action, Action::Notice(Notice::CommandFailed { command:43,error }) if error.kind == Some(safe_cex_engine::ErrorKind::InvalidInput) && error.outcome == Some(safe_cex_engine::Outcome::NotSent))).count(),1);
}

/// P1: an Unknown placement fences its symbol until a fresh order read proves
/// what happened. ApeX has no placement scope, so this fence engages only with
/// the engine's Phase B uncertainty marker (see RUST_CUTOVER_CALLERS.md).
#[test]
fn an_unknown_placement_fences_its_symbol_until_a_fresh_order_read() {
    fn place_at(
        e: &mut TestEngine,
        now: f64,
        command: safe_cex_engine::CommandId,
        client: &str,
    ) -> Vec<Action> {
        e.handle(
            now,
            Event::Command(Command::PlaceOrders {
                command,
                orders: vec![order(serde_json::json!({ "clientOrderId": client }))],
            }),
        );
        actions(e)
    }
    fn order_writes(actions: &[Action]) -> usize {
        actions
            .iter()
            .filter(|a| matches!(a, Action::Http(r) if r.url.ends_with("/v3/order")))
            .count()
    }
    fn refused_uncertain(actions: &[Action]) -> bool {
        actions.iter().any(|a| {
            matches!(a, Action::Notice(Notice::CommandFailed { error, .. })
                if error.message.contains("An earlier order hasn’t been confirmed"))
        })
    }
    fn open_orders_read(actions: Vec<Action>) -> HttpRequest {
        http(actions)
            .into_iter()
            .find(|r| r.url.ends_with("/v3/open-orders"))
            .expect("an open-orders read")
    }
    const EMPTY: &str = r#"{"code":0,"data":[]}"#;

    let (mut e, socket) = ready_with_socket();
    // An orders read dispatched before the placement: a socket order delta arms
    // the heal timer, whose read then stays in flight.
    ws(
        &mut e,
        socket,
        NOW + 5.0,
        r#"{"topic":"ws_zk_accounts_v3","type":"delta","contents":{"orders":[{"id":"other","symbol":"BTC-USDT","side":"BUY","type":"LIMIT","status":"OPEN","size":"0.001","price":"50000"}]}}"#,
    );
    let heal = actions(&mut e)
        .into_iter()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if at_ms == NOW + 1_005.0 => Some(timer),
            _ => None,
        })
        .expect("the order heal timer");
    e.handle(NOW + 1_010.0, Event::TimerFired { timer: heal });
    let stale = open_orders_read(actions(&mut e));

    let write = http(place_at(&mut e, NOW + 1_020.0, 42, "first"))
        .into_iter()
        .find(|r| r.url.ends_with("/v3/order"))
        .expect("the placement write");
    e.handle(
        NOW + 1_030.0,
        Event::HttpFailed {
            request: write.id,
            error: "connection reset after write",
        },
    );
    actions(&mut e);

    // Retry on the same symbol: refused NotSent, nothing posted.
    let retry = place_at(&mut e, NOW + 1_040.0, 43, "retry");
    assert!(
        refused_uncertain(&retry),
        "the retry must be refused while the placement is uncertain"
    );
    assert_eq!(order_writes(&retry), 0, "no write may leave while fenced");

    // TEAL-1409: a plain reduce-only stop or take profit only closes, so it goes out once what is
    // open was asked for. The same order without reduce-only, and a reduce-only close, stay held.
    for (command, kind, reduce_only, sent) in [
        (50, "stop_market", true, 1),
        (51, "take_profit_market", true, 1),
        (52, "stop_market", false, 0),
        (53, "limit", true, 0),
    ] {
        let case = format!("{kind} reduce-only {reduce_only}");
        let place_closing = |e: &mut TestEngine, command| {
            e.handle(
                NOW + 1_045.0,
                Event::Command(Command::PlaceOrders {
                    command,
                    orders: vec![order(serde_json::json!({
                        "type": kind, "side": "sell", "reduceOnly": reduce_only
                    }))],
                }),
            );
            actions(e)
        };
        let first = place_closing(&mut e, command);
        assert_eq!(order_writes(&first), 0, "{case}: before the read");
        e.positions_read(NOW + 1_045.0, "");
        let again = place_closing(&mut e, command + 10);
        assert_eq!(order_writes(&again), sent, "{case}");
        e.forget_positions_read();
        // ApeX writes one order at a time, so answer this one before the next.
        if let Some(write) = http(again).iter().find(|r| r.url.ends_with("/v3/order")) {
            assert_eq!(form(write)["reduceOnly"], "true", "{case}");
            response(
                &mut e,
                write,
                NOW + 1_046.0,
                r#"{"code":1,"msg":"refused"}"#,
            );
            actions(&mut e);
        }
    }

    // The stale read completes cleanly; it was dispatched before the mark.
    response(&mut e, &stale, NOW + 1_050.0, EMPTY);
    let after_stale = actions(&mut e);
    let fresh = open_orders_read(after_stale);
    let retry = place_at(&mut e, NOW + 1_060.0, 44, "retry-after-stale");
    assert!(
        refused_uncertain(&retry),
        "a stale read must not release the fence"
    );
    assert_eq!(order_writes(&retry), 0);

    // The owed fresh read releases it, and the retry places.
    response(&mut e, &fresh, NOW + 1_070.0, EMPTY);
    actions(&mut e);
    let retry = place_at(&mut e, NOW + 1_080.0, 45, "retry-after-fresh");
    assert!(
        !refused_uncertain(&retry),
        "a fresh clean read releases the fence"
    );
    assert_eq!(order_writes(&retry), 1, "the retry places once released");
}

/// The engine re-asks the hook while the placement stays uncertain; each re-ask must
/// join the fresh read in flight, and that read's clean answer releases.
#[test]
fn engine_re_asks_join_the_fresh_read_in_flight_and_its_clean_answer_releases() {
    const EMPTY: &str = r#"{"code":0,"data":[]}"#;
    let (mut e, _) = ready_with_socket();
    let mut timers: Vec<(safe_cex_engine::TimerId, f64)> = Vec::new();
    let take = |e: &mut TestEngine, timers: &mut Vec<(safe_cex_engine::TimerId, f64)>| {
        let actions = actions(e);
        for action in &actions {
            match action {
                Action::SetTimer { timer, at_ms } => timers.push((*timer, *at_ms)),
                Action::ClearTimer { timer } => timers.retain(|(t, _)| t != timer),
                _ => {}
            }
        }
        actions
    };
    let advance = |e: &mut TestEngine,
                   timers: &mut Vec<(safe_cex_engine::TimerId, f64)>,
                   to: f64,
                   out: &mut Vec<Action>| {
        while let Some(i) = timers.iter().position(|(_, at)| *at <= to) {
            let (timer, at) = timers.remove(i);
            e.handle(at.max(e.now), Event::TimerFired { timer });
            for action in actions(e) {
                match &action {
                    Action::SetTimer { timer, at_ms } => timers.push((*timer, *at_ms)),
                    Action::ClearTimer { timer } => timers.retain(|(t, _)| t != timer),
                    _ => {}
                }
                out.push(action);
            }
        }
        e.now = e.now.max(to);
    };
    let open_orders = |actions: &[Action]| {
        actions
            .iter()
            .filter(|a| matches!(a, Action::Http(r) if r.url.ends_with("/v3/open-orders")))
            .count()
    };
    let order_writes = |actions: &[Action]| {
        actions
            .iter()
            .filter(|a| matches!(a, Action::Http(r) if r.url.ends_with("/v3/order")))
            .count()
    };
    let refused = |actions: &[Action]| {
        actions.iter().any(|a| {
            matches!(a, Action::Notice(Notice::CommandFailed { error, .. })
                if error.message.contains("An earlier order hasn’t been confirmed"))
        })
    };
    let place =
        |e: &mut TestEngine, now: f64, command: safe_cex_engine::CommandId, client: &str| {
            e.handle(
                now,
                Event::Command(Command::PlaceOrders {
                    command,
                    orders: vec![order(serde_json::json!({ "clientOrderId": client }))],
                }),
            );
        };

    place(&mut e, NOW + 10.0, 42, "first");
    let write = http(take(&mut e, &mut timers))
        .into_iter()
        .find(|r| r.url.ends_with("/v3/order"))
        .expect("the placement write");
    e.handle(
        NOW + 20.0,
        Event::HttpFailed {
            request: write.id,
            error: "connection reset after write",
        },
    );
    // The seal's ask starts the fresh read; it stays unanswered.
    let fresh = http(take(&mut e, &mut timers))
        .into_iter()
        .find(|r| r.url.ends_with("/v3/open-orders"))
        .expect("the fresh reconcile read");

    let mut now = NOW + 20.0;
    for (i, wait) in [1_100.0, 2_100.0, 4_100.0].into_iter().enumerate() {
        now += wait;
        let mut fired = Vec::new();
        advance(&mut e, &mut timers, now, &mut fired);
        assert_eq!(
            open_orders(&fired),
            0,
            "re-ask {i} must not replace the fresh read"
        );
        place(
            &mut e,
            now,
            50 + i as safe_cex_engine::CommandId,
            "held-retry",
        );
        let retry = take(&mut e, &mut timers);
        assert!(
            refused(&retry),
            "the retry stays refused while the fresh read is held"
        );
        assert_eq!(order_writes(&retry), 0);
    }

    // The original fresh read answers clean: it releases, and the retry places.
    response(&mut e, &fresh, now + 10.0, EMPTY);
    take(&mut e, &mut timers);
    place(&mut e, now + 20.0, 60, "released-retry");
    let retry = take(&mut e, &mut timers);
    assert!(!refused(&retry), "the held fresh read releases the fence");
    assert_eq!(order_writes(&retry), 1, "the retry places once released");
}

#[test]
fn a_rejected_row_on_another_market_releases_the_fence() {
    let (mut e, _socket) = ready_with_socket();
    let place = |e: &mut TestEngine, now, command, client: &str| {
        e.handle(
            now,
            Event::Command(Command::PlaceOrders {
                command,
                orders: vec![order(serde_json::json!({ "clientOrderId": client }))],
            }),
        );
        actions(e)
    };
    let write = http(place(&mut e, NOW + 10.0, 42, "first"))
        .into_iter()
        .find(|r| r.url.ends_with("/v3/order"))
        .expect("the placement write");
    e.handle(
        NOW + 20.0,
        Event::HttpFailed {
            request: write.id,
            error: "connection reset after write",
        },
    );
    let fresh = http(actions(&mut e))
        .into_iter()
        .find(|r| r.url.ends_with("/v3/open-orders"))
        .expect("the reconcile read");
    response(
        &mut e,
        &fresh,
        NOW + 30.0,
        r#"{"code":0,"data":[{"id":"77","symbol":"SOL-USDT"}]}"#,
    );
    actions(&mut e);
    let retry = http(place(&mut e, NOW + 40.0, 43, "retry"));
    assert!(retry.iter().any(|r| r.url.ends_with("/v3/order")));
}

#[test]
fn cancel_all_goes_out_beside_an_unknown_placement() {
    let cancel_all = |e: &mut TestEngine, now: f64, command: safe_cex_engine::CommandId| {
        e.handle(
            now,
            Event::Command(Command::CancelSymbolOrders {
                command,
                symbol: "BTCUSDT".into(),
            }),
        );
        actions(e)
    };
    let cancels = |actions: &[Action]| {
        actions
            .iter()
            .filter(|a| matches!(a, Action::Http(r) if r.url.ends_with("/v3/delete-open-orders")))
            .count()
    };
    let (mut e, _) = ready_with_socket();
    e.handle(
        NOW + 10.0,
        Event::Command(Command::PlaceOrders {
            command: 42,
            orders: vec![order(serde_json::json!({ "clientOrderId": "first" }))],
        }),
    );
    let write = http(actions(&mut e))
        .into_iter()
        .find(|r| r.url.ends_with("/v3/order"))
        .expect("the placement write");
    e.handle(
        NOW + 20.0,
        Event::HttpFailed {
            request: write.id,
            error: "connection reset after write",
        },
    );
    actions(&mut e);
    let sent = cancel_all(&mut e, NOW + 30.0, 43);
    assert!(
        !sent
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 43, .. })))
    );
    assert_eq!(cancels(&sent), 1);
}

/// A coded 200: the listed code refuses and leaves no fence.
#[test]
fn documented_coded_refusal_leaves_no_fence() {
    use safe_cex_engine::Outcome;
    let mut e = ready();
    let first = http(place(&mut e, vec![order(serde_json::json!({}))])).remove(0);
    response(
        &mut e,
        &first,
        NOW + 11.0,
        r#"{"code":10002,"msg":"Your API key is wrong"}"#,
    );
    let settled = actions(&mut e);
    assert!(
        settled.iter().any(|a| matches!(a,
        Action::Notice(Notice::CommandFailed { command: 42, error })
            if error.outcome == Some(Outcome::Rejected))),
        "{settled:?}"
    );
    let next = place_with_id(&mut e, 43, vec![order(serde_json::json!({}))]);
    assert!(
        next.iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/v3/order")))
    );
}

/// An unlisted code stays Unknown, reads at once, and that read lifts the fence.
#[test]
fn unlisted_coded_placement_fence_clears_on_the_next_read() {
    let mut e = ready();
    let first = http(place(&mut e, vec![order(serde_json::json!({}))])).remove(0);
    response(
        &mut e,
        &first,
        NOW + 11.0,
        r#"{"code":987654,"msg":"unlisted native failure"}"#,
    );
    let read = http(actions(&mut e))
        .into_iter()
        .find(|r| r.url.ends_with("/v3/open-orders"))
        .expect("the read starts with the answer");
    let fenced = place_with_id(&mut e, 43, vec![order(serde_json::json!({}))]);
    assert!(
        fenced.iter().any(|a| matches!(a,
        Action::Notice(Notice::CommandFailed { command: 43, error })
            if error.message.contains("confirm"))),
        "{fenced:?}"
    );
    response(&mut e, &read, NOW + 12.0, r#"{"code":0,"data":[]}"#);
    let _ = actions(&mut e);
    let next = place_with_id(&mut e, 44, vec![order(serde_json::json!({}))]);
    assert!(
        next.iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/v3/order"))),
        "{next:?}"
    );
}

/// A resting sell stop at 55000 on the index beside a long. It is not reduce-only, so its edit still cancels first and
/// can put it back; a reduce-only one no longer does (TEAL-1158, `trading/stop_first.rs`).
fn resting_stop(e: &mut TestEngine, socket: SocketId, filled: f64) {
    resting_stop_of(e, socket, filled, "STOP_LIMIT", false);
}
fn resting_stop_of(e: &mut TestEngine, socket: SocketId, filled: f64, kind: &str, reduces: bool) {
    ws(
        e,
        socket,
        NOW + 5.0,
        &format!(
            r#"{{"topic":"ws_zk_accounts_v3","type":"snapshot","contents":{{"orders":[{{"id":"stop","symbol":"BTC-USDT","side":"SELL","type":"{kind}","status":"UNTRIGGERED","size":"10","price":"54725","triggerPrice":"55000","triggerPriceType":"INDEX","reduceOnly":{reduces},"cumSuccessFillSize":"{filled}","updatedAt":{}}}]}}}}"#,
            NOW + 5.0
        ),
    );
    e.store_mut().set_positions(vec![long_position()]);
    e.drain_actions().for_each(drop);
}
fn long_position() -> safe_cex_engine::model::Position {
    use safe_cex_engine::model::*;
    Position {
        id: "BTCUSDT:long".into(),
        symbol: "BTCUSDT".into(),
        side: PositionSide::Long,
        entry_price: 60000.0,
        notional: 600000.0,
        leverage: 10.0,
        margin_type: Some(MarginType::Cross),
        position_mode: Some(PositionMode::Hedged),
        unrealized_pnl: 0.0,
        realized_pnl: None,
        contracts: 10.0,
        liquidation_price: 0.0,
        margin_size: None,
        last_update: None,
    }
}
fn amend_command(e: &mut TestEngine, id: &str, price: f64) {
    e.handle(
        NOW + 10.0,
        Event::Command(Command::AmendOrder {
            command: 99,
            id: id.into(),
            price: Some(price),
            amount: None,
        }),
    );
}
fn amend_to(e: &mut TestEngine, id: &str, price: f64) -> Vec<HttpRequest> {
    amend_command(e, id, price);
    past_separate_legs(e)
}
fn failure_of(out: &[Action]) -> safe_cex_engine::VenueError {
    out.iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandFailed { command: 99, error }) => Some(error.clone()),
            _ => None,
        })
        .expect("a failure")
}
fn placements(requests: &[HttpRequest]) -> Vec<&HttpRequest> {
    requests
        .iter()
        .filter(|r| r.url.ends_with("/v3/order") || r.url.ends_with("/v3/delete-order"))
        .collect()
}
// A definite non-rate refusal; rate limits never authorize a put-back.
const REFUSED: &str = r#"{"code":10002,"msg":"Requires Login: Your API key is wrong"}"#;
/// Amends the resting stop to 56000 and lands its cancel; its replacement is next.
fn to_stop_replacement(e: &mut TestEngine) -> HttpRequest {
    let cancel = amend_to(e, "stop", 56000.0).remove(0);
    assert!(cancel.url.ends_with("/v3/delete-order"), "{}", cancel.url);
    response(e, &cancel, NOW + 15.0, REAL_CANCEL);
    prove_cancel_of(e, "stop", "CANCELED");
    let replacement = requests(e).remove(0);
    assert_eq!(form(&replacement)["triggerPrice"], "56000");
    replacement
}

#[test]
fn a_stale_crossed_or_changed_stop_at_the_final_claim_cancels_nothing() {
    use safe_cex_engine::Outcome;
    for (case, why) in [
        ("stale", "index price reference is stale"),
        ("crossed", "already crossed the index price"),
        ("filled", "changed or filled before cancellation"),
    ] {
        let (mut e, socket) = ready_with_socket();
        resting_stop(&mut e, socket, 0.0);
        amend_command(&mut e, "stop", 56000.0);
        // Between planning and the cancel's final claim.
        match case {
            "stale" => e.now = NOW + 10.0 + 6_000.0,
            // The index fell through the new stop; last and mark did not.
            "crossed" => e
                .store_mut()
                .update_ticker("BTCUSDT", |t| t.index = 55900.0),
            _ => {
                e.store_mut().update_order("stop", |o| o.filled = 1.0);
            }
        }
        let out = actions(&mut e);
        assert!(
            placements(&http(out.clone())).is_empty(),
            "{case}: no cancel"
        );
        let error = failure_of(&out);
        assert!(
            error.message.contains("was not changed") && error.message.contains(why),
            "{case}: {}",
            error.message
        );
        assert_eq!(error.outcome, Some(Outcome::NotSent), "{case}");
        assert_eq!(error.protection, None, "{case}: never Unprotected");
        assert!(e.store().order("stop").is_some(), "{case}: untouched");
    }
}

#[test]
fn a_stop_veto_follows_the_index_source_not_the_mark() {
    for (index, mark, sent) in [(60000.0, 55000.0, true), (55900.0, 60000.0, false)] {
        let (mut e, socket) = ready_with_socket();
        resting_stop(&mut e, socket, 0.0);
        e.store_mut().update_ticker("BTCUSDT", |t| {
            t.index = index;
            t.mark = mark;
            t.last = mark;
        });
        let sent_cancel = amend_to(&mut e, "stop", 56000.0)
            .iter()
            .any(|r| r.url.ends_with("/v3/delete-order"));
        assert_eq!(sent_cancel, sent, "index {index}, mark and last {mark}");
    }
}

#[test]
fn a_resent_cancel_is_checked_again_at_its_own_claim() {
    let (mut e, socket) = ready_with_socket();
    resting_stop(&mut e, socket, 0.0);
    let cancel = amend_to(&mut e, "stop", 56000.0).remove(0);
    e.store_mut()
        .update_ticker("BTCUSDT", |t| t.index = 55900.0);
    response(
        &mut e,
        &cancel,
        NOW + 15.0,
        r#"{"code":20016,"msg":"signature expired"}"#,
    );
    let out = actions(&mut e);
    assert!(placements(&http(out.clone())).is_empty(), "no resend");
    let error = failure_of(&out);
    assert!(
        error.message.contains("already crossed the index price"),
        "{}",
        error.message
    );
    assert_eq!(error.protection, None);
}

#[test]
fn a_refused_stop_replacement_puts_the_original_back_once() {
    use safe_cex_engine::error::Protection;
    let (mut e, socket) = ready_with_socket();
    resting_stop(&mut e, socket, 0.0);
    let replacement = to_stop_replacement(&mut e);
    response(&mut e, &replacement, NOW + 200.0, REFUSED);
    let restore = requests(&mut e).remove(0);
    let fields = form(&restore);
    for (key, value) in [
        ("triggerPrice", "55000"),
        ("triggerPriceType", "INDEX"),
        ("side", "SELL"),
        ("size", "10"),
    ] {
        assert_eq!(fields[key], value, "{key}: the original, not the edit");
    }
    assert_ne!(fields["clientOrderId"], form(&replacement)["clientOrderId"]);
    response(&mut e, &restore, NOW + 201.0, REAL_PLACE);
    let out = actions(&mut e);
    let error = failure_of(&out);
    assert!(
        error.message.contains("is unchanged") && error.message.contains("put back"),
        "{}",
        error.message
    );
    assert_eq!(error.protection, Some(Protection::Restored));
    assert_ne!(
        error.outcome,
        Some(safe_cex_engine::Outcome::Unknown),
        "a proven cancel is never typed unknown"
    );
    assert!(placements(&http(out)).is_empty(), "one put-back only");
}

#[test]
fn a_refused_put_back_is_unprotected_and_never_retried() {
    use safe_cex_engine::error::Protection;
    let (mut e, socket) = ready_with_socket();
    resting_stop(&mut e, socket, 0.0);
    let replacement = to_stop_replacement(&mut e);
    response(&mut e, &replacement, NOW + 200.0, REFUSED);
    let restore = requests(&mut e).remove(0);
    response(&mut e, &restore, NOW + 201.0, REFUSED);
    let out = actions(&mut e);
    let error = failure_of(&out);
    assert!(
        error.message.contains("the put-back was refused too")
            && error.message.contains("re-place"),
        "{}",
        error.message
    );
    assert_eq!(error.protection, Some(Protection::Unprotected));
    assert!(placements(&http(out)).is_empty());
}

#[test]
fn an_unknown_stop_replacement_or_put_back_is_never_resent() {
    for unknown_put_back in [false, true] {
        let (mut e, socket) = ready_with_socket();
        resting_stop(&mut e, socket, 0.0);
        let mut call = to_stop_replacement(&mut e);
        if unknown_put_back {
            response(&mut e, &call, NOW + 200.0, REFUSED);
            call = requests(&mut e).remove(0);
        }
        e.handle(
            NOW + 201.0,
            Event::HttpFailed {
                request: call.id,
                error: "lost write response",
            },
        );
        let out = actions(&mut e);
        let error = failure_of(&out);
        assert_eq!(
            error.protection, None,
            "put-back unknown: {unknown_put_back}"
        );
        if unknown_put_back {
            assert!(
                error.message.contains("confirm")
                    && error
                        .message
                        .replace("Check your open orders", "Check Open Orders")
                        .contains("Check Open Orders"),
                "{}",
                error.message
            );
        }
        assert!(
            placements(&without_reconcile_read(http(out))).is_empty(),
            "no put-back or resend over an unknown"
        );
    }
}

#[test]
fn a_stop_that_filled_during_its_cancel_is_not_put_back() {
    use safe_cex_engine::error::Protection;
    {
        let (mut e, socket) = ready_with_socket();
        let replacement = {
            resting_stop(&mut e, socket, 0.0);
            let cancel = amend_to(&mut e, "stop", 56000.0).remove(0);
            response(&mut e, &cancel, NOW + 15.0, REAL_CANCEL);
            let (timer, at) = actions(&mut e)
                .into_iter()
                .find_map(|action| match action {
                    Action::SetTimer { timer, at_ms } => Some((timer, at_ms)),
                    _ => None,
                })
                .unwrap();
            e.handle(at, Event::TimerFired { timer });
            let read = requests(&mut e).remove(0);
            response(
                &mut e,
                &read,
                at,
                r#"{"data":{"id":"stop","status":"CANCELED","cumSuccessFillSize":"2"}}"#,
            );
            requests(&mut e).remove(0)
        };
        response(&mut e, &replacement, NOW + 200.0, REFUSED);
        let out = actions(&mut e);
        let error = failure_of(&out);
        assert!(
            error.message.contains("has no stop") && error.message.contains("please re-place it"),
            "{}",
            error.message
        );
        assert_eq!(error.protection, Some(Protection::Unprotected));
        assert!(placements(&http(out)).is_empty());
    }
}

#[test]
fn an_unproven_cancel_sends_no_replacement_or_put_back() {
    use safe_cex_engine::Outcome;
    for lost in [true, false] {
        let (mut e, socket) = ready_with_socket();
        resting_stop(&mut e, socket, 0.0);
        let cancel = amend_to(&mut e, "stop", 56000.0).remove(0);
        response(&mut e, &cancel, NOW + 15.0, REAL_CANCEL);
        // Lost reads are retried once; a cancel still open is read up to its bound.
        let reads = if lost { 2 } else { 31 };
        for _ in 0..reads {
            let (timer, at) = actions(&mut e)
                .into_iter()
                .find_map(|action| match action {
                    Action::SetTimer { timer, at_ms } => Some((timer, at_ms)),
                    _ => None,
                })
                .expect("a pause before the next proof read");
            e.handle(at, Event::TimerFired { timer });
            let read = requests(&mut e).remove(0);
            assert!(read.url.contains("/v3/order?id=stop"), "{}", read.url);
            if lost {
                e.handle(
                    at,
                    Event::HttpFailed {
                        request: read.id,
                        error: "lost proof read",
                    },
                );
            } else {
                response(
                    &mut e,
                    &read,
                    at,
                    r#"{"data":{"id":"stop","status":"OPEN","cumSuccessFillSize":"0"}}"#,
                );
            }
        }
        let out = actions(&mut e);
        let error = failure_of(&out);
        assert!(
            error.message.contains("wasn’t confirmed")
                && error.message.contains("confirm")
                && error
                    .message
                    .replace("Check your open orders", "Check Open Orders")
                    .contains("Check Open Orders"),
            "lost {lost}: {}",
            error.message
        );
        assert_eq!(error.outcome, Some(Outcome::Unknown), "lost {lost}");
        assert_eq!(error.protection, None);
        let sent = http(out);
        assert!(placements(&sent).is_empty(), "lost {lost}");
        assert!(
            sent.iter().any(|r| r.url.contains("/v3/open-orders")),
            "lost {lost}: the unknown original is reconciled: {:?}",
            sent.iter().map(|r| &r.url).collect::<Vec<_>>()
        );
    }
}

#[test]
fn cancels_of_the_original_during_and_after_its_put_back() {
    let (mut e, socket) = ready_with_socket();
    resting_stop(&mut e, socket, 0.0);
    let replacement = to_stop_replacement(&mut e);
    e.handle(
        NOW + 150.0,
        Event::Command(Command::CancelOrders {
            command: 8,
            ids: vec!["stop".into()],
        }),
    );
    let out = actions(&mut e);
    assert!(
        http(out).is_empty(),
        "a cancel during the amend waits for its answer"
    );
    response(&mut e, &replacement, NOW + 200.0, REFUSED);
    let restore = requests(&mut e).remove(0);
    response(&mut e, &restore, NOW + 201.0, REAL_PLACE);
    assert!(
        (requests(&mut e).iter()).any(|r| {
            r.url.ends_with("/v3/delete-order") && form(r)["id"] == "904952998325649712"
        }),
        "then it cancels the put-back"
    );
    // A screen still showing the original cancels it by its old id.
    e.handle(
        NOW + 300.0,
        Event::Command(Command::CancelOrders {
            command: 9,
            ids: vec!["stop".into()],
        }),
    );
    let out = actions(&mut e);
    assert!(
        !out.iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { .. })))
    );
    assert!(http(out).is_empty(), "the put-back's cancel is running");
}

/// The put-back is one attempt: a refusal the engine would otherwise resend
/// (20016) is never sent twice.
#[test]
fn a_put_back_is_one_attempt_on_the_wire() {
    use safe_cex_engine::error::Protection;
    let (mut e, socket) = ready_with_socket();
    resting_stop(&mut e, socket, 0.0);
    let replacement = to_stop_replacement(&mut e);
    response(&mut e, &replacement, NOW + 200.0, REFUSED);
    let restore = requests(&mut e).remove(0);
    response(
        &mut e,
        &restore,
        NOW + 201.0,
        r#"{"code":20016,"msg":"signature expired"}"#,
    );
    let out = actions(&mut e);
    assert!(placements(&http(out.clone())).is_empty(), "never resent");
    let error = failure_of(&out);
    assert!(
        error.message.contains("the put-back was refused too"),
        "{}",
        error.message
    );
    assert_eq!(error.protection, Some(Protection::Unprotected));
}

/// A put-back the engine seals on a 408 or 5xx says its outcome is unknown,
/// never the replacement's refusal and never to re-place a second stop.
#[test]
fn a_put_back_sealed_on_a_5xx_says_its_outcome_is_unknown() {
    for status in [408, 503] {
        let (mut e, socket) = ready_with_socket();
        resting_stop(&mut e, socket, 0.0);
        let replacement = to_stop_replacement(&mut e);
        response(&mut e, &replacement, NOW + 200.0, REFUSED);
        let restore = requests(&mut e).remove(0);
        response_status(&mut e, &restore, NOW + 201.0, status);
        let out = actions(&mut e);
        let error = failure_of(&out);
        assert!(
            error.message.contains("confirm")
                && error
                    .message
                    .replace("Check your open orders", "Check Open Orders")
                    .contains("Check Open Orders")
                && !error.message.contains("too many requests"),
            "{status}: {}",
            error.message
        );
        assert_eq!(
            error.outcome,
            Some(safe_cex_engine::Outcome::Unknown),
            "{status}"
        );
        assert_eq!(error.protection, None, "{status}");
        assert!(
            placements(&without_reconcile_read(http(out))).is_empty(),
            "{status}: never resent"
        );
    }
}

/// A put-back refused before it is sent (it cannot be signed) never reached
/// ApeX: the stop was removed and must be re-placed, not "both refused".
#[test]
fn a_put_back_refused_before_sending_says_the_stop_was_removed() {
    use safe_cex_engine::error::Protection;
    // The provider signs one order placement (the replacement), then refuses.
    let placements_signed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = placements_signed.clone();
    let (mut e, socket) = ready_with_signer(false, |provider| {
        Arc::new(RefusesLaterPlacements(provider, counter))
    });
    resting_stop(&mut e, socket, 0.0);
    let replacement = to_stop_replacement(&mut e);
    response(&mut e, &replacement, NOW + 200.0, REFUSED);
    let out = actions(&mut e);
    let error = failure_of(&out);
    assert!(
        error.message.contains("has no stop")
            && error.message.contains("please re-place it")
            && !error.message.contains("the put-back was refused too"),
        "{}",
        error.message
    );
    assert_eq!(error.protection, Some(Protection::Unprotected));
    assert!(placements(&http(out)).is_empty(), "nothing was sent");
}

/// Signs through `0` until it has signed one order placement; refuses later ones.
struct RefusesLaterPlacements(Arc<dyn Signer>, Arc<std::sync::atomic::AtomicUsize>);
impl Signer for RefusesLaterPlacements {
    fn sign(&self, request: SignRequest) -> SignFuture {
        self.0.sign(request)
    }
    fn sign_ready(&self, work: &SignRequest) -> Option<Result<SignResult, SignError>> {
        if work.context.method == "POST" && work.context.path.ends_with("/v3/order") {
            let signed = self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if signed >= 1 {
                return Some(Err(SignError::Refused));
            }
        }
        self.0.sign_ready(work)
    }
    fn can_sign(&self, key: &KeyRef, algorithm: Algorithm) -> Capability {
        self.0.can_sign(key, algorithm)
    }
}

/// An edit or put-back keeps the original's native type: a STOP_MARKET stays
/// one (a STOP_LIMIT may not fill through a gap); a STOP_LIMIT stays a limit.
#[test]
fn a_stop_edit_and_its_put_back_keep_the_native_order_type() {
    for kind in ["STOP_MARKET", "STOP_LIMIT"] {
        let (mut e, socket) = ready_with_socket();
        resting_stop_of(&mut e, socket, 0.0, kind, false);
        let cancel = amend_to(&mut e, "stop", 56000.0).remove(0);
        response(&mut e, &cancel, NOW + 15.0, REAL_CANCEL);
        prove_cancel_of(&mut e, "stop", "CANCELED");
        let replacement = requests(&mut e).remove(0);
        assert_eq!(form(&replacement)["type"], kind, "the edit");
        response(&mut e, &replacement, NOW + 200.0, REFUSED);
        let restore = requests(&mut e).remove(0);
        assert_eq!(form(&restore)["type"], kind, "the put-back");
        assert_eq!(form(&restore)["triggerPrice"], "55000");
    }
}

#[test]
fn ambiguous_rate_code_cannot_restore_protection() {
    let (mut e, socket) = ready_with_socket();
    resting_stop(&mut e, socket, 0.0);
    let replacement = to_stop_replacement(&mut e);
    response(
        &mut e,
        &replacement,
        NOW + 200.0,
        r#"{"code":429,"msg":"too many requests"}"#,
    );
    let out = actions(&mut e);
    assert!(
        placements(&http(out.clone())).is_empty(),
        "native rate code issued another place: {:?}",
        out
    );
    let error = failure_of(&out);
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
    assert_eq!(error.protection, None);
}

#[test]
fn ambiguous_signature_code_cannot_resend() {
    let mut e = ready();
    e.handle(NOW + 10., Event::Command(hmac_cancel()));
    let first = requests(&mut e).remove(0);
    e.handle(
        NOW + 11.,
        Event::HttpResponse {
            request: first.id,
            response: Response {
                status: 429,
                headers: "",
                body: r#"{"code":20016,"msg":"signature refused"}"#,
            },
        },
    );
    let out = actions(&mut e);
    assert!(
        http(out.clone())
            .iter()
            .all(|r| r.method == safe_cex_engine::Method::Get),
        "ambiguous status resends: {:?}",
        out
    );
    let error = out
        .iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandFailed { command: 43, error }) => Some(error),
            _ => None,
        })
        .expect("terminal failure");
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
}
#[test]
fn unproven_signature_control() {
    let mut e = ready();
    e.handle(NOW + 10., Event::Command(hmac_cancel()));
    let first = requests(&mut e).remove(0);
    e.handle(
        NOW + 11.,
        Event::HttpResponse {
            request: first.id,
            response: Response {
                status: 503,
                headers: "",
                body: r#"{"code":20016,"msg":"signature refused"}"#,
            },
        },
    );
    let out = requests(&mut e);
    assert!(
        out.iter().all(|r| r.method == safe_cex_engine::Method::Get),
        "ambiguous status resends: {:?}",
        out
    );
}

#[test]
fn ambiguous_protective_cancel_cannot_resend_or_create() {
    let (mut e, socket) = ready_with_socket();
    resting_stop(&mut e, socket, 0.0);
    let cancel = amend_to(&mut e, "stop", 56000.0).remove(0);
    e.handle(
        NOW + 15.0,
        Event::HttpResponse {
            request: cancel.id,
            response: Response {
                status: 429,
                headers: "",
                body: r#"{"code":20016,"msg":"signature expired"}"#,
            },
        },
    );
    let out = actions(&mut e);
    assert!(
        placements(&http(out.clone())).is_empty(),
        "ambiguous cancel sent another write: {out:?}"
    );
    let error = failure_of(&out);
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
    assert_eq!(error.protection, None);
    assert!(e.store().order("stop").is_some());
}

#[test]
fn ambiguous_put_back_cannot_claim_unprotected_or_resend() {
    for (status, code) in [(200, 429), (429, 20016)] {
        let (mut e, socket) = ready_with_socket();
        resting_stop(&mut e, socket, 0.0);
        let replacement = to_stop_replacement(&mut e);
        response(
            &mut e,
            &replacement,
            NOW + 200.0,
            r#"{"code":10002,"msg":"Requires Login: Your API key is wrong"}"#,
        );
        let restore = requests(&mut e).remove(0);
        let body = format!(r#"{{"code":{code},"msg":"uncertain write"}}"#);
        e.handle(
            NOW + 201.0,
            Event::HttpResponse {
                request: restore.id,
                response: Response {
                    status,
                    headers: "",
                    body: &body,
                },
            },
        );
        let out = actions(&mut e);
        assert!(
            placements(&http(out.clone())).is_empty(),
            "{status}/{code}: {out:?}"
        );
        let error = failure_of(&out);
        assert_eq!(
            error.outcome,
            Some(safe_cex_engine::Outcome::Unknown),
            "{status}/{code}: {error:?}"
        );
        assert_eq!(error.protection, None, "{status}/{code}: {error:?}");
        assert!(
            error
                .message
                .replace("Check your open orders", "Check Open Orders")
                .contains("Check Open Orders"),
            "{error:?}"
        );
    }
}

#[test]
fn engine_ambiguity_rate_code_cannot_restore_protection() {
    let (mut e, socket) = ready_with_socket();
    resting_stop(&mut e, socket, 0.0);
    let replacement = to_stop_replacement(&mut e);
    response(
        &mut e,
        &replacement,
        NOW + 200.0,
        r#"{"code":429,"msg":"too many requests"}"#,
    );
    let out = requests(&mut e);
    assert!(
        placements(&out).is_empty(),
        "native rate code issued another place: {:?}",
        out
    );
}

#[test]
fn engine_ambiguity_429_signature_code_cannot_resend() {
    let mut e = ready();
    e.handle(NOW + 10., Event::Command(hmac_cancel()));
    let first = requests(&mut e).remove(0);
    e.handle(
        NOW + 11.,
        Event::HttpResponse {
            request: first.id,
            response: Response {
                status: 429,
                headers: "",
                body: r#"{"code":20016,"msg":"signature refused"}"#,
            },
        },
    );
    let out = requests(&mut e);
    assert!(
        out.iter().all(|r| r.method == safe_cex_engine::Method::Get),
        "ambiguous status resends: {:?}",
        out
    );
}

/// A released 20016 grants one resend; when its signature is then refused, the
/// engine journal alone seals the placement Unknown and reports it exactly once.
#[test]
fn a_refused_resend_signature_after_a_signature_rejection_reports_unknown_once() {
    use safe_cex_engine::Outcome;
    use safe_cex_engine::test_support::{RefusingSigner, outcome_unknown_events};
    let refuse = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (mut e, _) = ready_with_signer(false, |inner| {
        Arc::new(RefusingSigner {
            inner,
            refuse: refuse.clone(),
        })
    });
    let first = http(place(&mut e, vec![order(serde_json::json!({}))])).remove(0);
    refuse.store(true, std::sync::atomic::Ordering::SeqCst);
    e.handle(
        NOW + 11.0,
        Event::HttpResponse {
            request: first.id,
            response: Response {
                status: 200,
                headers: "",
                body: r#"{"code":20016,"msg":"signature invalid"}"#,
            },
        },
    );
    let failed = actions(&mut e);
    assert!(
        without_reconcile_read(http(failed.clone())).is_empty(),
        "the resend was refused unsigned"
    );
    let error = failed
        .iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandFailed { command: 42, error }) => Some(error),
            _ => None,
        })
        .expect("one terminal");
    assert_eq!(error.outcome, Some(Outcome::Unknown), "{error:?}");
    let events = outcome_unknown_events(&failed);
    assert_eq!(events.len(), 1, "{events:?}");
    let fields = &events[0].fields;
    assert!(
        fields.contains(&("request", first.id.0.to_string().into())),
        "{fields:?}"
    );
    assert!(fields.contains(&("status", 200u16.into())), "{fields:?}");
    e.now += 1_000.0;
    assert!(outcome_unknown_events(&actions(&mut e)).is_empty());
}

#[test]
fn trade_dispatch_has_no_panic_arm() {
    // venues/apexomni/tests
    assert!(!include_str!("../src/trading.rs").contains("Err(_) => unreachable!(),"));
}

/// The accepted order reaches the stream later than its ack, so a list read out meanwhile
/// may lack it: that read covers nothing, and the next one does.
#[test]
fn a_placement_acked_while_an_orders_read_is_out_leaves_that_read_without_a_cover() {
    fn ask(e: &mut TestEngine, serial: u8) -> HttpRequest {
        e.handle(
            NOW + 5.0,
            Event::Command(Command::Venue {
                command: 900 + u32::from(serial),
                action: safe_cex_engine::VenueAction::RefreshOrdersWithToken {
                    symbols: Some(vec!["BTCUSDT".into()]),
                    token: format!("01234567-89ab-4def-8123-456789abcdef-00000000000{serial}"),
                },
            }),
        );
        requests(e)
            .into_iter()
            .find(|r| r.url.ends_with("/v3/open-orders"))
            .expect("an open-orders read")
    }
    fn covered(e: &mut TestEngine) -> bool {
        use safe_cex_engine::wire::{section, sections};
        sections(e.snapshot_frame(NOW + 40.0)).any(|(kind, _)| kind == section::ORDERS_READ_TOKEN)
    }
    const EMPTY: &str = r#"{"code":0,"data":[]}"#;
    let mut control = ready();
    let read = ask(&mut control, 1);
    response(&mut control, &read, NOW + 30.0, EMPTY);
    assert!(covered(&mut control));

    let mut e = ready();
    let read = ask(&mut e, 1);
    let write = http(place(&mut e, vec![order(serde_json::json!({}))]))
        .into_iter()
        .find(|r| r.url.ends_with("/v3/order"))
        .expect("the placement write");
    response(
        &mut e,
        &write,
        NOW + 20.0,
        r#"{"code":0,"data":{"id":"accepted"}}"#,
    );
    response(&mut e, &read, NOW + 30.0, EMPTY);
    assert!(!covered(&mut e));
}

/// Reuses the first order signature: 340 real ones take minutes, and no test reads them.
struct FirstSignature(Arc<dyn Signer>, std::sync::Mutex<Option<Vec<Vec<u8>>>>);
impl Signer for FirstSignature {
    fn sign(&self, work: SignRequest) -> SignFuture {
        self.0.sign(work)
    }
    fn immediate(&self) -> bool {
        self.0.immediate()
    }
    fn sign_ready(&self, work: &SignRequest) -> Option<Result<SignResult, SignError>> {
        if !(work.operations.iter())
            .any(|o| matches!(o, Operation::Sign { algorithm, .. } if *algorithm != Algorithm::HmacSha256)) {
            return self.0.sign_ready(work);
        }
        let mut first = self.1.lock().unwrap();
        if let Some(values) = first.clone() {
            return Some(Ok(SignResult::new(values, work.receipt)));
        }
        let signed = self.0.sign_ready(work)?;
        *first = signed.as_ref().ok().map(|signed| signed.values.clone());
        Some(signed)
    }
    fn can_sign(&self, key: &KeyRef, algorithm: Algorithm) -> Capability {
        self.0.can_sign(key, algorithm)
    }
}
/// TEAL-1219: what one command holds stays inside 300 orders a minute without spacing them.
#[test]
fn a_long_scaled_order_is_placed_whole_or_refused_with_the_reason() {
    for legs in [100, 127, 340] {
        let (mut e, _) =
            ready_with_signer(false, |s| Arc::new(FirstSignature(s, Default::default())));
        let orders = (0..legs).map(|_| order(serde_json::json!({}))).collect();
        let ladder = safe_cex_engine::test_support::ladder(&mut e.inner, NOW, orders, |r, n| {
            r.url
                .contains("/order")
                .then(|| REAL_PLACE.replace("904952998325649712", &format!("90495299832564{n:04}")))
        });

        if legs > 127 {
            let refused = ladder.result.unwrap_err();
            assert_eq!(refused.outcome, Some(safe_cex_engine::Outcome::NotSent));
            assert_eq!(
                refused.message,
                "Up to 127 ApeX orders can go at once and this needs 340. Use fewer orders."
            );
            assert!(ladder.sent.is_empty());
            continue;
        }
        assert_eq!(ladder.placed(), legs);
        assert_eq!(ladder.sent.len(), legs);
        assert!(
            ladder.most_in(60_000.) <= 300,
            "{}",
            ladder.most_in(60_000.)
        );
    }
}

/// The separate legs of a partly filled entry, up to the first request after them.
fn part_filled(filled: f64) -> (TestEngine, SocketId) {
    let (mut e, socket) = ready_with_socket();
    parent_update(&mut e, socket, NOW + 5.0, filled, "OPEN", true);
    e.drain_actions().for_each(drop);
    (e, socket)
}
fn edit(e: &mut TestEngine, id: &str, price: Option<f64>, amount: Option<f64>) -> HttpRequest {
    let (command, id) = (99, id.into());
    let command = Command::AmendOrder {
        command,
        id,
        price,
        amount,
    };
    e.handle(NOW + 10.0, Event::Command(command));
    next_write(e)
}
/// Answers a leg's placement and one read of it.
fn answer_leg(e: &mut TestEngine, leg: &HttpRequest, id: &str, status: &str) {
    let at = e.now;
    response(e, leg, at, &format!(r#"{{"data":{{"id":"{id}"}}}}"#));
    let read = next_write(e);
    assert!(read.url.ends_with(&format!("/v3/order?id={id}")));
    response(e, &read, at, &order_answer(id, status));
}

#[test]
fn editing_an_order_keeps_the_stop_for_the_part_that_already_filled() {
    for (id, price, amount, stop, left) in [
        ("parent", Some(59000.0), None, "50000", "4"),
        ("parent", None, Some(12.0), "50000", "6"),
        ("parent", None, Some(8.0), "50000", "2"),
        ("parent__stop_loss", Some(51000.0), None, "51000", "4"),
    ] {
        let (mut e, _) = part_filled(6.0);
        let leg = edit(&mut e, id, price, amount);
        let fields = form(&leg);
        assert!(leg.url.ends_with("/v3/order"));
        assert_eq!(fields["type"], "STOP_MARKET");
        assert_eq!(fields["side"], "SELL");
        assert_eq!(fields["size"], "6");
        assert_eq!(fields["triggerPrice"], stop);
        assert_eq!(fields["triggerPriceType"], "INDEX");
        assert_eq!(fields["reduceOnly"], "true");
        answer_leg(&mut e, &leg, "own-stop", "UNTRIGGERED");
        let leg = next_write(&mut e);
        let fields = form(&leg);
        assert_eq!(fields["type"], "TAKE_PROFIT_MARKET");
        assert_eq!(fields["size"], "6");
        assert_eq!(fields["triggerPrice"], "65000");
        assert_eq!(fields["triggerPriceType"], "MARKET");
        answer_leg(&mut e, &leg, "own-profit", "UNTRIGGERED");
        let cancel = next_write(&mut e);
        assert!(cancel.url.ends_with("/v3/delete-order"));
        response(&mut e, &cancel, NOW + 15.0, REAL_CANCEL);
        prove_cancel(&mut e);
        let replacement = next_write(&mut e);
        let fields = form(&replacement);
        assert_eq!(fields["size"], left);
        assert_eq!(fields["slSize"], left);
        assert_eq!(fields["slTriggerPrice"], stop);
        response(
            &mut e,
            &replacement,
            NOW + 200.0,
            r#"{"data":{"id":"new"}}"#,
        );
        // The result names the order that replaced it, not the separate legs.
        assert!(
            actions(&mut e).iter().any(|action| matches!(action,
            Action::Notice(Notice::CommandDone { command: 99, result }) if result == r#"["new"]"#))
        );
    }
}

#[test]
fn an_unfilled_order_is_edited_without_separate_legs() {
    let (mut e, _) = part_filled(0.0);
    let cancel = edit(&mut e, "parent", Some(59000.0), None);
    assert!(cancel.url.ends_with("/v3/delete-order"));
}

#[test]
fn an_edit_waits_until_the_separate_stop_is_proven() {
    use safe_cex_engine::Outcome;
    // Refused at once, cancelled by ApeX, no answer, and never decided.
    for case in ["refused", "cancelled", "lost", "pending"] {
        let (mut e, _) = part_filled(6.0);
        let leg = edit(&mut e, "parent", Some(59000.0), None);
        match case {
            "refused" => response(&mut e, &leg, NOW + 11.0, REFUSED),
            "cancelled" => answer_leg(&mut e, &leg, "own-stop", "CANCELED"),
            "lost" => e.handle(
                NOW + 11.0,
                Event::HttpFailed {
                    request: leg.id,
                    error: "lost",
                },
            ),
            _ => answer_leg(&mut e, &leg, "own-stop", "PENDING"),
        }
        let mut out = actions(&mut e);
        for _ in 0..40 {
            assert!(
                placements(&http(out.clone())).is_empty(),
                "{case}: a write followed"
            );
            let Some((timer, at)) = out.iter().find_map(|action| match action {
                Action::SetTimer { timer, at_ms } if case == "pending" => Some((*timer, *at_ms)),
                _ => None,
            }) else {
                break;
            };
            e.handle(at, Event::TimerFired { timer });
            for read in requests(&mut e)
                .iter()
                .filter(|r| r.url.contains("/v3/order?id="))
            {
                response(&mut e, read, at, &order_answer("own-stop", "PENDING"));
            }
            out = actions(&mut e);
            if out
                .iter()
                .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { .. })))
            {
                break;
            }
        }
        let error = failure_of(&out);
        assert!(
            error
                .message
                .starts_with("Your BTCUSDT order was not changed"),
            "{case}: {}",
            error.message
        );
        let unknown = matches!(case, "lost" | "pending");
        assert_eq!(
            error.message.contains("may still be open"),
            unknown,
            "{case}: {}",
            error.message
        );
        assert_eq!(error.outcome == Some(Outcome::Unknown), unknown, "{case}");
        assert!(e.store().order("parent").is_some(), "{case}");
    }
}

#[test]
fn a_fill_during_the_cancel_gets_its_own_stop_before_the_replacement() {
    for refused in [false, true] {
        let (mut e, socket) = part_filled(0.0);
        let cancel = edit(&mut e, "parent", Some(59000.0), None);
        parent_update(&mut e, socket, NOW + 12.0, 3.0, "CANCELED", false);
        e.drain_actions().for_each(drop);
        response(&mut e, &cancel, NOW + 15.0, REAL_CANCEL);
        let leg = next_write(&mut e);
        assert_eq!(form(&leg)["size"], "3");
        assert_eq!(form(&leg)["triggerPrice"], "50000");
        if refused {
            response(&mut e, &leg, NOW + 16.0, REFUSED);
            let out = actions(&mut e);
            let error = failure_of(&out);
            assert!(
                error
                    .message
                    .contains("3 BTC filled in the meantime and has no stop"),
                "{}",
                error.message
            );
            assert_eq!(
                error.protection,
                Some(safe_cex_engine::error::Protection::Unprotected)
            );
            assert!(placements(&http(out)).is_empty());
        } else {
            answer_leg(&mut e, &leg, "late-stop", "UNTRIGGERED");
            assert_eq!(form(&past_separate_legs(&mut e).remove(0))["size"], "7");
        }
    }
}

/// The next request, which must be a read of `what`, answered with `status` for `id`.
fn answer_read(e: &mut TestEngine, what: &str, id: &str, status: &str) {
    let read = next_write(e);
    assert!(read.url.ends_with(what), "{} is not {what}", read.url);
    // The price of the leg ApeX makes of a whole fill.
    let (trigger, source) = if what.ends_with("own-tp") {
        ("65000", "MARKET")
    } else {
        ("50000", "INDEX")
    };
    let at = e.now;
    response(
        e,
        &read,
        at,
        &format!(
            r#"{{"data":{{"id":"{id}","status":"{status}","size":"10","triggerPrice":"{trigger}","triggerPriceType":"{source}","cumSuccessFillSize":"0"}}}}"#
        ),
    );
}
fn next_write(e: &mut TestEngine) -> HttpRequest {
    loop {
        let out = actions(e);
        let shown = out
            .iter()
            .map(|a| match a {
                Action::Notice(Notice::CommandFailed { error, .. }) => error.message.clone(),
                other => format!("{other:?}"),
            })
            .collect::<Vec<_>>();
        let (lists, mut next): (Vec<_>, Vec<_>) = http(out)
            .into_iter()
            .partition(|request| request.url.ends_with("/v3/open-orders"));
        e.lists.extend(lists);
        assert!(!next.is_empty(), "no request in {shown:?}");
        let next = next.remove(0);
        if !next.url.ends_with("/v3/account") {
            return next;
        }
        let at = e.now;
        response(e, &next, at, &holding("LONG", 10.0));
    }
}
/// Runs every pause and answers each read it leads to with `status`, until the command ends.
fn answer_reads_until_done(e: &mut TestEngine, id: &str, status: &str) -> Vec<Action> {
    for _ in 0..40 {
        let out = actions(e);
        if out.iter().any(|a| {
            matches!(
                a,
                Action::Notice(Notice::CommandFailed { .. } | Notice::CommandDone { .. })
            )
        }) {
            return out;
        }
        let (timer, at) = out
            .iter()
            .find_map(|action| match action {
                Action::SetTimer { timer, at_ms } => Some((*timer, *at_ms)),
                _ => None,
            })
            .expect("a pause");
        for read in http(out)
            .iter()
            .filter(|r| r.url.ends_with("/v3/open-orders"))
        {
            let at = e.now;
            response(e, read, at, LISTED);
        }
        e.handle(at, Event::TimerFired { timer });
        let read = next_write(e);
        response(e, &read, at, &order_answer(id, status));
    }
    panic!("the command never ended");
}
fn edit_at(e: &mut TestEngine, at: f64, price: f64) {
    e.handle(
        at,
        Event::Command(Command::AmendOrder {
            command: 99,
            id: "parent".into(),
            price: Some(price),
            amount: None,
        }),
    );
}
/// Proves both separate legs and returns the cancel, unanswered.
fn covered(filled: f64) -> (TestEngine, SocketId, HttpRequest) {
    let (mut e, socket) = part_filled(filled);
    let leg = edit(&mut e, "parent", Some(59000.0), None);
    answer_leg(&mut e, &leg, "own-stop", "UNTRIGGERED");
    let leg = next_write(&mut e);
    answer_leg(&mut e, &leg, "own-profit", "UNTRIGGERED");
    let cancel = next_write(&mut e);
    assert!(cancel.url.ends_with("/v3/delete-order"));
    (e, socket, cancel)
}
fn warnings(out: &[Action]) -> Vec<String> {
    out.iter()
        .filter_map(|a| match a {
            Action::Notice(Notice::Event(event)) if event.code == "order.partially_filled" => {
                Some(event.message.clone())
            }
            _ => None,
        })
        .collect()
}

#[test]
fn an_edit_tried_again_first_finds_out_what_the_last_one_left() {
    // The stop's answer is lost; what the next edit finds decides.
    for found in ["rests", "absent", "too early", "unreadable"] {
        let (mut e, _) = part_filled(6.0);
        e.store_mut().set_positions(vec![long_position()]);
        let leg = edit(&mut e, "parent", Some(59000.0), None);
        let client = form(&leg)["clientOrderId"].clone();
        e.handle(
            NOW + 11.0,
            Event::HttpFailed {
                request: leg.id,
                error: "lost",
            },
        );
        let out = actions(&mut e);
        failure_of(&out);
        release_fence(&mut e, out);
        let again = if found == "too early" { 100.0 } else { 9000.0 };
        edit_at(&mut e, NOW + again, 59000.0);
        let look = format!("/v3/order-by-client-order-id?id={client}");
        match found {
            "rests" => {
                answer_read(&mut e, &look, "own-stop", "UNTRIGGERED");
                assert_eq!(form(&next_write(&mut e))["type"], "TAKE_PROFIT_MARKET");
            }
            "absent" => {
                answer_read(&mut e, &look, "", "");
                let list = requests(&mut e).remove(0);
                assert!(list.url.ends_with("/v3/open-orders"));
                let at = e.now;
                response(&mut e, &list, at, r#"{"data":[]}"#);
                let leg = next_write(&mut e);
                assert_eq!(form(&leg)["type"], "STOP_MARKET");
                assert_ne!(form(&leg)["clientOrderId"], client);
            }
            _ => {
                let id = if found == "too early" { "" } else { "own-stop" };
                answer_read(&mut e, &look, id, "PENDING");
                let out = answer_reads_until_done(&mut e, id, "PENDING");
                assert!(placements(&http(out.clone())).is_empty(), "{found}");
                let error = failure_of(&out);
                assert!(
                    error
                        .message
                        .contains("wasn’t confirmed and may still be open"),
                    "{found}: {}",
                    error.message
                );
            }
        }
    }
}
const LISTED: &str = r#"{"data":[{"id":"parent","symbol":"BTC-USDT","side":"BUY","type":"LIMIT","status":"OPEN","size":"10","price":"60000","cumSuccessFillSize":"6","openSlParam":{"clientOrderId":"own-sl","triggerPrice":"50000","triggerPriceType":"INDEX"},"openTpParams":{"clientOrderId":"own-tp","triggerPrice":"65000","triggerPriceType":"MARKET"}}]}"#;
/// The engine holds the market after an unknown placement until a clean read of every order.
fn release_fence(e: &mut TestEngine, mut out: Vec<Action>) {
    for _ in 0..4 {
        let reads = http(out);
        for read in reads.iter().filter(|r| r.url.ends_with("/v3/open-orders")) {
            let at = e.now;
            response(e, read, at, LISTED);
        }
        out = actions(e);
    }
}

#[test]
fn a_leg_found_by_the_next_edit_after_its_proof_ran_out_is_not_placed_twice() {
    let (mut e, _) = part_filled(6.0);
    e.store_mut().set_positions(vec![long_position()]);
    let leg = edit(&mut e, "parent", Some(59000.0), None);
    let at = e.now;
    response(&mut e, &leg, at, r#"{"data":{"id":"own-stop"}}"#);
    for read in requests(&mut e) {
        let whole = read.url.ends_with("/v3/open-orders");
        let pending = order_answer("own-stop", "PENDING");
        response(&mut e, &read, at, if whole { LISTED } else { &pending });
    }
    let out = answer_reads_until_done(&mut e, "own-stop", "PENDING");
    failure_of(&out);
    release_fence(&mut e, out);
    edit_at(&mut e, NOW + 9000.0, 59000.0);
    answer_read(&mut e, "/v3/order?id=own-stop", "own-stop", "UNTRIGGERED");
    assert_eq!(form(&next_write(&mut e))["type"], "TAKE_PROFIT_MARKET");
}

#[test]
fn a_moved_stop_replaces_the_separate_one_at_the_old_price() {
    let (mut e, _) = part_filled(6.0);
    e.store_mut().set_positions(vec![long_position()]);
    let leg = edit(&mut e, "parent", Some(59000.0), None);
    answer_leg(&mut e, &leg, "old-stop", "UNTRIGGERED");
    let profit = next_write(&mut e);
    response(&mut e, &profit, NOW + 12.0, REFUSED);
    failure_of(&actions(&mut e));
    e.store_mut()
        .update_ticker("BTCUSDT", |t| t.index = 60000.0);
    let look = edit(&mut e, "parent__stop_loss", Some(51000.0), None);
    assert!(look.url.ends_with("/v3/order?id=old-stop"));
    let at = e.now;
    response(&mut e, &look, at, &order_answer("old-stop", "UNTRIGGERED"));
    for (id, trigger) in [("new-stop", "51000"), ("new-profit", "65000")] {
        let leg = next_write(&mut e);
        assert_eq!(form(&leg)["triggerPrice"], trigger);
        assert_eq!(form(&leg)["size"], "6");
        answer_leg(&mut e, &leg, id, "UNTRIGGERED");
    }
    // Only now is the old one superfluous.
    let removal = next_write(&mut e);
    assert!(removal.url.ends_with("/v3/delete-order"));
    assert_eq!(form(&removal)["id"], "old-stop");
    response(&mut e, &removal, at, REAL_CANCEL);
    answer_read(&mut e, "/v3/order?id=old-stop", "old-stop", "CANCELED");
    assert_eq!(form(&next_write(&mut e))["id"], "parent");
}

/// ApeX's own leg is proven for the whole size first; then ours goes, and is proven gone.
fn keep_only_native_legs(e: &mut TestEngine, ids: [&str; 2]) {
    for (own, id) in ["own-sl", "own-tp"].into_iter().zip(ids) {
        let look = format!("/v3/order-by-client-order-id?id={own}");
        answer_read(e, &look, "native", "UNTRIGGERED");
        let removal = next_write(e);
        assert!(removal.url.ends_with("/v3/delete-order"));
        assert_eq!(form(&removal)["id"], id);
        let at = e.now;
        response(e, &removal, at, REAL_CANCEL);
        answer_read(e, &format!("/v3/order?id={id}"), id, "CANCELED");
    }
}

#[test]
fn a_whole_fill_during_the_edit_leaves_one_stop_and_one_take_profit() {
    for refused in [false, true] {
        let (mut e, _, cancel) = covered(6.0);
        response(
            &mut e,
            &cancel,
            NOW + 15.0,
            if refused { REFUSED } else { REAL_CANCEL },
        );
        prove_cancel_as(&mut e, "FILLED");
        keep_only_native_legs(&mut e, ["own-stop", "own-profit"]);
        let out = actions(&mut e);
        assert!(warnings(&out).is_empty());
        let ended = out.iter().any(|action| {
            matches!(action, Action::Notice(Notice::CommandDone { command: 99, result }) if result == "[]")
        });
        assert!(ended, "refused {refused}");
    }
}

/// A whole fill does not prove ApeX's own legs: without them the rest is covered here too.
#[test]
fn a_whole_fill_without_the_orders_own_legs_is_covered_by_separate_ones() {
    for declined in [false, true] {
        let (mut e, _, cancel) = covered(6.0);
        response(&mut e, &cancel, NOW + 15.0, REAL_CANCEL);
        prove_cancel_as(&mut e, "FILLED");
        let (mut told, mut placed, mut failure) = (Vec::new(), Vec::new(), None);
        for _ in 0..160 {
            let out = actions(&mut e);
            told.extend(warnings(&out));
            let mut done = false;
            for action in out {
                let at = e.now;
                match action {
                    Action::Http(write) if write.method == safe_cex_engine::Method::Post => {
                        assert!(write.url.ends_with("/v3/order"), "nothing is removed");
                        let fields = form(&write);
                        placed.push((fields["type"].clone(), fields["size"].clone()));
                        let id = format!("rest-{}", placed.len());
                        let accepted = format!(r#"{{"data":{{"id":"{id}"}}}}"#);
                        response(
                            &mut e,
                            &write,
                            at,
                            if declined { REFUSED } else { &accepted },
                        );
                    }
                    Action::Http(read) if read.url.ends_with("/v3/account") => {
                        response(&mut e, &read, at, &holding("LONG", 10.0));
                    }
                    Action::Http(read) if read.url.contains("client-order-id") => {
                        response(&mut e, &read, at, &order_answer("", ""));
                    }
                    Action::Http(read) if read.url.contains("/v3/order?id=") => {
                        let id = read.url.rsplit('=').next().unwrap().to_owned();
                        response(&mut e, &read, at, &order_answer(&id, "UNTRIGGERED"));
                    }
                    Action::SetTimer { timer, at_ms } if at_ms < at + 200.0 => {
                        e.handle(at_ms, Event::TimerFired { timer });
                    }
                    Action::Notice(Notice::CommandDone { .. }) => done = true,
                    Action::Notice(Notice::CommandFailed { error, .. }) => {
                        (done, failure) = (true, Some(error));
                    }
                    _ => {}
                }
            }
            if done {
                break;
            }
        }
        if declined {
            let error = failure.expect("a failure");
            assert!(
                error.message.starts_with(
                    "Your BTCUSDT order has filled: 4 BTC of it has no stop, because ApeX declined it"
                ),
                "{}",
                error.message
            );
            assert_eq!(
                error.protection,
                Some(safe_cex_engine::error::Protection::Unprotected)
            );
            continue;
        }
        assert!(failure.is_none());
        let expected = [("STOP_MARKET", "4"), ("TAKE_PROFIT_MARKET", "4")];
        assert_eq!(placed, expected.map(|(a, b)| (a.to_owned(), b.to_owned())));
        assert_eq!(told.len(), 2, "{told:?}");
        assert!(told[0].contains("A separate stop at 50000 for 10 BTC is still open"));
        assert!(told[1].contains("A separate take profit at 65000 for 10 BTC is still open"));
    }
}

#[test]
fn a_refused_edit_names_the_separate_legs_that_stay() {
    // The take profit is declined.
    let (mut e, socket) = part_filled(6.0);
    let leg = edit(&mut e, "parent", Some(59000.0), None);
    answer_leg(&mut e, &leg, "own-stop", "UNTRIGGERED");
    let profit = next_write(&mut e);
    response(&mut e, &profit, NOW + 12.0, REFUSED);
    let out = actions(&mut e);
    let message = failure_of(&out).message;
    assert!(
        message.starts_with(
            "Your BTCUSDT order was not changed: ApeX declined a separate take profit for the 6 BTC already filled ("
        ),
        "{message}"
    );
    let stays = |what: &str| {
        format!(
            "Your BTCUSDT order was not changed. A separate {what} for the 6 BTC already filled was placed and stays."
        )
    };
    assert_eq!(warnings(&out), [stays("stop")]);
    // The order fills later: only a command may cancel, so the user is told, once.
    for _ in 0..2 {
        parent_update(&mut e, socket, NOW + 20.0, 10.0, "FILLED", false);
    }
    let told = warnings(&actions(&mut e));
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].starts_with("Your BTCUSDT order has filled. A separate stop at 50000"));
    // The cancel is refused and the order still stands: ApeX's reason, and what stays.
    let (mut e, _, cancel) = covered(6.0);
    response(&mut e, &cancel, NOW + 15.0, REFUSED);
    prove_cancel_as(&mut e, "OPEN");
    let out = actions(&mut e);
    assert!(failure_of(&out).message.contains("Your API key is wrong"));
    assert_eq!(warnings(&out), [stays("stop"), stays("take profit")]);
    assert!(placements(&http(out)).is_empty());
}

#[test]
fn a_filled_part_too_small_for_a_stop_refuses_before_the_cancel_and_is_told_after_it() {
    let (mut e, _) = part_filled(0.0005);
    edit_at(&mut e, NOW + 10.0, 59000.0);
    let out = actions(&mut e);
    assert!(placements(&http(out.clone())).is_empty());
    assert_eq!(
        failure_of(&out).message,
        "Your BTCUSDT order was not changed: the 0.0005 BTC already filled is too small for its own stop."
    );
    let (mut e, socket) = part_filled(0.0);
    let cancel = edit(&mut e, "parent", Some(59000.0), None);
    parent_update(&mut e, socket, NOW + 12.0, 0.0005, "CANCELED", false);
    e.drain_actions().for_each(drop);
    response(&mut e, &cancel, NOW + 15.0, REAL_CANCEL);
    let out = actions(&mut e);
    let told = warnings(&out);
    assert_eq!(told.len(), 1);
    assert!(
        told[0].starts_with("0.0005 BTC of your BTCUSDT order filled"),
        "{told:?}"
    );
    let replacement = without_reconcile_read(http(out)).remove(0);
    assert_eq!(form(&replacement)["type"], "LIMIT");
}

/// Edits a partly filled order and answers its positions read with `body`, returning what follows.
fn edit_holding(filled: f64, body: &str) -> (TestEngine, Vec<Action>) {
    let (mut e, _) = part_filled(filled);
    // Long after the fill, so a list that lacks it is no longer behind.
    edit_at(&mut e, NOW + 9000.0, 59000.0);
    let read = without_reconcile_read(requests(&mut e)).remove(0);
    assert!(read.url.ends_with("/v3/account"));
    response(&mut e, &read, NOW + 9001.0, body);
    let out = actions(&mut e);
    (e, out)
}

#[test]
fn an_edit_after_the_filled_part_was_closed_goes_ahead_without_separate_legs() {
    // Closed by hand, or a buy that only reduced a short.
    let empty = r#"{"data":{"id":"1","positions":[]}}"#.to_owned();
    for body in [empty, holding("LONG", 0.0), holding("SHORT", 4.0)] {
        let (mut e, out) = edit_holding(6.0, &body);
        let cancel = without_reconcile_read(http(out)).remove(0);
        assert!(cancel.url.ends_with("/v3/delete-order"), "{}", cancel.url);
        response(&mut e, &cancel, NOW + 9010.0, REAL_CANCEL);
        prove_cancel(&mut e);
        assert_eq!(form(&next_write(&mut e))["size"], "4");
    }
}

#[test]
fn a_separate_leg_is_never_larger_than_the_position() {
    let (_, out) = edit_holding(6.0, &holding("LONG", 2.0));
    let leg = without_reconcile_read(http(out)).remove(0);
    assert_eq!(form(&leg)["type"], "STOP_MARKET");
    assert_eq!(form(&leg)["size"], "2");
    // The client id ties it to its order with the engine's mark, no longer with the order's ID, so the
    // stop for a filled part is never placed twice (`filled_part::tied_id`, TEAL-1431).
    assert!(form(&leg)["clientOrderId"].starts_with("apexomni-f9"));
}

#[test]
fn positions_that_cannot_be_read_or_lag_the_fill_refuse_the_edit() {
    const UNREAD: &str =
        "Your BTCUSDT order was not changed because your positions couldn’t be read. Try again.";
    for body in [
        "[]",
        r#"{"data":{"id":"1","positions":[{"symbol":"BTC-USDT","side":"LONG"}]}}"#,
    ] {
        let (mut e, mut out) = edit_holding(6.0, body);
        // Read once more, then given up.
        for _ in 0..4 {
            assert!(placements(&http(out.clone())).is_empty());
            let Some((timer, at)) = out.iter().find_map(|action| match action {
                Action::SetTimer { timer, at_ms } => Some((*timer, *at_ms)),
                _ => None,
            }) else {
                break;
            };
            e.handle(at, Event::TimerFired { timer });
            for read in without_reconcile_read(requests(&mut e)) {
                response(&mut e, &read, at, body);
            }
            out = actions(&mut e);
        }
        assert_eq!(failure_of(&out).message, UNREAD);
    }
    // A list without the fill the stream has just told is read again, not believed.
    let (mut e, _) = part_filled(6.0);
    edit_at(&mut e, NOW + 10.0, 59000.0);
    let read = without_reconcile_read(requests(&mut e)).remove(0);
    let at = e.now;
    response(&mut e, &read, at, &holding("LONG", 0.0));
    let out = actions(&mut e);
    assert!(without_reconcile_read(http(out.clone())).is_empty());
    let pause = out.iter().find_map(|action| match action {
        Action::SetTimer { timer, at_ms } => Some((*timer, *at_ms)),
        _ => None,
    });
    let (timer, at) = pause.expect("a pause");
    e.handle(at, Event::TimerFired { timer });
    assert_eq!(form(&next_write(&mut e))["size"], "6");
}

#[test]
fn a_stop_moved_too_late_is_no_success_and_both_stops_are_named() {
    let (mut e, _) = part_filled(6.0);
    e.store_mut().set_positions(vec![long_position()]);
    let leg = edit(&mut e, "parent__stop_loss", Some(51000.0), None);
    answer_leg(&mut e, &leg, "own-stop", "UNTRIGGERED");
    let leg = next_write(&mut e);
    answer_leg(&mut e, &leg, "own-profit", "UNTRIGGERED");
    let cancel = next_write(&mut e);
    response(&mut e, &cancel, NOW + 15.0, REAL_CANCEL);
    prove_cancel_as(&mut e, "FILLED");
    // ApeX's stop still has the old price: ours stays. The take profits agree: ours goes.
    let own = |leg: &str| format!("/v3/order-by-client-order-id?id={leg}");
    answer_read(&mut e, &own("own-sl"), "native", "UNTRIGGERED");
    answer_read(&mut e, &own("own-tp"), "native", "UNTRIGGERED");
    let removal = next_write(&mut e);
    assert_eq!(form(&removal)["id"], "own-profit");
    let at = e.now;
    response(&mut e, &removal, at, REAL_CANCEL);
    answer_read(&mut e, "/v3/order?id=own-profit", "own-profit", "CANCELED");
    let out = actions(&mut e);
    assert_eq!(
        failure_of(&out).message,
        "Your BTCUSDT order filled completely before the change. ApeX’s stop at 50000 is still there, and a separate stop at 51000 for 6 BTC is there too."
    );
    assert!(warnings(&out).is_empty());
}

#[test]
fn a_stop_moved_only_to_another_trigger_source_too_late_keeps_both() {
    let (mut e, _, cancel) = covered(6.0);
    response(&mut e, &cancel, NOW + 15.0, REAL_CANCEL);
    prove_cancel_as(&mut e, "FILLED");
    let read = next_write(&mut e);
    assert!(read.url.ends_with("id=own-sl"));
    let at = e.now;
    let last = r#"{"data":{"id":"native","status":"UNTRIGGERED","size":"10","triggerPrice":"50000","triggerPriceType":"MARKET"}}"#;
    response(&mut e, &read, at, last);
    answer_read(
        &mut e,
        "/v3/order-by-client-order-id?id=own-tp",
        "native",
        "UNTRIGGERED",
    );
    let removal = next_write(&mut e);
    assert_eq!(form(&removal)["id"], "own-profit");
    let at = e.now;
    response(&mut e, &removal, at, REAL_CANCEL);
    answer_read(&mut e, "/v3/order?id=own-profit", "own-profit", "CANCELED");
    assert_eq!(
        failure_of(&actions(&mut e)).message,
        "Your BTCUSDT order filled completely before the change. ApeX’s stop at 50000 is still there, and a separate stop at 50000 for 6 BTC is there too."
    );
}

/// Answers the positions read that comes next.
fn answer_positions(e: &mut TestEngine, held: f64) {
    let read = without_reconcile_read(requests(e)).remove(0);
    assert!(read.url.ends_with("/v3/account"), "{}", read.url);
    let at = e.now;
    response(e, &read, at, &holding("LONG", held));
}

#[test]
fn a_fill_after_the_moved_stop_fired_gets_its_own_whole_stop() {
    // The stop for 6 fires at once, or only while the order is being cancelled.
    for at_once in [true, false] {
        let (mut e, socket) = part_filled(6.0);
        let leg = edit(&mut e, "parent__stop_loss", Some(51000.0), None);
        let first = if at_once { "FILLED" } else { "UNTRIGGERED" };
        answer_leg(&mut e, &leg, "own-stop", first);
        // The part a fired stop closed needs no take profit.
        if !at_once {
            let leg = next_write(&mut e);
            answer_leg(&mut e, &leg, "own-profit", "UNTRIGGERED");
        }
        let cancel = next_write(&mut e);
        parent_update(&mut e, socket, NOW + 12.0, 8.0, "OPEN", false);
        e.drain_actions().for_each(drop);
        response(&mut e, &cancel, NOW + 15.0, REAL_CANCEL);
        prove_cancel(&mut e);
        answer_positions(&mut e, 2.0);
        if !at_once {
            answer_read(
                &mut e,
                "/v3/order?id=own-profit",
                "own-profit",
                "UNTRIGGERED",
            );
            let read = without_reconcile_read(requests(&mut e)).remove(0);
            assert!(read.url.ends_with("/v3/order?id=own-stop"));
            let at = e.now;
            response(&mut e, &read, at, &order_answer("own-stop", "FILLED"));
            answer_positions(&mut e, 2.0);
        }
        let leg = without_reconcile_read(requests(&mut e)).remove(0);
        assert_eq!(form(&leg)["type"], "STOP_MARKET", "{at_once}");
        assert_eq!(form(&leg)["triggerPrice"], "51000");
        assert_eq!(form(&leg)["size"], "2");
        answer_leg(&mut e, &leg, "late-stop", "UNTRIGGERED");
        // A take profit for 6 that still rests covers the 2 held.
        if at_once {
            let leg = without_reconcile_read(requests(&mut e)).remove(0);
            assert_eq!(form(&leg)["type"], "TAKE_PROFIT_MARKET");
            assert_eq!(form(&leg)["size"], "2");
            answer_leg(&mut e, &leg, "late-profit", "UNTRIGGERED");
        }
        let out = actions(&mut e);
        assert!(warnings(&out).is_empty());
        let replacement = without_reconcile_read(http(out)).remove(0);
        assert_eq!(form(&replacement)["type"], "LIMIT");
        assert_eq!(form(&replacement)["size"], "2");
    }
}

/// What an edit sent, and all its warnings with the words it ended with.
struct Ended {
    legs: Vec<(String, String)>,
    replaced: Option<String>,
    texts: Vec<String>,
    done: bool,
}
/// Answers every request as `answer` says, or loses it, and runs every pause until the edit ends.
fn run_edit(
    e: &mut TestEngine,
    first: Vec<HttpRequest>,
    mut answer: impl FnMut(&HttpRequest) -> Option<String>,
) -> Ended {
    run_commands(e, first, 1, |_, request| answer(request))
}
fn run_commands(
    e: &mut TestEngine,
    first: Vec<HttpRequest>,
    commands: u32,
    mut answer: impl FnMut(&mut TestEngine, &HttpRequest) -> Option<String>,
) -> Ended {
    let mut ended = Ended {
        legs: vec![],
        replaced: None,
        texts: vec![],
        done: false,
    };
    let (mut queue, mut timers) = (first, Vec::new());
    let (mut over, mut after) = (0, 0);
    for _ in 0..2000 {
        for action in actions(e) {
            match action {
                Action::Http(request) => queue.push(request),
                Action::SetTimer { timer, at_ms } => timers.push((at_ms, timer)),
                Action::Notice(Notice::Event(event)) if event.code == "order.partially_filled" => {
                    ended.texts.push(event.message);
                }
                Action::Notice(Notice::CommandFailed { error, .. }) => {
                    ended.texts.push(error.message);
                    over += 1;
                }
                Action::Notice(Notice::CommandDone { .. }) => {
                    ended.done = true;
                    over += 1;
                }
                _ => {}
            }
        }
        if queue.is_empty() {
            timers.sort_by(|a, b| b.0.total_cmp(&a.0));
            // A few events after the end: what the engine ended by itself is judged there.
            let Some((at, timer)) = timers.pop() else {
                return ended;
            };
            let now = at.max(e.now);
            e.handle(now, Event::TimerFired { timer });
            after += u32::from(over >= commands);
            if after == 4 {
                ended.texts.extend(warnings(&actions(e)));
                return ended;
            }
            continue;
        }
        let request = queue.remove(0);
        if request.url.ends_with("/v3/order") {
            let fields = form(&request);
            if is_separate_leg(&request) {
                let leg = (fields["type"].clone(), fields["size"].clone());
                ended.legs.push(leg);
            } else {
                ended.replaced = Some(fields["size"].clone());
            }
        }
        let now = e.now;
        match answer(e, &request) {
            Some(body) if body == "500" => response_status(e, &request, now, 500),
            Some(body) => response(e, &request, now, &body),
            None => e.handle(
                now,
                Event::HttpFailed {
                    request: request.id,
                    error: "lost",
                },
            ),
        }
    }
    panic!("the edit never ended");
}
/// ApeX as it answers after the cancel, with the order's end and what is held.
fn apex(request: &HttpRequest, status: &str, held: f64) -> String {
    let url = &request.url;
    if url.ends_with("/v3/account") {
        holding("LONG", held)
    } else if url.ends_with("/v3/open-orders") {
        r#"{"data":[]}"#.into()
    } else if url.ends_with("id=parent") {
        order_answer("parent", status)
    } else if url.contains("/v3/order-by-client-order-id") {
        order_answer("", "")
    } else if let Some((_, id)) = url.split_once("/v3/order?id=") {
        order_answer(id, "UNTRIGGERED")
    } else if url.ends_with("/v3/delete-order") {
        REAL_CANCEL.into()
    } else if is_separate_leg(request) {
        format!(r#"{{"data":{{"id":"late-{}"}}}}"#, form(request)["type"])
    } else {
        r#"{"data":{"id":"replacement"}}"#.into()
    }
}
const UNPROVEN: &str = "A separate stop for 6 BTC of your BTCUSDT order was never confirmed and may still be open. Check your open orders.";

#[test]
fn a_stop_that_cannot_be_read_again_after_the_cancel_covers_nothing_and_the_edit_goes_on() {
    for whole in [false, true] {
        let (mut e, socket, cancel) = covered(6.0);
        let (filled, status, held) = if whole {
            (10.0, "FILLED", 7.0)
        } else {
            (8.0, "CANCELED", 5.0)
        };
        let update = if whole { 6.0 } else { filled };
        parent_update(&mut e, socket, NOW + 12.0, update, "OPEN", false);
        // The trader closed some by hand, so the legs are read again.
        e.store_mut().set_positions(vec![holds(held)]);
        let ended = run_edit(&mut e, vec![cancel], |request| {
            let lost = request.url.ends_with("/v3/order?id=own-stop");
            (!lost).then(|| apex(request, status, held))
        });
        assert!(ended.done, "{:?}", ended.texts);
        assert!(
            ended.texts.contains(&UNPROVEN.to_owned()),
            "{:?}",
            ended.texts
        );
        let stop = ("STOP_MARKET".to_owned(), num_text(held));
        assert_eq!(ended.legs[0], stop, "{whole}");
        assert_eq!(ended.replaced.as_deref(), (!whole).then_some("2"));
        assert!(!ended.texts.iter().any(|t| t.contains("has no stop")));
    }
}

/// However an edit ends once its cancel was sent: what filled late has its stop, or a message names
/// it.
#[test]
fn no_end_after_the_cancel_leaves_a_late_fill_without_a_stop_or_a_word() {
    ends_after_the_cancel(&[
        ("nothing", 0.0, 2),
        ("every read", 8.0, 2),
        ("/v3/account", 0.0, 2),
        ("/v3/account", 8.0, 2),
        ("id=parent", 0.0, 2),
        ("/v3/delete-order", 0.0, 2),
        ("500 to the cancel", 0.0, 2),
        ("refused cancel", 0.0, 2),
        ("placement", 0.0, 2),
        ("declined stop", 0.0, 2),
        ("id=late-STOP_MARKET", 0.0, 2),
        ("replacement", 0.0, 2),
    ]);
}
#[test]
fn no_end_after_a_whole_fill_leaves_its_late_part_without_a_stop_or_a_word() {
    ends_after_the_cancel(&[
        ("nothing", 0.0, 4),
        ("/v3/account", 0.0, 4),
        ("/v3/account", 10.0, 4),
        ("reads after the cancel", 10.0, 4),
        ("placement", 0.0, 4),
        ("declined stop", 0.0, 4),
        ("id=late-STOP_MARKET", 0.0, 4),
    ]);
}
/// What is lost, the position the stream shows, and what filled late: 2, or the last 4.
fn ends_after_the_cancel(cases: &[(&str, f64, i32)]) {
    for &(lost, shown, late) in cases {
        let (mut e, socket, cancel) = covered(6.0);
        let whole = late == 4;
        let (filled, status) = if whole {
            (6.0, "FILLED")
        } else {
            (8.0, "CANCELED")
        };
        parent_update(&mut e, socket, NOW + 12.0, filled, "OPEN", false);
        let positions = if shown > 0.0 {
            vec![holds(shown)]
        } else {
            vec![]
        };
        e.store_mut().set_positions(positions);
        let refused = || Some(r#"{"code":10002,"msg":"refused"}"#.to_owned());
        let ended = run_edit(&mut e, vec![cancel], |request| {
            let read = request.method == safe_cex_engine::Method::Get;
            let leg = is_separate_leg(request);
            let places = request.url.ends_with("/v3/order");
            let cancels = request.url.ends_with("/v3/delete-order");
            let proof = request.url.ends_with("id=parent");
            match lost {
                "every read" if read => None,
                "reads after the cancel" if read && !proof => None,
                "placement" if leg => None,
                "replacement" if places && !leg => None,
                "declined stop" if leg => refused(),
                "refused cancel" if cancels => refused(),
                "refused cancel" if proof => Some(order_answer("parent", "OPEN")),
                "500 to the cancel" if cancels => Some("500".into()),
                lost if request.url.ends_with(lost) => None,
                _ => Some(apex(
                    request,
                    status,
                    filled + if whole { 4.0 } else { 0.0 },
                )),
            }
        });
        let case = format!("{lost} {shown} {late}: {:?}", ended.texts);
        let unproven = [
            "reads after the cancel",
            "placement",
            "declined stop",
            "id=late-STOP_MARKET",
        ]
        .contains(&lost);
        let stop = ("STOP_MARKET".to_owned(), late.to_string());
        let covered = ended.legs.contains(&stop) && !unproven;
        let named = |text: &String| {
            let sized = [format!("{late} BTC"), format!("{late} filled")];
            sized.iter().any(|size| text.contains(size))
        };
        assert_ne!(covered, ended.texts.iter().any(named), "{case}");
        let done = lost == "nothing" || lost == "/v3/account" && shown > 0.0;
        assert_eq!(ended.done, done, "{case}");
        if ended.done {
            assert_eq!(ended.replaced.as_deref(), (!whole).then_some("2"), "{case}");
        }
    }
}
const BARE_STOP: &str =
    "2 BTC of your BTCUSDT order has filled and has no stop. Place a stop for 2 BTC.";
/// An edit the engine ends itself, by an HTTP 500 to its cancel; 2 filled late.
fn ended_by_the_engine(before: impl FnOnce(&mut TestEngine)) -> (TestEngine, HttpRequest) {
    let (mut e, socket, cancel) = covered(6.0);
    parent_update(&mut e, socket, NOW + 12.0, 8.0, "OPEN", false);
    before(&mut e);
    (e, cancel)
}
fn count(texts: &[String], text: &str) -> usize {
    texts.iter().filter(|told| *told == text).count()
}

#[test]
fn an_edit_the_engine_ended_is_told_once_though_a_placement_ends_next() {
    let (mut e, cancel) = ended_by_the_engine(|e| {
        let orders = vec![order(serde_json::json!({"amount":1,"price":40000}))];
        let command = Command::PlaceOrders {
            command: 98,
            orders,
        };
        e.handle(NOW + 13.0, Event::Command(command));
    });
    let ended = run_commands(&mut e, vec![cancel], 2, |_, request| {
        let cancels = request.url.ends_with("/v3/delete-order");
        Some(if cancels {
            "500".into()
        } else {
            apex(request, "CANCELED", 8.0)
        })
    });
    assert!(ended.done, "the placement: {:?}", ended.texts);
    assert_eq!(count(&ended.texts, BARE_STOP), 1, "{:?}", ended.texts);
}

#[test]
fn an_edit_the_engine_ended_is_told_when_the_next_event_is_a_failed_request() {
    let (mut e, cancel) = ended_by_the_engine(|_| {});
    let now = e.now;
    response_status(&mut e, &cancel, now, 500);
    let out = actions(&mut e);
    let mut told = warnings(&out);
    let mut reads = std::mem::take(&mut e.lists);
    reads.extend(http(out));
    let request = reads.first().expect("a read of every order").id;
    let error = "lost";
    e.handle(now + 1.0, Event::HttpFailed { request, error });
    told.extend(warnings(&actions(&mut e)));
    assert_eq!(count(&told, BARE_STOP), 1, "{told:?}");
}

#[test]
fn two_edits_the_engine_ended_are_both_told() {
    let (mut e, socket) = part_filled(6.0);
    let row = |filled: f64, at: f64| {
        format!(
            r#"{{"id":"other","symbol":"BTC-USDT","side":"BUY","type":"LIMIT","status":"OPEN","size":"10","price":"60000","cumSuccessFillSize":"{filled}","updatedAt":{at},"openSlParam":{{"clientOrderId":"other-sl","triggerPrice":"50000","triggerPriceType":"INDEX"}}}}"#
        )
    };
    let other = |filled: f64, at: f64| {
        let row = row(filled, at);
        format!(r#"{{"topic":"ws_zk_accounts_v3","type":"delta","contents":{{"orders":[{row}]}}}}"#)
    };
    ws(&mut e, socket, NOW + 6.0, &other(1.0, NOW + 6.0));
    for (command, id) in [(98, "parent"), (99, "other")] {
        let command = Command::AmendOrder {
            command,
            id: id.into(),
            price: Some(59000.0),
            amount: None,
        };
        e.handle(NOW + 7.0, Event::Command(command));
    }
    let ended = run_commands(&mut e, vec![], 2, |e, request| {
        if request.url.ends_with("/v3/delete-order") {
            let at = e.now;
            if form(request)["id"] == "parent" {
                parent_update(e, socket, at, 8.0, "OPEN", false);
            } else {
                ws(e, socket, at, &other(4.0, at));
            }
            return Some("500".into());
        }
        if request.url.ends_with("/v3/open-orders") {
            return Some(format!(r#"{{"data":[{}]}}"#, row(1.0, NOW + 6.0)));
        }
        Some(apex(request, "CANCELED", 20.0))
    });
    assert_eq!(count(&ended.texts, BARE_STOP), 1, "{:?}", ended.texts);
    let three = BARE_STOP.replace("2 BTC", "3 BTC");
    assert_eq!(count(&ended.texts, &three), 1, "{:?}", ended.texts);
}

fn num_text(value: f64) -> String {
    format!("{value}")
}
fn holds(contracts: f64) -> safe_cex_engine::model::Position {
    let mut position = long_position();
    position.contracts = contracts;
    position
}

#[test]
fn a_moved_take_profit_is_placed_though_the_old_one_still_rests_when_a_stop_fires() {
    let (mut e, socket, cancel) = covered(6.0);
    // ApeX refuses the cancel and the order stands, and so do its legs for 6.
    let at = e.now;
    response(&mut e, &cancel, at, r#"{"code":10002,"msg":"refused"}"#);
    prove_cancel_as(&mut e, "OPEN");
    failure_of(&actions(&mut e));
    parent_update(&mut e, socket, NOW + 100.0, 8.0, "OPEN", false);
    e.handle(
        NOW + 200.0,
        Event::Command(Command::AmendOrder {
            command: 99,
            id: "parent__take_profit".into(),
            price: Some(66000.0),
            amount: None,
        }),
    );
    for id in ["own-stop", "own-profit"] {
        let read = without_reconcile_read(requests(&mut e)).remove(0);
        assert!(read.url.ends_with(id), "{}", read.url);
        let at = e.now;
        response(&mut e, &read, at, &order_answer(id, "UNTRIGGERED"));
    }
    let leg = next_write(&mut e);
    assert_eq!(form(&leg)["type"], "STOP_MARKET");
    assert_eq!(form(&leg)["size"], "2");
    answer_leg(&mut e, &leg, "more-stop", "FILLED");
    let leg = next_write(&mut e);
    assert_eq!(form(&leg)["type"], "TAKE_PROFIT_MARKET");
    assert_eq!(form(&leg)["triggerPrice"], "66000");
    answer_leg(&mut e, &leg, "new-profit", "UNTRIGGERED");
    assert_eq!(form(&next_write(&mut e))["id"], "own-profit");
}

#[test]
fn an_edit_after_an_earlier_stop_fired_covers_what_is_held_now() {
    let (mut e, socket) = part_filled(6.0);
    let leg = edit(&mut e, "parent", Some(59000.0), None);
    answer_leg(&mut e, &leg, "own-stop", "UNTRIGGERED");
    let leg = next_write(&mut e);
    let at = e.now;
    response(&mut e, &leg, at, r#"{"code":10002,"msg":"refused"}"#);
    failure_of(&actions(&mut e));
    parent_update(&mut e, socket, NOW + 100.0, 9.0, "OPEN", false);
    edit_at(&mut e, NOW + 200.0, 59000.0);
    let read = without_reconcile_read(requests(&mut e)).remove(0);
    assert!(read.url.ends_with("/v3/order?id=own-stop"));
    let at = e.now;
    response(&mut e, &read, at, &order_answer("own-stop", "FILLED"));
    answer_positions(&mut e, 3.0);
    for kind in ["STOP_MARKET", "TAKE_PROFIT_MARKET"] {
        let leg = without_reconcile_read(requests(&mut e)).remove(0);
        assert_eq!(form(&leg)["type"], kind);
        assert_eq!(form(&leg)["size"], "3");
        answer_leg(&mut e, &leg, kind, "UNTRIGGERED");
    }
    let cancel = next_write(&mut e);
    assert!(cancel.url.ends_with("/v3/delete-order"));
}

#[test]
fn a_partial_close_right_after_a_fill_says_the_positions_are_still_updating() {
    let (mut e, _) = part_filled(6.0);
    edit_at(&mut e, NOW + 10.0, 59000.0);
    for _ in 0..40 {
        let mut out = actions(&mut e);
        for read in without_reconcile_read(http(out.clone())) {
            assert!(read.url.ends_with("/v3/account"), "{}", read.url);
            let at = e.now;
            response(&mut e, &read, at, &holding("LONG", 2.0));
        }
        out.extend(actions(&mut e));
        if out
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { .. })))
        {
            assert_eq!(
                failure_of(&out).message,
                "Your BTCUSDT order was not changed because your positions are still updating. Try again in a few seconds."
            );
            return;
        }
        let pause = out.iter().rev().find_map(|action| match action {
            Action::SetTimer { timer, at_ms } => Some((*timer, *at_ms)),
            _ => None,
        });
        let (timer, at) = pause.expect("a pause");
        e.handle(at, Event::TimerFired { timer });
    }
    panic!("the edit never ended");
}

#[test]
fn a_removal_without_an_answer_is_settled_by_the_next_list_of_orders() {
    for listed in [false, true] {
        let (mut e, _, cancel) = covered(6.0);
        response(&mut e, &cancel, NOW + 15.0, REAL_CANCEL);
        prove_cancel_as(&mut e, "FILLED");
        let look = "/v3/order-by-client-order-id?id=own-sl";
        answer_read(&mut e, look, "native", "UNTRIGGERED");
        let removal = next_write(&mut e);
        let (request, at) = (removal.id, e.now);
        e.handle(
            at,
            Event::HttpFailed {
                request,
                error: "lost",
            },
        );
        let mut out = actions(&mut e);
        let error = failure_of(&out);
        assert_eq!(
            error.message,
            "Your BTCUSDT order has filled. Removing the separate stop at 50000 for 6 BTC wasn’t confirmed, so it may still be open. Check your open orders."
        );
        assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
        let row = r#"{"id":"own-stop","symbol":"BTC-USDT","side":"SELL","type":"STOP_MARKET","status":"UNTRIGGERED","size":"6","price":"49750","triggerPrice":"50000","triggerPriceType":"INDEX","reduceOnly":true}"#;
        let profit = r#"{"id":"own-profit","symbol":"BTC-USDT","side":"SELL","type":"TAKE_PROFIT_MARKET","status":"UNTRIGGERED","size":"6","price":"64675","triggerPrice":"65000","triggerPriceType":"MARKET","reduceOnly":true}"#;
        let rows = if listed {
            format!("{row},{profit}")
        } else {
            profit.into()
        };
        let body = format!(r#"{{"data":[{rows}]}}"#);
        let mut told = Vec::new();
        // One asked for before the removal proves nothing about it.
        for list in std::mem::take(&mut e.lists) {
            let at = e.now;
            response(&mut e, &list, at, r#"{"data":[]}"#);
        }
        out.extend(actions(&mut e));
        assert!(warnings(&out).is_empty());
        for _ in 0..12 {
            told.extend(warnings(&out));
            for read in http(out.clone()) {
                let at = e.now;
                if read.url.ends_with("/v3/open-orders") {
                    response(&mut e, &read, at, &body);
                }
            }
            for action in &out {
                if let Action::SetTimer { timer, at_ms } = action {
                    let at = at_ms.max(e.now);
                    e.handle(at, Event::TimerFired { timer: *timer });
                }
            }
            out = actions(&mut e);
        }
        let stop = "A separate stop at 50000 for 6 BTC is still open. You can cancel it if you don’t need it.";
        assert_eq!(
            told.iter().any(|text| text.contains(stop)),
            listed,
            "{told:?}"
        );
        // The take profit was not reached, and is told either way.
        let profit = told
            .iter()
            .filter(|text| text.contains("A separate take profit at 65000"));
        assert_eq!(profit.count(), 1, "{told:?}");
    }
}

#[test]
fn a_failed_read_of_a_separate_stop_is_retried_once() {
    for fails in [1, 2] {
        let (mut e, _) = part_filled(6.0);
        let leg = edit(&mut e, "parent", Some(59000.0), None);
        let at = e.now;
        response(&mut e, &leg, at, r#"{"data":{"id":"own-stop"}}"#);
        for failure in 0..fails {
            let read = next_write(&mut e);
            assert!(read.url.ends_with("/v3/order?id=own-stop"));
            let request = read.id;
            let at = e.now;
            e.handle(
                at,
                Event::HttpFailed {
                    request,
                    error: "lost",
                },
            );
            if failure == 0 {
                let (timer, at) = actions(&mut e)
                    .into_iter()
                    .find_map(|action| match action {
                        Action::SetTimer { timer, at_ms } => Some((timer, at_ms)),
                        _ => None,
                    })
                    .expect("a pause");
                e.handle(at, Event::TimerFired { timer });
            }
        }
        if fails == 1 {
            answer_read(&mut e, "/v3/order?id=own-stop", "own-stop", "UNTRIGGERED");
            assert_eq!(form(&next_write(&mut e))["type"], "TAKE_PROFIT_MARKET");
        } else {
            let out = actions(&mut e);
            assert!(failure_of(&out).message.contains("may still be open"));
            assert!(placements(&http(out)).is_empty());
        }
    }
}

#[test]
fn a_late_stop_without_an_answer_ends_the_edit_as_unknown() {
    let (mut e, socket) = part_filled(0.0);
    let cancel = edit(&mut e, "parent", Some(59000.0), None);
    parent_update(&mut e, socket, NOW + 12.0, 3.0, "CANCELED", false);
    e.drain_actions().for_each(drop);
    response(&mut e, &cancel, NOW + 15.0, REAL_CANCEL);
    let leg = next_write(&mut e);
    let request = leg.id;
    e.handle(
        NOW + 16.0,
        Event::HttpFailed {
            request,
            error: "lost",
        },
    );
    let out = actions(&mut e);
    let error = failure_of(&out);
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
    assert!(
        error
            .message
            .contains("3 BTC filled in the meantime and its stop wasn’t confirmed"),
        "{}",
        error.message
    );
    assert!(placements(&http(out)).is_empty());
}

#[test]
fn a_fill_while_a_separate_stop_is_confirmed_gets_its_own_after_the_cancel() {
    let (mut e, socket) = part_filled(6.0);
    let leg = edit(&mut e, "parent", Some(59000.0), None);
    let at = e.now;
    response(&mut e, &leg, at, r#"{"data":{"id":"own-stop"}}"#);
    let read = next_write(&mut e);
    parent_update(&mut e, socket, at + 1.0, 8.0, "OPEN", false);
    response(
        &mut e,
        &read,
        at + 2.0,
        &order_answer("own-stop", "UNTRIGGERED"),
    );
    let cancel = past_separate_legs(&mut e).remove(0);
    response(&mut e, &cancel, NOW + 15.0, REAL_CANCEL);
    prove_cancel(&mut e);
    let late = next_write(&mut e);
    assert_eq!(form(&late)["triggerPrice"], "50000");
    assert_eq!(form(&late)["size"], "2");
    answer_leg(&mut e, &late, "late-stop", "UNTRIGGERED");
    assert_eq!(form(&past_separate_legs(&mut e).remove(0))["size"], "2");
}

/// The warnings about a filled part, once every pause up to `until` has ended.
fn part_warnings(e: &mut TestEngine, until: f64) -> Vec<String> {
    let (mut told, mut timers) = (Vec::new(), Vec::new());
    loop {
        for action in actions(e) {
            match action {
                Action::SetTimer { timer, at_ms } if at_ms <= until => timers.push((at_ms, timer)),
                Action::Notice(Notice::Event(event)) if event.code == "order.part_unprotected" => {
                    told.push(event.message);
                }
                _ => {}
            }
        }
        timers.sort_by(|a, b| b.0.total_cmp(&a.0));
        let Some((at, timer)) = timers.pop() else {
            return told;
        };
        let now = at.max(e.now);
        e.handle(now, Event::TimerFired { timer });
    }
}
const COVER_ROW: &str = r#"{"id":"auto","symbol":"BTC-USDT","side":"SELL","type":"STOP_MARKET","status":"UNTRIGGERED","size":"6","price":"49750","triggerPrice":"50000","triggerPriceType":"INDEX","reduceOnly":true,"cumSuccessFillSize":"0"}"#;
fn orders_frame(rows: &str) -> String {
    format!(r#"{{"topic":"ws_zk_accounts_v3","type":"delta","contents":{{"orders":[{rows}]}}}}"#)
}
fn position_of(contracts: f64) -> safe_cex_engine::model::Position {
    let mut position = long_position();
    position.contracts = contracts;
    position
}

#[test]
fn a_part_fill_of_a_resting_order_is_told_once() {
    let (mut e, socket) = ready_with_socket();
    e.store_mut().set_positions(vec![position_of(6.0)]);
    parent_update(&mut e, socket, NOW + 5.0, 6.0, "OPEN", false);
    // Not before it has settled: the rest may fill, or Auto SL may cover it.
    assert!(part_warnings(&mut e, NOW + 900.0).is_empty());
    let (mut e, socket) = ready_with_socket();
    e.store_mut().set_positions(vec![position_of(6.0)]);
    parent_update(&mut e, socket, NOW + 5.0, 6.0, "OPEN", false);
    assert_eq!(
        part_warnings(&mut e, NOW + 5500.0),
        [
            "6 BTC of your BTCUSDT order has filled, but ApeX only activates its stop when the whole order has filled. Place a stop for 6 BTC now. If the rest fills too, ApeX’s own stop covers the whole order and you can cancel this one."
        ]
    );
    e.store_mut().set_positions(vec![position_of(8.0)]);
    parent_update(&mut e, socket, NOW + 6000.0, 8.0, "OPEN", false);
    assert!(part_warnings(&mut e, NOW + 12000.0).is_empty(), "once");
}

#[test]
fn a_part_fill_names_the_take_profit_when_the_order_has_only_that() {
    let (mut e, socket) = ready_with_socket();
    e.store_mut().set_positions(vec![position_of(6.0)]);
    ws(
        &mut e,
        socket,
        NOW + 5.0,
        &orders_frame(
            r#"{"id":"parent","symbol":"BTC-USDT","side":"BUY","type":"LIMIT","status":"OPEN","size":"10","price":"60000","cumSuccessFillSize":"6","openTpParams":{"triggerPrice":"65000","triggerPriceType":"MARKET"}}"#,
        ),
    );
    assert_eq!(
        part_warnings(&mut e, NOW + 5500.0),
        [
            "6 BTC of your BTCUSDT order has filled, but ApeX only activates its take profit when the whole order has filled. Place a take profit for 6 BTC now. If the rest fills too, ApeX’s own take profit covers the whole order and you can cancel this one."
        ]
    );
}

#[test]
fn a_part_fill_that_is_covered_whole_or_closed_is_not_told() {
    for case in ["covered", "whole", "closed", "no legs"] {
        let (mut e, socket) = ready_with_socket();
        let held = if case == "closed" { 0.0 } else { 6.0 };
        e.store_mut().set_positions(vec![position_of(held)]);
        if case == "no legs" {
            ws(
                &mut e,
                socket,
                NOW + 5.0,
                &orders_frame(
                    r#"{"id":"parent","symbol":"BTC-USDT","side":"BUY","type":"LIMIT","status":"OPEN","size":"10","price":"60000","cumSuccessFillSize":"6"}"#,
                ),
            );
        } else {
            parent_update(&mut e, socket, NOW + 5.0, 6.0, "OPEN", false);
        }
        match case {
            "covered" => ws(&mut e, socket, NOW + 6.0, &orders_frame(COVER_ROW)),
            "whole" => parent_update(&mut e, socket, NOW + 6.0, 10.0, "FILLED", false),
            _ => {}
        }
        assert!(part_warnings(&mut e, NOW + 5500.0).is_empty(), "{case}");
    }
}

#[test]
fn a_later_fill_beyond_the_covered_part_is_told_for_what_is_left() {
    let (mut e, socket) = ready_with_socket();
    e.store_mut().set_positions(vec![position_of(6.0)]);
    parent_update(&mut e, socket, NOW + 5.0, 6.0, "OPEN", false);
    ws(&mut e, socket, NOW + 6.0, &orders_frame(COVER_ROW));
    assert!(part_warnings(&mut e, NOW + 5500.0).is_empty());
    e.store_mut().set_positions(vec![position_of(8.0)]);
    parent_update(&mut e, socket, NOW + 6000.0, 8.0, "OPEN", false);
    let told = part_warnings(&mut e, NOW + 11500.0);
    assert_eq!(told.len(), 1);
    assert!(
        told[0].starts_with("2 BTC of your BTCUSDT order has filled"),
        "{told:?}"
    );
}

#[test]
fn steady_part_fills_are_told_five_seconds_after_the_newest_and_fifteen_after_the_first() {
    let (mut e, socket) = ready_with_socket();
    e.store_mut().set_positions(vec![position_of(6.0)]);
    let mut last = None;
    for (at, filled, due) in [
        (5.0, 1.0, 5005.0),
        (4005.0, 2.0, 9005.0),
        (8005.0, 3.0, 13005.0),
        (12005.0, 4.0, 15005.0),
        (14005.0, 5.0, 15005.0),
    ] {
        parent_update(&mut e, socket, NOW + at, filled, "OPEN", false);
        let out = actions(&mut e);
        if let Some(earlier) = last {
            let cleared =
                |a: &Action| matches!(a, Action::ClearTimer { timer } if *timer == earlier);
            assert!(out.iter().any(cleared), "{at}");
        }
        last = out.iter().find_map(|action| match action {
            Action::SetTimer { timer, at_ms } if *at_ms == NOW + due => Some(*timer),
            _ => None,
        });
        assert!(last.is_some(), "{at}");
    }
    let timer = last.unwrap();
    e.handle(NOW + 15005.0, Event::TimerFired { timer });
    let told = part_warnings(&mut e, NOW + 15006.0);
    assert_eq!(told.len(), 1);
    assert!(told[0].starts_with("5 BTC of your"), "{told:?}");
}
