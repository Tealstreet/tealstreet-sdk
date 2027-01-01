//! Production selection, not a fixture-injected local-proof binding.
use super::*;
use crate::delegated_e2e_io::{MockVenue, Observed};
use safe_cex_crypto::admission::{
    Family,
    identity::Projection,
    wire::{Request, Response},
};
use std::{sync::Mutex, time::Duration};

fn scalar(last: u8) -> String {
    let mut bytes = [0; 32];
    bytes[31] = last;
    safe_cex_crypto::hex(&bytes)
}

fn address(last: u8) -> String {
    safe_cex_crypto::ethereum::private_key_address(&scalar(last)).unwrap()
}

fn init(venue: &str) -> InitPayload {
    serde_json::from_value(json!({
        "accountName":"acct", "exchangeName":venue, "signingMode":"cosigned",
        "instanceId":"hyperliquid-registration", "key":address(8),
        "hyperliquidSignerAddress":address(7)
    }))
    .unwrap()
}

fn registry() -> (Arc<Registry>, Arc<Mutex<Observed>>) {
    let mock = MockVenue::new("synthetic-key".into(), "synthetic-material".into());
    let observed = mock.observed.clone();
    (
        crate::accounts::testing::e2e_registry("alice", mock),
        observed,
    )
}

fn no_io(observed: &Mutex<Observed>) {
    let seen = observed.lock().unwrap();
    assert_eq!(
        (seen.preparations, seen.requests, seen.sockets),
        (0, 0, 0),
        "public account reads and venue writes cannot substitute for possession"
    );
}

async fn challenge(sent: &mut crate::out::Receiver) -> Request {
    let text = tokio::time::timeout(Duration::from_secs(5), sent.recv())
        .await
        .unwrap()
        .unwrap();
    let frame: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        frame["t"], "sign-req",
        "production Hyperliquid admission must issue its own challenge"
    );
    Request::from_json(&frame["d"].to_string()).unwrap()
}

fn response(request: &Request, last: u8) -> String {
    let signature = safe_cex_crypto::ethereum::sign_digest(
        &request.statement().message(Family::Ethereum),
        &scalar(last),
    )
    .unwrap();
    let hex = signature.strip_prefix("0x").unwrap_or(&signature);
    let bytes: Vec<_> = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect();
    json!({"t":"sign-res", "d":Response::signed(request.id(), Family::Ethereum, &bytes).unwrap()})
        .to_string()
}

async fn correct_and_other_key(venue: &str) {
    for correct in [true, false] {
        let (registry, observed) = registry();
        let resident = crate::accounts::testing::trading_account(&registry, "alice", &init(venue));
        let original_link = resident.link.clone().unwrap();
        let (mut session, mut sent) = user_session(registry.clone(), "alice");
        let mut done = session.take_verified();
        session.init(init(venue)).await.unwrap();
        assert!(session.joined.is_empty());
        let request = challenge(&mut sent).await;
        let projection = Projection::from_json(
            "alice",
            &json!({"venue":venue,"network":"mainnet",
            "credential":{"kind":"agent","signer":address(7),"accountScope":{"kind":"main"}}})
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(request.statement()).unwrap()["identityDigest"],
            json!(projection.digest())
        );
        assert_eq!(request.instance_id(), "hyperliquid-registration");
        session
            .handle(&response(&request, if correct { 7 } else { 8 }))
            .await
            .unwrap();
        let completed = tokio::time::timeout(Duration::from_secs(5), done.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(completed.probe.as_ref().unwrap().permit.is_ok(), correct);
        session.verification_completed(completed).await.unwrap();
        assert_eq!(registry.holds(&resident, session.socket), correct);
        assert_eq!(session.joined.is_empty(), !correct);
        assert_eq!(registry.account_count(), 1);
        if !correct {
            assert!(Arc::ptr_eq(resident.link.as_ref().unwrap(), &original_link));
        }
        no_io(&observed);
        session.close();
    }
}

async fn replay_and_foreign_socket(venue: &str) {
    let (registry, observed) = registry();
    let resident = crate::accounts::testing::trading_account(&registry, "alice", &init(venue));
    let (mut session, mut sent) = user_session(registry.clone(), "alice");
    let mut done = session.take_verified();
    session.init(init(venue)).await.unwrap();
    let first = challenge(&mut sent).await;
    session.init(init(venue)).await.unwrap();
    let second = challenge(&mut sent).await;
    assert_ne!(first.statement(), second.statement());
    let mut replay: Value = serde_json::from_str(&response(&first, 7)).unwrap();
    replay["d"]["id"] = second.id().into();
    session.handle(&replay.to_string()).await.unwrap();
    let completed = tokio::time::timeout(Duration::from_secs(5), done.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(completed.probe.as_ref().unwrap().permit.is_err());
    session.verification_completed(completed).await.unwrap();
    assert!(session.joined.is_empty());
    assert!(!registry.holds(&resident, session.socket));
    while sent.try_recv().is_ok() {}
    session.init(init(venue)).await.unwrap();
    let third = challenge(&mut sent).await;
    let reply = response(&third, 7);
    for owner in ["alice", "bob"] {
        let (mut foreign, _) = user_session(registry.clone(), owner);
        foreign.handle(&reply).await.unwrap();
        tokio::task::yield_now().await;
        assert!(done.try_recv().is_err());
        assert!(!registry.holds(&resident, foreign.socket));
        foreign.close();
    }
    session.handle(&reply).await.unwrap();
    let completed = tokio::time::timeout(Duration::from_secs(5), done.recv())
        .await
        .unwrap()
        .unwrap();
    session.verification_completed(completed).await.unwrap();
    assert!(registry.holds(&resident, session.socket));
    session.handle(&reply).await.unwrap();
    tokio::task::yield_now().await;
    assert!(
        done.try_recv().is_err(),
        "a consumed response cannot settle twice"
    );
    no_io(&observed);
    session.close();
}

#[tokio::test]
async fn hyperliquid_signer_not_read_wallet() {
    tokio::task::LocalSet::new()
        .run_until(correct_and_other_key("hyperliquid"))
        .await;
}

#[cfg(target_os = "linux")]
async fn reconnect_after_retirement(disposed_before_close: bool) {
    tokio::task::LocalSet::new()
        .run_until(async {
            let mock = MockVenue::for_hyperliquid(address(8), scalar(7));
            let observed = mock.observed.clone();
            let registry = crate::accounts::testing::e2e_registry("alice", mock);
            assert_eq!(registry.resume_grace, Duration::from_secs(60));
            let (mut first, mut first_sent) = user_session(registry.clone(), "alice");
            let mut verified = first.take_verified();
            first.init(init("hyperliquid")).await.unwrap();
            let request = challenge(&mut first_sent).await;
            first.handle(&response(&request, 7)).await.unwrap();
            let completed = verified.recv().await.unwrap();
            first.verification_completed(completed).await.unwrap();
            let original = first.joined["acct"].account.clone();
            let (resume_id, proof) = (first.resume_id.clone(), first.resume_proof.clone());
            assert!(registry.holds(&original, first.socket));

            tokio::time::pause();
            if disposed_before_close {
                // Fatal signing can retire an actor before its socket processes close.
                registry.dispose(&original, Disposal::SignerFailures);
                assert!(!registry.holds(&original, first.socket));
            }
            first.close();
            // Poll the parking task before advancing its unchanged 60-second timer.
            tokio::task::yield_now().await;
            if disposed_before_close {
                tokio::time::advance(Duration::from_secs(1)).await;
            } else {
                tokio::time::advance(Duration::from_secs(59)).await;
                assert_eq!(registry.account_count(), 1, "kept during the resume window");
                assert!(original.handle.disposal_cause().is_none());
                tokio::time::advance(Duration::from_secs(2)).await;
                tokio::task::yield_now().await;
            }
            assert_eq!(registry.account_count(), 0, "retired registry entry");
            assert!(original.handle.disposal_cause().is_some());
            tokio::time::resume();

            // Native actors run on a separate runtime: await their actual stop too.
            tokio::time::timeout(Duration::from_secs(5), async {
                while original.handle.read(|_| ()).await.is_some() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("expired actor stops without a browser");
            assert!(matches!(
                original.handle.join(registry.next_id(), true).await,
                Err("account stopped")
            ));

            let (mut reconnect, mut sent) = user_session(registry.clone(), "alice");
            reconnect.identity.resume_from = Some(resume_id);
            reconnect.open().await;
            reconnect.present_resume_proof(&proof).await;
            let session: Value = serde_json::from_str(&sent.recv().await.unwrap()).unwrap();
            assert_eq!(session["t"], "session");
            assert_eq!(session["d"]["resumed"], false);
            assert!(
                reconnect.joined.is_empty(),
                "retired actors cannot be resumed"
            );
            let mut verified = reconnect.take_verified();
            reconnect.init(init("hyperliquid")).await.unwrap();
            let request = challenge(&mut sent).await;
            reconnect.handle(&response(&request, 7)).await.unwrap();
            let completed = verified.recv().await.unwrap();
            reconnect.verification_completed(completed).await.unwrap();
            let fresh = reconnect.joined.get("acct").expect("fresh actor joins");
            assert!(!Arc::ptr_eq(&fresh.account, &original));
            assert!(fresh.account.handle.disposal_cause().is_none());
            assert!(registry.holds(&fresh.account, reconnect.socket));
            assert_eq!(registry.account_count(), 1);
            while let Ok(frame) = sent.try_recv() {
                assert!(!frame.contains("account stopped"), "{frame}");
            }
            assert!(observed.lock().unwrap().writes.is_empty());
            reconnect.identity.resumable = false;
            reconnect.close();
        })
        .await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn cosigned_hyperliquid_reconnect_after_resume_expiry_builds_a_fresh_account() {
    reconnect_after_retirement(false).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn cosigned_hyperliquid_reconnect_after_disposal_races_close_builds_a_fresh_account() {
    reconnect_after_retirement(true).await;
}

/// TEAL-965: a fresh resident asks the device for its address while it is still being
/// built; that request must reach the joining socket, not be dropped with the label's
/// retired output generation and time out 15 s later with no private subscriptions.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn cosigned_hyperliquid_fresh_resident_delivers_its_first_sign_request() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let mock = MockVenue::for_hyperliquid(address(8), scalar(7));
            let registry = crate::accounts::testing::e2e_registry("alice", mock);
            let (mut session, mut sent) = user_session(registry.clone(), "alice");
            let mut verified = session.take_verified();
            session.init(init("hyperliquid")).await.unwrap();
            let request = challenge(&mut sent).await;
            session.handle(&response(&request, 7)).await.unwrap();
            let completed = verified.recv().await.unwrap();
            session.verification_completed(completed).await.unwrap();
            assert!(session.joined.contains_key("acct"), "fresh resident joins");
            let ws_auth = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let frame: Value = serde_json::from_str(&sent.recv().await.unwrap()).unwrap();
                    if frame["t"] == "sign-req" && frame["d"]["type"] == "ws-auth" {
                        break frame;
                    }
                }
            })
            .await
            .expect("the resident's first device sign request reaches the socket");
            assert_eq!(
                ws_auth["d"]["wsAuth"]["outputFormat"],
                "hyperliquid-address"
            );
            session.identity.resumable = false;
            session.close();
        })
        .await;
}

/// TEAL-1244, through the real join: possession proof, build, publish and native load.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_partner_sessions_joined_account_reaches_its_open_addresses() {
    use crate::accounts::partner_accounts::{PartnerAccounts, Role};
    const USER: &str = "fs:one:0123456789abcdef0123456789abcdef";
    tokio::task::LocalSet::new()
        .run_until(async {
            let mock = MockVenue::for_hyperliquid(address(8), scalar(7));
            let registry = crate::accounts::testing::e2e_registry(USER, mock);
            let signer = address(7).to_lowercase();
            let partners = PartnerAccounts::new(Arc::new(move |asked| {
                assert_eq!(asked, signer);
                let user = address(8).to_lowercase();
                Box::pin(async move { Some(Role::Agent { user }) })
            }));
            let registry = Arc::try_unwrap(registry).ok().unwrap();
            let registry = Arc::new(registry.with_partner_accounts(partners));
            let (mut session, mut sent) = user_session(registry.clone(), USER);
            let mut verified = session.take_verified();
            let init = InitPayload {
                key: address(7),
                application_id: Some(address(8)),
                ..init("hyperliquid")
            };
            session.init(init).await.unwrap();
            let request = challenge(&mut sent).await;
            session.handle(&response(&request, 7)).await.unwrap();
            let completed = verified.recv().await.unwrap();
            session.verification_completed(completed).await.unwrap();
            assert!(session.joined.contains_key("acct"));
            let listed = tokio::time::timeout(Duration::from_secs(20), async {
                loop {
                    // The device declines its later requests, so startup does not wait for them.
                    while let Ok(frame) = sent.try_recv() {
                        let frame: Value = serde_json::from_str(&frame).unwrap();
                        if frame["t"] == "sign-req" {
                            let refusal = json!({"id":frame["d"]["id"],"error":"declined"});
                            let refusal = json!({"t":"sign-res","d":refusal}).to_string();
                            session.handle(&refusal).await.unwrap();
                        }
                    }
                    let open = registry.partner_accounts.open(USER);
                    if !open.is_empty() {
                        break open;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("the joined account is listed once it loads");
            assert_eq!(listed, [address(8).to_lowercase()]);
            session.identity.resumable = false;
            session.close();
        })
        .await;
}

#[tokio::test]
async fn hyperliquid_replay_and_foreign_socket() {
    tokio::task::LocalSet::new()
        .run_until(replay_and_foreign_socket("hyperliquid"))
        .await;
}

#[tokio::test]
async fn hyperliquidspot_signer_not_read_wallet() {
    tokio::task::LocalSet::new()
        .run_until(correct_and_other_key("hyperliquidspot"))
        .await;
}

#[tokio::test]
async fn hyperliquidspot_replay_and_foreign_socket() {
    tokio::task::LocalSet::new()
        .run_until(replay_and_foreign_socket("hyperliquidspot"))
        .await;
}

#[tokio::test]
async fn hyperliquid_scope_captures_main_vault_network_and_verified_owner() {
    let mut digests = Vec::new();
    for venue in ["hyperliquid", "hyperliquidspot"] {
        let mut scopes = Vec::new();
        for (owner, vault, testnet) in [
            ("alice", None, false),
            ("alice", Some(address(9)), false),
            ("alice", Some(address(10)), false),
            ("alice", None, true),
            ("bob", None, false),
        ] {
            let (registry, observed) = registry();
            let (mut session, mut sent) = user_session(registry, owner);
            let mut payload = init(venue);
            payload.vault = vault;
            payload.testnet = Some(testnet);
            session.init(payload).await.unwrap();
            let request = challenge(&mut sent).await;
            let digest =
                serde_json::to_value(request.statement()).unwrap()["identityDigest"].clone();
            assert!(!scopes.contains(&digest));
            scopes.push(digest);
            no_io(&observed);
            session.close();
        }
        digests.push(scopes);
    }
    assert_eq!(
        digests[0], digests[1],
        "spot and perpetual share the agent namespace"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn hyperliquid_delegated_candidate_uses_the_same_captured_signer_without_device_or_venue_io()
{
    for venue in ["hyperliquid", "hyperliquidspot"] {
        for correct in [true, false] {
            let (registry, observed) = registry();
            let mut payload = init(venue);
            payload.signing_mode = Some("delegated".into());
            let credentials: crate::delegated::Credentials = serde_json::from_str(
                &json!({
                    "key":payload.key, "secret":scalar(if correct { 7 } else { 8 })
                })
                .to_string(),
            )
            .unwrap();
            let permit = registry.probe_permit("alice", &payload).unwrap();
            let result = registry
                .probe_join(
                    "alice",
                    &payload,
                    Some(("synthetic-token".into(), now_ms() + 60_000)),
                    Some(&credentials),
                    None,
                    11,
                    permit,
                )
                .await;
            assert_eq!(result.is_ok(), correct);
            assert_eq!(registry.account_count(), 0);
            no_io(&observed);
        }
    }
}

#[test]
fn hyperliquid_signer_address_is_captured_by_the_init_fingerprint() {
    for venue in ["hyperliquid", "hyperliquidspot"] {
        let first = init(venue);
        let mut changed = serde_json::to_value(&first).unwrap();
        changed["hyperliquidSignerAddress"] = address(8).into();
        let changed: InitPayload = serde_json::from_value(changed).unwrap();
        assert_ne!(first.fingerprint(), changed.fingerprint());
    }
}

#[tokio::test]
async fn hyperliquid_missing_or_invalid_signer_never_falls_back_to_unsigned_reads() {
    for venue in ["hyperliquid", "hyperliquidspot"] {
        for signer in [
            Value::Null,
            json!(""),
            json!("not-an-address"),
            json!(format!("0x{}", "00".repeat(20))),
        ] {
            let (registry, observed) = registry();
            let (mut session, mut sent) = user_session(registry.clone(), "alice");
            let mut payload = serde_json::to_value(init(venue)).unwrap();
            payload["hyperliquidSignerAddress"] = signer;
            session
                .init(serde_json::from_value(payload).unwrap())
                .await
                .unwrap();
            let text = tokio::time::timeout(Duration::from_secs(5), sent.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                text,
                envelope::with_instance_id(
                    envelope::init_proof_unavailable("acct"),
                    "hyperliquid-registration"
                )
            );
            assert!(session.pending_verifications.is_empty());
            assert!(session.joined.is_empty());
            assert_eq!(registry.account_count(), 0);
            no_io(&observed);
            session.close();
        }
    }
}

#[tokio::test]
async fn hyperliquid_old_owner_completion_cannot_attach_to_a_successor() {
    tokio::task::LocalSet::new()
        .run_until(async {
            for venue in ["hyperliquid", "hyperliquidspot"] {
                let (registry, observed) = registry();
                let alice =
                    crate::accounts::testing::trading_account(&registry, "alice", &init(venue));
                let bob = crate::accounts::testing::trading_account(&registry, "bob", &init(venue));
                let (mut old, mut old_sent) = user_session(registry.clone(), "alice");
                let mut old_done = old.take_verified();
                old.init(init(venue)).await.unwrap();
                let request = challenge(&mut old_sent).await;
                old.handle(&response(&request, 7)).await.unwrap();
                let completion = tokio::time::timeout(Duration::from_secs(5), old_done.recv())
                    .await
                    .unwrap()
                    .unwrap();
                old.close();
                let (mut successor, mut sent) = user_session(registry.clone(), "bob");
                let mut done = successor.take_verified();
                successor.init(init(venue)).await.unwrap();
                let request = challenge(&mut sent).await;
                successor.verification_completed(completion).await.unwrap();
                assert!(successor.joined.is_empty());
                assert!(!registry.holds(&alice, successor.socket));
                assert!(!registry.holds(&bob, successor.socket));
                successor.handle(&response(&request, 7)).await.unwrap();
                let completion = tokio::time::timeout(Duration::from_secs(5), done.recv())
                    .await
                    .unwrap()
                    .unwrap();
                successor.verification_completed(completion).await.unwrap();
                assert!(registry.holds(&bob, successor.socket));
                assert!(!registry.holds(&alice, successor.socket));
                no_io(&observed);
                successor.close();
            }
        })
        .await;
}

#[tokio::test]
async fn hyperliquid_empty_null_and_omitted_vault_use_main_scope_without_bypassing_proof() {
    tokio::task::LocalSet::new()
        .run_until(async {
            for venue in ["hyperliquid", "hyperliquidspot"] {
                for vault in [None, Some(Value::Null), Some(json!(""))] {
                    for correct in [true, false] {
                        let (registry, observed) = registry();
                        let main = init(venue);
                        let resident =
                            crate::accounts::testing::trading_account(&registry, "alice", &main);
                        let original_link = resident.link.clone().unwrap();
                        let (mut session, mut sent) = user_session(registry.clone(), "alice");
                        let mut done = session.take_verified();
                        let mut wire = serde_json::to_value(&main).unwrap();
                        match &vault {
                            Some(value) => {
                                wire["vault"] = value.clone();
                            }
                            None => {
                                wire.as_object_mut().unwrap().remove("vault");
                            }
                        }
                        let payload: InitPayload = serde_json::from_value(wire).unwrap();
                        assert_eq!(payload.fingerprint(), main.fingerprint());
                        session.init(payload).await.unwrap();
                        assert!(session.joined.is_empty());
                        let request = challenge(&mut sent).await;
                        let expected = Projection::from_json(
                    "alice",
                    &json!({
                        "venue":venue,"network":"mainnet","credential":{
                            "kind":"agent","signer":address(7),"accountScope":{"kind":"main"}
                        }
                    })
                    .to_string(),
                )
                .unwrap();
                        assert_eq!(
                            serde_json::to_value(request.statement()).unwrap()["identityDigest"],
                            json!(expected.digest())
                        );
                        session
                            .handle(&response(&request, if correct { 7 } else { 8 }))
                            .await
                            .unwrap();
                        let completed = tokio::time::timeout(Duration::from_secs(5), done.recv())
                            .await
                            .unwrap()
                            .unwrap();
                        assert_eq!(completed.probe.as_ref().unwrap().permit.is_ok(), correct);
                        session.verification_completed(completed).await.unwrap();
                        assert_eq!(registry.holds(&resident, session.socket), correct);
                        assert_eq!(session.joined.is_empty(), !correct);
                        assert_eq!(registry.account_count(), 1);
                        if !correct {
                            assert!(Arc::ptr_eq(resident.link.as_ref().unwrap(), &original_link));
                        }
                        no_io(&observed);
                        session.close();
                    }
                }
            }
        })
        .await;
}
