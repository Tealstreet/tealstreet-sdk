// The protected signer store is Linux-only, so tests that need it are Linux-only too.
#![cfg_attr(not(target_os = "linux"), allow(dead_code, unused_imports))]
use super::*;
use crate::accounts::testing;
use crate::delegated::{DelegatedPair, prepare_delegated};
use safe_cex_engine::{HttpRequest, RequestId, SocketId};
use safe_cex_native::{
    BoundHttp, Events, HostEvent, HttpPrepareError, HttpPrepareFuture, PreparedHttp, ServerConfig,
    Transport,
};
use safe_cex_remote_signer::SignerLink;
use std::time::Duration;
use tokio::sync::mpsc;

#[path = "session_delegated_activation_tests.rs"]
mod activation;

#[path = "automation_dispatch_tests.rs"]
mod automation_dispatch;

#[cfg(feature = "delegated-order-frames")]
#[path = "session_order_frames_tests.rs"]
mod order_frames;

#[cfg(feature = "delegated-order-frames")]
#[path = "session_action_frames_tests.rs"]
mod action_frames;

#[derive(Clone, Default)]
struct Tape {
    writes: Arc<Mutex<Vec<String>>>,
    requests: Arc<Mutex<Vec<Value>>>,
    client_order_ids: Arc<Mutex<Vec<String>>>,
    reduce_only: Arc<Mutex<Vec<bool>>>,
    hold: bool,
    two_orders: bool,
    paced_cancel_orders: usize,
    closing_limit: bool,
    close_unknown: bool,
    full_stop: bool,
    /// A stop on half the position, which `be` must replace rather than edit.
    half_stop: bool,
    private_socket: Arc<Mutex<Option<(SocketId, Events)>>>,
    closed_positions: Arc<std::sync::atomic::AtomicBool>,
    defer_positions: Arc<std::sync::atomic::AtomicBool>,
    held_positions: Arc<Mutex<Vec<(RequestId, Events)>>>,
    expected_key: Option<String>,
    waiting: Arc<Mutex<Vec<(RequestId, Events)>>>,
    /// The census lists a working order `map_order` cannot type (TEAL-935 review B).
    unmappable_order: bool,
    /// Private sockets opened, to push frames on or drop.
    private_sockets: Arc<Mutex<Vec<(SocketId, Events)>>>,
}

fn answer(events: &Events, id: RequestId, body: String) {
    let _ = events.send(HostEvent::HttpStart {
        request: id,
        status: 200,
        headers: String::new(),
    });
    let _ = events.send(HostEvent::HttpChunk(id, body.into_bytes()));
    let _ = events.send(HostEvent::HttpEnd(id));
}

impl Tape {
    #[cfg(feature = "delegated-order-frames")]
    fn release_positions(&self) {
        self.defer_positions
            .store(false, std::sync::atomic::Ordering::SeqCst);
        for (id, events) in self.held_positions.lock().unwrap().drain(..) {
            answer(&events, id, synthetic_positions().to_string());
        }
    }
    /// An order update on the account's private stream.
    #[cfg(feature = "delegated-order-frames")]
    fn push_order(&self, mut row: Value) {
        row["category"] = "linear".into();
        row["updatedTime"] = "2000".into();
        let (socket, events) = self.private_socket.lock().unwrap().clone().unwrap();
        let frame = json!({"topic":"order","creationTime":2000,"data":[row]});
        events
            .send(HostEvent::WsMessage(socket, frame.to_string()))
            .unwrap();
    }
    fn finish_unknown(&self) {
        self.finish(json!({}));
    }
    #[cfg(feature = "delegated-order-frames")]
    fn finish_placed(&self) {
        let link = self.client_order_ids.lock().unwrap().last().cloned();
        self.finish(json!({"orderId":"native-one","list":[
            {"orderId":"native-one","orderLinkId":link,"symbol":"BTCUSDT"}
        ]}));
    }
    /// The held edit or cancel of the resting order went through.
    #[cfg(feature = "delegated-order-frames")]
    fn finish_resting(&self) {
        self.finish(json!({"orderId":"resting-order","list":[
            {"orderId":"resting-order","orderLinkId":"resting-client","symbol":"BTCUSDT"}
        ]}));
    }
    fn finish(&self, result: Value) {
        for (id, events) in self.waiting.lock().unwrap().drain(..) {
            let reply = json!({"retCode":0,"retMsg":"OK","result":result,
                "retExtInfo":{"list":[{"code":0,"msg":"OK"}]}});
            answer(&events, id, reply.to_string());
        }
    }
}

impl Transport for Tape {
    fn prepare_http(
        &self,
        _: HttpRequest,
        _: safe_cex_engine::request_context::RoutingIntent,
    ) -> HttpPrepareFuture {
        let tape = self.clone();
        Box::pin(async move { Ok(Box::new(PreparedTape(tape)) as Box<dyn PreparedHttp>) })
    }

    fn connect(
        &self,
        socket: SocketId,
        url: String,
        events: Events,
    ) -> mpsc::UnboundedSender<String> {
        if url.contains("/private") {
            self.private_sockets
                .lock()
                .unwrap()
                .push((socket, events.clone()));
        }
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let _ = events.send(HostEvent::WsOpened(socket));
        if url.contains("/private") {
            *self.private_socket.lock().unwrap() = Some((socket, events.clone()));
        }
        tokio::task::spawn_local(async move {
            while let Some(text) = rx.recv().await {
                let value: Value = serde_json::from_str(&text).unwrap();
                if matches!(value["op"].as_str(), Some("auth" | "subscribe")) {
                    let reply = json!({"success":true,"op":value["op"],"ret_msg":""});
                    let _ = events.send(HostEvent::WsMessage(socket, reply.to_string()));
                }
            }
        });
        tx
    }

    fn request(&self, request: HttpRequest, events: Events) {
        let path = request.url.split('?').next().unwrap();
        let mutation = path.contains("/v5/order/create")
            || path.contains("/v5/order/amend")
            || path.contains("/v5/order/cancel")
            || path.contains("/v5/position/set-leverage")
            || path.contains("/v5/position/switch-mode")
            || path.contains("/v5/account/set-margin-mode")
            || path.contains("/v5/position/trading-stop");
        if mutation {
            self.requests.lock().unwrap().push(json!({"path":path,"body":serde_json::from_str::<Value>(request.body.as_deref().unwrap_or("null")).unwrap()}));
            if path.contains("/create") {
                let body: Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
                let rows = body
                    .get("request")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_else(|| vec![body]);
                self.client_order_ids.lock().unwrap().extend(
                    rows.iter()
                        .map(|row| row["orderLinkId"].as_str().unwrap_or_default().to_owned()),
                );
                self.reduce_only.lock().unwrap().extend(
                    rows.iter()
                        .map(|row| row["reduceOnly"].as_bool().unwrap_or(false)),
                );
            }
            assert!(
                request
                    .headers
                    .iter()
                    .any(|(name, value)| name.eq_ignore_ascii_case("X-BAPI-API-KEY")
                        && Some(value) == self.expected_key.as_ref())
            );
            assert!(
                request
                    .headers
                    .iter()
                    .any(|(name, value)| name.eq_ignore_ascii_case("X-BAPI-SIGN")
                        && !value.is_empty())
            );
            self.writes.lock().unwrap().push(
                path.rsplit('/')
                    .next()
                    .unwrap()
                    .split('-')
                    .next()
                    .unwrap()
                    .to_owned(),
            );
            if self.hold {
                self.waiting.lock().unwrap().push((request.id, events));
                return;
            }
            if path.contains("/create") {
                let payload: Value =
                    serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
                let closes = payload["reduceOnly"] == true
                    || payload["request"]
                        .as_array()
                        .is_some_and(|rows| rows.iter().any(|row| row["reduceOnly"] == true));
                if closes && self.close_unknown {
                    answer(
                        &events,
                        request.id,
                        json!({"retCode":0,"retMsg":"OK","result":{}}).to_string(),
                    );
                    return;
                }
                if closes {
                    self.closed_positions
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                }
            }
            let result = if path.ends_with("/cancel-all") {
                json!({"retCode":0,"retMsg":"OK","result":{"list":[{"orderId":"resting-order","orderLinkId":"resting-client"}]}})
            } else if path.ends_with("-batch") {
                let payload: Value =
                    serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
                let rows: Vec<Value> = payload["request"].as_array().unwrap().iter().enumerate().map(|(index, row)| {
                    let fallback = if index == 0 { "native-one".to_owned() } else { format!("native-{}", index + 1) };
                    json!({"orderId":row.get("orderId").and_then(Value::as_str).unwrap_or(&fallback),"orderLinkId":row["orderLinkId"],"symbol":row["symbol"]})
                }).collect();
                let codes: Vec<Value> = rows.iter().map(|_| json!({"code":0,"msg":"OK"})).collect();
                json!({"retCode":0,"retMsg":"OK","result":{"list":rows},"retExtInfo":{"list":codes}})
            } else {
                let payload: Value =
                    serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
                if path.contains("/create") && payload["reduceOnly"] == true {
                    self.closed_positions
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                }
                json!({"retCode":0,"retMsg":"OK","result":{"orderId":payload.get("orderId").and_then(Value::as_str).unwrap_or("native-one")}})
            };
            answer(&events, request.id, result.to_string());
            return;
        }
        let fixtures: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/delegated-bybit-public.json"
        ))
        .unwrap();
        let result = if path.ends_with("/market/instruments-info") {
            if request.url.contains("PreLaunch") {
                json!({"retCode":0,"result":{"category":"linear","list":[]}})
            } else {
                fixtures["instruments"].clone()
            }
        } else if path.ends_with("/market/tickers") {
            fixtures["tickers"].clone()
        } else if path.ends_with("/account/info") {
            json!({"retCode":0,"result":{"marginMode":"REGULAR_MARGIN","unifiedMarginStatus":4}})
        } else if path.ends_with("/account/wallet-balance") {
            json!({"retCode":0,"result":{"list":[{"accountType":"UNIFIED",
                "totalEquity":"10000","totalWalletBalance":"10000","totalMarginBalance":"10000",
                "totalAvailableBalance":"10000","totalPerpUPL":"0",
                "coin":[{"coin":"USDT","walletBalance":"10000","equity":"10000","usdValue":"10000",
                    "availableToWithdraw":"10000","unrealisedPnl":"0","locked":"0"}]}]}})
        } else if path.ends_with("/order/realtime") {
            let mut result = json!({"retCode":0,"result":{"list":[{"orderId":"resting-order","orderLinkId":"resting-client",
                "symbol":"BTCUSDT","orderType":"Limit","side":"Buy","orderStatus":"New",
                "price":"50000","qty":"0.001","cumExecQty":"0","leavesQty":"0.001",
                "reduceOnly":false,"timeInForce":"GTC","positionIdx":0,
                "createdTime":"1000","updatedTime":"1000"}],"nextPageCursor":""}});
            if self.closing_limit {
                result["result"]["list"][0]["side"] = "Sell".into();
                result["result"]["list"][0]["reduceOnly"] = true.into();
            }
            if self.full_stop && request.url.contains("settleCoin=USDT") {
                let list = result["result"]["list"].as_array_mut().unwrap();
                list.push(full_stop_row("full-stop", "49000"));
            }
            if self.half_stop && request.url.contains("settleCoin=USDT") {
                let mut row = full_stop_row("half-stop", "49000");
                row["createType"] = "CreateByPartialStopLoss".into();
                row["tpslMode"] = "Partial".into();
                row["qty"] = "0.0005".into();
                row["leavesQty"] = "0.0005".into();
                let list = result["result"]["list"].as_array_mut().unwrap();
                list.push(row);
            }
            if self.unmappable_order {
                result["result"]["list"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({
                    "orderId":"unmappable","orderLinkId":"","symbol":"BTCUSDT",
                    "orderType":"FutureType","stopOrderType":"UNKNOWN","tpslMode":"Full",
                    "side":"Buy","orderStatus":"New","price":"40000","qty":"0.001",
                    "cumExecQty":"0","leavesQty":"0.001","triggerPrice":"0.00",
                    "reduceOnly":false,"timeInForce":"GTC","positionIdx":0,
                    "createdTime":"1000","updatedTime":"1000"}));
            }
            if self.paced_cancel_orders != 0 && request.url.contains("settleCoin=USDT") {
                let list = result["result"]["list"].as_array_mut().unwrap();
                let resting = list[0].clone();
                for index in 0..self.paced_cancel_orders {
                    let mut order = resting.clone();
                    order["orderId"] = format!("paced-order-{index}").into();
                    order["orderLinkId"] = "".into();
                    list.push(order);
                }
            }
            if self.two_orders {
                let mut second = result["result"]["list"][0].clone();
                second["orderId"] = "second-resting-order".into();
                second["orderLinkId"] = "second-resting-client".into();
                result["result"]["list"]
                    .as_array_mut()
                    .unwrap()
                    .push(second);
            }
            result
        } else if path.ends_with("/position/list") {
            if self
                .defer_positions
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                self.held_positions
                    .lock()
                    .unwrap()
                    .push((request.id, events));
                return;
            }
            if self
                .closed_positions
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                json!({"retCode":0,"result":{"list":[],"nextPageCursor":""}})
            } else {
                synthetic_positions()
            }
        } else {
            json!({"retCode":0,"retMsg":"OK","result":{"list":[]}})
        };
        answer(&events, request.id, result.to_string());
    }
}

/// Bybit's Full position stop: a position setting with no own order quantity.
fn full_stop_row(id: &str, trigger: &str) -> Value {
    json!({"orderId":id,"orderLinkId":"","symbol":"BTCUSDT",
        "orderType":"Market","stopOrderType":"StopLoss","tpslMode":"Full",
        "createType":"CreateByStopLoss","side":"Sell","orderStatus":"Untriggered",
        "price":"0","qty":"0","cumExecQty":"0","leavesQty":"0",
        "triggerPrice":trigger,"triggerBy":"MarkPrice","reduceOnly":true,
        "closeOnTrigger":true,"timeInForce":"IOC","positionIdx":0,
        "createdTime":"1000","updatedTime":"1000"})
}

fn synthetic_positions() -> Value {
    json!({"retCode":0,"result":{"list":[{"symbol":"BTCUSDT","positionIdx":0,
        "side":"Buy","size":"0.001","leverage":"10","avgPrice":"50000",
        "markPrice":"50000","positionValue":"50","positionIM":"5",
        "unrealisedPnl":"0","cumRealisedPnl":"0","liqPrice":"0"}],"nextPageCursor":""}})
}

struct PreparedTape(Tape);
struct BoundTape(Tape, HttpRequest);

impl std::fmt::Debug for PreparedTape {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PreparedTape")
    }
}
impl std::fmt::Debug for BoundTape {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BoundTape")
    }
}
impl PreparedHttp for PreparedTape {
    fn bind(self: Box<Self>, packet: HttpRequest) -> Result<Box<dyn BoundHttp>, HttpPrepareError> {
        Ok(Box::new(BoundTape(self.0, packet)))
    }
}
impl BoundHttp for BoundTape {
    fn ready(&self) -> bool {
        true
    }
    fn dispatch(self: Box<Self>, events: Events) -> tokio::task::AbortHandle {
        self.0.request(self.1, events);
        tokio::spawn(async {}).abort_handle()
    }
}

fn init(venue: &str) -> InitPayload {
    InitPayload {
        account_name: "synthetic-main".into(),
        exchange_name: venue.into(),
        key: "synthetic-key".into(),
        ..Default::default()
    }
}

fn delegated_account(registry: &Registry, user: &str, venue: &str, tape: Tape) -> Arc<Account> {
    delegated_account_with_algo_inbox(registry, user, venue, tape).0
}

fn delegated_account_with_algos(
    registry: &Registry,
    user: &str,
    venue: &str,
    tape: Tape,
    start_algos: bool,
) -> Arc<Account> {
    let (account, inbox) = delegated_account_with_algo_inbox(registry, user, venue, tape);
    if start_algos {
        testing::run_algos(account, SignerLink::new(0, Arc::new(|_| false)), inbox)
    } else {
        account
    }
}

/// `delegated_account_with_algos` built Cosigned and upgraded in place, so it can return to the
/// browser's signer; every frame its browser is sent lands in `browser`.
#[cfg(feature = "delegated-order-frames")]
fn upgraded_account_with_algos(
    registry: &Registry,
    user: &str,
    tape: Tape,
    browser: Arc<Mutex<Vec<String>>>,
) -> Arc<Account> {
    let link = SignerLink::new(
        7,
        Arc::new(move |frame| {
            browser.lock().unwrap().push(frame);
            true
        }),
    );
    let (account, inbox) =
        delegated_account_linked(registry, user, "bybit", tape, Some(link.clone()));
    testing::run_algos(account, link, inbox)
}

fn delegated_account_with_algo_inbox(
    registry: &Registry,
    user: &str,
    venue: &str,
    tape: Tape,
) -> (
    Arc<Account>,
    mpsc::UnboundedReceiver<crate::algos::AlgoInput>,
) {
    delegated_account_linked(registry, user, venue, tape, None)
}

/// With a `link`, the account was built Cosigned on it and upgraded in place.
fn delegated_account_linked(
    registry: &Registry,
    user: &str,
    venue: &str,
    tape: Tape,
    link: Option<Arc<SignerLink>>,
) -> (
    Arc<Account>,
    mpsc::UnboundedReceiver<crate::algos::AlgoInput>,
) {
    let mut setup = init("bybit");
    setup.key = format!("synthetic-key-{user}");
    let mut tape = tape;
    tape.expected_key = Some(setup.key.clone());
    let prepared = prepare_delegated(
        &setup,
        DelegatedPair::new(
            setup.key.clone(),
            format!("synthetic-signing-fixture-{user}"),
            None,
        ),
    )
    .unwrap_or_else(|_| panic!("synthetic Bybit setup"));
    let upgraded = link.as_ref().map(|link| {
        let mut cosigned = init("bybit");
        cosigned.key = setup.key.clone();
        testing::upgraded_signing(&cosigned, link.clone(), prepared.resident.clone())
    });
    let (options, provider) = match &upgraded {
        Some((options, _, provider)) => (options, provider.clone()),
        None => (&prepared.options, prepared.resident.provider()),
    };
    let (handle, _) = safe_cex_native::spawn_venue_account(
        "bybit",
        options,
        tape,
        Some(provider),
        ServerConfig::default(),
    )
    .unwrap();
    let (mut account, inbox) = testing::account_on(
        testing::HeldLoad {
            placed: Arc::default(),
            load_after_ms: None,
            ticker: false,
        },
        (user, "synthetic-main", venue),
        Some(SignerLink::new(0, Arc::new(|_| false))),
        crate::delegated::fingerprint(&setup),
        Arc::new(crate::algos::Running::new(Arc::new(
            tokio::sync::watch::channel(0).0,
        ))),
    );
    let inner = Arc::get_mut(&mut account).unwrap();
    inner.handle.dispose();
    inner.handle = handle;
    inner.link = link;
    match upgraded {
        Some((_, signing, _)) => inner.signing = signing,
        None => inner.signing.set_test_resident(prepared.resident),
    }
    if venue == "bybit" {
        testing::bind_identity(&mut account, &setup);
    }
    testing::register(registry, &account);
    (account, inbox)
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn delegated_fixture_keeps_identity_when_native_algos_are_enabled_or_disabled() {
    tokio::task::LocalSet::new()
        .run_until(async {
            for start_algos in [false, true] {
                let registry = crate::accounts::tests::registry();
                let account = delegated_account_with_algos(
                    &registry,
                    "A",
                    "bybit",
                    Tape::default(),
                    start_algos,
                );
                let mut renamed = init("bybit");
                renamed.key = "synthetic-key-A".into();
                renamed.account_name = "renamed-label".into();
                let identity = crate::accounts::identity::digest("A", &renamed)
                    .unwrap()
                    .unwrap();
                assert_eq!(account.registry_name(), identity);
                assert!(testing::holdings(&registry).contains_key(&("A".into(), identity)));
                let holder = registry.next_id();
                let joined = registry
                    .obtain_delegated(
                        "A",
                        &renamed,
                        holder,
                        None,
                        Arc::new(|_| true),
                        DelegatedPair::new(
                            renamed.key.clone(),
                            "synthetic-signing-fixture-A".into(),
                            None,
                        ),
                    )
                    .await
                    .unwrap();
                assert!(Arc::ptr_eq(&account, &joined));
                assert!(Arc::ptr_eq(
                    &account,
                    &registry.held("A", &renamed.account_name, holder).unwrap()
                ));
                assert!(registry.held("B", &renamed.account_name, holder).is_none());
                assert_eq!(registry.account_count(), 1);
                registry.dispose(&account, Disposal::PageDisposed);
            }
        })
        .await;
}

async fn joined(
    registry: Arc<Registry>,
    user: &str,
    account: Arc<Account>,
) -> (Session, crate::out::Receiver) {
    let (mut session, sent) = joined_without_runtime_opt_in(registry, user, account).await;
    session.order_frames_enabled = crate::order_contract::enabled();
    (session, sent)
}

async fn joined_without_runtime_opt_in(
    registry: Arc<Registry>,
    user: &str,
    account: Arc<Account>,
) -> (Session, crate::out::Receiver) {
    let (out, sent, _) = Out::channel(256);
    let mut session = Session::new(
        registry,
        Arc::new(Metrics::default()),
        Identity {
            user: Some(user.into()),
            chat_handle: None,
            token: None,
            resume_from: None,
            resumable: false,
            builder_fee_exempt: false,
            blofin_broker_id: None,
        },
        out.clone(),
    );
    crate::accounts::tests::hold_live(&account, session.socket, out.outbox());
    // Preserve the supplied fixture's original COSIGNED/DELEGATED account kind.
    // The new argument records that provenance without changing its construction.
    let admitted_mode = account.actual_signing_mode();
    session
        .join(
            account.clone(),
            out.with_instance_id(None),
            admitted_mode,
            Preferences::default(),
        )
        .await;
    if account.delegated().is_some() {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if account
                    .handle
                    .read(|store| {
                        store.loaded().orders
                            && store.loaded().positions
                            && store.positions().iter().any(|p| p.symbol == "BTCUSDT")
                    })
                    .await
                    == Some(true)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("synthetic private startup completes");
    }
    (session, sent)
}

/// Stops the account as a server shutdown does, once its algo host has begun to end.
#[cfg(feature = "delegated-order-frames")]
async fn shut_down(registry: &Arc<Registry>, account: &Arc<Account>) {
    registry.user_drains.box_draining(true);
    account.delegated().unwrap().revoke();
    let (begun, stopping) = tokio::sync::oneshot::channel();
    let dispose = crate::algos::AlgoInput::Dispose {
        reason: "the server is restarting".into(),
        stopped: None,
        server_stopped: Some(begun),
        signer_failed: false,
    };
    assert!(account.algos.as_ref().unwrap().send(dispose).is_ok());
    stopping.await.unwrap();
}

fn placement() -> Value {
    json!({"symbol":"BTCUSDT","type":"limit","side":"buy","amount":0.001,"price":50000})
}

async fn call(session: &mut Session, request: &str, method: &str, args: Value) {
    session
        .handle(
            &json!({"t":"msg","d":{"accountName":"synthetic-main","op":"callMethod",
        "data":{"requestId":request,"method":method,"args":args}}})
            .to_string(),
        )
        .await
        .unwrap();
}

async fn reply(sent: &mut crate::out::Receiver, request: &str) -> Value {
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(text) = sent.recv().await {
            let value: Value = serde_json::from_str(&text).unwrap();
            assert_ne!(value["t"], "sign-req");
            if value["d"]["op"] == "callMethod:done" && value["d"]["data"]["requestId"] == request {
                return value["d"]["data"].clone();
            }
        }
        panic!("call reply missing")
    })
    .await
    .unwrap_or_else(|_| panic!("bounded call reply for {request}"))
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn delegated_manual_writes_require_hosted_venue_support() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = crate::accounts::tests::registry();
            let tape = Tape::default();
            // Hyro is now hosted; TxFlow retains the missing-native-origin refusal control.
            let account = delegated_account(&registry, "A", "txflow", tape.clone());
            let (mut session, mut sent) = joined(registry.clone(), "A", account.clone()).await;
            call(&mut session, "flag", "placeOrder", json!([placement()])).await;
            let result = reply(&mut sent, "flag").await;
            assert_eq!(result["success"], false);
            assert_eq!(result["result"]["name"], "UnsupportedMethod");
            assert!(tape.writes.lock().unwrap().is_empty());
            registry.dispose(&account, Disposal::PageDisposed);
        })
        .await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn delegated_calls_use_the_resident_provider_and_existing_order_audit() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = crate::accounts::tests::registry();
            let tape = Tape::default();
            let account = delegated_account(&registry, "A", "bybit", tape.clone());
            let (mut session, mut sent) = joined(registry.clone(), "A", account.clone()).await;
            call(&mut session, "place", "placeOrder", json!([placement()])).await;
            {
                let pending = session.joined["synthetic-main"]
                    .client
                    .pending
                    .lock()
                    .unwrap();
                let audit = pending
                    .values()
                    .find_map(|entry| entry.audit.as_ref())
                    .expect("existing audit attached");
                assert_eq!(
                    (&*audit.who.user, &*audit.who.account, &*audit.who.venue),
                    ("A", "synthetic-main", "bybit")
                );
                assert_eq!(audit.fields["op"], "placeOrders");
            }
            assert_eq!(
                reply(&mut sent, "place").await,
                json!({"requestId":"place","success":true,"result":["native-one"]})
            );
            let mut close = placement();
            close["reduceOnly"] = true.into();
            call(&mut session, "close", "placeOrder", json!([close])).await;
            assert_eq!(reply(&mut sent, "close").await["success"], true);
            call(
                &mut session,
                "amend",
                "updateOrder",
                json!([{"order":{"id":"resting-order","symbol":"BTCUSDT"},"update":{"price":51000}}]),
            )
            .await;
            let refused = reply(&mut sent, "amend").await;
            assert_eq!(refused["success"], false);
            assert_eq!(refused["result"]["name"], "DelegatedActionUnavailable");
            call(
                &mut session,
                "cancel",
                "cancelOrders",
                json!([[{"id":"resting-order","symbol":"BTCUSDT"}]]),
            )
            .await;
            let refused = reply(&mut sent, "cancel").await;
            assert_eq!(refused["success"], false);
            assert_eq!(refused["result"]["name"], "DelegatedActionUnavailable");
            assert_eq!(*tape.writes.lock().unwrap(), ["create", "create"]);
            assert_eq!(*tape.reduce_only.lock().unwrap(), [false, true]);
            assert!(account.link.is_none());
            registry.dispose(&account, Disposal::PageDisposed);
        })
        .await;
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn delegated_unknown_is_terminal_without_automatic_resend() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = crate::accounts::tests::registry();
            let tape = Tape {
                hold: true,
                ..Default::default()
            };
            let account = delegated_account(&registry, "A", "bybit", tape.clone());
            let (mut session, mut sent) = joined(registry.clone(), "A", account.clone()).await;
            call(&mut session, "unknown", "placeOrder", json!([placement()])).await;
            for _ in 0..100 {
                tokio::task::yield_now().await;
                if !tape.waiting.lock().unwrap().is_empty() {
                    break;
                }
            }
            assert_eq!(tape.writes.lock().unwrap().len(), 1);
            tape.finish_unknown();
            let result = reply(&mut sent, "unknown").await;
            assert_eq!(result["success"], false);
            assert_eq!(result["result"]["outcome"], "unknown");
            assert!(
                result["result"]["message"]
                    .as_str()
                    .is_some_and(|m| !m.is_empty())
            );
            tokio::time::advance(Duration::from_secs(120)).await;
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
            assert_eq!(tape.writes.lock().unwrap().len(), 1);
            assert!(
                session.joined["synthetic-main"]
                    .client
                    .pending
                    .lock()
                    .unwrap()
                    .is_empty()
            );
            let (_rejoined, _resumed_frames) = joined(registry.clone(), "A", account.clone()).await;
            tokio::time::advance(Duration::from_secs(30)).await;
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
            assert_eq!(tape.writes.lock().unwrap().len(), 1);
            registry.dispose(&account, Disposal::PageDisposed);
        })
        .await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn delegated_write_completion_keeps_its_user_during_a_login_switch() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = crate::accounts::tests::registry();
            let first = Tape {
                hold: true,
                ..Default::default()
            };
            let a = delegated_account(&registry, "A", "bybit", first.clone());
            let (mut old, mut old_frames) = joined(registry.clone(), "A", a.clone()).await;
            call(&mut old, "from-A", "placeOrder", json!([placement()])).await;
            for _ in 0..100 {
                tokio::task::yield_now().await;
                if !first.waiting.lock().unwrap().is_empty() {
                    break;
                }
            }
            assert_eq!(first.writes.lock().unwrap().len(), 1);
            let second = Tape::default();
            let b = delegated_account(&registry, "B", "bybit", second.clone());
            let (mut current, mut current_frames) = joined(registry.clone(), "B", b.clone()).await;
            call(&mut current, "from-B", "placeOrder", json!([placement()])).await;
            assert_eq!(reply(&mut current_frames, "from-B").await["success"], true);
            {
                let pending = old.joined["synthetic-main"].client.pending.lock().unwrap();
                assert_eq!(
                    pending
                        .values()
                        .next()
                        .unwrap()
                        .audit
                        .as_ref()
                        .unwrap()
                        .who
                        .user,
                    "A"
                );
            }
            first.finish_unknown();
            assert_eq!(
                reply(&mut old_frames, "from-A").await["result"]["outcome"],
                "unknown"
            );
            while let Ok(text) = current_frames.try_recv() {
                let value: Value = serde_json::from_str(&text).unwrap();
                assert_ne!(value["d"]["data"]["requestId"], "from-A");
            }
            assert_eq!(first.writes.lock().unwrap().len(), 1);
            assert_eq!(second.writes.lock().unwrap().len(), 1);
            registry.dispose(&a, Disposal::PageDisposed);
            registry.dispose(&b, Disposal::PageDisposed);
        })
        .await;
}

#[tokio::test]
async fn cosigned_call_method_reply_keeps_its_existing_bytes() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = crate::accounts::tests::registry();
            let account = testing::trading_account(&registry, "A", &init("bybitspot"));
            let (mut session, mut sent) = joined(registry.clone(), "A", account.clone()).await;
            call(&mut session, "legacy", "placeOrder", json!([placement()])).await;
            assert_eq!(
                reply(&mut sent, "legacy").await.to_string(),
                r#"{"requestId":"legacy","result":["o-0"],"success":true}"#
            );
            assert!(account.delegated().is_none());
            assert!(account.link.is_some());
            registry.dispose(&account, Disposal::PageDisposed);
        })
        .await;
}

#[cfg(target_os = "linux")]
#[cfg(not(feature = "delegated-order-frames"))]
#[tokio::test]
async fn disabled_order_frames_refuse_even_an_existing_delegated_resident() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = crate::accounts::tests::registry();
            let tape = Tape::default();
            let account = delegated_account(&registry, "A", "bybit", tape.clone());
            let (mut session, mut sent) = joined(registry.clone(), "A", account.clone()).await;
            let f: Value =
                serde_json::from_str(include_str!("../tests/data/delegated-orders-v1.json"))
                    .unwrap();
            let mut submit = f["submit"].clone();
            submit["d"]["accountName"] = "synthetic-main".into();
            session.handle(&submit.to_string()).await.unwrap();
            let outcome = tokio::time::timeout(Duration::from_secs(2), async {
                while let Some(text) = sent.recv().await {
                    let v: Value = serde_json::from_str(&text).unwrap();
                    if v["t"] == "order.outcome" {
                        return v;
                    }
                }
                panic!("missing visible capability refusal")
            })
            .await
            .unwrap();
            assert_eq!(
                outcome["d"]["error"]["message"],
                "Order submissions aren’t available on this account connection"
            );
            assert!(tape.writes.lock().unwrap().is_empty());
            session.close();
            registry.dispose(&account, Disposal::PageDisposed);
        })
        .await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn venue_declaration_controls_existing_order_admission() {
    tokio::task::LocalSet::new()
        .run_until(async {
            for opted_in in [false, true] {
                crate::delegated::with_test_declaration(
                    json!({"venues": {
                        "bybit": {"remoteSigning": {"enabled": true}},
                        "binance": {"remoteSigning": {"enabled": opted_in}}
                    }}),
                    async {
                        let registry = crate::accounts::tests::registry();
                        let account =
                            delegated_account(&registry, "fixture", "binance", Tape::default());
                        let (mut session, _sent) =
                            joined(registry.clone(), "fixture", account.clone()).await;
                        assert_eq!(
                            session.order_admitted("synthetic-main", None),
                            cfg!(feature = "delegated-order-frames") && opted_in
                        );
                        session.close();
                        registry.dispose(&account, Disposal::PageDisposed);
                    },
                )
                .await;
            }
        })
        .await;
}

/// Claude r2 N17: the resident Auto SL task lives in the algo host's scope, so a write the venue
/// never answers lets go of the resident key when the host ends, not `WRITE_ANSWER` later: a
/// return to COSIGNED is never held busy past the account's algo host.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_unanswered_resident_write_lets_go_of_the_key_when_its_host_ends() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = crate::accounts::tests::registry();
            let tape = Tape {
                hold: true,
                ..Tape::default()
            };
            let writes = tape.writes.clone();
            let (account, inbox) = delegated_account_with_algo_inbox(&registry, "A", "bybit", tape);
            let gate = testing::resident_auto_stop_gate_on(&registry, &account);
            let account = testing::run_algos_with(
                account,
                SignerLink::new(0, Arc::new(|_| false)),
                inbox,
                None,
                gate,
            );
            let busy = testing::signer_busy;
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert!(
                account.deliver_risk_policy(crate::resident_auto_stop::Delivery {
                    revision: 1,
                    mode: json!({
                        "enabled": true,
                        "maxLoss": {"kind": "amount", "value": 1},
                        "bufferBps": 5,
                        "accountOverrides": {},
                        "autoStopLoss": true,
                    }),
                    ..Default::default()
                })
            );
            let written = tokio::time::timeout(Duration::from_secs(10), async {
                while writes.lock().unwrap().is_empty() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            assert!(written.is_ok(), "the resident places its stop");
            assert!(
                busy(&account),
                "control: the unanswered write holds the key"
            );

            let algos = account.algos.clone().unwrap();
            assert!(
                algos
                    .send(crate::algos::AlgoInput::Dispose {
                        reason: "test".into(),
                        stopped: None,
                        server_stopped: None,
                        signer_failed: false,
                    })
                    .is_ok()
            );
            let released = tokio::time::timeout(Duration::from_secs(5), async {
                while busy(&account) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            assert!(released.is_ok(), "the write's hold outlived its host");
            registry.dispose(&account, Disposal::PageDisposed);
        })
        .await;
}

/// TEAL-935 review B: Bybit never tells `orders.unreadable`, so a working order it cannot map
/// keeps its list stale after a reconnect without anyone being told. The resident keeps master's
/// gate there and still places its stop, rather than waiting silently on a list that never
/// clears. Moving it on that list is `a_list_stale_for_good_still_places_and_moves_the_stop_where_nothing_is_told`:
/// here Bybit's id-less Full stop holds its side, as on master (TEAL-871).
#[tokio::test]
async fn a_bybit_resident_keeps_its_stops_while_an_unmappable_order_keeps_the_list_stale() {
    tokio::task::LocalSet::new()
        .run_until(bybit_resident_after_an_unmappable_reconnect())
        .await;
}

async fn bybit_resident_after_an_unmappable_reconnect() {
    let registry = crate::accounts::tests::registry();
    let tape = Tape {
        unmappable_order: true,
        ..Tape::default()
    };
    let (requests, sockets) = (tape.requests.clone(), tape.private_sockets.clone());
    let (account, inbox) = delegated_account_with_algo_inbox(&registry, "A", "bybit", tape);
    let gate = testing::resident_auto_stop_gate_on(&registry, &account);
    let account = testing::run_algos_with(
        account,
        SignerLink::new(0, Arc::new(|_| false)),
        inbox,
        None,
        gate,
    );
    let until = |what: &'static str, done: Box<dyn Fn() -> bool>| async move {
        let met = tokio::time::timeout(Duration::from_secs(10), async {
            while !done() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(met.is_ok(), "{what}");
    };
    {
        let sockets = sockets.clone();
        until(
            "the private socket opens",
            Box::new(move || !sockets.lock().unwrap().is_empty()),
        )
        .await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (socket, events) = sockets.lock().unwrap()[0].clone();
    let _ = events.send(HostEvent::WsClosed(socket, 1006));
    {
        let sockets = sockets.clone();
        until(
            "the private socket reopens",
            Box::new(move || sockets.lock().unwrap().len() > 1),
        )
        .await;
    }
    tokio::time::sleep(Duration::from_millis(1000)).await;
    let loaded = account.handle.read(|store| store.loaded()).await.unwrap();
    assert!(
        loaded.orders && loaded.orders_stale,
        "control: the unmappable order keeps the list stale: {loaded:?}"
    );
    assert!(
        !account.handle.reports_unreadable_orders(),
        "control: Bybit tells no one of its unreadable orders"
    );

    assert!(
        account.deliver_risk_policy(crate::resident_auto_stop::Delivery {
            revision: 1,
            mode: json!({
                "enabled": true,
                "maxLoss": {"kind": "amount", "value": 1},
                "bufferBps": 5,
                "accountOverrides": {},
                "autoStopLoss": true,
            }),
            ..Default::default()
        })
    );
    {
        let requests = requests.clone();
        until(
            "the resident writes its stop",
            Box::new(move || !requests.lock().unwrap().is_empty()),
        )
        .await;
    }
    let written = requests.lock().unwrap()[0].clone();
    assert!(
        written["path"]
            .as_str()
            .unwrap()
            .ends_with("/position/trading-stop"),
        "{written}"
    );
    registry.dispose(&account, Disposal::PageDisposed);
}

/// TEAL-835: the resident Auto SL task lives in the algo host's scope and ends with it, on a
/// dispose and on a router fence (which returns before the dispose path).
#[cfg(target_os = "linux")]
#[tokio::test]
async fn the_resident_auto_stop_ends_with_its_algo_host() {
    for fence in [false, true] {
        tokio::task::LocalSet::new()
            .run_until(async {
                let registry = crate::accounts::tests::registry();
                let (account, inbox) =
                    delegated_account_with_algo_inbox(&registry, "A", "bybit", Tape::default());
                let alive = Arc::new(());
                let watch = Arc::downgrade(&alive);
                let gate = crate::resident_auto_stop::Gate {
                    may_write: Arc::new(move || {
                        let _resident = &alive;
                        false
                    }),
                    admit: Arc::new(|_, _, _| None),
                    delivered: Arc::new(|| 0),
                    authority: crate::resident_auto_stop::authorizing(),
                    cover: Arc::new(|| None),
                    lease: None,
                    holds: Default::default(),
                };
                let host = tokio::task::spawn_local(crate::algos::run_with_identity(
                    account.handle.clone(),
                    1_000_000,
                    crate::audit::Who {
                        user: account.user.clone(),
                        account: account.name.clone(),
                        venue: account.venue.clone(),
                    },
                    Box::new(|_| {}),
                    Box::new(|_| crate::algos::Holding::default()),
                    None,
                    account.placed.clone(),
                    account.held.clone(),
                    account.running.clone(),
                    account.twap_owner.clone(),
                    None,
                    None,
                    Some(gate),
                    inbox,
                ));
                tokio::time::sleep(Duration::from_millis(200)).await;
                assert!(watch.upgrade().is_some(), "the resident runs with its host");
                let algos = account.algos.clone().unwrap();
                let input = if fence {
                    crate::algos::AlgoInput::RouterFence {
                        stopped: Box::new(|_| {}),
                    }
                } else {
                    crate::algos::AlgoInput::Dispose {
                        reason: "test".into(),
                        stopped: None,
                        server_stopped: None,
                        signer_failed: false,
                    }
                };
                assert!(algos.send(input).is_ok());
                let ended = tokio::time::timeout(Duration::from_secs(5), async {
                    while watch.upgrade().is_some() {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                })
                .await;
                assert!(
                    ended.is_ok(),
                    "fence={fence}: the resident outlived its host"
                );
                tokio::time::timeout(Duration::from_secs(15), host)
                    .await
                    .expect("the host ends")
                    .expect("the host did not panic");
                registry.dispose(&account, Disposal::PageDisposed);
            })
            .await;
    }
}

#[tokio::test]
async fn risk_policy_delivery_requires_the_current_delegated_registration() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = crate::accounts::tests::registry();
            let (account, mut inbox) =
                delegated_account_with_algo_inbox(&registry, "A", "bybit", Tape::default());
            let (mut session, _) =
                joined_without_runtime_opt_in(registry.clone(), "A", account.clone()).await;
            let frame = |name: &str, instance_id: Option<&str>, revision: u64| {
                json!({"t":"risk.policy","d":{
                    "accountName":name,"instanceId":instance_id,
                    "revision":revision,"mode":{"enabled":true,"autoStopLoss":true}
                }})
                .to_string()
            };
            session
                .handle(&frame("another-account", None, 99))
                .await
                .unwrap();
            session
                .handle(&frame("synthetic-main", Some("retired-instance"), 99))
                .await
                .unwrap();
            assert_eq!(account.running.risk_revision(), 0);
            assert_eq!(account.running.automation_risk_policy(), None);

            session
                .handle(&frame("synthetic-main", None, 4))
                .await
                .unwrap();
            assert_eq!(account.running.risk_revision(), 4, "published at ingress");
            assert_eq!(account.running.automation_risk_policy(), Some((4, true)));
            let delivery = std::iter::from_fn(|| inbox.try_recv().ok())
                .find_map(|input| match input {
                    crate::algos::AlgoInput::RiskPolicy(delivery) => Some(delivery),
                    _ => None,
                })
                .expect("the registration delivers to its existing algo host");
            assert_eq!(delivery.mode, json!({"enabled":true,"autoStopLoss":true}));

            assert!(delivery.mode_only, "it carried no records");
            assert!(!delivery.unsendable, "an absent marker is false");
            let whole = json!({"t":"risk.policy","d":{
                "accountName":"synthetic-main","revision":4,
                "mode":{"enabled":true,"autoStopLoss":true},
                "plannedStops":{},"frozen":{},"owned":{},
                "excluded":{"synthetic-main":{"BTCUSDT":{"long":true}}},
                "addedLater":1
            }});
            session.handle(&whole.to_string()).await.unwrap();
            let delivery = std::iter::from_fn(|| inbox.try_recv().ok())
                .find_map(|input| match input {
                    crate::algos::AlgoInput::RiskPolicy(delivery) => Some(delivery),
                    _ => None,
                })
                .expect("an exclusion saved at the same revision is delivered");
            assert!(!delivery.mode_only);
            assert_eq!(delivery.excluded, whole["d"]["excluded"]);

            let mut marked = whole.clone();
            marked["d"]["unsendable"] = json!(true);
            session.handle(&marked.to_string()).await.unwrap();
            let delivery = std::iter::from_fn(|| inbox.try_recv().ok())
                .find_map(|input| match input {
                    crate::algos::AlgoInput::RiskPolicy(delivery) => Some(delivery),
                    _ => None,
                })
                .expect("a marked report at the same revision is delivered");
            assert!(delivery.unsendable && delivery.mode_only);

            session
                .handle(&frame("synthetic-main", None, 3))
                .await
                .unwrap();
            assert_eq!(account.running.risk_revision(), 4);
            assert!(
                !std::iter::from_fn(|| inbox.try_recv().ok())
                    .any(|input| matches!(input, crate::algos::AlgoInput::RiskPolicy(_)))
            );
            registry.dispose(&account, Disposal::PageDisposed);
        })
        .await;
}

/// The resident reads only the reporting account's rows, under the name it runs as.
#[test]
fn a_report_is_filed_under_the_residents_name() {
    let report = |owned: Value| -> envelope::RiskPolicy {
        serde_json::from_value(json!({
            "accountName": "phone label", "revision": 7, "mode": {"enabled": true},
            "plannedStops": {"phone label": {"BTCUSDT": {"long": 59000}}, "other": {}},
            "frozen": {"other": {"BTCUSDT": {}}},
            "excluded": {"phone label": {"BTCUSDT": {"long": true}}, "other": {"X": {}}},
            "owned": owned,
        }))
        .unwrap()
    };
    let delivery = report(json!({
        "ids": {"phone label": {"auto-1": 5}, "other": {"theirs": 6}},
        "holds": {"phone label": {"k": 1}}, "adoptFrom": 9,
    }))
    .delivery("main");
    assert!(!delivery.mode_only);
    assert_eq!(
        delivery.planned_stops["main"]["BTCUSDT"].long,
        Some(59_000.0)
    );
    assert_eq!(delivery.planned_stops.len(), 1);
    assert_eq!(delivery.frozen, json!({}));
    assert_eq!(
        delivery.excluded,
        json!({"main": {"BTCUSDT": {"long": true}}})
    );
    assert_eq!(
        delivery.owned,
        json!({"ids": {"main": {"auto-1": 5}}, "holds": {"main": {"k": 1}}, "adoptFrom": 9})
    );
    assert!(report(Value::Null).delivery("main").mode_only);
}

/// TEAL-656, the switch itself: a client's report on the socket starts the resident, which places
/// the missing stop beside a page that stands down. Nothing is placed for an account whose client
/// reported nothing, sent no records, excluded the side or still maintains it, nor on a report from a
/// registration admitted as COSIGNED.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_clients_report_starts_the_server_run_auto_stop() {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Case {
        Whole,
        Never,
        ModeOnly,
        Excluded,
        PageMaintains,
        Cosigned,
    }
    use Case::{Cosigned, Excluded, ModeOnly, Never, PageMaintains, Whole};
    async fn placed(case: Case) -> usize {
        let registry = crate::accounts::tests::registry();
        let tape = Tape::default();
        let writes = tape.writes.clone();
        let (account, inbox) = delegated_account_with_algo_inbox(&registry, "A", "bybit", tape);
        let gate = testing::resident_auto_stop_gate_on(&registry, &account);
        let link = SignerLink::new(0, Arc::new(|_| false));
        let account = testing::run_algos_with(account, link, inbox, None, gate);
        let (mut session, _sent) =
            joined_without_runtime_opt_in(registry.clone(), "A", account.clone()).await;
        let mode = envelope::AccountSigningMode::Delegated;
        account.note_auto_stop_stand_down(
            session.socket,
            "synthetic-main",
            Some(case != PageMaintains),
            mode,
        );
        if case == Cosigned {
            session
                .joined
                .get_mut("synthetic-main")
                .unwrap()
                .admitted_mode = envelope::AccountSigningMode::Cosigned;
        }
        let mut report = json!({
            "accountName": "synthetic-main", "revision": 1,
            "mode": {
                "enabled": true, "autoStopLoss": true, "bufferBps": 5,
                "maxLoss": {"kind": "amount", "value": 1},
            },
        });
        if case != ModeOnly {
            for record in ["plannedStops", "frozen", "excluded", "owned"] {
                report[record] = json!({});
            }
        }
        if case == Excluded {
            report["excluded"] =
                json!({"synthetic-main": {"BTCUSDT": {"long": true, "short": true}}});
        }
        if case != Never {
            let frame = json!({"t": "risk.policy", "d": report});
            session.handle(&frame.to_string()).await.unwrap();
        }
        // past the 3 s a first stop waits on an orders read this tape never proves (TEAL-1002)
        let _ = tokio::time::timeout(Duration::from_secs(15), async {
            while writes.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        let placed = writes.lock().unwrap().len();
        registry.dispose(&account, Disposal::PageDisposed);
        placed
    }
    tokio::task::LocalSet::new()
        .run_until(async {
            let cases = [Whole, Never, ModeOnly, Excluded, PageMaintains, Cosigned];
            let runs = cases.map(|case| async move { (case, placed(case).await) });
            for (case, placed) in futures_util::future::join_all(runs).await {
                assert_eq!(placed, usize::from(case == Whole), "{case:?}");
            }
        })
        .await;
}
