use super::*;
use safe_cex_remote_signer::SignerLink;

#[path = "hosted_first_connect.rs"]
mod hosted_first_connect;

// The image workflow runs `cargo test -p safe-cex-exchange-server` alone: its
// tests compete at full intra-crate parallelism and can starve each other,
// unlike Rust / native test, which spreads the load across the workspace run.
// Two different Resident::start callers exceeded five seconds there. The handle
// exposes loaded state through read(), not a load-completion receiver, so keep
// the existing readiness check with scheduling headroom and a bounded wait.
// Loading is a fixture precondition, not a latency assertion.
const ADMITTED_ACCOUNT_LOAD_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy)]
enum Answer {
    Correct,
    OtherKey,
    Replay,
}

#[derive(Default)]
struct Device {
    signed: HashMap<String, String>,
    responses: Vec<Value>,
    replayed: usize,
}

impl Device {
    async fn answer(&mut self, session: &mut Session, frame: Value, answer: Answer) {
        assert_eq!(frame["t"], "sign-req");
        let request = &frame["d"];
        let preimage = request["wsAuth"]["toSign"].as_str().unwrap();
        let ws = preimage.starts_with("GET/realtime");
        let secret = if !ws && matches!(answer, Answer::OtherKey) {
            OTHER_SECRET
        } else {
            SECRET
        };
        let fresh = hmac_sha256(secret.as_bytes(), preimage.as_bytes(), Encoding::Hex);
        let operation = preimage
            .trim_start_matches(|c: char| c.is_ascii_digit())
            .to_owned();
        let signature = if !ws && matches!(answer, Answer::Replay) {
            let prior = self
                .signed
                .get(&operation)
                .expect("accepted attempt precedes replay");
            assert!(prior != &fresh, "attempts have different preimages");
            self.replayed += 1;
            prior.clone()
        } else {
            if !ws {
                self.signed.insert(operation, fresh.clone());
            }
            fresh
        };
        let response = json!({"id":request["id"], "wsAuthSignature":signature});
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
        assert_eq!(link.socket(), session.socket);
        session
            .handle(&json!({"t":"sign-res", "d":response}).to_string())
            .await
            .unwrap();
        assert!(
            !link.resolve(session.socket, response.clone()),
            "response was consumed by Session"
        );
        session
            .handle(&json!({"t":"sign-res", "d":response}).to_string())
            .await
            .unwrap();
        self.responses.push(response);
    }
}

fn init(id: Option<&str>) -> InitPayload {
    InitPayload {
        account_name: "acct".into(),
        exchange_name: "bybit".into(),
        key: KEY.into(),
        signing_mode: Some("cosigned".into()),
        instance_id: id.map(str::to_owned),
        ..Default::default()
    }
}

fn candidate(f: &Fixture, user: &str) -> (Session, crate::out::Receiver) {
    let (mut session, sent) = user_session(f.registry.clone(), user);
    session.identity.resumable = false;
    (session, sent)
}

async fn complete(
    session: &mut Session,
    sent: &mut crate::out::Receiver,
    done: &mut tokio::sync::mpsc::UnboundedReceiver<JoinCompletion>,
    device: &mut Device,
    answer: Answer,
    id: Option<&str>,
) -> JoinCompletion {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            tokio::select! {
                biased;
                Some(text) = sent.recv() => {
                    let frame: Value = serde_json::from_str(&text).unwrap();
                    assert_eq!(frame["t"], "sign-req", "pending Session only gets its challenge");
                    assert_eq!(frame["d"].get("instanceId").and_then(Value::as_str), id.filter(|s| !s.is_empty()));
                    device.answer(session, frame, answer).await;
                }
                completion = done.recv() => return completion.unwrap(),
            }
        }
    }).await.expect("Session proof completes")
}

struct Resident {
    session: Option<Session>,
    account: Arc<Account>,
    link: Arc<SignerLink>,
    fingerprint: String,
    holders: Vec<u64>,
    subscriptions: HashMap<String, u32>,
    counts: (usize, usize),
    _sent: crate::out::Receiver,
}

#[tokio::test]
async fn cosigned_probe_deadline_refuses_and_releases_its_engine() {
    let f = fixture_with_auth(true).await;
    f.gate.forget_permits(1000);
    let (mut session, mut sent) = candidate(&f, "alice");
    let mut done = session.take_verified();
    session.init(init(Some("timed-proof"))).await.unwrap();
    let link = session.pending_verifications["acct"]
        .cosigned_link
        .clone()
        .unwrap();
    let mut device = Device::default();
    tokio::time::timeout(Duration::from_secs(5), async {
        while f.private_reads.load(Ordering::SeqCst) == 0 {
            tokio::select! {
                Some(text) = sent.recv() => {
                    device.answer(&mut session, serde_json::from_str(&text).unwrap(), Answer::Correct).await;
                }
                _ = tokio::time::sleep(Duration::from_millis(10)) => {}
            }
        }
    })
    .await
    .expect("the signed private read is held by the fixture");

    tokio::time::pause();
    let budget = safe_cex_remote_signer::SIGN_TIMEOUT
        + Duration::from_millis(u64::from(
            safe_cex_engine::request_budget::RequestClass::Read.budget_ms(),
        ));
    tokio::time::advance(budget + Duration::from_millis(1)).await;
    let completion = done.recv().await.unwrap();
    tokio::time::resume();
    // Discard other challenges already queued by the temporary startup.
    while sent.try_recv().is_ok() {}
    session.verification_completed(completion).await.unwrap();
    assert_eq!(
        sent.try_recv().unwrap(),
        envelope::with_instance_id(
            envelope::init_unverified(
                "acct",
                true,
                envelope::InitRefusalReasonClass::Unknown,
                envelope::InitRefusalMetadata {
                    stage: Some(RefusalStage::ProbeTimeout),
                    ..Default::default()
                }
            ),
            "timed-proof"
        )
    );
    assert!(!link.is_available());
    assert!(session.pending_verifications.is_empty());
    assert!(session.joined.is_empty());
    assert!(f.registry.held("alice", "acct", session.socket).is_none());
    assert_eq!(f.private_writes.load(Ordering::SeqCst), 0);
    tokio::time::timeout(Duration::from_secs(5), async {
        while crate::accounts::testing::engine_count(&f.registry) != 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("probe actor disposed");
    session.close();
}

#[tokio::test]
async fn cosigned_rpc_expiry_completion_preserves_request_and_registration() {
    let f = fixture_with_auth(true).await;
    let mut device = Device::default();
    let mut resident = Resident::start(&f, &mut device).await;
    assert_rpc_expiry_completion(
        &f,
        resident.session.as_mut().unwrap(),
        &mut resident._sent,
        Some("resident"),
    )
    .await;
    resident.untouched(&f);
}

impl Resident {
    async fn start(f: &Fixture, device: &mut Device) -> Self {
        let (mut session, mut sent) = candidate(f, "alice");
        let mut done = session.take_verified();
        session.init(init(Some("resident"))).await.unwrap();
        assert!(f.registry.held("alice", "acct", session.socket).is_none());
        let result = complete(
            &mut session,
            &mut sent,
            &mut done,
            device,
            Answer::Correct,
            Some("resident"),
        )
        .await;
        assert!(result.probe.as_ref().unwrap().permit.is_ok());
        session.verification_completed(result).await.unwrap();
        let account = f.registry.held("alice", "acct", session.socket).unwrap();
        assert!(account.delegated().is_none());
        tokio::time::timeout(ADMITTED_ACCOUNT_LOAD_TIMEOUT, async {
            loop {
                let loaded = account.handle.read(|store| {
                    let s = store.loaded(); s.markets && s.balance && s.orders && s.positions
                }).await.unwrap();
                if loaded { break; }
                tokio::select! {
                    Some(text) = sent.recv() => {
                        let frame: Value = serde_json::from_str(&text).unwrap();
                        if frame["t"] == "sign-req" { device.answer(&mut session, frame, Answer::Correct).await; }
                    }
                    _ = tokio::time::sleep(Duration::from_millis(1)) => {},
                }
            }
        }).await.expect("admitted COSIGNED account loads");
        session
            .msg(AccountMsg {
                op: "subscribeOHLCV".into(),
                data: json!({"symbol":"BTCUSDT", "interval":"1m"}),
                account_name: Some("acct".into()),
            })
            .await;
        let subscriptions = session.joined["acct"].subscriptions.clone();
        assert!(!subscriptions.is_empty());
        let mut holders = account.live_holders_besides(0);
        holders.sort_unstable();
        Self {
            link: account.link.clone().unwrap(),
            fingerprint: account.fingerprint.clone(),
            counts: account.running.counts(),
            account,
            session: Some(session),
            holders,
            subscriptions,
            _sent: sent,
        }
    }

    fn untouched(&self, f: &Fixture) {
        let session = self.session.as_ref().unwrap();
        let account = f.registry.held("alice", "acct", session.socket).unwrap();
        assert!(Arc::ptr_eq(&account, &self.account));
        assert!(Arc::ptr_eq(account.link.as_ref().unwrap(), &self.link));
        assert!(account.delegated().is_none());
        assert_eq!(self.link.socket(), session.socket);
        assert_eq!(account.fingerprint, self.fingerprint);
        assert!(account.handle.disposal_cause().is_none());
        assert!(!account.algos.as_ref().unwrap().is_closed());
        assert_eq!(account.running.counts(), self.counts);
        let mut holders = account.live_holders_besides(0);
        holders.sort_unstable();
        assert_eq!(holders, self.holders);
        assert_eq!(session.joined["acct"].subscriptions, self.subscriptions);
    }
}

impl Drop for Resident {
    fn drop(&mut self) {
        if let Some(session) = self.session.take() {
            session.close();
        }
    }
}

fn refused(f: &Fixture, session: &Session, sent: &mut crate::out::Receiver, id: Option<&str>) {
    let raw = envelope::init_unverified(
        "acct",
        false,
        envelope::InitRefusalReasonClass::KeyRejectedIpOrPermissions,
        private_read_metadata(10003),
    );
    let expected = id.filter(|s| !s.is_empty()).map_or_else(
        || raw.clone(),
        |id| envelope::with_instance_id(raw.clone(), id),
    );
    unattached_after_refusal(f, session, sent, expected);
}

fn unattached_after_refusal(
    f: &Fixture,
    session: &Session,
    sent: &mut crate::out::Receiver,
    expected: String,
) {
    assert_eq!(sent.try_recv().unwrap(), expected);
    assert!(sent.try_recv().is_err());
    assert!(f.registry.held("alice", "acct", session.socket).is_none());
    assert!(session.pending_verifications.is_empty());
    assert!(session.joined.is_empty());
    assert!(session.early.is_empty());
}

async fn one_actor(f: &Fixture) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while crate::accounts::testing::engine_count(&f.registry) != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("temporary proof actor is gone");
    assert_eq!(f.registry.account_count(), 1);
}

#[tokio::test]
async fn cosigned_session_negatives_preserve_the_running_account() {
    for case in ["other-key", "replay", "consumed"] {
        for id in [Some("negative-registration"), None, Some("")] {
            let f = fixture_with_auth(true).await;
            let mut device = Device::default();
            let resident = Resident::start(&f, &mut device).await;
            let (mut session, mut sent) = candidate(&f, "alice");
            let mut done = session.take_verified();
            tokio::time::sleep(Duration::from_millis(2)).await;
            session.init(init(id)).await.unwrap();
            assert!(f.registry.held("alice", "acct", session.socket).is_none());
            if case == "consumed" {
                let stale = complete(
                    &mut session,
                    &mut sent,
                    &mut done,
                    &mut device,
                    Answer::Correct,
                    id,
                )
                .await;
                assert!(stale.probe.as_ref().unwrap().permit.is_ok());
                let old_link = session.pending_verifications["acct"]
                    .cosigned_link
                    .clone()
                    .unwrap();
                let old_response = device.responses.last().unwrap().clone();
                session.init(init(id)).await.unwrap();
                let generation = session.pending_verifications["acct"].generation;
                assert_ne!(generation, stale.generation);
                assert!(!old_link.is_available());
                session.verification_completed(stale).await.unwrap();
                session
                    .handle(&json!({"t":"sign-res", "d":old_response}).to_string())
                    .await
                    .unwrap();
                assert_eq!(session.pending_verifications["acct"].generation, generation);
                assert!(done.try_recv().is_err());
                assert!(f.registry.held("alice", "acct", session.socket).is_none());
                resident.untouched(&f);
            }
            let pending_link = session.pending_verifications["acct"]
                .cosigned_link
                .clone()
                .unwrap();
            let answer = if case == "replay" {
                Answer::Replay
            } else {
                Answer::OtherKey
            };
            let result =
                complete(&mut session, &mut sent, &mut done, &mut device, answer, id).await;
            assert!(result.probe.as_ref().unwrap().permit.is_err());
            assert!(
                result.candidate.is_err(),
                "COSIGNED completion retains no credential copy"
            );
            session.verification_completed(result).await.unwrap();
            refused(&f, &session, &mut sent, id);
            assert!(!pending_link.is_available());
            assert!(done.try_recv().is_err());
            assert!(f.rejected.load(Ordering::SeqCst) > 0);
            if case == "replay" {
                assert!(device.replayed > 0);
            }
            resident.untouched(&f);
            one_actor(&f).await;
            session.close();

            let (mut fresh, mut sent) = candidate(&f, "alice");
            let mut done = fresh.take_verified();
            fresh.init(init(Some("fresh"))).await.unwrap();
            let result = complete(
                &mut fresh,
                &mut sent,
                &mut done,
                &mut device,
                Answer::Correct,
                Some("fresh"),
            )
            .await;
            assert!(result.probe.as_ref().unwrap().permit.is_ok());
            resident.untouched(&f);
            fresh.verification_completed(result).await.unwrap();
            assert!(Arc::ptr_eq(
                &resident.account,
                &f.registry.held("alice", "acct", fresh.socket).unwrap()
            ));
            assert_eq!(resident.link.socket(), fresh.socket);
            fresh.close();
            resident.untouched(&f);
            one_actor(&f).await;
        }
    }
}

#[tokio::test]
async fn cosigned_two_users_switch_during_deferred_private_reads() {
    let f = fixture_with_auth(true).await;
    let mut device = Device::default();
    let resident = Resident::start(&f, &mut device).await;
    f.gate.forget_permits(f.gate.available_permits());
    let before = f.private_reads.load(Ordering::SeqCst);
    let (mut active, mut a_sent) = candidate(&f, "alice");
    let mut a_done = active.take_verified();
    active.init(init(Some("alice"))).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while f.private_reads.load(Ordering::SeqCst) == before {
            tokio::select! {
                Some(text) = a_sent.recv() => {
                    device.answer(&mut active, serde_json::from_str(&text).unwrap(), Answer::Correct).await;
                }
                _ = tokio::time::sleep(Duration::from_millis(1)) => {},
            }
        }
    }).await.expect("A is deferred inside actual private HTTP");
    let (bob, mut b_sent) = candidate(&f, "bob");
    let mut alice = std::mem::replace(&mut active, bob);
    let mut b_done = active.take_verified();
    active.init(init(Some("bob"))).await.unwrap();
    let generation = active.pending_verifications["acct"].generation;
    f.gate.add_permits(1000);
    let late = complete(
        &mut alice,
        &mut a_sent,
        &mut a_done,
        &mut device,
        Answer::Correct,
        Some("alice"),
    )
    .await;
    active.verification_completed(late).await.unwrap();
    assert_eq!(active.pending_verifications["acct"].generation, generation);
    assert!(f.registry.held("bob", "acct", active.socket).is_none());
    alice.close();
    resident.untouched(&f);
    let result = complete(
        &mut active,
        &mut b_sent,
        &mut b_done,
        &mut device,
        Answer::Correct,
        Some("bob"),
    )
    .await;
    active.verification_completed(result).await.unwrap();
    let bob = f.registry.held("bob", "acct", active.socket).unwrap();
    assert_eq!(bob.user, "bob");
    assert!(!Arc::ptr_eq(&resident.account, &bob));
    resident.untouched(&f);
    active.close();
    one_actor(&f).await;
}

#[tokio::test]
async fn cosigned_test_admission_does_not_start_unavailable_venue_proofs() {
    let mut f = fixture_with_auth(true).await;
    crate::accounts::testing::set_join_admission(Arc::get_mut(&mut f.registry).unwrap(), true);
    let mut device = Device::default();
    let resident = Resident::start(&f, &mut device).await;
    let before = f.private_reads.load(Ordering::SeqCst);
    let (mut session, mut sent) = candidate(&f, "alice");
    let mut request = init(Some("other-venue"));
    // AsterDEX V1 is proved; keep this no-IO control on its excluded wallet shape.
    request.exchange_name = "asterdex".into();
    request.application_id = Some("synthetic-main-wallet".into());
    assert!(crate::delegated::enabled(&request.exchange_name));
    assert!(!crate::delegated::probe::cosigned_ready(&request));
    session.init(request).await.unwrap();
    unattached_after_refusal(
        &f,
        &session,
        &mut sent,
        envelope::with_instance_id(envelope::init_proof_unavailable("acct"), "other-venue"),
    );
    assert_eq!(f.private_reads.load(Ordering::SeqCst), before);
    resident.untouched(&f);
    one_actor(&f).await;
    session.close();
}

#[tokio::test]
async fn shared_admission_keeps_pending_operations_isolated() {
    let f = fixture_with_auth(true).await;
    let mut device = Device::default();
    let resident = Resident::start(&f, &mut device).await;
    for mode in [Some("cosigned"), Some("local"), None] {
        let (mut session, mut sent) = candidate(&f, "alice");
        let mut done = session.take_verified();
        let mut request = init(Some("joining"));
        request.signing_mode = mode.map(str::to_owned);
        session.init(request).await.unwrap();
        assert!(session.pending_verifications.contains_key("acct"));
        assert!(session.joined.is_empty());
        assert!(f.registry.held("alice", "acct", session.socket).is_none());
        for op in [
            "sendSnapshot",
            "callMethod",
            "chaser:start",
            "twap:state",
            "exec",
            "subscribeOHLCV",
        ] {
            session
                .msg(AccountMsg {
                    op: op.into(),
                    account_name: Some("acct".into()),
                    data: json!({"requestId":7,"method":"nuke","args":[]}),
                })
                .await;
            let frame: Value = serde_json::from_str(&sent.try_recv().unwrap()).unwrap();
            if op == "callMethod" {
                assert_eq!(frame["d"]["data"]["result"]["message"], "verifying");
            } else {
                assert_eq!(frame["d"]["data"][0], "verifying");
            }
            assert_eq!(frame["d"]["instanceId"], "joining");
        }
        assert!(session.early.is_empty());
        resident.untouched(&f);
        let result = complete(
            &mut session,
            &mut sent,
            &mut done,
            &mut device,
            Answer::Correct,
            Some("joining"),
        )
        .await;
        resident.untouched(&f);
        session.verification_completed(result).await.unwrap();
        assert!(Arc::ptr_eq(
            &resident.account,
            &session.joined["acct"].account
        ));
        assert_eq!(resident.link.socket(), session.socket);
        session.close();
        resident.untouched(&f);
    }
}

#[tokio::test]
async fn shared_admission_checks_each_device_response() {
    for answer in [Answer::OtherKey, Answer::Replay] {
        let f = fixture_with_auth(true).await;
        let mut device = Device::default();
        let resident = Resident::start(&f, &mut device).await;
        let (mut session, mut sent) = candidate(&f, "alice");
        let mut done = session.take_verified();
        tokio::time::sleep(Duration::from_millis(2)).await;
        session.init(init(None)).await.unwrap();
        assert!(session.pending_verifications.contains_key("acct"));
        let link = session.pending_verifications["acct"]
            .cosigned_link
            .clone()
            .unwrap();
        let result = complete(
            &mut session,
            &mut sent,
            &mut done,
            &mut device,
            answer,
            None,
        )
        .await;
        session.verification_completed(result).await.unwrap();
        refused(&f, &session, &mut sent, None);
        assert!(!link.is_available());
        assert!(f.rejected.load(Ordering::SeqCst) > 0);
        resident.untouched(&f);
        one_actor(&f).await;
        session.close();
    }
}

#[tokio::test]
async fn shared_admission_rechecks_token_before_attachment() {
    let f = fixture_with_auth(true).await;
    let mut device = Device::default();
    let resident = Resident::start(&f, &mut device).await;
    let (mut session, mut sent) = candidate(&f, "alice");
    let mut done = session.take_verified();
    session.init(init(None)).await.unwrap();
    assert!(session.pending_verifications.contains_key("acct"));
    let result = complete(
        &mut session,
        &mut sent,
        &mut done,
        &mut device,
        Answer::Correct,
        None,
    )
    .await;
    session.identity.token = Some(("synthetic-expired".into(), 0));
    session.verification_completed(result).await.unwrap();
    unattached_after_refusal(
        &f,
        &session,
        &mut sent,
        envelope::error(Some("acct"), crate::auth::TOKEN_EXPIRED),
    );
    resident.untouched(&f);
    session.close();
}

#[tokio::test]
async fn shared_admission_retains_the_cosigned_resume_window() {
    let f = fixture_with_auth(true).await;
    let mut device = Device::default();
    let mut resident = Resident::start(&f, &mut device).await;
    let mut previous = resident.session.take().unwrap();
    previous.identity.resumable = true;
    let (from, proof) = (previous.resume_id.clone(), previous.resume_proof.clone());
    previous.close();
    let (mut elapsed, _elapsed_sent) = candidate(&f, "alice");
    elapsed.identity.resumable = true;
    elapsed.identity.resume_from = Some(from.clone());
    elapsed.identity.token = Some(("synthetic-expired".into(), 0));
    elapsed.open().await;
    assert!(elapsed.joined.is_empty());
    assert!(f.registry.held("alice", "acct", elapsed.socket).is_none());
    elapsed.close();
    let (mut resumed, _sent) = candidate(&f, "alice");
    resumed.identity.resumable = true;
    resumed.identity.resume_from = Some(from);
    let mut done = resumed.take_verified();
    resumed.open().await;
    resumed.present_resume_proof(&proof).await;
    assert!(Arc::ptr_eq(
        &resident.account,
        &resumed.joined["acct"].account
    ));
    resumed.init(init(Some("resumed"))).await.unwrap();
    assert!(resumed.pending_verifications.is_empty());
    assert!(done.try_recv().is_err());
    assert_eq!(resident.link.socket(), resumed.socket);
    assert!(Arc::ptr_eq(
        &resident.account,
        &resumed.joined["acct"].account
    ));
    resumed.identity.resumable = false;
    resumed.close();
}

#[tokio::test]
async fn cosigned_resume_needs_the_parking_proof_not_only_the_url_id() {
    let f = fixture_with_auth(true).await;
    let mut device = Device::default();
    let mut resident = Resident::start(&f, &mut device).await;
    let mut previous = resident.session.take().unwrap();
    previous.identity.resumable = true;
    let (from, proof) = (previous.resume_id.clone(), previous.resume_proof.clone());
    previous.close();
    // TEAL-376: the resume id rides the URL. Without the in-band proof, no account is
    // re-held and the signer is not handed to this socket; a fresh init would need a probe.
    for presented in [None, Some("synthetic-wrong-proof")] {
        let (mut thief, mut sent) = candidate(&f, "alice");
        thief.identity.resumable = true;
        thief.identity.resume_from = Some(from.clone());
        thief.open().await;
        assert!(
            sent.try_recv().is_err(),
            "the session frame waits for the first frame"
        );
        match presented {
            Some(wrong) => thief.present_resume_proof(wrong).await,
            None => thief
                .handle(r#"{"t":"perf","d":{"level":1}}"#)
                .await
                .unwrap(),
        }
        let session: Value = serde_json::from_str(&sent.try_recv().unwrap()).unwrap();
        assert_eq!(session["t"], "session");
        assert_eq!(session["d"]["resumed"], false);
        assert!(thief.joined.is_empty());
        assert!(f.registry.held("alice", "acct", thief.socket).is_none());
        assert_ne!(resident.link.socket(), thief.socket);
        thief.init(init(Some("thief"))).await.unwrap();
        assert!(
            thief.pending_verifications.contains_key("acct"),
            "a fresh init proves its key"
        );
        thief.identity.resumable = false;
        thief.close();
    }
    let (mut resumed, _sent) = candidate(&f, "alice");
    resumed.identity.resumable = true;
    resumed.identity.resume_from = Some(from);
    resumed.open().await;
    resumed.present_resume_proof(&proof).await;
    assert!(Arc::ptr_eq(
        &resident.account,
        &resumed.joined["acct"].account
    ));
    assert_eq!(resident.link.socket(), resumed.socket);
    resumed.identity.resumable = false;
    resumed.close();
}

#[tokio::test]
async fn a_user_drain_landing_before_the_proof_frame_resumes_nothing() {
    let f = fixture_with_auth(true).await;
    let mut device = Device::default();
    let mut resident = Resident::start(&f, &mut device).await;
    let mut previous = resident.session.take().unwrap();
    previous.identity.resumable = true;
    let (from, proof) = (previous.resume_id.clone(), previous.resume_proof.clone());
    previous.close();
    let (mut resumed, mut sent) = candidate(&f, "alice");
    resumed.identity.resumable = true;
    resumed.identity.resume_from = Some(from);
    resumed.open().await;
    // The resume now waits a client round trip for its proof; a move decided meanwhile wins.
    f.registry
        .start_user_drain("alice", crate::user_drain::DEFAULT_CAP_MS);
    assert!(resumed.draining_closed());
    resumed.present_resume_proof(&proof).await;
    let session: Value = serde_json::from_str(&sent.try_recv().unwrap()).unwrap();
    assert_eq!(session["d"]["resumed"], false);
    assert!(resumed.joined.is_empty());
    assert_ne!(resident.link.socket(), resumed.socket);
    resumed.identity.resumable = false;
    resumed.close();
}

#[tokio::test]
async fn a_live_session_is_taken_over_only_with_its_in_band_proof() {
    let f = fixture_with_auth(true).await;
    let (mut live, _live_sent) = candidate(&f, "alice");
    live.identity.resumable = true;
    live.open().await;
    let (from, proof, taken_over) = (
        live.resume_id.clone(),
        live.resume_proof.clone(),
        live.taken_over(),
    );
    for presented in [None, Some("synthetic-wrong-proof")] {
        let (mut thief, _sent) = candidate(&f, "alice");
        thief.identity.resumable = true;
        thief.identity.resume_from = Some(from.clone());
        thief.open().await;
        match presented {
            Some(wrong) => thief.present_resume_proof(wrong).await,
            None => thief
                .handle(r#"{"t":"perf","d":{"level":1}}"#)
                .await
                .unwrap(),
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(20), taken_over.notified())
                .await
                .is_err(),
            "the URL id alone never closes a live socket (TEAL-376)"
        );
        thief.identity.resumable = false;
        thief.close();
    }
    // The live socket's loop, as http.rs runs it: it closes when told it was taken over.
    let closer = tokio::spawn(async move {
        taken_over.notified().await;
        live.close();
    });
    let (mut resumed, _sent) = candidate(&f, "alice");
    resumed.identity.resumable = true;
    resumed.identity.resume_from = Some(from);
    resumed.open().await;
    resumed.present_resume_proof(&proof).await;
    tokio::time::timeout(Duration::from_secs(5), closer)
        .await
        .expect("the proof takes the live session over")
        .unwrap();
    resumed.identity.resumable = false;
    resumed.close();
}

#[tokio::test]
async fn shared_admission_dispose_retires_queued_signing_output() {
    let f = fixture_with_auth(true).await;
    let mut device = Device::default();
    let resident = Resident::start(&f, &mut device).await;
    let (mut session, mut sent) = candidate(&f, "alice");
    let mut done = session.take_verified();
    session.init(init(Some("pending"))).await.unwrap();
    assert!(session.pending_verifications.contains_key("acct"));
    tokio::time::timeout(Duration::from_secs(5), async {
        while sent.queued() == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the probe queued its signing request");
    session
        .handle(r#"{"t":"dispose","d":{"accountName":"acct"}}"#)
        .await
        .unwrap();
    let refusal: Value = serde_json::from_str(&sent.try_recv().unwrap()).unwrap();
    assert_eq!(refusal["d"]["op"], "error");
    assert_eq!(refusal["d"]["instanceId"], "pending");
    assert_eq!(refusal["d"]["data"][1]["reason"], "not-admitted");
    assert!(
        sent.try_recv().is_err(),
        "retired admission output is dropped at dequeue"
    );
    assert!(done.try_recv().is_err());
    resident.untouched(&f);
    one_actor(&f).await;
    session.close();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn shared_admission_delegated_resume_uses_a_pending_init() {
    let f = fixture_with_auth(true).await;
    let (mut resident, _resident_sent) = user_session(f.registry.clone(), "alice");
    let mut ready = resident.take_verified();
    let request = super::super::payload(&mut resident, Some("resident"));
    resident.init(request).await.unwrap();
    super::super::finish(&mut resident, &mut ready).await;
    let account = resident.joined["acct"].account.clone();
    let (from, proof) = (resident.resume_id.clone(), resident.resume_proof.clone());
    resident.close();
    let (mut resumed, mut sent) = candidate(&f, "alice");
    resumed.identity.resumable = true;
    resumed.identity.resume_from = Some(from);
    let mut done = resumed.take_verified();
    resumed.open().await;
    resumed.present_resume_proof(&proof).await;
    assert!(resumed.joined.is_empty());
    assert!(f.registry.held("alice", "acct", resumed.socket).is_none());
    assert!(account.handle.disposal_cause().is_none());
    let session: Value = serde_json::from_str(&sent.try_recv().unwrap()).unwrap();
    assert_eq!(session["t"], "session");
    assert_eq!(session["d"]["resumed"], false);
    assert!(sent.try_recv().is_err());
    let request = super::super::payload(&mut resumed, Some("admitted"));
    resumed.init(request).await.unwrap();
    assert!(resumed.pending_verifications.contains_key("acct"));
    assert!(resumed.joined.is_empty());
    super::super::finish(&mut resumed, &mut done).await;
    assert!(Arc::ptr_eq(&account, &resumed.joined["acct"].account));
    resumed.identity.resumable = false;
    resumed.close();
}

#[tokio::test]
async fn shared_admission_rechecks_token_on_a_matching_init() {
    let f = fixture_with_auth(true).await;
    let mut device = Device::default();
    let mut resident = Resident::start(&f, &mut device).await;
    while resident._sent.try_recv().is_ok() {}
    let session = resident.session.as_mut().unwrap();
    session.identity.token = Some(("synthetic-expired".into(), 0));
    session.init(init(Some("elapsed"))).await.unwrap();
    assert!(session.pending_verifications.is_empty());
    let expected = envelope::with_instance_id(
        envelope::error(Some("acct"), crate::auth::TOKEN_EXPIRED),
        "elapsed",
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let text = resident
                ._sent
                .recv()
                .await
                .expect("resident output remains open");
            if text == expected {
                break;
            }
            // The resident's private startup may still publish after the earlier drain.
            // Other resident output keeps the admitted registration.
            let frame: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(frame["d"]["accountName"], "acct");
            assert_eq!(frame["d"]["instanceId"], "resident");
        }
    })
    .await
    .expect("expired matching init emits its exact refusal");
    assert!(
        resident.session.as_ref().unwrap().joined["acct"]
            .out
            .order_binding(Some("resident"))
    );
    resident.untouched(&f);
}

#[tokio::test]
async fn shared_admission_uses_a_probe_after_the_resume_window() {
    let mut f = fixture_with_auth(true).await;
    Arc::get_mut(&mut f.registry).unwrap().resume_grace = Duration::from_millis(1);
    let mut device = Device::default();
    let mut resident = Resident::start(&f, &mut device).await;
    let mut previous = resident.session.take().unwrap();
    previous.identity.resumable = true;
    let (from, proof) = (previous.resume_id.clone(), previous.resume_proof.clone());
    previous.close();
    tokio::time::timeout(Duration::from_secs(5), async {
        while f.registry.account_count() != 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the previous resume window elapsed");
    let (mut session, _sent) = candidate(&f, "alice");
    session.identity.resumable = true;
    session.identity.resume_from = Some(from);
    session.open().await;
    session.present_resume_proof(&proof).await;
    assert!(session.joined.is_empty());
    session.init(init(Some("fresh"))).await.unwrap();
    assert!(session.pending_verifications.contains_key("acct"));
    assert!(f.registry.held("alice", "acct", session.socket).is_none());
    session.identity.resumable = false;
    session.close();
}

#[path = "cosigned_mode_transitions.rs"]
mod mode_transitions;

#[tokio::test]
async fn init_unverified_native_cosigned_classification_reaches_registration() {
    for (code, transient) in [
        (10003, false),
        (10004, false),
        (10010, false),
        (10006, true),
        (33004, false),
    ] {
        let f = fixture_with_auth(true).await;
        f.code.store(code, Ordering::SeqCst);
        let (mut session, mut sent) = candidate(&f, "alice");
        let mut done = session.take_verified();
        session
            .init(init(Some("metadata-registration")))
            .await
            .unwrap();
        let mut device = Device::default();
        let result = complete(
            &mut session,
            &mut sent,
            &mut done,
            &mut device,
            Answer::Correct,
            Some("metadata-registration"),
        )
        .await;
        session.verification_completed(result).await.unwrap();
        let frame: Value = serde_json::from_str(&sent.try_recv().unwrap()).unwrap();
        let expected: Value = serde_json::from_str(&envelope::with_instance_id(
            envelope::init_unverified(
                "acct",
                transient,
                envelope::InitRefusalReasonClass::from_error(
                    "bybit",
                    private_read_metadata(code as i64).error_kind,
                    Some(code as i64),
                ),
                private_read_metadata(code as i64),
            ),
            "metadata-registration",
        ))
        .unwrap();
        assert_eq!(frame, expected);
        assert_eq!(f.private_writes.load(Ordering::SeqCst), 0);
        assert!(f.private_reads.load(Ordering::SeqCst) > 0);
        assert!(session.joined.is_empty());
        session.close();
    }
}

#[tokio::test]
async fn cosigned_builder_fee_rebuild_leaves_resting_chaser_order_on_the_venue() {
    assert_resting_chaser_survives_fee_rebuild(false, false).await;
}

#[tokio::test]
async fn cosigned_builder_fee_cancelled_started_host_aborts_scope_and_keeps_resting_order() {
    assert_resting_chaser_survives_fee_rebuild(true, false).await;
}

#[tokio::test]
async fn cosigned_builder_fee_failed_successor_join_delivers_stop_notice() {
    assert_resting_chaser_survives_fee_rebuild(false, true).await;
}

async fn start_fee_chase(f: &Fixture, old: &mut Resident, device: &mut Device) {
    old.session.as_mut().unwrap().msg(AccountMsg {
        op: "chaser:start".into(),
        account_name: Some("acct".into()),
        data: json!({"symbol":"BTCUSDT","size":0.001,"side":"buy","maxAttempts":10,"delay":0,"clientId":"fee-chase"}),
    }).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while f.orders.lock().unwrap().is_empty() || old.account.running.counts().0 == 0 {
            tokio::select! {
                Some(text) = old._sent.recv() => {
                    let frame: Value = serde_json::from_str(&text).unwrap();
                    if frame["t"] == "sign-req" {
                        device.answer(old.session.as_mut().unwrap(), frame, Answer::Correct).await;
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(5)) => {}
            }
        }
    })
    .await
    .expect("chaser placed its child at the venue");
    assert_eq!(f.private_writes.load(Ordering::SeqCst), 1);
}

async fn assert_resting_chaser_survives_fee_rebuild(cancel_host: bool, fail_join: bool) {
    let f = fixture_with_resting_orders(true, true).await;
    let mut device = Device::default();
    let mut old = Resident::start(&f, &mut device).await;
    start_fee_chase(&f, &mut old, &mut device).await;

    assert!(
        !old.account
            .running
            .test_scope_child_dropped
            .load(Ordering::Acquire)
    );
    if cancel_host {
        old.account
            .running
            .test_abort_on_fee_disposal
            .store(true, Ordering::Release);
    }

    let (mut joining, mut sent) = candidate(&f, "alice");
    joining.test_fail_account_client = fail_join;
    let _exempt = crate::accounts::BuilderFeeExemptSocket::mark(
        &f.registry,
        joining.socket,
        crate::auth::BuilderFeePolicy::new(true, 1),
    );
    let mut done = joining.take_verified();
    joining.init(init(Some("fee-rebuild"))).await.unwrap();
    let result = complete(
        &mut joining,
        &mut sent,
        &mut done,
        &mut device,
        Answer::Correct,
        Some("fee-rebuild"),
    )
    .await;
    Box::pin(joining.verification_completed(result))
        .await
        .unwrap();
    if fail_join {
        assert!(!joining.joined.contains_key("acct"));
        let notice = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let frame: Value = serde_json::from_str(&sent.recv().await.unwrap()).unwrap();
                if frame["d"]["data"][1]["algo"]["kind"] == "chase" {
                    break frame;
                }
            }
        })
        .await
        .expect("failed successor still receives the rendered stop notice");
        assert_eq!(notice["d"]["instanceId"], "fee-rebuild");
        assert_eq!(notice["d"]["accountName"], "acct");
        assert!(
            notice["d"]["data"][0]
                .as_str()
                .unwrap()
                .contains("builder fee policy changed")
        );
        assert_eq!(f.private_writes.load(Ordering::SeqCst), 1);
        joining.close();
        return;
    }
    let successor = joining.joined["acct"].account.clone();
    assert!(!Arc::ptr_eq(&successor, &old.account));
    assert!(successor.delegated().is_none());
    let mut stopped = false;
    let mut open = false;
    let loaded = tokio::time::timeout(ADMITTED_ACCOUNT_LOAD_TIMEOUT, async {
        loop {
            stopped = old.account.handle.read(|_| ()).await.is_none();
            open = successor
                .handle
                .read(|store| {
                    store.orders().iter().any(|order| {
                        order.id == "loopback-order"
                            && order.status == safe_cex_engine::model::OrderStatus::Open
                    })
                })
                .await
                == Some(true);
            if stopped
                && open
                && old
                    .account
                    .running
                    .test_scope_child_dropped
                    .load(Ordering::Acquire)
            {
                break;
            }
            tokio::select! {
                Some(text) = old._sent.recv() => {
                    let frame: Value = serde_json::from_str(&text).unwrap();
                    if frame["t"] == "sign-req" {
                        device.answer(old.session.as_mut().unwrap(), frame, Answer::Correct).await;
                    }
                }
                Some(text) = sent.recv() => {
                    let frame: Value = serde_json::from_str(&text).unwrap();
                    if frame["t"] == "sign-req" {
                        device.answer(&mut joining, frame, Answer::Correct).await;
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(5)) => {}
            }
        }
    })
    .await;
    assert!(
        loaded.is_ok(),
        "retired actor stopped: {stopped}; successor sees open child: {open}; writes: {}; open-order reads: {}",
        f.private_writes.load(Ordering::SeqCst),
        f.resting_order_reads.load(Ordering::SeqCst)
    );
    assert_eq!(
        f.private_writes.load(Ordering::SeqCst),
        1,
        "no cancel or replacement reached the venue"
    );
    assert!(
        old.account
            .running
            .test_fee_stop_observed_command_fence
            .load(Ordering::Acquire),
        "algo command admission was already closed when stop output was delivered"
    );
    joining.close();
}

// TEAL-825: the stop notice and the resting child in one fee-policy change.
#[tokio::test]
async fn cosigned_builder_fee_rebuild_tells_every_registration_and_keeps_the_resting_order() {
    let f = fixture_with_resting_orders(true, true).await;
    let mut device = Device::default();
    let mut old = Resident::start(&f, &mut device).await;
    old.session.as_mut().unwrap().msg(AccountMsg {
        op: "chaser:start".into(),
        account_name: Some("acct".into()),
        data: json!({"symbol":"BTCUSDT","size":0.001,"side":"buy","maxAttempts":10,"delay":0,"clientId":"fee-chase"}),
    }).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while f.orders.lock().unwrap().is_empty() || old.account.running.counts().0 == 0 {
            tokio::select! {
                Some(text) = old._sent.recv() => {
                    let frame: Value = serde_json::from_str(&text).unwrap();
                    if frame["t"] == "sign-req" {
                        device.answer(old.session.as_mut().unwrap(), frame, Answer::Correct).await;
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(5)) => {}
            }
        }
    })
    .await
    .expect("chaser placed its child at the venue");
    assert_eq!(f.private_writes.load(Ordering::SeqCst), 1);

    let (mut second, mut second_sent) = candidate(&f, "alice");
    let mut done = second.take_verified();
    second.init(init(Some("second"))).await.unwrap();
    let result = complete(
        &mut second,
        &mut second_sent,
        &mut done,
        &mut device,
        Answer::Correct,
        Some("second"),
    )
    .await;
    second.verification_completed(result).await.unwrap();
    assert!(Arc::ptr_eq(&second.joined["acct"].account, &old.account));
    let mut holders = old.account.live_holders_besides(0);
    holders.sort_unstable();
    let mut expected = vec![old.session.as_ref().unwrap().socket, second.socket];
    expected.sort_unstable();
    assert_eq!(
        holders, expected,
        "two live registrations hold the resident"
    );
    assert_eq!(
        old.account.running.counts().0,
        1,
        "the chase is still running"
    );

    let (mut joining, mut sent) = candidate(&f, "alice");
    let _exempt = crate::accounts::BuilderFeeExemptSocket::mark(
        &f.registry,
        joining.socket,
        crate::auth::BuilderFeePolicy::new(true, 1),
    );
    let mut done = joining.take_verified();
    joining.init(init(Some("fee-rebuild"))).await.unwrap();
    let result = complete(
        &mut joining,
        &mut sent,
        &mut done,
        &mut device,
        Answer::Correct,
        Some("fee-rebuild"),
    )
    .await;
    Box::pin(joining.verification_completed(result))
        .await
        .unwrap();
    let successor = joining.joined["acct"].account.clone();
    assert!(!Arc::ptr_eq(&successor, &old.account));

    fn stop_notice(text: &str, told: &mut HashSet<String>) -> Value {
        let frame: Value = serde_json::from_str(text).unwrap();
        if frame["d"]["data"][1]["algo"]["kind"] == "chase" {
            assert!(
                frame["d"]["data"][0]
                    .as_str()
                    .unwrap()
                    .contains("builder fee policy changed")
            );
            assert_eq!(frame["d"]["accountName"], "acct");
            told.insert(frame["d"]["instanceId"].as_str().unwrap().to_owned());
        }
        frame
    }
    let (mut resident_told, mut second_told, mut joining_told) =
        (HashSet::new(), HashSet::new(), HashSet::new());
    let mut open = false;
    let settled = tokio::time::timeout(ADMITTED_ACCOUNT_LOAD_TIMEOUT, async {
        loop {
            open = successor
                .handle
                .read(|store| {
                    store.orders().iter().any(|order| {
                        order.id == "loopback-order"
                            && order.status == safe_cex_engine::model::OrderStatus::Open
                    })
                })
                .await
                == Some(true);
            if open
                && !resident_told.is_empty()
                && !second_told.is_empty()
                && !joining_told.is_empty()
            {
                break;
            }
            tokio::select! {
                Some(text) = old._sent.recv() => {
                    let frame = stop_notice(&text, &mut resident_told);
                    if frame["t"] == "sign-req" {
                        device.answer(old.session.as_mut().unwrap(), frame, Answer::Correct).await;
                    }
                }
                Some(text) = second_sent.recv() => {
                    let frame = stop_notice(&text, &mut second_told);
                    if frame["t"] == "sign-req" {
                        device.answer(&mut second, frame, Answer::Correct).await;
                    }
                }
                Some(text) = sent.recv() => {
                    let frame = stop_notice(&text, &mut joining_told);
                    if frame["t"] == "sign-req" {
                        device.answer(&mut joining, frame, Answer::Correct).await;
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(5)) => {}
            }
        }
    })
    .await;
    assert!(
        settled.is_ok(),
        "successor sees open child: {open}; told resident: {resident_told:?}, second: {second_told:?}, joining: {joining_told:?}"
    );
    assert_eq!(resident_told, HashSet::from(["resident".to_owned()]));
    assert_eq!(second_told, HashSet::from(["second".to_owned()]));
    assert_eq!(joining_told, HashSet::from(["fee-rebuild".to_owned()]));
    assert!(old.account.handle.read(|_| ()).await.is_none());
    assert_eq!(
        f.private_writes.load(Ordering::SeqCst),
        1,
        "no cancel or replacement reached the venue"
    );
    assert!(
        !f.orders.lock().unwrap().is_empty(),
        "the venue still rests the chase's child"
    );
    second.close();
    joining.close();
}

/// Joins `acct` as a fresh COSIGNED session; `resume_from` names the session it resumes.
async fn join_fee_session(
    f: &Fixture,
    device: &mut Device,
    resume_from: Option<(&str, &str)>,
    exempt: Option<bool>,
) -> (
    Session,
    crate::out::Receiver,
    Option<crate::accounts::BuilderFeeExemptSocket>,
) {
    let (mut session, mut sent) = candidate(f, "alice");
    let policy = exempt.map(|exempt| {
        crate::accounts::BuilderFeeExemptSocket::mark(
            &f.registry,
            session.socket,
            crate::auth::BuilderFeePolicy::new(exempt, 1),
        )
    });
    if let Some((from, proof)) = resume_from {
        session.identity.resume_from = Some(from.to_owned());
        session.identity.resumable = true;
        session.open().await;
        session.present_resume_proof(proof).await;
        while sent.try_recv().is_ok() {}
    }
    let mut done = session.take_verified();
    session.init(init(Some("fee-owner"))).await.unwrap();
    // A resumed park attaches its account again without a new proof.
    if session.joined.contains_key("acct") {
        return (session, sent, policy);
    }
    let result = complete(
        &mut session,
        &mut sent,
        &mut done,
        device,
        Answer::Correct,
        Some("fee-owner"),
    )
    .await;
    Box::pin(session.verification_completed(result))
        .await
        .unwrap();
    assert!(session.joined.contains_key("acct"));
    (session, sent, policy)
}

/// Builder-fee stop notices this session receives within `wait`, answering its signatures.
async fn chase_stops(
    session: &mut Session,
    sent: &mut crate::out::Receiver,
    device: &mut Device,
    wait: Duration,
) -> usize {
    let mut stops = 0;
    let _ = tokio::time::timeout(wait, async {
        while let Some(text) = sent.recv().await {
            let frame: Value = serde_json::from_str(&text).unwrap();
            if frame["t"] == "sign-req" {
                device.answer(session, frame, Answer::Correct).await;
            } else if text.contains("builder fee policy changed") {
                stops += 1;
            }
        }
    })
    .await;
    stops
}

#[tokio::test]
async fn cosigned_builder_fee_rebuild_tells_the_parked_owner_its_chase_stop_once() {
    let f = fixture_with_resting_orders(true, true).await;
    let mut device = Device::default();
    let mut old = Resident::start(&f, &mut device).await;
    start_fee_chase(&f, &mut old, &mut device).await;
    let mut parked = old.session.take().unwrap();
    parked.identity.resumable = true;
    let owner = (parked.resume_id.clone(), parked.resume_proof.clone());
    let owner = (owner.0.as_str(), owner.1.as_str());
    parked.close();

    let (mut rebuilt, mut rebuilt_sent, _exempt) =
        join_fee_session(&f, &mut device, None, Some(true)).await;
    assert!(!Arc::ptr_eq(&rebuilt.joined["acct"].account, &old.account));
    tokio::time::timeout(ADMITTED_ACCOUNT_LOAD_TIMEOUT, async {
        while old.account.handle.read(|_| ()).await.is_some() {
            tokio::select! {
                Some(text) = rebuilt_sent.recv() => {
                    let frame: Value = serde_json::from_str(&text).unwrap();
                    if frame["t"] == "sign-req" {
                        device.answer(&mut rebuilt, frame, Answer::Correct).await;
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(5)) => {}
            }
        }
    })
    .await
    .expect("the retired account stopped");

    // The parked owner returns on another socket and is told once; resuming it
    // again, or another page load, is not told again.
    let (mut back, mut back_sent, _) = join_fee_session(&f, &mut device, Some(owner), None).await;
    assert_eq!(
        chase_stops(
            &mut back,
            &mut back_sent,
            &mut device,
            Duration::from_millis(500)
        )
        .await,
        1
    );
    let next = (back.resume_id.clone(), back.resume_proof.clone());
    let next = (next.0.as_str(), next.1.as_str());
    back.close();
    for from in [Some(owner), Some(next), None] {
        let (mut again, mut again_sent, _) = join_fee_session(&f, &mut device, from, None).await;
        assert_eq!(
            chase_stops(
                &mut again,
                &mut again_sent,
                &mut device,
                Duration::from_millis(200)
            )
            .await,
            0,
            "{from:?}"
        );
        again.close();
    }
    assert_eq!(f.private_writes.load(Ordering::SeqCst), 1);
    rebuilt.close();
}

#[tokio::test]
async fn cosigned_builder_fee_rebuild_by_the_parked_owner_itself_tells_it_once() {
    let f = fixture_with_resting_orders(true, true).await;
    let mut device = Device::default();
    let mut old = Resident::start(&f, &mut device).await;
    start_fee_chase(&f, &mut old, &mut device).await;
    let mut parked = old.session.take().unwrap();
    parked.identity.resumable = true;
    let owner = (parked.resume_id.clone(), parked.resume_proof.clone());
    let owner = (owner.0.as_str(), owner.1.as_str());
    parked.close();

    // One device: the session that parked comes back with the changed policy and
    // its own init retires the account. The joining output tells it; its park owes nothing.
    let (mut rebuilt, mut sent, _exempt) =
        join_fee_session(&f, &mut device, Some(owner), Some(true)).await;
    assert!(!Arc::ptr_eq(&rebuilt.joined["acct"].account, &old.account));
    assert_eq!(
        chase_stops(
            &mut rebuilt,
            &mut sent,
            &mut device,
            Duration::from_millis(500)
        )
        .await,
        1
    );
    let next = (rebuilt.resume_id.clone(), rebuilt.resume_proof.clone());
    let next = (next.0.as_str(), next.1.as_str());
    rebuilt.close();
    for from in [owner, next] {
        let (mut again, mut again_sent, _) =
            join_fee_session(&f, &mut device, Some(from), Some(true)).await;
        assert_eq!(
            chase_stops(
                &mut again,
                &mut again_sent,
                &mut device,
                Duration::from_millis(200)
            )
            .await,
            0,
            "{}",
            from.0
        );
        again.close();
    }
}

#[tokio::test]
async fn a_write_queued_on_a_fee_retired_engine_never_reaches_the_venue() {
    let f = fixture_with_resting_orders(true, true).await;
    let mut device = Device::default();
    let mut old = Resident::start(&f, &mut device).await;
    let client = old.session.as_ref().unwrap().joined["acct"].client.id;
    let order =
        json!({"symbol":"BTCUSDT","side":"buy","type":"limit","amount":0.001,"price":50000});
    let queue = |account: &Account, command: u64| {
        let input = json!({"op":"placeOrders","orders":[order.clone()],"command":command});
        assert!(matches!(
            account.handle.input(client, &input.to_string()),
            Ok(true)
        ));
    };
    let drive = async |old: &mut Resident, device: &mut Device, until: &dyn Fn() -> bool| {
        let _ = tokio::time::timeout(Duration::from_secs(2), async {
            while !until() {
                tokio::select! {
                    Some(text) = old._sent.recv() => {
                        let frame: Value = serde_json::from_str(&text).unwrap();
                        if frame["t"] == "sign-req" {
                            device.answer(old.session.as_mut().unwrap(), frame, Answer::Correct).await;
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_millis(5)) => {}
                }
            }
        })
        .await;
    };

    // Control: a write queued on the live engine reaches the venue.
    let before = f.private_writes.load(Ordering::SeqCst);
    queue(&old.account, 1_000_000);
    let writes = f.private_writes.clone();
    drive(&mut old, &mut device, &|| {
        writes.load(Ordering::SeqCst) > before
    })
    .await;
    assert_eq!(f.private_writes.load(Ordering::SeqCst), before + 1);

    // Queued just before a fee rebuild fenced it: the retired engine sends nothing.
    old.account.running.fence_algo_commands();
    queue(&old.account, 1_000_001);
    drive(&mut old, &mut device, &|| false).await;
    assert_eq!(f.private_writes.load(Ordering::SeqCst), before + 1);
}
