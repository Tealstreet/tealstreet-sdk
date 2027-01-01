// The protected signer store is Linux-only, so tests that need it are Linux-only too.
#![cfg_attr(not(target_os = "linux"), allow(dead_code, unused_imports))]
// Rule 5: display text changes; key waiting, notice ordering and owner fences stay pinned.
use super::*;
use crate::delegated::{DelegatedPair, prepare_delegated};
use safe_cex_engine::signing::{Algorithm, Capability, KeyRef};

const RETAIN: Duration = Duration::from_secs(48 * 60 * 60);

#[tokio::test]
async fn rebalance_start_rejects_a_retry_bound_to_another_source_boot() {
    let registry = tests::registry();
    let socket = registry.user_drains.reserve_socket("fixture").unwrap();
    let list = registry.user_drains.list().unwrap();
    let token = list["users"][0]["rebalanceStartToken"].as_str().unwrap();
    drop(socket);
    let result = registry.start_rebalance_user_drain(
        "fixture",
        1000,
        false,
        crate::user_drain::RebalanceAttempt {
            boot_id: "00000000-0000-4000-8000-000000000000".into(),
            start_token: token.into(),
            attempt_id: "0123456789abcdef".into(),
        },
    );
    assert_eq!(result, Err("source-restarted"));
    assert!(registry.user_drains.status("fixture")["drainId"].is_null());
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn resident_transfer_movement_guards_preserve_retained_signing_and_install_no_latch() {
    tokio::task::LocalSet::new().run_until(async {
        let registry = tests::registry();
        let (account, mut inbox) = resident(&registry, "transfer-guard");
        let provider = account.delegated().unwrap().provider();
        let key = KeyRef("primary.signing".into());
        let socket = registry.user_drains.reserve_socket("transfer-guard").unwrap();
        assert!(!registry.has_retained_delegated("transfer-guard"));
        assert_eq!(registry.start_protected_user_drain("transfer-guard", 1000), Err("live-socket"));
        registry.park("guard-resume".into(), "transfer-guard", vec![(account.clone(), 7)]);
        drop(socket);
        assert!(registry.has_retained_delegated("transfer-guard"));
        assert_eq!(registry.start_protected_user_drain("transfer-guard", 1000), Err("delegated-resident"));
        assert!(matches!(registry.return_home_release("transfer-guard", "return-home", Duration::from_secs(20)),
            Err(crate::user_drain::IdleReleaseError::Refused(refusal)) if refusal["reason"] == "delegated-resident"));
        assert!(registry.user_drains.status("transfer-guard")["drainId"].is_null());
        assert_eq!(provider.can_sign(&key, Algorithm::HmacSha256), Capability::Supported);
        assert!(inbox.try_recv().is_err());
        assert_eq!(registry.account_count(), 1);
        assert!(registry.user_drains.list().unwrap()["users"].as_array().unwrap().iter()
            .any(|row| row["userId"] == "transfer-guard"));
    }).await;
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn resident_transfer_movement_guards_leave_recovery_and_explicit_operator_drains_available() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (account, _inbox) = resident(&registry, "transfer-recovery");
            registry.park(
                "recovery-resume".into(),
                "transfer-recovery",
                vec![(account, 7)],
            );
            let proof = registry
                .user_drains
                .idle_release("transfer-recovery", "recovery", Duration::from_secs(20))
                .unwrap();
            assert_eq!(proof["released"], true);
            assert!(
                registry
                    .user_drains
                    .cancel("transfer-recovery", proof["drainId"].as_str().unwrap())
            );
            assert_eq!(
                registry.start_user_drain("transfer-recovery", 1000)["released"],
                true
            );
        })
        .await;
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn resident_transfer_movement_guards_do_not_keep_an_expired_key_or_another_users_resident() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (account, _inbox) = resident(&registry, "transfer-expiry");
            registry.park(
                "expiry-resume".into(),
                "transfer-expiry",
                vec![(account.clone(), 7)],
            );
            assert!(
                registry
                    .return_home_release("other-user", "other", Duration::from_secs(20))
                    .is_ok()
            );
            account
                .delegated()
                .unwrap()
                .retain_until(tokio::time::Instant::now());
            assert!(!registry.has_retained_delegated("transfer-expiry"));
            assert!(
                registry
                    .return_home_release("transfer-expiry", "expired", Duration::from_secs(20))
                    .is_ok()
            );
            assert!(!account.delegated().unwrap().available());
        })
        .await;
}

fn resident(
    registry: &Registry,
    user: &str,
) -> (
    Arc<Account>,
    mpsc::UnboundedReceiver<crate::algos::AlgoInput>,
) {
    resident_with_identity(registry, user, Some("synthetic-key"))
}

pub(super) fn resident_with_identity(
    registry: &Registry,
    user: &str,
    key: Option<&str>,
) -> (
    Arc<Account>,
    mpsc::UnboundedReceiver<crate::algos::AlgoInput>,
) {
    resident_with_authority(registry, user, key, false)
}

fn resident_with_authority(
    registry: &Registry,
    user: &str,
    key: Option<&str>,
    proxy: bool,
) -> (
    Arc<Account>,
    mpsc::UnboundedReceiver<crate::algos::AlgoInput>,
) {
    resident_from(registry, user, key, proxy, |init| {
        prepare_delegated(
            init,
            DelegatedPair::new(init.key.clone(), "synthetic-secret".into(), None),
        )
        .unwrap()
        .resident
    })
}

fn resident_from(
    registry: &Registry,
    user: &str,
    key: Option<&str>,
    proxy: bool,
    resident: impl FnOnce(&InitPayload) -> Arc<ResidentCopy>,
) -> (
    Arc<Account>,
    mpsc::UnboundedReceiver<crate::algos::AlgoInput>,
) {
    let init = InitPayload {
        account_name: "synthetic-main".into(),
        exchange_name: "bybit".into(),
        key: key.unwrap_or("synthetic-key").into(),
        ..Default::default()
    };
    let running = Arc::new(crate::algos::Running::new(registry.algos_ended.clone()));
    let (mut account, inbox) = testing::account_on(
        testing::HeldLoad {
            placed: Arc::default(),
            load_after_ms: Some(0.),
            ticker: true,
        },
        (user, &init.account_name, &init.exchange_name),
        None,
        crate::delegated::fingerprint(&init),
        running,
    );
    let inner = Arc::get_mut(&mut account).unwrap();
    inner.public_only = false;
    inner.proxy_authority_required = proxy;
    if key.is_some() {
        inner.identity = identity::digest(user, &init).unwrap();
    }
    inner.signing.set_test_resident(resident(&init));
    testing::register(registry, &account);
    hold(&account, 7);
    (account, inbox)
}

fn hold(account: &Account, id: u64) {
    let registration = format!("registration-{id}");
    hold_requesting(account, id, Delegated, &registration);
}

use crate::envelope::AccountSigningMode::{Cosigned, Delegated};

/// A live holder whose join confirmed `requested` for a client registration.
fn hold_requesting(
    account: &Account,
    id: u64,
    requested: crate::envelope::AccountSigningMode,
    registration: &str,
) {
    account.hold(
        id,
        Live {
            outbox: Arc::new(|_| true),
            token: None,
        },
    );
    account.confirm_signing_mode(
        id,
        &account.name,
        requested,
        Arc::new(|_| true),
        Some(registration),
    );
}

async fn advance(duration: Duration) {
    tokio::task::yield_now().await;
    tokio::time::advance(duration).await;
    for _ in 0..5 {
        tokio::task::yield_now().await;
    }
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn delegated_retention_outlives_resume_grace_then_stops_and_revokes_existing_provider_clones()
{
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (account, mut inbox) = resident(&registry, "A");
            let provider = account.delegated().as_ref().unwrap().provider();
            let key = KeyRef("primary.signing".into());
            assert_eq!(
                provider.can_sign(&key, Algorithm::HmacSha256),
                Capability::Supported
            );
            registry.park("a-resume".into(), "A", vec![(account.clone(), 7)]);
            advance(Duration::from_secs(61)).await;
            assert!(
                inbox.try_recv().is_err(),
                "DELEGATED keeps running after the resume grace"
            );
            assert_eq!(registry.account_count(), 1);
            advance(RETAIN - Duration::from_secs(62)).await;
            assert!(inbox.try_recv().is_err());
            advance(Duration::from_secs(1)).await;
            match inbox.try_recv() {
                Ok(crate::algos::AlgoInput::Dispose {
                    reason, stopped, ..
                }) => {
                    assert_eq!(reason, "no client for 48 h");
                    assert!(stopped.is_some());
                }
                _ => panic!("retention must stop the algo host at 48 h"),
            }
            assert_eq!(registry.account_count(), 0);
            assert_eq!(
                provider.can_sign(&key, Algorithm::HmacSha256),
                Capability::Unsupported
            );
        })
        .await;
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn delegated_retention_also_covers_nonresumable_disconnects() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (account, mut inbox) = resident(&registry, "A");
            registry.release(&account, 7, Disposal::SocketClosed);
            advance(Duration::from_secs(61)).await;
            assert_eq!(registry.account_count(), 1);
            assert!(inbox.try_recv().is_err());
            advance(RETAIN).await;
            assert!(matches!(
                inbox.try_recv(),
                Ok(crate::algos::AlgoInput::Dispose { .. })
            ));
            assert_eq!(registry.account_count(), 0);
        })
        .await;
}

// AGT-79 replaced `delegated_removal_is_immediate_even_with_another_live_holder`:
// a page dispose (or orphan) now detaches only its own holder, and the account stops
// with the last live holder. The hard stops below still stop every holder.
#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn a_page_dispose_detaches_only_its_holder_until_the_last_live_holder_leaves() {
    tokio::task::LocalSet::new()
        .run_until(async {
            for disposal in [Disposal::PageDisposed, Disposal::Orphaned] {
                let registry = tests::registry();
                let (account, mut inbox) = resident(&registry, "A");
                hold(&account, 8);
                let provider = account.delegated().as_ref().unwrap().provider();
                let key = KeyRef("primary.signing".into());
                registry.release(&account, 7, disposal);
                assert_eq!(registry.account_count(), 1, "{disposal:?}");
                assert!(
                    inbox.try_recv().is_err(),
                    "{disposal:?}: algos keep running"
                );
                assert!(account.handle.disposal_cause().is_none());
                assert_eq!(
                    provider.can_sign(&key, Algorithm::HmacSha256),
                    Capability::Supported,
                    "{disposal:?}: the resident signer stays for the other holder"
                );
                assert!(!registry.holds(&account, 7));
                assert!(registry.holds(&account, 8));
                assert!(account.holders.lock().unwrap().retention.is_none());

                registry.release(&account, 8, disposal);
                assert_eq!(registry.account_count(), 0, "{disposal:?}");
                assert!(matches!(
                    inbox.try_recv(),
                    Ok(crate::algos::AlgoInput::Dispose { .. })
                ));
                assert_eq!(
                    provider.can_sign(&key, Algorithm::HmacSha256),
                    Capability::Unsupported,
                    "{disposal:?}: the last holder's dispose erases the key"
                );
            }
        })
        .await;
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn a_parked_holder_never_keeps_a_disposed_account_resident() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (account, mut inbox) = resident(&registry, "A");
            hold(&account, 8);
            registry.park("stale-socket".into(), "A", vec![(account.clone(), 8)]);
            let provider = account.delegated().as_ref().unwrap().provider();
            registry.release(&account, 7, Disposal::PageDisposed);
            assert_eq!(registry.account_count(), 0);
            assert!(matches!(
                inbox.try_recv(),
                Ok(crate::algos::AlgoInput::Dispose { .. })
            ));
            assert_eq!(
                provider.can_sign(&KeyRef("primary.signing".into()), Algorithm::HmacSha256),
                Capability::Unsupported
            );
        })
        .await;
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn a_cosigned_holder_never_keeps_the_delegated_key_resident() {
    tokio::task::LocalSet::new()
        .run_until(async {
            for rejoined in [false, true] {
                let registry = tests::registry();
                let (account, mut inbox) = resident(&registry, "A");
                hold_requesting(&account, 8, Cosigned, "registration-8");
                let provider = account.delegated().as_ref().unwrap().provider();
                if rejoined {
                    registry.release(&account, 7, Disposal::SocketClosed);
                    hold(&account, 9);
                    registry.release(&account, 9, Disposal::PageDisposed);
                } else {
                    registry.release(&account, 7, Disposal::PageDisposed);
                }
                assert_eq!(registry.account_count(), 0, "rejoined={rejoined}");
                assert!(matches!(
                    inbox.try_recv(),
                    Ok(crate::algos::AlgoInput::Dispose { .. })
                ));
                assert_eq!(
                    provider.can_sign(&KeyRef("primary.signing".into()), Algorithm::HmacSha256),
                    Capability::Unsupported,
                    "rejoined={rejoined}: the last DELEGATED holder's dispose erases the key"
                );
                assert!(!registry.holds(&account, 8));
            }
        })
        .await;
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn hard_stops_still_stop_every_holder() {
    tokio::task::LocalSet::new()
        .run_until(async {
            for hard_stop in ["dispose", "signer"] {
                let registry = tests::registry();
                let (account, mut inbox) = resident(&registry, "A");
                hold(&account, 8);
                let provider = account.delegated().as_ref().unwrap().provider();
                match hard_stop {
                    "dispose" => registry.dispose(&account, Disposal::PageDisposed),
                    _ => registry.signer_failed(&account),
                }
                assert_eq!(registry.account_count(), 0, "{hard_stop}");
                assert!(matches!(
                    inbox.try_recv(),
                    Ok(crate::algos::AlgoInput::Dispose { .. })
                ));
                assert_eq!(
                    provider.can_sign(&KeyRef("primary.signing".into()), Algorithm::HmacSha256),
                    Capability::Unsupported,
                    "{hard_stop}"
                );
                assert!(!registry.holds(&account, 7));
                assert!(!registry.holds(&account, 8));
            }
        })
        .await;
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn a_dispose_never_counts_its_own_registrations_stale_socket() {
    tokio::task::LocalSet::new()
        .run_until(async {
            for other_device in [false, true] {
                let registry = tests::registry();
                let (account, mut inbox) = resident(&registry, "A");
                // Socket 8 is socket 7's half-open predecessor: same registration.
                hold_requesting(&account, 8, Delegated, "registration-7");
                if other_device {
                    hold(&account, 9);
                }
                let provider = account.delegated().as_ref().unwrap().provider();
                let key = KeyRef("primary.signing".into());
                registry.release(&account, 7, Disposal::PageDisposed);
                assert!(!registry.holds(&account, 8), "other_device={other_device}");
                if !other_device {
                    assert_eq!(registry.account_count(), 0);
                    assert_eq!(
                        provider.can_sign(&key, Algorithm::HmacSha256),
                        Capability::Unsupported,
                        "the stale socket never keeps a removed key resident"
                    );
                    continue;
                }
                assert_eq!(registry.account_count(), 1);
                assert!(inbox.try_recv().is_err());
                assert!(registry.holds(&account, 9));
                registry.release(&account, 9, Disposal::PageDisposed);
                assert_eq!(registry.account_count(), 0);
                assert_eq!(
                    provider.can_sign(&key, Algorithm::HmacSha256),
                    Capability::Unsupported
                );
            }
        })
        .await;
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn a_stale_socket_keeps_only_its_other_registrations_labels() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (account, mut inbox) = resident(&registry, "A");
            // Stale socket 8 holds the disposed registration and an identity-shared
            // alias with its own registration, as one web page's two workers do.
            hold_requesting(&account, 8, Delegated, "registration-7");
            assert!(account.hold_label(
                8,
                Live {
                    outbox: Arc::new(|_| true),
                    token: None,
                },
                "alias-y"
            ));
            account.confirm_signing_mode(
                8,
                "alias-y",
                Delegated,
                Arc::new(|_| true),
                Some("registration-y"),
            );
            let provider = account.delegated().as_ref().unwrap().provider();
            let key = KeyRef("primary.signing".into());
            registry.release(&account, 7, Disposal::PageDisposed);
            assert_eq!(registry.account_count(), 1);
            assert!(inbox.try_recv().is_err());
            assert!(
                registry.holds(&account, 8),
                "its other registration still holds"
            );
            assert_eq!(account.labels(8), ["alias-y"]);
            assert_eq!(
                provider.can_sign(&key, Algorithm::HmacSha256),
                Capability::Supported
            );
            registry.release_label(&account, 8, "alias-y", Disposal::PageDisposed);
            assert_eq!(
                registry.account_count(),
                0,
                "no holder may be left keeping it"
            );
            assert_eq!(
                provider.can_sign(&key, Algorithm::HmacSha256),
                Capability::Unsupported
            );
        })
        .await;
}

fn hold_alias(
    account: &Account,
    id: u64,
    label: &str,
    requested: crate::envelope::AccountSigningMode,
) {
    assert!(account.hold_label(
        id,
        Live {
            outbox: Arc::new(|_| true),
            token: None,
        },
        label
    ));
    let registration = format!("registration-{label}");
    account.confirm_signing_mode(
        id,
        label,
        requested,
        Arc::new(|_| true),
        Some(&registration),
    );
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn disposing_every_alias_never_leaves_an_earlier_registrations_stale_socket() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (account, _inbox) = resident(&registry, "A");
            hold_requesting(&account, 8, Delegated, "registration-7");
            hold_alias(&account, 7, "alias-y", Delegated);
            let provider = account.delegated().as_ref().unwrap().provider();
            registry.release_label(&account, 7, "synthetic-main", Disposal::PageDisposed);
            assert!(
                !registry.holds(&account, 8),
                "the stale copy leaves with the first alias"
            );
            assert_eq!(registry.account_count(), 1, "alias-y still holds it");
            registry.release_label(&account, 7, "alias-y", Disposal::PageDisposed);
            assert_eq!(registry.account_count(), 0);
            assert_eq!(
                provider.can_sign(&KeyRef("primary.signing".into()), Algorithm::HmacSha256),
                Capability::Unsupported
            );
        })
        .await;
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn a_remaining_cosigned_alias_never_keeps_the_key_after_its_last_delegated_alias() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (account, mut inbox) = resident(&registry, "A");
            hold_alias(&account, 7, "alias-c", Cosigned);
            let provider = account.delegated().as_ref().unwrap().provider();
            registry.release_label(&account, 7, "synthetic-main", Disposal::PageDisposed);
            assert_eq!(registry.account_count(), 0);
            assert!(matches!(
                inbox.try_recv(),
                Ok(crate::algos::AlgoInput::Dispose { .. })
            ));
            assert_eq!(
                provider.can_sign(&KeyRef("primary.signing".into()), Algorithm::HmacSha256),
                Capability::Unsupported
            );
        })
        .await;
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn a_detached_label_loses_its_holder_authority_but_the_other_alias_keeps_it() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (account, _inbox) = resident(&registry, "A");
            hold_requesting(&account, 8, Delegated, "registration-7");
            hold_alias(&account, 8, "alias-y", Delegated);
            registry.release(&account, 7, Disposal::PageDisposed);
            assert!(registry.holds(&account, 8));
            assert!(!registry.holds_label(&account, 8, "synthetic-main"));
            assert!(registry.holds_label(&account, 8, "alias-y"));
        })
        .await;
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn an_admitted_dispose_stops_the_account_without_another_delegated_holder() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (account, mut inbox) = resident(&registry, "A");
            let provider = account.delegated().as_ref().unwrap().provider();
            registry.release(&account, 7, Disposal::PageDisposed);
            assert_eq!(registry.account_count(), 0);
            assert!(matches!(
                inbox.try_recv(),
                Ok(crate::algos::AlgoInput::Dispose { .. })
            ));
            assert_eq!(
                provider.can_sign(&KeyRef("primary.signing".into()), Algorithm::HmacSha256),
                Capability::Unsupported
            );
            assert!(!registry.holds(&account, 7));
        })
        .await;
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn admitted_reconnect_resets_retention_and_another_user_does_not() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (a, mut a_inbox) = resident(&registry, "A");
            registry.park("a-old".into(), "A", vec![(a.clone(), 7)]);
            advance(Duration::from_secs(30)).await;
            let (b, mut b_inbox) = resident(&registry, "B");
            let outbox: Outbox = Arc::new(|_| true);
            assert!(
                registry
                    .resume(
                        "a-old",
                        "B",
                        8,
                        ("synthetic-token".into(), u64::MAX),
                        &|_| outbox.clone()
                    )
                    .is_empty()
            );
            // Login B remains active while A's original timer is pending.
            let resumed = registry.resume(
                "a-old",
                "A",
                9,
                ("synthetic-token".into(), u64::MAX),
                &|_| outbox.clone(),
            );
            assert!(resumed.is_empty(), "DELEGATED requires fresh admission");
            let init = InitPayload {
                account_name: a.name.clone(),
                exchange_name: "bybit".into(),
                key: "synthetic-key".into(),
                ..Default::default()
            };
            let admitted = registry
                .obtain_delegated(
                    "A",
                    &init,
                    9,
                    Some(("synthetic-token".into(), u64::MAX)),
                    outbox,
                    DelegatedPair::new("synthetic-key".into(), "synthetic-secret".into(), None),
                )
                .await
                .unwrap();
            assert!(Arc::ptr_eq(&a, &admitted));
            advance(RETAIN).await;
            assert!(
                a_inbox.try_recv().is_err(),
                "A's stale timer cannot stop an admitted reconnect"
            );
            assert!(b_inbox.try_recv().is_err());
            registry.release(&a, 9, Disposal::SocketClosed);
            advance(RETAIN - Duration::from_secs(1)).await;
            assert!(a_inbox.try_recv().is_err());
            advance(Duration::from_secs(1)).await;
            assert!(matches!(
                a_inbox.try_recv(),
                Ok(crate::algos::AlgoInput::Dispose { .. })
            ));
            assert!(
                b_inbox.try_recv().is_err(),
                "A's callback never disposes B's same-name account"
            );
            assert!(registry.held("B", &b.name, 7).is_some());
            registry.dispose(&b, Disposal::PageDisposed);
        })
        .await;
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn retained_jobs_still_refuse_idle_release_after_resume_grace() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (account, mut inbox) = resident(&registry, "A");
            registry.user_drains.track(
                "A",
                &account.name,
                &account.running,
                Arc::downgrade(&account),
            );
            account.running.refresh(
                &[],
                &[json!({"id":"synthetic-schedule","status":"running"})],
                0,
            );
            registry.park("a-old".into(), "A", vec![(account.clone(), 7)]);
            advance(Duration::from_secs(61)).await;
            assert!(inbox.try_recv().is_err());
            let crate::user_drain::IdleReleaseError::Refused(refusal) = registry
                .user_drains
                .idle_release(
                    "A",
                    "01934fd2-a111-7111-8111-111111111111",
                    Duration::from_secs(20),
                )
                .unwrap_err()
            else {
                panic!("retained jobs refuse idle release")
            };
            assert_eq!(refusal["reason"], "parked-jobs");
            registry.dispose(&account, Disposal::PageDisposed);
        })
        .await;
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn last_live_holder_starts_the_clock_and_stale_account_work_is_dropped() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (old, mut old_inbox) = resident(&registry, "A");
            hold(&old, 8);
            registry.park("a-first".into(), "A", vec![(old.clone(), 7)]);
            advance(RETAIN).await;
            assert!(
                old_inbox.try_recv().is_err(),
                "another live holder prevents retention expiry"
            );
            registry.release(&old, 8, Disposal::SocketClosed);
            advance(Duration::from_secs(30)).await;
            registry.dispose(&old, Disposal::PageDisposed);
            assert!(matches!(
                old_inbox.try_recv(),
                Ok(crate::algos::AlgoInput::Dispose { .. })
            ));
            let (current, mut current_inbox) = resident(&registry, "A");
            // Delayed disconnect work still carries the retired account incarnation.
            registry.park("a-stale".into(), "A", vec![(old, 8)]);
            advance(RETAIN).await;
            assert!(current_inbox.try_recv().is_err());
            assert!(registry.held("A", &current.name, 7).is_some());
            registry.dispose(&current, Disposal::PageDisposed);
        })
        .await;
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn fresh_verified_admission_after_resume_grace_resets_retention_but_a_pending_init_does_not()
{
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (account, mut inbox) = resident(&registry, "A");
            registry.park("old-resume".into(), "A", vec![(account.clone(), 7)]);
            advance(Duration::from_secs(61)).await;
            let init = InitPayload {
                account_name: account.name.clone(),
                exchange_name: "bybit".into(),
                key: "synthetic-key".into(),
                ..Default::default()
            };
            let joined = registry
                .obtain_delegated(
                    "A",
                    &init,
                    8,
                    None,
                    Arc::new(|_| true),
                    DelegatedPair::new("synthetic-key".into(), "synthetic-secret".into(), None),
                )
                .await
                .unwrap();
            assert!(Arc::ptr_eq(&account, &joined));
            advance(RETAIN).await;
            assert!(inbox.try_recv().is_err());
            registry.release(&account, 8, Disposal::SocketClosed);
            advance(RETAIN - Duration::from_secs(1)).await;
            let pending = registry
                .begin_init(
                    "A",
                    account.registry_name(),
                    false,
                    &crate::delegated::fingerprint(&init),
                    None,
                )
                .unwrap();
            assert!(pending.authority.check().is_ok());
            advance(Duration::from_secs(1)).await;
            assert!(matches!(
                inbox.try_recv(),
                Ok(crate::algos::AlgoInput::Dispose { .. })
            ));
            assert_eq!(registry.account_count(), 0);
            assert_eq!(Disposal::NoClient48h.as_str(), "no_client_48h");
        })
        .await;
}

#[tokio::test]
async fn restart_marker_reports_waiting_for_key_and_keeps_restores_paused() {
    let now = now_ms();
    let marker = crate::interruption::Marker::parse(
        &json!({"reason":"waiting-for-key", "fromBox":"01", "at":now}).to_string(),
        now,
    )
    .expect("restart marker is recognized");
    let notices = Arc::new(crate::interruption::Notices::default());
    notices.record("A", marker).unwrap();
    let guard = notices.account("A", "synthetic-main");
    assert!(guard.must_pause("synthetic-twap", guard.epoch(None)));
    for id in [Some("current-registration"), None] {
        let (out, mut messages, _) = crate::out::Out::channel(4);
        // A fresh process receives the router-owned marker again.
        let notices = crate::interruption::Notices::default();
        notices
            .record(
                "A",
                crate::interruption::Marker::parse(
                    &json!({"reason":"waiting-for-key", "fromBox":"01", "at":now}).to_string(),
                    now,
                )
                .unwrap(),
            )
            .unwrap();
        assert!(notices.deliver("A", "synthetic-main", &out.with_instance_id(id), false));
        let text = messages.recv().await.unwrap();
        let value: Value = serde_json::from_str(&text).unwrap();
        assert!(
            value["d"]["data"][0]
                .as_str()
                .unwrap()
                .contains("needs your key again")
        );
        assert_eq!(value["d"].get("instanceId").and_then(Value::as_str), id);
        assert!(!notices.deliver("B", "synthetic-main", &out, false));
    }
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn delegated_cleanup_does_not_leave_a_copy_behind_an_old_resume_holder() {
    tokio::task::LocalSet::new()
        .run_until(async {
            for disposal in [Disposal::Moving, Disposal::JoinFailed] {
                let registry = tests::registry();
                let (account, mut inbox) = resident(&registry, "A");
                let provider = account.delegated().as_ref().unwrap().provider();
                registry.park("old-resume".into(), "A", vec![(account.clone(), 7)]);
                hold(&account, 8);
                hold(&account, 9);
                registry.release(&account, 8, disposal);
                assert_eq!(
                    registry.account_count(),
                    1,
                    "another admitted client still holds it"
                );
                assert!(inbox.try_recv().is_err());
                registry.release(&account, 9, disposal);
                assert_eq!(
                    registry.account_count(),
                    0,
                    "a resume holder cannot retain a moved or failed account"
                );
                assert!(matches!(
                    inbox.try_recv(),
                    Ok(crate::algos::AlgoInput::Dispose { .. })
                ));
                assert_eq!(
                    provider.can_sign(&KeyRef("primary.signing".into()), Algorithm::HmacSha256),
                    Capability::Unsupported
                );
                advance(RETAIN).await;
                assert!(
                    inbox.try_recv().is_err(),
                    "old resume cleanup cannot dispose it again"
                );
            }
        })
        .await;
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn delegated_stopped_accounts_retire_without_rearming_retention() {
    tokio::task::LocalSet::new()
        .run_until(async {
            for live in [false, true] {
                let registry = tests::registry();
                let (account, _inbox) = resident(&registry, "A");
                if !live {
                    registry.release(&account, 7, Disposal::SocketClosed);
                }
                registry.stop(
                    &account,
                    "the server is restarting",
                    None,
                    DisposalCause::Stopped,
                    None,
                );
                if live {
                    assert_eq!(
                        registry.account_count(),
                        1,
                        "live holders remain for stop notices"
                    );
                    registry.release(&account, 7, Disposal::SocketClosed);
                }
                assert_eq!(
                    registry.account_count(),
                    0,
                    "a stopped account must leave the registry"
                );
                advance(RETAIN).await;
                assert_eq!(registry.account_count(), 0);
            }
        })
        .await;
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn stopped_delegated_resumable_holders_release_only_their_own_incarnation() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (account, _inbox) = resident(&registry, "A");
            hold(&account, 8);
            registry.stop(&account, "stopped", None, DisposalCause::Stopped, None);

            registry.park("wrong-owner".into(), "B", vec![(account.clone(), 7)]);
            assert!(registry.holds(&account, 7));
            registry.park("first-close".into(), "A", vec![(account.clone(), 7)]);
            assert!(!registry.holds(&account, 7));
            assert!(registry.holds(&account, 8));
            assert_eq!(registry.account_count(), 1, "keep the other live holder");
            assert!(account.holders.lock().unwrap().retention.is_none());

            registry.park("last-close".into(), "A", vec![(account.clone(), 8)]);
            assert!(!registry.holds(&account, 8));
            assert_eq!(registry.account_count(), 0);
            assert!(registry.parked.lock().unwrap().is_empty());

            let (replacement, _inbox) = resident(&registry, "A");
            registry.park("late-close".into(), "A", vec![(account.clone(), 7)]);
            advance(RETAIN + Duration::from_secs(60 * 60)).await;
            assert_eq!(registry.account_count(), 1);
            assert!(Arc::ptr_eq(
                &registry.held("A", &replacement.name, 7).unwrap(),
                &replacement
            ));
            assert!(replacement.handle.disposal_cause().is_none());
            registry.dispose(&replacement, Disposal::PageDisposed);
        })
        .await;
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn retention_and_explicit_disposal_use_the_identity_key_after_alias_grace() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (account, _inbox) = resident_with_identity(&registry, "A", Some("synthetic-key"));
            assert_ne!(account.registry_name(), account.name);
            let provider = account.delegated().as_ref().unwrap().provider();
            assert!(account.hold_label(
                8,
                Live {
                    outbox: Arc::new(|_| true),
                    token: None
                },
                "phone-label"
            ));
            registry.release_label(&account, 7, &account.name, Disposal::SocketClosed);
            assert!(account.holders.lock().unwrap().retention.is_none());
            registry.release_label(&account, 8, "phone-label", Disposal::SocketClosed);
            assert!(account.holders.lock().unwrap().retention.is_some());
            assert!(
                registry
                    .delegated_by_label("B", "bybit", &account.name)
                    .is_none()
            );
            assert_eq!(registry.account_count(), 1);
            assert!(account.hold_label(
                9,
                Live {
                    outbox: Arc::new(|_| true),
                    token: None
                },
                "phone-label"
            ));
            assert!(account.holders.lock().unwrap().retention.is_none());
            registry.release_label(&account, 9, "phone-label", Disposal::SocketClosed);
            advance(Duration::from_secs(61)).await;
            let public = InitPayload {
                account_name: "phone-label".into(),
                exchange_name: "bybit".into(),
                public_only: Some(true),
                ..Default::default()
            };
            assert!(
                registry
                    .signing_mode_refusal("A", &public, true, false)
                    .is_some()
            );
            assert!(registry.rebuild_refusal("A", &public, true, 10).is_some());
            assert!(
                registry
                    .signing_mode_refusal("B", &public, true, false)
                    .is_none()
            );
            assert!(
                registry
                    .delegated_by_label("B", "bybit", "phone-label")
                    .is_none()
            );
            assert_eq!(registry.account_count(), 1);
            hold_alias(&account, 10, "phone-label", Delegated);
            registry.release_label(&account, 10, "phone-label", Disposal::PageDisposed);
            assert_eq!(registry.account_count(), 0);
            assert_eq!(
                provider.can_sign(&KeyRef("primary.signing".into()), Algorithm::HmacSha256),
                Capability::Unsupported
            );
        })
        .await;
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn retiring_old_settings_preserves_only_the_published_successors_resident() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (account, _inbox) = resident_with_identity(&registry, "A", Some("synthetic-key"));
            let resident = account.delegated().as_ref().unwrap().clone();
            let provider = resident.provider();
            let running = Arc::new(crate::algos::Running::new(registry.algos_ended.clone()));
            let (mut successor, _successor_inbox) = testing::account_on(
                testing::HeldLoad {
                    placed: Arc::default(),
                    load_after_ms: Some(0.),
                    ticker: true,
                },
                ("A", &account.name, &account.venue),
                None,
                "changed-settings".into(),
                running,
            );
            let inner = Arc::get_mut(&mut successor).unwrap();
            inner.identity = account.identity.clone();
            inner.public_only = false;
            inner.signing.set_test_resident(resident);
            testing::register(&registry, &successor);
            hold(&successor, 8);
            registry.stop_for_new_settings(&account, Arc::new(|_| true), Disposal::SettingsChanged);
            assert_eq!(
                provider.can_sign(&KeyRef("primary.signing".into()), Algorithm::HmacSha256),
                Capability::Supported
            );
            assert!(registry.holds(&successor, 8));
            registry.dispose(&successor, Disposal::PageDisposed);
            assert_eq!(registry.account_count(), 0);
            assert_eq!(
                provider.can_sign(&KeyRef("primary.signing".into()), Algorithm::HmacSha256),
                Capability::Unsupported
            );
        })
        .await;
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn ambiguous_retained_labels_require_an_exact_account_for_holder_release() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (first, _first_inbox) =
                resident_with_identity(&registry, "A", Some("synthetic-key-A"));
            let (second, _second_inbox) =
                resident_with_identity(&registry, "A", Some("synthetic-key-B"));
            hold(&second, 8);
            registry.release(&second, 7, Disposal::SocketClosed);
            registry.release(&first, 7, Disposal::SocketClosed);
            registry.release(&second, 8, Disposal::SocketClosed);
            let first_provider = first.delegated().as_ref().unwrap().provider();
            let second_provider = second.delegated().as_ref().unwrap().provider();
            assert!(
                registry
                    .delegated_by_label("A", "bybit", &first.name)
                    .is_none()
            );
            assert_eq!(registry.account_count(), 2);
            let key = KeyRef("primary.signing".into());
            assert_eq!(
                first_provider.can_sign(&key, Algorithm::HmacSha256),
                Capability::Supported
            );
            assert_eq!(
                second_provider.can_sign(&key, Algorithm::HmacSha256),
                Capability::Supported
            );
            registry.dispose(&first, Disposal::PageDisposed);
            assert_eq!(registry.account_count(), 1);
            hold(&second, 9);
            registry.release(&second, 9, Disposal::PageDisposed);
            assert_eq!(registry.account_count(), 0);
            assert_eq!(
                first_provider.can_sign(&key, Algorithm::HmacSha256),
                Capability::Unsupported
            );
            assert_eq!(
                second_provider.can_sign(&key, Algorithm::HmacSha256),
                Capability::Unsupported
            );
        })
        .await;
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn rejoined_disconnected_alias_disposes_only_its_own_resident() {
    tokio::task::LocalSet::new()
        .run_until(async {
            for resumable in [false, true] {
                let registry = tests::registry();
                let (account, mut inbox) = resident(&registry, "A");
                let (other, mut other_inbox) = resident(&registry, "B");
                let provider = account.delegated().as_ref().unwrap().provider();
                for (id, label) in [(8, "phone"), (9, "tablet")] {
                    assert!(account.hold_label(
                        id,
                        Live {
                            outbox: Arc::new(|_| true),
                            token: None
                        },
                        label
                    ));
                }
                if resumable {
                    registry.park("earlier-phone".into(), "A", vec![(account.clone(), 8)]);
                    advance(Duration::from_secs(61)).await;
                } else {
                    registry.release(&account, 8, Disposal::SocketClosed);
                }
                registry.release(&account, 7, Disposal::SocketClosed);
                registry.release(&account, 9, Disposal::SocketClosed);
                advance(Duration::from_secs(61)).await;
                hold_alias(&account, 10, "phone", Delegated);
                registry.release_label(&account, 10, "phone", Disposal::PageDisposed);
                assert_eq!(
                    registry.account_count(),
                    1,
                    "the rejoined label releases only its own account"
                );
                assert_eq!(
                    provider.can_sign(&KeyRef("primary.signing".into()), Algorithm::HmacSha256),
                    Capability::Unsupported
                );
                assert!(matches!(
                    inbox.try_recv(),
                    Ok(crate::algos::AlgoInput::Dispose { .. })
                ));
                assert!(other_inbox.try_recv().is_err());
                assert!(registry.holds(&other, 7));
                registry.dispose(&other, Disposal::PageDisposed);
            }
        })
        .await;
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn disconnected_alias_on_a_still_live_socket_can_rejoin_before_disposal() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (account, _inbox) = resident(&registry, "A");
            assert!(account.hold_label(
                7,
                Live {
                    outbox: Arc::new(|_| true),
                    token: None
                },
                "phone"
            ));
            let provider = account.delegated().as_ref().unwrap().provider();
            registry.release_label(&account, 7, "phone", Disposal::SocketClosed);
            assert!(registry.holds(&account, 7));
            registry.release(&account, 7, Disposal::SocketClosed);
            advance(Duration::from_secs(61)).await;
            hold_alias(&account, 8, "phone", Delegated);
            registry.release_label(&account, 8, "phone", Disposal::PageDisposed);
            assert_eq!(registry.account_count(), 0);
            assert_eq!(
                provider.can_sign(&KeyRef("primary.signing".into()), Algorithm::HmacSha256),
                Capability::Unsupported
            );
        })
        .await;
}

// Interim authority fence; the maintainer keeps renewal versus long-term early
// stop undecided. A selected proxy cannot extend its socket-issued authority.
#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn retained_proxy_expiry_stops_and_erases_with_a_recorded_reason() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (account, mut inbox) =
                resident_with_authority(&registry, "proxy-expiry", Some("synthetic-key"), true);
            let provider = account.delegated().unwrap().provider();
            account
                .token
                .set(Some(("synthetic-token".into(), now_ms() + 10_000)));
            assert!(account.proxy_authority_required());
            registry.release(&account, 7, Disposal::SocketClosed);
            advance(Duration::from_secs(11)).await;
            match inbox.try_recv() {
                Ok(crate::algos::AlgoInput::Dispose {
                    reason, stopped, ..
                }) => {
                    assert_eq!(reason, "proxy-token-expired");
                    assert!(stopped.is_some());
                }
                _ => panic!("expired proxy authority must stop retained algos visibly"),
            }
            assert_eq!(registry.account_count(), 0);
            assert_eq!(
                provider.can_sign(&KeyRef("primary.signing".into()), Algorithm::HmacSha256),
                Capability::Unsupported
            );
        })
        .await;
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn direct_retention_does_not_inherit_the_socket_proxy_expiry() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (account, mut inbox) = resident(&registry, "direct-control");
            let provider = account.delegated().unwrap().provider();
            account
                .token
                .set(Some(("synthetic-token".into(), now_ms() + 10_000)));
            assert!(!account.proxy_authority_required());
            registry.release(&account, 7, Disposal::SocketClosed);
            advance(Duration::from_secs(11)).await;
            assert!(inbox.try_recv().is_err());
            assert_eq!(registry.account_count(), 1);
            assert_eq!(
                provider.can_sign(&KeyRef("primary.signing".into()), Algorithm::HmacSha256),
                Capability::Supported
            );
        })
        .await;
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn admitted_proxy_reconnect_replaces_the_old_expiry_without_affecting_another_user() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (account, mut inbox) =
                resident_with_authority(&registry, "reconnect-proxy", Some("synthetic-key"), true);
            let (peer, mut peer_inbox) = resident(&registry, "other-user");
            let provider = account.delegated().unwrap().provider();
            account
                .token
                .set(Some(("old-token".into(), now_ms() + 10_000)));
            registry.release(&account, 7, Disposal::SocketClosed);
            registry.release(&peer, 7, Disposal::SocketClosed);
            advance(Duration::from_secs(5)).await;
            assert!(account.hold(
                9,
                Live {
                    outbox: Arc::new(|_| true),
                    token: Some(("new-token".into(), now_ms() + 60_000)),
                }
            ));
            advance(Duration::from_secs(11)).await;
            assert!(
                inbox.try_recv().is_err(),
                "old token timer cannot stop a fresh admitted holder"
            );
            registry.release(&account, 9, Disposal::SocketClosed);
            advance(Duration::from_secs(61)).await;
            match inbox.try_recv() {
                Ok(crate::algos::AlgoInput::Dispose {
                    reason, stopped, ..
                }) => {
                    assert_eq!(reason, "proxy-token-expired");
                    assert!(stopped.is_some());
                }
                _ => panic!("new proxy authority must still expire"),
            }
            assert!(peer_inbox.try_recv().is_err());
            assert_eq!(registry.account_count(), 1);
            assert_eq!(
                provider.can_sign(&KeyRef("primary.signing".into()), Algorithm::HmacSha256),
                Capability::Unsupported
            );
        })
        .await;
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn retained_proxy_without_transport_authority_stops_and_erases_immediately() {
    tokio::task::LocalSet::new().run_until(async {
        let registry = tests::registry();
        let (account, mut inbox) = resident_with_authority(&registry, "missing-proxy-authority", Some("synthetic-key"), true);
        let provider = account.delegated().unwrap().provider();
        registry.release(&account, 7, Disposal::SocketClosed);
        advance(Duration::ZERO).await;
        assert!(matches!(inbox.try_recv(), Ok(crate::algos::AlgoInput::Dispose { reason, .. }) if reason == "proxy-token-expired"));
        assert_eq!(registry.account_count(), 0);
        assert_eq!(provider.can_sign(&KeyRef("primary.signing".into()), Algorithm::HmacSha256), Capability::Unsupported);
    }).await;
}

async fn successor_publication_control(published: bool) {
    let registry = tests::registry();
    let (account, _inbox) = resident(&registry, "unpublished-owner");
    let owner = account.delegated().unwrap();
    let provider = owner.provider();
    let request = safe_cex_engine::signing::SignRequest {
        receipt: Default::default(),
        context: Default::default(),
        operations: vec![safe_cex_engine::signing::Operation::Sign {
            algorithm: Algorithm::HmacSha256,
            key: KeyRef("primary.signing".into()),
            payload: vec![safe_cex_engine::signing::PayloadPart::Bytes { bytes: vec![7] }],
        }],
    };
    assert!(provider.sign_ready(&request).unwrap().is_ok());
    let deferred = provider.sign(request.clone());
    let running = Arc::new(crate::algos::Running::new(registry.algos_ended.clone()));
    let (mut successor, _successor_inbox) = testing::account_on(
        testing::HeldLoad {
            placed: Arc::default(),
            load_after_ms: Some(0.),
            ticker: true,
        },
        (&account.user, &account.name, &account.venue),
        None,
        "pending-settings".into(),
        running,
    );
    let inner = Arc::get_mut(&mut successor).unwrap();
    inner.identity = account.identity.clone();
    inner.public_only = false;
    inner.signing.set_test_resident(owner.clone());
    let mut attempt = registry
        .begin_init(
            &account.user,
            account.registry_name(),
            false,
            "pending-settings",
            None,
        )
        .unwrap();
    registry.release(&account, 7, Disposal::SocketClosed);
    // Delay only registry cleanup: escaped handles must enforce their deadline.
    account
        .holders
        .lock()
        .unwrap()
        .retention
        .as_ref()
        .unwrap()
        .abort_cleanup_for_test();
    assert!(successor.hold_before_publication(
        8,
        Live {
            outbox: Arc::new(|_| true),
            token: None
        },
        &successor.name,
        Delegated,
    ));
    if published {
        assert!(
            attempt
                .publish(&registry.accounts, &successor)
                .unwrap()
                .is_some()
        );
    } else {
        let _newer = registry
            .begin_init(
                &account.user,
                account.registry_name(),
                false,
                "superseding-settings",
                None,
            )
            .unwrap();
        assert!(attempt.publish(&registry.accounts, &successor).is_err());
    }
    let current = registry.accounts.lock().unwrap()
        [&(account.user.clone(), account.registry_name().into())]
        .clone();
    assert!(Arc::ptr_eq(
        &current,
        if published { &successor } else { &account }
    ));
    advance(RETAIN).await;
    if published {
        assert_eq!(
            provider.can_sign(&KeyRef("primary.signing".into()), Algorithm::HmacSha256),
            Capability::Supported
        );
        assert!(provider.sign_ready(&request).unwrap().is_ok());
        assert!(deferred.await.is_ok());
    } else {
        assert_eq!(
            provider.can_sign(&KeyRef("primary.signing".into()), Algorithm::HmacSha256),
            Capability::Unsupported
        );
        assert_eq!(
            provider.sign_ready(&request),
            Some(Err(safe_cex_engine::signing::SignError::Unavailable))
        );
        assert_eq!(
            deferred.await,
            Err(safe_cex_engine::signing::SignError::Unavailable)
        );
    }
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn unpublished_settings_successor_cannot_clear_the_residents_retention_deadline() {
    tokio::task::LocalSet::new()
        .run_until(successor_publication_control(false))
        .await;
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn published_settings_successor_cancels_the_residents_old_retention_deadline() {
    tokio::task::LocalSet::new()
        .run_until(successor_publication_control(true))
        .await;
}

/// Owns no key material, so these tests also run where protected key setup
/// is unsupported (protected allocation is Linux-only).
struct KeylessSigner;
impl safe_cex_engine::signing::ProtectedSigner for KeylessSigner {}
impl safe_cex_engine::signing::Signer for KeylessSigner {
    fn immediate(&self) -> bool {
        true
    }
    fn can_sign(&self, _: &KeyRef, _: Algorithm) -> Capability {
        Capability::Unsupported
    }
    fn sign_ready(
        &self,
        _: &safe_cex_engine::signing::SignRequest,
    ) -> Option<Result<safe_cex_engine::signing::SignResult, safe_cex_engine::signing::SignError>>
    {
        Some(Err(safe_cex_engine::signing::SignError::Refused))
    }
    fn sign(
        &self,
        _: safe_cex_engine::signing::SignRequest,
    ) -> safe_cex_engine::signing::SignFuture {
        Box::pin(std::future::ready(Err(
            safe_cex_engine::signing::SignError::Refused,
        )))
    }
}

fn keyless_resident(
    registry: &Registry,
    user: &str,
    proxy: bool,
) -> (
    Arc<Account>,
    mpsc::UnboundedReceiver<crate::algos::AlgoInput>,
) {
    resident_from(registry, user, Some("synthetic-key"), proxy, |_| {
        ResidentCopy::test_protected_provider(
            safe_cex_engine::signing::ProtectedProvider::new(Arc::new(KeylessSigner)).unwrap(),
            safe_cex_engine::signing::Identities::default(),
        )
    })
}

fn notifying_registry() -> (Arc<Registry>, Arc<crate::event_link::Outbox>) {
    let notifier = crate::event_link::Outbox::new("exchange-01");
    (registry_notifying(&notifier), notifier)
}

fn registry_notifying(notifier: &Arc<crate::event_link::Outbox>) -> Arc<Registry> {
    let mut registry = Registry::new(
        EngineThreads::start(1).unwrap(),
        Duration::from_millis(1),
        Duration::from_secs(60),
    )
    .with_events(Some(notifier.clone()));
    testing::set_join_admission(&mut registry, false);
    Arc::new(registry)
}

fn notified(notifier: &crate::event_link::Outbox) -> Vec<serde_json::Value> {
    notifier
        .queued()
        .iter()
        .map(|notification| serde_json::to_value(notification).unwrap())
        .collect()
}

const EARLY: Duration = crate::host_notify::WARNING_LEADS[0];
const LEAD: Duration = crate::host_notify::WARNING_LEADS[1];

#[tokio::test(start_paused = true)]
async fn warnings_fire_twelve_hours_and_one_hour_before_retention_expiry_then_shutdown() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (registry, notifier) = notifying_registry();
            let (account, mut inbox) = keyless_resident(&registry, "warned", false);
            advance(RETAIN).await;
            assert!(notified(&notifier).is_empty(), "a held account arms nothing");
            registry.release(&account, 7, Disposal::SocketClosed);
            advance(RETAIN - EARLY - Duration::from_secs(1)).await;
            assert!(notified(&notifier).is_empty());
            advance(Duration::from_secs(1)).await;
            assert_eq!(notified(&notifier).len(), 1);
            advance(EARLY - LEAD - Duration::from_secs(1)).await;
            assert_eq!(notified(&notifier).len(), 1);
            advance(Duration::from_secs(1)).await;
            let queued = notified(&notifier);
            assert_eq!(queued.len(), 2);
            assert_ne!(queued[0]["id"], queued[1]["id"]);
            assert_eq!(queued[0]["kind"], queued[1]["kind"]);
            assert_eq!(queued[0]["t0"], queued[1]["t0"], "one deadline");
            let warning = &queued[1];
            assert_eq!(warning["kind"], "delegated.shutdownWarning");
            assert_eq!(warning["owner"], "warned");
            assert_eq!(warning["account"]["venue"], "bybit");
            assert_eq!(warning["clientPresent"], false);
            assert_eq!(warning["t0"]["cause"], "noClient48h");
            // The wall clock does not move under paused Tokio time.
            let lead =
                warning["t0"]["deadline"].as_u64().unwrap() - warning["observedAt"].as_u64().unwrap();
            let retain_ms = RETAIN.as_millis() as u64;
            assert!((retain_ms - 5_000..=retain_ms).contains(&lead), "{lead}");
            assert!(inbox.try_recv().is_err(), "the warning stops nothing");
            advance(LEAD).await;
            assert!(matches!(
                inbox.try_recv(),
                Ok(crate::algos::AlgoInput::Dispose { reason, .. }) if reason == "no client for 48 h"
            ));
            let queued = notified(&notifier);
            assert_eq!(queued.len(), 3);
            let shutdown = &queued[2];
            assert_eq!(shutdown["kind"], "delegated.shutdown");
            assert_eq!(shutdown["clientPresent"], false);
            assert_eq!(shutdown["t0"], serde_json::json!({"cause": "noClient48h"}));
            assert_eq!(shutdown["account"], warning["account"]);
            assert_eq!(
                shutdown["stream"]["epoch"], warning["stream"]["epoch"],
                "both carry the resident's epoch"
            );
            assert_eq!(
                (warning["stream"]["seq"].as_u64(), shutdown["stream"]["seq"].as_u64()),
                (Some(2), Some(3))
            );
            assert_ne!(shutdown["id"], warning["id"]);
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn admitted_reconnect_cancels_the_pending_warning_and_rearms_with_the_next_interval() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (registry, notifier) = notifying_registry();
            let (account, mut inbox) = keyless_resident(&registry, "returning", false);
            registry.release(&account, 7, Disposal::SocketClosed);
            advance(Duration::from_secs(10)).await;
            hold(&account, 8);
            advance(RETAIN).await;
            assert!(
                notified(&notifier).is_empty(),
                "retention cancel aborts the warning"
            );
            assert!(inbox.try_recv().is_err());
            registry.release(&account, 8, Disposal::SocketClosed);
            advance(RETAIN - EARLY).await;
            let queued = notified(&notifier);
            assert_eq!(queued.len(), 1);
            assert_eq!(queued[0]["kind"], "delegated.shutdownWarning");
            // Back between the two warnings: the second never comes, and the clock starts again.
            hold(&account, 9);
            advance(RETAIN).await;
            assert_eq!(notified(&notifier).len(), 1);
            assert!(inbox.try_recv().is_err());
            registry.release(&account, 9, Disposal::SocketClosed);
            advance(RETAIN - LEAD).await;
            assert_eq!(notified(&notifier).len(), 3);
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn an_interval_under_twelve_hours_has_only_the_last_warning() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (registry, notifier) = notifying_registry();
            let (account, _inbox) = keyless_resident(&registry, "six-hours", true);
            account.token.set(Some((
                "synthetic-token".into(),
                now_ms() + 6 * 60 * 60 * 1000,
            )));
            registry.release(&account, 7, Disposal::SocketClosed);
            advance(Duration::from_secs(4 * 60 * 60)).await;
            assert!(
                notified(&notifier).is_empty(),
                "twelve hours before is past"
            );
            advance(Duration::from_secs(60 * 60)).await;
            let kinds = |queued: Vec<serde_json::Value>| -> Vec<serde_json::Value> {
                queued.iter().map(|event| event["kind"].clone()).collect()
            };
            assert_eq!(kinds(notified(&notifier)), ["delegated.shutdownWarning"]);
            advance(Duration::from_secs(60 * 60)).await;
            assert_eq!(
                kinds(notified(&notifier)),
                ["delegated.shutdownWarning", "delegated.shutdown"]
            );
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn short_proxy_interval_skips_the_warning_and_reports_its_cause() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (registry, notifier) = notifying_registry();
            let (account, mut inbox) =
                keyless_resident(&registry, "short-proxy", true);
            account
                .token
                .set(Some(("synthetic-token".into(), now_ms() + 30 * 60 * 1000)));
            registry.release(&account, 7, Disposal::SocketClosed);
            advance(Duration::from_secs(31 * 60)).await;
            assert!(matches!(
                inbox.try_recv(),
                Ok(crate::algos::AlgoInput::Dispose { reason, .. }) if reason == "proxy-token-expired"
            ));
            let queued = notified(&notifier);
            assert_eq!(queued.len(), 1, "an interval under one hour has no warning");
            assert_eq!(queued[0]["kind"], "delegated.shutdown");
            assert_eq!(
                queued[0]["t0"],
                serde_json::json!({"cause": "proxyTokenExpired"})
            );
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn drain_reports_server_restart_for_delegated_residents_with_client_presence() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (registry, notifier) = notifying_registry();
            let (held, _held_inbox) = keyless_resident(&registry, "held-user", false);
            let (retained, _retained_inbox) = keyless_resident(&registry, "retained-user", false);
            registry.release(&retained, 7, Disposal::SocketClosed);
            let started = tokio::time::Instant::now();
            registry.drain(Duration::from_millis(100)).await;
            // The unstarted outbox never empties: the flush bound ends the wait.
            assert!(
                started.elapsed() <= crate::host_notify::RESTART_FLUSH + Duration::from_millis(100)
            );
            let queued = notified(&notifier);
            assert_eq!(queued.len(), 2);
            for notification in &queued {
                assert_eq!(notification["kind"], "delegated.shutdown");
                assert_eq!(
                    notification["t0"],
                    serde_json::json!({"cause": "serverRestart"})
                );
                let present = notification["owner"] == "held-user";
                assert_eq!(notification["clientPresent"], present, "{notification}");
            }
            assert_eq!(
                queued.iter().filter(|n| n["owner"] == "held-user").count(),
                1
            );
            drop(held);
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn drain_flushes_the_algo_stops_each_host_queues_after_its_dispose() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let delivered = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
            let notifier = crate::event_link::Outbox::new("exchange-01");
            // A hub that acks every frame the link would send.
            let hub = {
                let (delivered, outbox) = (delivered.clone(), notifier.clone());
                tokio::task::spawn_local(async move {
                    loop {
                        outbox.wake.notified().await;
                        let mut ids = Vec::new();
                        for frame in outbox.unsent() {
                            match frame {
                                tealstreet_events::v1::BoxFrame::Events { events } => {
                                    for event in events {
                                        ids.push(event.meta.id.clone());
                                        delivered
                                            .lock()
                                            .unwrap()
                                            .push(serde_json::to_value(&event).unwrap());
                                    }
                                }
                                tealstreet_events::v1::BoxFrame::Epoch(epoch) => ids.push(epoch.id),
                                tealstreet_events::v1::BoxFrame::Gap(gap) => ids.push(gap.id),
                                _ => {}
                            }
                        }
                        outbox.ack(&ids, &[]);
                    }
                })
            };
            let registry = registry_notifying(&notifier);
            let (account, mut inbox) = keyless_resident(&registry, "running-user", false);
            // Stands in for the algo host, which queues its stops after the Dispose
            // arrives, by when the resident-level notice may already be delivered.
            let host = {
                let (notifier, scope) = (notifier.clone(), account.notify_scope());
                tokio::task::spawn_local(async move {
                    let Some(crate::algos::AlgoInput::Dispose {
                        server_stopped: Some(queued),
                        ..
                    }) = inbox.recv().await
                    else {
                        panic!("a drain marks its Dispose as a box stop");
                    };
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    use tealstreet_events::v1::*;
                    let body = AccountBody::AlgoStopped {
                        t0: AlgoStoppedT0 {
                            algo: AlgoType::Chase,
                            cause: AlgoStopCause::ServerRestart,
                            symbol: None,
                            side: None,
                        },
                        t1: T1::Absent,
                    };
                    notifier.push(
                        crate::host_notify::Draft::new(body, "chase\0c1".into(), Source::Algo)
                            .build(&scope, false, now_ms()),
                        None,
                    );
                    queued.send(()).unwrap();
                })
            };
            registry.drain(Duration::from_millis(100)).await;
            let kinds: Vec<_> = delivered
                .lock()
                .unwrap()
                .iter()
                .map(|notification| notification["kind"].clone())
                .collect();
            assert_eq!(
                kinds,
                [
                    serde_json::json!("delegated.shutdown"),
                    serde_json::json!("algo.stopped")
                ],
                "the drain returns only once the host's stops are delivered"
            );
            host.await.unwrap();
            hub.abort();
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn only_box_stops_mark_their_dispose_for_algo_stop_notices() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (registry, _notifier) = notifying_registry();
            let (forced, mut forced_inbox) = keyless_resident(&registry, "forced-user", false);
            // Absent: nothing but the forced drain owns the account and its signer,
            // which the host's DELEGATED check reads weakly.
            registry.release(&forced, 7, Disposal::SocketClosed);
            let signer = Arc::downgrade(&forced.signing);
            drop(forced);
            let started = registry.start_user_drain("forced-user", 1);
            let _force = registry
                .force_user_drain("forced-user", started["drainId"].as_str().unwrap())
                .unwrap();
            let Some(crate::algos::AlgoInput::Dispose {
                server_stopped: Some(queued),
                ..
            }) = forced_inbox.recv().await
            else {
                panic!("a forced user drain marks its Dispose as a box stop");
            };
            advance(Duration::from_millis(100)).await;
            assert!(
                signer.upgrade().is_some(),
                "the signer outlives the Dispose until the host has queued its stops"
            );
            queued.send(()).unwrap();
            advance(Duration::from_millis(100)).await;
            assert!(signer.upgrade().is_none(), "then the account is released");
            let (expired, mut expired_inbox) = keyless_resident(&registry, "away-user", false);
            registry.release(&expired, 7, Disposal::SocketClosed);
            advance(RETAIN).await;
            assert!(matches!(
                expired_inbox.try_recv(),
                Ok(crate::algos::AlgoInput::Dispose {
                    server_stopped: None,
                    ..
                })
            ));
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn without_a_notifier_retention_arms_no_warning_and_queues_nothing() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (account, mut inbox) = keyless_resident(&registry, "off", false);
            assert!(registry.events.is_none());
            registry.release(&account, 7, Disposal::SocketClosed);
            advance(RETAIN).await;
            assert!(matches!(
                inbox.try_recv(),
                Ok(crate::algos::AlgoInput::Dispose { .. })
            ));
        })
        .await;
}

fn cosigned_join(release: bool) -> InitPayload {
    InitPayload {
        account_name: "synthetic-main".into(),
        exchange_name: "bybit".into(),
        key: "synthetic-key".into(),
        signing_mode: Some("cosigned".into()),
        release_delegated: release.then_some(true),
        ..Default::default()
    }
}

async fn verified_cosigned_join(
    registry: &Arc<Registry>,
    init: &InitPayload,
) -> Result<Arc<Account>, crate::delegated::probe::ProbeRefusal> {
    joined_as(registry, "A", init, 9, 9).await
}

/// Joins as socket `holder` with a possession proof verified on socket `verified`.
async fn joined_as(
    registry: &Arc<Registry>,
    user: &str,
    init: &InitPayload,
    verified: u64,
    holder: u64,
) -> Result<Arc<Account>, crate::delegated::probe::ProbeRefusal> {
    let permit = registry
        .probe_permit(user, init)?
        .verified_fixture(verified);
    registry
        .obtain_probed_join(
            user,
            init,
            holder,
            Some(("synthetic-valid-token".into(), u64::MAX)),
            Arc::new(|_| true),
            None,
            permit,
        )
        .await
}

// Sam 2026-11-15, "picking one switches at once": the newest explicit choice wins.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_explicit_cosigned_join_erases_the_delegated_key_and_audits_the_algo_stop() {
    tokio::task::LocalSet::new()
        .run_until(async {
            crate::audit::CAPTURED.with(|lines| *lines.borrow_mut() = Some(Vec::new()));
            let registry = tests::registry();
            let (resident_account, inbox) = resident(&registry, "A");
            let resident_account = testing::run_algos(
                resident_account,
                safe_cex_remote_signer::SignerLink::new(0, Arc::new(|_| false)),
                inbox,
            );
            let provider = resident_account.delegated().as_ref().unwrap().provider();
            let key = KeyRef("primary.signing".into());
            assert_eq!(
                provider.can_sign(&key, Algorithm::HmacSha256),
                Capability::Supported
            );

            let joined = verified_cosigned_join(&registry, &cosigned_join(true))
                .await
                .unwrap();
            assert!(!Arc::ptr_eq(&joined, &resident_account));
            assert!(
                joined.delegated().is_none(),
                "the rebuilt account signs through the browser"
            );
            assert_eq!(
                provider.can_sign(&key, Algorithm::HmacSha256),
                Capability::Unsupported,
                "the resident key is erased, not parked"
            );
            for _ in 0..50 {
                tokio::task::yield_now().await;
            }
            let lines = crate::audit::CAPTURED.with(|lines| lines.borrow_mut().take().unwrap());
            let stop = lines
                .iter()
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .find(|line| line["op"] == "terminateAll")
                .expect("the resident's algo stop is audited");
            assert_eq!(stop["origin"], "Cosigned was selected");
            registry.dispose(&joined, Disposal::PageDisposed);
        })
        .await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_cosigned_join_without_release_still_attaches_to_the_delegated_resident() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (resident_account, mut inbox) = resident(&registry, "A");
            let provider = resident_account.delegated().as_ref().unwrap().provider();
            let key = KeyRef("primary.signing".into());
            let joined = verified_cosigned_join(&registry, &cosigned_join(false))
                .await
                .unwrap();
            assert!(Arc::ptr_eq(&joined, &resident_account));
            assert_eq!(
                provider.can_sign(&key, Algorithm::HmacSha256),
                Capability::Supported
            );
            assert!(inbox.try_recv().is_err());
            registry.dispose(&joined, Disposal::PageDisposed);
        })
        .await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_release_from_a_stale_account_never_revokes_a_successor_sharing_the_resident() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (stale, _inbox) = resident(&registry, "A");
            let shared = stale.delegated().unwrap();
            let (successor, _successor_inbox) =
                resident_from(&registry, "A", Some("synthetic-key"), false, |_| {
                    shared.clone()
                });
            assert!(!Arc::ptr_eq(&stale, &successor));
            let (phone, frames) = capture();
            successor.hold(
                8,
                Live {
                    outbox: phone.clone(),
                    token: None,
                },
            );
            successor.confirm_signing_mode(8, &successor.name, Delegated, phone, Some("phone"));
            frames.lock().unwrap().clear();
            let provider = successor.delegated().unwrap().provider();
            let key = KeyRef("primary.signing".into());
            assert!(
                registry
                    .release_delegated(&stale, 0, Arc::new(|_| true))
                    .is_err()
            );
            assert_eq!(
                provider.can_sign(&key, Algorithm::HmacSha256),
                Capability::Supported
            );
            // Review B (round 4): a stale release must not bar, or tell, the live successor.
            assert!(!registry.delegated_barred("A", &delegated_reinit("phone")));
            assert!(
                !frames
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|frame| frame["d"]["data"][1]["reason"] == "mode_released"),
                "the successor's device is never told Cosigned was chosen"
            );
            registry.dispose(&successor, Disposal::PageDisposed);
        })
        .await;
}

fn capture() -> (Outbox, Arc<Mutex<Vec<Value>>>) {
    let frames = Arc::new(Mutex::new(Vec::new()));
    let sink = frames.clone();
    (
        Arc::new(move |frame: String| {
            sink.lock()
                .unwrap()
                .push(serde_json::from_str(&frame).unwrap());
            true
        }),
        frames,
    )
}

fn delegated_reinit(instance: &str) -> InitPayload {
    InitPayload {
        account_name: "synthetic-main".into(),
        exchange_name: "bybit".into(),
        key: "synthetic-key".into(),
        signing_mode: Some("delegated".into()),
        instance_id: Some(instance.into()),
        ..Default::default()
    }
}

fn delegated_claim(instance: &str) -> InitPayload {
    InitPayload {
        claim_delegated: Some(true),
        ..delegated_reinit(instance)
    }
}

/// Joins as socket `holder` with DELEGATED setup and a possession proof for it.
async fn delegated_joined_as(
    registry: &Arc<Registry>,
    init: &InitPayload,
    holder: u64,
) -> Result<Arc<Account>, crate::delegated::probe::ProbeRefusal> {
    let permit = registry.probe_permit("A", init)?.verified_fixture(holder);
    registry
        .obtain_probed_join(
            "A",
            init,
            holder,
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
}

// Review B on #3844: a backgrounded phone is parked, so its confirmation is gone; the
// bar must still refuse it, and lapse with the retention window it could return within.
#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn a_release_bars_a_parked_device_until_the_retention_window_lapses() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (resident_account, _inbox) = resident(&registry, "A");
            registry.park(
                "phone-resume".into(),
                "A",
                vec![(resident_account.clone(), 7)],
            );
            let joined = verified_cosigned_join(&registry, &cosigned_join(true))
                .await
                .unwrap();
            assert!(registry.delegated_barred("A", &delegated_reinit("registration-7")));
            advance(retention::DELEGATED_RETENTION + Duration::from_secs(1)).await;
            assert!(
                !registry.delegated_barred("A", &delegated_reinit("registration-7")),
                "the bar lapses after the retention window; a device returning later may hand its key over again"
            );
            registry.dispose(&joined, Disposal::PageDisposed);
        })
        .await;
}

// Review B on #3844: a stale device's ordinary handover must not quietly put the key back
// on the account the user just moved to Cosigned.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_released_account_is_not_quietly_upgraded_back_to_delegated() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (_resident_account, _inbox) = resident(&registry, "A");
            let joined = verified_cosigned_join(&registry, &cosigned_join(true))
                .await
                .unwrap();
            assert!(joined.delegated().is_none());
            let quiet = delegated_joined_as(&registry, &delegated_reinit("registration-7"), 11)
                .await
                .map(|account| account.delegated().is_some());
            assert!(!matches!(quiet, Ok(true)), "no quiet re-upgrade: {quiet:?}");
            assert!(joined.delegated().is_none(), "the account stays Cosigned");
            assert!(
                registry.delegated_barred("A", &delegated_reinit("registration-7")),
                "a quiet join leaves the bar in place"
            );
            // An in-flight signature keeps the in-place upgrade transiently Busy: a claim
            // that set up no Delegated mode.
            let in_flight = joined.signing.hold_signing_for_test();
            let chosen = delegated_joined_as(&registry, &delegated_claim("registration-7"), 12)
                .await
                .map(|account| account.delegated().is_some());
            drop(in_flight);
            assert!(
                matches!(
                    chosen,
                    Err(crate::delegated::probe::ProbeRefusal {
                        transient: true,
                        ..
                    })
                ),
                "the explicit choice passes the bar but the upgrade is busy: {chosen:?}"
            );
            assert!(
                registry.delegated_barred("A", &delegated_reinit("phone")),
                "a claim whose upgrade failed leaves the bar for every other device"
            );
            registry.dispose(&joined, Disposal::PageDisposed);
            let chosen = delegated_joined_as(&registry, &delegated_claim("registration-7"), 13)
                .await
                .unwrap();
            assert!(
                chosen.delegated().is_some(),
                "the explicit choice is Delegated"
            );
            assert!(
                !registry.delegated_barred("A", &delegated_reinit("phone")),
                "an established Delegated choice lifts the bar for every device"
            );
            registry.dispose(&chosen, Disposal::PageDisposed);
        })
        .await;
}

// Review B on #3844 (round 3): the proof can take seconds, and a Cosigned pick made
// meanwhile is the newer choice, so the claim may lift only the bar it saw on arrival.
#[tokio::test]
async fn a_release_during_a_claims_proof_is_the_newer_choice_and_keeps_its_bar() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let claim = delegated_claim("phone");
            let permit = registry
                .probe_permit("A", &claim)
                .unwrap()
                .verified_fixture(12);
            registry.bar_for_test("A", &claim);
            let joined = registry
                .obtain_probed_join(
                    "A",
                    &claim,
                    12,
                    Some(("synthetic-valid-token".into(), u64::MAX)),
                    Arc::new(|_| true),
                    Some(DelegatedPair::new(
                        claim.key.clone(),
                        "synthetic-secret".into(),
                        None,
                    )),
                    permit,
                )
                .await;
            assert!(joined.is_err(), "no Delegated account over a newer release");
            assert!(
                registry.delegated_barred("A", &delegated_reinit("phone")),
                "the newer release's bar stays"
            );
        })
        .await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_release_tells_every_other_delegated_registration_and_bars_its_silent_reupgrade() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (resident_account, _inbox) = resident(&registry, "A");
            let (phone, frames) = capture();
            resident_account.hold(
                8,
                Live {
                    outbox: phone.clone(),
                    token: None,
                },
            );
            resident_account.confirm_signing_mode(
                8,
                &resident_account.name,
                Delegated,
                phone,
                Some("phone"),
            );
            let (tab, tab_frames) = capture();
            resident_account.hold(
                10,
                Live {
                    outbox: tab.clone(),
                    token: None,
                },
            );
            resident_account.confirm_signing_mode(
                10,
                &resident_account.name,
                Cosigned,
                tab,
                Some("cosigned-tab"),
            );
            frames.lock().unwrap().clear();
            tab_frames.lock().unwrap().clear();
            let joined = verified_cosigned_join(&registry, &cosigned_join(true))
                .await
                .unwrap();
            assert!(
                !tab_frames
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|frame| frame["d"]["data"][1]["reason"] == "mode_released"),
                "a Cosigned registration is never refused as a released Delegated one"
            );
            let released: Vec<_> = frames
                .lock()
                .unwrap()
                .iter()
                .filter(|frame| frame["d"]["data"][1]["reason"] == "mode_released")
                .cloned()
                .collect();
            assert_eq!(
                released.len(),
                1,
                "the other device hears that Delegated stopped"
            );
            assert_eq!(released[0]["d"]["data"][1]["transient"], false);
            assert_eq!(
                released[0]["d"]["instanceId"], "phone",
                "tagged with the released registration, which awaits no reply"
            );
            for instance in ["phone", "registration-7", "a-fresh-exchange"] {
                assert!(
                    registry.delegated_barred("A", &delegated_reinit(instance)),
                    "{instance} is barred: the bar keys on the account, not the instance"
                );
            }
            assert!(
                !registry.delegated_barred("A", &delegated_claim("phone")),
                "an explicit Delegated choice may upgrade again"
            );
            assert!(!registry.delegated_barred("B", &delegated_reinit("phone")));
            registry.dispose(&joined, Disposal::PageDisposed);
        })
        .await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_release_without_this_sockets_proof_is_refused_and_keeps_the_key() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (resident_account, mut inbox) = resident(&registry, "A");
            let provider = resident_account.delegated().unwrap().provider();
            let key = KeyRef("primary.signing".into());
            assert!(
                joined_as(&registry, "A", &cosigned_join(true), 8, 9)
                    .await
                    .is_err()
            );
            assert_eq!(
                provider.can_sign(&key, Algorithm::HmacSha256),
                Capability::Supported
            );
            assert!(inbox.try_recv().is_err());
            registry.dispose(&resident_account, Disposal::PageDisposed);
        })
        .await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn another_users_release_never_touches_the_resident() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (resident_account, mut inbox) = resident(&registry, "A");
            let provider = resident_account.delegated().unwrap().provider();
            let key = KeyRef("primary.signing".into());
            if let Ok(other) = joined_as(&registry, "B", &cosigned_join(true), 9, 9).await {
                assert!(!Arc::ptr_eq(&other, &resident_account));
                registry.dispose(&other, Disposal::PageDisposed);
            }
            assert_eq!(
                provider.can_sign(&key, Algorithm::HmacSha256),
                Capability::Supported
            );
            assert!(inbox.try_recv().is_err());
            registry.dispose(&resident_account, Disposal::PageDisposed);
        })
        .await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_racing_release_and_plain_join_never_leave_a_delegated_key() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (resident_account, _inbox) = resident(&registry, "A");
            let provider = resident_account.delegated().unwrap().provider();
            let key = KeyRef("primary.signing".into());
            let (release, plain) = (cosigned_join(true), cosigned_join(false));
            let quiet = delegated_reinit("registration-7");
            let (released, attached, rejoined) = tokio::join!(
                joined_as(&registry, "A", &release, 9, 9),
                joined_as(&registry, "A", &plain, 10, 10),
                delegated_joined_as(&registry, &quiet, 11),
            );
            if registry.delegated_barred("A", &quiet) {
                assert!(
                    !rejoined
                        .as_ref()
                        .is_ok_and(|account| account.delegated().is_some()),
                    "a barred account never runs Delegated"
                );
            }
            assert_eq!(
                provider.can_sign(&key, Algorithm::HmacSha256),
                Capability::Unsupported
            );
            for account in registry.accounts.lock().unwrap().values() {
                assert!(
                    account.delegated().is_none(),
                    "no DELEGATED account survives the release"
                );
            }
            for account in [released.ok(), attached.ok(), rejoined.ok()]
                .into_iter()
                .flatten()
            {
                registry.dispose(&account, Disposal::PageDisposed);
            }
        })
        .await;
}

// Review B on #10541: the release stops TWAPs with no twap:complete, and the owner binding
// survives the rebuild, so a device's saved copy would restart under Cosigned.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_twap_the_release_stopped_is_never_restored_on_the_rebuilt_account() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (resident_account, _inbox) = resident(&registry, "A");
            resident_account.running.refresh(
                &[],
                &[serde_json::json!({"id": "released-twap", "status": "running"})],
                0,
            );
            let joined = verified_cosigned_join(&registry, &cosigned_join(true))
                .await
                .unwrap();
            assert!(joined.running.released_twap("released-twap"));
            assert!(!joined.running.released_twap("started-under-cosigned"));
            registry.dispose(&joined, Disposal::PageDisposed);
        })
        .await;
}

const TWAP_MARKET: &str = r#"{"id":"BTCUSDT","symbol":"BTCUSDT","base":"BTC","quote":"USDT","active":true,"precision":{"amount":0.001,"price":0.1},"limits":{"amount":{"min":0.001,"max":1000},"leverage":{"min":1,"max":100}},"isPerpetual":true}"#;

fn start_twap(account: &Account) {
    testing::algo_op(
        account,
        "twap:start",
        &format!(
            r#"{{"accountName":"{}","activeMarket":{TWAP_MARKET},"size":0.1,"duration":600,"ordersCount":10,"side":"buy","chaserDelay":500,"reduceOnly":false,"randomnessPercentage":0,"useLimitOrders":false,"useChaserOrders":false,"origin":"web"}}"#,
            account.name
        ),
    );
}

fn started_twap(account: &Account) -> String {
    let (jobs, _) = account.running.jobs();
    jobs.iter()
        .find(|job| job.kind == "twap")
        .expect("the TWAP started")
        .id
        .clone()
}

// Review B on #3844 @d401b068: a release on a lease-fenced account hands the host
// `RouterFence`, not `Dispose`, and that branch returned before it recorded its final list.
#[tokio::test]
async fn a_fenced_release_records_the_twaps_its_fence_stops() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let link = safe_cex_remote_signer::SignerLink::new(7, Arc::new(|_| true));
            let account = tests::held_account_counted(&registry, link, String::new(), None);
            tokio::time::sleep(Duration::from_millis(200)).await;
            start_twap(&account);
            tokio::time::sleep(Duration::from_millis(600)).await;
            let twap = started_twap(&account);
            // The release's snapshot missed it (started after), as in the queued-start race.
            account
                .running
                .mark_released(tokio::time::Instant::now() + RETAIN);
            account
                .algos
                .as_ref()
                .unwrap()
                .send(crate::algos::AlgoInput::RouterFence {
                    stopped: Box::new(|_| {}),
                })
                .unwrap();
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(
                account.running.released_twap(&twap),
                "a TWAP the fenced release stopped must not restore"
            );
        })
        .await;
}

// Review B on #3844 @d401b068: each release reset its account's single deadline, so an
// account that keeps cycling never lapsed and its id set only grew.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_earlier_releases_twaps_lapse_on_their_own_deadline() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (resident_account, _inbox) = resident(&registry, "A");
            let key = (
                resident_account.user.clone(),
                resident_account.registry_name().to_owned(),
            );
            registry.released_twaps.lock().unwrap().record(
                &key,
                ["earlier-twap".to_owned()],
                tokio::time::Instant::now() + Duration::from_millis(300),
            );
            resident_account.running.refresh(
                &[],
                &[serde_json::json!({"id": "released-twap", "status": "running"})],
                0,
            );
            let joined = verified_cosigned_join(&registry, &cosigned_join(true))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(400)).await;
            assert!(joined.running.released_twap("released-twap"));
            assert!(
                !joined.running.released_twap("earlier-twap"),
                "an earlier release's record outlived its own 48 h"
            );
            registry.dispose(&joined, Disposal::PageDisposed);
        })
        .await;
}

// Review B on #3844 @d401b068: the record is bounded per account, per id and per box.
#[test]
fn the_released_twap_record_is_bounded() {
    let mut record = ReleasedTwapRecord::default();
    let until = tokio::time::Instant::now() + RETAIN;
    let key = ("A".to_owned(), "acct".to_owned());
    for cycle in 0..10 {
        record.record(&key, (0..20).map(|n| format!("{cycle}-{n}")), until);
    }
    record.record(&key, ["x".repeat(129)], until);
    assert_eq!(record.len(), (1, 64), "ids per account are capped");
    assert!(
        !record.contains(&key, &"x".repeat(129)),
        "an oversized id is not kept"
    );
    for user in 0..5000 {
        record.record(
            &(user.to_string(), "acct".to_owned()),
            ["t".to_owned()],
            until,
        );
    }
    assert_eq!(record.len().0, 4096, "accounts per box are capped");
}

// Review B on #3844 @d401b068: nothing failed if the release stopped marking `Running`.
// The release's snapshot is stale here, so only the host's final list can record the TWAP.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_release_records_a_twap_its_snapshot_missed() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (resident_account, inbox) = resident(&registry, "A");
            let resident_account = testing::run_algos(
                resident_account,
                safe_cex_remote_signer::SignerLink::new(0, Arc::new(|_| false)),
                inbox,
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
            start_twap(&resident_account);
            tokio::time::sleep(Duration::from_millis(600)).await;
            let twap = started_twap(&resident_account);
            resident_account.running.refresh(&[], &[], 0);
            let joined = verified_cosigned_join(&registry, &cosigned_join(true))
                .await
                .unwrap();
            for _ in 0..50 {
                tokio::task::yield_now().await;
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(
                joined.running.released_twap(&twap),
                "the host records the TWAP its Dispose stops"
            );
            registry.dispose(&joined, Disposal::PageDisposed);
        })
        .await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn delegated_resident_capacity_refuses_publication_without_evicting_live_accounts() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let mut live = Vec::new();
            for index in 0..64 {
                live.push(
                    resident_with_identity(&registry, "alice", Some(&format!("key-{index}"))).0,
                );
            }
            let (candidate, _inbox) = resident_with_identity(&registry, "alice", Some("new-key"));
            registry
                .accounts
                .lock()
                .unwrap()
                .remove(&(candidate.user.clone(), candidate.registry_name().to_owned()));
            let mut attempt = registry
                .begin_init(
                    "alice",
                    candidate.registry_name(),
                    false,
                    &candidate.fingerprint,
                    None,
                )
                .unwrap();
            assert!(
                attempt.publish(&registry.accounts, &candidate).is_err(),
                "a new resident must refuse at the per-user limit"
            );
            assert_eq!(registry.account_count(), 64);
            for account in live {
                assert!(account.handle.disposal_cause().is_none());
                assert!(account.delegated().is_some());
            }
        })
        .await;
}

/// The holder `resident` adds, parked: the account is held, but by no live client.
fn park(account: &Account, id: u64) {
    account.holders.lock().unwrap().by_id.insert(id, None);
}

/// The holds recorded for a client that maintains, as the resident's settle check reads them.
fn seen(account: &Account) -> u64 {
    account.holders.lock().unwrap().maintaining_holds
}

/// `seen`, read by a resident under the account's gate.
fn counted(account: &Arc<Account>) -> impl Fn() -> u64 + 'static {
    let account = account.clone();
    move || seen(&account)
}

fn auto_stop_gate(registry: &Registry, account: &Arc<Account>) -> crate::resident_auto_stop::Gate {
    *account.algo_owner.lock().unwrap() = Some(Arc::downgrade(account));
    resident_auto_stop_gate_when(
        true,
        false,
        &account.signing,
        &account.algo_owner,
        &registry.accounts,
        Default::default(),
    )
    .unwrap()
}

/// TEAL-835: the resident Auto SL gate follows the box flag, the resident key and publication,
/// and holds the signer and account weakly.
#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn resident_auto_stop_gate_follows_the_flag_the_resident_key_and_publication() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (account, _inbox) = resident(&registry, "A");
            let gate = |enabled, public_only| {
                resident_auto_stop_gate_when(
                    enabled,
                    public_only,
                    &account.signing,
                    &account.algo_owner,
                    &registry.accounts,
                    Default::default(),
                )
            };
            assert!(gate(false, false).is_none(), "the flag off builds no gate");
            assert!(gate(true, false).is_some(), "the flag on builds one");
            assert!(gate(true, true).is_none(), "a public-only account has none");
            let (signers, accounts) = (
                Arc::strong_count(&account.signing),
                Arc::strong_count(&account),
            );
            let delegated = auto_stop_gate(&registry, &account);
            assert_eq!(
                (
                    Arc::strong_count(&account.signing),
                    Arc::strong_count(&account)
                ),
                (signers, accounts),
                "held weakly"
            );
            assert!((delegated.may_write)());
            let unpublished = resident_auto_stop_gate_when(
                true,
                false,
                &account.signing,
                &Arc::default(),
                &registry.accounts,
                Default::default(),
            )
            .unwrap();
            assert!(
                !(unpublished.may_write)(),
                "never before its account is published"
            );

            // a COSIGNED account has no resident key
            let (cosigned, _inbox) = testing::account_on(
                testing::HeldLoad {
                    placed: Arc::default(),
                    load_after_ms: None,
                    ticker: false,
                },
                ("B", "synthetic-main", "bybit"),
                Some(SignerLink::new(0, Arc::new(|_| false))),
                "fingerprint".into(),
                Arc::new(crate::algos::Running::new(registry.algos_ended.clone())),
            );
            assert!(!(auto_stop_gate(&registry, &cosigned).may_write)());
            registry.dispose(&account, Disposal::PageDisposed);
            assert!(!(delegated.may_write)());
        })
        .await;
}

/// TEAL-835 (CodeRabbit r4972466793): a settings rebuild retires the old account while its
/// successor keeps the shared resident key signing. The old algo host reads its `Dispose` only
/// later; until then its resident must write nothing, so the fence is the retirement itself.
#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn a_retired_resident_writes_nothing_before_its_dispose_arrives() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (account, mut inbox) = resident(&registry, "A");
            park(&account, 7);
            let resident = account.delegated().as_ref().unwrap().clone();
            let provider = resident.provider();
            let gate = auto_stop_gate(&registry, &account);
            assert_eq!(
                crate::resident_auto_stop::tests::placements_under(gate.clone(), counted(&account))
                    .await,
                1,
                "control: the published resident places its stop"
            );

            let running = Arc::new(crate::algos::Running::new(registry.algos_ended.clone()));
            let (mut successor, _successor_inbox) = testing::account_on(
                testing::HeldLoad {
                    placed: Arc::default(),
                    load_after_ms: Some(0.),
                    ticker: true,
                },
                ("A", &account.name, &account.venue),
                None,
                "changed-settings".into(),
                running,
            );
            let inner = Arc::get_mut(&mut successor).unwrap();
            inner.identity = account.identity.clone();
            inner.public_only = false;
            inner.signing.set_test_resident(resident);
            testing::register(&registry, &successor);
            registry.stop_for_new_settings(&account, Arc::new(|_| true), Disposal::SettingsChanged);

            assert!(
                inbox.try_recv().is_ok(),
                "its Dispose is queued, not yet read"
            );
            assert_eq!(
                provider.can_sign(&KeyRef("primary.signing".into()), Algorithm::HmacSha256),
                Capability::Supported,
                "the successor keeps the shared key signing"
            );
            assert_eq!(
                crate::resident_auto_stop::tests::placements_under(gate, counted(&account)).await,
                0,
                "the retired resident writes nothing"
            );
            assert!((auto_stop_gate(&registry, &successor).may_write)());
            registry.dispose(&successor, Disposal::PageDisposed);
        })
        .await;
}

/// TEAL-835 (Codex 2): a resident Auto SL write holds the resident key from before it is queued
/// until it settles, so a return to COSIGNED in place refuses Busy rather than the browser
/// signing it; once the write settles the return is no longer held back.
#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn a_return_to_cosigned_waits_for_a_resident_auto_stop_write() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (account, _inbox) = resident(&registry, "A");
            park(&account, 7);
            let gate = auto_stop_gate(&registry, &account);
            let write =
                (gate.admit)(1, seen(&account), &mut || {}).expect("the resident may write");
            assert!(matches!(
                account.signing.return_to_browser(7, Arc::new(|_| true)),
                Err(crate::envelope::ModeTransitionRefusal::Busy)
            ));
            drop(write);
            assert!(!matches!(
                account.signing.return_to_browser(7, Arc::new(|_| true)),
                Err(crate::envelope::ModeTransitionRefusal::Busy)
            ));
            registry.dispose(&account, Disposal::PageDisposed);
            assert!(
                (gate.admit)(1, seen(&account), &mut || {}).is_none(),
                "no write once the key is gone"
            );
        })
        .await;
}

/// TEAL-835 (CodeRabbit, #4417): the registry installs a replacement before it disposes the old
/// account's holders. In that window the old resident must admit no write, though its holders
/// are not yet disposed and the shared key still signs.
#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn a_replaced_resident_admits_no_write_before_its_holders_are_disposed() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (account, _inbox) = resident(&registry, "A");
            park(&account, 7);
            let resident = account.delegated().as_ref().unwrap().clone();
            let gate = auto_stop_gate(&registry, &account);
            assert!((gate.may_write)());
            drop(
                (gate.admit)(1, seen(&account), &mut || {})
                    .expect("control: the published resident writes"),
            );

            let running = Arc::new(crate::algos::Running::new(registry.algos_ended.clone()));
            let (mut successor, _successor_inbox) = testing::account_on(
                testing::HeldLoad {
                    placed: Arc::default(),
                    load_after_ms: Some(0.),
                    ticker: true,
                },
                ("A", &account.name, &account.venue),
                None,
                "changed-settings".into(),
                running,
            );
            let inner = Arc::get_mut(&mut successor).unwrap();
            inner.identity = account.identity.clone();
            inner.public_only = false;
            inner.signing.set_test_resident(resident);
            testing::register(&registry, &successor);

            assert!(
                !account.holders.lock().unwrap().disposed,
                "not yet disposed"
            );
            let mut queued = 0;
            assert!((gate.admit)(1, seen(&account), &mut || queued += 1).is_none());
            assert_eq!(queued, 0);
            assert!(!(gate.may_write)());
            assert!((auto_stop_gate(&registry, &successor).may_write)());
            registry.dispose(&successor, Disposal::PageDisposed);
            registry.dispose(&account, Disposal::PageDisposed);
        })
        .await;
}

/// TEAL-835 (CodeRabbit, #4417): a round on a revision older than the account's newest delivered
/// one is refused at admission, in the same locked step that queues the write.
#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn a_round_on_an_older_revision_is_refused_at_admission() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (account, mut inbox) = resident(&registry, "A");
            park(&account, 7);
            let gate = auto_stop_gate(&registry, &account);
            assert!(
                account.deliver_risk_policy(crate::resident_auto_stop::Delivery {
                    revision: 2,
                    ..Default::default()
                })
            );
            assert!(inbox.try_recv().is_ok(), "the resident took it");
            let mut queued = 0;
            assert!(
                (gate.admit)(1, seen(&account), &mut || queued += 1).is_none(),
                "revision 2 is newer"
            );
            assert_eq!(queued, 0);
            let write = (gate.admit)(2, seen(&account), &mut || queued += 1);
            assert!(write.is_some(), "control: the newest revision writes");
            assert_eq!(queued, 1);
            drop(write);
            registry.dispose(&account, Disposal::PageDisposed);
        })
        .await;
}

/// TEAL-835 (Codex r3 8, #4417): a write is queued under the registry's accounts lock and the
/// account's holders lock, the locks a replacement and a delivered revision publish under, so
/// neither can land between the admission's checks and its enqueue. And a delivery waits for an
/// admission in progress.
#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn a_resident_write_is_queued_under_the_locks_publication_takes() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (account, _inbox) = resident(&registry, "A");
            park(&account, 7);
            let gate = auto_stop_gate(&registry, &account);
            let mut locked = None;
            let write = (gate.admit)(1, seen(&account), &mut || {
                locked = Some((registry.accounts.is_locked(), account.holders.is_locked()));
            });
            assert!(write.is_some());
            assert_eq!(locked, Some((true, true)));
            drop(write);

            let holders = account.holders.lock().unwrap();
            let delivering = {
                let account = account.clone();
                std::thread::spawn(move || {
                    account.deliver_risk_policy(crate::resident_auto_stop::Delivery {
                        revision: 2,
                        ..Default::default()
                    })
                })
            };
            std::thread::sleep(Duration::from_millis(100));
            assert_eq!(
                account.running.risk_revision(),
                0,
                "not published while the holders lock is held"
            );
            drop(holders);
            delivering.join().unwrap();
            assert_eq!(account.running.risk_revision(), 2);
            registry.dispose(&account, Disposal::PageDisposed);
        })
        .await;
}

/// TEAL-835 (Codex r2 5): a write is admitted, its signer held and the command queued in one
/// step under the holders lock: with a client live nothing is queued, and parked it is.
#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn a_resident_write_is_queued_only_while_no_client_holds_the_account_live() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (account, _inbox) = resident(&registry, "A");
            let gate = auto_stop_gate(&registry, &account);
            let mut queued = 0;
            assert!(
                (gate.admit)(1, seen(&account), &mut || queued += 1).is_none(),
                "holder 7 is live"
            );
            assert_eq!(queued, 0, "a refused write queues nothing");
            park(&account, 7);
            let write = (gate.admit)(1, seen(&account), &mut || queued += 1);
            assert!(write.is_some());
            assert_eq!(queued, 1);
            drop(write);
            registry.dispose(&account, Disposal::PageDisposed);
        })
        .await;
}

/// TEAL-835: with `TEALSTREET_RESIDENT_AUTO_STOP=0` a DELEGATED account's algo host runs no
/// resident: no task holding the account, no signer reference, and a delivered policy reaches
/// nothing. The control is the flag on, its default since Sam's 2026-12-18 decision.
#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn with_the_flag_off_a_delegated_account_runs_no_resident() {
    for flag_on in [false, true] {
        tokio::task::LocalSet::new()
            .run_until(async {
                let registry = tests::registry();
                let (account, inbox) = resident(&registry, "A");
                park(&account, 7);
                let (owners, signers) = (
                    Arc::strong_count(&account.algo_owner),
                    Arc::strong_count(&account.signing),
                );
                let gate = resident_auto_stop_gate_when(
                    flag_on,
                    false,
                    &account.signing,
                    &account.algo_owner,
                    &registry.accounts,
                    Default::default(),
                );
                assert_eq!(gate.is_some(), flag_on);
                let link = SignerLink::new(7, Arc::new(|_| true));
                let account = testing::run_algos_with(account, link, inbox, None, gate);
                tokio::time::sleep(Duration::from_millis(200)).await;
                assert!(
                    account
                        .algos
                        .as_ref()
                        .unwrap()
                        .send(crate::algos::AlgoInput::RiskPolicy(Box::new(
                            crate::resident_auto_stop::Delivery {
                                revision: 1,
                                ..Default::default()
                            }
                        )))
                        .is_ok()
                );
                tokio::time::sleep(Duration::from_secs(12)).await;
                assert_eq!(
                    Arc::strong_count(&account.signing),
                    signers,
                    "flag_on={flag_on}: never a signer reference"
                );
                // the host's reach holds the owner slot twice; a resident's gate holds it too
                assert_eq!(
                    Arc::strong_count(&account.algo_owner) > owners + 2,
                    flag_on,
                    "flag_on={flag_on}: {} owners against {owners}",
                    Arc::strong_count(&account.algo_owner)
                );
                registry.dispose(&account, Disposal::PageDisposed);
            })
            .await;
    }
}

/// TEAL-872..874: the authority a resident write goes out under is read again at each signature
/// and IO handoff, so a write already queued is fenced: it ends once a newer revision is
/// delivered (TEAL-873), a client holds the account live or the account is retired (TEAL-874),
/// or the resident key can no longer sign (TEAL-872). Each has its control.
#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn a_queued_resident_write_is_fenced_by_its_authority() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (account, mut inbox) = resident(&registry, "A");
            let live = account
                .holders
                .lock()
                .unwrap()
                .by_id
                .get_mut(&7)
                .unwrap()
                .take();
            let gate = auto_stop_gate(&registry, &account);
            let authority = (gate.authority)(1, seen(&account)).expect("the resident may write");
            assert!(
                authority().is_some(),
                "control: queued on the newest revision"
            );

            assert!(
                account.deliver_risk_policy(crate::resident_auto_stop::Delivery {
                    revision: 2,
                    ..Default::default()
                })
            );
            assert!(authority().is_none(), "revision 2 was delivered after it");
            assert!(inbox.try_recv().is_ok(), "the resident took it");
            let authority = (gate.authority)(2, seen(&account)).unwrap();
            assert!(authority().is_some(), "control: a write on revision 2");

            *account.holders.lock().unwrap().by_id.get_mut(&7).unwrap() = live;
            assert!(authority().is_none(), "a client holds the account live");
            park(&account, 7);
            assert!(authority().is_some(), "control: parked again");

            // #4464 review J2: a maintaining client held the account since and left again
            account.holders.lock().unwrap().maintaining_holds += 1;
            assert!(authority().is_none(), "a maintaining client came and went");
            let authority = (gate.authority)(2, seen(&account)).unwrap();
            assert!(
                authority().is_some(),
                "control: a write authorized after it"
            );

            let guard = authority().unwrap();
            assert!(
                crate::accounts::testing::signer_busy(&account),
                "a held guard holds a return to the browser off"
            );
            drop(guard);
            registry.dispose(&account, Disposal::PageDisposed);
            assert!(authority().is_none(), "the account is retired");

            let (other, _inbox) = resident(&registry, "B");
            park(&other, 7);
            let gate = auto_stop_gate(&registry, &other);
            let authority = (gate.authority)(0, seen(&other)).unwrap();
            assert!(authority().is_some(), "control");
            other.delegated().unwrap().revoke();
            assert!(authority().is_none(), "the resident key is erased");
            registry.dispose(&other, Disposal::PageDisposed);
        })
        .await;
}

/// TEAL-656: a delivery at the same revision (a trader's claim or exclusion) fences the resident too:
/// from ingress until the resident applied it nothing new is admitted and nothing queued is sent.
#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn a_delivery_the_resident_has_not_applied_fences_its_writes() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (account, mut inbox) = resident(&registry, "A");
            park(&account, 7);
            let gate = auto_stop_gate(&registry, &account);
            let deliver = || {
                account.deliver_risk_policy(crate::resident_auto_stop::Delivery {
                    revision: 1,
                    ..Default::default()
                })
            };
            assert!(deliver());
            drop(inbox.try_recv());
            let authority = (gate.authority)(1, seen(&account)).unwrap();
            assert!(authority().is_some(), "control: applied");
            assert!(deliver());
            assert!(authority().is_none());
            assert!((gate.admit)(1, seen(&account), &mut || {}).is_none());
            let taken = inbox.try_recv();
            assert!(authority().is_none(), "taken, not applied yet");
            drop(taken);
            assert!(authority().is_some());
            assert!((gate.admit)(1, seen(&account), &mut || {}).is_some());
            registry.dispose(&account, Disposal::PageDisposed);
        })
        .await;
}

/// #4464 review J2 (b6fa480d): a maintaining page that joins, queues its own stop and leaves
/// after the resident's settle check read the holder count, but before its send authority, is
/// refused: admission and the engine's claim compare against the count the settle check read,
/// not a fresh one taken after the page came and went. The control is the same round with no
/// page slipping in, which places.
#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn a_maintaining_page_slipping_in_after_the_settle_check_refuses_the_write() {
    for slips in [false, true] {
        tokio::task::LocalSet::new()
            .run_until(async {
                let registry = tests::registry();
                let (account, _inbox) = resident(&registry, "A");
                park(&account, 7);
                let mut gate = auto_stop_gate(&registry, &account);
                let (authority, page) =
                    (gate.authority.clone(), (registry.clone(), account.clone()));
                let slipped = Arc::new(std::sync::atomic::AtomicBool::new(false));
                // the resident reads its send authority right after the settle check passes
                gate.authority = Arc::new(move |revision, maintaining| {
                    if slips && !slipped.swap(true, std::sync::atomic::Ordering::SeqCst) {
                        let (registry, account) = &page;
                        let (out, _frames) = capture();
                        assert_eq!(
                            account.hold_registration(
                                41,
                                out,
                                None,
                                &account.name,
                                crate::envelope::AccountSigningMode::Delegated,
                            ),
                            HoldOutcome::Held,
                            "the page maintains Auto SL itself"
                        );
                        // it queues its own stop on its socket and leaves before the resident reads again
                        registry.release(account, 41, Disposal::SocketClosed);
                    }
                    authority(revision, maintaining)
                });
                assert_eq!(
                    crate::resident_auto_stop::tests::placements_under(gate, counted(&account))
                        .await,
                    usize::from(!slips),
                    "slips={slips}"
                );
                registry.dispose(&account, Disposal::PageDisposed);
            })
            .await;
    }
}

/// TEAL-873 (c): the one ingress publishes a policy's revision to the account before its algo
/// host reads it, and the resident's gate reads it from there.
#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn a_delivered_policy_publishes_its_revision_before_the_host_reads_it() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (account, mut inbox) = resident(&registry, "A");
            let gate = auto_stop_gate(&registry, &account);
            assert_eq!((gate.delivered)(), 0);
            let delivery = |revision| crate::resident_auto_stop::Delivery {
                revision,
                ..Default::default()
            };
            assert!(account.deliver_risk_policy(delivery(3)));
            assert!(account.deliver_risk_policy(delivery(2)));
            assert_eq!((gate.delivered)(), 3, "the newest, not the last");
            for revision in [3, 2] {
                assert!(matches!(
                    inbox.try_recv(),
                    Ok(crate::algos::AlgoInput::RiskPolicy(delivered)) if delivered.revision == revision
                ));
            }
            registry.dispose(&account, Disposal::PageDisposed);
        })
        .await;
}

/// TEAL-1054: saved settings reach an account only under the name a page gave it, never older than
/// what is known, and the same ones once.
#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn saved_settings_reach_an_account_a_page_named_and_only_as_news() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (account, mut inbox) = resident(&registry, "A");
            let row =
                |revision: u64, mode: serde_json::Value| -> crate::event_link::risk_settings::Row {
                    serde_json::from_value(serde_json::json!({
                        "owner": "A", "revision": revision, "mode": mode,
                        "plannedStops": {}, "frozen": {}, "excluded": {}, "owned": {},
                        "autoStopOffAt": 5.0,
                    }))
                    .unwrap()
                };
            let on = serde_json::json!({ "enabled": true, "autoStopLoss": true });
            let mut heard = || match inbox.try_recv() {
                Ok(crate::algos::AlgoInput::RiskPolicy(policy)) => Some((
                    policy.revision,
                    policy.mode["autoStopLoss"] == true,
                    policy.saved,
                )),
                _ => None,
            };
            account.take_saved_risk_settings(&row(3, on.clone()));
            assert_eq!(heard(), None, "no page named it yet");
            account.running.note_page_risk("main");
            account.take_saved_risk_settings(&row(3, on.clone()));
            assert_eq!(heard(), Some((3, true, true)));
            account.take_saved_risk_settings(&row(3, on.clone()));
            assert_eq!(heard(), None, "the same again");
            // no saved row is revision 0 and reads as off: it never outranks what is known
            account.take_saved_risk_settings(&row(0, serde_json::Value::Null));
            assert_eq!(heard(), None);
            account.take_saved_risk_settings(&row(4, serde_json::json!({ "enabled": false })));
            assert_eq!(heard(), Some((4, false, true)));
            registry.dispose(&account, Disposal::PageDisposed);
        })
        .await;
}

/// #4464 review A3/B3: an entry whose resident confirmed stops is kept for a rebuild that disposes
/// the old account before building the new one, when no account holds the entry meanwhile. Its
/// control is an entry with nothing held or confirmed, which is dropped.
#[test]
fn an_entry_with_confirmed_stops_outlives_its_accounts() {
    let registry = tests::registry();
    crate::resident_auto_stop::tests::confirm(&registry.resident_holds("A", "key"), "auto-1");
    drop(registry.resident_holds("B", "key"));
    let _ = registry.resident_holds("C", "key");
    let kept = registry.resident_holds.lock().unwrap();
    assert!(kept.contains_key(&("A".to_owned(), "key".to_owned())));
    assert!(
        !kept.contains_key(&("B".to_owned(), "key".to_owned())),
        "control"
    );
}

/// TEAL-875 (e, same box): every account built for one identity shares its resident's holds;
/// an entry nothing uses and that holds nothing is dropped.
#[test]
fn a_rebuilt_account_shares_its_residents_holds() {
    let registry = tests::registry();
    let first = registry.resident_holds("A", "key");
    assert!(Arc::ptr_eq(&first, &registry.resident_holds("A", "key")));
    assert!(!Arc::ptr_eq(&first, &registry.resident_holds("B", "key")));
    assert!(!Arc::ptr_eq(&first, &registry.resident_holds("A", "other")));
    drop(first);
    let _ = registry.resident_holds("C", "key");
    assert_eq!(
        registry.resident_holds.lock().unwrap().len(),
        1,
        "only the entry just taken"
    );
}
