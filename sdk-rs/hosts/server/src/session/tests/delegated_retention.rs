// The protected signer store is Linux-only, so tests that need it are Linux-only too.
#![cfg_attr(not(target_os = "linux"), allow(dead_code, unused_imports))]
// Rule 5 (Sam, 2026-11-20): display wording only; outcome and no-retry checks stay.
use super::*;
use safe_cex_engine::signing::{Algorithm, Capability, KeyRef};

#[cfg(target_os = "linux")]
#[tokio::test]
async fn stopped_delegated_account_is_released_by_resumable_session_close() {
    let f = fixture().await;
    let (mut alice, _sent) = user_session(f.registry.clone(), "alice");
    let mut ready = alice.take_verified();
    let init = payload(&mut alice, Some("stopped-registration"));
    alice.init(init).await.unwrap();
    finish(&mut alice, &mut ready).await;
    let account = f.registry.held("alice", "acct", alice.socket).unwrap();
    let holder = alice.socket;
    let provider = account.delegated().as_ref().unwrap().provider();
    assert!(alice.identity.resumable);
    assert!(!alice.moved);

    assert!(f.registry.drain(Duration::from_secs(5)).await);
    assert_eq!(
        f.registry.account_count(),
        1,
        "keep stop-notice delivery live"
    );
    assert_eq!(
        provider.can_sign(&KeyRef("primary.signing".into()), Algorithm::HmacSha256),
        Capability::Unsupported
    );
    alice.close();
    f.registry.undrain();
    assert!(!f.registry.holds(&account, holder));
    assert_eq!(f.registry.account_count(), 0);

    tokio::time::pause();
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(49 * 60 * 60)).await;
    tokio::task::yield_now().await;
    assert_eq!(f.registry.account_count(), 0);
    assert_eq!(
        provider.can_sign(&KeyRef("primary.signing".into()), Algorithm::HmacSha256),
        Capability::Unsupported
    );
    tokio::time::resume();
    let (mut returning, _sent) = user_session(f.registry.clone(), "alice");
    let mut ready = returning.take_verified();
    let init = payload(&mut returning, Some("fresh-registration"));
    returning.init(init).await.unwrap();
    finish(&mut returning, &mut ready).await;
    let current = f.registry.held("alice", "acct", returning.socket).unwrap();
    assert!(!Arc::ptr_eq(&account, &current));
    assert_eq!(
        current
            .delegated()
            .as_ref()
            .unwrap()
            .provider()
            .can_sign(&KeyRef("primary.signing".into()), Algorithm::HmacSha256),
        Capability::Supported
    );
    returning.close();
}

#[tokio::test]
async fn restart_notice_precedes_handover_and_echoes_only_the_current_registration() {
    for id in [Some("restart-registration"), None, Some("")] {
        let registry = crate::accounts::tests::registry();
        let now = crate::accounts::now_ms();
        registry
            .interruptions
            .record(
                "alice",
                crate::interruption::Marker::parse(
                    &json!({"reason":"waiting-for-key","fromBox":"01","at":now}).to_string(),
                    now,
                )
                .unwrap(),
            )
            .unwrap();
        let (mut session, mut sent) = user_session(registry.clone(), "alice");
        session
            .init(InitPayload {
                account_name: "acct".into(),
                exchange_name: "bybit".into(),
                key: "synthetic-key".into(),
                signing_mode: Some("delegated".into()),
                instance_id: id.map(str::to_owned),
                ..Default::default()
            })
            .await
            .unwrap();
        let first = sent
            .try_recv()
            .expect("waiting notice before another key is supplied");
        let value: Value = serde_json::from_str(&first).unwrap();
        assert!(
            value["d"]["data"][0]
                .as_str()
                .unwrap()
                .contains("needs your key again")
        );
        let expected = envelope::server_notice(
            "acct",
            "Trading on the previous server (01) was interrupted and needs your key again. Saved TWAPs can be restored paused. Check your open orders before restarting automated orders.",
            envelope::NoticeCode::ServerInterruptedKeyNeeded,
            &now.to_string(),
        );
        let expected = id.filter(|id| !id.is_empty()).map_or_else(
            || expected.clone(),
            |id| envelope::with_instance_id(expected.clone(), id),
        );
        assert_eq!(first, expected);
        let second: Value = serde_json::from_str(&sent.try_recv().unwrap()).unwrap();
        assert_eq!(second["d"]["data"][1]["kind"], "unverified");
        assert_eq!(registry.account_count(), 0);
        session.close();
        let (mut bob, mut bob_sent) = user_session(registry.clone(), "bob");
        bob.init(InitPayload {
            account_name: "acct".into(),
            exchange_name: "bybit".into(),
            signing_mode: Some("delegated".into()),
            ..Default::default()
        })
        .await
        .unwrap();
        assert!(
            !bob_sent
                .try_recv()
                .unwrap()
                .contains("needs your key again")
        );
        bob.close();
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn retained_dispose_requires_this_sockets_admitted_label() {
    let f = fixture().await;
    let (mut alice, _sent) = user_session(f.registry.clone(), "alice");
    let mut ready = alice.take_verified();
    let init = payload(&mut alice, Some("retained-registration"));
    alice.init(init).await.unwrap();
    finish(&mut alice, &mut ready).await;
    let account = f.registry.held("alice", "acct", alice.socket).unwrap();
    let provider = account.delegated().as_ref().unwrap().provider();
    alice.close();
    assert_eq!(f.registry.account_count(), 1);
    assert_eq!(
        provider.can_sign(&KeyRef("primary.signing".into()), Algorithm::HmacSha256),
        Capability::Supported
    );
    let (mut bob, _) = user_session(f.registry.clone(), "bob");
    bob.handle(r#"{"t":"dispose","d":{"accountName":"acct"}}"#)
        .await
        .unwrap();
    assert_eq!(f.registry.account_count(), 1);
    bob.close();
    let (mut returning, mut returning_sent) = user_session(f.registry.clone(), "alice");
    returning
        .handle(r#"{"t":"dispose","d":{"accountName":"acct"}}"#)
        .await
        .unwrap();
    assert_eq!(f.registry.account_count(), 1);
    assert_eq!(
        provider.can_sign(&KeyRef("primary.signing".into()), Algorithm::HmacSha256),
        Capability::Supported
    );
    let refusal: Value = serde_json::from_str(&returning_sent.try_recv().unwrap()).unwrap();
    assert_eq!(refusal["d"]["data"][1]["reason"], "not-admitted");

    let mut ready = returning.take_verified();
    let init = payload(&mut returning, Some("returning-registration"));
    returning.init(init).await.unwrap();
    finish(&mut returning, &mut ready).await;
    assert!(Arc::ptr_eq(&returning.joined["acct"].account, &account));
    returning
        .handle(r#"{"t":"dispose","d":{"accountName":"acct"}}"#)
        .await
        .unwrap();
    assert_eq!(f.registry.account_count(), 0);
    assert_eq!(
        provider.can_sign(&KeyRef("primary.signing".into()), Algorithm::HmacSha256),
        Capability::Unsupported
    );
    returning.close();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn switching_login_during_retention_keeps_the_expiry_on_the_disconnected_user() {
    let f = fixture().await;
    let (mut alice, _alice_sent) = user_session(f.registry.clone(), "alice");
    let mut a_ready = alice.take_verified();
    let init = payload(&mut alice, Some("alice-registration"));
    alice.init(init).await.unwrap();
    finish(&mut alice, &mut a_ready).await;
    let a = f.registry.held("alice", "acct", alice.socket).unwrap();
    let a_provider = a.delegated().as_ref().unwrap().provider();
    alice.close();

    // A's captured expiry is pending throughout the login switch and B's proof await.
    let (mut bob, _bob_sent) = user_session(f.registry.clone(), "bob");
    let mut b_ready = bob.take_verified();
    let init = payload(&mut bob, Some("bob-registration"));
    bob.init(init).await.unwrap();
    finish(&mut bob, &mut b_ready).await;
    let b = f.registry.held("bob", "acct", bob.socket).unwrap();
    let b_provider = b.delegated().as_ref().unwrap().provider();
    assert_eq!(f.registry.account_count(), 2);
    tokio::time::pause();
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(48 * 60 * 60)).await;
    for _ in 0..5 {
        tokio::task::yield_now().await;
    }
    assert_eq!(f.registry.account_count(), 1);
    assert_eq!(
        a_provider.can_sign(&KeyRef("primary.signing".into()), Algorithm::HmacSha256),
        Capability::Unsupported
    );
    assert!(b.handle.disposal_cause().is_none());
    assert!(f.registry.held("bob", "acct", bob.socket).is_some());
    assert_eq!(
        b_provider.can_sign(&KeyRef("primary.signing".into()), Algorithm::HmacSha256),
        Capability::Supported
    );
    bob.handle(r#"{"t":"dispose","d":{"accountName":"acct"}}"#)
        .await
        .unwrap();
    bob.close();
}

// AGT-79: switching one device to LOCAL/COSIGNED sends a page dispose first. That
// detaches only that device; the other device's DELEGATED account keeps running.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn one_devices_dispose_keeps_the_shared_account_for_the_other_device() {
    let f = fixture().await;
    let (mut web, _web_sent) = user_session(f.registry.clone(), "alice");
    let (mut phone, mut phone_sent) = user_session(f.registry.clone(), "alice");
    let (mut web_ready, mut phone_ready) = (web.take_verified(), phone.take_verified());
    let init = payload(&mut web, Some("web-registration"));
    web.init(init).await.unwrap();
    finish(&mut web, &mut web_ready).await;
    let init = payload(&mut phone, Some("phone-registration"));
    phone.init(init).await.unwrap();
    finish(&mut phone, &mut phone_ready).await;
    let account = f.registry.held("alice", "acct", phone.socket).unwrap();
    assert!(Arc::ptr_eq(&account, &web.joined["acct"].account));
    let provider = account.delegated().as_ref().unwrap().provider();
    let key = KeyRef("primary.signing".into());

    web.handle(r#"{"t":"dispose","d":{"accountName":"acct"}}"#)
        .await
        .unwrap();
    assert!(!f.registry.holds(&account, web.socket));
    assert!(account.handle.disposal_cause().is_none());
    assert_eq!(f.registry.account_count(), 1);
    assert_eq!(
        provider.can_sign(&key, Algorithm::HmacSha256),
        Capability::Supported
    );
    assert!(Arc::ptr_eq(
        &account,
        &f.registry.held("alice", "acct", phone.socket).unwrap()
    ));
    while phone_sent.try_recv().is_ok() {}
    phone
        .handle(r#"{"t":"msg","d":{"op":"callMethod","accountName":"acct","data":{"requestId":"after-web-left","method":"fetchPositions","args":[]}}}"#)
        .await
        .unwrap();
    let reply = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let frame: Value = serde_json::from_str(&phone_sent.recv().await.unwrap()).unwrap();
            assert_ne!(frame["d"]["data"][0], "account stopped");
            if frame["d"]["op"] == "callMethod:done" {
                return frame;
            }
        }
    })
    .await
    .expect("the phone's signed read settles");
    assert_eq!(reply["d"]["data"]["success"], true, "{reply}");

    phone
        .handle(r#"{"t":"dispose","d":{"accountName":"acct"}}"#)
        .await
        .unwrap();
    assert_eq!(f.registry.account_count(), 0);
    assert_eq!(
        provider.can_sign(&key, Algorithm::HmacSha256),
        Capability::Unsupported,
        "the last holder's dispose erases the resident key"
    );
    web.close();
    phone.close();
}
