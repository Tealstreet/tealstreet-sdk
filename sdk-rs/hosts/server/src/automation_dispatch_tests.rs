//! `/proof/automation/dispatch` end to end on the synthetic DELEGATED Bybit resident (TEAL-656).
use super::*;
use base64::Engine as _;

const SEED: [u8; 32] = [7; 32];

fn key() -> [u8; 32] {
    safe_cex_crypto::ed25519::public_key(&SEED).unwrap()
}

/// A UUIDv7 minted `age_ms` ago; the DO mints one just before each dispatch.
fn intent_aged(age_ms: u64) -> String {
    let ms = format!("{:012x}", crate::accounts::now_ms() - age_ms);
    static MINTED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = MINTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{}-{}-7000-8000-{n:012x}", &ms[..8], &ms[8..])
}

fn body(owner: &str, digest: &str, action: Value) -> Vec<u8> {
    body_aged(owner, digest, action, 0)
}

fn body_aged(owner: &str, digest: &str, action: Value, intent_age_ms: u64) -> Vec<u8> {
    body_on("bybit", owner, digest, action, intent_age_ms)
}

fn body_on(venue: &str, owner: &str, digest: &str, action: Value, intent_age_ms: u64) -> Vec<u8> {
    let intent = intent_aged(intent_age_ms);
    let envelope = serde_json::to_vec(&json!({
        "v": 1, "owner": owner, "accountDigest": digest, "venue": venue, "triggerId": "trg_1",
        "automationId": "auto_1", "source": "webhook", "intentId": intent,
        "fingerprint": crate::automation::fingerprint(&intent, venue, &action).unwrap(),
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
            // Made for another exchange: refused before its symbol is even read.
            let everything = json!({"kind":"close","target":{"kind":"all"}});
            for (venue, action) in [("binance", buy()), ("bybitspot", everything)] {
                let elsewhere = body_on(venue, "A", &own, action, 0);
                let now = crate::accounts::now_ms();
                let (status, receipt) =
                    crate::automation::run(registry.clone(), Some(key()), &elsewhere, now).await;
                assert_eq!(status, 200);
                assert_eq!(receipt["outcome"], "refused");
                assert_eq!(receipt["error"]["reason"], "accountNotFound");
                assert_eq!(receipt["error"]["outcome"], "notSent");
                assert_eq!(receipt["market"], Value::Null);
            }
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

#[cfg(feature = "delegated-order-frames")]
fn close_btc(owner: &str, account: &Account) -> Vec<u8> {
    let action = json!({"kind":"close","target":{"kind":"symbol","symbol":"BTCUSDT.P"}});
    body(owner, &account.notify_scope().account_digest, action)
}

/// A close the resident refuses at once: no such market.
#[cfg(feature = "delegated-order-frames")]
fn close_nothing(owner: &str, account: &Account) -> Vec<u8> {
    let action = json!({"kind":"close","target":{"kind":"symbol","symbol":"NOPEUSDT"}});
    body(owner, &account.notify_scope().account_digest, action)
}

/// `body` through the route's own `run`, as a task beside the test.
#[cfg(feature = "delegated-order-frames")]
fn sent(registry: &Arc<Registry>, body: &[u8]) -> tokio::task::JoinHandle<(u16, Value)> {
    let (registry, body) = (registry.clone(), body.to_vec());
    tokio::task::spawn_local(async move {
        crate::automation::run(registry, Some(key()), &body, crate::accounts::now_ms()).await
    })
}

#[cfg(feature = "delegated-order-frames")]
async fn until_writes(tape: &Tape, count: usize) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while tape.writes.lock().unwrap().len() < count {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("expected venue writes");
}

/// Long enough for a dispatch that is not held back to reach the venue.
#[cfg(feature = "delegated-order-frames")]
async fn grace() {
    tokio::time::sleep(Duration::from_millis(150)).await;
}

#[cfg(feature = "delegated-order-frames")]
#[tokio::test]
async fn a_second_call_waits_for_the_first_ones_order_and_a_repeat_never_sends_again() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = crate::accounts::tests::registry();
            let tape = Tape {
                hold: true,
                ..Tape::default()
            };
            let account = delegated_account_with_algos(&registry, "A", "bybit", tape.clone(), true);
            let (_session, _sent) = joined(registry.clone(), "A", account.clone()).await;
            let other_tape = Tape {
                hold: true,
                ..Tape::default()
            };
            let other =
                delegated_account_with_algos(&registry, "B", "bybit", other_tape.clone(), true);
            let (_other, _other_sent) = joined(registry.clone(), "B", other.clone()).await;

            let first_body = close_btc("A", &account);
            let first = sent(&registry, &first_body);
            until_writes(&tape, 1).await;
            let second = sent(&registry, &close_btc("A", &account));
            let repeat = sent(&registry, &first_body);
            // It needs no venue, so only its turn can hold it back.
            let refused = sent(&registry, &close_nothing("A", &account));
            grace().await;
            assert_eq!(tape.writes.lock().unwrap().len(), 1);
            assert!(!second.is_finished() && !repeat.is_finished() && !refused.is_finished());

            // Another account is not held up by it.
            let elsewhere = sent(&registry, &close_btc("B", &other));
            until_writes(&other_tape, 1).await;

            tape.finish_unknown();
            let first = first.await.unwrap();
            assert_eq!(first.1["outcome"], "unknown", "{}", first.1);
            assert_eq!(repeat.await.unwrap(), first);
            // An unknown outcome holds nothing up.
            until_writes(&tape, 2).await;
            tape.finish_unknown();
            let (_, second) = second.await.unwrap();
            assert_ne!(second["intentId"], first.1["intentId"]);
            assert_eq!(refused.await.unwrap().1["error"]["reason"], "noMarket");
            assert_eq!(sent(&registry, &first_body).await.unwrap(), first);
            assert_eq!(tape.writes.lock().unwrap().len(), 2);

            other_tape.finish_unknown();
            elsewhere.await.unwrap();
            registry.dispose(&account, Disposal::PageDisposed);
            registry.dispose(&other, Disposal::PageDisposed);
        })
        .await;
}

#[cfg(feature = "delegated-order-frames")]
#[tokio::test]
async fn a_hand_placed_order_goes_out_while_an_automation_holds_the_account() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = crate::accounts::tests::registry();
            let tape = Tape {
                hold: true,
                ..Tape::default()
            };
            let account = delegated_account_with_algos(&registry, "A", "bybit", tape.clone(), true);
            let (mut session, _sent) = joined(registry.clone(), "A", account.clone()).await;
            // The runtime flag is the box's; the submit path itself is what is tested here.
            session.order_frames_enabled = true;
            let automation = sent(&registry, &close_btc("A", &account));
            until_writes(&tape, 1).await;

            let intent = intent_aged(0);
            let params = placement();
            let fingerprint =
                crate::order_contract::fingerprint("synthetic-main", &intent, &params, 1).unwrap();
            session
                .handle(
                    &json!({"t":"order.submit","d":{"accountName":"synthetic-main",
                        "instanceId":null,"intentId":intent,"params":params,"seq":1,"ageMs":0,
                        "fingerprint":fingerprint}})
                    .to_string(),
                )
                .await
                .unwrap();
            until_writes(&tape, 2).await;
            assert!(!automation.is_finished());
            tape.finish_unknown();
            automation.await.unwrap();
            session.close();
            registry.dispose(&account, Disposal::PageDisposed);
        })
        .await;
}

#[cfg(feature = "delegated-order-frames")]
#[tokio::test]
async fn a_chase_gives_the_turn_back_once_it_has_started() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = crate::accounts::tests::registry();
            let tape = Tape {
                hold: true,
                ..Tape::default()
            };
            let account = delegated_account_with_algos(&registry, "A", "bybit", tape.clone(), true);
            let (_session, _sent) = joined(registry.clone(), "A", account.clone()).await;
            let chase = json!({"kind":"chase","side":"sell","symbol":"BTCUSDT.P",
                "size":{"kind":"percent","percent":100,"scope":"position","defaultScope":"position"},"reduceOnly":true,"maxAttempts":5});
            let digest = account.notify_scope().account_digest;
            let (_, started) = dispatch(&registry, "A", &digest, chase).await;
            assert_eq!(started["outcome"], "started", "{started}");
            assert_eq!(account.running.jobs().0.len(), 1, "the chase is still running");
            let next = sent(&registry, &close_nothing("A", &account));
            let next = tokio::time::timeout(Duration::from_secs(2), next).await;
            assert_eq!(next.unwrap().unwrap().1["error"]["reason"], "noMarket");
            registry.dispose(&account, Disposal::PageDisposed);
        })
        .await;
}

#[cfg(feature = "delegated-order-frames")]
#[tokio::test]
async fn a_disposed_account_ends_its_call_unknown_and_frees_the_next() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = crate::accounts::tests::registry();
            let tape = Tape {
                hold: true,
                ..Tape::default()
            };
            let account = delegated_account_with_algos(&registry, "A", "bybit", tape.clone(), true);
            let (_session, _sent) = joined(registry.clone(), "A", account.clone()).await;
            let running = sent(&registry, &close_btc("A", &account));
            until_writes(&tape, 1).await;
            let waiting = sent(&registry, &close_btc("A", &account));
            grace().await;
            registry.dispose(&account, Disposal::PageDisposed);
            let ended = tokio::time::timeout(Duration::from_secs(5), running).await;
            assert_eq!(ended.unwrap().unwrap().1["outcome"], "unknown");
            let next = tokio::time::timeout(Duration::from_secs(5), waiting).await;
            let (_, next) = next.unwrap().unwrap();
            assert_eq!(next["error"]["outcome"], "notSent", "{next}");
            assert_eq!(tape.writes.lock().unwrap().len(), 1);
        })
        .await;
}

/// A box fold route that answers every label with the price asked, keeping each request, after
/// `meanwhile` runs (what changed during the round trip).
fn fold_route_meanwhile(
    status: u16,
    meanwhile: impl Fn() + Send + Sync + 'static,
) -> (
    crate::farthest_brackets::Folder,
    Arc<std::sync::Mutex<Vec<Value>>>,
) {
    let seen: Arc<std::sync::Mutex<Vec<Value>>> = Arc::default();
    let log = seen.clone();
    let transport: crate::farthest_brackets::Transport = Arc::new(move |body, _| {
        let request: Value = serde_json::from_slice(&body).unwrap();
        let other = if request["side"] == "long" {
            "short"
        } else {
            "long"
        };
        let records: Vec<Value> = request["labels"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|label| {
                [
                    json!({"account": label, "symbol": request["symbol"], "side": request["side"],
                        "price": request["price"], "version": "1", "generation": "0"}),
                    json!({"account": label, "symbol": request["symbol"], "side": other,
                        "price": null, "version": "0", "generation": "0"}),
                ]
            })
            .collect();
        log.lock().unwrap().push(request);
        meanwhile();
        let answer = serde_json::to_vec(&json!({ "records": records })).unwrap();
        Box::pin(async move { Ok((status, answer)) })
    });
    (crate::farthest_brackets::Folder::new(transport), seen)
}

fn fold_route(
    status: u16,
) -> (
    crate::farthest_brackets::Folder,
    Arc<std::sync::Mutex<Vec<Value>>>,
) {
    fold_route_meanwhile(status, || {})
}

fn stopped_buy_work() -> crate::automation::Work {
    crate::automation::Work::Orders(vec![json!({"symbol": "BTCUSDT", "side": "buy",
        "amount": 0.001, "stopLoss": 90_000.0})])
}

#[tokio::test]
async fn a_governed_opening_asks_under_the_residents_labels_and_refuses_unacknowledged() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = crate::accounts::tests::registry();
            let account = delegated_account(&registry, "A", "bybit", Tape::default());
            let body = body("A", &account.notify_scope().account_digest, buy());
            let now = crate::accounts::now_ms;
            let (dispatch, _) = crate::automation::verify(&body, &key(), now()).unwrap();
            let work = stopped_buy_work();
            let admit = |folder| {
                crate::automation::admit_governed(
                    &registry, &account, folder, &body, &dispatch, &work, &now,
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

#[tokio::test]
async fn what_the_round_trip_outlived_refuses_the_opening_after_an_acknowledgement() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = crate::accounts::tests::registry();
            let account = delegated_account(&registry, "A", "bybit", Tape::default());
            let body = body("A", &account.notify_scope().account_digest, buy());
            let start = crate::accounts::now_ms();
            let (dispatch, _) = crate::automation::verify(&body, &key(), start).unwrap();
            let work = stopped_buy_work();

            // The answer arrives as the envelope expires.
            let asked = std::sync::atomic::AtomicBool::new(false);
            let expires = dispatch.expires_at_ms;
            let clock = move || {
                if asked.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    expires
                } else {
                    start
                }
            };
            let (folder, seen) = fold_route(200);
            let late = crate::automation::admit_governed(
                &registry,
                &account,
                Some(&folder),
                &body,
                &dispatch,
                &work,
                &clock,
            );
            assert_eq!(late.await, Err(crate::automation::Reason::Expired));
            assert_eq!(seen.lock().unwrap().len(), 1, "it was asked and answered");

            // The intent ages out before the envelope does: during the round trip, then before it.
            let old = body_aged("A", &account.notify_scope().account_digest, buy(), 8_000);
            // The clock starts after the intent was minted, so it is at least 8 s old from here.
            let start = crate::accounts::now_ms();
            let (aged, _) = crate::automation::verify(&old, &key(), start).unwrap();
            assert!(aged.expires_at_ms > start + 2_500);
            let asked = std::sync::atomic::AtomicBool::new(false);
            let clock = move || {
                if asked.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    start + 2_500
                } else {
                    start
                }
            };
            let (folder, seen) = fold_route(200);
            let stale = crate::automation::admit_governed(
                &registry,
                &account,
                Some(&folder),
                &old,
                &aged,
                &work,
                &clock,
            );
            assert_eq!(stale.await, Err(crate::automation::Reason::Expired));
            assert_eq!(
                seen.lock().unwrap().len(),
                1,
                "asked while the intent was live"
            );
            let later = move || start + 2_500;
            let (folder, seen) = fold_route(200);
            let unasked = crate::automation::admit_governed(
                &registry,
                &account,
                Some(&folder),
                &old,
                &aged,
                &work,
                &later,
            );
            assert_eq!(unasked.await, Err(crate::automation::Reason::Expired));
            assert!(
                seen.lock().unwrap().is_empty(),
                "a dead intent is never asked about"
            );

            // The box starts draining during the round trip.
            let draining = registry.clone();
            let (folder, _) = fold_route_meanwhile(200, move || draining.start_drain());
            let now = crate::accounts::now_ms;
            let drained = crate::automation::admit_governed(
                &registry,
                &account,
                Some(&folder),
                &body,
                &dispatch,
                &work,
                &now,
            );
            assert_eq!(drained.await, Err(crate::automation::Reason::Draining));
            registry.dispose(&account, Disposal::PageDisposed);

            // An account that is no longer DELEGATED never sends the automated order.
            let registry = crate::accounts::tests::registry();
            let cosigned = testing::trading_account(&registry, "A", &init("bybitspot"));
            assert!(cosigned.delegated().is_none());
            let (folder, _) = fold_route(200);
            let released = crate::automation::admit_governed(
                &registry,
                &cosigned,
                Some(&folder),
                &body,
                &dispatch,
                &work,
                &now,
            );
            assert_eq!(released.await, Err(crate::automation::Reason::NoSession));
            registry.dispose(&cosigned, Disposal::PageDisposed);
        })
        .await;
}
