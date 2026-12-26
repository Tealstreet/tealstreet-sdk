// AGT-383 slice 1: an account built COSIGNED and upgraded to DELEGATED keeps its browser
// signer, so an explicit Cosigned choice returns it in place and its algos keep running.
use super::*;
use crate::envelope::AccountSigningMode::{Cosigned, Delegated};
use safe_cex_engine::signing::{
    Algorithm, Capability, Identities, Identity, KeyRef, Operation, PayloadPart, ProtectedProvider,
    ProtectedSigner, SignError, SignFuture, SignReceipt, SignRequest, SignResult, Signer,
};
use std::future::Future;
use std::sync::atomic::AtomicUsize;
use std::task::Poll;

/// A synthetic resident key that owns no secret: it counts what it is asked to sign.
/// Protected native storage is Linux-only, so a real resident cannot run everywhere.
struct ResidentKey(Arc<AtomicUsize>);
impl ProtectedSigner for ResidentKey {}
impl Signer for ResidentKey {
    fn immediate(&self) -> bool {
        true
    }
    fn can_sign(&self, key: &KeyRef, algorithm: Algorithm) -> Capability {
        if key.0 == "resident/signing"
            && matches!(
                algorithm,
                Algorithm::HmacSha256 | Algorithm::HmacSha512 | Algorithm::Sha256SecretSuffix
            )
        {
            Capability::Supported
        } else {
            Capability::Unsupported
        }
    }
    fn sign_ready(&self, _: &SignRequest) -> Option<Result<SignResult, SignError>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Some(Err(SignError::Refused))
    }
    fn sign(&self, request: SignRequest) -> SignFuture {
        Box::pin(std::future::ready(self.sign_ready(&request).unwrap()))
    }
}

fn resident_key(signed: Arc<AtomicUsize>) -> Arc<ResidentCopy> {
    ResidentCopy::test_protected_provider(
        ProtectedProvider::new(Arc::new(ResidentKey(signed))).unwrap(),
        Identities {
            primary: Some(Identity::new(
                KeyRef("resident/credential".into()),
                Some(KeyRef("resident/signing".into())),
            )),
            secondary: None,
        },
    )
}

fn init(release: bool) -> InitPayload {
    InitPayload {
        account_name: "synthetic-main".into(),
        exchange_name: "bybit".into(),
        key: "synthetic-key".into(),
        signing_mode: Some("cosigned".into()),
        release_delegated: release.then_some(true),
        ..Default::default()
    }
}

fn delegated_reinit(instance: &str) -> InitPayload {
    InitPayload {
        signing_mode: Some("delegated".into()),
        instance_id: Some(instance.into()),
        ..init(false)
    }
}

fn capture() -> (Outbox, Arc<Mutex<Vec<String>>>) {
    let frames = Arc::new(Mutex::new(Vec::new()));
    let sink = frames.clone();
    (
        Arc::new(move |frame: String| {
            sink.lock().unwrap().push(frame);
            true
        }),
        frames,
    )
}

struct Upgraded {
    account: Arc<Account>,
    inbox: mpsc::UnboundedReceiver<crate::algos::AlgoInput>,
    link: Arc<SignerLink>,
    /// The engine's own (remote) key refs, as the account was built.
    engine_key: KeyRef,
    /// A handle on the resident key, kept to prove it is erased.
    resident: safe_cex_engine::signing::Provider,
    resident_key: KeyRef,
    /// Signatures the resident key was asked for.
    resident_signed: Arc<AtomicUsize>,
    /// The DELEGATED device holding the account on socket 7.
    phone: Arc<Mutex<Vec<String>>>,
}

/// A COSIGNED account with a running TWAP, upgraded in place to DELEGATED by socket 7.
fn upgraded(registry: &Registry) -> Upgraded {
    upgraded_with(registry, false)
}

/// `upgraded`, with a resident Auto SL maintainer listening for departures when asked.
fn upgraded_with(registry: &Registry, resident_auto_stop: bool) -> Upgraded {
    let request = init(false);
    let link = SignerLink::new(7, Arc::new(|_| true));
    let running = Arc::new(crate::algos::Running::new(registry.algos_ended.clone()));
    running.refresh(
        &[],
        &[json!({"id": "running-twap", "status": "running"})],
        1,
    );
    let (mut account, inbox) = testing::account_on(
        testing::HeldLoad {
            placed: Arc::default(),
            load_after_ms: Some(0.),
            ticker: true,
        },
        ("A", &request.account_name, &request.exchange_name),
        Some(link.clone()),
        request.fingerprint(),
        running,
    );
    let remote = prepare(&request, false, Some(link.clone()))
        .unwrap()
        .remote
        .unwrap();
    let options: Value = serde_json::from_str(&remote.options_json).unwrap();
    let identities: Identities = serde_json::from_value(options["signing"].clone()).unwrap();
    let engine_key = identities
        .primary
        .as_ref()
        .unwrap()
        .signing_ref()
        .unwrap()
        .clone();
    let inner = Arc::get_mut(&mut account).unwrap();
    inner.public_only = false;
    inner.resident_auto_stop = resident_auto_stop;
    inner.signing = AccountSigner::new(Some(remote.provider), identities, Some(link.clone()), None);
    testing::bind_identity(&mut account, &request);
    testing::register(registry, &account);
    let (phone_out, phone) = capture();
    account.hold(
        7,
        Live {
            outbox: phone_out.clone(),
            token: None,
        },
    );
    let resident_signed = Arc::new(AtomicUsize::new(0));
    let resident = resident_key(resident_signed.clone());
    let resident_key = resident
        .identities()
        .primary
        .as_ref()
        .unwrap()
        .signing_ref()
        .unwrap()
        .clone();
    let resident_provider = resident.provider();
    assert_eq!(account.signing.upgrade(resident), Ok(true));
    account.confirm_signing_mode(7, &account.name, Delegated, phone_out, Some("phone"));
    phone.lock().unwrap().clear();
    Upgraded {
        account,
        inbox,
        link,
        engine_key,
        resident: resident_provider,
        resident_key,
        resident_signed,
        phone,
    }
}

/// A verified COSIGNED join on socket `holder`, its frames captured.
async fn cosigned_join(
    registry: &Arc<Registry>,
    init: &InitPayload,
    holder: u64,
) -> (
    Result<Arc<Account>, crate::delegated::probe::ProbeRefusal>,
    Arc<Mutex<Vec<String>>>,
) {
    let (outbox, frames) = capture();
    let permit = match registry.probe_permit("A", init) {
        Ok(permit) => permit.verified_fixture(holder),
        Err(refusal) => return (Err(refusal), frames),
    };
    let joined = registry
        .obtain_probed_join(
            "A",
            init,
            holder,
            Some(("synthetic-valid-token".into(), u64::MAX)),
            outbox,
            None,
            permit,
        )
        .await;
    (joined, frames)
}

fn sign_request(key: &KeyRef) -> SignRequest {
    SignRequest {
        receipt: SignReceipt {
            stamp_ms: Some(now_ms() as f64),
            expiry_ms: Some(now_ms() as f64 + 5_000.),
            ..Default::default()
        },
        context: safe_cex_engine::signing::Context {
            venue: "bybit".into(),
            method: "POST".into(),
            path: "/v5/order/create".into(),
            ..Default::default()
        },
        operations: vec![Operation::Sign {
            key: key.clone(),
            algorithm: Algorithm::HmacSha256,
            payload: vec![PayloadPart::Bytes {
                bytes: b"synthetic payload".to_vec(),
            }],
        }],
    }
}

fn mode_released(frames: &Mutex<Vec<String>>) -> bool {
    frames.lock().unwrap().iter().any(|frame| {
        serde_json::from_str::<Value>(frame)
            .is_ok_and(|frame| frame["d"]["data"][1]["reason"] == "mode_released")
    })
}

#[tokio::test]
async fn a_cosigned_choice_returns_an_upgraded_account_in_place_and_its_algos_keep_running() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let mut f = upgraded(&registry);
            let before = f.account.twap_owner.snapshot();
            assert_eq!(
                f.resident.can_sign(&f.resident_key, Algorithm::HmacSha256),
                Capability::Supported
            );

            let (joined, browser) = cosigned_join(&registry, &init(true), 9).await;
            let joined = joined.unwrap();

            assert!(
                Arc::ptr_eq(&joined, &f.account),
                "the same account, not a rebuild"
            );
            assert!(
                joined.delegated().is_none(),
                "the account is Cosigned again"
            );
            assert!(joined.handle.disposal_cause().is_none());
            assert!(
                f.inbox.try_recv().is_err(),
                "the algo host is never told to dispose, cancel or restart"
            );
            assert_eq!(joined.running.counts(), (0, 1), "the running TWAP survives");
            assert_eq!(joined.twap_owner.snapshot(), before);
            assert!(Arc::ptr_eq(
                &registry.accounts.lock().unwrap()
                    [&("A".to_owned(), joined.registry_name().to_owned())],
                &joined
            ));
            assert_eq!(f.link.socket(), 9, "signing follows the joining browser");
            assert!(f.link.is_available());
            assert_eq!(tests::signing_holder(&joined), Some(9));

            // The newest explicit choice still bars a quiet DELEGATED return.
            assert!(registry.delegated_barred("A", &delegated_reinit("phone")));
            assert!(mode_released(&f.phone), "the DELEGATED device is told");
            assert!(
                !registry.holds(&joined, 7),
                "the DELEGATED device no longer holds the Cosigned account"
            );
            assert!(!mode_released(&browser));
            registry.dispose(&joined, Disposal::PageDisposed);
        })
        .await;
}

#[tokio::test]
async fn the_switch_erases_the_resident_key_and_every_later_signature_goes_to_the_browser() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let f = upgraded(&registry);
            let engine = f.account.signing.provider();
            assert!(engine.sign(sign_request(&f.engine_key)).await.is_err());
            assert_eq!(
                f.resident_signed.load(Ordering::SeqCst),
                1,
                "before the switch the resident key signs"
            );

            let (joined, browser) = cosigned_join(&registry, &init(true), 9).await;
            let joined = joined.unwrap();

            assert_eq!(
                f.resident.can_sign(&f.resident_key, Algorithm::HmacSha256),
                Capability::Unsupported,
                "the resident key is erased at the switch, not parked"
            );
            assert!(
                engine.sign_ready(&sign_request(&f.engine_key)).is_none(),
                "nothing answers a signature synchronously: no resident key is left"
            );
            browser.lock().unwrap().clear();
            let work = engine.sign(sign_request(&f.engine_key));
            tokio::pin!(work);
            assert!(
                std::future::poll_fn(|cx| Poll::Ready(work.as_mut().poll(cx)))
                    .await
                    .is_pending(),
                "the browser has not answered yet"
            );
            assert!(
                browser
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|frame| frame.starts_with(r#"{"t":"sign-req""#)),
                "the joining browser is asked to sign"
            );
            assert!(
                !f.phone
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|frame| frame.starts_with(r#"{"t":"sign-req""#)),
                "the DELEGATED device, which cannot sign, is never asked"
            );
            assert_eq!(
                f.resident_signed.load(Ordering::SeqCst),
                1,
                "no signature after the switch reaches the resident key"
            );
            registry.dispose(&joined, Disposal::PageDisposed);
        })
        .await;
}

#[tokio::test]
async fn an_algo_signing_during_the_switch_keeps_the_resident_signer_and_the_switch_is_busy() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let mut f = upgraded(&registry);
            let in_flight = f.account.signing.hold_signing_for_test();

            let (busy, _) = cosigned_join(&registry, &init(true), 9).await;
            let busy = busy.map(|account| account.delegated().is_some());
            assert!(
                matches!(
                    busy,
                    Err(crate::delegated::probe::ProbeRefusal {
                        transient: true,
                        transition: Some(crate::envelope::ModeTransitionRefusal::Busy),
                        ..
                    })
                ),
                "a signature in flight refuses the switch transiently: {busy:?}"
            );
            assert!(
                f.account.delegated().is_some(),
                "one signer finishes the work"
            );
            assert_eq!(
                f.resident.can_sign(&f.resident_key, Algorithm::HmacSha256),
                Capability::Supported
            );
            assert!(!registry.delegated_barred("A", &delegated_reinit("phone")));
            assert!(registry.holds(&f.account, 7));
            assert!(!mode_released(&f.phone));
            assert!(f.inbox.try_recv().is_err());

            drop(in_flight);
            let (joined, _) = cosigned_join(&registry, &init(true), 9).await;
            let joined = joined.unwrap();
            assert!(Arc::ptr_eq(&joined, &f.account));
            assert!(joined.delegated().is_none());
            registry.dispose(&joined, Disposal::PageDisposed);
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn without_the_joining_browser_the_cosigned_resume_window_applies() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let mut f = upgraded(&registry);
            let (joined, _) = cosigned_join(&registry, &init(true), 9).await;
            let joined = joined.unwrap();

            registry.park("browser-resume".into(), "A", vec![(joined.clone(), 9)]);
            assert!(f.link.absent_for().is_some(), "a COSIGNED link suspends");
            tokio::task::yield_now().await;
            tokio::time::advance(Duration::from_secs(59)).await;
            tokio::task::yield_now().await;
            assert!(
                f.inbox.try_recv().is_err(),
                "kept through the resume window"
            );
            tokio::time::advance(Duration::from_secs(2)).await;
            for _ in 0..5 {
                tokio::task::yield_now().await;
            }
            assert!(
                matches!(
                    f.inbox.try_recv(),
                    Ok(crate::algos::AlgoInput::Dispose { .. })
                ),
                "no browser after the window: the algos stop with a recorded reason"
            );
            assert_eq!(
                joined.handle.disposal_cause(),
                Some(DisposalCause::ResumeExpired)
            );
        })
        .await;
}

#[tokio::test]
async fn a_delegated_device_parked_before_the_switch_cannot_resume_onto_the_cosigned_account() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let f = upgraded(&registry);
            registry.park("phone-resume".into(), "A", vec![(f.account.clone(), 7)]);
            let (joined, _) = cosigned_join(&registry, &init(true), 9).await;
            let joined = joined.unwrap();

            let (phone_out, phone_frames) = capture();
            let resumed = registry.resume(
                "phone-resume",
                "A",
                20,
                ("synthetic-valid-token".into(), u64::MAX),
                &|_| phone_out.clone(),
            );
            assert!(
                resumed.is_empty(),
                "the DELEGATED device's park ended at the switch"
            );
            assert!(!registry.holds(&joined, 20));
            assert_eq!(tests::signing_holder(&joined), Some(9));
            assert_eq!(f.link.socket(), 9);
            assert!(phone_frames.lock().unwrap().is_empty());
            registry.dispose(&joined, Disposal::PageDisposed);
        })
        .await;
}

#[tokio::test]
async fn a_detached_delegated_socket_closing_later_parks_nothing_on_the_cosigned_account() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let f = upgraded(&registry);
            let (joined, _) = cosigned_join(&registry, &init(true), 9).await;
            let joined = joined.unwrap();

            // The phone's session still lists the account until its next ping.
            registry.park("phone-resume".into(), "A", vec![(joined.clone(), 7)]);
            assert!(!joined.has_parked_holders());
            let (phone_out, _) = capture();
            let resumed = registry.resume(
                "phone-resume",
                "A",
                21,
                ("synthetic-valid-token".into(), u64::MAX),
                &|_| phone_out.clone(),
            );
            assert!(resumed.is_empty());
            assert_eq!(tests::signing_holder(&joined), Some(9));
            assert_eq!(f.link.socket(), 9);
            registry.dispose(&joined, Disposal::PageDisposed);
        })
        .await;
}

#[tokio::test]
async fn a_cosigned_tab_already_on_the_resident_keeps_its_hold_through_the_switch() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let f = upgraded(&registry);
            let (tab_out, tab) = capture();
            f.account.hold(
                8,
                Live {
                    outbox: tab_out.clone(),
                    token: None,
                },
            );
            f.account
                .confirm_signing_mode(8, &f.account.name, Cosigned, tab_out, Some("tab"));
            let (joined, _) = cosigned_join(&registry, &init(true), 9).await;
            let joined = joined.unwrap();
            assert!(registry.holds(&joined, 8), "a COSIGNED tab is not detached");
            assert!(!mode_released(&tab));
            assert!(
                tab.lock().unwrap().iter().any(|frame| {
                    serde_json::from_str::<Value>(frame).is_ok_and(|frame| {
                        frame["d"]["op"] == "account-signing-mode"
                            && frame["d"]["data"]["actualMode"] == "cosigned"
                    })
                }),
                "a confirmed COSIGNED tab hears the account is Cosigned again"
            );
            registry.dispose(&joined, Disposal::PageDisposed);
        })
        .await;
}

#[tokio::test]
async fn an_account_built_delegated_has_no_browser_signer_and_is_still_released() {
    assert_rebuild_on_release(false).await;
}

#[tokio::test(start_paused = true)]
async fn proved_delegated_release_applies_a_changed_builder_fee_policy() {
    assert_rebuild_on_release(true).await;
}

/// TEAL-831: a fee-changing Cosigned choice builds the successor first, then swaps. Until
/// the COSIGNED successor publishes, the resident stays the registered owner and can sign.
#[tokio::test]
async fn a_fee_changing_release_keeps_the_resident_until_its_successor_publishes() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let mut f = upgraded(&registry);
            let key = ("A".to_owned(), f.account.registry_name().to_owned());
            let _fee_policy =
                BuilderFeeExemptSocket::mark(&registry, 9, BuilderFeePolicy::new(true, 20));
            let join = tokio::task::spawn_local({
                let registry = registry.clone();
                async move { cosigned_join(&registry, &init(true), 9).await }
            });
            let mut in_flight = 0;
            while !join.is_finished() {
                let current = registry.accounts.lock().unwrap().get(&key).cloned();
                let current = current.expect("an owner is registered throughout the handover");
                if Arc::ptr_eq(&current, &f.account) {
                    in_flight += 1;
                    assert!(f.account.handle.disposal_cause().is_none());
                    assert!(f.inbox.try_recv().is_err(), "its algos keep running");
                    assert!(registry.delegated_bar(&key).is_none());
                    assert_eq!(
                        f.resident.can_sign(&f.resident_key, Algorithm::HmacSha256),
                        Capability::Supported,
                        "the resident still signs while the successor builds"
                    );
                }
                tokio::task::yield_now().await;
            }
            assert!(
                in_flight > 0,
                "the resident stayed current during the build"
            );
            let (joined, browser) = join.await.unwrap();
            let joined = joined.unwrap();
            assert!(!Arc::ptr_eq(&joined, &f.account));
            assert!(joined.delegated().is_none());
            assert!(joined.builder_fee_policy.lock().unwrap().exempt);
            assert!(Arc::ptr_eq(
                &registry.accounts.lock().unwrap()[&key],
                &joined
            ));
            assert_eq!(
                f.account.handle.disposal_cause(),
                Some(DisposalCause::Removed)
            );
            assert!(matches!(
                f.inbox.try_recv(),
                Ok(crate::algos::AlgoInput::DisposeKeepingOrders { .. })
            ));
            assert_eq!(
                f.resident.can_sign(&f.resident_key, Algorithm::HmacSha256),
                Capability::Unsupported
            );
            assert!(registry.delegated_barred("A", &delegated_reinit("phone")));
            assert!(mode_released(&f.phone), "the DELEGATED device is told");
            assert!(!mode_released(&browser));
            registry.dispose(&joined, Disposal::PageDisposed);
        })
        .await;
}

/// A successor that fails to build leaves the resident, its key and its algos untouched.
#[tokio::test]
async fn a_fee_changing_release_whose_successor_fails_keeps_the_resident() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let mut f = upgraded(&registry);
            let key = ("A".to_owned(), f.account.registry_name().to_owned());
            let _fee_policy =
                BuilderFeeExemptSocket::mark(&registry, 9, BuilderFeePolicy::new(true, 20));
            let (outbox, _) = capture();
            let request = init(true);
            let permit = registry
                .probe_permit("A", &request)
                .unwrap()
                .verified_fixture(9);
            // Every construction slot busy: the successor's build is refused.
            let _busy: Vec<_> =
                std::iter::from_fn(|| registry.fairness.reserve("A").ok()).collect();
            let joined = registry
                .obtain_probed_join(
                    "A",
                    &request,
                    9,
                    Some(("synthetic-valid-token".into(), u64::MAX)),
                    outbox,
                    None,
                    permit,
                )
                .await;
            assert!(joined.is_err());
            assert!(Arc::ptr_eq(
                &registry.accounts.lock().unwrap()[&key],
                &f.account
            ));
            assert!(f.account.handle.disposal_cause().is_none());
            assert!(f.inbox.try_recv().is_err());
            assert!(registry.delegated_bar(&key).is_none());
            assert!(!mode_released(&f.phone));
            assert_eq!(
                f.resident.can_sign(&f.resident_key, Algorithm::HmacSha256),
                Capability::Supported
            );
            registry.dispose(&f.account, Disposal::PageDisposed);
        })
        .await;
}

#[tokio::test]
async fn delegated_release_keeps_the_builder_fee_watermark_until_successor_publication() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let Upgraded { account, .. } = upgraded(&registry);
            let key = account.registry_name();
            *account.builder_fee_policy.lock().unwrap() = BuilderFeePolicy::new(false, 30);
            let fingerprint = &account.fingerprint;
            let older = registry
                .begin_init_with_policy(
                    "A",
                    key,
                    false,
                    fingerprint,
                    None,
                    BuilderFeePolicy::new(false, 32),
                )
                .unwrap();
            assert!(
                registry
                    .release_delegated(
                        &account,
                        9,
                        Arc::new(|_| true),
                        BuilderFeePolicy::new(false, 20),
                    )
                    .unwrap()
            );
            drop(older);
            let stale = registry.begin_init_with_policy(
                "A",
                key,
                false,
                fingerprint,
                None,
                BuilderFeePolicy::new(true, 31),
            );
            assert_eq!(stale.err().as_deref(), Some(STALE_BUILDER_FEE_POLICY));
            let newer = registry
                .begin_init_with_policy(
                    "A",
                    key,
                    false,
                    fingerprint,
                    None,
                    BuilderFeePolicy::new(true, 40),
                )
                .unwrap();
            drop(newer);
            let stale = registry.begin_init_with_policy(
                "A",
                key,
                false,
                fingerprint,
                None,
                BuilderFeePolicy::new(false, 35),
            );
            assert_eq!(stale.err().as_deref(), Some(STALE_BUILDER_FEE_POLICY));
        })
        .await;
}

#[tokio::test]
async fn in_place_cosigned_return_keeps_the_builder_fee_watermark_after_disposal() {
    assert_in_place_fee_watermark(false).await;
}

#[tokio::test]
async fn in_place_builder_fee_claim_transfers_the_release_watermark() {
    assert_in_place_fee_watermark(true).await;
}

async fn assert_in_place_fee_watermark(claim: bool) {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let fixture = upgraded(&registry);
            let account = &fixture.account;
            let key = account.registry_name();
            *account.builder_fee_policy.lock().unwrap() = BuilderFeePolicy::new(false, 30);
            let _returning =
                BuilderFeeExemptSocket::mark(&registry, 9, BuilderFeePolicy::new(false, 40));
            let pending = registry
                .begin_init_with_policy(
                    "A",
                    key,
                    false,
                    &account.fingerprint,
                    None,
                    BuilderFeePolicy::new(false, 45),
                )
                .unwrap();
            let (returned, _) = cosigned_join(&registry, &init(true), 9).await;
            assert!(Arc::ptr_eq(&returned.unwrap(), account));
            drop(pending);
            if claim {
                let init = InitPayload {
                    claim_delegated: Some(true),
                    ..delegated_reinit("claim")
                };
                let _claiming =
                    BuilderFeeExemptSocket::mark(&registry, 10, BuilderFeePolicy::new(false, 41));
                let permit = registry
                    .probe_permit("A", &init)
                    .unwrap()
                    .verified_fixture(10);
                let claimed = registry
                    .obtain_probed_join(
                        "A",
                        &init,
                        10,
                        Some(("synthetic-valid-token".into(), u64::MAX)),
                        Arc::new(|_| true),
                        Some(DelegatedPair::new(
                            init.key.clone(),
                            "synthetic-secret".into(),
                            None,
                        )),
                        permit,
                    )
                    .await
                    .unwrap();
                assert!(Arc::ptr_eq(&claimed, account));
                assert!(claimed.delegated().is_some());
                assert!(registry.delegated_bar(&("A".into(), key.into())).is_none());
                assert_eq!(
                    *claimed.builder_fee_policy.lock().unwrap(),
                    BuilderFeePolicy::new(false, 45)
                );
                let stale = registry.begin_init_with_policy(
                    "A",
                    key,
                    false,
                    &account.fingerprint,
                    None,
                    BuilderFeePolicy::new(true, 44),
                );
                assert_eq!(stale.err().as_deref(), Some(STALE_BUILDER_FEE_POLICY));
                registry.dispose(account, Disposal::PageDisposed);
                return;
            }
            registry.dispose(account, Disposal::PageDisposed);
            assert_eq!(registry.account_count(), 0);
            let stale = registry.begin_init_with_policy(
                "A",
                key,
                false,
                &account.fingerprint,
                None,
                BuilderFeePolicy::new(true, 44),
            );
            assert_eq!(stale.err().as_deref(), Some(STALE_BUILDER_FEE_POLICY));
        })
        .await;
}

async fn assert_rebuild_on_release(exempt: bool) {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let request = init(false);
            let running = Arc::new(crate::algos::Running::new(registry.algos_ended.clone()));
            let (mut account, mut inbox) = testing::account_on(
                testing::HeldLoad {
                    placed: Arc::default(),
                    load_after_ms: Some(0.),
                    ticker: true,
                },
                ("A", &request.account_name, &request.exchange_name),
                None,
                crate::delegated::fingerprint(&request),
                running,
            );
            let signed = Arc::new(AtomicUsize::new(0));
            let inner = Arc::get_mut(&mut account).unwrap();
            inner.public_only = false;
            inner.signing.set_test_resident(resident_key(signed));
            testing::bind_identity(&mut account, &request);
            testing::register(&registry, &account);
            account.hold(
                7,
                Live {
                    outbox: Arc::new(|_| true),
                    token: None,
                },
            );
            let resident = account.delegated().unwrap().provider();
            let key = KeyRef("resident/signing".into());

            let _fee_policy =
                BuilderFeeExemptSocket::mark(&registry, 9, BuilderFeePolicy::new(exempt, 20));
            let (joined, _) = cosigned_join(&registry, &init(true), 9).await;
            let joined = joined.unwrap();
            assert!(
                !Arc::ptr_eq(&joined, &account),
                "the slice-2 shape is rebuilt, as before AGT-383"
            );
            assert!(joined.delegated().is_none());
            assert_eq!(joined.builder_fee_policy.lock().unwrap().exempt, exempt);
            assert_eq!(
                resident.can_sign(&key, Algorithm::HmacSha256),
                Capability::Unsupported
            );
            let disposition = inbox.try_recv().unwrap();
            if exempt {
                assert!(matches!(
                    disposition,
                    crate::algos::AlgoInput::DisposeKeepingOrders { .. }
                ));
            } else {
                assert!(matches!(
                    disposition,
                    crate::algos::AlgoInput::Dispose { .. }
                ));
            }
            registry.dispose(&joined, Disposal::PageDisposed);
        })
        .await;
}

fn asked_to_sign(frames: &Mutex<Vec<String>>) -> bool {
    frames
        .lock()
        .unwrap()
        .iter()
        .any(|frame| frame.starts_with(r#"{"t":"sign-req""#))
}

/// The signature an algo would request next goes to the joining browser only.
async fn next_signature_reaches_only(
    f: &Upgraded,
    browser: &Mutex<Vec<String>>,
    device: &Mutex<Vec<String>>,
) {
    browser.lock().unwrap().clear();
    let work = f
        .account
        .signing
        .provider()
        .sign(sign_request(&f.engine_key));
    tokio::pin!(work);
    assert!(
        std::future::poll_fn(|cx| Poll::Ready(work.as_mut().poll(cx)))
            .await
            .is_pending()
    );
    assert!(
        asked_to_sign(browser),
        "the joining browser is asked to sign"
    );
    assert!(
        !asked_to_sign(device),
        "the DELEGATED device is never asked"
    );
}

// Review B on #3906 (BLOCK at 134dbd3a): a DELEGATED join whose confirmation was still
// pending at the switch later confirmed, parked and resumed, and took the link.
#[tokio::test]
async fn a_delegated_join_confirming_after_the_switch_is_detached_and_never_signs() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let f = upgraded(&registry);
            let (tablet_out, tablet) = capture();
            assert!(f.account.hold_label(
                12,
                Live {
                    outbox: tablet_out.clone(),
                    token: None,
                },
                &f.account.name,
            ));
            let (joined, browser) = cosigned_join(&registry, &init(true), 9).await;
            let joined = joined.unwrap();
            joined.confirm_signing_mode(
                12,
                &joined.name,
                Delegated,
                tablet_out.clone(),
                Some("tablet"),
            );
            assert!(
                !registry.holds(&joined, 12),
                "the late DELEGATED confirm detaches"
            );
            assert!(mode_released(&tablet), "and tells the device");
            registry.park("tablet-resume".into(), "A", vec![(joined.clone(), 12)]);
            let resumed = registry.resume(
                "tablet-resume",
                "A",
                13,
                ("synthetic-valid-token".into(), u64::MAX),
                &|_| tablet_out.clone(),
            );
            assert!(resumed.is_empty());
            assert_eq!(tests::signing_holder(&joined), Some(9));
            assert_eq!(f.link.socket(), 9);
            next_signature_reaches_only(&f, &browser, &tablet).await;
            registry.dispose(&joined, Disposal::PageDisposed);
        })
        .await;
}

#[tokio::test]
async fn an_unconfirmed_delegated_hold_is_detached_and_told_at_the_switch() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let f = upgraded(&registry);
            let (tablet_out, tablet) = capture();
            assert_eq!(
                f.account.hold_registration(
                    12,
                    tablet_out.clone(),
                    None,
                    &f.account.name,
                    Delegated,
                ),
                HoldOutcome::Held
            );
            let (joined, browser) = cosigned_join(&registry, &init(true), 9).await;
            let joined = joined.unwrap();
            assert!(!registry.holds(&joined, 12), "detached before it confirms");
            assert!(mode_released(&tablet));
            registry.park("tablet-resume".into(), "A", vec![(joined.clone(), 12)]);
            assert!(!joined.has_parked_holders());
            next_signature_reaches_only(&f, &browser, &tablet).await;
            registry.dispose(&joined, Disposal::PageDisposed);
        })
        .await;
}

// The probed DELEGATED join reads the mode, then holds: a switch between the two must
// not let that hold land on the now-COSIGNED account.
#[tokio::test]
async fn a_delegated_hold_committed_after_the_switch_is_refused() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let f = upgraded(&registry);
            let (joined, browser) = cosigned_join(&registry, &init(true), 9).await;
            let joined = joined.unwrap();
            let (tablet_out, tablet) = capture();
            assert_eq!(
                joined.hold_registration(12, tablet_out, None, &joined.name, Delegated),
                HoldOutcome::Released,
                "a DELEGATED hold commits only while the account is DELEGATED"
            );
            assert!(!registry.holds(&joined, 12));
            assert_eq!(tests::signing_holder(&joined), Some(9));
            assert_eq!(f.link.socket(), 9);
            next_signature_reaches_only(&f, &browser, &tablet).await;
            registry.dispose(&joined, Disposal::PageDisposed);
        })
        .await;
}

// `resume_delegated` releases the parked label, then holds: the same window.
#[tokio::test]
async fn a_delegated_resume_completing_after_the_switch_is_refused() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let f = upgraded(&registry);
            registry.park("phone-resume".into(), "A", vec![(f.account.clone(), 7)]);
            let park_holder = registry.parked.lock().unwrap()["phone-resume"].accounts[0].1;
            f.account.release_parked_label(park_holder, &f.account.name);
            let (joined, browser) = cosigned_join(&registry, &init(true), 9).await;
            let joined = joined.unwrap();
            let (phone_out, phone) = capture();
            assert_eq!(
                joined.hold_requested(
                    20,
                    Live {
                        outbox: phone_out,
                        token: Some(("synthetic-valid-token".into(), u64::MAX)),
                    },
                    &joined.name,
                    Some(Delegated),
                ),
                HoldOutcome::Released
            );
            assert!(!registry.holds(&joined, 20));
            assert_eq!(tests::signing_holder(&joined), Some(9));
            assert!(registry.delegated_barred("A", &delegated_reinit("phone")));
            next_signature_reaches_only(&f, &browser, &phone).await;
            registry.dispose(&joined, Disposal::PageDisposed);
        })
        .await;
}

// Review A on #3906: dropping the last owner would also erase the key, so only a second
// owner (a settings predecessor, a transient `delegated()` clone) shows the switch revokes.
#[tokio::test]
async fn the_switch_revokes_the_key_even_while_another_owner_holds_it() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let f = upgraded(&registry);
            let other_owner = f.account.delegated().unwrap();
            let (joined, _) = cosigned_join(&registry, &init(true), 9).await;
            let joined = joined.unwrap();
            assert!(joined.delegated().is_none());
            assert!(
                !other_owner.available(),
                "the switch revokes, not only drops, the key"
            );
            registry.dispose(&joined, Disposal::PageDisposed);
        })
        .await;
}

// Review A on #3906 (056b86ab): a detached DELEGATED socket that rejoins as COSIGNED with
// its own proof is an ordinary holder again; its close must park it like any other.
#[tokio::test]
async fn a_detached_socket_that_rejoins_cosigned_parks_normally_when_it_closes() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let f = upgraded(&registry);
            let (joined, _) = cosigned_join(&registry, &init(true), 9).await;
            let joined = joined.unwrap();
            assert!(!registry.holds(&joined, 7));
            let (rejoined, _) = cosigned_join(&registry, &init(false), 7).await;
            let rejoined = rejoined.unwrap();
            assert!(Arc::ptr_eq(&rejoined, &joined));
            assert_eq!(tests::signing_holder(&joined), Some(7), "newest init signs");

            registry.park("tab-resume".into(), "A", vec![(joined.clone(), 7)]);
            assert!(
                !joined.live_holders_besides(9).contains(&7),
                "the closed socket is no longer a live holder"
            );
            assert!(
                joined.has_parked_holders(),
                "it parks like any COSIGNED holder"
            );
            assert_eq!(
                tests::signing_holder(&joined),
                Some(9),
                "signing hands over to the live browser"
            );
            assert_eq!(f.link.socket(), 9);
            registry.dispose(&joined, Disposal::PageDisposed);
        })
        .await;
}

// CodeRabbit on #3906 (9ceded33): the joining socket's own other DELEGATED label must not
// survive the switch just because it shares the joiner's socket.
#[tokio::test]
async fn the_joining_sockets_other_delegated_label_is_detached_and_told() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let f = upgraded(&registry);
            let (alias_out, alias) = capture();
            assert_eq!(
                f.account
                    .hold_registration(9, alias_out.clone(), None, "alias-d", Delegated),
                HoldOutcome::Held
            );
            f.account
                .confirm_signing_mode(9, "alias-d", Delegated, alias_out, Some("alias-d"));
            let (joined, _) = cosigned_join(&registry, &init(true), 9).await;
            let joined = joined.unwrap();
            assert_eq!(joined.labels(9), vec![joined.name.clone()]);
            assert!(mode_released(&alias), "the sibling DELEGATED label is told");
            assert!(!registry.holds_label(&joined, 9, "alias-d"));
            assert!(registry.holds_label(&joined, 9, &joined.name));
            assert!(
                !joined
                    .holders
                    .lock()
                    .unwrap()
                    .delegated_holds
                    .contains(&(9, "alias-d".into()))
            );
            registry.dispose(&joined, Disposal::PageDisposed);
        })
        .await;
}

// CodeRabbit on #3906 (outside the diff): a socket keeping a COSIGNED alias must not keep
// command authority for its detached DELEGATED alias on the now-COSIGNED account.
#[tokio::test]
async fn a_detached_delegated_alias_loses_authority_while_its_socket_keeps_another() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let f = upgraded(&registry);
            let (alias_out, _) = capture();
            assert_eq!(
                f.account
                    .hold_registration(8, alias_out.clone(), None, "alias-d", Delegated),
                HoldOutcome::Held
            );
            assert_eq!(
                f.account
                    .hold_registration(8, alias_out, None, &f.account.name, Cosigned),
                HoldOutcome::Held
            );
            let (joined, _) = cosigned_join(&registry, &init(true), 9).await;
            let joined = joined.unwrap();
            assert!(
                registry.holds(&joined, 8),
                "the COSIGNED alias keeps the socket"
            );
            assert!(registry.holds_label(&joined, 8, &joined.name));
            assert!(
                !registry.holds_label(&joined, 8, "alias-d"),
                "the detached DELEGATED alias has no authority on the COSIGNED account"
            );
            registry.dispose(&joined, Disposal::PageDisposed);
        })
        .await;
}

// CodeRabbit on #3906 (outside the diff): a DELEGATED holder's close decided "last holder,
// dispose" before an in-place return; the dispose must not tear down the returned account.
#[tokio::test]
async fn a_delegated_dispose_decided_before_the_switch_spares_the_returned_account() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let mut f = upgraded(&registry);
            let (joined, _) = cosigned_join(&registry, &init(true), 9).await;
            let joined = joined.unwrap();
            // The stale AGT-79 decision's disposal, reaching the accounts lock after the return.
            registry.dispose_departed_delegated(&joined, Disposal::PageDisposed);
            assert!(
                registry.holds(&joined, 9),
                "the joining browser still holds it"
            );
            assert!(joined.handle.disposal_cause().is_none());
            assert!(f.inbox.try_recv().is_err(), "its algos keep running");
            assert!(Arc::ptr_eq(
                &registry.accounts.lock().unwrap()
                    [&("A".to_owned(), joined.registry_name().to_owned())],
                &joined
            ));
            registry.dispose(&joined, Disposal::PageDisposed);
        })
        .await;
}

#[tokio::test]
async fn a_delegated_dispose_with_no_return_still_stops_the_account() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let mut f = upgraded(&registry);
            registry.dispose_departed_delegated(&f.account, Disposal::PageDisposed);
            assert!(matches!(
                f.inbox.try_recv(),
                Ok(crate::algos::AlgoInput::Dispose { .. })
            ));
            assert!(
                f.account
                    .delegated()
                    .unwrap()
                    .provider()
                    .can_sign(&f.resident_key, Algorithm::HmacSha256)
                    == Capability::Unsupported
            );
        })
        .await;
}

// CodeRabbit on #3906: a refused hold reports the decision it took under the lock.
#[tokio::test]
async fn a_hold_on_a_stopped_delegated_account_is_refused_not_released() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let f = upgraded(&registry);
            f.account.holders.lock().unwrap().disposed = true;
            let (out, _) = capture();
            assert_eq!(
                f.account
                    .hold_registration(12, out, None, &f.account.name, Delegated),
                HoldOutcome::Refused
            );
            f.account.holders.lock().unwrap().disposed = false;
            registry.dispose(&f.account, Disposal::PageDisposed);
        })
        .await;
}

// CodeRabbit on #3906: a DELEGATED confirm that did not commit says so, so a resume
// reports no key status and replays nothing for an account it no longer holds.
#[tokio::test]
async fn a_delegated_confirm_after_the_switch_reports_it_did_not_commit() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let f = upgraded(&registry);
            let (tablet_out, _) = capture();
            assert!(f.account.hold_label(
                12,
                Live {
                    outbox: tablet_out.clone(),
                    token: None,
                },
                &f.account.name,
            ));
            let (joined, browser_out) = cosigned_join(&registry, &init(true), 9).await;
            let joined = joined.unwrap();
            assert!(!joined.confirm_signing_mode(12, &joined.name, Delegated, tablet_out, None));
            let (out, _) = capture();
            assert!(joined.confirm_signing_mode(9, &joined.name, Cosigned, out, None));
            drop(browser_out);
            registry.dispose(&joined, Disposal::PageDisposed);
        })
        .await;
}

// CodeRabbit on #3906: `claimDelegated` exempts only a fresh verified claim from the bar,
// never a resume, which carries no possession proof.
#[tokio::test]
async fn a_barred_resume_carrying_claim_delegated_is_still_told_mode_released() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let resume = InitPayload {
                resume: Some(true),
                claim_delegated: Some(true),
                resume_proof: Some("synthetic-proof".into()),
                ..delegated_reinit("phone")
            };
            registry.bar_for_test("A", &resume);
            let (out, mut sent, _) = crate::out::Out::channel(64);
            let mut session = crate::session::Session::new(
                registry.clone(),
                Arc::new(crate::state::Metrics::default()),
                crate::session::Identity {
                    user: Some("A".into()),
                    chat_handle: None,
                    token: Some(("synthetic-valid-token".into(), u64::MAX / 1000)),
                    resume_from: Some("phone-resume".into()),
                    resumable: true,
                    builder_fee_policy: Default::default(),
                    blofin_broker_id: None,
                },
                out,
            );
            // `resume`, `claimDelegated` and `resumeProof` are connection-local: never
            // serialized from `InitPayload`, so the wire frame carries them explicitly.
            let mut frame = json!(resume);
            frame["resume"] = json!(true);
            frame["claimDelegated"] = json!(true);
            frame["resumeProof"] = json!("synthetic-proof");
            session
                .handle(&json!({"t": "init", "d": frame}).to_string())
                .await
                .unwrap();
            let mut reasons = Vec::new();
            while let Ok(frame) = sent.try_recv() {
                let frame: Value = serde_json::from_str(&frame).unwrap();
                reasons.push(frame["d"]["data"][1]["reason"].clone());
            }
            assert_eq!(
                reasons,
                vec![json!("mode_released")],
                "a barred resume is permanent, claim or not"
            );
        })
        .await;
}

// Review A on #3906 (8ea1160a): a DELEGATED resume whose token expires during
// `join().await` does not confirm. Dropping only the join left its hold live forever, so
// the last-holder retention clock never armed and the key outlived its retention bound.
#[tokio::test]
async fn a_delegated_resume_whose_token_expires_mid_join_releases_its_hold_and_arms_retention() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let f = upgraded(&registry);
            registry.park("phone-resume".into(), "A", vec![(f.account.clone(), 7)]);
            registry.bind_resume_proof("phone-resume", "synthetic-proof");
            let (out, _sent, _) = crate::out::Out::channel(256);
            let mut session = crate::session::Session::new(
                registry.clone(),
                Arc::new(crate::state::Metrics::default()),
                crate::session::Identity {
                    user: Some("A".into()),
                    chat_handle: None,
                    token: Some(("synthetic-valid-token".into(), u64::MAX / 1000)),
                    resume_from: Some("phone-resume".into()),
                    resumable: true,
                    builder_fee_policy: Default::default(),
                    blofin_broker_id: None,
                },
                out,
            );
            session.open().await;
            session.present_resume_proof("synthetic-proof").await;
            let socket = session.socket;
            // The token lapses once the resume holds the account, while it awaits the join.
            let account = f.account.clone();
            let lapsed = tokio::task::spawn_local(async move {
                loop {
                    {
                        let mut holders = account.holders.lock().unwrap();
                        if let Some(Some(live)) = holders
                            .labels
                            .get_mut(&socket)
                            .and_then(|labels| labels.get_mut(&account.name))
                        {
                            live.token = Some(("synthetic-valid-token".into(), 1));
                            break;
                        }
                    }
                    tokio::task::yield_now().await;
                }
            });
            let mut frame = json!(delegated_reinit("phone"));
            frame["resume"] = json!(true);
            frame["resumeProof"] = json!("synthetic-proof");
            session
                .handle(&json!({"t": "init", "d": frame}).to_string())
                .await
                .unwrap();
            assert!(
                lapsed.is_finished(),
                "the resume held the account and its token lapsed"
            );
            assert!(
                !registry.holds(&f.account, socket),
                "the unconfirmed resume leaves no hold behind"
            );
            assert!(
                f.account.holders.lock().unwrap().retention.is_some(),
                "the last DELEGATED holder gone arms the retention clock"
            );
            assert!(
                f.account.delegated().is_some(),
                "retention keeps the key until its deadline"
            );
            registry.dispose(&f.account, Disposal::PageDisposed);
        })
        .await;
}

// Review B on #3906 (8ea1160a): a hard stop between obtain's hold and the session's own
// `hold_registration` returned Refused and dropped the join, but left obtain's hold live,
// so the stopped account was never evicted by its last holder leaving.
#[tokio::test]
async fn a_refused_post_join_hold_releases_obtains_hold_and_the_stopped_account_is_evicted() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let f = upgraded(&registry);
            let (out, mut sent, _) = crate::out::Out::channel(64);
            let mut session = crate::session::Session::new(
                registry.clone(),
                Arc::new(crate::state::Metrics::default()),
                crate::session::Identity {
                    user: Some("A".into()),
                    chat_handle: None,
                    token: Some(("synthetic-valid-token".into(), u64::MAX / 1000)),
                    resume_from: None,
                    resumable: true,
                    builder_fee_policy: Default::default(),
                    blofin_broker_id: None,
                },
                out,
            );
            let name = f.account.name.clone();
            let out = session.out_for_test(&name);
            // Obtain's hold for this socket, then the phone leaves: this join is the last.
            assert_eq!(
                f.account.hold_registration(
                    session.socket,
                    out.outbox(),
                    None,
                    &name,
                    Delegated
                ),
                HoldOutcome::Held
            );
            registry.release(&f.account, 7, Disposal::SocketClosed);
            // A hard stop (as proxy-token expiry makes) keeps live holders for final notices.
            registry.stop(&f.account, "proxy-token-expired", None, DisposalCause::Stopped, None);
            assert!(registry.holds(&f.account, session.socket));

            assert!(!session.commit_join_hold(&f.account, &out, &name, Delegated));
            assert!(
                !registry.holds(&f.account, session.socket),
                "the refused join releases obtain's hold"
            );
            assert!(
                registry.accounts.lock().unwrap().get(&(
                    "A".to_owned(),
                    f.account.registry_name().to_owned()
                )).is_none(),
                "its last holder gone, the stopped account is evicted (a stopped account never re-arms retention)"
            );
            let mut refusals = Vec::new();
            while let Ok(frame) = sent.try_recv() {
                let frame: Value = serde_json::from_str(&frame).unwrap();
                refusals.push(frame["d"]["data"].clone());
            }
            assert!(
                refusals.iter().any(|data| data == &json!(["account stopped", {"reason":"unknown"}])),
                "the refusal includes its recorded stop reason: {refusals:?}"
            );
        })
        .await;
}

fn signing_modes(frames: &Mutex<Vec<String>>) -> Vec<Value> {
    frames
        .lock()
        .unwrap()
        .iter()
        .filter_map(|frame| serde_json::from_str::<Value>(frame).ok())
        .filter(|frame| frame["d"]["op"] == "account-signing-mode")
        .map(|frame| frame["d"]["data"].clone())
        .collect()
}

/// TEAL-26: before a Cosigned choice, a page must know whether that choice keeps the
/// account's algos running. A Delegated confirmation says so; a Cosigned one has nothing to say.
#[tokio::test]
async fn a_delegated_confirmation_says_whether_a_cosigned_choice_returns_the_account_in_place() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let f = upgraded(&registry);
            let (out, frames) = capture();
            f.account.confirm_signing_mode(
                7,
                &f.account.name,
                Delegated,
                out.clone(),
                Some("phone"),
            );
            assert_eq!(
                signing_modes(&frames),
                vec![
                    json!({"version":1,"requestedMode":"delegated","actualMode":"delegated",
                    "attached":true,"reason":"requested","returnsInPlace":true,
                    "accountDigest":f.account.notify_scope().account_digest})
                ]
            );

            // A COSIGNED tab already on the resident hears the same answer.
            let (tab_out, tab) = capture();
            f.account.hold(
                8,
                Live {
                    outbox: tab_out.clone(),
                    token: None,
                },
            );
            f.account
                .confirm_signing_mode(8, &f.account.name, Cosigned, tab_out, Some("tab"));
            assert_eq!(signing_modes(&tab)[0]["returnsInPlace"], true);
            tab.lock().unwrap().clear();

            let (joined, _) = cosigned_join(&registry, &init(true), 9).await;
            let joined = joined.unwrap();
            assert!(Arc::ptr_eq(&joined, &f.account));
            let after = signing_modes(&tab);
            assert!(!after.is_empty());
            assert!(
                after.iter().all(|data| data["actualMode"] == "cosigned"
                    && data.get("returnsInPlace").is_none()
                    && data["accountDigest"] == joined.notify_scope().account_digest),
                "a Cosigned confirmation carries no returnsInPlace: {after:?}"
            );
            registry.dispose(&joined, Disposal::PageDisposed);
        })
        .await;
}

#[tokio::test]
async fn an_account_built_delegated_says_a_cosigned_choice_does_not_return_it_in_place() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let request = init(false);
            let running = Arc::new(crate::algos::Running::new(registry.algos_ended.clone()));
            let (mut account, _inbox) = testing::account_on(
                testing::HeldLoad {
                    placed: Arc::default(),
                    load_after_ms: Some(0.),
                    ticker: true,
                },
                ("A", &request.account_name, &request.exchange_name),
                None,
                crate::delegated::fingerprint(&request),
                running,
            );
            let inner = Arc::get_mut(&mut account).unwrap();
            inner.public_only = false;
            inner
                .signing
                .set_test_resident(resident_key(Arc::new(AtomicUsize::new(0))));
            testing::bind_identity(&mut account, &request);
            testing::register(&registry, &account);
            let (out, frames) = capture();
            account.hold(
                7,
                Live {
                    outbox: out.clone(),
                    token: None,
                },
            );
            account.confirm_signing_mode(7, &account.name, Delegated, out, Some("phone"));
            assert_eq!(
                signing_modes(&frames),
                vec![
                    json!({"version":1,"requestedMode":"delegated","actualMode":"delegated",
                    "attached":true,"reason":"requested","returnsInPlace":false,
                    "accountDigest":account.notify_scope().account_digest})
                ]
            );
            registry.dispose(&account, Disposal::PageDisposed);
        })
        .await;
}

fn in_place_only() -> InitPayload {
    InitPayload {
        release_in_place_only: Some(true),
        ..init(true)
    }
}

/// TEAL-26: the page told the user these algos keep running. If the resident it meets would be
/// released and stopped instead (it was replaced by one built DELEGATED), nothing changes.
#[tokio::test]
async fn an_in_place_only_release_refuses_a_resident_that_would_stop_its_algos() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let request = init(false);
            let running = Arc::new(crate::algos::Running::new(registry.algos_ended.clone()));
            let (mut account, mut inbox) = testing::account_on(
                testing::HeldLoad {
                    placed: Arc::default(),
                    load_after_ms: Some(0.),
                    ticker: true,
                },
                ("A", &request.account_name, &request.exchange_name),
                None,
                crate::delegated::fingerprint(&request),
                running,
            );
            let inner = Arc::get_mut(&mut account).unwrap();
            inner.public_only = false;
            inner
                .signing
                .set_test_resident(resident_key(Arc::new(AtomicUsize::new(0))));
            testing::bind_identity(&mut account, &request);
            testing::register(&registry, &account);
            account.hold(
                7,
                Live {
                    outbox: Arc::new(|_| true),
                    token: None,
                },
            );
            let resident = account.delegated().unwrap().provider();
            let key = KeyRef("resident/signing".into());

            let (refused, _) = cosigned_join(&registry, &in_place_only(), 9).await;
            let refused = refused.map(|account| account.delegated().is_some());
            assert!(
                matches!(
                    refused,
                    Err(crate::delegated::probe::ProbeRefusal {
                        transient: true,
                        transition: Some(crate::envelope::ModeTransitionRefusal::Changed),
                        ..
                    })
                ),
                "an in-place-only release never stops a DELEGATED-built resident: {refused:?}"
            );
            assert!(account.delegated().is_some());
            assert_eq!(
                resident.can_sign(&key, Algorithm::HmacSha256),
                Capability::Supported
            );
            assert!(!registry.delegated_barred("A", &delegated_reinit("phone")));
            assert!(registry.holds(&account, 7));
            assert!(inbox.try_recv().is_err(), "its algos are not disposed");
            registry.dispose(&account, Disposal::PageDisposed);
        })
        .await;
}

#[tokio::test]
async fn an_in_place_only_release_still_returns_an_upgraded_account_in_place() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let mut f = upgraded(&registry);
            let (joined, _) = cosigned_join(&registry, &in_place_only(), 9).await;
            let joined = joined.unwrap();
            assert!(Arc::ptr_eq(&joined, &f.account));
            assert!(joined.delegated().is_none());
            assert!(f.inbox.try_recv().is_err(), "its algos keep running");
            registry.dispose(&joined, Disposal::PageDisposed);
        })
        .await;
}

// #4501 review: the referral ask holds the switch to the browser off while it is awaited. A feed
// rejoin ends that wait unknown while the engine may still hold the ask, so it was sent under
// the resident's authority: the switch that follows ends it, and nothing of it is signed after.
#[tokio::test]
async fn a_referral_ask_cut_short_by_a_rejoin_ends_with_the_resident() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let f = upgraded(&registry);
            f.account.running.set_resident_signer(
                resident_holder(&f.account.signing),
                resident_authority(&f.account.signing),
            );
            let port = std::rc::Rc::new(crate::algos::Port::on(&f.account));
            let asking = port.clone();
            let ask =
                tokio::task::spawn_local(async move { crate::algos::ask_referrer(&asking).await });
            while !port.is_waiting() {
                tokio::task::yield_now().await;
            }
            assert!(
                matches!(
                    f.account.signing.return_to_browser(9, Arc::new(|_| true)),
                    Err(crate::envelope::ModeTransitionRefusal::Busy)
                ),
                "the switch waits while the ask is awaited"
            );

            port.interrupt_pending();
            let answer = ask.await.unwrap().expect("asked while the resident signs");
            assert_eq!(
                answer.unwrap_err().outcome,
                Some(safe_cex_engine::Outcome::Unknown)
            );
            let sent_under = port.dispatched_authorities();
            let [authority] = sent_under.as_slice() else {
                panic!(
                    "the ask carries the resident's authority: {}",
                    sent_under.len()
                );
            };
            assert!(authority().is_some(), "still the resident's");

            let (joined, _browser) = cosigned_join(&registry, &init(true), 9).await;
            let joined = joined.unwrap();
            assert!(Arc::ptr_eq(&joined, &f.account), "returned in place");
            assert!(
                authority().is_none(),
                "the ask the engine may still hold signs and sends nothing"
            );
            assert!(
                crate::algos::ask_referrer(&port).await.is_none(),
                "never asked while the browser signs"
            );
            registry.dispose(&joined, Disposal::PageDisposed);
        })
        .await;
}

// #4501 x #4428: an alert's order arriving while the referral ask holds the switch off goes out
// under the resident, as a hand-placed one would, since the account is still Delegated; once the
// switch lands, an alert's next leg may not start and its authority sends nothing (not sent).
#[tokio::test]
async fn an_alert_order_during_the_referral_wait_is_the_residents_and_after_the_switch_not_sent() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let f = upgraded(&registry);
            f.account.running.set_resident_signer(
                resident_holder(&f.account.signing),
                resident_authority(&f.account.signing),
            );
            let port = std::rc::Rc::new(crate::algos::Port::on(&f.account));
            let asking = port.clone();
            let ask =
                tokio::task::spawn_local(async move { crate::algos::ask_referrer(&asking).await });
            while !port.is_waiting() {
                tokio::task::yield_now().await;
            }
            let (may_start, authority) = f.account.automation_gates(now_ms() + 60_000);
            let authority = authority.expect("the venue fences its writes");
            assert!(may_start(), "the account is still Delegated");
            let guard = authority().expect("the alert's leg goes out under the resident");
            drop(guard);
            assert!(
                matches!(
                    f.account.signing.return_to_browser(9, Arc::new(|_| true)),
                    Err(crate::envelope::ModeTransitionRefusal::Busy)
                ),
                "the switch still waits for the referral ask"
            );

            port.interrupt_pending();
            ask.await
                .unwrap()
                .expect("asked while the resident signs")
                .unwrap_err();
            let (joined, _browser) = cosigned_join(&registry, &init(true), 9).await;
            let joined = joined.unwrap();
            assert!(Arc::ptr_eq(&joined, &f.account), "returned in place");
            assert!(!may_start(), "an alert's next leg is refused not sent");
            assert!(
                authority().is_none(),
                "and one already queued sends nothing"
            );
            let (may_start, authority) = joined.automation_gates(now_ms() + 60_000);
            assert!(!may_start() && authority.and_then(|authority| authority()).is_none());
            registry.dispose(&joined, Disposal::PageDisposed);
        })
        .await;
}

// TEAL-872: a resident's command signs and sends only under the authority it was admitted
// with, which the engine reads before each signature and IO handoff.
#[tokio::test]
async fn a_resident_authority_ends_when_the_account_returns_to_the_browser() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let f = upgraded(&registry);
            let authority = f.account.signing.resident_authority().unwrap();
            assert!(
                authority().is_some(),
                "the resident key signs for the account"
            );

            let (joined, _browser) = cosigned_join(&registry, &init(true), 9).await;
            let joined = joined.unwrap();

            assert!(
                authority().is_none(),
                "a command admitted before the switch signs nothing"
            );
            assert!(
                joined.signing.resident_authority().is_none(),
                "no resident authority is issued once the browser signs"
            );
            registry.dispose(&joined, Disposal::PageDisposed);
        })
        .await;
}

#[tokio::test]
async fn a_resident_authority_ends_when_the_resident_key_is_erased() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let f = upgraded(&registry);
            let authority = f.account.signing.resident_authority().unwrap();
            f.account.delegated().unwrap().revoke();
            assert!(authority().is_none(), "an erased key authorizes nothing");
            registry.dispose(&f.account, Disposal::PageDisposed);
        })
        .await;
}

// TEAL-872 (Codex r1 2): a guard of the resident's authority is a signing lease, so a return to
// the browser refuses Busy while one is held and the key cannot be revoked between the engine's
// check and its use; once it drops the return revokes the key and the authority ends.
#[tokio::test]
async fn a_held_resident_guard_holds_a_return_to_the_browser_off() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let f = upgraded(&registry);
            let authority = f.account.signing.resident_authority().unwrap();
            let guard = authority().expect("the resident signs");
            assert!(
                matches!(
                    f.account.signing.return_to_browser(9, Arc::new(|_| true)),
                    Err(crate::envelope::ModeTransitionRefusal::Busy)
                ),
                "a held guard holds the return off"
            );
            assert!(authority().is_some(), "still the resident's");
            drop(guard);

            let (joined, _browser) = cosigned_join(&registry, &init(true), 9).await;
            let joined = joined.unwrap();
            assert!(Arc::ptr_eq(&joined, &f.account), "returned in place");
            assert!(authority().is_none());
            registry.dispose(&joined, Disposal::PageDisposed);
        })
        .await;
}

// Claude r2 N11: a return to COSIGNED in place erases the resident key, so nothing can hold it
// for a resident write afterwards, though the account stays published.
#[tokio::test]
async fn nothing_holds_the_resident_key_after_a_cosigned_return() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let f = upgraded(&registry);
            assert!(
                f.account.signing.hold_resident().is_some(),
                "control: the resident key is held for a write"
            );
            let (joined, _browser) = cosigned_join(&registry, &init(true), 9).await;
            let joined = joined.unwrap();
            assert!(Arc::ptr_eq(&joined, &f.account), "returned in place");
            assert!(f.account.signing.hold_resident().is_none());
            registry.dispose(&joined, Disposal::PageDisposed);
        })
        .await;
}

/// F1 for a fee-changing Cosigned choice: the releasing session, resumed from the phone's park,
/// is told through its own output, so only the laptop's park is owed the stop.
#[tokio::test]
async fn a_fee_release_claims_nothing_for_the_park_its_session_resumed_from() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let fixture = upgraded(&registry);
            let account = fixture.account.clone();
            account.hold(
                8,
                Live {
                    outbox: Arc::new(|_| true),
                    token: None,
                },
            );
            registry.park("phone".into(), "A", vec![(account.clone(), 7)]);
            registry.park("laptop".into(), "A", vec![(account.clone(), 8)]);
            let _resumed = ResumedFromSocket::mark(&registry, 9, "phone".into());
            let _exempt =
                BuilderFeeExemptSocket::mark(&registry, 9, BuilderFeePolicy::new(true, 40));
            let (joined, _) = cosigned_join(&registry, &init(true), 9).await;
            let joined = joined.unwrap();
            assert!(!Arc::ptr_eq(&joined, &account), "a fee change rebuilds");
            assert!(
                registry.fee_stop_joiners.lock().unwrap().contains_key(&9),
                "closing before the report, the releasing session is owed its stop"
            );
            let notices = registry.notices.lock().unwrap();
            let record = notices.records.get(&account.fee_notice_key()).unwrap();
            assert!(record.owed.contains_key("laptop"));
            assert!(!record.owed.contains_key("phone"));
            drop(notices);
            drop(fixture);
            registry.dispose(&joined, Disposal::PageDisposed);
        })
        .await;
}

/// Stop frames carrying `text` each capture received.
fn stops(frames: &[&Arc<Mutex<Vec<String>>>], text: &str) -> usize {
    frames
        .iter()
        .map(|frames| {
            frames
                .lock()
                .unwrap()
                .iter()
                .filter(|frame| frame.contains(text))
                .count()
        })
        .sum()
}

/// The retired account's fee stop, reported by its algo host once it settles.
fn report_fee_stop(
    account: &Account,
    inbox: &mut mpsc::UnboundedReceiver<crate::algos::AlgoInput>,
    text: &str,
) {
    assert!(
        std::iter::from_fn(|| inbox.try_recv().ok())
            .any(|input| matches!(input, crate::algos::AlgoInput::DisposeKeepingOrders { .. })),
        "the fee retirement keeps resting orders"
    );
    account.running.test_publish_fee_stop(text.into());
}

/// The holders of `account` the fee-stop tests count: socket 8 with two labels and the
/// acting socket 9 with one, each label on its own output.
fn hold_two_sockets(account: &Account) -> [Arc<Mutex<Vec<String>>>; 3] {
    let held = [capture(), capture(), capture()];
    for ((socket, label), (outbox, _)) in [(8, "acct"), (8, "acct-copy"), (9, "acct")]
        .into_iter()
        .zip(&held)
    {
        let live = Live {
            outbox: outbox.clone(),
            token: None,
        };
        assert_eq!(
            account.hold_requested(socket, live, label, None),
            HoldOutcome::Held
        );
    }
    held.map(|(_, frames)| frames)
}

/// A fee-changing Cosigned choice tells each holding socket once, however many labels it holds,
/// and the releasing socket once, though it also holds the account.
#[tokio::test]
async fn a_fee_release_tells_each_holding_socket_its_stop_once() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let mut fixture = upgraded(&registry);
            let account = fixture.account.clone();
            let [first, copy, releasing] = hold_two_sockets(&account);
            let _exempt =
                BuilderFeeExemptSocket::mark(&registry, 9, BuilderFeePolicy::new(true, 40));
            let (joined, joining) = cosigned_join(&registry, &init(true), 9).await;
            let joined = joined.unwrap();
            assert!(joined.delegated().is_none());
            report_fee_stop(&account, &mut fixture.inbox, "fee-stop-probe");
            assert_eq!(stops(&[&first, &copy], "fee-stop-probe"), 1);
            assert_eq!(stops(&[&releasing, &joining], "fee-stop-probe"), 1);
            assert_eq!(stops(&[&fixture.phone], "fee-stop-probe"), 1);
            registry.dispose(&joined, Disposal::PageDisposed);
        })
        .await;
}

/// The publish site tells each holding socket once, however many labels it holds, and
/// the joining socket once, though it resumed onto the retired account first.
#[tokio::test]
async fn a_fee_rebuild_tells_each_holding_socket_its_stop_once() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let mut fixture = upgraded(&registry);
            let account = fixture.account.clone();
            let [first, copy, resumed] = hold_two_sockets(&account);
            let _exempt =
                BuilderFeeExemptSocket::mark(&registry, 9, BuilderFeePolicy::new(true, 40));
            let (joined, joining) = cosigned_join(&registry, &init(false), 9).await;
            let joined = joined.unwrap();
            assert!(!Arc::ptr_eq(&joined, &account), "a fee change rebuilds");
            report_fee_stop(&account, &mut fixture.inbox, "fee-stop-probe");
            assert_eq!(stops(&[&first, &copy], "fee-stop-probe"), 1);
            assert_eq!(stops(&[&resumed, &joining], "fee-stop-probe"), 1);
            registry.dispose(&joined, Disposal::PageDisposed);
        })
        .await;
}

fn writes_auto_stop(account: &Account) -> bool {
    account.holders.lock().unwrap().client_writes_auto_stop()
}

// TEAL-838: a DELEGATED client that stands down keeps standing down when it resumes its parked
// session on a new socket, and only a DELEGATED request can stand down.
#[tokio::test]
async fn a_resumed_delegated_client_still_stands_down() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let f = upgraded(&registry);
            let (phone_out, _phone) = capture();
            let name = f.account.name.clone();
            assert!(
                writes_auto_stop(&f.account),
                "a holder that never said it stands down writes"
            );
            f.account
                .note_auto_stop_stand_down(7, &name, Some(true), Cosigned);
            assert!(
                writes_auto_stop(&f.account),
                "only a DELEGATED request stands down"
            );
            f.account
                .note_auto_stop_stand_down(7, &name, Some(true), Delegated);
            assert_eq!(
                f.account
                    .hold_registration(7, phone_out.clone(), None, &name, Delegated),
                HoldOutcome::Held
            );
            assert!(!writes_auto_stop(&f.account));

            registry.park("phone-resume".into(), "A", vec![(f.account.clone(), 7)]);
            registry.bind_resume_proof("phone-resume", "proof");
            assert!(
                registry
                    .resume(
                        "phone-resume",
                        "A",
                        13,
                        ("synthetic-valid-token".into(), u64::MAX),
                        &|_| phone_out.clone()
                    )
                    .is_empty()
            );
            let resume = InitPayload {
                auto_stop_stands_down: Some(true),
                resume_proof: Some("proof".into()),
                ..delegated_reinit("phone")
            };
            let resumed = registry.resume_delegated(
                "phone-resume",
                "A",
                13,
                ("synthetic-valid-token".into(), u64::MAX),
                &resume,
                phone_out,
            );
            assert!(resumed.is_some_and(|account| Arc::ptr_eq(&account, &f.account)));
            assert!(
                !writes_auto_stop(&f.account),
                "the resumed socket stands down, so the resident keeps writing"
            );
            registry.dispose(&f.account, Disposal::PageDisposed);
        })
        .await;
}

// review of 3ecdc784ad: two standing-down sockets whose notes interleave before their holds both
// stand down; a note never drops another joining socket's entry.
#[tokio::test]
async fn interleaved_standing_down_joins_both_stand_down() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let f = upgraded(&registry);
            let name = f.account.name.clone();
            let (out, _seen) = capture();
            f.account
                .note_auto_stop_stand_down(7, &name, Some(true), Delegated);
            assert_eq!(
                f.account
                    .hold_registration(7, out.clone(), None, &name, Delegated),
                HoldOutcome::Held
            );
            assert!(!writes_auto_stop(&f.account));
            f.account
                .note_auto_stop_stand_down(40, &name, Some(true), Delegated);
            f.account
                .note_auto_stop_stand_down(41, &name, Some(true), Delegated);
            for socket in [40, 41] {
                assert_eq!(
                    f.account
                        .hold_registration(socket, out.clone(), None, &name, Delegated),
                    HoldOutcome::Held
                );
            }
            assert!(
                !writes_auto_stop(&f.account),
                "both joiners said they stand down"
            );
            registry.dispose(&f.account, Disposal::PageDisposed);
        })
        .await;
}

fn maintaining_holds(account: &Account) -> u64 {
    account.holders.lock().unwrap().maintaining_holds
}

fn stands_down(account: &Account, socket: u64) -> bool {
    account
        .holders
        .lock()
        .unwrap()
        .auto_stop_stands_down
        .contains(&(socket, account.name.clone()))
}

// TEAL-838: the resident's count of maintaining holds rises for a hold that maintains and for
// a held socket that stops standing down, and never for a hold that stands down.
#[tokio::test]
async fn the_maintaining_count_follows_holds_and_flips() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let f = upgraded(&registry);
            let name = f.account.name.clone();
            let (out, _seen) = capture();
            let start = maintaining_holds(&f.account);
            f.account
                .note_auto_stop_stand_down(40, &name, Some(true), Delegated);
            assert_eq!(
                f.account
                    .hold_registration(40, out.clone(), None, &name, Delegated),
                HoldOutcome::Held
            );
            assert_eq!(maintaining_holds(&f.account), start, "it stands down");
            f.account
                .note_auto_stop_stand_down(41, &name, None, Delegated);
            assert_eq!(
                f.account
                    .hold_registration(41, out.clone(), None, &name, Delegated),
                HoldOutcome::Held
            );
            assert_eq!(maintaining_holds(&f.account), start + 1, "it maintains");
            // socket 40 re-inits without the flag, with no new hold (a link-less re-init)
            f.account
                .note_auto_stop_stand_down(40, &name, Some(false), Delegated);
            assert_eq!(
                maintaining_holds(&f.account),
                start + 2,
                "the flip counts before the socket can leave unseen"
            );
            assert!(writes_auto_stop(&f.account));
            registry.dispose(&f.account, Disposal::PageDisposed);
        })
        .await;
}

// TEAL-838: a hold refused after its note leaves the socket counted as it was: a refused
// stand-down re-init does not stop a maintaining hold from counting as a writer, and a refused
// join leaves no entry behind.
#[tokio::test]
async fn a_refused_hold_restores_the_stand_down_note() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let f = upgraded(&registry);
            let name = f.account.name.clone();
            let (out, _seen) = capture();
            f.account
                .note_auto_stop_stand_down(7, &name, None, Delegated);
            assert!(writes_auto_stop(&f.account), "socket 7 maintains");
            registry.dispose(&f.account, Disposal::PageDisposed);
            for socket in [7, 50] {
                let stood_down =
                    f.account
                        .note_auto_stop_stand_down(socket, &name, Some(true), Delegated);
                assert_ne!(
                    f.account
                        .hold_registration(socket, out.clone(), None, &name, Delegated),
                    HoldOutcome::Held,
                    "a disposed account refuses"
                );
                f.account
                    .restore_auto_stop_stand_down(socket, &name, stood_down);
                assert!(!stands_down(&f.account, socket));
            }
        })
        .await;
}

// TEAL-838: a socket leaving an account with a resident maintainer wakes it, so its takeover
// settle starts at once.
#[tokio::test]
async fn a_release_tells_the_resident_the_holder_left() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let mut f = upgraded_with(&registry, true);
            while f.inbox.try_recv().is_ok() {}
            registry.release(&f.account, 7, Disposal::SocketClosed);
            let mut told = false;
            while let Ok(input) = f.inbox.try_recv() {
                told |= matches!(input, crate::algos::AlgoInput::AutoStopHolderLeft);
            }
            assert!(told, "the resident hears the holder left");
            registry.dispose(&f.account, Disposal::PageDisposed);
        })
        .await;
}
