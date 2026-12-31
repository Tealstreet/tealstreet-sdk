//! Admission through the production Session path, independent of DELEGATED rollout.
use super::*;
use crate::delegated::probe::venue_tests::{
    Seen, apexomni_text, assert_variant_startup, kraken, operation, signing_material,
};
use crate::delegated_e2e_io::MockVenue;
use std::time::Duration;

const READY: &[&str] = crate::delegated::probe::SHARED_SESSION_VENUES;
const KEY: &str = "synthetic-key";
const MATERIAL: &str = "synthetic-material";

#[tokio::test]
async fn cosigned_catalog_does_not_gate_delegated_wallet_proof() {
    tokio::task::LocalSet::new()
        .run_until(async {
            assert!(crate::delegated::enabled("asterdex"));
            assert!(!crate::delegated::probe::cosigned_ready(&InitPayload {
                exchange_name: "asterdex".into(),
                application_id: Some("synthetic-main-wallet".into()),
                ..Default::default()
            }));
            for delegated in [false, true] {
                let registry = crate::accounts::tests::registry();
                let (mut session, mut sent) = user_session(registry.clone(), "fixture");
                let mut completed = session.take_verified();
                let mut init = InitPayload {
                    account_name: "acct".into(),
                    // Only AsterDEX's wallet shape stays excluded; V1 has its own proof.
                    exchange_name: "asterdex".into(),
                    application_id: Some("synthetic-main-wallet".into()),
                    key: KEY.into(),
                    ..Default::default()
                };
                if delegated {
                    init.signing_mode = Some("delegated".into());
                    let offer = session
                        .handovers
                        .issue("acct", "asterdex", crate::accounts::now_ms())
                        .unwrap();
                    init.sealed = Some(crate::delegated::tests::seal(
                        &offer,
                        "asterdex",
                        KEY,
                        br#"{"key":"synthetic-key","secret":"synthetic-material"}"#,
                    ));
                }
                // Admission schedules the proof without polling it. No private IO or
                // account attachment is authorized merely by starting verification.
                session.admission_init(init);
                assert!(session.joined.is_empty());
                assert_eq!(registry.account_count(), 0);
                if delegated {
                    assert!(session.pending_verifications.contains_key("acct"));
                    assert!(sent.try_recv().is_err());
                } else {
                    assert!(session.pending_verifications.is_empty());
                    assert_eq!(
                        sent.try_recv().unwrap(),
                        envelope::init_proof_unavailable("acct")
                    );
                }
                session.close();
                tokio::task::yield_now().await;
                assert!(completed.try_recv().is_err());
                assert_eq!(registry.account_count(), 0);
            }
        })
        .await;
}

#[derive(Clone, Copy)]
enum Answer {
    Correct,
    OtherKey,
    Replay,
    WrongPassphrase,
    MissingSignature,
}

#[derive(Default)]
struct Device {
    prior: HashMap<String, String>,
    replayed: usize,
    other_key: bool,
}
impl Device {
    async fn answer(&mut self, venue: &str, session: &mut Session, frame: Value, mode: Answer) {
        let request = &frame["d"];
        let preimage = request["wsAuth"]["toSign"].as_str().unwrap();
        let socket_auth = preimage.starts_with("GET/realtime")
            || preimage.contains("/users/self/verify")
            || preimage.contains("/user/verify")
            || venue == "binancespot" && preimage.starts_with("apiKey=")
            || venue == "phemex" && !preimage.starts_with('/')
            || venue == "woo" && preimage.starts_with('|')
            || venue == "apexomni"
                && apexomni_text(preimage).trim_start_matches(|c: char| c.is_ascii_digit())
                    == "GET/ws/accounts"
            || venue == "cryptocom" && preimage.starts_with("public/auth");
        let socket_auth = socket_auth || venue == "kraken" && kraken::socket_preimage(preimage);
        let use_other_key = self.other_key || !socket_auth && matches!(mode, Answer::OtherKey);
        let signing_key = if self.other_key {
            "synthetic-other-key"
        } else {
            KEY
        };
        let material = if use_other_key {
            "synthetic-other-material"
        } else {
            MATERIAL
        };
        let mut options = serde_json::from_value(
            json!({"key":signing_key,"secret":signing_material(venue, material),"passphrase":"synthetic-passphrase"}),
        )
        .unwrap();
        let (provider, identities) =
            safe_cex_venues::prepare_local_signer_for(venue, &mut options).unwrap();
        let fresh = if venue == "asterdex" {
            crate::delegated::probe::venue_tests::asterdex::device_signature(
                request,
                signing_key,
                material,
            )
            .await
        } else {
            let input = serde_json::from_value(json!({"kind":"wsAuth","toSign":preimage,"outputFormat":request["wsAuth"]["outputFormat"]})).unwrap();
            let (work, output) =
                safe_cex_venues::hosted_signing::prepare(venue, &identities, input).unwrap();
            let signed = provider.sign(work).await.unwrap();
            safe_cex_venues::hosted_signing::finish(output, &signed)
                .unwrap()
                .signature
                .unwrap()
        };
        let proof_signature = if venue == "kraken" {
            socket_auth
        } else {
            !socket_auth
        };
        let signature = if proof_signature {
            let key = operation(venue, preimage);
            if matches!(mode, Answer::Replay) {
                let prior = self
                    .prior
                    .get(&key)
                    .expect("positive proof signed this operation");
                assert_ne!(prior, &fresh, "new proof must use fresh signing bytes");
                self.replayed += 1;
                prior.clone()
            } else {
                if matches!(mode, Answer::Correct) {
                    self.prior.insert(key, fresh.clone());
                }
                fresh
            }
        } else {
            fresh
        };
        let response = if matches!(mode, Answer::MissingSignature) {
            json!({"id":request["id"]})
        } else {
            json!({"id":request["id"],"wsAuthSignature":signature})
        };
        let link = session
            .pending_verifications
            .get("acct")
            .and_then(|p| p.cosigned_link.clone())
            .or_else(|| {
                session
                    .joined
                    .get("acct")
                    .and_then(|j| j.account.link.clone())
            })
            .unwrap();
        assert!(
            !link.resolve(session.socket + 1000, response.clone()),
            "foreign socket cannot answer"
        );
        session
            .handle(&json!({"t":"sign-res","d":response}).to_string())
            .await
            .unwrap();
        assert!(
            !link.resolve(session.socket, response.clone()),
            "response consumed once"
        );
        session
            .handle(&json!({"t":"sign-res","d":response}).to_string())
            .await
            .unwrap();
    }
}

fn payload(venue: &str) -> InitPayload {
    InitPayload {
        account_name: "acct".into(),
        exchange_name: venue.into(),
        bybit_site_id: (venue == "bybitinverse").then(|| "BRA_BTL".into()),
        key: KEY.into(),
        passphrase: Some("synthetic-passphrase".into()),
        signing_mode: Some("cosigned".into()),
        instance_id: Some("proof-registration".into()),
        ..Default::default()
    }
}

async fn proof(
    venue: &str,
    session: &mut Session,
    sent: &mut crate::out::Receiver,
    device: &mut Device,
    answer: Answer,
) {
    let mut done = session.take_verified();
    let mut init = payload(venue);
    if matches!(answer, Answer::WrongPassphrase) {
        init.passphrase = Some("synthetic-wrong-passphrase".into());
    }
    if device.other_key {
        init.key = "synthetic-other-key".into();
    }
    session.init(init).await.unwrap();
    assert!(
        session.pending_verifications.contains_key("acct"),
        "{venue}: every fresh connection must prove its own key"
    );
    assert!(!session.joined.contains_key("acct"));
    assert!(
        session
            .registry
            .held(session.user(), "acct", session.socket)
            .is_none()
    );
    session
        .handle(r#"{"t":"msg","d":{"op":"sendSnapshot","accountName":"acct"}}"#)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30),async {
        loop { tokio::select! {
            completed=done.recv()=>{ session.verification_completed(completed.unwrap()).await.unwrap(); break; }
            text=sent.recv()=>{ let frame:Value=serde_json::from_str(&text.unwrap()).unwrap();
                if frame["t"]=="sign-req" { device.answer(venue,session,frame,answer).await; }
                else { assert_ne!(frame["d"]["op"],"frame", "pending connection must not receive state"); }
            }
        }}
    }).await.expect("native proof settles");
}

fn positive_phase_ready(venue: &str, loaded: bool, device: &Device) -> bool {
    if !loaded {
        return false;
    }
    // KuCoin can load its store before mode/feed startup signing is delivered.
    // Replay requires an actual positive signature for every startup operation.
    if venue == "kucoinspot" {
        return crate::delegated::probe::venue_tests::KUCOINSPOT_STARTUP_OPERATIONS
            .iter()
            .all(|operation| device.prior.contains_key(*operation));
    }
    venue != "kucoin"
        || [
            "GET/api/v1/contracts/active",
            "GET/api/v1/allTickers",
            "POST/api/v1/bullet-public",
            "GET/api/v1/positions",
            "GET/api/v1/orders?status=active&currentPage=1&pageSize=100",
            "GET/api/v1/stopOrders?status=active&currentPage=1&pageSize=100",
            "GET/api/v1/account-overview?currency=USDT",
            "GET/api/v2/position/getPositionMode",
            "POST/api/v1/bullet-private",
        ]
        .iter()
        .all(|operation| device.prior.contains_key(*operation))
}

fn captured_kucoin_startup() -> Device {
    let mut device = Device::default();
    for operation in [
        "GET/api/v1/contracts/active",
        "GET/api/v1/allTickers",
        "POST/api/v1/bullet-public",
        "GET/api/v1/positions",
        "GET/api/v1/orders?status=active&currentPage=1&pageSize=100",
        "GET/api/v1/stopOrders?status=active&currentPage=1&pageSize=100",
        "GET/api/v1/account-overview?currency=USDT",
        "GET/api/v2/position/getPositionMode",
        "POST/api/v1/bullet-private",
    ] {
        device
            .prior
            .insert(operation.into(), "captured signature".into());
    }
    device
}

#[test]
fn kucoin_positive_phase_waits_for_mode_and_private_feed_signatures() {
    for last in [
        [
            "GET/api/v2/position/getPositionMode",
            "POST/api/v1/bullet-private",
        ],
        [
            "POST/api/v1/bullet-private",
            "GET/api/v2/position/getPositionMode",
        ],
    ] {
        let mut device = captured_kucoin_startup();
        for operation in last {
            device.prior.remove(operation);
        }
        assert!(
            !positive_phase_ready("kucoin", true, &device),
            "loaded store does not prove the mode/feed operations were signed"
        );
        device
            .prior
            .insert(last[0].into(), "captured signature".into());
        assert!(
            !positive_phase_ready("kucoin", true, &device),
            "still waiting for {}",
            last[1]
        );
        device
            .prior
            .insert(last[1].into(), "captured signature".into());
        assert!(positive_phase_ready("kucoin", true, &device));
    }
}

#[test]
fn kucoin_positive_phase_requires_each_startup_operation() {
    let complete = captured_kucoin_startup();
    for operation in complete.prior.keys() {
        let mut missing = captured_kucoin_startup();
        missing.prior.remove(operation);
        assert!(
            !positive_phase_ready("kucoin", true, &missing),
            "positive capture still lacks {operation}"
        );
    }
}

#[test]
fn positive_phase_requires_loaded_state_even_with_complete_capture() {
    let device = captured_kucoin_startup();
    assert!(!positive_phase_ready("kucoin", false, &device));
    assert!(positive_phase_ready("kucoin", true, &device));
}

#[tokio::test]
async fn kucoin_loaded_actor_does_not_release_an_incomplete_positive_capture() {
    let (io, _) = MockVenue::for_admission("kucoin");
    let registry = crate::accounts::testing::e2e_registry("alice", io);
    let (mut session, mut sent) = user_session(registry, "alice");
    session.identity.resumable = false;
    let mut device = Device::default();
    proof(
        "kucoin",
        &mut session,
        &mut sent,
        &mut device,
        Answer::Correct,
    )
    .await;
    load("kucoin", &mut session, &mut sent, &mut device).await;
    let expected = captured_kucoin_startup();
    tokio::time::timeout(Duration::from_secs(30), async {
        while expected
            .prior
            .keys()
            .any(|key| !device.prior.contains_key(key))
        {
            let frame: Value = serde_json::from_str(&sent.recv().await.unwrap()).unwrap();
            if frame["t"] == "sign-req" {
                device
                    .answer("kucoin", &mut session, frame, Answer::Correct)
                    .await;
            }
        }
    })
    .await
    .expect("capture genuine positive startup signatures for the fixture");
    // Hold subsequent signer delivery while one genuinely captured signature is withheld.
    let (_held, mut deferred, _) = crate::out::Out::channel(1);
    for operation in [
        "GET/api/v2/position/getPositionMode",
        "POST/api/v1/bullet-private",
    ] {
        let captured = device.prior.remove(operation).unwrap();
        {
            let (observed, decision) = tokio::sync::oneshot::channel();
            let (resume, resumed) = tokio::sync::oneshot::channel();
            let waiting = load_observed(
                "kucoin",
                &mut session,
                &mut deferred,
                &mut device,
                Some(ReadinessPause { observed, resumed }),
            );
            tokio::pin!(waiting);
            // Observe the consumed store read and readiness decision, then resume it.
            tokio::select! {
                biased;
                () = &mut waiting => panic!("load completed before its readiness checkpoint"),
                loaded = decision => assert_eq!(loaded, Ok(true)),
            }
            resume.send(()).unwrap();
            // Cooperative budgeting must not masquerade as missing signer delivery.
            let state = tokio::task::unconstrained(std::future::poll_fn(|cx| {
                std::task::Poll::Ready(std::future::Future::poll(waiting.as_mut(), cx))
            }))
            .await;
            assert!(
                state.is_pending(),
                "loaded store released capture before {operation} was signed"
            );
        }
        device.prior.insert(operation.into(), captured);
        load("kucoin", &mut session, &mut deferred, &mut device).await;
    }
    session.close();
}

struct ReadinessPause {
    observed: tokio::sync::oneshot::Sender<bool>,
    resumed: tokio::sync::oneshot::Receiver<()>,
}

async fn load(
    venue: &str,
    session: &mut Session,
    sent: &mut crate::out::Receiver,
    device: &mut Device,
) {
    load_observed(venue, session, sent, device, None).await;
}

async fn load_observed(
    venue: &str,
    session: &mut Session,
    sent: &mut crate::out::Receiver,
    device: &mut Device,
    mut pause: Option<ReadinessPause>,
) {
    let account = session.joined["acct"].account.clone();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let loaded = account
                .handle
                .read(|store| {
                    let loaded = store.loaded();
                    loaded.markets && loaded.balance && loaded.orders && loaded.positions
                })
                .await
                == Some(true);
            let ready = positive_phase_ready(venue, loaded, device);
            if let Some(pause) = pause.take() {
                pause.observed.send(loaded).unwrap();
                pause.resumed.await.unwrap();
            }
            if ready {
                break;
            }
            let frame: Value = serde_json::from_str(&sent.recv().await.unwrap()).unwrap();
            if frame["t"] == "sign-req" {
                device.answer(venue, session, frame, Answer::Correct).await;
            }
        }
    })
    .await
    .expect("positive resident loaded and startup signatures captured");
}

async fn venue_case(venue: &'static str) {
    assert!(
        crate::delegated::enabled(venue),
        "shared hosted eligibility does not replace a fresh COSIGNED proof"
    );
    let (io, seen): (MockVenue, Arc<Mutex<Seen>>) = MockVenue::for_admission(venue);
    let registry = crate::accounts::testing::e2e_registry("alice", io);
    // The other credential is valid under its own public key. It cannot prove KEY.
    let (mut other, mut other_sent) = user_session(registry.clone(), "other-valid-key");
    other.identity.resumable = false;
    let mut other_device = Device {
        other_key: true,
        ..Default::default()
    };
    proof(
        venue,
        &mut other,
        &mut other_sent,
        &mut other_device,
        Answer::Correct,
    )
    .await;
    load(venue, &mut other, &mut other_sent, &mut other_device).await;
    other.close();
    let (mut resident, mut output) = user_session(registry.clone(), "alice");
    resident.identity.resumable = false;
    let mut device = Device::default();
    proof(
        venue,
        &mut resident,
        &mut output,
        &mut device,
        Answer::Correct,
    )
    .await;
    load(venue, &mut resident, &mut output, &mut device).await;
    let account = resident.joined["acct"].account.clone();
    let provider = account.link.clone().unwrap();
    assert!(seen.lock().unwrap().signed_reads > 0);
    assert_eq!(account.venue, venue);
    assert_variant_startup(venue, &seen.lock().unwrap());
    if venue == "bybitinverse" {
        let seen = seen.lock().unwrap();
        assert_eq!(account.venue, "bybitinverse");
        // In-memory venue I/O bypasses the network adapter; pin the real site plan separately.
        let plan = crate::accounts::routing_plan(&payload(venue), false).unwrap();
        assert_eq!(
            plan.http.headers.get("x-site-id").map(String::as_str),
            Some("BRA_BTL")
        );
        assert!(
            seen.inverse_private_reads > 0,
            "inverse startup must read its own product"
        );
    }
    let original_socket = provider.socket();
    for mode in [Answer::OtherKey, Answer::Replay] {
        if venue == "asterdex" && matches!(mode, Answer::Replay) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        if venue == "phemex" && matches!(mode, Answer::Replay) {
            // Phemex expiry uses whole seconds. Cross a real boundary before
            // presenting the old signature.
            tokio::time::sleep(Duration::from_millis(1100)).await;
        }
        let before = seen.lock().unwrap().refused;
        let (mut candidate, mut sent) = user_session(registry.clone(), "alice");
        candidate.identity.resumable = false;
        proof(venue, &mut candidate, &mut sent, &mut device, mode).await;
        assert!(candidate.joined.is_empty());
        assert!(registry.held("alice", "acct", candidate.socket).is_none());
        assert!(Arc::ptr_eq(
            &account,
            &registry.held("alice", "acct", resident.socket).unwrap()
        ));
        assert_eq!(provider.socket(), original_socket);
        assert!(
            seen.lock().unwrap().refused > before,
            "venue actually checked wrong signature"
        );
        let frames: Vec<Value> = std::iter::from_fn(|| sent.try_recv().ok())
            .map(|s| serde_json::from_str(&s).unwrap())
            .collect();
        assert!(
            frames
                .iter()
                .any(|f| f["d"]["data"][1]["kind"] == "unverified"
                    && f["d"]["instanceId"] == "proof-registration")
        );
        assert!(!frames.iter().any(|f| f["d"]["op"] == "frame"));
        if venue == "binanceoptions" {
            assert!(frames.iter().any(|frame| {
                let refusal = &frame["d"]["data"][1];
                refusal["kind"] == "unverified"
                    && refusal["transient"] == false
                    && refusal["initRefused"] == true
            }));
        }
        if venue == "apexomni" {
            assert!(
                frames
                    .iter()
                    .any(|f| f["d"]["data"][1]["kind"] == "unverified"
                        && f["d"]["data"][1]["initRefused"] == true
                        && f["d"]["data"][1]["transient"] == false)
            );
        }
        candidate.close();
    }
    assert!(device.replayed > 0);
    resident.close();
}

#[tokio::test]
async fn cosigned_variant_bybitdemo_requires_connection_proof() {
    venue_case("bybitdemo").await;
}

#[tokio::test]
async fn cosigned_variant_paper_requires_connection_proof() {
    venue_case("paper").await;
}

#[tokio::test]
async fn cosigned_variant_bybitspot_requires_connection_proof() {
    venue_case("bybitspot").await;
}

#[tokio::test]
async fn cosigned_variant_binancepm_requires_connection_proof() {
    venue_case("binancepm").await;
}

#[tokio::test]
async fn cosigned_variant_binanceinverse_requires_connection_proof() {
    venue_case("binanceinverse").await;
}

#[tokio::test]
async fn cosigned_variant_binancespot_requires_connection_proof() {
    venue_case("binancespot").await;
}

#[tokio::test]
async fn cosigned_variant_okxdemo_requires_connection_proof() {
    venue_case("okxdemo").await;
}

#[tokio::test]
async fn cosigned_variant_bitgetusdc_requires_connection_proof() {
    venue_case("bitgetusdc").await;
}

#[tokio::test]
async fn cosigned_bitgetinverse_requires_connection_proof() {
    venue_case("bitgetinverse").await;
}

#[tokio::test]
async fn cosigned_bitgetinverse_missing_signature_or_wrong_passphrase_cannot_attach() {
    let venue = "bitgetinverse";
    for answer in [Answer::MissingSignature, Answer::WrongPassphrase] {
        let (io, seen) = MockVenue::for_admission(venue);
        let registry = crate::accounts::testing::e2e_registry("alice", io);
        let (mut session, mut sent) = user_session(registry.clone(), "alice");
        let mut device = Device::default();
        if matches!(answer, Answer::MissingSignature) {
            let mut done = session.take_verified();
            session.init(payload(venue)).await.unwrap();
            assert!(session.pending_verifications.contains_key("acct"));
            let first = tokio::time::timeout(Duration::from_secs(3), sent.recv())
                .await
                .unwrap()
                .unwrap();
            let first: Value = serde_json::from_str(&first).unwrap();
            assert_eq!(first["t"], "sign-req");
            let link = session.pending_verifications["acct"]
                .cosigned_link
                .clone()
                .unwrap();
            device.answer(venue, &mut session, first, answer).await;
            assert!(session.joined.is_empty());
            assert_eq!(seen.lock().unwrap().signed_reads, 0);
            // Missing signatures can leave native startup pending until its shared deadline.
            tokio::time::pause();
            let budget = safe_cex_remote_signer::SIGN_TIMEOUT
                + Duration::from_millis(u64::from(
                    safe_cex_engine::request_budget::RequestClass::Read.budget_ms(),
                ));
            tokio::time::advance(budget + Duration::from_millis(1)).await;
            let completion = done.recv().await.unwrap();
            tokio::time::resume();
            while let Ok(text) = sent.try_recv() {
                let frame: Value = serde_json::from_str(&text).unwrap();
                assert_ne!(frame["d"]["op"], "frame", "no unverified state delivery");
            }
            session.verification_completed(completion).await.unwrap();
            assert!(session.pending_verifications.is_empty());
            assert!(!link.is_available());
        } else {
            proof(venue, &mut session, &mut sent, &mut device, answer).await;
        }
        assert!(session.joined.is_empty());
        assert_eq!(registry.account_count(), 0);
        if matches!(answer, Answer::MissingSignature) {
            assert_eq!(seen.lock().unwrap().signed_reads, 0, "no unsigned fallback");
        } else {
            assert!(seen.lock().unwrap().refused > 0);
        }
        let frames: Vec<Value> = std::iter::from_fn(|| sent.try_recv().ok())
            .map(|text| serde_json::from_str(&text).unwrap())
            .collect();
        assert!(frames.iter().any(|frame| {
            let refusal = &frame["d"]["data"][1];
            refusal["kind"] == "unverified" && refusal["initRefused"] == true
        }));
        assert!(!frames.iter().any(|frame| frame["d"]["op"] == "frame"));
        session.close();
    }
}

#[tokio::test]
async fn cosigned_bitgetinverse_retired_signing_work_cannot_attach_after_owner_aba() {
    let venue = "bitgetinverse";
    let (io, _) = MockVenue::for_admission(venue);
    let registry = crate::accounts::testing::e2e_registry("alice", io);
    let (mut old, mut sent) = user_session(registry.clone(), "alice");
    old.identity.resumable = false;
    let mut completed = old.take_verified();
    old.init(payload(venue)).await.unwrap();
    assert!(old.pending_verifications.contains_key("acct"));
    let frame = tokio::time::timeout(Duration::from_secs(3), sent.recv())
        .await
        .unwrap()
        .unwrap();
    let frame: Value = serde_json::from_str(&frame).unwrap();
    assert_eq!(frame["t"], "sign-req");
    let preimage = frame["d"]["wsAuth"]["toSign"].as_str().unwrap();
    let signature = safe_cex_crypto::hmac_sha256(
        MATERIAL.as_bytes(),
        preimage.as_bytes(),
        safe_cex_crypto::Encoding::Base64,
    );
    let response = json!({"id":frame["d"]["id"],"wsAuthSignature":signature});
    let link = old.pending_verifications["acct"]
        .cosigned_link
        .clone()
        .unwrap();
    let socket = old.socket;
    old.close();
    for user in ["bob", "alice"] {
        let (mut current, mut output) = user_session(registry.clone(), user);
        current.identity.resumable = false;
        let mut device = Device::default();
        proof(
            venue,
            &mut current,
            &mut output,
            &mut device,
            Answer::Correct,
        )
        .await;
        load(venue, &mut current, &mut output, &mut device).await;
        assert_eq!(current.joined["acct"].account.user, user);
        assert!(!link.resolve(socket, response.clone()));
        assert!(registry.held("alice", "acct", socket).is_none());
        assert!(completed.try_recv().is_err());
        current.close();
    }
}

#[tokio::test]
async fn cosigned_bybitinverse_brazil_requires_connection_proof() {
    venue_case("bybitinverse").await;
}

#[tokio::test]
async fn cosigned_binance_requires_connection_proof() {
    venue_case("binance").await;
}

#[tokio::test]
async fn cosigned_okx_requires_connection_proof() {
    venue_case("okx").await;
}

#[tokio::test]
async fn cosigned_bitget_requires_connection_proof() {
    venue_case("bitget").await;
}

#[tokio::test]
async fn cosigned_blofin_requires_connection_proof() {
    venue_case("blofin").await;
}

#[tokio::test]
async fn cosigned_kucoin_requires_connection_proof() {
    venue_case("kucoin").await;
}

#[tokio::test]
async fn cosigned_unready_venues_fail_closed_with_a_typed_refusal() {
    let rules: Value = serde_json::from_str(include_str!(
        "../../../../../../packages/safe-cex/src/exchanges/rust/construction-rules.json"
    ))
    .unwrap();
    let io = MockVenue::new(KEY.into(), MATERIAL.into());
    let observed = io.observed.clone();
    let registry = crate::accounts::testing::e2e_registry("alice", io);
    for (venue, rule) in rules["venues"].as_object().unwrap() {
        if rule["remoteSigning"]["enabled"] != true
            || crate::delegated::probe::cosigned_ready(&payload(venue))
        {
            continue;
        }
        let (mut session, mut sent) = user_session(registry.clone(), "alice");
        session.identity.resumable = false;
        session.init(payload(venue)).await.unwrap();
        assert!(
            session.joined.is_empty(),
            "{venue}: no proof-ready admission"
        );
        assert!(
            session.pending_verifications.is_empty(),
            "{venue}: unavailable proof cannot start"
        );
        assert!(registry.held("alice", "acct", session.socket).is_none());
        let frames: Vec<Value> = std::iter::from_fn(|| sent.try_recv().ok())
            .map(|s| serde_json::from_str(&s).unwrap())
            .collect();
        // Compiled codecs do not imply account admission. The beta roster
        // refuses excluded venues before the COSIGNED proof-readiness gate;
        // admitted venues still require their own proof or refuse unavailable.
        let expected_kind = if rule["betaAdmitted"] == false || !safe_cex_venues::supported(venue) {
            "unsupported"
        } else {
            "proof-unavailable"
        };
        assert!(
            frames
                .iter()
                .any(|f| f["d"]["data"][1]["kind"] == expected_kind
                    && f["d"]["data"][1]["initRefused"] == true
                    && f["d"]["instanceId"] == "proof-registration"),
            "{venue}: {frames:?}"
        );
        assert!(
            !frames
                .iter()
                .any(|f| f["t"] == "sign-req" || f["d"]["op"] == "frame")
        );
        assert!(
            frames
                .iter()
                .any(|f| f["d"]["data"][1]["outcome"] == "notSent")
        );
        if expected_kind == "proof-unavailable" {
            assert!(
                frames
                    .iter()
                    .any(|f| f["d"]["data"][1]["transient"] == false)
            );
        }
        let seen = observed.lock().unwrap();
        assert_eq!(
            (seen.preparations, seen.requests, seen.sockets),
            (0, 0, 0),
            "unready venue must not reach IO"
        );
        drop(seen);
        session.close();
    }
}

#[tokio::test]
async fn cosigned_login_switch_during_new_family_signing_await_is_isolated() {
    login_switch_case("binance").await;
}

async fn login_switch_case(venue: &'static str) {
    let (io, _) = MockVenue::for_admission(venue);
    let registry = crate::accounts::testing::e2e_registry("alice", io);
    let (mut alice, mut a_sent) = user_session(registry.clone(), "alice");
    let mut a_done = alice.take_verified();
    alice.init(payload(venue)).await.unwrap();
    assert!(alice.pending_verifications.contains_key("acct"));
    // Withhold Alice's proof signature: her native proof is genuinely deferred.
    let request = tokio::time::timeout(Duration::from_secs(30), async {
        let mut device = Device::default();
        loop {
            let request: Value = serde_json::from_str(&a_sent.recv().await.unwrap()).unwrap();
            if venue != "kraken"
                || kraken::socket_preimage(request["d"]["wsAuth"]["toSign"].as_str().unwrap())
            {
                break request;
            }
            device
                .answer(venue, &mut alice, request, Answer::Correct)
                .await;
        }
    })
    .await
    .unwrap();
    assert_eq!(request["t"], "sign-req");
    let old_socket = alice.socket;
    alice.close();
    let (mut bob, mut b_sent) = user_session(registry.clone(), "bob");
    bob.identity.resumable = false;
    let mut device = Device::default();
    proof(venue, &mut bob, &mut b_sent, &mut device, Answer::Correct).await;
    assert_eq!(bob.joined["acct"].account.user, "bob");
    assert!(registry.held("alice", "acct", old_socket).is_none());
    assert!(registry.held("bob", "acct", bob.socket).is_some());
    assert!(a_done.try_recv().is_err());
    assert!(a_sent.try_recv().is_err());
    bob.close();
}

#[tokio::test]
async fn cosigned_kucoinspot_login_switch_during_signing_await_is_isolated() {
    login_switch_case("kucoinspot").await;
}

#[test]
fn cosigned_kucoin_probe_setup_uses_the_existing_futures_origin() {
    assert_eq!(
        safe_cex_native::resolve::rest_base_url("kucoin", false).unwrap(),
        "https://api-futures.kucoin.com"
    );
    assert!(safe_cex_native::resolve::rest_base_url("kucoin", true).is_err());
    let link = safe_cex_remote_signer::SignerLink::new(1, Arc::new(|_| true));
    assert!(crate::accounts::prepare(&payload("kucoin"), false, Some(link)).is_ok());
}

#[tokio::test]
async fn cosigned_bybit_proof_ignores_obsolete_delegated_rollout_field() {
    crate::delegated::with_test_declaration(
        json!({"venues":{"bybit":{"remoteSigning":{"enabled":true},"delegated":{"enabled":false}}}}),
        async {
            // Preserve the production hosted/identity policy across the spawned
            // proof task; the obsolete delegated flag must not select admission.
            assert!(crate::delegated::enabled("bybit"));
            let registry = crate::accounts::testing::e2e_registry(
                "alice",
                MockVenue::new(KEY.into(), MATERIAL.into()),
            );
            let (mut session, mut sent) = user_session(registry.clone(), "alice");
            session.identity.resumable = false;
            session.init(payload("bybit")).await.unwrap();
            assert!(session.pending_verifications.contains_key("acct"));
            let request = tokio::time::timeout(Duration::from_secs(30), sent.recv())
                .await
                .unwrap()
                .unwrap();
            let request: Value = serde_json::from_str(&request).unwrap();
            assert_eq!(
                request["t"], "sign-req",
                "native proof actually requested the joining signature"
            );
            assert!(session.joined.is_empty());
            assert!(registry.held("alice", "acct", session.socket).is_none());
            session.close();
        },
    )
    .await;
}

#[tokio::test]
async fn cosigned_phemex_requires_connection_proof() {
    venue_case("phemex").await;
}

#[tokio::test]
async fn cosigned_kucoinspot_requires_connection_proof() {
    venue_case("kucoinspot").await;
}

#[test]
fn kucoinspot_positive_capture_waits_for_every_private_startup_signature() {
    let mut device = Device::default();
    let operations = crate::delegated::probe::venue_tests::KUCOINSPOT_STARTUP_OPERATIONS;
    for operation in operations {
        device
            .prior
            .insert((*operation).into(), "captured signature".into());
    }
    assert!(!positive_phase_ready("kucoinspot", false, &device));
    assert!(positive_phase_ready("kucoinspot", true, &device));
    for operation in operations {
        let signature = device.prior.remove(*operation).unwrap();
        assert!(
            !positive_phase_ready("kucoinspot", true, &device),
            "missing {operation}"
        );
        device.prior.insert((*operation).into(), signature);
    }
}

#[tokio::test]
async fn cosigned_woo_requires_connection_proof() {
    venue_case("woo").await;
}

#[tokio::test]
async fn cosigned_kraken_requires_connection_proof() {
    venue_case("kraken").await;
}

#[tokio::test]
async fn cosigned_kraken_login_switch_during_private_challenge_is_isolated() {
    login_switch_case("kraken").await;
}

#[tokio::test]
async fn cosigned_bingx_requires_connection_proof() {
    venue_case("bingx").await;
}

#[tokio::test]
async fn cosigned_asterdex_v1_requires_connection_proof() {
    venue_case("asterdex").await;
}

#[tokio::test]
async fn cosigned_asterdex_wallet_shapes_stay_proof_unavailable_without_io() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let io = MockVenue::new(KEY.into(), MATERIAL.into());
            let observed = io.observed.clone();
            let registry = crate::accounts::testing::e2e_registry("alice", io);
            for (key, main) in [
                (format!("0x{}", "1".repeat(40)), None),
                (format!("0X{}", "1".repeat(40)), None),
                (format!(" 0x{} ", "1".repeat(40)), None),
                (
                    format!("0x{}", "1".repeat(40)),
                    Some(format!("0x{}", "2".repeat(40))),
                ),
                (KEY.into(), Some(format!("0x{}", "2".repeat(40)))),
            ] {
                let (mut session, mut sent) = user_session(registry.clone(), "alice");
                let mut init = payload("asterdex");
                init.key = key;
                init.application_id = main;
                session.init(init).await.unwrap();
                assert!(session.pending_verifications.is_empty());
                assert!(session.joined.is_empty());
                let frames: Vec<Value> = std::iter::from_fn(|| sent.try_recv().ok())
                    .map(|s| serde_json::from_str(&s).unwrap())
                    .collect();
                assert!(
                    frames
                        .iter()
                        .any(|f| f["d"]["data"][1]["kind"] == "proof-unavailable")
                );
                assert!(
                    !frames
                        .iter()
                        .any(|f| f["t"] == "sign-req" || f["d"]["op"] == "frame")
                );
                assert_eq!(registry.account_count(), 0);
                session.close();
            }
            let observed = observed.lock().unwrap();
            assert_eq!(observed.preparations, 0);
            assert_eq!(observed.requests, 0);
            assert_eq!(observed.sockets, 0);
        })
        .await;
}

#[tokio::test]
async fn cosigned_okxeu_requires_connection_proof() {
    venue_case("okxeu").await;
}

#[tokio::test]
async fn cosigned_okxeudemo_requires_connection_proof() {
    venue_case("okxeudemo").await;
}

#[tokio::test]
async fn cosigned_mexc_requires_connection_proof() {
    venue_case("mexc").await;
}

#[tokio::test]
async fn cosigned_bitunix_requires_connection_proof() {
    venue_case("bitunix").await;
}

#[tokio::test]
async fn cosigned_apexomni_requires_connection_proof() {
    venue_case("apexomni").await;
}

#[tokio::test]
async fn cosigned_apexomni_login_switch_during_signing_await_is_isolated() {
    login_switch_case("apexomni").await;
}

#[tokio::test]
async fn cosigned_cryptocom_requires_connection_proof() {
    venue_case("cryptocom").await;
}

#[tokio::test]
async fn cosigned_cryptocom_login_switch_during_signing_await_is_isolated() {
    login_switch_case("cryptocom").await;
}
#[path = "cosigned_okxeu.rs"]
mod eea;

#[path = "cosigned_okxeudemo.rs"]
mod eea_demo;

#[test]
fn cosigned_catalog_requires_an_admission_suite() {
    use crate::delegated::probe::{PRIVATE_STARTUP_VENUES, STANDALONE_SESSION_VENUES};
    assert_eq!(
        PRIVATE_STARTUP_VENUES.len(),
        READY.len() + STANDALONE_SESSION_VENUES.len()
    );
    for venue in PRIVATE_STARTUP_VENUES {
        assert!(
            READY.contains(venue) || STANDALONE_SESSION_VENUES.contains(venue),
            "{venue}: missing admission suite"
        );
    }
}

#[tokio::test]
async fn cosigned_hyrotrader_requires_connection_proof() {
    venue_case("hyrotrader").await;
}

#[tokio::test]
async fn cosigned_hyrotrader_testnet_refuses_without_signing_or_venue_io() {
    let (io, seen) = MockVenue::for_admission("hyrotrader");
    let registry = crate::accounts::testing::e2e_registry("alice", io);
    let (mut session, mut sent) = user_session(registry.clone(), "alice");
    session.identity.resumable = false;
    let mut completed = session.take_verified();
    let mut init = payload("hyrotrader");
    init.testnet = Some(true);
    session.init(init).await.unwrap();
    if session.pending_verifications.contains_key("acct") {
        let done = tokio::time::timeout(Duration::from_secs(3), completed.recv())
            .await
            .unwrap()
            .unwrap();
        session.verification_completed(done).await.unwrap();
    }
    assert!(session.joined.is_empty());
    assert!(registry.held("alice", "acct", session.socket).is_none());
    assert_eq!(registry.account_count(), 0);
    let frames: Vec<Value> = std::iter::from_fn(|| sent.try_recv().ok())
        .map(|frame| serde_json::from_str(&frame).unwrap())
        .collect();
    // Network preparation uses the existing unverified envelope, which has no
    // write outcome field; pin its full schema and the independent no-I/O proof.
    let expected: Value = serde_json::from_str(&envelope::with_instance_id(
        envelope::init_unverified(
            "acct",
            false,
            envelope::InitRefusalReasonClass::Unknown,
            envelope::InitRefusalMetadata {
                stage: Some(RefusalStage::Construction),
                ..Default::default()
            },
        ),
        "proof-registration",
    ))
    .unwrap();
    assert!(frames.contains(&expected), "{frames:?}");
    assert!(
        !frames
            .iter()
            .any(|f| f["t"] == "sign-req" || f["d"]["op"] == "frame")
    );
    let observed = seen.lock().unwrap();
    assert_eq!(observed.signed_reads, 0);
    assert!(observed.urls.is_empty());
    assert!(observed.sockets.is_empty());
    drop(observed);
    session.close();
}

#[tokio::test]
async fn cosigned_variant_binanceoptions_requires_connection_proof() {
    venue_case("binanceoptions").await;
}

#[tokio::test]
async fn cosigned_binanceoptions_retired_signing_work_cannot_attach_after_owner_aba() {
    let venue = "binanceoptions";
    let (io, _) = MockVenue::for_admission(venue);
    let registry = crate::accounts::testing::e2e_registry("alice", io);
    let (mut old, mut sent) = user_session(registry.clone(), "alice");
    old.identity.resumable = false;
    let mut completed = old.take_verified();
    old.init(payload(venue)).await.unwrap();
    assert!(old.pending_verifications.contains_key("acct"));
    let frame = tokio::time::timeout(Duration::from_secs(3), sent.recv())
        .await
        .unwrap()
        .unwrap();
    let frame: Value = serde_json::from_str(&frame).unwrap();
    assert_eq!(frame["t"], "sign-req");
    let preimage = frame["d"]["wsAuth"]["toSign"].as_str().unwrap();
    let signature = safe_cex_crypto::hmac_sha256(
        MATERIAL.as_bytes(),
        preimage.as_bytes(),
        safe_cex_crypto::Encoding::Hex,
    );
    let response = json!({"id":frame["d"]["id"],"wsAuthSignature":signature});
    let link = old.pending_verifications["acct"]
        .cosigned_link
        .clone()
        .unwrap();
    let socket = old.socket;
    old.close();
    for user in ["bob", "alice"] {
        let (mut current, mut output) = user_session(registry.clone(), user);
        current.identity.resumable = false;
        let mut device = Device::default();
        proof(
            venue,
            &mut current,
            &mut output,
            &mut device,
            Answer::Correct,
        )
        .await;
        load(venue, &mut current, &mut output, &mut device).await;
        assert_eq!(current.joined["acct"].account.user, user);
        assert!(!link.resolve(socket, response.clone()));
        assert!(registry.held("alice", "acct", socket).is_none());
        assert!(completed.try_recv().is_err());
        current.close();
    }
}
