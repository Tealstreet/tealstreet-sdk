use super::*;

fn init() -> InitPayload {
    InitPayload {
        account_name: "display label".into(),
        exchange_name: "bybit".into(),
        key: "synthetic-key-A".into(),
        ..Default::default()
    }
}

#[tokio::test(start_paused = true)]
async fn lighter_final_construction_budget_refusal_stays_typed() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let init = InitPayload {
                exchange_name: "lighter".into(),
                application_id: Some("42".into()),
                api_key_index: Some("1".into()),
                signing_mode: Some("cosigned".into()),
                ..init()
            };
            let proof = registry
                .probe_permit("u", &init)
                .unwrap()
                .verified_fixture(7);
            let budget = registry.venue_budget.admission("u", "lighter", true);
            for _ in 0..crate::venue_budget::STARTUP_BURST {
                assert!(budget(
                    safe_cex_engine::request_budget::RequestClass::Read,
                    true
                ));
            }
            let Err(refusal) = registry
                .obtain_probed_join("u", &init, 7, None, Arc::new(|_| true), None, proof)
                .await
            else {
                panic!("exhausted final lookup must refuse construction")
            };
            assert!(refusal.transient);
            assert_eq!(
                refusal.error_kind,
                Some(safe_cex_engine::ErrorKind::RateLimited)
            );
            assert_eq!(registry.account_count(), 0);
            let other = registry.venue_budget.admission("other", "lighter", true);
            assert!(other(
                safe_cex_engine::request_budget::RequestClass::Read,
                true
            ));
        })
        .await;
}

#[test]
fn bybit_settings_fingerprint_excludes_primary_credentials() {
    let first = init();
    let second = InitPayload {
        key: "synthetic-key-B".into(),
        passphrase: Some("synthetic-passphrase".into()),
        ..first.clone()
    };
    assert_eq!(first.fingerprint(), second.fingerprint());
    let fields: Value = serde_json::from_str(&first.fingerprint()).unwrap();
    assert!(fields.get("key").is_none());
    assert!(fields.get("passphrase").is_none());
}

#[test]
fn bybit_settings_fingerprint_keeps_connection_settings_and_ignores_labels() {
    let first = init();
    let renamed = InitPayload {
        account_name: "another label".into(),
        instance_id: Some("another registration".into()),
        ..first.clone()
    };
    assert_eq!(first.fingerprint(), renamed.fingerprint());
    let changed = InitPayload {
        enable_spot_markets: Some(true),
        ..first.clone()
    };
    assert_ne!(first.fingerprint(), changed.fingerprint());
}

#[test]
fn identity_digest_vector_and_component_boundaries() {
    let first = init();
    let digest = identity::digest("u", &first).unwrap().unwrap();
    assert_eq!(
        digest,
        "16b4dec30a65d36e34c43a9f5c927abb5b0fb639e71006fa942f6cde06b2b01f"
    );
    let renamed = InitPayload {
        account_name: "renamed".into(),
        ..first.clone()
    };
    assert_eq!(
        identity::digest("u", &renamed).unwrap(),
        Some(digest.clone())
    );
    for changed in [
        InitPayload {
            key: "synthetic-key-B".into(),
            ..first.clone()
        },
        InitPayload {
            testnet: Some(true),
            ..first.clone()
        },
        InitPayload {
            bybit_site_id: Some("BRA_BTL".into()),
            ..first.clone()
        },
    ] {
        assert_ne!(
            identity::digest("u", &changed).unwrap(),
            Some(digest.clone())
        );
    }
    assert_ne!(identity::digest("v", &first).unwrap(), Some(digest));
    assert!(identity::digest("", &first).is_err());
    assert!(
        identity::digest(
            "u",
            &InitPayload {
                key: String::new(),
                ..first
            }
        )
        .is_err()
    );
}

#[test]
fn bybit_key_id_preserves_case_and_its_declared_no_trim_policy() {
    let first = init();
    let padded = InitPayload {
        key: format!(" {} ", first.key),
        ..first.clone()
    };
    let other_case = InitPayload {
        key: first.key.to_uppercase(),
        ..first.clone()
    };
    let original = identity::digest("u", &first).unwrap();
    assert_ne!(identity::digest("u", &padded).unwrap(), original);
    assert_ne!(identity::digest("u", &other_case).unwrap(), original);
}

#[test]
fn identity_outputs_keep_twap_labels_local_and_preserve_owner_ids() {
    let data = serde_json::json!({"twap-1":{"options":{"accountName":"first"},"state":{"accountName":"first"},"ownerId":"digest"}});
    let output = crate::envelope::with_account_label(
        crate::envelope::msg("first", "twap:stateUpdate", data.clone()),
        "second",
    );
    let output: Value = serde_json::from_str(&output).unwrap();
    assert_eq!(output["d"]["accountName"], "second");
    assert_eq!(
        output["d"]["data"]["twap-1"]["options"]["accountName"],
        "second"
    );
    assert_eq!(
        output["d"]["data"]["twap-1"]["state"]["accountName"],
        "second"
    );
    assert_eq!(output["d"]["data"]["twap-1"]["ownerId"], "digest");
    let unchanged = crate::envelope::msg("first", "twap:stateUpdate", data);
    assert_eq!(
        crate::envelope::with_account_label(unchanged.clone(), "first"),
        unchanged
    );
}

#[test]
fn a_device_hears_the_ownership_record_under_its_own_label() {
    let owned = |name: &str| {
        serde_json::json!({ "autoStopOwned": {
            "holds": { name: { "side": { "at": 1.0, "held": false, "ids": [] } } },
            "ids": { name: { "auto-1": 1.0 } },
        } })
    };
    let output = crate::envelope::with_account_label(
        crate::envelope::msg("first", "auto-stop-owned", owned("first")),
        "second",
    );
    let output: Value = serde_json::from_str(&output).unwrap();
    assert_eq!(output["d"]["accountName"], "second");
    assert_eq!(output["d"]["data"], owned("second"));
}

#[test]
fn private_hosted_and_public_accounts_select_their_identity_paths() {
    let private = InitPayload {
        exchange_name: "bybitinverse".into(),
        ..init()
    };
    let another_key = InitPayload {
        key: "synthetic-key-B".into(),
        ..private.clone()
    };
    assert!(identity::digest("u", &private).unwrap().is_some());
    assert_eq!(private.fingerprint(), another_key.fingerprint());
    assert_ne!(
        identity::digest("u", &private).unwrap(),
        identity::digest("u", &another_key).unwrap()
    );
    let public = InitPayload {
        public_only: Some(true),
        ..init()
    };
    assert!(identity::digest("", &public).unwrap().is_none());
    let pseudo = InitPayload {
        account_name: PUBLIC_ACCOUNT.into(),
        ..init()
    };
    assert!(identity::digest("", &pseudo).unwrap().is_none());
}

#[test]
fn probe_permit_remains_bound_to_identity_when_settings_match() {
    let registry = tests::registry();
    let first = init();
    let second = InitPayload {
        key: "synthetic-key-B".into(),
        ..first.clone()
    };
    assert_eq!(first.fingerprint(), second.fingerprint());
    let permit = registry.probe_permit("u", &first).unwrap();
    assert!(permit.check("u", &first).is_ok());
    assert!(permit.check("u", &second).is_err());
    assert!(permit.check("v", &first).is_err());
}

#[tokio::test(start_paused = true)]
async fn expired_router_lease_removes_the_identity_keyed_actor() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = Arc::new(
                Registry::new(
                    EngineThreads::start(1).unwrap(),
                    Duration::from_millis(1),
                    Duration::from_secs(60),
                )
                .with_router_lease(crate::router_lease::Config {
                    box_id: Some("01".into()),
                    enforce: true,
                    ..Default::default()
                }),
            );
            let now = now_ms();
            registry
                .router_leases
                .accept(&crate::router_lease::Heartbeat {
                    r#box: "01".into(),
                    issued_at: now,
                    users: vec![crate::router_lease::Assertion {
                        user_id: "u".into(),
                        owner_epoch: 1,
                        sequence: 1,
                        not_after: now + 1000,
                    }],
                })
                .unwrap();
            let account = account(&registry, "u", &init());
            assert!(account.running.io_allowed());
            assert_eq!(registry.account_count(), 1);
            tokio::time::advance(Duration::from_secs(2)).await;
            assert!(!account.running.io_allowed());
            registry.park_expired_router_leases();
            assert!(account.running.parked_by_lease());
            assert_eq!(registry.account_count(), 0);
        })
        .await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn resident_copy_counts_without_a_live_or_parked_holder() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let mut original = init();
            original.signing_mode = Some("delegated".into());
            let account = account(&registry, "u", &original);
            assert!(account.holders.lock().unwrap().by_id.is_empty());
            let changed = InitPayload {
                enable_spot_markets: Some(true),
                ..original.clone()
            };
            assert!(
                registry
                    .rebuild_refusal_for_mode("u", &changed, false, 7, true)
                    .is_some()
            );
            assert!(Arc::ptr_eq(
                &registry.accounts.lock().unwrap()[&("u".into(), account.registry_name().into())],
                &account
            ));
        })
        .await;
}

fn account(registry: &Registry, user: &str, init: &InitPayload) -> Arc<Account> {
    account_with_inbox(registry, user, init).0
}

fn account_with_inbox(
    registry: &Registry,
    user: &str,
    init: &InitPayload,
) -> (
    Arc<Account>,
    tokio::sync::mpsc::UnboundedReceiver<crate::algos::AlgoInput>,
) {
    let (mut account, inbox) = testing::account_on(
        testing::HeldLoad {
            placed: Arc::default(),
            load_after_ms: Some(0.),
            ticker: true,
        },
        (user, &init.account_name, &init.exchange_name),
        Some(SignerLink::new(0, Arc::new(|_| true))),
        init.fingerprint(),
        Arc::new(crate::algos::Running::new(registry.algos_ended.clone())),
    );
    testing::bind_identity(&mut account, init);
    let inner = Arc::get_mut(&mut account).unwrap();
    if init.signing_mode.as_deref() == Some("delegated") {
        let prepared = prepare_delegated(
            init,
            DelegatedPair::new(init.key.clone(), "synthetic-secret".into(), None),
        )
        .unwrap();
        inner.signing.set_test_resident(prepared.resident);
        inner.link = None;
        inner.fingerprint = crate::delegated::fingerprint(init);
    }
    testing::register(registry, &account);
    (account, inbox)
}

#[tokio::test]
async fn hyperliquid_agent_with_another_api_wallet_key_cannot_split_its_actor() {
    tokio::task::LocalSet::new()
        .run_until(async {
            for venue in ["hyperliquid", "hyperliquidspot"] {
                let registry = tests::registry();
                let agent = InitPayload {
                    exchange_name: venue.into(),
                    key: "0x1111111111111111111111111111111111111111".into(),
                    hyperliquid_signer_address: Some(
                        "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
                    ),
                    ..init()
                };
                let other_key = InitPayload {
                    key: "0x2222222222222222222222222222222222222222".into(),
                    ..agent.clone()
                };
                assert_eq!(
                    identity::actor_digest("u", &agent).unwrap(),
                    identity::actor_digest("u", &other_key).unwrap(),
                    "{venue}: one agent is one actor"
                );
                assert_ne!(agent.fingerprint(), other_key.fingerprint(), "{venue}");
                let resident = account(&registry, "u", &agent);
                for holder in [7, 8] {
                    let result = registry
                        .obtain("u", &other_key, false, holder, None, Arc::new(|_| true))
                        .await;
                    assert!(
                        matches!(result, Err(error) if error.contains("apply-settings")),
                        "{venue}: another API wallet needs an explicit settings change"
                    );
                }
                assert!(resident.handle.disposal_cause().is_none());
                assert_eq!(registry.account_count(), 1);
                registry.dispose(&resident, Disposal::PageDisposed);
            }
        })
        .await;
}

#[test]
fn bybit_demo_on_testnet_shares_the_bybit_testnet_actor() {
    let on = |venue: &str, testnet| InitPayload {
        exchange_name: venue.into(),
        testnet: Some(testnet),
        ..init()
    };
    let actor = |init: &InitPayload| identity::actor_digest("u", init).unwrap().unwrap();
    assert_eq!(actor(&on("bybitdemo", true)), actor(&on("bybit", true)));
    assert_ne!(actor(&on("bybitdemo", false)), actor(&on("bybit", true)));
    assert_ne!(actor(&on("bybitdemo", false)), actor(&on("bybit", false)));
    // The venue still differs, so the settings gate applies between the aliases.
    assert_ne!(
        on("bybitdemo", true).fingerprint(),
        on("bybit", true).fingerprint()
    );
}

const CAPTURED_PASSPHRASE_VENUES: [&str; 11] = [
    "okx",
    "okxeu",
    "okxdemo",
    "okxeudemo",
    "okxspot",
    "okxdemospot",
    "bitget",
    "bitgetinverse",
    "bitgetusdc",
    "blofin",
    "apexomni",
];

fn passphrase_init(venue: &str) -> InitPayload {
    InitPayload {
        exchange_name: venue.into(),
        passphrase: Some("synthetic-passphrase-A".into()),
        ..init()
    }
}

#[tokio::test]
async fn captured_passphrase_reinit_requires_explicit_settings() {
    tokio::task::LocalSet::new()
        .run_until(async {
            for venue in CAPTURED_PASSPHRASE_VENUES {
                let registry = tests::registry();
                let original = passphrase_init(venue);
                let retained = account(&registry, "u", &original);
                let unchanged = registry
                    .obtain("u", &original, false, 7, None, Arc::new(|_| true))
                    .await
                    .unwrap();
                assert!(Arc::ptr_eq(&unchanged, &retained), "unchanged: {venue}");
                let changed = InitPayload {
                    passphrase: Some("synthetic-passphrase-B".into()),
                    ..original.clone()
                };
                assert_eq!(
                    identity::digest("u", &original).unwrap(),
                    identity::digest("u", &changed).unwrap()
                );
                for holder in [7, 8] {
                    let result = registry
                        .obtain("u", &changed, false, holder, None, Arc::new(|_| true))
                        .await;
                    assert!(
                        matches!(result, Err(error) if error.contains("apply-settings")),
                        "{venue}: passphrase-only re-init must not silently reuse the old provider"
                    );
                }
                let rekeyed = InitPayload {
                    key: "another-public-key".into(),
                    ..changed
                };
                assert!(registry.rebuild_refusal("u", &rekeyed, false, 7).is_none());
                assert!(retained.handle.disposal_cause().is_none());
                assert!(registry.holds(&retained, 7));
                assert_eq!(registry.account_count(), 1);
                registry.dispose(&retained, Disposal::PageDisposed);
            }
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn captured_passphrase_explicit_settings_enters_fenced_replacement() {
    use std::future::Future;
    tokio::task::LocalSet::new().run_until(async {
        for venue in CAPTURED_PASSPHRASE_VENUES {
            let registry = tests::registry();
            let original = passphrase_init(venue);
            let retained = account(&registry, "u", &original);
            registry.obtain("u", &original, false, 7, None, Arc::new(|_| true)).await.unwrap();
            let token = Some(("synthetic-token".into(), now_ms() + 60_000));
            let unchanged = registry.apply_settings("u", &original, retained.clone(), 7, token.clone(), Arc::new(|_| true)).await.unwrap();
            assert!(Arc::ptr_eq(&unchanged, &retained), "unchanged settings: {venue}");
            registry.pacer.admit().await;
            let changed = InitPayload {
                passphrase: Some("synthetic-passphrase-B".into()),
                ..original.clone()
            };
            let apply = registry.apply_settings("u", &changed, retained.clone(), 7, token, Arc::new(|_| true));
            tokio::pin!(apply);
            assert!(std::future::poll_fn(|cx| std::task::Poll::Ready(apply.as_mut().poll(cx).is_pending())).await,
                "{venue}: explicit settings must build a replacement, not return the old provider");
            let bob = account(&registry, "v", &original);
            registry.obtain("v", &original, false, 9, None, Arc::new(|_| true)).await.unwrap();
            let superseding = registry.begin_init("u", retained.registry_name(), false, &retained.fingerprint, None).unwrap();
            tokio::time::advance(Duration::from_secs(1)).await;
            assert!(matches!(apply.await, Err(error) if error.contains("superseded")), "{venue}");
            assert!(retained.handle.disposal_cause().is_none());
            assert!(registry.holds(&retained, 7));
            assert!(registry.holds(&bob, 9));
            assert_eq!(registry.account_count(), 2);
            drop(superseding);
            registry.dispose(&retained, Disposal::PageDisposed);
            registry.dispose(&bob, Disposal::PageDisposed);
        }
    }).await;
}

#[tokio::test]
async fn captured_passphrase_change_refuses_a_probed_cosigned_join() {
    tokio::task::LocalSet::new()
        .run_until(async {
            for venue in CAPTURED_PASSPHRASE_VENUES {
                let registry = tests::registry();
                let original = passphrase_init(venue);
                let retained = account(&registry, "u", &original);
                let changed = InitPayload {
                    passphrase: Some("synthetic-passphrase-B".into()),
                    ..original.clone()
                };
                let sealed = crate::delegated::fingerprint(&changed);
                assert!(!same_handover_settings(
                    &retained.fingerprint,
                    &changed.fingerprint()
                ));
                assert!(
                    same_handover_settings(&retained.fingerprint, &sealed),
                    "{venue}"
                );
                let token = Some(("synthetic-token".into(), now_ms() + 60_000));
                let join = |init: InitPayload| {
                    let (registry, token) = (registry.clone(), token.clone());
                    async move {
                        let permit = registry
                            .probe_permit("u", &init)
                            .unwrap()
                            .verified_fixture(7);
                        registry
                            .obtain_probed_join(
                                "u",
                                &init,
                                7,
                                token,
                                Arc::new(|_| true),
                                None,
                                permit,
                            )
                            .await
                    }
                };
                let Err(refusal) = join(changed).await else {
                    panic!("{venue}: a passphrase change must not attach the resident");
                };
                assert!(refusal.settings.is_some(), "{venue}");
                assert!(!registry.holds(&retained, 7), "{venue}");
                let joined = join(original).await.unwrap();
                assert!(Arc::ptr_eq(&joined, &retained), "control: {venue}");
                assert!(retained.handle.disposal_cause().is_none());
                assert_eq!(registry.account_count(), 1);
                registry.dispose(&retained, Disposal::PageDisposed);
            }
        })
        .await;
}

async fn check_okx_environment_alias_settings_gate(base: &str, demo: &str) {
    tokio::task::LocalSet::new()
        .run_until(async {
            for demo_testnet in [false, true] {
                for demo_first in [false, true] {
                    let registry = tests::registry();
                    let base = InitPayload {
                        exchange_name: base.into(),
                        testnet: Some(true),
                        ..init()
                    };
                    let demo = InitPayload {
                        exchange_name: demo.into(),
                        testnet: Some(demo_testnet),
                        account_name: "demo alias".into(),
                        ..base.clone()
                    };
                    let (first, alias) = if demo_first {
                        (demo, base)
                    } else {
                        (base, demo)
                    };
                    let retained = testing::trading_account(&registry, "u", &first);
                    let joined = registry
                        .obtain("u", &first, false, 7, None, Arc::new(|_| true))
                        .await
                        .unwrap();
                    assert!(Arc::ptr_eq(&joined, &retained));
                    // Raw venue/routing settings may differ even when the native
                    // product is the same. They must reach the existing settings
                    // gate instead of admitting another actor and TWAP owner.
                    assert_ne!(first.fingerprint(), alias.fingerprint());
                    for holder in [7, 8] {
                        assert!(
                            registry
                                .rebuild_refusal("u", &alias, false, holder)
                                .is_some_and(|error| error.contains("apply-settings")),
                            "{}/{}: equivalent products must reach the resident settings gate",
                            first.exchange_name,
                            alias.exchange_name
                        );
                        let result = registry
                            .obtain("u", &alias, false, holder, None, Arc::new(|_| true))
                            .await;
                        assert!(matches!(result, Err(error) if error.contains("apply-settings")));
                    }
                    assert!(retained.matches_init("u", &alias));
                    assert_eq!(testing::holdings(&registry).len(), 1);
                    assert_eq!(registry.account_count(), 1);
                    assert!(registry.holds(&retained, 7));
                    assert!(!registry.holds(&retained, 8));
                    assert!(retained.handle.disposal_cause().is_none());
                    let renamed = InitPayload {
                        account_name: "same spelling renamed".into(),
                        ..first.clone()
                    };
                    let renamed = registry
                        .obtain("u", &renamed, false, 7, None, Arc::new(|_| true))
                        .await
                        .unwrap();
                    assert!(Arc::ptr_eq(&renamed, &retained));
                    registry.dispose(&retained, Disposal::PageDisposed);
                }
            }
        })
        .await;
}

fn check_okx_environment_alias_identity(base: &str, demo: &str) {
    let original = InitPayload {
        exchange_name: base.into(),
        testnet: Some(true),
        ..init()
    };
    let actor = identity::actor_digest("u", &original).unwrap();
    for testnet in [false, true] {
        let alias = InitPayload {
            exchange_name: demo.into(),
            testnet: Some(testnet),
            ..original.clone()
        };
        assert_eq!(
            identity::digest("u", &original).unwrap(),
            identity::digest("u", &alias).unwrap()
        );
        assert_eq!(
            actor,
            identity::actor_digest("u", &alias).unwrap(),
            "{base}/{demo}"
        );
    }
    for changed in [
        InitPayload {
            testnet: Some(false),
            ..original.clone()
        },
        InitPayload {
            key: "another-public-key".into(),
            ..original.clone()
        },
        InitPayload {
            exchange_name: if base == "okx" { "okxeu" } else { "okx" }.into(),
            ..original.clone()
        },
    ] {
        assert_ne!(actor, identity::actor_digest("u", &changed).unwrap());
    }
    assert_ne!(actor, identity::actor_digest("v", &original).unwrap());
    assert_eq!(
        identity::actor_digest("u", &init()).unwrap().as_deref(),
        Some("16b4dec30a65d36e34c43a9f5c927abb5b0fb639e71006fa942f6cde06b2b01f")
    );
}

#[tokio::test]
async fn okx_environment_aliases_reach_the_resident_settings_gate() {
    check_okx_environment_alias_settings_gate("okx", "okxdemo").await;
}

#[tokio::test]
async fn okx_environment_aliases_eu_reach_the_resident_settings_gate() {
    check_okx_environment_alias_settings_gate("okxeu", "okxeudemo").await;
}

#[test]
fn okx_environment_aliases_keep_one_actor_identity() {
    check_okx_environment_alias_identity("okx", "okxdemo");
}

#[test]
fn okx_environment_aliases_eu_keep_one_actor_identity() {
    check_okx_environment_alias_identity("okxeu", "okxeudemo");
}

#[test]
fn okx_environment_aliases_spot_keep_one_actor_identity() {
    check_okx_environment_alias_identity("okxspot", "okxdemospot");
}

#[tokio::test]
async fn effective_demo_aliases_keep_one_actor_and_the_settings_gate() {
    tokio::task::LocalSet::new()
        .run_until(async {
            for (base, demo) in [("okx", "okxdemo"), ("okxeu", "okxeudemo"), ("okxspot", "okxdemospot")] {
                for (resident, proposed) in [(base, demo), (demo, base)] {
                    let registry = tests::registry();
                    let first = InitPayload {
                        exchange_name: resident.into(),
                        testnet: Some(true),
                        ..init()
                    };
                    let alias = InitPayload {
                        exchange_name: proposed.into(),
                        account_name: "equivalent demo alias".into(),
                        ..first.clone()
                    };
                    assert_eq!(identity::digest("u", &first).unwrap(), identity::digest("u", &alias).unwrap());
                    assert_eq!(engine_options(&first, false), engine_options(&alias, false));
                    let retained = account(&registry, "u", &first);
                    registry.obtain("u", &first, false, 7, None, Arc::new(|_| true)).await.unwrap();
                    assert!(registry.rebuild_refusal("u", &alias, false, 8).is_some(),
                        "{resident}/{proposed}: different alias routing must use the resident settings gate");
                    assert!(registry.obtain("u", &alias, false, 8, None, Arc::new(|_| true)).await.is_err());
                    assert_eq!(identity::registry_name("u", &alias).unwrap(), retained.registry_name());
                    assert_eq!(registry.account_count(), 1);
                    assert!(Arc::ptr_eq(&registry.held("u", &first.account_name, 7).unwrap(), &retained));
                    assert!(registry.held("u", &alias.account_name, 8).is_none());
                    assert!(retained.handle.disposal_cause().is_none());
                    let other_key = InitPayload { key: "another-public-key".into(), ..alias.clone() };
                    assert_ne!(identity::registry_name("u", &other_key).unwrap(), retained.registry_name());
                    assert_ne!(identity::registry_name("v", &alias).unwrap(), retained.registry_name());
                    let mainnet = InitPayload { exchange_name: base.into(), testnet: Some(false), ..first.clone() };
                    assert_ne!(identity::registry_name("u", &mainnet).unwrap(), retained.registry_name());
                    let other_site = InitPayload { exchange_name: if base == "okx" { "okxeu" } else { "okx" }.into(), ..first.clone() };
                    assert_ne!(identity::registry_name("u", &other_site).unwrap(), retained.registry_name());
                    registry.dispose(&retained, Disposal::PageDisposed);
                }
            }
        })
        .await;
}

#[tokio::test]
async fn fixround_sibling_products_keep_two_live_actors_for_one_credential() {
    tokio::task::LocalSet::new().run_until(async {
        for (first_venue, second_venue) in [
            ("binance", "binanceinverse"),
            ("binance", "binancespot"),
            ("bitget", "bitgetusdc"),
            ("bybitinverse", "bybitspot"),
            ("kucoin", "kucoinspot"),
            ("coinbase", "coinbasespot"),
        ] {
            let registry = tests::registry();
            let first = InitPayload { exchange_name: first_venue.into(), ..init() };
            let second = InitPayload {
                exchange_name: second_venue.into(),
                account_name: "sibling product".into(),
                ..first.clone()
            };
            assert_eq!(identity::digest("u", &first).unwrap(), identity::digest("u", &second).unwrap());
            let retained = account(&registry, "u", &first);
            let first_join = registry.obtain("u", &first, false, 7, None, Arc::new(|_| true)).await.unwrap();
            assert!(Arc::ptr_eq(&retained, &first_join));
            let alias = InitPayload { account_name: "same product alias".into(), ..first.clone() };
            let alias_join = registry.obtain("u", &alias, false, 7, None, Arc::new(|_| true)).await.unwrap();
            assert!(Arc::ptr_eq(&alias_join, &retained));
            let another_key = InitPayload { key: "another-public-key".into(), ..second.clone() };
            assert!(registry.rebuild_refusal("u", &another_key, false, 7).is_none());
            assert!(registry.rebuild_refusal("u", &second, false, 7).is_none(),
                "{first_venue}/{second_venue}: sibling product must not become an implicit settings replacement");
            let sibling = account(&registry, "u", &second);
            let second_join = registry.obtain("u", &second, false, 7, None, Arc::new(|_| true)).await.unwrap();
            assert!(Arc::ptr_eq(&second_join, &sibling));
            assert!(!Arc::ptr_eq(&first_join, &second_join));
            assert_ne!(retained.registry_name(), sibling.registry_name());
            assert_eq!(registry.account_count(), 2);
            assert!(Arc::ptr_eq(&registry.held("u", &first.account_name, 7).unwrap(), &retained));
            assert!(Arc::ptr_eq(&registry.held("u", &second.account_name, 7).unwrap(), &sibling));
            registry.release_label(&retained, 7, &first.account_name, Disposal::PageDisposed);
            registry.release_label(&retained, 7, &alias.account_name, Disposal::PageDisposed);
            assert!(registry.held("u", &second.account_name, 7).is_some());
            assert!(sibling.handle.disposal_cause().is_none());
            registry.dispose(&retained, Disposal::PageDisposed);
            registry.dispose(&sibling, Disposal::PageDisposed);
        }
    }).await;
}

#[tokio::test(start_paused = true)]
async fn fixround_grvt_login_key_requires_explicit_settings_and_enters_replacement_build() {
    use std::future::Future;
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let original = InitPayload {
                exchange_name: "grvt".into(),
                grvt_trading_account_id: Some("42".into()),
                grvt_signer_address: Some("0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into()),
                ..init()
            };
            let changed = InitPayload {
                key: "replacement-public-login-key".into(),
                ..original.clone()
            };
            assert_eq!(
                identity::digest("u", &original).unwrap(),
                identity::digest("u", &changed).unwrap()
            );
            let retained = account(&registry, "u", &original);
            let joined = registry
                .obtain("u", &original, false, 7, None, Arc::new(|_| true))
                .await
                .unwrap();
            assert!(Arc::ptr_eq(&joined, &retained));
            for holder in [7, 8] {
                let refused = registry
                    .obtain("u", &changed, false, holder, None, Arc::new(|_| true))
                    .await;
                assert!(
                    matches!(refused, Err(error) if error.contains("apply-settings")),
                    "changed login key was silently accepted without replacing its provider"
                );
            }
            assert!(retained.handle.disposal_cause().is_none());
            registry.pacer.admit().await;
            let apply = registry.apply_settings(
                "u",
                &changed,
                retained.clone(),
                7,
                Some(("synthetic-token".into(), now_ms() + 60_000)),
                Arc::new(|_| true),
            );
            tokio::pin!(apply);
            assert!(
                std::future::poll_fn(|cx| std::task::Poll::Ready(
                    apply.as_mut().poll(cx).is_pending()
                ))
                .await,
                "explicit settings must enter construction, never return the old login provider"
            );
            // Keep another owner usable while Alice's replacement is deferred.
            let bob = account(&registry, "v", &original);
            let bob_join = registry
                .obtain("v", &original, false, 9, None, Arc::new(|_| true))
                .await
                .unwrap();
            assert!(Arc::ptr_eq(&bob, &bob_join));
            let superseding = registry
                .begin_init(
                    "u",
                    retained.registry_name(),
                    false,
                    &retained.fingerprint,
                    None,
                )
                .unwrap();
            tokio::time::advance(Duration::from_secs(1)).await;
            assert!(matches!(apply.await, Err(error) if error.contains("superseded")));
            assert!(retained.handle.disposal_cause().is_none());
            assert!(registry.held("u", &original.account_name, 7).is_some());
            assert!(registry.held("v", &original.account_name, 9).is_some());
            drop(superseding);
            registry.dispose(&retained, Disposal::PageDisposed);
            registry.dispose(&bob, Disposal::PageDisposed);
        })
        .await;
}

#[tokio::test]
async fn labels_share_one_identity_and_release_independently() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let original = init();
            let account = account(&registry, "u", &original);
            let renamed = InitPayload {
                account_name: "second label".into(),
                ..original.clone()
            };
            let a = registry
                .obtain("u", &original, false, 7, None, Arc::new(|_| true))
                .await
                .unwrap();
            let b = registry
                .obtain("u", &renamed, false, 7, None, Arc::new(|_| true))
                .await
                .unwrap();
            assert!(Arc::ptr_eq(&a, &b) && Arc::ptr_eq(&b, &account));
            assert_eq!(registry.account_count(), 1);
            registry.release_label(&account, 7, &original.account_name, Disposal::Orphaned);
            assert!(registry.held("u", &original.account_name, 7).is_none());
            assert!(registry.held("u", &renamed.account_name, 7).is_some());
            assert!(registry.holds(&account, 7));
        })
        .await;
}

#[tokio::test]
async fn known_labels_enumerate_every_label_has_label_answers_for() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let original = init();
            let account = account(&registry, "u", &original);
            let renamed = InitPayload {
                account_name: "second label".into(),
                ..original.clone()
            };
            registry
                .obtain("u", &renamed, false, 7, None, Arc::new(|_| true))
                .await
                .unwrap();
            account
                .holders
                .lock()
                .unwrap()
                .departed_labels
                .insert("left label".into());
            let known = account.known_labels();
            assert_eq!(
                known,
                [account.name.as_str(), "left label", "second label"]
                    .map(String::from)
                    .into()
            );
            assert!(known.iter().all(|label| account.has_label(label)));
            assert!(!account.has_label("stranger"));
        })
        .await;
}

#[tokio::test]
async fn identity_broadcast_reaches_each_label_once_and_counts_one_socket() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let first = init();
            let account = account(&registry, "u", &first);
            let second = InitPayload {
                account_name: "second label".into(),
                ..first.clone()
            };
            let (a, mut a_sent, _) = crate::out::Out::channel(16);
            let a = a
                .with_account_label(&first.account_name)
                .with_instance_id(Some("first-registration"));
            let (b, mut b_sent, _) = crate::out::Out::channel(16);
            let b = b
                .with_account_label(&second.account_name)
                .with_instance_id(Some("second-registration"));
            for (init, out) in [(&first, a), (&second, b)] {
                let joined = registry
                    .obtain("u", init, false, 7, None, out.outbox())
                    .await
                    .unwrap();
                assert!(Arc::ptr_eq(&joined, &account));
            }
            let update = crate::envelope::msg(&account.name, "log", json!({"message":"fixture"}));
            let holding = account.reach_live(Some(update.clone()));
            assert_eq!(holding.live, [7]);
            assert!(!holding.parked);
            for (sent, label, id) in [
                (
                    &mut a_sent,
                    first.account_name.as_str(),
                    "first-registration",
                ),
                (
                    &mut b_sent,
                    second.account_name.as_str(),
                    "second-registration",
                ),
            ] {
                let frame: Value = serde_json::from_str(&sent.try_recv().unwrap()).unwrap();
                assert_eq!(frame["d"]["accountName"], label);
                assert_eq!(frame["d"]["instanceId"], id);
                assert!(sent.try_recv().is_err());
            }
            registry.release_label(&account, 7, &second.account_name, Disposal::PageDisposed);
            assert_eq!(account.reach_live(Some(update)).live, [7]);
            assert!(a_sent.try_recv().is_ok());
            assert!(b_sent.try_recv().is_err());
        })
        .await;
}

#[tokio::test]
async fn identity_cache_keys_do_not_override_another_accounts_wire_label() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let original = init();
            let first = account(&registry, "u", &original);
            let other = InitPayload {
                account_name: "other account".into(),
                key: "synthetic-key-B".into(),
                ..original.clone()
            };
            let second = account(&registry, "u", &other);
            let alias = InitPayload {
                account_name: second.registry_name().to_owned(),
                ..original
            };
            for init in [&alias, &other] {
                registry
                    .obtain("u", init, false, 7, None, Arc::new(|_| true))
                    .await
                    .unwrap();
            }
            assert!(Arc::ptr_eq(
                &registry.held("u", &alias.account_name, 7).unwrap(),
                &first
            ));
            registry.release_label(&first, 7, &alias.account_name, Disposal::PageDisposed);
            assert!(registry.held("u", &alias.account_name, 7).is_none());
            assert!(Arc::ptr_eq(
                &registry.held("u", &other.account_name, 7).unwrap(),
                &second
            ));
        })
        .await;
}

#[tokio::test]
async fn mixed_rollout_name_collisions_refuse_without_rebuilding_either_mode() {
    tokio::task::LocalSet::new()
        .run_until(async {
            for identified_first in [true, false] {
                let registry = tests::registry();
                let identified = init();
                let legacy = InitPayload {
                    account_name: identity::digest("u", &identified).unwrap().unwrap(),
                    exchange_name: "txflow".into(),
                    ..identified.clone()
                };
                assert!(!identity::enabled(&legacy));
                let (existing, proposed) = if identified_first {
                    (&identified, &legacy)
                } else {
                    (&legacy, &identified)
                };
                let retained = account(&registry, "u", existing);
                assert!(registry.rebuild_refusal("u", proposed, false, 7).is_some());
                assert!(retained.handle.disposal_cause().is_none());
                assert_eq!(registry.account_count(), 1);
            }
        })
        .await;
}

#[tokio::test]
async fn equal_labels_keep_distinct_keys_and_users_separate() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let first = init();
            let second = InitPayload {
                key: "synthetic-key-B".into(),
                ..first.clone()
            };
            let a = account(&registry, "u", &first);
            let b = account(&registry, "u", &second);
            let other_user = account(&registry, "v", &first);
            for (user, init, expected, holder) in [
                ("u", &first, &a, 7),
                ("u", &second, &b, 8),
                ("v", &first, &other_user, 9),
            ] {
                let attached = registry
                    .obtain(user, init, false, holder, None, Arc::new(|_| true))
                    .await
                    .unwrap();
                assert!(Arc::ptr_eq(&attached, expected));
            }
            assert_eq!(registry.account_count(), 3);
            assert!(!registry.holds(&a, 8) && !registry.holds(&a, 9));
            assert!(!registry.holds(&b, 7));
        })
        .await;
}

// Label resolution needs a mode, not credentials or Linux-only protected pages.
fn live_activity_account(registry: &Registry, user: &str, init: &InitPayload) -> Arc<Account> {
    live_activity_account_with_inbox(registry, user, init).0
}

fn live_activity_account_with_inbox(
    registry: &Registry,
    user: &str,
    init: &InitPayload,
) -> (
    Arc<Account>,
    tokio::sync::mpsc::UnboundedReceiver<crate::algos::AlgoInput>,
) {
    use safe_cex_engine::signing::Signer;
    let (account, inbox) = account_with_inbox(
        registry,
        user,
        &InitPayload {
            signing_mode: None,
            ..init.clone()
        },
    );
    if init.signing_mode.as_deref() == Some("delegated") {
        let protection = Arc::new(safe_cex_crypto::signer::LocalSigner::new())
            .protect()
            .unwrap();
        account
            .signing
            .set_test_resident(ResidentCopy::test_protected_provider(
                protection,
                Default::default(),
            ));
    }
    (account, inbox)
}

#[tokio::test]
async fn live_algo_read_observes_each_host_without_renewing_holders_and_detects_replacement() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (account, mut inbox) = live_activity_account_with_inbox(
                &registry,
                "u",
                &InitPayload {
                    signing_mode: Some("delegated".into()),
                    ..init()
                },
            );
            let holders = account.holders.version();
            let read = crate::live_algos::read(registry.clone(), "u".into());
            let answer = async {
                let Some(crate::algos::AlgoInput::ActivitySnapshot { reply }) = inbox.recv().await
                else {
                    panic!("expected pure observation");
                };
                reply
                    .send(crate::live_algos::rows(
                        &Default::default(),
                        &Default::default(),
                    ))
                    .ok()
                    .unwrap();
            };
            let (result, ()) = tokio::join!(read, answer);
            assert_eq!(result["status"], "algos");
            assert_eq!(result["accounts"][0]["accountId"], account.registry_name());
            assert_eq!(result["accounts"][0]["total"], 0);
            assert_eq!(account.holders.version(), holders);
            let read = crate::live_algos::read(registry.clone(), "u".into());
            let replaced = async {
                let Some(crate::algos::AlgoInput::ActivitySnapshot { reply }) = inbox.recv().await
                else {
                    panic!("expected pure observation");
                };
                registry
                    .accounts
                    .lock()
                    .unwrap()
                    .remove(&("u".into(), account.registry_name().into()));
                reply
                    .send(crate::live_algos::rows(
                        &Default::default(),
                        &Default::default(),
                    ))
                    .ok()
                    .unwrap();
            };
            let (result, ()) = tokio::join!(read, replaced);
            assert_eq!(result, json!({"status":"unavailable"}));
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn live_algo_slow_host_is_unavailable_within_one_second() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let (_account, _inbox) = live_activity_account_with_inbox(
                &registry,
                "u",
                &InitPayload {
                    signing_mode: Some("delegated".into()),
                    ..init()
                },
            );
            let started = tokio::time::Instant::now();
            assert_eq!(
                crate::live_algos::read(registry, "u".into()).await,
                json!({"status":"unavailable"})
            );
            assert_eq!(started.elapsed(), std::time::Duration::from_secs(1));
        })
        .await;
}

#[tokio::test]
async fn live_algo_membership_is_owner_scoped_and_detects_account_and_mode_changes() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let delegated = live_activity_account(
                &registry,
                "u",
                &InitPayload {
                    signing_mode: Some("delegated".into()),
                    ..init()
                },
            );
            let cosigned = live_activity_account(
                &registry,
                "u",
                &InitPayload {
                    key: "synthetic-key-C".into(),
                    account_name: "Cosigned".into(),
                    ..init()
                },
            );
            live_activity_account(
                &registry,
                "disrupt:u",
                &InitPayload {
                    signing_mode: Some("delegated".into()),
                    ..init()
                },
            );
            let snapshot = registry.live_algo_accounts("u").unwrap();
            assert_eq!(snapshot.accounts.len(), 1);
            assert!(Arc::ptr_eq(&snapshot.accounts[0], &delegated));
            assert!(snapshot.unchanged(&registry));
            use safe_cex_engine::signing::Signer;
            cosigned
                .signing
                .set_test_resident(ResidentCopy::test_protected_provider(
                    Arc::new(safe_cex_crypto::signer::LocalSigner::new())
                        .protect()
                        .unwrap(),
                    Default::default(),
                ));
            assert!(!snapshot.unchanged(&registry));
            let snapshot = registry.live_algo_accounts("u").unwrap();
            assert_eq!(snapshot.accounts.len(), 2);
            registry
                .accounts
                .lock()
                .unwrap()
                .remove(&("u".into(), delegated.registry_name().into()));
            assert!(!snapshot.unchanged(&registry));
            assert!(
                registry
                    .live_algo_accounts("nobody")
                    .unwrap()
                    .accounts
                    .is_empty()
            );
        })
        .await;
}

#[tokio::test]
async fn live_algo_complete_read_never_turns_a_missing_host_into_empty() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            live_activity_account(
                &registry,
                "u",
                &InitPayload {
                    signing_mode: Some("delegated".into()),
                    ..init()
                },
            );
            assert_eq!(
                crate::live_algos::read(registry.clone(), "u".into()).await,
                json!({"status":"unavailable"})
            );
            let foreign = crate::live_algos::read(registry.clone(), "disrupt:u".into()).await;
            assert_eq!(foreign["status"], "algos");
            assert_eq!(foreign["accounts"], json!([]));
        })
        .await;
}

#[tokio::test]
async fn a_live_activity_scan_retries_interleaved_alias_attachments() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let a = live_activity_account(
                &registry,
                "u",
                &InitPayload {
                    account_name: "A".into(),
                    signing_mode: Some("delegated".into()),
                    ..init()
                },
            );
            let b = live_activity_account(
                &registry,
                "u",
                &InitPayload {
                    account_name: "B".into(),
                    key: "synthetic-key-B".into(),
                    signing_mode: Some("delegated".into()),
                    ..init()
                },
            );
            let mut scans = 0;
            let found = registry.scan_delegated_label("u", "bybit", "phone", |index, first| {
                if index == 0 {
                    scans += 1;
                    if scans == 1 {
                        let second = if Arc::ptr_eq(first, &a) { &b } else { &a };
                        // The first candidate was already scanned without phone. It
                        // gains phone before the second, so the second is never unique.
                        first.hold_label(
                            71,
                            Live {
                                outbox: Arc::new(|_| true),
                                token: None,
                            },
                            "phone",
                        );
                        second.hold_label(
                            72,
                            Live {
                                outbox: Arc::new(|_| true),
                                token: None,
                            },
                            "phone",
                        );
                    }
                }
            });
            assert!(found.is_none());
            assert_eq!(scans, 2, "the changed scan must be retried");
            let mut attempts = 0;
            let found = registry.scan_delegated_label("u", "bybit", "A", |index, first| {
                if index == 0 {
                    attempts += 1;
                    first.hold_label(
                        73,
                        Live {
                            outbox: Arc::new(|_| true),
                            token: None,
                        },
                        "churn",
                    );
                }
            });
            assert!(found.is_none());
            assert_eq!(
                attempts, 3,
                "continued mutations must exhaust the bounded retries"
            );
            registry.dispose(&a, Disposal::PageDisposed);
            registry.dispose(&b, Disposal::PageDisposed);
        })
        .await;
}

#[tokio::test]
async fn a_live_activity_scan_rechecks_membership_and_signing_generations() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let a = live_activity_account(
                &registry,
                "u",
                &InitPayload {
                    account_name: "phone".into(),
                    signing_mode: Some("delegated".into()),
                    ..init()
                },
            );
            for change_membership in [true, false] {
                let mut scans = 0;
                let found = registry.scan_delegated_label("u", "bybit", "phone", |_, _| {
                    scans += 1;
                    if scans == 1 {
                        if change_membership {
                            let mut accounts = registry.accounts.lock().unwrap();
                            let key = (a.user.clone(), a.registry_name().to_owned());
                            let removed = accounts.remove(&key).unwrap();
                            accounts.insert(key, removed);
                        } else {
                            a.signing.set_test_resident(a.delegated().unwrap());
                        }
                    }
                });
                assert!(found.is_some_and(|found| Arc::ptr_eq(&found, &a)));
                assert_eq!(scans, 2, "even an ABA mutation must trigger another scan");
            }
            let mut holders = a.holders.lock().unwrap();
            holders.departed_labels.insert("changing".into());
            assert!(registry.delegated_by_label("u", "bybit", "phone").is_none());
            drop(holders);
            assert!(registry.delegated_by_label("u", "bybit", "phone").is_some());
            registry.dispose(&a, Disposal::PageDisposed);
        })
        .await;
}

#[tokio::test]
async fn a_live_activity_engine_read_survives_poisoned_label_locks() {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let a = live_activity_account(
                &registry,
                "u",
                &InitPayload {
                    account_name: "phone".into(),
                    signing_mode: Some("delegated".into()),
                    ..init()
                },
            );
            let b = live_activity_account(
                &registry,
                "u",
                &InitPayload {
                    account_name: "other".into(),
                    key: "synthetic-key-B".into(),
                    ..init()
                },
            );
            assert!(registry.delegated_by_label("u", "bybit", "phone").is_some());
            for poisoned in 0..3 {
                assert!(
                    catch_unwind(AssertUnwindSafe(|| {
                        match poisoned {
                            0 => {
                                let _guard = b.holders.lock().unwrap();
                                panic!("poison another account");
                            }
                            1 => {
                                let _guard = registry.accounts.lock().unwrap();
                                panic!("poison membership");
                            }
                            _ => a.signing.poison_label_state(),
                        }
                    }))
                    .is_err()
                );
                let read_registry = registry.clone();
                let read_account = a.clone();
                let answer = a
                    .handle
                    .read(move |store| {
                        crate::live_position::read_resolved(
                            &read_registry,
                            &read_account,
                            ("u", "bybit", "phone"),
                            store,
                            "BTCUSDT",
                        )
                    })
                    .await;
                assert_eq!(
                    answer,
                    Some(crate::live_position::LivePosition::Unavailable)
                );
                assert_eq!(
                    a.handle.read(|_| 42).await,
                    Some(42),
                    "engine remains alive"
                );
                match poisoned {
                    0 => b.holders.clear_poison(),
                    1 => registry.accounts.clear_poison(),
                    _ => a.signing.clear_label_poison(),
                }
            }
            registry.dispose(&a, Disposal::PageDisposed);
            registry.dispose(&b, Disposal::PageDisposed);
        })
        .await;
}

#[tokio::test]
async fn a_live_activity_scan_keeps_poisoned_foreign_owners_and_venues_out_of_scope() {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let init = InitPayload {
                account_name: "phone".into(),
                signing_mode: Some("delegated".into()),
                ..init()
            };
            let a = live_activity_account(&registry, "u", &init);
            let foreign = live_activity_account(&registry, "v", &init);
            let other_venue = live_activity_account(
                &registry,
                "u",
                &InitPayload {
                    exchange_name: "binance".into(),
                    ..init
                },
            );
            for outside in [&foreign, &other_venue] {
                assert!(
                    catch_unwind(AssertUnwindSafe(|| {
                        let _guard = outside.holders.lock().unwrap();
                        panic!("poison an out-of-scope account");
                    }))
                    .is_err()
                );
            }
            let found = registry.delegated_by_label("u", "bybit", "phone").unwrap();
            assert!(Arc::ptr_eq(&found, &a));
            for outside in [&foreign, &other_venue] {
                outside.holders.clear_poison();
                registry.dispose(outside, Disposal::PageDisposed);
            }
            registry.dispose(&a, Disposal::PageDisposed);
        })
        .await;
}

/// Codex on #4046 at 5763cf25: a label shared with a COSIGNED account names
/// neither, so the Live Activity read never answers with the DELEGATED one's position.
#[tokio::test]
async fn a_live_activity_label_shared_across_modes_names_no_account() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let delegated = InitPayload {
                account_name: "phone".into(),
                signing_mode: Some("delegated".into()),
                ..init()
            };
            let cosigned = InitPayload {
                key: "synthetic-key-B".into(),
                signing_mode: None,
                ..delegated.clone()
            };
            let a = live_activity_account(&registry, "u", &delegated);
            let found = registry.delegated_by_label("u", "bybit", "phone");
            assert!(found.is_some_and(|found| Arc::ptr_eq(&found, &a)));
            let b = live_activity_account(&registry, "u", &cosigned);
            assert!(registry.delegated_by_label("u", "bybit", "phone").is_none());
            registry.dispose(&a, Disposal::PageDisposed);
            assert!(registry.delegated_by_label("u", "bybit", "phone").is_none());
            registry.dispose(&b, Disposal::PageDisposed);
        })
        .await;
}

/// Codex on #4046 at f57440dc: the label is resolved in the same engine turn as the
/// store read, so a label that moved to another account while the read queued, and
/// back again before a later check, never answers with this account's position.
#[tokio::test]
async fn a_live_activity_read_answers_only_while_its_label_names_the_account() {
    use safe_cex_engine::model::{Limits, Market, MinMax, Position, PositionSide, Precision};
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let delegated = InitPayload {
                account_name: "phone".into(),
                signing_mode: Some("delegated".into()),
                ..init()
            };
            let a = live_activity_account(&registry, "u", &delegated);
            let mut store = safe_cex_engine::Store::default();
            store.set_markets(vec![Market {
                id: "BTCUSDT".into(),
                symbol: "BTCUSDT".into(),
                pretty_symbol: None,
                base: "BTC".into(),
                quote: "USDT".into(),
                active: true,
                precision: Precision {
                    amount: 0.001,
                    price: 0.01,
                },
                limits: Limits {
                    amount: MinMax {
                        min: 0.001,
                        max: 1000.,
                    },
                    leverage: MinMax { min: 1., max: 100. },
                    price: None,
                },
                contract_size: Some(1.),
                is_expiring: None,
                is_inverse: None,
                is_spot: None,
                is_perpetual: None,
                is_read_only: None,
                isolated_only: None,
                reduce_only_market: false,
                taker_fee: None,
                maker_fee: None,
            }]);
            store.set_positions(vec![Position {
                id: "BTCUSDT-long".into(),
                symbol: "BTCUSDT".into(),
                side: PositionSide::Long,
                entry_price: 100.0,
                notional: 100.0,
                leverage: 1.0,
                margin_type: None,
                position_mode: None,
                unrealized_pnl: 0.0,
                realized_pnl: None,
                contracts: 1.0,
                liquidation_price: 0.0,
                margin_size: None,
                last_update: None,
            }]);
            let label = ("u", "bybit", "phone");
            let read = |registry: &Registry| {
                crate::live_position::read_resolved(registry, &a, label, &store, "BTCUSDT")
            };
            assert!(matches!(
                read(&registry),
                crate::live_position::LivePosition::Open { .. }
            ));
            let cosigned = InitPayload {
                key: "synthetic-key-B".into(),
                signing_mode: None,
                ..delegated.clone()
            };
            let b = live_activity_account(&registry, "u", &cosigned);
            assert_eq!(
                read(&registry),
                crate::live_position::LivePosition::Unavailable
            );
            registry.dispose(&b, Disposal::PageDisposed);
            registry.dispose(&a, Disposal::PageDisposed);
        })
        .await;
}

#[tokio::test]
async fn parked_holder_prevents_implicit_settings_changes_and_renamed_resume_keeps_identity() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let first = init();
            let account = account(&registry, "u", &first);
            let renamed = InitPayload {
                account_name: "phone label".into(),
                ..first.clone()
            };
            registry
                .obtain("u", &renamed, false, 7, None, Arc::new(|_| true))
                .await
                .unwrap();
            registry.park("resume".into(), "u", vec![(account.clone(), 7)]);
            let changed = InitPayload {
                enable_spot_markets: Some(true),
                ..first.clone()
            };
            assert!(registry.rebuild_refusal("u", &changed, false, 8).is_some());
            assert_eq!(registry.account_count(), 1);
            let frames = Arc::new(Mutex::new(Vec::new()));
            let captured = frames.clone();
            let outbox: Outbox = Arc::new(move |text| {
                captured.lock().unwrap().push(text);
                true
            });
            let resumed = registry.resume(
                "resume",
                "u",
                9,
                ("synthetic-token".into(), now_ms() + 60_000),
                &|_| outbox.clone(),
            );
            assert_eq!(resumed.len(), 1);
            assert!(Arc::ptr_eq(&resumed[0], &account));
            assert_eq!(account.labels(9), [renamed.account_name]);
            account.notify(crate::envelope::msg(&account.name, "test", Value::Null));
            let frame: Value = serde_json::from_str(&frames.lock().unwrap()[0]).unwrap();
            assert_eq!(frame["d"]["accountName"], "phone label");
        })
        .await;
}

#[tokio::test]
async fn label_lookup_selects_the_requested_holder_across_identity_modes() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let identified = init();
            let identity_account = account(&registry, "u", &identified);
            let legacy = InitPayload {
                exchange_name: "bybitinverse".into(),
                key: "synthetic-other-key".into(),
                ..identified.clone()
            };
            let legacy_account = account(&registry, "u", &legacy);
            for (init, holder) in [(&identified, 7), (&legacy, 8)] {
                registry
                    .obtain("u", init, false, holder, None, Arc::new(|_| true))
                    .await
                    .unwrap();
            }
            assert!(Arc::ptr_eq(
                &registry.held("u", &legacy.account_name, 8).unwrap(),
                &legacy_account
            ));
            assert!(registry.holds(&identity_account, 7));
            assert!(Arc::ptr_eq(
                &registry.held("u", &identified.account_name, 7).unwrap(),
                &identity_account
            ));
            assert!(registry.held("u", &identified.account_name, 9).is_none());
            assert!(
                registry
                    .held("other-user", &identified.account_name, 7)
                    .is_none()
            );
        })
        .await;
}

#[tokio::test]
async fn fixround_fatal_signer_notices_reach_each_live_alias() {
    tokio::task::LocalSet::new()
        .run_until(async {
            for switch_user in [false, true] {
                let registry = tests::registry();
                let first = init();
                let (mut account, mut algos) = testing::account_on(
                    testing::HeldLoad {
                        placed: Arc::default(),
                        load_after_ms: Some(0.),
                        ticker: true,
                    },
                    ("u", &first.account_name, &first.exchange_name),
                    Some(SignerLink::new(0, Arc::new(|_| true))),
                    first.fingerprint(),
                    Arc::new(crate::algos::Running::new(registry.algos_ended.clone())),
                );
                testing::bind_identity(&mut account, &first);
                testing::register(&registry, &account);
                let mut outputs = Vec::new();
                for (holder, label) in [(7, "first"), (7, "second"), (8, "parked"), (9, "legacy")] {
                    let (out, sent, _) = crate::out::Out::channel(16);
                    let out = out
                        .account(label)
                        .with_account_label(label)
                        .with_instance_id(Some(label));
                    account.hold_registration(
                        holder,
                        out.outbox(),
                        None,
                        label,
                        crate::envelope::AccountSigningMode::Cosigned,
                    );
                    outputs.push((label, out, sent));
                }
                account.holders.lock().unwrap().labels.remove(&9);
                registry.park("parked-resume".into(), "u", vec![(account.clone(), 8)]);
                registry.signer_failed(&account);
                let crate::algos::AlgoInput::Dispose {
                    stopped: Some(stopped),
                    signer_failed: true,
                    ..
                } = algos.recv().await.unwrap()
                else {
                    panic!("fatal signing supplies a captured stop callback");
                };
                if switch_user {
                    let other = self::account(&registry, "v", &first);
                    let (next, mut next_sent, _) = crate::out::Out::channel(16);
                    let next = next.account("first").with_account_label("first");
                    other.hold_registration(
                        7,
                        next.outbox(),
                        None,
                        "first",
                        crate::envelope::AccountSigningMode::Cosigned,
                    );
                    for (label, out, _) in &outputs {
                        out.retire_account(label);
                    }
                    stopped(crate::algos::Kept::from("synthetic algo stopped"));
                    for (_, _, sent) in &mut outputs {
                        assert!(sent.try_recv().is_err(), "retired user output is dropped");
                    }
                    assert!(
                        next_sent.try_recv().is_err(),
                        "the new user receives no old stop notice"
                    );
                    assert!(next.send(crate::envelope::error(Some("first"), "fresh user control")));
                    assert!(next_sent.try_recv().unwrap().contains("fresh user control"));
                    registry.dispose(&other, Disposal::PageDisposed);
                    continue;
                }
                stopped(crate::algos::Kept::from("synthetic algo stopped"));
                for (label, _, mut sent) in outputs {
                    if label == "parked" {
                        assert!(sent.try_recv().is_err());
                        continue;
                    }
                    for expected in ["Remote signing failed repeatedly", "synthetic algo stopped"] {
                        let frame: Value = serde_json::from_str(&sent.try_recv().unwrap()).unwrap();
                        assert_eq!(frame["d"]["accountName"], label);
                        assert_eq!(frame["d"]["instanceId"], label);
                        assert!(frame["d"]["data"][0].as_str().unwrap().contains(expected));
                    }
                    assert!(sent.try_recv().is_err());
                }
            }
        })
        .await;
}

#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn fixround_superseded_settings_keep_the_resident_account() {
    use std::future::Future;
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = tests::registry();
            let mut original = init();
            original.signing_mode = Some("delegated".into());
            let account = account(&registry, "u", &original);
            account.hold_registration(
                7,
                Arc::new(|_| true),
                None,
                &original.account_name,
                crate::envelope::AccountSigningMode::Delegated,
            );
            registry.pacer.admit().await;
            let changed = InitPayload {
                enable_spot_markets: Some(true),
                ..original.clone()
            };
            let apply = registry.apply_settings(
                "u",
                &changed,
                account.clone(),
                7,
                Some(("synthetic-token".into(), now_ms() + 60_000)),
                Arc::new(|_| true),
            );
            tokio::pin!(apply);
            assert!(
                std::future::poll_fn(|cx| std::task::Poll::Ready(
                    apply.as_mut().poll(cx).is_pending()
                ))
                .await
            );
            let superseding = registry
                .begin_init(
                    "u",
                    account.registry_name(),
                    false,
                    &account.fingerprint,
                    None,
                )
                .unwrap();
            tokio::time::advance(Duration::from_secs(1)).await;
            assert!(matches!(apply.await, Err(error) if error.contains("superseded")));
            assert!(account.handle.disposal_cause().is_none());
            assert!(registry.held("u", &original.account_name, 7).is_some());
            assert_eq!(registry.account_count(), 1);
            drop(superseding);
            registry.dispose(&account, Disposal::PageDisposed);
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn public_fallback_cannot_reset_identity_settings_through_a_label() {
    tokio::task::LocalSet::new()
        .run_until(async {
            for parked in [false, true] {
                let registry = tests::registry();
                let original = init();
                let account = account(&registry, "u", &original);
                let alias = InitPayload {
                    account_name: "phone label".into(),
                    ..original.clone()
                };
                for init in [&original, &alias] {
                    registry
                        .obtain("u", init, false, 7, None, Arc::new(|_| true))
                        .await
                        .unwrap();
                }
                if parked {
                    registry.park("resume".into(), "u", vec![(account.clone(), 7)]);
                }
                for label in [&original.account_name, &alias.account_name] {
                    let public = InitPayload {
                        account_name: label.clone(),
                        public_only: Some(true),
                        ..original.clone()
                    };
                    for holder in [7, 8] {
                        assert!(
                            registry.rebuild_refusal("u", &public, true, holder).is_some(),
                            "public fallback must not bypass explicit settings: parked={parked}, holder={holder}, alias={}",
                            label == &alias.account_name,
                        );
                        assert!(
                            registry.obtain("u", &public, true, holder, None, Arc::new(|_| true)).await.is_err(),
                            "trusted construction must retain the same settings refusal"
                        );
                    }
                    assert!(registry.rebuild_refusal("other", &public, true, 7).is_none());
                }
                assert!(account.handle.disposal_cause().is_none());
                assert_eq!(registry.account_count(), 1);
                registry.dispose(&account, Disposal::PageDisposed);
            }
        })
        .await;
}

#[test]
fn twap_binding_tracks_verified_identity_across_labels_and_key_changes() {
    let first = init();
    let same = InitPayload {
        account_name: "renamed".into(),
        ..first.clone()
    };
    let other = InitPayload {
        key: "synthetic-key-B".into(),
        ..first.clone()
    };
    let a = identity::digest("u", &first).unwrap().unwrap();
    let same = identity::digest("u", &same).unwrap().unwrap();
    let b = identity::digest("u", &other).unwrap().unwrap();
    let binding = crate::twap_owner::Binding::new(&a);
    let original = binding.snapshot();
    assert_eq!(original.owner_id, a);
    assert!(!binding.rebind_owner(&same));
    assert_eq!(binding.snapshot(), original);
    assert_ne!(crate::twap_owner::Binding::new(&b).snapshot(), original);
    assert!(binding.rebind_owner(&b));
    assert!(binding.rebind_owner(&a));
    assert_ne!(binding.snapshot().generation, original.generation);
}

/// AGT-196: the venue account digest leaves out the Tealstreet user and the
/// label, so two logins holding one key agree, and any venue scope or key
/// change is another account.
#[test]
fn venue_account_is_the_same_for_every_login_and_distinct_per_venue_account() {
    let first = init();
    let digest = identity::venue_account(&first).unwrap();
    assert_eq!(digest.len(), 64);
    let relabelled = InitPayload {
        account_name: "another login's label".into(),
        instance_id: Some("another device".into()),
        ..first.clone()
    };
    assert_eq!(identity::venue_account(&relabelled).unwrap(), digest);
    for changed in [
        InitPayload {
            key: "synthetic-key-B".into(),
            ..first.clone()
        },
        InitPayload {
            exchange_name: "okx".into(),
            ..first.clone()
        },
        InitPayload {
            testnet: Some(true),
            ..first.clone()
        },
        InitPayload {
            bybit_site_id: Some("BRA_BTL".into()),
            ..first.clone()
        },
        InitPayload {
            subaccount: Some("sub".into()),
            ..first.clone()
        },
    ] {
        assert_ne!(identity::venue_account(&changed).unwrap(), digest);
    }
    // A vault names another account only where the engine trades through one.
    let vault = |exchange_name: &str, vault: Option<&str>| {
        identity::venue_account(&InitPayload {
            exchange_name: exchange_name.into(),
            vault: vault.map(Into::into),
            ..first.clone()
        })
        .unwrap()
    };
    assert_eq!(
        vault("bybit", Some("0xvault")),
        digest,
        "a stray vault on Bybit is the same venue account"
    );
    assert_ne!(
        vault("hyperliquid", Some("0xvault")),
        vault("hyperliquid", None)
    );
    assert_eq!(vault("hyperliquid", Some("")), vault("hyperliquid", None));
    assert!(
        identity::venue_account(&InitPayload {
            key: String::new(),
            ..first
        })
        .is_err()
    );
}

/// TEAL-1517: `key` names the streamed account, so nothing but an address may get that far.
#[test]
fn a_hyperliquid_account_is_counted_by_an_address_never_by_a_secret() {
    let at = |digit: &str| format!("0x{}", digit.repeat(40));
    for venue in ["hyperliquid", "hyperliquidspot"] {
        let init = |key: &str, vault: Option<&str>, main: Option<&str>| InitPayload {
            exchange_name: venue.into(),
            key: key.into(),
            hyperliquid_signer_address: Some(at("b")),
            vault: vault.map(Into::into),
            application_id: main.map(Into::into),
            ..init()
        };
        let (key, vault, main) = (at("a"), at("c"), at("d"));
        let counted = |init: &InitPayload| {
            identity::registry_name("u", init).expect("admitted");
            identity::hyperliquid_stream_account(init)
        };
        assert_eq!(counted(&init(&key, None, None)), key);
        assert_eq!(counted(&init(&key[2..], Some(""), Some(""))), key);
        assert_eq!(counted(&init(&key, None, Some(&main))), main);
        assert_eq!(counted(&init(&key, Some(&vault), None)), vault);
        assert_eq!(counted(&init(&key, Some(&vault), Some(&main))), vault);

        let private_key = format!("0x{}", "1".repeat(64));
        for refused in [private_key.as_str(), &private_key[2..], "synthetic-key", ""] {
            assert!(identity::registry_name("u", &init(refused, None, None)).is_err());
        }
    }
}
