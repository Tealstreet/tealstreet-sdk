// The protected signer store is Linux-only, so tests that need it are Linux-only too.
#![cfg_attr(not(target_os = "linux"), allow(dead_code, unused_imports))]
use super::*;
use axum::{
    http::{HeaderMap, Uri},
    response::IntoResponse,
};
use safe_cex_native::{HttpRoute, RoutingPlan, WsRoute, WsRoutes};
use std::sync::atomic::AtomicUsize;
use std::time::Duration;

#[path = "delegated_negatives.rs"]
mod delegated_negatives;
#[path = "delegated_probe_more.rs"]
mod more;
#[path = "proof_serialization.rs"]
mod proof_serialization;
#[path = "delegated_restart.rs"]
mod restart;

#[path = "delegated_identity.rs"]
mod identity;
#[path = "delegated_retention.rs"]
mod retention;

struct Fixture {
    registry: Arc<Registry>,
    code: Arc<AtomicUsize>,
    private_reads: Arc<AtomicUsize>,
    orders: Arc<Mutex<Vec<Value>>>,
    resting_order_reads: Arc<AtomicUsize>,
    private_writes: Arc<AtomicUsize>,
    gate: Arc<tokio::sync::Semaphore>,
    server: tokio::task::JoinHandle<()>,
    rejected: Arc<AtomicUsize>,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}
async fn fixture() -> Fixture {
    fixture_with_auth(false).await
}
async fn fixture_with_auth(authenticate: bool) -> Fixture {
    fixture_with_resting_orders(authenticate, false).await
}
async fn fixture_with_resting_orders(authenticate: bool, keep_orders: bool) -> Fixture {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let code = Arc::new(AtomicUsize::new(0));
    let private_reads = Arc::new(AtomicUsize::new(0));
    let orders = Arc::new(Mutex::new(Vec::new()));
    let resting_order_reads = Arc::new(AtomicUsize::new(0));
    let resting_reads = resting_order_reads.clone();
    let socket_orders = orders.clone();
    let private_writes = Arc::new(AtomicUsize::new(0));
    let rejected = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(tokio::sync::Semaphore::new(1000));
    let (codes, reads, wait) = (code.clone(), private_reads.clone(), gate.clone());
    let writes = private_writes.clone();
    let proof_rejections = rejected.clone();
    let order_requests = orders.clone();
    let resting_order = || {
        json!({
            "orderId":"loopback-order","category":"linear","symbol":"BTCUSDT",
            "orderType":"Limit","side":"Buy","positionIdx":0,"qty":"0.001","price":"59999",
            "orderStatus":"New","cumExecQty":"0","leavesQty":"0.001"
        })
    };
    let app = axum::Router::new().route("/ws", axum::routing::get(move |ws: axum::extract::WebSocketUpgrade| {
        let orders = socket_orders.clone();
        let reads = resting_reads.clone();
        async move {
        ws.on_upgrade(move |mut socket| async move {
            while let Some(Ok(frame)) = socket.recv().await {
                if let axum::extract::ws::Message::Text(text) = frame {
                    let request: Value = serde_json::from_str(&text).unwrap();
                    let response = json!({"op":request["op"],"success":true,"ret_msg":"","conn_id":"synthetic-connection"});
                    if socket.send(axum::extract::ws::Message::Text(response.to_string().into())).await.is_err() { break; }
                    if keep_orders && request["args"].as_array().is_some_and(|args| args.iter().any(|arg| arg == "order")) && !orders.lock().unwrap().is_empty() {
                        reads.fetch_add(1, Ordering::SeqCst);
                        let frame = json!({"topic":"order","data":[resting_order()]});
                        if socket.send(axum::extract::ws::Message::Text(frame.to_string().into())).await.is_err() { break; }
                    }
                }
            }
        })
        }
    })).fallback(move |method: axum::http::Method, uri: Uri, headers: HeaderMap, body: axum::body::Bytes| {
        let (codes, reads, wait) = (codes.clone(), reads.clone(), wait.clone());
        let writes = writes.clone();
        let rejected = proof_rejections.clone();
        let orders = order_requests.clone();
        async move {
            if keep_orders && uri.path().contains("/v5/order/cancel") {
                writes.fetch_add(1, Ordering::SeqCst);
                orders.lock().unwrap().clear();
                return axum::Json(json!({"retCode":0,"result":{"orderId":"loopback-order"}})).into_response();
            }
            if uri.path().contains("/v5/order/create") {
                writes.fetch_add(1, Ordering::SeqCst);
                assert!(headers.contains_key("x-bapi-api-key"));
                assert!(headers.contains_key("x-bapi-sign"));
                let body: Value = serde_json::from_slice(&body).unwrap();
                let rows = body.get("request").and_then(Value::as_array).cloned().unwrap_or_else(|| vec![body]);
                orders.lock().unwrap().extend(rows.clone());
                let result = if uri.path().ends_with("-batch") {
                    let rows: Vec<_> = rows.iter().map(|row| json!({"orderId":"loopback-order","orderLinkId":row["orderLinkId"],"symbol":row["symbol"]})).collect();
                    json!({"retCode":0,"retMsg":"OK","result":{"list":rows},"retExtInfo":{"list":[{"code":0,"msg":"OK"}]}})
                } else {
                    json!({"retCode":0,"retMsg":"OK","result":{"orderId":"loopback-order","orderLinkId":rows[0]["orderLinkId"]}})
                };
                return axum::Json(result).into_response();
            }
            if headers.contains_key("x-bapi-api-key") {
                assert!(headers.contains_key("x-bapi-sign"));
                if method != axum::http::Method::GET {
                    writes.fetch_add(1, Ordering::SeqCst);
                }
                reads.fetch_add(1, Ordering::SeqCst);
                wait.acquire().await.unwrap().forget();
                if authenticate && !delegated_negatives::signed_read_is_valid(&uri, &headers) {
                    rejected.fetch_add(1, Ordering::SeqCst);
                    return axum::Json(json!({"retCode":10003,"retMsg":"synthetic refusal","result":{}})).into_response();
                }
                let code = codes.load(Ordering::SeqCst);
                if code != 0 {
                    let message = if code == 33004 { "Your api key has expired." } else { "synthetic refusal" };
                    return axum::Json(json!({"retCode":code,"retMsg":message,"result":{}})).into_response();
                }
            }
            let result = if uri.path().contains("wallet-balance") {
                json!({"list":[{"accountType":"UNIFIED","totalEquity":"1000","totalWalletBalance":"1000","totalMarginBalance":"1000","totalAvailableBalance":"1000","totalPerpUPL":"0","coin":[]}]})
            } else if uri.path().contains("instruments-info") && !uri.query().is_some_and(|q| q.contains("PreLaunch")) {
                json!({"category":"linear","list":[{"symbol":"BTCUSDT","contractType":"LinearPerpetual","status":"Trading","baseCoin":"BTC","quoteCoin":"USDT","settleCoin":"USDT","leverageFilter":{"minLeverage":"1","maxLeverage":"100","leverageStep":"1"},"priceFilter":{"minPrice":"0.1","maxPrice":"1000000","tickSize":"0.1"},"lotSizeFilter":{"minOrderQty":"0.001","maxOrderQty":"1000","qtyStep":"0.001"}}],"nextPageCursor":""})
            } else if uri.path().contains("tickers") {
                json!({"category":"linear","list":[{"symbol":"BTCUSDT","lastPrice":"60000","markPrice":"60000","indexPrice":"60000","bid1Price":"59999","ask1Price":"60001","fundingRate":"0.0001","nextFundingTime":"1760342400000"}]})
            } else if uri.path().contains("account/info") {
                json!({"unifiedMarginStatus":4,"marginMode":"REGULAR_MARGIN"})
            } else if keep_orders && uri.path().ends_with("/order/realtime") {
                let query = uri.query().unwrap_or_default();
                let owns_order = query.split('&').any(|part| part == "category=linear")
                    && !query.split('&').any(|part| part.starts_with("settleCoin=") && part != "settleCoin=USDT");
                let rows = if owns_order && !orders.lock().unwrap().is_empty() { vec![resting_order()] } else { Vec::new() };
                json!({"category":"linear","list":rows,"nextPageCursor":""})
            } else if uri.path().contains("position/list") {
                json!({"category":"linear","list":[{"symbol":"BTCUSDT","positionIdx":0,
                    "side":"Buy","size":"0.001","leverage":"10","avgPrice":"50000",
                    "markPrice":"50000","positionValue":"50","positionIM":"5",
                    "unrealisedPnl":"0","cumRealisedPnl":"0","liqPrice":"0"}],"nextPageCursor":""})
            } else { json!({"category":"linear","list":[],"nextPageCursor":""}) };
            axum::Json(json!({"retCode":0,"retMsg":"OK","result":result})).into_response()
        }
    });
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let http = HttpRoute {
        prefix: base.clone(),
        ..Default::default()
    };
    let ws = WsRoute {
        host: Some(base.replacen("http:", "ws:", 1) + "/ws"),
        ..Default::default()
    };
    let plan = RoutingPlan {
        http: http.clone(),
        public_http: Some(http.clone()),
        read_http: Some(http.clone()),
        read_public_http: Some(http.clone()),
        public_read_http: Some(http),
        ws: WsRoutes {
            public: ws.clone(),
            private: ws.clone(),
            business: ws,
        },
        ..Default::default()
    };
    Fixture {
        registry: crate::accounts::testing::probe_registry(plan),
        code,
        private_reads,
        orders,
        resting_order_reads,
        private_writes,
        gate,
        server,
        rejected,
    }
}

async fn assert_rpc_expiry_completion(
    f: &Fixture,
    session: &mut Session,
    sent: &mut crate::out::Receiver,
    instance_id: Option<&str>,
) {
    session
        .handle(r#"{"t":"msg","d":{"op":"callMethod","accountName":"acct","data":{"requestId":"fresh-rpc","method":"fetchPositions","args":[]}}}"#)
        .await
        .unwrap();
    let fresh = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let text = sent.recv().await.expect("fresh RPC output");
            let frame: Value = serde_json::from_str(&text).unwrap();
            if frame["d"]["op"] == "callMethod:done"
                && frame["d"]["data"]["requestId"] == "fresh-rpc"
            {
                return frame;
            }
        }
    })
    .await
    .expect("fresh RPC settles");
    assert_eq!(fresh["d"]["data"]["success"], true);
    let account = session.joined["acct"].account.clone();
    let client = session.joined["acct"].client.id;
    let next_command = session.joined["acct"].next_command;
    let writes = f.private_writes.load(Ordering::SeqCst);
    session.identity.token.as_mut().unwrap().1 = now_ms();
    for (request_id, method, args) in [
        ("n1", "nuke", json!([])),
        (
            "p1",
            "placeOrder",
            json!([{"symbol":"BTCUSDT", "side":"buy", "type":"market", "amount":0.001}]),
        ),
        ("r1", "fetchPositions", json!([])),
    ] {
        while sent.try_recv().is_ok() {}
        let request = json!({"t":"msg", "d":{"op":"callMethod", "accountName":"acct",
            "data":{"requestId":request_id, "method":method, "args":args}}});
        assert_eq!(session.handle(&request.to_string()).await, Ok(()));
        assert_eq!(f.private_writes.load(Ordering::SeqCst), writes);
        assert_eq!(session.joined["acct"].next_command, next_command);
        assert_eq!(session.joined["acct"].client.id, client);
        assert!(Arc::ptr_eq(
            &account,
            &f.registry.held("alice", "acct", session.socket).unwrap()
        ));
        let replies: Vec<Value> = std::iter::from_fn(|| sent.try_recv().ok())
            .map(|text| serde_json::from_str::<Value>(&text).unwrap())
            .filter(|frame| matches!(frame["d"]["op"].as_str(), Some("error" | "callMethod:done")))
            .collect();
        let mut expected = json!({"t":"msg", "d":{"op":"callMethod:done", "accountName":"acct",
            "data":{"requestId":request_id, "success":false,
            "result":{"name":"AuthExpired", "message":crate::auth::TOKEN_EXPIRED, "outcome":"notSent"}}}});
        if let Some(id) = instance_id {
            expected["d"]["instanceId"] = json!(id);
        }
        assert_eq!(
            replies,
            vec![expected],
            "expired RPC must settle its caller"
        );
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn delegated_rpc_expiry_completion_preserves_request_and_registration() {
    for instance_id in [None, Some("rpc-registration")] {
        let f = fixture_with_auth(true).await;
        let (mut session, mut sent) = user_session(f.registry.clone(), "alice");
        let mut results = session.take_verified();
        let init = payload(&mut session, instance_id);
        session.init(init).await.unwrap();
        finish(&mut session, &mut results).await;
        assert!(session.joined["acct"].account.delegated().is_some());
        assert_rpc_expiry_completion(&f, &mut session, &mut sent, instance_id).await;
        session.close();
    }
}
fn payload(session: &mut Session, id: Option<&str>) -> InitPayload {
    let offer = session
        .handovers
        .issue("acct", "bybit", crate::accounts::now_ms())
        .unwrap();
    let sealed = crate::delegated::tests::seal(
        &offer,
        "bybit",
        "synthetic-key",
        br#"{"key":"synthetic-key","secret":"synthetic-secret"}"#,
    );
    InitPayload {
        account_name: "acct".into(),
        exchange_name: "bybit".into(),
        key: "synthetic-key".into(),
        instance_id: id.map(str::to_owned),
        signing_mode: Some("delegated".into()),
        sealed: Some(sealed),
        ..Default::default()
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn apply_settings_allows_verified_delegated_settings_reinitialization() {
    let f = fixture().await;
    let (mut session, mut sent) = user_session(f.registry.clone(), "alice");
    let mut results = session.take_verified();
    let first = payload(&mut session, Some("admitted"));
    session.init(first).await.unwrap();
    finish(&mut session, &mut results).await;
    let original = session.joined["acct"].account.clone();
    let mut changed = payload(&mut session, Some("candidate"));
    changed.enable_spot_markets = Some(true);
    session.init(changed.clone()).await.unwrap();
    finish(&mut session, &mut results).await;
    assert!(Arc::ptr_eq(&session.joined["acct"].account, &original));
    assert!(original.handle.disposal_cause().is_none());
    while sent.try_recv().is_ok() {}
    session
        .handle(r#"{"t":"apply-settings","d":{"accountName":"acct","instanceId":"admitted"}}"#)
        .await
        .unwrap();
    assert!(!session.joined.contains_key("acct"));
    assert_eq!(f.registry.account_count(), 0);
    assert_eq!(
        original.handle.disposal_cause(),
        Some(safe_cex_native::DisposalCause::Replaced)
    );
    let mut replacement = payload(&mut session, Some("replacement"));
    replacement.enable_spot_markets = Some(true);
    let fingerprint = crate::delegated::fingerprint(&replacement);
    session.init(replacement).await.unwrap();
    finish(&mut session, &mut results).await;
    let rebuilt = &session.joined["acct"].account;
    assert!(!Arc::ptr_eq(rebuilt, &original));
    assert!(rebuilt.delegated().is_some());
    assert_eq!(rebuilt.fingerprint, fingerprint);
    f.registry.dispose(rebuilt, Disposal::PageDisposed);
    session.close();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn apply_settings_retires_a_join_proof_deferred_before_the_reset() {
    let f = fixture().await;
    let (mut owner, _) = user_session(f.registry.clone(), "alice");
    let mut admitted = owner.take_verified();
    let first = payload(&mut owner, Some("admitted"));
    owner.init(first).await.unwrap();
    finish(&mut owner, &mut admitted).await;
    let original = owner.joined["acct"].account.clone();
    f.gate.forget_permits(f.gate.available_permits());
    let before = f.private_reads.load(Ordering::SeqCst);
    let (mut pending, mut sent) = user_session(f.registry.clone(), "alice");
    let mut completed = pending.take_verified();
    let candidate = payload(&mut pending, Some("pending"));
    pending.init(candidate).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while f.private_reads.load(Ordering::SeqCst) == before {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("candidate is waiting in a private read");
    owner
        .handle(r#"{"t":"apply-settings","d":{"accountName":"acct","instanceId":"admitted"}}"#)
        .await
        .unwrap();
    assert!(!f.registry.holds(&original, owner.socket));
    f.gate.add_permits(1000);
    finish(&mut pending, &mut completed).await;
    assert!(
        !pending.joined.contains_key("acct"),
        "a pre-reset proof cannot restore the stopped settings"
    );
    let replies: Vec<Value> = std::iter::from_fn(|| sent.try_recv().ok())
        .map(|text| serde_json::from_str(&text).unwrap())
        .collect();
    assert!(
        replies
            .iter()
            .any(|f| f["d"]["data"][1]["initRefused"] == true),
        "{replies:?}"
    );
    assert!(
        !replies
            .iter()
            .any(|f| f["d"]["op"] == "delegated:status"
                && f["d"]["data"]["status"] == "key-available"),
        "a proof from before the settings reset cannot announce key availability: {replies:?}"
    );
    assert_eq!(f.registry.account_count(), 0);
    pending.close();
    owner.close();
}
async fn finish(
    session: &mut Session,
    results: &mut tokio::sync::mpsc::UnboundedReceiver<JoinCompletion>,
) {
    let completion = tokio::time::timeout(Duration::from_secs(5), results.recv())
        .await
        .expect("probe settles")
        .unwrap();
    session.verification_completed(completion).await.unwrap();
}
async fn wait_reads(f: &Fixture) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while f.private_reads.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("actual Bybit private startup read");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn verified_pair_starts_then_reuses_the_resident_account() {
    let f = fixture().await;
    assert!(f.gate.available_permits() > 0);
    let (mut session, _sent) = user_session(f.registry.clone(), "alice");
    let mut results = session.take_verified();
    let init = payload(&mut session, Some("first"));
    session.init(init).await.unwrap();
    session
        .msg(AccountMsg {
            op: "subscribeOHLCV".into(),
            data: json!({"symbol":"BTCUSDT","interval":"1m"}),
            account_name: Some("acct".into()),
        })
        .await;
    assert_eq!(session.early["acct"].len(), 1);
    finish(&mut session, &mut results).await;
    assert!(session.early.is_empty());
    assert_eq!(session.joined["acct"].subscriptions.len(), 1);
    let original = f
        .registry
        .held("alice", "acct", session.socket)
        .expect("verified pair becomes resident");
    wait_reads(&f).await;
    assert!(original.delegated().is_some() && original.link.is_none());
    assert!(f.private_reads.load(Ordering::SeqCst) > 0);
    session
        .msg(AccountMsg {
            op: "subscribeOHLCV".into(),
            data: json!({"symbol":"BTCUSDT","interval":"1m"}),
            account_name: Some("acct".into()),
        })
        .await;
    let subscriptions = session.joined["acct"].subscriptions.clone();
    assert!(!subscriptions.is_empty());
    let reads = f.private_reads.load(Ordering::SeqCst);
    let init = payload(&mut session, Some("second"));
    session.init(init).await.unwrap();
    for (op, interval) in [
        ("unsubscribeOHLCV", "1m"),
        ("unsubscribeOHLCV", "1m"),
        ("subscribeOHLCV", "5m"),
    ] {
        session
            .msg(AccountMsg {
                op: op.into(),
                data: json!({"symbol":"BTCUSDT","interval":interval}),
                account_name: Some("acct".into()),
            })
            .await;
    }
    assert_eq!(session.early["acct"].len(), 3);
    assert_eq!(session.joined["acct"].subscriptions, subscriptions);
    finish(&mut session, &mut results).await;
    assert!(
        session.early.is_empty(),
        "successful same-resident re-init replays pending topics"
    );
    assert!(Arc::ptr_eq(
        &original,
        &f.registry.held("alice", "acct", session.socket).unwrap()
    ));
    assert!(
        f.private_reads.load(Ordering::SeqCst) > reads,
        "a running account still requires a fresh probe"
    );
    assert!(original.handle.disposal_cause().is_none());
    assert_eq!(
        session.joined["acct"].subscriptions,
        HashMap::from([(
            json!({"op":"subscribeCandles","symbol":"BTCUSDT","interval":"5m"}).to_string(),
            1
        )])
    );
    session.close();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn token_expiry_after_successful_probe_keeps_the_resident_registration() {
    let f = fixture().await;
    let (mut session, mut sent) = user_session(f.registry.clone(), "alice");
    let mut results = session.take_verified();
    let init = payload(&mut session, Some("first"));
    session.init(init).await.unwrap();
    finish(&mut session, &mut results).await;
    let client = session.joined["acct"].client.id;
    let original = session.joined["acct"].account.clone();
    let init = payload(&mut session, Some("second"));
    session.init(init).await.unwrap();
    let completed = tokio::time::timeout(Duration::from_secs(5), results.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(completed.candidate.is_ok());
    assert!(completed.probe.as_ref().unwrap().permit.is_ok());
    while sent.try_recv().is_ok() {}
    session.identity.token.as_mut().unwrap().1 = now_ms();
    session.verification_completed(completed).await.unwrap();
    assert_eq!(session.joined["acct"].client.id, client);
    assert!(Arc::ptr_eq(&session.joined["acct"].account, &original));
    assert!(session.pending_verifications.is_empty());
    assert!(
        sent.try_recv()
            .unwrap()
            .contains("Tealstreet proxy token expired")
    );
    session.close();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn classified_probe_refusals_keep_current_registration_and_metadata() {
    for (code, transient, reason_class) in [
        (
            10003,
            false,
            envelope::InitRefusalReasonClass::KeyRejectedIpOrPermissions,
        ),
        (
            10005,
            false,
            envelope::InitRefusalReasonClass::KeyRejectedIpOrPermissions,
        ),
        (33004, false, envelope::InitRefusalReasonClass::KeyInvalid),
        (
            10006,
            true,
            envelope::InitRefusalReasonClass::VenueUnavailable,
        ),
    ] {
        for id in [Some("probe-registration"), None] {
            let f = fixture().await;
            f.code.store(code, Ordering::SeqCst);
            let (mut session, mut sent) = user_session(f.registry.clone(), "alice");
            let mut results = session.take_verified();
            let init = payload(&mut session, id);
            session.init(init).await.unwrap();
            let completion = tokio::time::timeout(Duration::from_secs(5), results.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(
                completion.candidate.is_err(),
                "refused material is dropped before queueing the reply"
            );
            session.verification_completed(completion).await.unwrap();
            let expected = envelope::init_unverified(
                "acct",
                transient,
                reason_class,
                private_read_metadata(code as i64),
            );
            let expected = id.map_or_else(
                || expected.clone(),
                |id| envelope::with_instance_id(expected.clone(), id),
            );
            assert_eq!(sent.try_recv().unwrap(), expected);
            assert!(f.private_reads.load(Ordering::SeqCst) > 0);
            assert!(f.registry.held("alice", "acct", session.socket).is_none());
            session.close();
        }
    }
}

#[tokio::test]
async fn handover_binding_negatives_never_start_a_private_probe() {
    for case in ["key", "replay", "stale", "boot"] {
        let f = fixture().await;
        let (mut session, mut sent) = user_session(f.registry.clone(), "alice");
        let mut results = session.take_verified();
        let mut init = payload(&mut session, Some("negative"));
        match case {
            "key" => init.key = "other-synthetic-key".into(),
            "stale" => init.sealed.as_mut().unwrap().attempt_id = "stale".into(),
            "replay" => {
                session
                    .handovers
                    .issue("acct", "bybit", crate::accounts::now_ms())
                    .unwrap();
            }
            "boot" => {
                let mut offer = session
                    .handovers
                    .issue("acct", "bybit", crate::accounts::now_ms())
                    .unwrap();
                offer.boot_id = "synthetic-other-boot";
                init.sealed = Some(crate::delegated::tests::seal(
                    &offer,
                    "bybit",
                    "synthetic-key",
                    br#"{"key":"synthetic-key","secret":"synthetic-secret"}"#,
                ));
            }
            _ => unreachable!(),
        }
        session.init(init).await.unwrap();
        if session.pending_verifications.contains_key("acct") {
            finish(&mut session, &mut results).await;
        }
        assert_eq!(
            sent.try_recv().unwrap(),
            envelope::with_instance_id(
                envelope::init_unverified(
                    "acct",
                    false,
                    envelope::InitRefusalReasonClass::Unknown,
                    if matches!(case, "key" | "boot") {
                        envelope::InitRefusalMetadata {
                            stage: Some(RefusalStage::HandoverOpen),
                            ..Default::default()
                        }
                    } else {
                        envelope::InitRefusalMetadata {
                            stage: Some(RefusalStage::HandoverAttempt),
                            ..Default::default()
                        }
                    }
                ),
                "negative"
            )
        );
        assert!(f.registry.held("alice", "acct", session.socket).is_none());
        assert_eq!(f.private_reads.load(Ordering::SeqCst), 0);
        session.close();
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn init_unverified_propagates_classified_private_read_metadata() {
    for (code, transient, kind) in [
        (10003, false, "authInvalid"),
        (10006, true, "rateLimited"),
        (33004, false, "authExpired"),
    ] {
        let f = fixture().await;
        f.code.store(code as usize, Ordering::SeqCst);
        let (mut session, mut sent) = user_session(f.registry.clone(), "alice");
        let mut results = session.take_verified();
        let init = payload(&mut session, Some("metadata-registration"));
        session.init(init).await.unwrap();
        finish(&mut session, &mut results).await;
        let frame: Value = serde_json::from_str(&sent.try_recv().unwrap()).unwrap();
        assert_eq!(frame["d"]["accountName"], "acct");
        assert_eq!(frame["d"]["instanceId"], "metadata-registration");
        let metadata = &frame["d"]["data"][1];
        assert_eq!(metadata["initRefused"], true);
        assert_eq!(metadata["transient"], transient);
        assert_eq!(metadata["error_kind"], kind);
        assert_eq!(metadata["venue_code"], code);
        assert_eq!(metadata["stage"], "private_read");
        if code == 33004 {
            assert_eq!(metadata["reason_class"], "key_invalid");
            assert_eq!(metadata["venue_message"], "Your api key has expired.");
        }
        assert!(f.private_reads.load(Ordering::SeqCst) > 0);
        assert_eq!(f.private_writes.load(Ordering::SeqCst), 0);
        assert!(session.joined.is_empty());
        session.close();
    }
}

fn private_read_metadata(code: i64) -> envelope::InitRefusalMetadata {
    envelope::InitRefusalMetadata {
        error_kind: Some(match code {
            10003 | 10004 => safe_cex_engine::ErrorKind::AuthInvalid,
            10005 | 10010 => safe_cex_engine::ErrorKind::AuthPermission,
            10006 => safe_cex_engine::ErrorKind::RateLimited,
            33004 => safe_cex_engine::ErrorKind::AuthExpired,
            _ => panic!("unexpected synthetic refusal code"),
        }),
        venue_code: Some(code),
        venue_message: match code {
            33004 => Some("Your api key has expired.".into()),
            10004 => Some("Bybit request signature rejected (retCode 10004)".into()),
            10003 | 10005 | 10010 => Some("synthetic refusal".into()),
            _ => None,
        },
        stage: Some(RefusalStage::PrivateRead),
    }
}

// Every client instance is barred alike: a fresh exchange mints a fresh instanceId.
#[tokio::test]
async fn a_released_account_refuses_any_quiet_delegated_init_but_an_explicit_choice_proves() {
    let f = fixture().await;
    let (mut session, mut sent) = user_session(f.registry.clone(), "alice");
    let stale = payload(&mut session, Some("released-registration"));
    f.registry.bar_for_test("alice", &stale);
    for instance in ["released-registration", "fresh-registration"] {
        let init = payload(&mut session, Some(instance));
        session.init(init).await.unwrap();
        assert!(
            !session.pending_verifications.contains_key("acct"),
            "{instance}: no proof, no handover"
        );
        let refused = std::iter::from_fn(|| sent.try_recv().ok())
            .map(|text| serde_json::from_str::<Value>(&text).unwrap())
            .any(|frame| frame["d"]["data"][1]["reason"] == "mode_released");
        assert!(refused, "{instance}: told why");
    }
    let mut chosen = payload(&mut session, Some("fresh-registration"));
    chosen.claim_delegated = Some(true);
    session.init(chosen).await.unwrap();
    assert!(
        session.pending_verifications.contains_key("acct"),
        "an explicit Delegated choice still proves and joins"
    );
}

// Review B on #3844 (round 4): a bar met after the proof (a release during it) used to reach
// the client as a generic transient refusal. It is the same `mode_released` as on arrival.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_release_during_the_proof_is_answered_mode_released() {
    let f = fixture().await;
    let (mut session, mut sent) = user_session(f.registry.clone(), "alice");
    let mut results = session.take_verified();
    let mut chosen = payload(&mut session, Some("fresh-registration"));
    chosen.claim_delegated = Some(true);
    session.init(chosen.clone()).await.unwrap();
    let completed = tokio::time::timeout(Duration::from_secs(5), results.recv())
        .await
        .expect("probe settles")
        .unwrap();
    f.registry.bar_for_test("alice", &chosen);
    while sent.try_recv().is_ok() {}
    session.verification_completed(completed).await.unwrap();
    let replies: Vec<Value> = std::iter::from_fn(|| sent.try_recv().ok())
        .map(|text| serde_json::from_str::<Value>(&text).unwrap())
        .collect();
    assert!(
        replies
            .iter()
            .any(|frame| frame["d"]["data"][1]["reason"] == "mode_released"
                && frame["d"]["data"][1]["transient"] == false),
        "{replies:?}"
    );
    assert!(!session.joined.contains_key("acct"));
    session.close();
}
