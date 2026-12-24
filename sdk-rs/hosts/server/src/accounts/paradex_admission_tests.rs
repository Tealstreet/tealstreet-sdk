use super::*;

fn stark_public(scalar: u8) -> String {
    let mut bytes = [0; 32];
    bytes[31] = scalar;
    format!(
        "0x{}",
        safe_cex_crypto::hex(&safe_cex_crypto::starknet::public_key_bytes(&bytes))
    )
}

fn cosigned(account: &str) -> InitPayload {
    InitPayload {
        account_name: "paradex-admission".into(),
        exchange_name: "paradex".into(),
        key: account.into(),
        paradex_address: Some(account.into()),
        subkey_address: Some(stark_public(7)),
        signing_mode: Some("cosigned".into()),
        ..Default::default()
    }
}

fn registry() -> Arc<Registry> {
    let mut registry = testing::probe_registry(RoutingPlan::default());
    testing::ready_paradex_proof(Arc::get_mut(&mut registry).unwrap());
    registry
}

#[test]
fn paradex_local_proof_is_cosigned_only() {
    let registry = registry();
    let init = cosigned("0x123");
    assert!(matches!(
        registry.proof_strategy("alice", &init),
        Ok(ProofStrategy::Local(_))
    ));
    // Neither public `key` layout moves DELEGATED off its private-startup join.
    for key in ["0x123".to_owned(), stark_public(7)] {
        let delegated = InitPayload {
            key,
            signing_mode: Some("delegated".into()),
            ..init.clone()
        };
        assert!(matches!(
            registry.proof_strategy("alice", &delegated),
            Ok(ProofStrategy::PrivateStartup)
        ));
    }
}

#[test]
fn paradex_projection_binds_owner_network_account_and_subkey() {
    let init = cosigned("0x123");
    let digest = |user: &str, init: &InitPayload| {
        identity::paradex_projection(user, init).map(|projection| projection.digest())
    };
    let expected = digest("alice", &init).unwrap();
    let mut spelled = cosigned("0X0123");
    spelled.key = format!("0x{:0>64}", "123");
    assert_eq!(digest("alice", &spelled).unwrap(), expected);
    let testnet = InitPayload {
        testnet: Some(true),
        ..init.clone()
    };
    let subkey = InitPayload {
        subkey_address: Some(stark_public(8)),
        ..init.clone()
    };
    assert_ne!(digest("bob", &init).unwrap(), expected);
    for other in [testnet, subkey, cosigned("0x456")] {
        assert_ne!(digest("alice", &other).unwrap(), expected);
    }
    for key in ["0x456".to_owned(), stark_public(7), String::new()] {
        assert!(
            digest(
                "alice",
                &InitPayload {
                    key,
                    ..init.clone()
                }
            )
            .is_err()
        );
    }
}

#[tokio::test]
async fn paradex_attach_refuses_a_resident_of_another_account() {
    tokio::task::LocalSet::new()
        .run_until(async {
            for same in [true, false] {
                let registry = registry();
                let resident = testing::trading_account(&registry, "alice", &cosigned("0x123"));
                let init = cosigned(if same { "0x123" } else { "0x456" });
                let name = identity::registry_name("alice", &init).unwrap();
                // File the resident under the joining key, so only the comparison can refuse.
                registry
                    .accounts
                    .lock()
                    .unwrap()
                    .insert(("alice".into(), name), resident.clone());
                let permit = registry
                    .probe_permit("alice", &init)
                    .unwrap()
                    .verified_fixture(7);
                let joined = registry
                    .obtain_probed_join(
                        "alice",
                        &init,
                        7,
                        Some(("synthetic-token".into(), now_ms() + 60_000)),
                        Arc::new(|_| true),
                        None,
                        permit,
                    )
                    .await;
                if same {
                    assert!(Arc::ptr_eq(&joined.unwrap(), &resident));
                } else {
                    let refusal = joined.err().expect("another account must be refused");
                    assert!(!refusal.transient && refusal.settings.is_none());
                }
                assert_eq!(registry.holds(&resident, 7), same);
                resident.handle.dispose();
            }
        })
        .await;
}
