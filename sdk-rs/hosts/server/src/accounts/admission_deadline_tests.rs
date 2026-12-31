use super::*;
use safe_cex_engine::request_budget::RequestClass;
use safe_cex_remote_signer::SIGN_TIMEOUT;
use std::future::Future;
use std::task::Poll;

async fn assert_probe_deadline(delegated: bool) {
    let mut registry = Registry::new(
        EngineThreads::start(1).unwrap(),
        Duration::from_millis(1),
        Duration::from_secs(60),
    );
    registry.pacer = crate::pacing::Pacer::new(1, Duration::ZERO);
    // Hold the global pacing boundary beyond this proof's existing deadline.
    registry.pacer.defer_for_test(Duration::from_secs(40));
    let init = InitPayload {
        account_name: "paced-proof".into(),
        exchange_name: "bybit".into(),
        key: "synthetic-key".into(),
        signing_mode: Some(if delegated { "delegated" } else { "cosigned" }.into()),
        ..Default::default()
    };
    let credentials: Credentials =
        serde_json::from_str(r#"{"key":"synthetic-key","secret":"synthetic-secret"}"#).unwrap();
    let link = (!delegated).then(|| {
        SignerLink::new(
            7,
            Arc::new(|_| panic!("paced proof cannot request a signature")),
        )
    });
    let permit = registry.probe_permit("alice", &init).unwrap();
    let proof = registry.probe_join(
        "alice",
        &init,
        Some(("synthetic-token".into(), now_ms() + 60_000)),
        delegated.then_some(&credentials),
        link,
        7,
        permit,
    );
    tokio::pin!(proof);
    assert!(
        std::future::poll_fn(|cx| Poll::Ready(proof.as_mut().poll(cx)))
            .await
            .is_pending()
    );

    tokio::time::advance(Duration::from_secs(30)).await;
    assert!(
        std::future::poll_fn(|cx| Poll::Ready(proof.as_mut().poll(cx)))
            .await
            .is_pending(),
        "the signing and private-read budgets must both remain available"
    );
    let budget = SIGN_TIMEOUT + Duration::from_millis(u64::from(RequestClass::Read.budget_ms()));
    tokio::time::advance(budget - Duration::from_secs(30) - Duration::from_millis(1)).await;
    assert!(
        std::future::poll_fn(|cx| Poll::Ready(proof.as_mut().poll(cx)))
            .await
            .is_pending()
    );
    // Tokio's timer wheel has millisecond resolution.
    tokio::time::advance(Duration::from_millis(2)).await;
    let Poll::Ready(Err(error)) =
        std::future::poll_fn(|cx| Poll::Ready(proof.as_mut().poll(cx))).await
    else {
        panic!("the composed admission deadline must refuse the join");
    };
    assert!(error.transient);
    assert!(registry.pending_inits.lock().unwrap().is_empty());
    assert!(registry.accounts.lock().unwrap().is_empty());
    assert_eq!(registry.threads.accounts(), 0);
}

#[tokio::test(start_paused = true)]
async fn cosigned_probe_deadline_uses_existing_budgets() {
    assert_probe_deadline(false).await;
}

#[tokio::test(start_paused = true)]
async fn delegated_probe_deadline_uses_existing_budgets() {
    assert_probe_deadline(true).await;
}

#[tokio::test(start_paused = true)]
async fn local_admission_deadline_never_expires_an_admitted_accounts_io_guard() {
    let authority = InitAuthority {
        current: Arc::new(AtomicBool::new(true)),
        lease: None,
        probe_lease: None,
        admission_expires_at: None,
        probe_current: Some(Arc::new(AtomicBool::new(true))),
        probe_deadline: Some(tokio::time::Instant::now() + Duration::from_secs(1)),
        proved_registration: None,
    };
    assert!(authority.check_admission().is_ok());
    tokio::time::advance(Duration::from_secs(2)).await;
    assert!(
        authority.check().is_ok(),
        "a completed admission deadline must not fence the live account's continuing IO"
    );
    assert!(
        authority.check_admission().is_err(),
        "late account attachment must still refuse"
    );
}

#[tokio::test]
async fn different_credentials_share_the_users_proof_concurrency_bound() {
    let registry = Registry::new(
        EngineThreads::start(1).unwrap(),
        Duration::from_millis(1),
        Duration::from_secs(60),
    );
    let mut permits = Vec::new();
    for index in 0..8 {
        let init = InitPayload {
            exchange_name: "bybit".into(),
            key: format!("key-{index}"),
            ..Default::default()
        };
        permits.push(registry.probe_permit("alice", &init).unwrap());
    }
    let init = InitPayload {
        exchange_name: "bybit".into(),
        key: "another-key".into(),
        ..Default::default()
    };
    let Err(refusal) = registry.probe_permit("alice", &init) else {
        panic!("the per-user work limit must refuse another credential");
    };
    assert!(refusal.transient);
    assert!(matches!(refusal.stage, RefusalStage::Capacity));
    assert_eq!(
        refusal.error_kind,
        Some(safe_cex_engine::ErrorKind::RateLimited)
    );
    assert!(registry.probe_permit("bob", &init).is_ok());
    drop(permits);
    assert!(registry.probe_permit("alice", &init).is_ok());
}

#[tokio::test(start_paused = true)]
async fn canceled_proof_task_and_timeout_return_the_users_admission_place() {
    for canceled in [true, false] {
        let registry = Registry::new(
            EngineThreads::start(1).unwrap(),
            Duration::from_millis(1),
            Duration::from_secs(60),
        );
        registry.pacer.defer_for_test(Duration::from_secs(40));
        let registry = Arc::new(registry);
        let make = |key: &str| InitPayload {
            exchange_name: "bybit".into(),
            key: key.into(),
            ..Default::default()
        };
        let mut held = Vec::new();
        for index in 0..7 {
            held.push(
                registry
                    .probe_permit("alice", &make(&format!("held-{index}")))
                    .unwrap(),
            );
        }
        let init = make("waiting");
        let permit = registry.probe_permit("alice", &init).unwrap();
        assert!(registry.probe_permit("alice", &make("next")).is_err());
        let work = registry.clone();
        let task = tokio::spawn(async move {
            work.probe_join(
                "alice",
                &init,
                Some(("synthetic-token".into(), now_ms() + 120_000)),
                None,
                Some(SignerLink::new(
                    7,
                    Arc::new(|_| panic!("no proof IO while paced")),
                )),
                7,
                permit,
            )
            .await
        });
        tokio::task::yield_now().await;
        if canceled {
            task.abort();
            assert!(matches!(task.await, Err(error) if error.is_cancelled()));
        } else {
            tokio::time::advance(proof_timeout() + Duration::from_millis(2)).await;
            assert!(task.await.unwrap().is_err());
        }
        assert!(registry.probe_permit("alice", &make("next")).is_ok());
        assert!(registry.probe_permit("bob", &make("next")).is_ok());
        drop(held);
    }
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn existing_delegated_public_join_waits_for_pacing_and_reuses_its_resident() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = Registry::new(
                EngineThreads::start(1).unwrap(),
                Duration::from_millis(1),
                Duration::from_secs(60),
            );
            registry.pacer.defer_for_test(Duration::from_secs(1));
            let mut scalar = [0; 32];
            scalar[31] = 1;
            let public = format!(
                "0x{}",
                safe_cex_crypto::hex(&safe_cex_crypto::starknet::public_key_bytes(&scalar))
            );
            let init = InitPayload {
                account_name: "paced-existing".into(),
                exchange_name: "paradex".into(),
                key: public.clone(),
                subkey_address: Some(public.clone()),
                paradex_address: Some("0x123".into()),
                signing_mode: Some("delegated".into()),
                ..Default::default()
            };
            let credentials: Credentials = serde_json::from_str(
                &json!({
                    "key": public,
                    "secret": "",
                    "signingKey": format!("0x{:064x}", 1),
                })
                .to_string(),
            )
            .unwrap();
            let resident = prepare_delegated(&init, credentials.pair())
                .unwrap()
                .resident;
            let account = testing::trading_account(&registry, "alice", &init);
            account.signing.set_test_resident(resident);
            let permit = registry.probe_permit("alice", &init).unwrap();
            assert!(matches!(permit.strategy, ProofStrategy::PrivateStartup));
            let work = registry.probe_join(
                "alice",
                &init,
                Some(("synthetic-token".into(), now_ms() + 60_000)),
                Some(&credentials),
                None,
                7,
                permit,
            );
            tokio::pin!(work);
            assert!(
                std::future::poll_fn(|cx| Poll::Ready(work.as_mut().poll(cx)))
                    .await
                    .is_pending(),
                "an existing resident join must use the common pacing boundary"
            );
            tokio::time::advance(Duration::from_secs(1)).await;
            let proof = work.await.unwrap();
            let joined = proof
                .public_join
                .as_ref()
                .unwrap()
                .account
                .upgrade()
                .unwrap();
            assert!(Arc::ptr_eq(&joined, &account));
            assert_eq!(registry.account_count(), 1);
        })
        .await;
}
