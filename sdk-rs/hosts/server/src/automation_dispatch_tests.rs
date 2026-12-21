//! `/proof/automation/dispatch` end to end on the synthetic DELEGATED Bybit resident (TEAL-656).
use super::*;
use base64::Engine as _;

const SEED: [u8; 32] = [7; 32];

fn key() -> [u8; 32] {
    safe_cex_crypto::ed25519::public_key(&SEED).unwrap()
}

/// A UUIDv7 minted now, as the DO mints one just before each dispatch.
fn fresh_intent() -> String {
    let ms = format!("{:012x}", crate::accounts::now_ms());
    format!("{}-{}-7000-8000-00000000000a", &ms[..8], &ms[8..])
}

fn body(owner: &str, digest: &str, action: Value) -> Vec<u8> {
    let intent = fresh_intent();
    let envelope = serde_json::to_vec(&json!({
        "v": 1, "owner": owner, "accountDigest": digest, "triggerId": "trg_1",
        "automationId": "auto_1", "source": "webhook", "intentId": intent,
        "fingerprint": crate::automation::fingerprint(&intent, &action).unwrap(),
        "limits": {}, "riskRevision": 1,
        "expiresAtMs": crate::accounts::now_ms() + 5_000, "action": action,
    }))
    .unwrap();
    let message = [crate::automation::ENVELOPE_DOMAIN, &envelope].concat();
    let signature = safe_cex_crypto::ed25519::sign(&message, &SEED).unwrap();
    let standard = base64::engine::general_purpose::STANDARD;
    serde_json::to_vec(
        &json!({"envelope": standard.encode(envelope), "signature": standard.encode(signature)}),
    )
    .unwrap()
}

fn buy() -> Value {
    json!({"kind":"order","side":"buy","symbol":"BYBIT:BTCUSDT.P","size":{"kind":"usd","usd":100},
        "entry":{"kind":"market"},"reduceOnly":false,"postOnly":false})
}

async fn dispatch(
    registry: &Arc<Registry>,
    owner: &str,
    digest: &str,
    action: Value,
) -> (u16, Value) {
    let body = body(owner, digest, action);
    crate::automation::run(
        registry.clone(),
        Some(key()),
        &body,
        crate::accounts::now_ms(),
    )
    .await
}

#[tokio::test]
async fn a_dispatch_needs_a_key_and_an_existing_resident_with_that_digest() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = crate::accounts::tests::registry();
            let digest = "ab".repeat(32);
            let unkeyed = body("A", &digest, buy());
            let (status, answer) =
                crate::automation::run(registry.clone(), None, &unkeyed, crate::accounts::now_ms())
                    .await;
            assert_eq!((status, &answer["reason"]), (503, &json!("unavailable")));

            let (status, receipt) = dispatch(&registry, "A", &digest, buy()).await;
            assert_eq!(status, 200);
            assert_eq!(receipt["outcome"], "refused");
            assert_eq!(receipt["error"]["reason"], "noSession");
            assert_eq!(receipt["error"]["outcome"], "notSent");
            assert_eq!(receipt["symbolInput"], "BYBIT:BTCUSDT.P");

            let account = delegated_account(&registry, "A", "bybit", Tape::default());
            let (_, receipt) = dispatch(&registry, "A", &digest, buy()).await;
            assert_eq!(receipt["error"]["reason"], "accountNotFound");
            // Another owner's resident is never found by digest.
            let own = account.notify_scope().account_digest;
            let (_, receipt) = dispatch(&registry, "B", &own, buy()).await;
            assert_eq!(receipt["error"]["reason"], "noSession");
            registry.dispose(&account, Disposal::PageDisposed);
        })
        .await;
}

#[cfg(feature = "delegated-order-frames")]
#[tokio::test]
async fn a_resident_closes_on_its_own_port_and_refuses_an_opening_until_risk_is_reported() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = crate::accounts::tests::registry();
            let tape = Tape::default();
            let account = delegated_account_with_algos(&registry, "A", "bybit", tape.clone(), true);
            let (_session, _sent) = joined(registry.clone(), "A", account.clone()).await;
            let digest = account.notify_scope().account_digest;

            let (_, opening) = dispatch(&registry, "A", &digest, buy()).await;
            assert_eq!(opening["outcome"], "refused");
            assert_eq!(opening["error"]["reason"], "riskPolicyStale");
            assert_eq!(opening["error"]["revision"], 1);
            assert_eq!(
                opening["market"],
                json!({"symbol":"BTCUSDT","step":"tradingView"})
            );

            let (_, missing) = dispatch(
                &registry,
                "A",
                &digest,
                json!({"kind":"close","target":{"kind":"symbol","symbol":"NOPEUSDT"}}),
            )
            .await;
            assert_eq!(missing["error"]["reason"], "noMarket");
            assert_eq!(missing["symbolInput"], "NOPEUSDT");
            assert!(tape.writes.lock().unwrap().is_empty());

            let (status, closed) = dispatch(
                &registry,
                "A",
                &digest,
                json!({"kind":"close","target":{"kind":"symbol","symbol":"BTCUSDT.P"}}),
            )
            .await;
            assert_eq!(status, 200);
            assert_eq!(closed["outcome"], "applied", "{closed}");
            assert_eq!(closed["triggerId"], "trg_1");
            assert_eq!(closed["market"]["symbol"], "BTCUSDT");
            assert_eq!(closed["orders"][0]["outcome"], "placed");
            assert_eq!(*tape.writes.lock().unwrap(), ["create"]);
            assert_eq!(*tape.reduce_only.lock().unwrap(), [true]);
            registry.dispose(&account, Disposal::PageDisposed);
        })
        .await;
}

/// A box fold route that answers every label with the price asked, keeping each request.
fn fold_route(
    status: u16,
) -> (
    crate::farthest_brackets::Folder,
    Arc<std::sync::Mutex<Vec<Value>>>,
) {
    let seen: Arc<std::sync::Mutex<Vec<Value>>> = Arc::default();
    let log = seen.clone();
    let transport: crate::farthest_brackets::Transport = Arc::new(move |body, _| {
        let request: Value = serde_json::from_slice(&body).unwrap();
        let records: Vec<Value> = request["labels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|label| {
                json!({"account": label, "symbol": request["symbol"], "side": request["side"],
                    "price": request["price"], "version": "1", "generation": "0"})
            })
            .collect();
        log.lock().unwrap().push(request);
        let answer = serde_json::to_vec(&json!({ "records": records })).unwrap();
        Box::pin(async move { Ok((status, answer)) })
    });
    (crate::farthest_brackets::Folder::new(transport), seen)
}

#[tokio::test]
async fn a_governed_opening_asks_under_the_residents_labels_and_refuses_unacknowledged() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = crate::accounts::tests::registry();
            let account = delegated_account(&registry, "A", "bybit", Tape::default());
            let digest = account.notify_scope().account_digest;
            let body = body("A", &digest, buy());
            let key = key();
            let (dispatch, _) =
                crate::automation::verify(&body, &key, crate::accounts::now_ms()).unwrap();
            let who = crate::audit::Who {
                user: "A".into(),
                account: account.name.clone(),
                venue: "bybit".into(),
            };
            let work = crate::automation::Work::Orders(vec![json!({"symbol": "BTCUSDT",
                "side": "buy", "amount": 0.001, "stopLoss": 90_000.0})]);
            let admit = |folder| {
                crate::automation::admit_governed(
                    &registry, &account, folder, &body, &dispatch, &work, &who,
                )
            };

            let (folder, seen) = fold_route(200);
            let folded = admit(Some(&folder))
                .await
                .unwrap()
                .expect("an opening asks");
            assert_eq!(folded.farthest, Some(90_000.0));
            let labels: Vec<Value> = account
                .known_labels()
                .into_iter()
                .map(Value::from)
                .collect();
            assert!(labels.contains(&Value::from(account.name.clone())));
            assert_eq!(seen.lock().unwrap()[0]["labels"], Value::Array(labels));

            let (refusing, _) = fold_route(503);
            assert_eq!(
                admit(Some(&refusing)).await,
                Err(crate::automation::Reason::BracketUnacknowledged)
            );
            assert_eq!(
                admit(None).await,
                Err(crate::automation::Reason::BracketUnacknowledged)
            );
            registry.dispose(&account, Disposal::PageDisposed);
        })
        .await;
}
