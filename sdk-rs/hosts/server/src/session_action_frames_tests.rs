use super::*;

fn action_key() -> String {
    let hex = format!("{:012x}", crate::accounts::now_ms());
    format!("{}-{}-7101-8101-010101010101", &hex[..8], &hex[8..])
}

/// Every typed grid op, as the shared cases have it.
fn grid_actions() -> Vec<Value> {
    let cases: Vec<Value> =
        serde_json::from_str(include_str!("../tests/data/delegated-full-writes-v1.json")).unwrap();
    let actions: Vec<Value> = cases
        .into_iter()
        .map(|case| case["action"].clone())
        .filter(|action| {
            action["op"]
                .as_str()
                .is_some_and(|op| op.starts_with("grid:"))
        })
        .collect();
    assert_eq!(actions.len(), safe_cex_algo_grid::factory::GRID_OPS.len());
    actions
}

#[tokio::test]
async fn a_cosigned_session_refuses_every_typed_grid_action() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = crate::accounts::tests::registry();
            let account = testing::trading_account(&registry, "A", &init("bybitspot"));
            let (mut session, mut sent) = joined(registry.clone(), "A", account.clone()).await;
            assert_eq!(
                session.order_admission_refusal("synthetic-main", None),
                Some("wrong_signing_mode")
            );
            for grid in grid_actions() {
                action(&mut session, grid.clone(), 1, false).await;
                let refused = action_frame(&mut sent, "order.actionOutcome").await;
                assert_eq!(refused["d"]["outcome"], "refused", "{grid}: {refused}");
                assert_eq!(refused["d"]["error"]["outcome"], "notSent", "{refused}");
            }
            assert!(account.running.jobs().0.is_empty());
            session.close();
            registry.dispose(&account, Disposal::PageDisposed);
        })
        .await;
}

#[tokio::test]
async fn a_delegated_session_hands_every_typed_grid_action_to_the_algos() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = crate::accounts::tests::registry();
            let (account, mut inbox) =
                delegated_account_with_algo_inbox(&registry, "A", "bybit", Tape::default());
            let (mut session, _sent) = joined(registry.clone(), "A", account.clone()).await;
            while inbox.try_recv().is_ok() {}
            for grid in grid_actions() {
                action(&mut session, grid.clone(), 1, false).await;
                let Ok(crate::algos::AlgoInput::Op {
                    op, data, action, ..
                }) = inbox.try_recv()
                else {
                    panic!("{grid} was not handed on");
                };
                assert_eq!(op, grid["op"].as_str().unwrap());
                assert_eq!(serde_json::from_str::<Value>(&data).unwrap(), grid["data"]);
                assert!(action.is_some(), "{op} went without its receipt");
            }
            session.close();
            drop(inbox);
            registry.dispose(&account, Disposal::PageDisposed);
        })
        .await;
}

#[tokio::test]
async fn typed_algo_amend_updates_the_existing_job_without_a_new_order() {
    tokio::task::LocalSet::new().run_until(async {
        for family in ["chaser", "twap"] {
            let registry = crate::accounts::tests::registry();
            let tape = Tape::default();
            let account = delegated_account_with_algos(&registry, "A", "bybit", tape.clone(), true);
            let (mut session, mut sent) = joined(registry.clone(), "A", account.clone()).await;
            action(&mut session, json!({"kind":"algo","op":format!("{family}:start"),"data":j6b_options(family)}), 1, false).await;
            assert_eq!(action_frame(&mut sent, "order.actionOutcome").await["d"]["outcome"], "unknown");
            j6b_wait_writes(&tape, 1).await;
            let jobs = account.running.jobs().0;
            assert_eq!(jobs.len(), 1);
            let update = if family == "chaser" {json!({"maxAttempts":20})} else {json!({"intervalMs":60000,"remainingSlices":2})};
            j6b_raw_action(&mut session, json!({"kind":"algo","op":format!("{family}:amend"),"data":{"id":jobs[0].id,"update":update}}), 0).await;
            let outcome = action_frame(&mut sent, "order.actionOutcome").await;
            assert_eq!(outcome["d"]["outcome"], "unknown", "{family}: {outcome}");
            assert_eq!(account.running.jobs().0, jobs, "same resident job, never stop-and-replace");
            assert_eq!(native_request_rows(&tape, "create").len(), 1);
            j6b_raw_action(&mut session, json!({"kind":"algo","op":format!("{family}:amend"),"data":{"id":"missing","update":update}}), 0).await;
            let refused = action_frame(&mut sent, "order.actionOutcome").await;
            assert_eq!(refused["d"]["outcome"], "refused", "{refused}");
            assert!(refused["d"]["error"]["message"].as_str().unwrap().contains("not amendable"));
            for field in ["size", "side", "symbol"] {
                j6b_raw_action(&mut session, json!({"kind":"algo","op":format!("{family}:amend"),"data":{"id":jobs[0].id,"update":{field:2}}}), 0).await;
                let unsupported = action_frame(&mut sent, "order.actionOutcome").await;
                assert_eq!(unsupported["d"]["outcome"], "unsupported", "{unsupported}");
                assert!(unsupported["d"]["error"]["message"].as_str().unwrap().contains("unsupported amend field"));
            }
            assert_eq!(account.running.jobs().0, jobs);
            assert_eq!(native_request_rows(&tape, "create").len(), 1);
            let stop = if family == "chaser" { "chaser:terminate" } else { "twap:stop" };
            action(&mut session, json!({"kind":"algo","op":stop,"data":jobs[0].id}), 1, false).await;
            assert_eq!(action_frame(&mut sent, "order.actionOutcome").await["d"]["outcome"], "unknown");
            j6b_wait_idle(&account).await;
            j6b_raw_action(&mut session, json!({"kind":"algo","op":format!("{family}:amend"),"data":{"id":jobs[0].id,"update":update}}), 0).await;
            let ended = action_frame(&mut sent, "order.actionOutcome").await;
            assert_eq!(ended["d"]["outcome"], "refused", "{ended}");
            assert!(ended["d"]["error"]["message"].as_str().unwrap().contains("not amendable"));
            assert_eq!(native_request_rows(&tape, "create").len(), 1);
            session.close();
            registry.dispose(&account, Disposal::PageDisposed);
        }
    }).await;
}

#[tokio::test]
async fn delegated_algo_amend_never_bypasses_the_typed_ledger_with_a_legacy_message() {
    tokio::task::LocalSet::new().run_until(async {
        for op in ["chaser:amend", "twap:amend"] {
            let registry = crate::accounts::tests::registry();
            let tape = Tape::default();
            let account = delegated_account_with_algos(&registry, "A", "bybit", tape.clone(), true);
            let (mut session, mut sent) = joined(registry.clone(), "A", account.clone()).await;
            session.handle(&json!({"t":"msg","d":{"accountName":"synthetic-main","op":op,"data":{"id":"missing","update":{"size":2}}}}).to_string()).await.unwrap();
            let error = msg_error_frame(&mut sent).await;
            assert!(error.to_string().contains("DelegatedActionUnavailable"), "{error}");
            assert!(tape.writes.lock().unwrap().is_empty());
            assert!(account.running.jobs().0.is_empty());
            session.close();
            registry.dispose(&account, Disposal::PageDisposed);
        }
    }).await;
}
async fn action(session: &mut Session, action: Value, version: u8, corrupt: bool) -> String {
    let id = action_key();
    let fp = crate::order_contract::action_fingerprint("synthetic-main", &id, &action, 1).unwrap();
    session.handle(&json!({"t":"order.action","d":{"version":version,"accountName":"synthetic-main",
        "intentId":id,"seq":1,"ageMs":0,"fingerprint":if corrupt {"0".repeat(64)} else {fp},"action":action}}).to_string()).await.unwrap();
    id
}
async fn action_frame(sent: &mut crate::out::Receiver, kind: &str) -> Value {
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(text) = sent.recv().await {
            let frame: Value = serde_json::from_str(&text).unwrap();
            if frame["t"] == kind {
                return frame;
            }
        }
        panic!("missing action receipt")
    })
    .await
    .expect("bounded native action receipt")
}

// Session refusals are `{t:"msg",d:{op:"error"}}`, not a top-level frame kind.
async fn msg_error_frame(sent: &mut crate::out::Receiver) -> Value {
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(text) = sent.recv().await {
            let frame: Value = serde_json::from_str(&text).unwrap();
            if frame["t"] == "msg" && frame["d"]["op"] == "error" {
                return frame;
            }
        }
        panic!("missing session error")
    })
    .await
    .expect("bounded session error")
}

fn native_request_rows(tape: &Tape, suffix: &str) -> Vec<Value> {
    tape.requests
        .lock()
        .unwrap()
        .iter()
        .filter(|r| {
            r["path"].as_str().is_some_and(|path| {
                path.ends_with(&format!("/{suffix}")) || path.ends_with(&format!("/{suffix}-batch"))
            })
        })
        .flat_map(|r| {
            r["body"]["request"]
                .as_array()
                .cloned()
                .unwrap_or_else(|| vec![r["body"].clone()])
        })
        .collect()
}

#[tokio::test]
async fn dedicated_actions_coexist_with_partial_activation_on_the_same_session() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = crate::accounts::tests::registry();
            let tape = Tape::default();
            let account = delegated_account(&registry, "A", "bybit", tape.clone());
            let (mut session, mut sent) = joined(registry.clone(), "A", account.clone()).await;
            call(
                &mut session,
                "legacy-cancel",
                "cancelOrders",
                json!([[{"id":"resting-order","symbol":"BTCUSDT"}]]),
            )
            .await;
            let refused = reply(&mut sent, "legacy-cancel").await;
            assert_eq!(refused["success"], false);
            assert_eq!(refused["result"]["name"], "DelegatedActionUnavailable");
            assert!(tape.writes.lock().unwrap().is_empty());
            let id = action(
                &mut session,
                json!({"kind":"cancel","order":{"id":"resting-order","symbol":"BTCUSDT"}}),
                1,
                false,
            )
            .await;
            let result = action_frame(&mut sent, "order.actionOutcome").await;
            assert_eq!(result["d"]["intentId"], id);
            assert_eq!(result["d"]["outcome"], "applied");
            assert_eq!(tape.writes.lock().unwrap().as_slice(), &["cancel"]);
            session.close();
            registry.dispose(&account, Disposal::PageDisposed);
        })
        .await;
}

/// A hand-placed order, edit or cancel already sent when the server stops.
#[tokio::test]
async fn a_shutdown_reports_the_real_result_of_a_write_already_sent() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let resting = json!({"id":"resting-order","symbol":"BTCUSDT"});
            for (kind, payload) in [
                ("place", Value::Null),
                (
                    "amend",
                    json!({"kind":"amend","order":resting,"update":{"price":51000}}),
                ),
                ("cancel", json!({"kind":"cancel","order":resting})),
            ] {
                let registry = crate::accounts::tests::registry();
                let tape = Tape {
                    hold: true,
                    ..Tape::default()
                };
                let account =
                    delegated_account_with_algos(&registry, "A", "bybit", tape.clone(), true);
                account.running.attach(registry.user_drains.get("A"));
                let (mut session, mut sent) = joined(registry.clone(), "A", account.clone()).await;
                if kind == "place" {
                    call(&mut session, "place", "placeOrder", json!([placement()])).await;
                } else {
                    action(&mut session, payload, 1, false).await;
                }
                tokio::time::timeout(Duration::from_secs(5), async {
                    while tape.writes.lock().unwrap().is_empty() {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                })
                .await
                .expect("the write reaches the venue");
                registry.start_drain();
                assert!(
                    session.drain_close().is_none(),
                    "{kind}: the socket stays for its answer"
                );
                shut_down(&registry, &account).await;
                if kind == "place" {
                    tape.finish_placed();
                    let placed = reply(&mut sent, "place").await;
                    assert_eq!(placed["success"], true, "{placed}");
                    assert_eq!(placed["result"], json!(["native-one"]));
                } else {
                    tape.finish_resting();
                    let result = action_frame(&mut sent, "order.actionOutcome").await;
                    assert_eq!(result["d"]["outcome"], "applied", "{kind}: {result}");
                }
                assert!(session.drain_close().is_some(), "{kind}: then it moves");
                assert_eq!(tape.writes.lock().unwrap().len(), 1, "{kind}");
                session.close();
            }
        })
        .await;
}

#[tokio::test]
async fn action_frames_use_real_native_amend_cancel_cancel_all_and_nuke_paths() {
    tokio::task::LocalSet::new().run_until(async {
        for (kind, payload, expected) in [
            ("amend", json!({"kind":"amend","order":{"id":"resting-order","symbol":"BTCUSDT"},"update":{"price":51000}}), vec!["amend"]),
            ("cancel", json!({"kind":"cancel","order":{"id":"resting-order","symbol":"BTCUSDT"}}), vec!["cancel"]),
            ("cancelAll", json!({"kind":"cancelAll"}), vec!["cancel"]),
            ("nuke", json!({"kind":"nuke"}), vec!["cancel","create"]),
        ] {
            let registry = crate::accounts::tests::registry(); let tape = Tape::default();
            let account = delegated_account_with_algos(&registry,"A","bybit",tape.clone(),true);
            let (mut session,mut sent) = joined(registry.clone(),"A",account.clone()).await;
            let id = action(&mut session,payload,1,false).await;
            let ack = action_frame(&mut sent,"order.actionAck").await;
            assert_eq!(ack["d"]["intentId"],id); assert_eq!(ack["d"]["received"],true);
            let result = action_frame(&mut sent,"order.actionOutcome").await;
            assert_eq!(result["d"]["version"],1);
            assert_eq!(result["d"]["intentId"],id);
            assert_eq!(result["d"]["outcome"],"applied","{kind}: {result}");
            assert_eq!(result["d"]["result"]["kind"],kind);
            let writes = tape.writes.lock().unwrap().clone();
            for expected in expected { assert!(writes.iter().any(|w| w == expected),"{kind}: {writes:?}"); }
            if kind != "nuke" { assert!(!writes.iter().any(|w| w == "create")); }
            session.close(); registry.dispose(&account,Disposal::PageDisposed);
        }
    }).await;
}

#[tokio::test]
async fn action_frames_refuse_wrong_version_fingerprint_registration_mode_and_expired_keys() {
    tokio::task::LocalSet::new().run_until(async {
        for case in ["version","fingerprint","binding","mode","expired","pending"] {
            let registry = crate::accounts::tests::registry(); let tape = Tape::default();
            // Hyro is now hosted; TxFlow retains the missing-native-origin refusal control.
            let account = delegated_account(&registry,"A",if case == "mode" {"txflow"} else {"bybit"},tape.clone());
            let (mut session,mut sent) = joined(registry.clone(),"A",account.clone()).await;
            let payload = json!({"kind":"cancelAll"});
            let mut id = action_key();
            if case == "expired" { let hex=format!("{:012x}",crate::accounts::now_ms()-10_001); id=format!("{}-{}-7101-8101-010101010101",&hex[..8],&hex[8..]); }
            let fp = crate::order_contract::action_fingerprint("synthetic-main",&id,&payload,1).unwrap();
            if case == "pending" { session.start_verification("synthetic-main".into(),std::future::pending()); }
            session.handle(&json!({"t":"order.action","d":{"version":if case=="version"{2}else{1},"accountName":"synthetic-main","instanceId":if case=="binding"{Some("other")}else{None},"intentId":id,"seq":1,"ageMs":0,"fingerprint":if case=="fingerprint"{"0".repeat(64)}else{fp},"action":payload}}).to_string()).await.unwrap();
            let reply=action_frame(&mut sent,"order.actionOutcome").await;
            assert_eq!(reply["d"]["outcome"],"refused"); assert_eq!(reply["d"]["error"]["outcome"],"notSent");
            assert!(tape.writes.lock().unwrap().is_empty());
            session.close(); registry.dispose(&account,Disposal::PageDisposed);
        }
    }).await;
}

#[tokio::test]
async fn deferred_action_completion_cannot_cross_from_alice_to_bob() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = crate::accounts::tests::registry();
            let a_tape = Tape {
                hold: true,
                ..Default::default()
            };
            let a = delegated_account(&registry, "A", "bybit", a_tape.clone());
            let (mut alice, mut a_sent) = joined(registry.clone(), "A", a.clone()).await;
            action(
                &mut alice,
                json!({"kind":"cancel","order":{"id":"resting-order","symbol":"BTCUSDT"}}),
                1,
                false,
            )
            .await;
            action_frame(&mut a_sent, "order.actionAck").await;
            tokio::time::timeout(Duration::from_secs(2), async {
                while a_tape.waiting.lock().unwrap().is_empty() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            alice.close();
            let b_tape = Tape::default();
            let b = delegated_account(&registry, "B", "bybit", b_tape.clone());
            let (mut bob, mut b_sent) = joined(registry.clone(), "B", b.clone()).await;
            let b_id = action(
                &mut bob,
                json!({"kind":"cancel","order":{"id":"resting-order","symbol":"BTCUSDT"}}),
                1,
                false,
            )
            .await;
            a_tape.finish_unknown();
            let reply = action_frame(&mut b_sent, "order.actionOutcome").await;
            assert_eq!(reply["d"]["intentId"], b_id);
            assert_eq!(reply["d"]["outcome"], "applied");
            assert_eq!(*b_tape.writes.lock().unwrap(), vec!["cancel"]);
            let stale = tokio::time::timeout(Duration::from_millis(30), async {
                while let Some(text) = a_sent.recv().await {
                    let frame: Value = serde_json::from_str(&text).unwrap();
                    if frame["t"] == "order.actionOutcome" {
                        return Some(frame);
                    }
                }
                None
            })
            .await;
            assert!(!matches!(stale, Ok(Some(_))));
            bob.close();
            registry.dispose(&a, Disposal::PageDisposed);
            registry.dispose(&b, Disposal::PageDisposed);
        })
        .await;
}

#[tokio::test]
async fn nuke_checks_the_captured_owner_after_the_private_load_deferral() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = crate::accounts::tests::registry();
            let tape = Tape::default();
            tape.defer_positions
                .store(true, std::sync::atomic::Ordering::SeqCst);
            let a = delegated_account_with_algos(&registry, "A", "bybit", tape.clone(), true);
            let (out, mut a_sent, _) = Out::channel(256);
            let mut alice = Session::new(
                registry.clone(),
                Arc::new(Metrics::default()),
                Identity {
                    user: Some("A".into()),
                    chat_handle: None,
                    token: None,
                    resume_from: None,
                    resumable: false,
                    builder_fee_exempt: false,
                    blofin_broker_id: None,
                },
                out.clone(),
            );
            alice.order_frames_enabled = crate::order_contract::enabled();
            crate::accounts::tests::hold_live(&a, alice.socket, out.outbox());
            // Preserve this fixture's existing DELEGATED account admission.
            alice
                .join(
                    a.clone(),
                    out.with_instance_id(None),
                    envelope::AccountSigningMode::Delegated,
                    Preferences::default(),
                )
                .await;
            let capture = crate::state::log_capture::capture();
            action(&mut alice, json!({"kind":"nuke"}), 1, false).await;
            assert_eq!(
                action_frame(&mut a_sent, "order.actionAck").await["d"]["received"],
                true,
                "owner-fence control must first enter the admitted deferred nuke path"
            );
            tokio::time::timeout(Duration::from_secs(2), async {
                while tape.held_positions.lock().unwrap().is_empty() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert_eq!(
                a.handle.read(|store| store.loaded().positions).await,
                Some(false)
            );
            assert!(tape.writes.lock().unwrap().is_empty());
            // Keep A resident through another holder: the stale task could still
            // reach a live A engine after load, so registration retirement must fence it.
            let (kept_a, _kept_rx, _) = Out::channel(256);
            crate::accounts::tests::hold_live(&a, 9999, kept_a.outbox());
            alice.close();
            let b_tape = Tape::default();
            let b = delegated_account(&registry, "B", "bybit", b_tape.clone());
            let (mut bob, mut b_sent) = joined(registry.clone(), "B", b.clone()).await;
            tape.release_positions();
            tokio::time::timeout(Duration::from_secs(2), async {
                while a.handle.read(|store| store.loaded().positions).await != Some(true) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(
                tape.writes.lock().unwrap().is_empty(),
                "retired A nuke must not dispatch after its load wait"
            );
            action(&mut bob, json!({"kind":"cancelAll"}), 1, false).await;
            assert_eq!(
                action_frame(&mut b_sent, "order.actionOutcome").await["d"]["outcome"],
                "applied"
            );
            assert_eq!(*b_tape.writes.lock().unwrap(), vec!["cancel"]);
            let audits = actor_refusal_audits(capture.finish(), "nuke");
            assert_eq!(
                audits.len(),
                1,
                "retired nuke must journal before native handoff"
            );
            assert_eq!(audits[0]["reason_class"], "registration_retired");
            bob.close();
            registry.dispose(&a, Disposal::PageDisposed);
            registry.dispose(&b, Disposal::PageDisposed);
        })
        .await;
}

#[tokio::test]
async fn a_partial_native_nuke_is_unknown_after_its_cancel_leg_completed() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = crate::accounts::tests::registry();
            let tape = Tape {
                close_unknown: true,
                ..Default::default()
            };
            let account = delegated_account_with_algos(&registry, "A", "bybit", tape.clone(), true);
            let (mut session, mut sent) = joined(registry.clone(), "A", account.clone()).await;
            let capture = crate::state::log_capture::capture();
            action(&mut session, json!({"kind":"nuke"}), 1, false).await;
            let reply = action_frame(&mut sent, "order.actionOutcome").await;
            assert_eq!(reply["d"]["outcome"], "unknown");
            assert_eq!(reply["d"]["error"]["outcome"], "unknown");
            assert!(reply["d"]["result"].is_null());
            let writes = tape.writes.lock().unwrap().clone();
            assert!(writes.iter().any(|op| op == "cancel"));
            assert!(writes.iter().any(|op| op == "create"));
            assert!(
                actor_refusal_audits(capture.finish(), "nuke").is_empty(),
                "later-leg failure is not whole-action pre-dispatch"
            );
            session.close();
            registry.dispose(&account, Disposal::PageDisposed);
        })
        .await;
}

#[tokio::test]
async fn action_fix_nuke_owner_is_checked_between_native_legs() {
    tokio::task::LocalSet::new()
        .run_until(async {
            for retire in [false, true] {
                let registry = crate::accounts::tests::registry();
                let tape = Tape {
                    hold: true,
                    ..Default::default()
                };
                let a = delegated_account_with_algos(&registry, "A", "bybit", tape.clone(), true);
                let (alice, mut a_sent) = joined(registry.clone(), "A", a.clone()).await;
                let mut alice = Some(alice);
                let (keeper, _keeper_rx, _) = Out::channel(256);
                crate::accounts::tests::hold_live(&a, 9999, keeper.outbox());
                action(alice.as_mut().unwrap(), json!({"kind":"nuke"}), 1, false).await;
                action_frame(&mut a_sent, "order.actionAck").await;
                tokio::time::timeout(Duration::from_secs(3), async {
                    while tape.waiting.lock().unwrap().is_empty() {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("first native cancel reached controlled transport");
                assert_eq!(*tape.writes.lock().unwrap(), vec!["cancel"]);
                if retire {
                    alice.take().unwrap().close();
                }
                // A separate owner's real native action remains a working positive control.
                let b_tape = Tape::default();
                let b = delegated_account(&registry, "B", "bybit", b_tape.clone());
                let (mut bob, mut b_sent) = joined(registry.clone(), "B", b.clone()).await;
                action(&mut bob, json!({"kind":"cancelAll"}), 1, false).await;
                let b_out = action_frame(&mut b_sent, "order.actionOutcome").await;
                assert_eq!(b_out["d"]["outcome"], "applied");
                assert_eq!(*b_tape.writes.lock().unwrap(), vec!["cancel"]);
                tape.finish_unknown();
                let crossed = tokio::time::timeout(Duration::from_millis(750), async {
                    loop {
                        if tape.writes.lock().unwrap().iter().any(|op| op == "create") {
                            break;
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .is_ok();
                let writes = tape.writes.lock().unwrap().clone();
                bob.close();
                if let Some(alice) = alice.take() {
                    alice.close();
                }
                registry.dispose(&a, Disposal::PageDisposed);
                registry.dispose(&b, Disposal::PageDisposed);
                assert_eq!(
                    crossed, !retire,
                    "retire={retire}; native A writes={writes:?}"
                );
            }
        })
        .await;
}

#[tokio::test]
async fn action_fix_invalid_queue_cancel_does_not_invent_a_not_sent_proof() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = crate::accounts::tests::registry();
            let tape = Tape::default();
            let account = delegated_account(&registry, "A", "bybit", tape.clone());
            let (mut session, mut sent) = joined(registry.clone(), "A", account.clone()).await;
            let payload = json!({"kind":"cancel","order":{"id":"resting-order","symbol":"BTCUSDT"}});
            let id = action(&mut session, payload.clone(), 1, false).await;
            let applied = action_frame(&mut sent, "order.actionOutcome").await;
            assert_eq!(applied["d"]["outcome"], "applied");
            let fingerprint = crate::order_contract::action_fingerprint("synthetic-main", &id, &payload, 1).unwrap();
            let cancel = json!({"t":"order.actionCancelQueued","d":{"version":1,"accountName":"synthetic-main","intentId":id,"seq":1,"fingerprint":fingerprint}});
            session.handle(&cancel.to_string()).await.unwrap();
            let valid = action_frame(&mut sent, "order.actionOutcome").await;
            assert_eq!(valid["d"]["outcome"], "unknown");

            // Losing action admission after dispatch proves nothing about the
            // original action. A still-bound queue cancellation stays unknown.
            session.start_verification("synthetic-main".into(), std::future::pending());
            session.handle(&cancel.to_string()).await.unwrap();
            let pending = action_frame(&mut sent, "order.actionOutcome").await;
            assert_eq!(pending["d"]["outcome"], "unknown");
            for (field, value) in [
                ("version", json!(2)), ("fingerprint", json!("bad")),
                ("instanceId", json!("stale")), ("seq", json!(0)),
            ] {
                let mut invalid = cancel.clone();
                invalid["d"][field] = value;
                session.handle(&invalid.to_string()).await.unwrap();
                let frames: Vec<Value> = std::iter::from_fn(|| sent.try_recv().ok())
                    .map(|text| serde_json::from_str(&text).unwrap()).collect();
                assert!(frames.iter().any(|frame| frame["t"] == "msg" && frame["d"]["op"] == "error"), "{field}: {frames:?}");
                assert!(frames.iter().all(|frame| frame["t"] != "order.actionAck" && frame["t"] != "order.actionOutcome"), "no business receipt for invalid {field}: {frames:?}");
            }
            session.handle(&cancel.to_string()).await.unwrap();
            let after = action_frame(&mut sent, "order.actionOutcome").await;
            assert_eq!(after["d"]["outcome"], "unknown");
            assert_eq!(after["d"]["outcomeSeq"].as_u64(), pending["d"]["outcomeSeq"].as_u64().map(|seq| seq + 1));
            assert_eq!(*tape.writes.lock().unwrap(), vec!["cancel"]);
            session.close();
            registry.dispose(&account, Disposal::PageDisposed);
        })
        .await;
}

#[tokio::test]
async fn action_frames_use_the_captured_startup_runtime_gate() {
    const PROBE: &str = "TEALSTREET_TEST_ACTION_RUNTIME";
    if std::env::var(PROBE).is_err() {
        for value in ["0", "1"] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "session::delegated_writes_tests::action_frames::action_frames_use_the_captured_startup_runtime_gate", "--nocapture"])
                .env("TEALSTREET_DELEGATED_ORDER_FRAMES", value).env(PROBE, value).output().unwrap();
            assert!(
                output.status.success(),
                "startup {value}: {}",
                String::from_utf8_lossy(&output.stdout)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        }
        return;
    }
    let enabled = std::env::var(PROBE).as_deref() == Ok("1");
    tokio::task::LocalSet::new().run_until(async {
        for payload in [
            json!({"kind":"amend","order":{"id":"resting-order","symbol":"BTCUSDT"},"update":{"price":51000}}),
            json!({"kind":"cancel","order":{"id":"resting-order","symbol":"BTCUSDT"}}),
            json!({"kind":"cancelAll"}), json!({"kind":"nuke"}),
        ] {
            let registry = crate::accounts::tests::registry(); let tape = Tape::default();
            let account = delegated_account_with_algos(&registry, "A", "bybit", tape.clone(), true);
            let (mut session, mut sent) = joined_without_runtime_opt_in(registry.clone(), "A", account.clone()).await;
            assert_eq!(session.order_frames_enabled, enabled);
            let caps = crate::http::capabilities_json();
            assert_eq!(caps["transports"]["accountWorkerWebSocket"]["delegatedOrderActionsV1"], enabled);
            action(&mut session, payload, 1, false).await;
            let ack = action_frame(&mut sent, "order.actionAck").await;
            assert_eq!(ack["d"]["received"], enabled);
            let result = action_frame(&mut sent, "order.actionOutcome").await;
            assert_eq!(result["d"]["outcome"], if enabled {"applied"} else {"refused"});
            if !enabled { assert_eq!(result["d"]["error"]["outcome"], "notSent"); assert!(tape.writes.lock().unwrap().is_empty()); }
            assert_eq!(session.order_frames_enabled, enabled);
            session.close(); registry.dispose(&account, Disposal::PageDisposed);
        }
    }).await;
}

// R1 exercises actual Out::send stamping, including router-only cancellation
// and a pre-dispatch refusal, rather than only the unregistered fixture shapes.
#[tokio::test]
async fn action_fix_registered_replies_carry_the_captured_binding() {
    tokio::task::LocalSet::new().run_until(async {
        for payload in [
            json!({"kind":"amend","order":{"id":"resting-order","symbol":"BTCUSDT"},"update":{"price":51000}}),
            json!({"kind":"cancel","order":{"id":"resting-order","symbol":"BTCUSDT"}}),
            json!({"kind":"cancelAll"}), json!({"kind":"nuke"}),
        ] {
            let registry = crate::accounts::tests::registry();
            let tape = Tape::default();
            let account = delegated_account_with_algos(&registry,"A","bybit",tape.clone(),true);
            let (mut session,mut sent) = joined(registry.clone(),"A",account.clone()).await;
            let bound = session.account_out("synthetic-main").with_instance_id(Some("reg-A"));
            // Preserve this fixture's existing DELEGATED account admission.
            session.join(account.clone(),bound, envelope::AccountSigningMode::Delegated, Preferences::default()).await;
            let id = action_key();
            let fp = crate::order_contract::action_fingerprint("synthetic-main",&id,&payload,1).unwrap();
            session.handle(&json!({"t":"order.action","d":{"version":1,"accountName":"synthetic-main","instanceId":"reg-A","intentId":id,"seq":1,"ageMs":0,"fingerprint":fp,"action":payload}}).to_string()).await.unwrap();
            let ack = action_frame(&mut sent,"order.actionAck").await;
            let outcome = action_frame(&mut sent,"order.actionOutcome").await;
            assert_eq!(ack["d"]["received"],true);
            assert_eq!(outcome["d"]["outcome"],"applied");
            let mut cancel = json!({"version":1,"accountName":"synthetic-main","instanceId":"reg-A","intentId":id,"seq":1,"fingerprint":fp});
            session.handle(&json!({"t":"order.actionCancelQueued","d":cancel}).to_string()).await.unwrap();
            let canceled = action_frame(&mut sent,"order.actionOutcome").await;
            assert_eq!(canceled["d"]["outcome"],"unknown");
            cancel["ageMs"] = json!(0); cancel["action"] = payload; cancel["version"] = json!(2);
            session.handle(&json!({"t":"order.action","d":cancel}).to_string()).await.unwrap();
            let refused_ack = action_frame(&mut sent,"order.actionAck").await;
            let refused = action_frame(&mut sent,"order.actionOutcome").await;
            assert_eq!(refused_ack["d"]["received"],false);
            assert_eq!(refused["d"]["outcome"],"refused");
            session.close(); registry.dispose(&account,Disposal::PageDisposed);
            for reply in [ack,outcome,canceled,refused_ack,refused] {
                assert_eq!(reply["d"]["instanceId"],"reg-A","{reply}");
            }
        }
    }).await;
}

// Independent UUID-wall and forwarded-monotonic age controls. Both requests
// are admitted while valid; private startup consumes their remaining budget.
#[tokio::test]
async fn action_fix_deferred_nuke_expires_without_any_physical_write() {
    tokio::task::LocalSet::new().run_until(async {
        let mut observed = Vec::new();
        for clock in ["uuid","age","fresh"] {
            let registry = crate::accounts::tests::registry(); let tape = Tape::default();
            tape.defer_positions.store(true,std::sync::atomic::Ordering::SeqCst);
            let account = delegated_account_with_algos(&registry,"A","bybit",tape.clone(),true);
            let (out,mut sent,_) = Out::channel(256);
            let mut session = Session::new(registry.clone(),Arc::new(Metrics::default()),Identity {
                user:Some("A".into()),chat_handle:None,token:None,resume_from:None,resumable:false,builder_fee_exempt:false,blofin_broker_id:None,
            },out.clone());
            session.order_frames_enabled = crate::order_contract::enabled();
            crate::accounts::tests::hold_live(&account,session.socket,out.outbox());
            // Preserve this fixture's existing DELEGATED account admission.
            session.join(account.clone(),out.with_instance_id(None), envelope::AccountSigningMode::Delegated, Preferences::default()).await;
            tokio::time::timeout(Duration::from_secs(3),async {
                while tape.held_positions.lock().unwrap().is_empty() { tokio::task::yield_now().await; }
            }).await.unwrap();
            let hex = format!("{:012x}",crate::accounts::now_ms()-if clock=="uuid" {9500}else{0});
            let id = format!("{}-{}-7101-8101-010101010101",&hex[..8],&hex[8..]);
            let payload = json!({"kind":"nuke"});
            let fp = crate::order_contract::action_fingerprint("synthetic-main",&id,&payload,1).unwrap();
            let capture = crate::state::log_capture::capture();
            session.handle(&json!({"t":"order.action","d":{"version":1,"accountName":"synthetic-main","intentId":id,"seq":1,"ageMs":if clock=="age" {9500}else{0},"fingerprint":fp,"action":payload}}).to_string()).await.unwrap();
            assert_eq!(action_frame(&mut sent,"order.actionAck").await["d"]["received"],true);
            assert!(tape.writes.lock().unwrap().is_empty());
            tokio::time::sleep(Duration::from_millis(650)).await;
            tape.release_positions();
            let result = action_frame(&mut sent,"order.actionOutcome").await;
            let writes = tape.writes.lock().unwrap().clone();
            let audits = actor_refusal_audits(capture.finish(), "nuke");
            assert_eq!(audits.len(), usize::from(clock != "fresh"), "{clock}: actor refusal audit missing");
            if clock != "fresh" { assert_eq!(audits[0]["reason_class"], "action_expired"); }
            observed.push((clock,result,writes));
            session.close(); registry.dispose(&account,Disposal::PageDisposed);
        }
        for (clock,result,writes) in observed {
            if clock=="fresh" {
                assert_eq!(result["d"]["outcome"],"applied","{result}");
                // After the close: the coin's cancel, then what the account's list still shows.
                assert_eq!(writes,vec!["cancel","create","cancel","cancel"]);
            } else {
                assert!(writes.is_empty(),"{clock}: expired deferred nuke dispatched {writes:?}; {result}");
                assert_eq!(result["d"]["outcome"],"unknown","{result}");
                assert_eq!(result["d"]["error"]["outcome"],"unknown");
                assert!(result["d"]["error"]["message"].as_str().unwrap().contains("expired"));
                assert!(result["d"]["result"].is_null());
            }
        }
    }).await;
}

#[tokio::test]
async fn action_fix_nuke_expiry_is_checked_between_each_native_leg() {
    tokio::task::LocalSet::new().run_until(async {
        let mut observed = Vec::new();
        for clock in ["uuid","age","fresh"] {
            let registry = crate::accounts::tests::registry();
            let tape = Tape { hold:true,..Default::default() };
            let account = delegated_account_with_algos(&registry,"A","bybit",tape.clone(),true);
            let (mut session,mut sent) = joined(registry.clone(),"A",account.clone()).await;
            let hex = format!("{:012x}",crate::accounts::now_ms()-if clock=="uuid" {9500}else{0});
            let id = format!("{}-{}-7101-8101-010101010101",&hex[..8],&hex[8..]);
            let payload = json!({"kind":"nuke"});
            let fp = crate::order_contract::action_fingerprint("synthetic-main",&id,&payload,1).unwrap();
            let capture = crate::state::log_capture::capture();
            session.handle(&json!({"t":"order.action","d":{"version":1,"accountName":"synthetic-main","intentId":id,"seq":1,"ageMs":if clock=="age" {9500}else{0},"fingerprint":fp,"action":payload}}).to_string()).await.unwrap();
            assert_eq!(action_frame(&mut sent,"order.actionAck").await["d"]["received"],true);
            tokio::time::timeout(Duration::from_secs(3),async {
                while tape.waiting.lock().unwrap().is_empty() { tokio::task::yield_now().await; }
            }).await.expect("first cancel before expiry");
            assert_eq!(*tape.writes.lock().unwrap(),vec!["cancel"]);
            tokio::time::sleep(Duration::from_millis(650)).await;
            tape.finish_unknown();
            // A broken implementation emits another physical command here.
            // Only the fresh control is allowed to reach the held close.
            let close = tokio::time::timeout(Duration::from_millis(500),async {
                while tape.waiting.lock().unwrap().is_empty() { tokio::task::yield_now().await; }
            }).await.is_ok();
            let writes = tape.writes.lock().unwrap().clone();
            if !close && clock != "fresh" {
                let result = action_frame(&mut sent,"order.actionOutcome").await;
                assert_eq!(result["d"]["outcome"],"unknown","{result}");
                assert_eq!(result["d"]["error"]["outcome"],"unknown");
                assert!(result["d"]["error"]["message"].as_str().unwrap().contains("expired"));
                assert!(result["d"]["result"].is_null());
            }
            assert!(actor_refusal_audits(capture.finish(), "nuke").is_empty(), "{clock}: a prior native leg already ran");
            observed.push((clock,close,writes));
            session.close(); registry.dispose(&account,Disposal::PageDisposed);
        }
        for (clock,close,writes) in observed {
            assert_eq!(close,clock=="fresh","{clock}: {writes:?}");
            assert_eq!(writes,if clock=="fresh" {vec!["cancel","create"]}else{vec!["cancel"]});
        }
    }).await;
}

/// Answers every held write as the venue accepting it; returns the held writes' paths and
/// bodies. Held writes are the newest mutation rows, in order, because each one is held.
fn answer_held(tape: &Tape, next_order: &mut usize) -> Vec<Value> {
    let held: Vec<_> = tape.waiting.lock().unwrap().drain(..).collect();
    let rows = tape.requests.lock().unwrap().clone();
    let rows = rows[rows.len() - held.len()..].to_vec();
    for ((id, events), row) in held.into_iter().zip(&rows) {
        let mut accept = |body: &Value| {
            let order_id = match body["orderId"].as_str() {
                Some(cancelled) => cancelled.to_owned(),
                None => {
                    *next_order += 1;
                    format!("held-order-{next_order}")
                }
            };
            json!({"orderId":order_id,"orderLinkId":body["orderLinkId"],"symbol":body["symbol"]})
        };
        let result = match row["body"]["request"].as_array() {
            Some(batch) => {
                let list: Vec<Value> = batch.iter().map(&mut accept).collect();
                let codes: Vec<Value> = list.iter().map(|_| json!({"code":0,"msg":"OK"})).collect();
                json!({"retCode":0,"retMsg":"OK","result":{"list":list},"retExtInfo":{"list":codes}})
            }
            None => json!({"retCode":0,"retMsg":"OK","result":accept(&row["body"])}),
        };
        answer(&events, id, result.to_string());
    }
    rows
}

/// The order ids every native cancel so far named, single or batched.
fn cancelled_order_ids(tape: &Tape) -> Vec<String> {
    native_request_rows(tape, "cancel")
        .iter()
        .filter_map(|row| row["orderId"].as_str().map(str::to_owned))
        .collect()
}

// TEAL-1034: a nuke stops its chasers and TWAPs first, and on a slow venue their cleanup cancels
// can only go out once their own placements land, after the nuke's ten seconds. Those cancels only
// remove risk, so they still go out; the nuke's own new writes (its close) still do not.
#[tokio::test]
async fn a_nuke_past_its_limit_still_cancels_its_chaser_and_twap_orders() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = crate::accounts::tests::registry();
            let tape = Tape {
                hold: true,
                ..Default::default()
            };
            let account = delegated_account_with_algos(&registry, "A", "bybit", tape.clone(), true);
            let (mut session, mut sent) = joined(registry.clone(), "A", account.clone()).await;
            let mut twap = j6b_options("twap");
            twap["useLimitOrders"] = true.into();
            for payload in [
                json!({"kind":"algo","op":"chaser:start","data":j6b_options("chaser")}),
                json!({"kind":"algo","op":"twap:start","data":twap}),
            ] {
                action(&mut session, payload, 1, false).await;
                action_frame(&mut sent, "order.actionOutcome").await;
            }
            // The slow venue: both placements are on the wire, unanswered.
            j6b_wait_writes(&tape, 2).await;
            assert_eq!(account.running.counts(), (1, 1));
            // 600 ms of the nuke's ten seconds are left when it arrives.
            j6b_raw_action(&mut session, json!({"kind":"nuke"}), 9_400).await;
            assert_eq!(
                action_frame(&mut sent, "order.actionAck").await["d"]["received"],
                true
            );
            tokio::time::sleep(Duration::from_millis(800)).await;
            // Both placements land after the limit; each algo's cleanup cancels what landed.
            let mut next_order = 0;
            let landed = answer_held(&tape, &mut next_order);
            assert_eq!(landed.len(), 2, "{landed:?}");
            // The venue answers each cancel as it comes: one account's writes go out one at a time.
            let cancelled = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    // A chase's racing supervisor may cancel its order a second time.
                    let cancelled: std::collections::BTreeSet<_> =
                        cancelled_order_ids(&tape).into_iter().collect();
                    if cancelled.len() >= 2 {
                        return cancelled;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    answer_held(&tape, &mut next_order);
                }
            })
            .await;
            let cancels = native_request_rows(&tape, "cancel");
            let cancelled = cancelled.unwrap_or_else(|_| {
                panic!("cleanup cancels were not sent after the limit: {cancels:?}")
            });
            assert_eq!(
                cancelled.iter().map(String::as_str).collect::<Vec<_>>(),
                ["held-order-1", "held-order-2"],
                "{cancels:?}"
            );
            // The venue answers every cancel, including a supervisor's repeat, until the nuke settles.
            let result = tokio::time::timeout(Duration::from_secs(15), async {
                loop {
                    answer_held(&tape, &mut next_order);
                    let outcome = action_frame(&mut sent, "order.actionOutcome");
                    if let Ok(frame) =
                        tokio::time::timeout(Duration::from_millis(100), outcome).await
                    {
                        return frame;
                    }
                }
            })
            .await
            .expect("the nuke settles");
            assert!(
                result["d"]["error"]["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("expired")),
                "{result}"
            );
            tokio::task::yield_now().await;
            // Nothing new after the limit: only the two algo placements were ever created.
            assert_eq!(
                native_request_rows(&tape, "create").len(),
                2,
                "{:?}",
                tape.writes.lock().unwrap()
            );
            // Only the cleanup cancels: the nuke's own account-wide cancel takes stops too, so it
            // stays fenced at the limit.
            assert!(
                cancelled_order_ids(&tape)
                    .iter()
                    .all(|id| cancelled.contains(id)),
                "{:?}",
                native_request_rows(&tape, "cancel")
            );
            assert!(
                native_request_rows(&tape, "cancel-all").is_empty(),
                "{:?}",
                tape.writes.lock().unwrap()
            );
            session.close();
            registry.dispose(&account, Disposal::PageDisposed);
        })
        .await;
}

#[tokio::test]
async fn action_fix_cancel_all_expires_during_its_symbol_store_read() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let mut observed = Vec::new();
            for clock in ["fresh", "uuid", "age"] {
                let registry = crate::accounts::tests::registry();
                let tape = Tape::default();
                let account = delegated_account(&registry, "A", "bybit", tape.clone());
                let (mut session, mut sent) = joined(registry.clone(), "A", account.clone()).await;
                let hex = format!(
                    "{:012x}",
                    crate::accounts::now_ms() - if clock == "uuid" { 9500 } else { 0 }
                );
                let id = format!("{}-{}-7101-8101-010101010101", &hex[..8], &hex[8..]);
                let payload = json!({"kind":"cancelAll"});
                let fp = crate::order_contract::action_fingerprint("synthetic-main", &id, &payload, 1).unwrap();
                let wire = json!({"t":"order.action","d":{"version":1,"accountName":"synthetic-main",
                    "intentId":id,"seq":1,"ageMs":if clock=="age" {9500}else{0},"fingerprint":fp,"action":payload}}).to_string();
                let handle = account.handle.clone();
                // Poll both operations before yielding to the engine. The first
                // actor read defers cancelAll's symbol read after admission.
                let (delay_done, handled) = tokio::join!(biased;
                    handle.read(|_| { std::thread::sleep(Duration::from_millis(650)); true }),
                    session.handle(&wire)
                );
                assert_eq!(delay_done, Some(true));
                handled.unwrap();
                let ack = action_frame(&mut sent, "order.actionAck").await;
                assert_eq!(ack["d"]["received"], true, "{clock}: {ack}");
                let result = action_frame(&mut sent, "order.actionOutcome").await;
                let writes = tape.writes.lock().unwrap().clone();
                observed.push((clock, result, writes));
                session.close();
                registry.dispose(&account, Disposal::PageDisposed);
            }
            for (clock, result, writes) in &observed {
                if *clock == "fresh" {
                    assert_eq!(result["d"]["outcome"], "applied", "{result}");
                    assert_eq!(writes, &vec!["cancel"]);
                } else {
                    assert!(writes.is_empty(), "expired {clock} cancelAll wrote: {observed:?}");
                    // 116aeae12: symbol discovery dispatches no mutation. This
                    // whole-action expiry proves notSent; later-leg guards stay unknown.
                    assert_eq!(result["d"]["outcome"], "refused", "{result}");
                    assert_eq!(result["d"]["error"]["outcome"], "notSent");
                    assert!(result["d"]["error"]["message"].as_str().unwrap().contains("expired"));
                    assert!(result["d"]["result"].is_null());
                }
            }
        })
        .await;
}

#[tokio::test]
async fn action_fix_each_deferred_cancel_leg_keeps_deadline_and_owner() {
    tokio::task::LocalSet::new()
        .run_until(async {
            for mode in ["fresh", "uuid", "age", "retired", "token"] {
                let registry = crate::accounts::tests::registry();
                let tape = Tape::default();
                tape.defer_positions
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                let account = delegated_account(&registry, "A", "bybit", tape.clone());
                let (out, mut sent, _) = Out::channel(256);
                let mut session = Session::new(
                    registry.clone(),
                    Arc::new(Metrics::default()),
                    Identity {
                        user: Some("A".into()),
                        chat_handle: None,
                        token: None,
                        resume_from: None,
                        resumable: false,
                        builder_fee_exempt: false,
                        blofin_broker_id: None,
                    },
                    out.clone(),
                );
                session.order_frames_enabled = crate::order_contract::enabled();
                crate::accounts::tests::hold_live(&account, session.socket, out.outbox());
                // Preserve this fixture's existing DELEGATED account admission.
                session
                    .join(
                        account.clone(),
                        out.with_instance_id(None),
                        envelope::AccountSigningMode::Delegated,
                        Preferences::default(),
                    )
                    .await;
                tokio::time::timeout(Duration::from_secs(3), async {
                    while tape.held_positions.lock().unwrap().is_empty() {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
                let hex = format!(
                    "{:012x}",
                    crate::accounts::now_ms() - if mode == "uuid" { 9500 } else { 0 }
                );
                let id = json!(format!(
                    "{}-{}-7101-8101-010101010101",
                    &hex[..8],
                    &hex[8..]
                ));
                let deadline = crate::order_actions::ActionDeadline::new(
                    id.as_str().unwrap(),
                    if mode == "age" { 9500.0 } else { 0.0 },
                    std::time::Instant::now(),
                )
                .unwrap();
                let receipt = Some(OrderReceipt::Action {
                    seq: 1,
                    kind: "cancelAll",
                    deadline,
                });
                if mode == "token" {
                    session.identity.token =
                        Some(("synthetic-expiring".into(), crate::accounts::now_ms() + 500));
                }
                let capture = crate::state::log_capture::capture();
                let group = Some(Arc::new(Mutex::new(Group::new(2))));
                // Exercise the actual per-command startup continuation with two
                // legs from one original receipt, not just call_inner's read fence.
                for symbol in ["BTCUSDT", "ETHUSDT"] {
                    session.send_command(
                        "synthetic-main",
                        &id,
                        "cancelAllOrders",
                        &group,
                        json!({"op":"cancelSymbolOrders","symbol":symbol}),
                        methods::Reply::Action {
                            seq: 1,
                            kind: "cancelAll",
                            unit: true,
                            idless_protection: false,
                        },
                        true,
                        receipt,
                    );
                }
                let pending = session.joined["synthetic-main"].client.pending.clone();
                assert_eq!(pending.lock().unwrap().len(), 2);
                assert!(tape.writes.lock().unwrap().is_empty());
                tokio::time::sleep(Duration::from_millis(650)).await;
                let mut session = Some(session);
                let (keeper, _keeper_rx, _) = Out::channel(256);
                if mode == "retired" {
                    // A remains a live native account after its originating
                    // registration retires; B completes a real action meanwhile.
                    crate::accounts::tests::hold_live(&account, 9999, keeper.outbox());
                    session.take().unwrap().close();
                    let b_tape = Tape::default();
                    let b = delegated_account(&registry, "B", "bybit", b_tape.clone());
                    let (mut bob, mut b_sent) = joined(registry.clone(), "B", b.clone()).await;
                    action(&mut bob, json!({"kind":"cancelAll"}), 1, false).await;
                    assert_eq!(
                        action_frame(&mut b_sent, "order.actionOutcome").await["d"]["outcome"],
                        "applied"
                    );
                    assert_eq!(*b_tape.writes.lock().unwrap(), vec!["cancel"]);
                    bob.close();
                    registry.dispose(&b, Disposal::PageDisposed);
                    assert!(
                        !deadline.expired(),
                        "retirement must be tested independently of expiry"
                    );
                }
                tape.release_positions();
                tokio::time::timeout(Duration::from_secs(3), async {
                    while !pending.lock().unwrap().is_empty() {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("both captured command continuations settle");
                if mode == "retired" {
                    assert!(tape.writes.lock().unwrap().is_empty());
                    while let Ok(text) = sent.try_recv() {
                        let frame: Value = serde_json::from_str(&text).unwrap();
                        assert_ne!(
                            frame["t"], "order.actionOutcome",
                            "stale A outcome: {frame}"
                        );
                    }
                } else {
                    let result = action_frame(&mut sent, "order.actionOutcome").await;
                    if mode == "fresh" {
                        assert_eq!(result["d"]["outcome"], "applied", "{result}");
                        assert_eq!(*tape.writes.lock().unwrap(), vec!["cancel", "cancel"]);
                    } else {
                        assert!(tape.writes.lock().unwrap().is_empty(), "{mode}: {result}");
                        assert_eq!(result["d"]["outcome"], "unknown", "{result}");
                        assert_eq!(result["d"]["error"]["outcome"], "unknown");
                        assert!(
                            result["d"]["error"]["message"]
                                .as_str()
                                .unwrap()
                                .contains("expired")
                        );
                        assert!(result["d"]["result"].is_null());
                    }
                }
                let audits = grouped_refusal_audits(capture.finish(), "cancelAllOrders");
                assert_eq!(
                    audits.len(),
                    if mode == "fresh" { 0 } else { 2 },
                    "{mode}: per-leg refusal coverage"
                );
                let expected = match mode {
                    "token" => "auth_expired",
                    "retired" => "registration_retired",
                    _ => "action_expired",
                };
                assert!(
                    audits.iter().all(|row| row["reason_class"] == expected),
                    "{mode}: {audits:?}"
                );
                if let Some(session) = session {
                    session.close();
                }
                registry.dispose(&account, Disposal::PageDisposed);
            }
        })
        .await;
}

#[tokio::test]
async fn action_fix_cancel_all_partial_handoff_settles_failed_legs_without_refusal() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = Arc::new(
                Registry::new(
                    crate::threads::EngineThreads::start(1).unwrap(),
                    Duration::from_millis(1),
                    Duration::from_secs(60),
                )
                .with_router_lease(crate::router_lease::Config {
                    enforce: true,
                    box_id: Some("test-box".into()),
                    ..Default::default()
                }),
            );
            let grant = |sequence, ttl| {
                let now = crate::accounts::now_ms();
                registry
                    .router_leases
                    .accept(&crate::router_lease::Heartbeat {
                        r#box: "test-box".into(),
                        issued_at: now,
                        users: vec![crate::router_lease::Assertion {
                            user_id: "A".into(),
                            owner_epoch: 1,
                            sequence,
                            not_after: now + ttl,
                        }],
                    })
                    .unwrap();
            };
            grant(1, 45_000);
            let tape = Tape {
                hold: true,
                ..Default::default()
            };
            let account = delegated_account(&registry, "A", "bybit", tape.clone());
            let (mut session, mut sent) = joined(registry.clone(), "A", account.clone()).await;
            let id = json!(action_key());
            let deadline = crate::order_actions::ActionDeadline::new(
                id.as_str().unwrap(),
                0.0,
                std::time::Instant::now(),
            )
            .unwrap();
            let receipt = Some(OrderReceipt::Action {
                seq: 1,
                kind: "cancelAll",
                deadline,
            });
            let group = Some(Arc::new(Mutex::new(Group::new(2))));
            session.send_command(
                "synthetic-main",
                &id,
                "cancelAllOrders",
                &group,
                json!({"op":"cancelSymbolOrders","symbol":"BTCUSDT"}),
                methods::Reply::Action {
                    seq: 1,
                    kind: "cancelAll",
                    unit: true,
                    idless_protection: false,
                },
                false,
                receipt,
            );
            tokio::time::timeout(Duration::from_secs(3), async {
                while tape.waiting.lock().unwrap().is_empty() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert_eq!(*tape.writes.lock().unwrap(), vec!["cancel"]);
            // The first leg has crossed physical IO. Fence the account before the
            // second leg: its definite local failure proves nothing about the first.
            let capture = crate::state::log_capture::capture();
            grant(2, 50);
            tokio::time::sleep(Duration::from_millis(60)).await;
            assert!(!account.running.io_allowed());
            session.send_command(
                "synthetic-main",
                &id,
                "cancelAllOrders",
                &group,
                json!({"op":"cancelSymbolOrders","symbol":"ETHUSDT"}),
                methods::Reply::Action {
                    seq: 1,
                    kind: "cancelAll",
                    unit: true,
                    idless_protection: false,
                },
                false,
                receipt,
            );
            assert_eq!(
                group.as_ref().unwrap().lock().unwrap().remaining,
                1,
                "the unsent leg must settle through the group, awaiting the first leg"
            );
            while let Ok(text) = sent.try_recv() {
                let frame: Value = serde_json::from_str(&text).unwrap();
                assert!(
                    !matches!(
                        frame["t"].as_str(),
                        Some("order.actionAck" | "order.actionOutcome")
                    ),
                    "one unsent leg cannot refuse the whole in-flight action: {frame}"
                );
            }
            tape.finish_unknown();
            let outcome = action_frame(&mut sent, "order.actionOutcome").await;
            assert_eq!(outcome["d"]["outcome"], "unknown", "{outcome}");
            assert_eq!(outcome["d"]["error"]["outcome"], "unknown");
            assert_eq!(group.as_ref().unwrap().lock().unwrap().remaining, 0);
            assert_eq!(*tape.writes.lock().unwrap(), vec!["cancel"]);
            let audits = grouped_refusal_audits(capture.finish(), "cancelAllOrders");
            assert_eq!(
                audits.len(),
                1,
                "the local second-leg refusal remains observable"
            );
            assert_eq!(audits[0]["reason_class"], "lease_fenced");
            session.close();
            registry.dispose(&account, Disposal::PageDisposed);
        })
        .await;
}

#[tokio::test]
async fn full_writes_sign_and_send_each_supported_operation_without_browser_signing() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let cases: Vec<Value> =
                serde_json::from_str(include_str!("../tests/data/delegated-full-writes-v1.json"))
                    .unwrap();
            let mut failures = Vec::new();
            for case in cases {
                let kind = case["action"]["kind"].as_str().unwrap();
                let registry = crate::accounts::tests::registry();
                // Bybit's LOCAL-compatible cancellation uses store identities.
                // Publish both orders before asserting that the batch signs/sends.
                let tape = Tape {
                    two_orders: kind == "cancelOrders",
                    ..Default::default()
                };
                let account =
                    delegated_account_with_algos(&registry, "A", "bybit", tape.clone(), true);
                assert!(
                    account.link.is_none(),
                    "DELEGATED must never ask a browser to sign"
                );
                let (mut session, mut sent) = joined(registry.clone(), "A", account.clone()).await;
                let mut payload = case["action"].clone();
                if payload["op"] == "twap:state" {
                    for row in payload["data"].as_array_mut().unwrap() {
                        row["ownerId"] = account.registry_name().into();
                        row["ownerGeneration"] = account.twap_owner.snapshot().generation.into();
                    }
                }
                action(&mut session, payload, 1, false).await;
                let result = action_frame(&mut sent, "order.actionOutcome").await;
                let unsupported =
                    matches!(kind, "scheduleCancel" | "setStpMode" | "setAccountTier")
                        || case["refused"] == true;
                let expected = if unsupported {
                    "refused"
                } else if kind == "algo" {
                    "unknown"
                } else {
                    "applied"
                };
                if result["d"]["outcome"] != expected {
                    failures.push(format!(
                        "{kind} {}: expected {expected}, got {result}",
                        case["action"]["op"]
                    ));
                    session.close();
                    registry.dispose(&account, Disposal::PageDisposed);
                    continue;
                }
                if unsupported {
                    assert_eq!(result["d"]["error"]["outcome"], "notSent");
                    assert!(tape.writes.lock().unwrap().is_empty(), "{kind}");
                } else if kind == "algo" {
                    assert!(result["d"]["result"].is_null());
                    if case["action"]["op"] == "twap:state"
                        && !account
                            .running
                            .jobs()
                            .0
                            .iter()
                            .any(|job| job.id == "restored-typed-job" && job.parked)
                    {
                        failures.push("twap:state did not restore the paused job".into());
                    }
                    if matches!(
                        case["action"]["op"].as_str(),
                        Some("exec" | "chaser:start" | "twap:start")
                    ) && tokio::time::timeout(Duration::from_secs(2), async {
                        while tape.writes.lock().unwrap().is_empty() {
                            tokio::task::yield_now().await;
                        }
                    })
                    .await
                    .is_err()
                    {
                        failures.push(format!(
                            "{} did not reach a real signed native write",
                            case["action"]["op"]
                        ));
                    }
                } else {
                    assert_eq!(result["d"]["result"]["kind"], kind);
                    if matches!(kind, "place" | "cancelOrders") {
                        let suffix = if kind == "place" { "create" } else { "cancel" };
                        let rows = native_request_rows(&tape, suffix);
                        assert_eq!(
                            rows.len(),
                            2,
                            "both {kind} legs must reach the signed transport"
                        );
                        if kind == "cancelOrders" {
                            let ids: std::collections::BTreeSet<_> = rows
                                .iter()
                                .map(|r| r["orderId"].as_str().unwrap())
                                .collect();
                            assert_eq!(
                                ids,
                                std::collections::BTreeSet::from([
                                    "resting-order",
                                    "second-resting-order"
                                ])
                            );
                        } else {
                            let prices: Vec<_> = rows
                                .iter()
                                .map(|r| r["price"].as_str().unwrap().parse::<f64>().unwrap())
                                .collect();
                            assert_eq!(prices, vec![50000.0, 50001.0]);
                        }
                    }
                    let writes = tape.writes.lock().unwrap();
                    if kind != "stopAlgos" {
                        assert!(!writes.is_empty(), "{kind}");
                    }
                    if kind == "closeAll" {
                        assert!(!writes.iter().any(|op| op == "cancel"));
                    }
                    if matches!(kind, "cancelOrders" | "cancelSymbol" | "nukeOrders") {
                        assert!(!writes.iter().any(|op| op == "create"));
                    }
                    if kind == "close" {
                        let rows = native_request_rows(&tape, "create");
                        assert_eq!(rows.len(), 1);
                        assert_eq!(rows[0]["reduceOnly"], true);
                        assert_eq!(rows[0]["symbol"], "BTCUSDT");
                        assert_eq!(rows[0]["side"], "Sell");
                        assert_eq!(
                            rows[0]["qty"].as_str().unwrap().parse::<f64>().unwrap(),
                            0.001
                        );
                    }
                }
                session.close();
                registry.dispose(&account, Disposal::PageDisposed);
            }
            assert!(
                failures.is_empty(),
                "native full-write failures:\n{}",
                failures.join("\n")
            );
        })
        .await;
}

#[tokio::test]
async fn full_write_ambiguous_setting_or_batch_is_never_assumed_applied() {
    tokio::task::LocalSet::new().run_until(async {
        for payload in [
            json!({"kind":"setLeverage","symbol":"BTCUSDT","leverage":5}),
            json!({"kind":"place","orders":[{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":0.001,"price":50000}]}),
        ] {
            let registry = crate::accounts::tests::registry();
            let tape = Tape { hold: true, ..Default::default() };
            let account = delegated_account(&registry, "A", "bybit", tape.clone());
            let (mut session, mut sent) = joined(registry.clone(), "A", account.clone()).await;
            action(&mut session, payload, 1, false).await;
            action_frame(&mut sent, "order.actionAck").await;
            tokio::time::timeout(Duration::from_secs(2), async {
                while tape.waiting.lock().unwrap().is_empty() { tokio::task::yield_now().await; }
            }).await.unwrap();
            // Definitively discard the response after physical handoff. No retry.
            for (id, events) in tape.waiting.lock().unwrap().drain(..) {
                events.send(HostEvent::HttpFailed(id, "synthetic disconnected after handoff".into())).unwrap();
            }
            let result = action_frame(&mut sent, "order.actionOutcome").await;
            assert_eq!(result["d"]["outcome"], "unknown", "{result}");
            assert!(result["d"]["result"].is_null());
            assert_eq!(tape.writes.lock().unwrap().len(), 1);
            session.close(); registry.dispose(&account, Disposal::PageDisposed);
        }
    }).await;
}

#[tokio::test]
async fn full_write_protection_shapes_reach_native_signing_without_a_forced_caller_id() {
    tokio::task::LocalSet::new().run_until(async {
        for order in [
            json!({"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":0.001,"price":49000,"reduceOnly":true}),
            json!({"symbol":"BTCUSDT","type":"take_profit_market","side":"sell","amount":0.001,"price":51000,"reduceOnly":true}),
            json!({"symbol":"BTCUSDT","type":"conditional","side":"buy","amount":0.001,"triggerPrice":51000}),
            json!({"symbol":"BTCUSDT","type":"limit","side":"buy","amount":0.001,"price":50000,"stopLoss":49000,"takeProfit":51000}),
        ] {
            let registry = crate::accounts::tests::registry(); let tape = Tape::default();
            let account = delegated_account(&registry, "A", "bybit", tape.clone());
            let (mut session, mut sent) = joined(registry.clone(), "A", account.clone()).await;
            action(&mut session, json!({"kind":"place","orders":[order.clone()]}), 1, false).await;
            let result = action_frame(&mut sent, "order.actionOutcome").await;
            assert_eq!(result["d"]["outcome"], "applied", "{order}: {result}");
            assert!(!tape.writes.lock().unwrap().is_empty(), "{order}");
            if matches!(order["type"].as_str(), Some("stop_market" | "take_profit_market" | "trailing_stop_market")) {
                assert_eq!(result["d"]["result"]["protectionApplied"], true);
                assert_eq!(result["d"]["result"]["orderIds"], json!([]));
                assert!(tape.requests.lock().unwrap().iter().any(|r| r["path"].as_str().is_some_and(|p| p.ends_with("/position/trading-stop"))));
            }
            assert!(account.link.is_none());
            session.close(); registry.dispose(&account, Disposal::PageDisposed);
        }
    }).await;
}

/// Live AGT-40: a Full position stop edit goes to `/v5/position/trading-stop`,
/// which names no order. The native completion is authoritative, so it is applied.
#[tokio::test]
async fn full_position_stop_amend_settles_applied_without_an_order_id() {
    tokio::task::LocalSet::new().run_until(async {
        let registry = crate::accounts::tests::registry();
        let tape = Tape { full_stop: true, ..Default::default() };
        let account = delegated_account(&registry, "A", "bybit", tape.clone());
        let (mut session, mut sent) = joined(registry.clone(), "A", account.clone()).await;
        action(&mut session, json!({"kind":"amend","order":{"id":"full-stop","symbol":"BTCUSDT"},"update":{"price":48000}}), 1, false).await;
        let result = action_frame(&mut sent, "order.actionOutcome").await;
        assert_eq!(result["d"]["outcome"], "applied", "{result}");
        assert_eq!(result["d"]["error"], Value::Null);
        assert_eq!(result["d"]["result"], json!({"kind":"amend","orderIds":[],"protectionApplied":true}));
        let rows = native_request_rows(&tape, "trading-stop");
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["tpslMode"], "Full");
        assert_eq!(rows[0]["stopLoss"], "48000");
        assert_eq!(tape.writes.lock().unwrap().as_slice(), &["trading"]);
        session.close(); registry.dispose(&account, Disposal::PageDisposed);
    }).await;
}

/// The marker needs the native completion: a trading-stop reply lost after
/// handoff stays unknown, never applied.
#[tokio::test]
async fn full_position_stop_amend_lost_after_handoff_stays_unknown() {
    tokio::task::LocalSet::new().run_until(async {
        let registry = crate::accounts::tests::registry();
        let tape = Tape { full_stop: true, hold: true, ..Default::default() };
        let account = delegated_account(&registry, "A", "bybit", tape.clone());
        let (mut session, mut sent) = joined(registry.clone(), "A", account.clone()).await;
        action(&mut session, json!({"kind":"amend","order":{"id":"full-stop","symbol":"BTCUSDT"},"update":{"price":48000}}), 1, false).await;
        tokio::time::timeout(Duration::from_secs(2), async {
            while tape.waiting.lock().unwrap().is_empty() { tokio::task::yield_now().await; }
        }).await.unwrap();
        for (id, events) in tape.waiting.lock().unwrap().drain(..) {
            events.send(HostEvent::HttpFailed(id, "synthetic disconnected after handoff".into())).unwrap();
        }
        let result = action_frame(&mut sent, "order.actionOutcome").await;
        assert_eq!(result["d"]["outcome"], "unknown", "{result}");
        assert!(result["d"]["result"].is_null());
        session.close(); registry.dispose(&account, Disposal::PageDisposed);
    }).await;
}

#[tokio::test]
async fn grouped_cancel_all_receipt_keeps_only_an_unambiguous_unknown_cause() {
    fn unknown(code: &str) -> Result<Value, Value> {
        Err(json!({"message":"symbol unresolved","outcome":"unknown","causeCode":code}))
    }
    for (legs, expected) in [
        (
            vec![Ok(Value::Null), unknown("WRITE_TIMEOUT")],
            Some("WRITE_TIMEOUT"),
        ),
        (
            vec![unknown("WRITE_TIMEOUT"), unknown("WRITE_TIMEOUT")],
            Some("WRITE_TIMEOUT"),
        ),
        (
            vec![
                unknown("WRITE_TIMEOUT"),
                unknown("WRITE_INTERRUPTED"),
                unknown("WRITE_TIMEOUT"),
            ],
            None,
        ),
        (vec![Ok(Value::Null), unknown("UNKNOWN_CODE")], None),
    ] {
        let (out, mut sent, _) = Out::channel(4);
        let count = legs.len();
        let group = Arc::new(Mutex::new(Group::new(count)));
        for (index, outcome) in legs.into_iter().enumerate() {
            let pending = Pending {
                request_id: json!("intent"),
                method: "cancelAllOrders".into(),
                reply: methods::Reply::Action {
                    kind: "cancelAll",
                    seq: 1,
                    unit: true,
                    idless_protection: false,
                },
                group: Some(group.clone()),
                incomplete: None,
                rounded_sizes: Vec::new(),
                sent_sizes: Vec::new(),
                audit: None,
                whole_orders: None,
                legs: Default::default(),
            };
            settle(&out, "main", pending, outcome);
            if index + 1 < count {
                assert!(sent.try_recv().is_err());
            }
        }
        let frame: Value = serde_json::from_str(&sent.try_recv().unwrap()).unwrap();
        assert_eq!(frame["t"], "order.actionOutcome");
        assert_eq!(frame["d"]["outcome"], "unknown");
        assert_eq!(frame["d"]["error"]["causeCode"].as_str(), expected);
        assert!(frame["d"]["result"].is_null());
        assert!(sent.try_recv().is_err());
    }
}

#[tokio::test]
async fn cancel_all_reports_when_an_order_is_still_being_confirmed() {
    let unconfirmed = safe_cex_engine::error::UNCERTAIN_AFTER_CANCEL_ALL;
    let held = || Err(json!({"message":unconfirmed,"outcome":"unknown"}));
    let refused = || Err(json!({"message":"refused","outcome":"rejected"}));
    let both = format!("main cancel-all failed: {unconfirmed}; refused");
    for (group, legs, message) in [
        (Group::unconfirmed(1), vec![Ok(Value::Null)], unconfirmed),
        (
            Group::unconfirmed(2),
            vec![Ok(Value::Null), held()],
            unconfirmed,
        ),
        (Group::new(2), vec![held(), held()], unconfirmed),
        (Group::new(2), vec![held(), refused()], both.as_str()),
    ] {
        let (out, mut sent, _) = Out::channel(4);
        let group = Arc::new(Mutex::new(group));
        for outcome in legs {
            let pending = Pending {
                request_id: json!("cancel"),
                method: "cancelAllOrders".into(),
                reply: methods::Reply::Unit,
                group: Some(group.clone()),
                incomplete: None,
                rounded_sizes: Vec::new(),
                sent_sizes: Vec::new(),
                audit: None,
                whole_orders: None,
                legs: Default::default(),
            };
            settle(&out, "main", pending, outcome);
        }
        let frame: Value = serde_json::from_str(&sent.try_recv().unwrap()).unwrap();
        let text = frame.to_string();
        assert!(text.contains(message), "{text}");
        assert!(text.contains(r#""outcome":"unknown""#), "{text}");
        assert!(text.contains(r#""success":false"#), "{text}");
        assert!(sent.try_recv().is_err());
    }
}

#[tokio::test]
async fn full_write_leverage_fanout_cannot_refuse_after_another_leg_completed() {
    let (out, mut sent, _) = Out::channel(8);
    let group = Arc::new(Mutex::new(Group::new(2)));
    let pending = || Pending {
        request_id: json!("same-action"),
        method: "setAllLeverage".into(),
        reply: methods::Reply::Action {
            kind: "setAllLeverage",
            seq: 1,
            unit: true,
            idless_protection: false,
        },
        group: Some(group.clone()),
        incomplete: None,
        rounded_sizes: Vec::new(),
        sent_sizes: Vec::new(),
        audit: Some(Audit {
            who: crate::audit::Who {
                user: "synthetic-user".into(),
                account: "synthetic-main".into(),
                venue: "bybit".into(),
            },
            origin: "synthetic-origin".into(),
            fields: crate::audit::command(
                &json!({"op":"setLeverage","symbol":"BTCUSDT","leverage":2}),
            )
            .unwrap(),
            stages: crate::audit::Stages::default(),
            sent: None,
        }),
        whole_orders: None,
        legs: Default::default(),
    };
    let capture = crate::state::log_capture::capture();
    settle(&out, "main", pending(), Ok(Value::Null));
    assert!(sent.try_recv().is_err());
    settle(
        &out,
        "main",
        pending(),
        Err(json!({"message":"second leg refused","outcome":"notSent"})),
    );
    let result: Value = serde_json::from_str(&sent.recv().await.unwrap()).unwrap();
    assert_eq!(result["d"]["outcome"], "unknown");
    assert_eq!(result["d"]["error"]["outcome"], "unknown");
    let audits = grouped_refusal_audits(capture.finish(), "setAllLeverage");
    assert_eq!(audits.len(), 1);
    assert_eq!(audits[0]["reason_class"], "pre_dispatch_refused");
}

#[tokio::test]
async fn full_write_algo_queued_for_alice_is_dropped_when_bob_replaces_the_login() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = crate::accounts::tests::registry();
            let a_tape = Tape::default();
            let b_tape = Tape::default();
            let a = delegated_account_with_algos(&registry, "A", "bybit", a_tape.clone(), true);
            let b = delegated_account_with_algos(&registry, "B", "bybit", b_tape.clone(), true);
            let (mut alice, mut a_sent) = joined(registry.clone(), "A", a.clone()).await;
            let (mut bob, mut b_sent) = joined(registry.clone(), "B", b.clone()).await;
            let (keeper, _kept, _) = Out::channel(256);
            crate::accounts::tests::hold_live(&a, 9999, keeper.outbox());
            // This fixture's actors share the current LocalSet. The typed algo
            // admission path contains no pending await: it enqueues the Op and
            // returns before that actor can execute. Retire A before yielding.
            let capture = crate::state::log_capture::capture();
            action(
                &mut alice,
                json!({"kind":"algo","op":"exec","data":{"command":"buy $100","symbol":"BTCUSDT"}}),
                1,
                false,
            )
            .await;
            assert!(a_tape.writes.lock().unwrap().is_empty());
            alice.close();
            tokio::task::yield_now().await;
            action(
                &mut bob,
                json!({"kind":"algo","op":"exec","data":{"command":"buy $100","symbol":"BTCUSDT"}}),
                1,
                false,
            )
            .await;
            assert_eq!(
                action_frame(&mut b_sent, "order.actionOutcome").await["d"]["outcome"],
                "unknown"
            );
            tokio::time::timeout(Duration::from_secs(2), async {
                while b_tape.writes.lock().unwrap().is_empty() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert!(
                a_tape.writes.lock().unwrap().is_empty(),
                "retired A admission must not execute on the still-live account"
            );
            while let Ok(text) = a_sent.try_recv() {
                let frame: Value = serde_json::from_str(&text).unwrap();
                assert_ne!(frame["t"], "order.actionOutcome");
            }
            let audits = actor_refusal_audits(capture.finish(), "algo");
            assert_eq!(audits.len(), 1, "retired actor must journal its refusal");
            assert!(matches!(
                audits[0]["reason_class"].as_str(),
                Some("owner_changed" | "registration_retired")
            ));
            bob.close();
            registry.dispose(&a, Disposal::PageDisposed);
            registry.dispose(&b, Disposal::PageDisposed);
        })
        .await;
}

#[tokio::test]
async fn full_write_execution_constraints_are_never_silently_dropped_or_partially_sent() {
    tokio::task::LocalSet::new().run_until(async {
        for (field, value) in [("stpMode", json!("EXPIRE_TAKER")), ("impliedVolatility", json!(0.5))] {
            let registry = crate::accounts::tests::registry(); let tape = Tape::default();
            let account = delegated_account(&registry, "A", "bybit", tape.clone());
            let (mut session, mut sent) = joined(registry.clone(), "A", account.clone()).await;
            let good = json!({"symbol":"BTCUSDT","type":"limit","side":"buy","amount":0.001,"price":50000});
            let mut unsupported = good.clone(); unsupported[field] = value.clone();
            action(&mut session, json!({"kind":"place","orders":[good,unsupported.clone()]}), 1, false).await;
            let result = action_frame(&mut sent, "order.actionOutcome").await;
            assert_eq!(result["d"]["outcome"], "refused", "{field}: {result}");
            assert_eq!(result["d"]["error"]["outcome"], "notSent");
            assert!(tape.writes.lock().unwrap().is_empty(), "whole batch refuses before first write");
            // The existing single-placement family has the same LOCAL guard.
            let id = action_key();
            let fp = crate::order_contract::fingerprint("synthetic-main", &id, &unsupported, 1).unwrap();
            session.handle(&json!({"t":"order.submit","d":{"accountName":"synthetic-main","intentId":id,"seq":1,"ageMs":0,"fingerprint":fp,"params":unsupported}}).to_string()).await.unwrap();
            let result = action_frame(&mut sent, "order.outcome").await;
            assert_eq!(result["d"]["outcome"], "refused", "{field}: {result}");
            assert!(tape.writes.lock().unwrap().is_empty());
            session.close(); registry.dispose(&account, Disposal::PageDisposed);
        }
    }).await;
}

/// AGT-42: a Hyperliquid caller ID reaches the native order as a cloid the
/// caller can recompute, the same one every time; other venues keep it verbatim.
#[tokio::test]
async fn hyperliquid_place_and_close_send_the_caller_derived_cloid() {
    tokio::task::LocalSet::new().run_until(async {
        let cloid = "0x0123456789abcdef0123456789abcdef";
        for (venue, caller, expected) in [
            ("hyperliquid", "ts-caller-1", crate::order_contract::hyperliquid_cloid("ts-caller-1")),
            ("hyperliquidspot", "ts-caller-1", crate::order_contract::hyperliquid_cloid("ts-caller-1")),
            ("hyperliquid", cloid, cloid.to_owned()),
            ("bybit", "ts-caller-1", "ts-caller-1".to_owned()),
        ] {
            let registry = crate::accounts::tests::registry(); let tape = Tape::default();
            let account = delegated_account(&registry, "A", venue, tape.clone());
            let (mut session, mut sent) = joined(registry.clone(), "A", account.clone()).await;
            let order = json!({"symbol":"BTCUSDT","type":"limit","side":"buy","amount":0.001,"price":50000,"clientOrderId":caller});
            let close = json!({"symbol":"BTCUSDT","type":"market","side":"sell","amount":0.001,"reduceOnly":true,"clientOrderId":caller});
            for payload in [
                json!({"kind":"place","orders":[order.clone()]}),
                json!({"kind":"place","orders":[order]}),
                json!({"kind":"close","order":close}),
            ] {
                let id = action(&mut session, payload, 1, false).await;
                let result = action_frame(&mut sent, "order.actionOutcome").await;
                assert_eq!(result["d"]["intentId"], id);
                assert_eq!(result["d"]["outcome"], "applied", "{venue}: {result}");
                // The router's closed result shape is unchanged: no caller ID is added.
                assert!(result["d"]["result"].get("clientOrderId").is_none());
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            assert_eq!(*tape.client_order_ids.lock().unwrap(), vec![expected; 3], "{venue} {caller}");
            session.close(); registry.dispose(&account, Disposal::PageDisposed);
        }
    }).await;
}

#[tokio::test]
async fn full_write_keeps_local_unit_reply_semantics_after_native_completion() {
    let (out, mut sent, _) = Out::channel(8);
    let pending = |unit| Pending {
        request_id: json!("setting"),
        method: "setLeverage".into(),
        reply: methods::Reply::Action {
            kind: "setLeverage",
            seq: 1,
            unit,
            idless_protection: false,
        },
        group: None,
        incomplete: None,
        rounded_sizes: Vec::new(),
        sent_sizes: Vec::new(),
        audit: None,
        whole_orders: None,
        legs: Default::default(),
    };
    // Bybit's complete trading plan returns an empty ID array for a setting.
    // The existing method translator maps that native completion to unit.
    settle(&out, "main", pending(true), Ok(json!([])));
    assert_eq!(
        action_frame(&mut sent, "order.actionOutcome").await["d"]["outcome"],
        "applied"
    );
    settle(
        &out,
        "main",
        pending(true),
        Err(json!({"message":"interrupted","outcome":"unknown"})),
    );
    assert_eq!(
        action_frame(&mut sent, "order.actionOutcome").await["d"]["outcome"],
        "unknown"
    );
    settle(&out, "main", pending(false), Ok(json!([])));
    assert_eq!(
        action_frame(&mut sent, "order.actionOutcome").await["d"]["outcome"],
        "unknown"
    );
}

// Forward-compatible v1 additions must never execute a recognized subset.
#[tokio::test]
async fn v1_unknown_operations_and_fields_return_typed_unsupported_without_io() {
    tokio::task::LocalSet::new().run_until(async {
        let registry = crate::accounts::tests::registry();
        let tape = Tape::default();
        let account = delegated_account_with_algos(&registry, "A", "bybit", tape.clone(), true);
        let (mut session, mut sent) = joined(registry.clone(), "A", account.clone()).await;
        let bound = session.account_out("synthetic-main").with_instance_id(Some("reg-v1"));
        // Preserve this fixture's existing DELEGATED account admission.
        session.join(account.clone(), bound, envelope::AccountSigningMode::Delegated, Preferences::default()).await;
        for case in ["kind", "duplicateKind", "actionField", "opVersion", "targetField", "updateField", "orderField", "bboField", "algoOp", "algoData", "twapMarket", "requestField", "envelopeField"] {
            let mut payload = match case {
                "kind" => json!({"kind":"futureWrite"}),
                "targetField" => json!({"kind":"cancel","order":{"id":"resting-order","symbol":"BTCUSDT","future":true}}),
                "updateField" => json!({"kind":"amend","order":{"id":"resting-order","symbol":"BTCUSDT"},"update":{"price":51000,"future":true}}),
                "orderField" => json!({"kind":"place","orders":[{"symbol":"BTCUSDT","type":"market","side":"buy","amount":0.001,"future":true}]}),
                "bboField" => json!({"kind":"place","orders":[{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":0.001,"bybitBbo":{"sideType":"Queue","level":1,"future":true}}]}),
                "algoOp" => json!({"kind":"algo","op":"future:start","data":{}}),
                "algoData" => json!({"kind":"algo","op":"exec","data":{"command":"buy $100","future":true}}),
                "twapMarket" => {
                    let cases: Value = serde_json::from_str(include_str!("../tests/data/delegated-full-writes-v1.json")).unwrap();
                    let mut action = cases.as_array().unwrap().iter().find(|v| v["action"]["op"] == "twap:start").unwrap()["action"].clone();
                    action["data"]["activeMarket"]["future"] = json!(true);
                    action
                }
                _ => json!({"kind":"cancelAll"}),
            };
            if case == "actionField" { payload["future"] = json!(true); }
            if case == "opVersion" { payload["version"] = json!(2); }
            let id = action_key();
            // A newer client can hash its unknown schema. These ASCII test values
            // have the same sorted JSON/number spelling as the v1 canonicalizer.
            let canonical = format!("tealstreet/delegated-action/v1\0{}", json!({"accountName":"synthetic-main","action":payload,"intentId":id,"seq":1,"version":1}));
            let fp: String = safe_cex_crypto::sha256(canonical.as_bytes()).iter().map(|v| format!("{v:02x}")).collect();
            let mut frame = json!({"t":"order.action","d":{"version":1,"accountName":"synthetic-main","instanceId":"reg-v1","intentId":id,"seq":1,"ageMs":0,"fingerprint":fp,"action":payload}});
            if case == "requestField" { frame["d"]["future"] = json!(true); }
            if case == "envelopeField" { frame["future"] = json!(true); }
            let wire = frame.to_string();
            let wire = if case == "duplicateKind" {
                wire.replace(r#""action":{"kind":"cancelAll"}"#, r#""action":{"kind":"futureWrite","kind":"cancelAll"}"#)
            } else { wire };
            session.handle(&wire).await.unwrap();
            // Rejection is synchronous; do not hide a generic error behind a timeout.
            let replies: Vec<Value> = std::iter::from_fn(|| sent.try_recv().ok()).map(|v| serde_json::from_str(&v).unwrap()).collect();
            let result = replies.iter().find(|v| v["t"] == "order.actionOutcome").unwrap_or_else(|| panic!("{case}: missing typed unsupported: {replies:?}"));
            assert_eq!(result["d"]["version"], 1, "{case}");
            assert_eq!(result["d"]["instanceId"], "reg-v1", "{case}");
            assert_eq!(result["d"]["intentId"], id, "{case}");
            assert_eq!(result["d"]["outcome"], "unsupported", "{case}: {result}");
            assert_eq!(result["d"]["result"], Value::Null);
            assert_eq!(result["d"]["error"]["outcome"], "unsupported");
            assert!(replies.iter().all(|v| v["t"] != "order.actionAck" || v["d"]["received"] != true));
            assert!(tape.writes.lock().unwrap().is_empty(), "{case}");
        }

        // An unsupported payload is not permission to bypass admission, hashing
        // or age bounds, nor to stamp a rejection on another registration.
        for control in ["binding", "fingerprint", "age", "sequence"] {
            let id = action_key();
            let payload = json!({"kind":"futureWrite"});
            let canonical = format!("tealstreet/delegated-action/v1\0{}", json!({"accountName":"synthetic-main","action":payload,"intentId":id,"seq":1,"version":1}));
            let fp: String = safe_cex_crypto::sha256(canonical.as_bytes()).iter().map(|v| format!("{v:02x}")).collect();
            let mut frame = json!({"t":"order.action","d":{"version":1,"accountName":"synthetic-main","instanceId":"reg-v1","intentId":id,"seq":1,"ageMs":0,"fingerprint":fp,"action":payload}});
            match control {
                "binding" => frame["d"]["instanceId"] = json!("someone-else"),
                "fingerprint" => frame["d"]["fingerprint"] = json!("0".repeat(64)),
                "age" => frame["d"]["ageMs"] = json!(10_000),
                _ => frame["d"]["seq"] = json!(0),
            }
            session.handle(&frame.to_string()).await.unwrap();
            let result = action_frame(&mut sent, "order.actionOutcome").await;
            assert_eq!(result["d"]["outcome"], "refused", "{control}: {result}");
            assert_eq!(result["d"]["error"]["outcome"], "notSent", "{control}");
            assert_eq!(result["d"]["instanceId"], "reg-v1");
            assert!(tape.writes.lock().unwrap().is_empty());
        }
        session.close(); registry.dispose(&account, Disposal::PageDisposed);
    }).await;
}

async fn exec_review_result(sent: &mut crate::out::Receiver, id: &str) -> Value {
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(text) = sent.recv().await {
            let frame: Value = serde_json::from_str(&text).unwrap();
            if frame["t"] == "msg"
                && frame["d"]["op"] == "exec-result"
                && frame["d"]["data"]["reqId"] == id
            {
                return frame["d"]["data"].clone();
            }
        }
        panic!("missing EXEC result for {id}")
    })
    .await
    .expect("bounded EXEC factory seed result")
}

/// The old stop is cancelled only after the new one is listed (TEAL-1179), so whatever ends
/// the cancel, the position keeps a stop.
#[tokio::test]
async fn typed_exec_break_even_expiry_during_cancel_reports_the_new_stop() {
    break_even_expiry(BreakEvenStep::Cancel, WriteEnd::Confirmed).await;
    break_even_expiry(BreakEvenStep::Cancel, WriteEnd::Lost).await;
}

#[tokio::test]
async fn typed_exec_break_even_expiry_after_placement_reports_venue_outcome() {
    for step in [BreakEvenStep::Edit, BreakEvenStep::Place] {
        break_even_expiry(step, WriteEnd::Confirmed).await;
        break_even_expiry(step, WriteEnd::Unlisted).await;
        break_even_expiry(step, WriteEnd::Lost).await;
        break_even_expiry(step, WriteEnd::LostAndOldStopGone).await;
    }
}

/// TEAL-1015: a step refused after its release claim never left the server, so an unsent
/// edit or placement keeps the old stop, and an unsent cancel leaves both.
#[tokio::test]
async fn typed_exec_break_even_step_refused_after_its_claim_is_reported_not_sent() {
    break_even_expiry(BreakEvenStep::Edit, WriteEnd::Refused).await;
    break_even_expiry(BreakEvenStep::Place, WriteEnd::Refused).await;
    break_even_expiry(BreakEvenStep::Cancel, WriteEnd::Refused).await;
}

/// The write in flight when the command reaches its time limit.
#[derive(Clone, Copy, Debug, PartialEq)]
enum BreakEvenStep {
    /// The old stop covers the position, so it is moved in place.
    Edit,
    /// The old stop covers half the position, so the new one goes first.
    Place,
    /// The new stop is listed and the half stop is being cancelled.
    Cancel,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum WriteEnd {
    Confirmed,
    /// Accepted, but the account's orders don't show it.
    Unlisted,
    /// The connection failed after the handoff.
    Lost,
    /// As `Lost`, and the exchange no longer lists the old stop.
    LostAndOldStopGone,
    /// The transport refused the claimed write before its send.
    Refused,
}

async fn break_even_expiry(step: BreakEvenStep, end: WriteEnd) {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = crate::accounts::tests::registry();
            let edits = step == BreakEvenStep::Edit;
            let tape = Tape {
                hold: true,
                full_stop: edits,
                half_stop: !edits,
                ..Default::default()
            };
            let account = delegated_account_with_algos(&registry, "A", "bybit", tape.clone(), true);
            let (mut session, mut sent) = joined(registry.clone(), "A", account.clone()).await;
            let start = tokio::time::Instant::now();
            j6b_raw_action(
                &mut session,
                json!({"kind":"algo","op":"exec","data":{
                    "command":"be; buy $100", "symbol":"BTCUSDT"
                }}),
                8_000,
            )
            .await;
            let receipt = action_frame(&mut sent, "order.actionOutcome").await;
            assert_eq!(receipt["d"]["outcome"], "unknown", "{receipt}");
            let intent = receipt["d"]["intentId"].as_str().unwrap();

            let wait_for_write = || async {
                tokio::time::timeout(Duration::from_secs(2), async {
                    loop {
                        if let Some(write) = tape.waiting.lock().unwrap().pop() {
                            return write;
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("break-even must send its venue request")
            };
            let old_stop = if edits { "full-stop" } else { "half-stop" };
            let new_stop = if edits { "full-stop" } else { "new-stop" };
            let list_new_stop = || tape.push_order(full_stop_row(new_stop, "50000"));
            let accepted = || json!({"retCode":0,"result":{}}).to_string();
            // The algo host's copy of the orders follows the engine's; a reply can overtake it.
            let algo_host_reads_orders = || tokio::time::sleep(Duration::from_millis(100));
            let (mut id, mut events) = wait_for_write().await;
            let rows = native_request_rows(&tape, "trading-stop");
            assert_eq!(rows.len(), 1, "{:?}", tape.writes.lock().unwrap());
            assert_eq!(rows[0]["tpslMode"], "Full", "{rows:?}");
            assert_eq!(rows[0]["stopLoss"], "50000", "{rows:?}");
            if step == BreakEvenStep::Cancel {
                answer(&events, id, accepted());
                // Accepted is not enough: the old stop stays until the new one is listed.
                tokio::time::sleep(Duration::from_millis(300)).await;
                assert_eq!(tape.writes.lock().unwrap().as_slice(), ["trading"]);
                list_new_stop();
                (id, events) = wait_for_write().await;
                let cancels = native_request_rows(&tape, "cancel");
                assert_eq!(cancels.len(), 1, "{cancels:?}");
                assert_eq!(cancels[0]["orderId"], old_stop, "{cancels:?}");
            }
            assert!(start.elapsed() < Duration::from_secs(2));
            tokio::time::sleep(Duration::from_secs(2)).await;
            match end {
                WriteEnd::Confirmed if step == BreakEvenStep::Cancel => answer(
                    &events,
                    id,
                    json!({"retCode":0,"result":{"orderId":old_stop,"list":[
                        {"orderId":old_stop,"symbol":"BTCUSDT"}
                    ]},"retExtInfo":{"list":[{"code":0,"msg":"OK"}]}})
                    .to_string(),
                ),
                WriteEnd::Confirmed => {
                    list_new_stop();
                    algo_host_reads_orders().await;
                    answer(&events, id, accepted());
                }
                WriteEnd::Unlisted => answer(&events, id, accepted()),
                WriteEnd::Lost | WriteEnd::LostAndOldStopGone => {
                    if end == WriteEnd::LostAndOldStopGone {
                        let mut gone = full_stop_row(old_stop, "49000");
                        gone["orderStatus"] = "Deactivated".into();
                        tape.push_order(gone);
                        algo_host_reads_orders().await;
                    }
                    events
                        .send(HostEvent::HttpFailed(
                            id,
                            "synthetic disconnected after handoff".into(),
                        ))
                        .unwrap();
                }
                WriteEnd::Refused => events
                    .send(HostEvent::HttpNotSent(
                        id,
                        safe_cex_native::SendRefusal::Authority("synthetic refusal"),
                    ))
                    .unwrap(),
            }
            let notice = msg_error_frame(&mut sent).await;
            let result = exec_review_result(&mut sent, intent).await;
            let case = format!("{step:?} {end:?}: {result}");
            let message = result["error"].as_str().unwrap();
            assert_eq!(notice["d"]["data"][0], message);
            assert_eq!(result["success"], false, "{case}");
            assert!(
                message.starts_with("Command reached its time limit."),
                "{case}"
            );
            assert!(
                message.ends_with("Remaining command steps were not run."),
                "{case}"
            );
            assert!(!message.contains('{'), "a reason, not JSON: {case}");
            if end != WriteEnd::Confirmed || step == BreakEvenStep::Place {
                assert_eq!(result["errorDetails"]["outcome"], "unknown", "{case}");
            }
            let old = format!("49000 ({old_stop})");
            let expected = match (step, end) {
                (BreakEvenStep::Edit | BreakEvenStep::Cancel, WriteEnd::Confirmed) => {
                    vec!["Stop moved to 50000".to_owned()]
                }
                // Past the time limit nothing more is sent, so the old stop is not cancelled.
                (BreakEvenStep::Cancel, _) | (_, WriteEnd::Confirmed) => vec![
                    "the new stop at 50000 is in place, but old stops may still be open".into(),
                    "50000 (new-stop)".into(),
                    old,
                ],
                (_, WriteEnd::Unlisted) => vec![
                    "the exchange took the order at 50000 but doesn't list it yet".into(),
                    format!("Stops listed now: {old}"),
                ],
                (_, WriteEnd::Lost) => vec![
                    "moving the stop to 50000 was not confirmed".into(),
                    format!("Stops listed now: {old}"),
                ],
                (_, WriteEnd::LostAndOldStopGone) => vec![
                    "moving the stop to 50000 was not confirmed".into(),
                    "No stop is listed, so the position may be unprotected".into(),
                ],
                (_, WriteEnd::Refused) => vec![
                    "The last request was not sent.".into(),
                    format!("the stop was not moved to 50000. Your stop is unchanged: {old}"),
                    "synthetic refusal".into(),
                ],
            };
            for part in expected {
                assert!(message.contains(&part), "missing {part:?} in {case}");
            }
            assert_eq!(
                message.contains("unprotected"),
                end == WriteEnd::LostAndOldStopGone,
                "{case}"
            );
            let writes = if step == BreakEvenStep::Cancel {
                vec!["trading", "cancel"]
            } else {
                vec!["trading"]
            };
            assert_eq!(*tape.writes.lock().unwrap(), writes, "{case}");
            session.close();
            registry.dispose(&account, Disposal::PageDisposed);
        })
        .await;
}

#[tokio::test]
async fn typed_exec_expiry_fences_the_next_native_cancel_batch() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = crate::accounts::tests::registry();
            let tape = Tape {
                hold: true,
                paced_cancel_orders: 11,
                ..Default::default()
            };
            let account = delegated_account_with_algos(&registry, "A", "bybit", tape.clone(), true);
            let (mut session, mut sent) = joined(registry.clone(), "A", account.clone()).await;
            let ids = (0..11)
                .map(|index| format!("paced-order-{index}"))
                .collect::<Vec<_>>();
            j6b_raw_action(
                &mut session,
                json!({"kind":"algo","op":"exec","data":{
                    "command":format!("cancel {}", ids.join(",")), "symbol":"BTCUSDT"
                }}),
                8_000,
            )
            .await;
            let receipt = action_frame(&mut sent, "order.actionOutcome").await;
            assert_eq!(receipt["d"]["outcome"], "unknown", "{receipt}");
            let intent = receipt["d"]["intentId"].as_str().unwrap();
            let (id, events) = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    if let Some(write) = tape.waiting.lock().unwrap().pop() {
                        break write;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("first batch must go to the exchange before expiry");
            let first = native_request_rows(&tape, "cancel");
            assert_eq!(first.len(), 10, "{first:?}");
            let confirmed: Vec<_> = first
                .iter()
                .map(|row| {
                    json!({
                        "orderId":row["orderId"], "symbol":row["symbol"]
                    })
                })
                .collect();
            tokio::time::sleep(Duration::from_secs(2)).await;
            answer(
                &events,
                id,
                json!({"retCode":0,"result":{"list":confirmed},"retExtInfo":{
                    "list":vec![json!({"code":0,"msg":"OK"}); 10]
                }})
                .to_string(),
            );
            let result = exec_review_result(&mut sent, intent).await;
            let message = result["error"].as_str().unwrap();
            assert_eq!(result["success"], false, "{result}");
            assert!(
                message.contains("Cancellation acknowledged for orders"),
                "{result}"
            );
            for row in &first {
                assert!(
                    message.contains(row["orderId"].as_str().unwrap()),
                    "{result}"
                );
            }
            assert_eq!(tape.writes.lock().unwrap().as_slice(), ["cancel"]);
            session.close();
            registry.dispose(&account, Disposal::PageDisposed);
        })
        .await;
}

#[tokio::test]
async fn exec_review_f2_keeps_factory_identity_across_legacy_and_overlapping_typed_calls() {
    tokio::task::LocalSet::new().run_until(async {
        for prior_legacy in [true, false] {
            let registry = crate::accounts::tests::registry();
            let tape = Tape { hold: true, ..Default::default() };
            let account = delegated_account_with_algos(&registry, "A", "bybit", tape.clone(), true);
            let (mut session, mut sent) = joined(registry.clone(), "A", account.clone()).await;
            if prior_legacy {
                // Master intentionally refuses this legacy DELEGATED WS op.
                // A refusal must not masquerade as a seeded native factory.
                session.handle(&json!({"t":"msg","d":{"accountName":"synthetic-main","op":"exec","data":{"command":"tasks","reqId":"legacy-ws-refused","symbol":"BTCUSDT"}}}).to_string()).await.unwrap();
                let refused = exec_review_result(&mut sent, "legacy-ws-refused").await;
                assert_eq!(refused["success"], false);
                assert!(refused["error"].as_str().unwrap().contains("DelegatedActionUnavailable"));
                assert!(tape.writes.lock().unwrap().is_empty());
                // Exercise the resident factory's actual legacy entry (used by
                // COSIGNED/native callers), without reopening the refused WS API.
                account.algos.as_ref().unwrap().send(crate::algos::AlgoInput::Op {
                    op: "exec".into(),
                    data: json!({"command":"tasks","reqId":"legacy-before-typed","symbol":"BTCUSDT"}).to_string(),
                    origin: "native-legacy-identity-control".into(),
                    twap_owner: account.twap_owner.snapshot(),
                    action: None,
                    signing: None,
                }).unwrap();
                let seed = exec_review_result(&mut sent, "legacy-before-typed").await;
                assert_eq!(seed["success"], true, "native legacy factory seed never ran: {seed}");
            } else {
                action(&mut session, json!({"kind":"algo","op":"exec","data":{"command":"buy $100","symbol":"BTCUSDT"}}), 1, false).await;
                action_frame(&mut sent, "order.actionOutcome").await;
                tokio::time::timeout(Duration::from_secs(2), async {
                    while tape.waiting.lock().unwrap().is_empty() { tokio::task::yield_now().await; }
                }).await.expect("first typed EXEC must remain in flight");
            }
            action(&mut session, json!({"kind":"algo","op":"exec","data":{"command":"buy $100","symbol":"BTCUSDT"}}), 1, false).await;
            action_frame(&mut sent, "order.actionOutcome").await;
            let expected = if prior_legacy { 1 } else { 2 };
            let passed = tokio::time::timeout(Duration::from_secs(2), async {
                while tape.writes.lock().unwrap().len() < expected { tokio::task::yield_now().await; }
            }).await.is_ok();
            let writes = tape.writes.lock().unwrap().clone();
            let replies: Vec<String> = std::iter::from_fn(|| sent.try_recv().ok()).collect();
            tape.finish_unknown();
            session.close(); registry.dispose(&account, Disposal::PageDisposed);
            assert!(passed, "legacy={prior_legacy}: expected {expected} signed writes, got {writes:?}; {replies:?}");
            assert!(!replies.iter().any(|v| v.contains("ExecFactory must be account-scoped")), "{replies:?}");
        }
    }).await;
}

#[tokio::test]
async fn exec_review_f1_fences_deferred_shared_factory_handoffs_without_stopping_accepted_jobs() {
    tokio::task::LocalSet::new().run_until(async {
        for command in ["chase buy $100", "twap buy $1000 into 2 over 1"] {
            for control in ["retired", "expired", "live"] {
                let registry = crate::accounts::tests::registry();
                let tape = Tape::default();
                let account = delegated_account_with_algos(&registry, "A", "bybit", tape.clone(), true);
                let (mut session, mut sent) = joined(registry.clone(), "A", account.clone()).await;
                let (keeper, _kept, _) = Out::channel(256);
                crate::accounts::tests::hold_live(&account, 9999, keeper.outbox());
                let delay = if control == "live" {100} else {1500};
                let payload = json!({"kind":"algo","op":"exec","data":{"command":format!("sleep {delay}ms; {command}"),"symbol":"BTCUSDT"}});
                let id = action_key();
                let fp = crate::order_contract::action_fingerprint("synthetic-main", &id, &payload, 1).unwrap();
                session.handle(&json!({"t":"order.action","d":{"version":1,"accountName":"synthetic-main","intentId":id,"seq":1,"ageMs":if control != "retired" {9000}else{0},"fingerprint":fp,"action":payload}}).to_string()).await.unwrap();
                let accepted = action_frame(&mut sent, "order.actionOutcome").await;
                assert_eq!(accepted["d"]["outcome"], "unknown");
                assert!(account.running.jobs().1 > 0, "EXEC must reach its sleep deferral before retirement/expiry");
                assert!(tape.writes.lock().unwrap().is_empty());
                let mut remaining_session = Some(session);
                if control == "retired" { remaining_session.take().unwrap().close(); }
                assert!(account.running.io_allowed(), "keep the account live so only the action fence can stop its continuation");
                // A fresh owner's independent account continues DURING A's
                // sleep deferral; A must never acquire Bob's authority.
                if control == "retired" {
                    let b_tape = Tape::default();
                    let b = delegated_account_with_algos(&registry, "B", "bybit", b_tape.clone(), true);
                    let (mut bob, mut b_sent) = joined(registry.clone(), "B", b.clone()).await;
                    action(&mut bob, json!({"kind":"algo","op":"exec","data":{"command":"buy $100","symbol":"BTCUSDT"}}), 1, false).await;
                    action_frame(&mut b_sent, "order.actionOutcome").await;
                    tokio::time::timeout(Duration::from_secs(2), async {
                        while b_tape.writes.lock().unwrap().is_empty() { tokio::task::yield_now().await; }
                    }).await.expect("Bob's independent EXEC still signs and sends");
                    bob.close(); registry.dispose(&b, Disposal::PageDisposed);
                }
                tokio::time::sleep(Duration::from_millis(1800)).await;
                let writes = tape.writes.lock().unwrap().clone();
                let jobs = account.running.jobs();
                if let Some(session) = remaining_session { session.close(); }
                registry.dispose(&account, Disposal::PageDisposed);
                if control == "live" {
                    assert!(!writes.is_empty(), "{command}: positive handoff must sign and send");
                    assert!(!jobs.0.is_empty(), "accepted long-lived jobs keep account scope");
                } else {
                    assert!(writes.is_empty(), "{control} {command}: deferred admission sent {writes:?}");
                    assert!(jobs.0.is_empty(), "{control} {command}: deferred admission created jobs {:?}", jobs.0);
                }
            }
        }
    }).await;
}

// Exercise the actual authenticated v1 boundary, not only native serde parsing.
async fn j6_chaser_schema_rejection(mutation: &str) {
    tokio::task::LocalSet::new().run_until(async {
        for valid in [true, false] {
            let registry = crate::accounts::tests::registry();
            let tape = Tape::default();
            let account = delegated_account_with_algos(&registry, "A", "bybit", tape.clone(), true);
            let (mut session, mut sent) = joined(registry.clone(), "A", account.clone()).await;
            let mut data = json!({"symbol":"BTCUSDT","size":0.001,"side":"buy","maxAttempts":3,"delay":500,
                "terminate":{"type":"price","value":1_000_000,"anchorPrice":50000}});
            if !valid {
                match mutation {
                    "terminate" => data["terminate"]["future"] = json!(true),
                    "delay" => data["delay"] = json!("invalid"),
                    _ => unreachable!(),
                }
            }
            let payload = json!({"kind":"algo","op":"chaser:start","data":data});
            let id = action_key();
            // Hash the exact newer-client payload even if the local schema rejects it.
            let fp = crate::order_contract::action_wire_fingerprint("synthetic-main", &id, &payload, 1).unwrap();
            session.handle(&json!({"t":"order.action","d":{"version":1,"accountName":"synthetic-main",
                "intentId":id,"seq":1,"ageMs":0,"fingerprint":fp,"action":payload}}).to_string()).await.unwrap();
            let (result, replies) = tokio::time::timeout(Duration::from_secs(5), async {
                let mut replies = Vec::new();
                while let Some(text) = sent.recv().await {
                    let frame: Value = serde_json::from_str(&text).unwrap();
                    replies.push(frame.clone());
                    if frame["t"] == "order.actionOutcome" { return (frame, replies); }
                }
                panic!("missing chaser outcome");
            }).await.expect("bounded chaser schema outcome");
            if valid || result["d"]["outcome"] != "unsupported" {
                tokio::time::timeout(Duration::from_secs(5), async {
                    while tape.writes.lock().unwrap().is_empty() { tokio::task::yield_now().await; }
                }).await.expect("valid control or pre-fix regression must reach native signing/transport");
            }
            let writes = tape.writes.lock().unwrap().clone();
            let jobs = account.running.jobs();
            session.close(); registry.dispose(&account, Disposal::PageDisposed);
            assert_eq!(result["d"]["version"], 1);
            assert_eq!(result["d"]["intentId"], id);
            if valid {
                assert_eq!(result["d"]["outcome"], "unknown", "valid chaser: {result}");
                assert!(writes.iter().any(|v| v == "create"), "valid control must sign and send");
                assert!(replies.iter().any(|v| v["t"] == "order.actionAck" && v["d"]["received"] == true));
            } else {
                assert_eq!(result["d"]["outcome"], "unsupported", "{mutation}: {result}, writes={writes:?}");
                assert_eq!(result["d"]["result"], Value::Null);
                assert_eq!(result["d"]["error"]["outcome"], "unsupported");
                assert!(replies.iter().all(|v| v["t"] != "order.actionAck" || v["d"]["received"] != true));
                assert!(writes.is_empty(), "{mutation}: native write escaped");
                assert!(jobs.0.is_empty(), "{mutation}: job admitted");
            }
        }
    }).await;
}

#[tokio::test]
async fn j6_chaser_rejects_unknown_termination_fields_without_ack_job_or_write() {
    j6_chaser_schema_rejection("terminate").await;
}

#[tokio::test]
async fn j6_chaser_rejects_invalid_delay_without_ack_job_or_write() {
    j6_chaser_schema_rejection("delay").await;
}

#[tokio::test]
async fn j6b_settings_and_lifecycle_refuse_each_unadmitted_connection() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let cases: Vec<Value> =
                serde_json::from_str(include_str!("../tests/data/delegated-full-writes-v1.json"))
                    .unwrap();
            for case in cases {
                let payload = &case["action"];
                if !matches!(
                    payload["kind"].as_str(),
                    Some(
                        "setMarginType"
                            | "setPositionMode"
                            | "scheduleCancel"
                            | "setStpMode"
                            | "setAccountTier"
                            | "stopAlgos"
                            | "algo"
                    )
                ) {
                    continue;
                }
                for admission in ["unjoined", "pending", "disabled"] {
                    let registry = crate::accounts::tests::registry();
                    let tape = Tape::default();
                    let account =
                        delegated_account_with_algos(&registry, "A", "bybit", tape.clone(), true);
                    let (mut session, mut sent) =
                        joined(registry.clone(), "A", account.clone()).await;
                    match admission {
                        "unjoined" => {
                            session.joined.clear();
                        }
                        "pending" => {
                            session.start_verification(
                                "synthetic-main".into(),
                                std::future::pending(),
                            );
                        }
                        "disabled" => {
                            session.order_frames_enabled = false;
                        }
                        _ => unreachable!(),
                    }
                    j6b_raw_action(&mut session, payload.clone(), 0).await;
                    let outcome = action_frame(&mut sent, "order.actionOutcome").await;
                    assert_eq!(
                        outcome["d"]["outcome"], "refused",
                        "{admission}: {payload}: {outcome}"
                    );
                    assert_eq!(outcome["d"]["error"]["outcome"], "notSent");
                    tokio::task::yield_now().await;
                    assert!(
                        tape.writes.lock().unwrap().is_empty(),
                        "{admission}: {payload}"
                    );
                    assert_eq!(account.running.counts(), (0, 0), "{admission}: {payload}");
                    session.close();
                    registry.dispose(&account, Disposal::PageDisposed);
                }
            }
        })
        .await;
}

async fn j6b_raw_action(session: &mut Session, payload: Value, age: u64) {
    let id = action_key();
    let fp =
        crate::order_contract::action_wire_fingerprint("synthetic-main", &id, &payload, 1).unwrap();
    session.handle(&json!({"t":"order.action","d":{"version":1,"accountName":"synthetic-main","intentId":id,"seq":1,"ageMs":age,"fingerprint":fp,"action":payload}}).to_string()).await.unwrap();
}
fn j6b_options(family: &str) -> Value {
    let cases: Vec<Value> =
        serde_json::from_str(include_str!("../tests/data/delegated-full-writes-v1.json")).unwrap();
    cases
        .into_iter()
        .find(|c| c["action"]["op"] == format!("{family}:start"))
        .unwrap()["action"]["data"]
        .clone()
}
async fn j6b_wait_writes(tape: &Tape, count: usize) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while native_request_rows(tape, "create").len() < count {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("native signed placements");
}

async fn j6b_wait_idle(account: &Account) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while account.running.any() || account.running.jobs().1 != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("existing lifecycle retires resident jobs");
}

#[tokio::test]
async fn j6b_chaser_start_and_each_stop_use_the_resident_signed_factory() {
    tokio::task::LocalSet::new()
        .run_until(async {
            for stop in ["chaser:terminate", "chaser:terminateAll", "stopAlgos"] {
                let registry = crate::accounts::tests::registry();
                let tape = Tape::default();
                let account =
                    delegated_account_with_algos(&registry, "A", "bybit", tape.clone(), true);
                let (mut session, mut sent) = joined(registry.clone(), "A", account.clone()).await;
                action(
                    &mut session,
                    json!({"kind":"algo","op":"chaser:start","data":j6b_options("chaser")}),
                    1,
                    false,
                )
                .await;
                assert_eq!(
                    action_frame(&mut sent, "order.actionOutcome").await["d"]["outcome"],
                    "unknown"
                );
                j6b_wait_writes(&tape, 1).await;
                let jobs = account.running.jobs().0;
                assert_eq!(jobs.len(), 1);
                assert_eq!(jobs[0].kind, "chase");
                let payload = match stop {
                    "stopAlgos" => json!({"kind":"stopAlgos"}),
                    "chaser:terminateAll" => json!({"kind":"algo","op":stop,"data":{}}),
                    _ => json!({"kind":"algo","op":stop,"data":jobs[0].id}),
                };
                action(&mut session, payload, 1, false).await;
                let outcome = action_frame(&mut sent, "order.actionOutcome").await;
                assert_eq!(
                    outcome["d"]["outcome"],
                    if stop == "stopAlgos" {
                        "applied"
                    } else {
                        "unknown"
                    },
                    "{stop}: {outcome}"
                );
                j6b_wait_idle(&account).await;
                assert_eq!(
                    native_request_rows(&tape, "create").len(),
                    1,
                    "{stop}: no replacement"
                );
                assert!(
                    account.link.is_none(),
                    "hosted signing has no browser signer"
                );
                session.close();
                registry.dispose(&account, Disposal::PageDisposed);
            }
        })
        .await;
}

#[tokio::test]
async fn j6b_twap_pause_resume_and_stop_preserve_the_existing_job() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = crate::accounts::tests::registry();
            let tape = Tape::default();
            let account = delegated_account_with_algos(&registry, "A", "bybit", tape.clone(), true);
            let (mut session, mut sent) = joined(registry.clone(), "A", account.clone()).await;
            action(
                &mut session,
                json!({"kind":"algo","op":"twap:start","data":j6b_options("twap")}),
                1,
                false,
            )
            .await;
            assert_eq!(
                action_frame(&mut sent, "order.actionOutcome").await["d"]["outcome"],
                "unknown"
            );
            j6b_wait_writes(&tape, 1).await;
            let id = account.running.jobs().0[0].id.clone();
            for (op, parked) in [("twap:pause", true), ("twap:resume", false)] {
                action(
                    &mut session,
                    json!({"kind":"algo","op":op,"data":id}),
                    1,
                    false,
                )
                .await;
                assert_eq!(
                    action_frame(&mut sent, "order.actionOutcome").await["d"]["outcome"],
                    "unknown"
                );
                let jobs = account.running.jobs().0;
                assert_eq!(jobs.len(), 1);
                assert_eq!(jobs[0].id, id);
                assert_eq!(jobs[0].parked, parked, "{op}");
                assert_eq!(
                    native_request_rows(&tape, "create").len(),
                    1,
                    "{op}: no duplicate first slice"
                );
            }
            action(
                &mut session,
                json!({"kind":"algo","op":"twap:stop","data":id}),
                1,
                false,
            )
            .await;
            assert_eq!(
                action_frame(&mut sent, "order.actionOutcome").await["d"]["outcome"],
                "unknown"
            );
            j6b_wait_idle(&account).await;
            action(
                &mut session,
                json!({"kind":"algo","op":"twap:cleanup","data":id}),
                1,
                false,
            )
            .await;
            assert_eq!(
                action_frame(&mut sent, "order.actionOutcome").await["d"]["outcome"],
                "unknown"
            );
            assert_eq!(native_request_rows(&tape, "create").len(), 1);
            assert!(account.link.is_none());
            session.close();
            registry.dispose(&account, Disposal::PageDisposed);
        })
        .await;
}

#[tokio::test]
async fn j6b_restored_twap_stays_paused_until_explicit_resume_and_account_stop() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = crate::accounts::tests::registry();
            let tape = Tape::default();
            let account = delegated_account_with_algos(&registry, "A", "bybit", tape.clone(), true);
            let (mut session, mut sent) = joined(registry.clone(), "A", account.clone()).await;
            let cases: Vec<Value> =
                serde_json::from_str(include_str!("../tests/data/delegated-full-writes-v1.json"))
                    .unwrap();
            let mut restore = cases
                .into_iter()
                .find(|c| c["action"]["op"] == "twap:state")
                .unwrap()["action"]
                .clone();
            for row in restore["data"].as_array_mut().unwrap() {
                row["ownerId"] = account.registry_name().into();
                row["ownerGeneration"] = account.twap_owner.snapshot().generation.into();
            }
            action(&mut session, restore, 1, false).await;
            assert_eq!(
                action_frame(&mut sent, "order.actionOutcome").await["d"]["outcome"],
                "unknown"
            );
            let id = account.running.jobs().0[0].id.clone();
            assert!(account.running.jobs().0[0].parked);
            assert!(tape.writes.lock().unwrap().is_empty());
            action(
                &mut session,
                json!({"kind":"algo","op":"twap:resume","data":id}),
                1,
                false,
            )
            .await;
            assert_eq!(
                action_frame(&mut sent, "order.actionOutcome").await["d"]["outcome"],
                "unknown"
            );
            j6b_wait_writes(&tape, 1).await;
            assert_eq!(account.running.jobs().0[0].id, id);
            assert!(!account.running.jobs().0[0].parked);
            action(&mut session, json!({"kind":"stopAlgos"}), 1, false).await;
            assert_eq!(
                action_frame(&mut sent, "order.actionOutcome").await["d"]["outcome"],
                "applied"
            );
            j6b_wait_idle(&account).await;
            assert_eq!(native_request_rows(&tape, "create").len(), 1);
            session.close();
            registry.dispose(&account, Disposal::PageDisposed);
        })
        .await;
}

#[tokio::test]
async fn j6b_parameter_amendments_remain_unsupported_without_mutating_running_jobs() {
    tokio::task::LocalSet::new().run_until(async {
        for family in ["chaser","twap"] {
            let registry=crate::accounts::tests::registry(); let tape=Tape::default();
            let account=delegated_account_with_algos(&registry,"A","bybit",tape.clone(),true);
            let (mut session,mut sent)=joined(registry.clone(),"A",account.clone()).await;
            let mut options=j6b_options(family);
            action(&mut session,json!({"kind":"algo","op":format!("{family}:start"),"data":options}),1,false).await;
            assert_eq!(action_frame(&mut sent,"order.actionOutcome").await["d"]["outcome"],"unknown");
            j6b_wait_writes(&tape,1).await;
            let id=account.running.jobs().0[0].id.clone(); options["size"]=0.006.into();
            j6b_raw_action(&mut session,json!({"kind":"algo","op":format!("{family}:amend"),"data":{"id":id,"options":options}}),0).await;
            let outcome=action_frame(&mut sent,"order.actionOutcome").await;
            assert_eq!(outcome["d"]["outcome"],"unsupported","{family}: {outcome}");
            assert_eq!(outcome["d"]["error"]["outcome"],"unsupported");
            assert_eq!(outcome["d"]["result"],Value::Null);
            assert_eq!(account.running.jobs().0[0].id,id);
            assert_eq!(native_request_rows(&tape,"create").len(),1);
            session.close(); registry.dispose(&account,Disposal::PageDisposed);
        }
    }).await;
}

#[tokio::test]
async fn j6b_duplicate_algo_fields_are_typed_unsupported_before_ack_or_native_io() {
    tokio::task::LocalSet::new().run_until(async {
        for family in ["chaser","twap"] {
            for duplicate in ["size", "object", "array"] {
                let registry=crate::accounts::tests::registry(); let tape=Tape::default();
                let account=delegated_account_with_algos(&registry,"A","bybit",tape.clone(),true);
                let (mut session,mut sent)=joined(registry.clone(),"A",account.clone()).await;
                let id=action_key();
                let mut payload=json!({"kind":"algo","op":format!("{family}:start"),"data":j6b_options(family)});
                if duplicate=="object" && family=="chaser" {
                    payload["data"]["terminate"]=json!({"type":"price","value":51000});
                }
                if duplicate=="array" {
                    let cases: Vec<Value>=serde_json::from_str(include_str!("../tests/data/delegated-full-writes-v1.json")).unwrap();
                    payload=cases.into_iter().find(|c| c["action"]["op"]=="twap:state").unwrap()["action"].clone();
                }
                let fp=crate::order_contract::action_wire_fingerprint("synthetic-main",&id,&payload,1).unwrap();
                let wire=json!({"t":"order.action","d":{"version":1,"accountName":"synthetic-main","intentId":id,"seq":1,"ageMs":0,"fingerprint":fp,"action":payload}}).to_string();
                let wire=match duplicate {
                    "object" if family=="twap"=>wire.replacen("\"activeMarket\":","\"activeMarket\":{\"future\":true},\"activeMarket\":",1),
                    "object"=>wire.replacen("\"terminate\":","\"terminate\":{\"future\":true},\"terminate\":",1),
                    _=>wire.replacen("\"size\":","\"size\":{},\"size\":",1),
                };
                assert!(crate::order_actions::decode_request(&wire).is_err(),"{family}/{duplicate}: ambiguous raw schema accepted");
                session.handle(&wire).await.unwrap();
                let replies: Vec<Value>=std::iter::from_fn(||sent.try_recv().ok()).map(|s|serde_json::from_str(&s).unwrap()).collect();
                let outcome=replies.iter().find(|v|v["t"]=="order.actionOutcome").unwrap_or_else(||panic!("{family}/{duplicate}: missing typed unsupported: {replies:?}"));
                assert_eq!(outcome["d"]["intentId"],id);
                assert_eq!(outcome["d"]["outcome"],"unsupported");
                assert_eq!(outcome["d"]["error"]["outcome"],"unsupported");
                assert!(replies.iter().all(|v|v["t"]!="order.actionAck"||v["d"]["received"]!=true));
                assert!(tape.writes.lock().unwrap().is_empty()); assert!(account.running.jobs().0.is_empty());
                session.close(); registry.dispose(&account,Disposal::PageDisposed);
            }
        }
    }).await;
}

#[tokio::test]
async fn typed_twap_start_keeps_connection_labels_on_a_shared_identity() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let cases: Vec<Value> =
                serde_json::from_str(include_str!("../tests/data/delegated-full-writes-v1.json"))
                    .unwrap();
            let start = cases
                .iter()
                .find(|case| case["action"]["op"] == "twap:start")
                .unwrap()["action"]
                .clone();
            for label in ["synthetic-main", "phone-label"] {
                let registry = crate::accounts::tests::registry();
                let tape = Tape::default();
                let account =
                    delegated_account_with_algos(&registry, "A", "bybit", tape.clone(), true);
                let (mut session, mut sent) = joined(registry.clone(), "A", account.clone()).await;
                let instance = (label != account.name).then_some("phone-registration");
                if instance.is_some() {
                    let out = session
                        .out
                        .account(label)
                        .with_account_label(label)
                        .with_instance_id(instance);
                    account.hold_registration(
                        session.socket,
                        out.outbox(),
                        None,
                        label,
                        crate::envelope::AccountSigningMode::Delegated,
                    );
                    // Preserve this fixture's existing DELEGATED account admission.
                    session
                        .join(
                            account.clone(),
                            out,
                            envelope::AccountSigningMode::Delegated,
                            Preferences::default(),
                        )
                        .await;
                    assert!(Arc::ptr_eq(
                        &account,
                        &registry.held("A", label, session.socket).unwrap()
                    ));
                }
                let mut payload = start.clone();
                payload["data"]["accountName"] = label.into();
                let id = action_key();
                let fingerprint =
                    crate::order_contract::action_fingerprint(label, &id, &payload, 1).unwrap();
                session
                    .handle(
                        &json!({"t":"order.action","d":{"version":1,
                        "accountName":label,"instanceId":instance,"intentId":id,
                        "seq":1,"ageMs":0,"fingerprint":fingerprint,"action":payload}})
                        .to_string(),
                    )
                    .await
                    .unwrap();
                let ack = action_frame(&mut sent, "order.actionAck").await;
                assert_eq!(ack["d"]["received"], true);
                assert_eq!(ack["d"]["accountName"], label);
                assert_eq!(ack["d"]["instanceId"].as_str(), instance);
                let outcome = action_frame(&mut sent, "order.actionOutcome").await;
                assert_eq!(outcome["d"]["outcome"], "unknown");
                assert_eq!(outcome["d"]["accountName"], label);
                assert_eq!(outcome["d"]["instanceId"].as_str(), instance);
                tokio::time::timeout(Duration::from_secs(3), async {
                    while !tape.writes.lock().unwrap().iter().any(|op| op == "create") {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap_or_else(|_| {
                    panic!("typed TWAP through {label} must place on its identity")
                });
                assert!(registry.held("B", label, session.socket).is_none());
                session.close();
                registry.dispose(&account, Disposal::PageDisposed);
            }
        })
        .await;
}

#[tokio::test]
async fn typed_algo_admission_keeps_the_initiating_socket_token_expiry() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let cases: Vec<Value> =
                serde_json::from_str(include_str!("../tests/data/delegated-full-writes-v1.json"))
                    .unwrap();
            for op in ["chaser:start", "twap:start"] {
                for expired in [false, true] {
                    let registry = crate::accounts::tests::registry();
                    let tape = Tape::default();
                    let (account, inbox) =
                        delegated_account_with_algo_inbox(&registry, "A", "bybit", tape.clone());
                    let (mut session, mut sent) =
                        joined(registry.clone(), "A", account.clone()).await;
                    let (keeper, _kept, _) = Out::channel(256);
                    account.hold_registration(
                        9999,
                        keeper.outbox(),
                        Some(("valid-keeper".into(), crate::accounts::now_ms() + 60_000)),
                        "synthetic-main",
                        crate::envelope::AccountSigningMode::Delegated,
                    );
                    let expires = crate::accounts::now_ms() + if expired { 500 } else { 60_000 };
                    session.identity.token = Some(("initiating-token".into(), expires));
                    let payload = cases
                        .iter()
                        .find(|case| case["action"]["op"] == op)
                        .unwrap()["action"]
                        .clone();
                    let capture = crate::state::log_capture::capture();
                    action(&mut session, payload, 1, false).await;
                    assert_eq!(
                        action_frame(&mut sent, "order.actionAck").await["d"]["received"],
                        true
                    );
                    // The actor does not consume its inbox until after this deferral.
                    tokio::time::sleep(Duration::from_millis(650)).await;
                    assert_eq!(session.token_expired(), expired);
                    assert!(session.account_out("synthetic-main").action_active());
                    assert!(account.running.io_allowed());
                    let account =
                        testing::run_algos(account, SignerLink::new(0, Arc::new(|_| false)), inbox);
                    let outcome = action_frame(&mut sent, "order.actionOutcome").await;
                    if !expired {
                        tokio::time::timeout(Duration::from_secs(3), async {
                            while tape.writes.lock().unwrap().is_empty() {
                                tokio::task::yield_now().await;
                            }
                        })
                        .await
                        .expect("valid token must admit the native job and write");
                    }
                    let writes = tape.writes.lock().unwrap().clone();
                    let jobs = account.running.jobs().0;
                    let audits = actor_refusal_audits(capture.finish(), "algo");
                    assert_eq!(
                        audits.len(),
                        usize::from(expired),
                        "{op}: queued expiry audit missing"
                    );
                    if expired {
                        assert_eq!(audits[0]["reason_class"], "auth_expired");
                    }
                    session.close();
                    registry.dispose(&account, Disposal::PageDisposed);
                    if expired {
                        assert!(
                            writes.is_empty(),
                            "{op}: expired queued admission wrote {writes:?}"
                        );
                        assert!(
                            jobs.is_empty(),
                            "{op}: expired queued admission created {jobs:?}"
                        );
                        assert_eq!(outcome["d"]["outcome"], "refused", "{outcome}");
                        assert!(
                            outcome["d"]["error"]["message"]
                                .as_str()
                                .unwrap()
                                .contains("expired"),
                            "{outcome}"
                        );
                    } else {
                        assert!(
                            !jobs.is_empty(),
                            "{op}: positive control did not create a job"
                        );
                        assert_eq!(outcome["d"]["outcome"], "unknown");
                    }
                }
            }
        })
        .await;
}

#[tokio::test]
async fn typed_exec_continuations_keep_socket_expiry_without_expiring_accepted_jobs() {
    tokio::task::LocalSet::new().run_until(async {
        for command in ["chase buy $100", "twap buy $1000 into 2 over 1"] {
            for control in ["expired", "valid", "accepted-job"] {
                let registry = crate::accounts::tests::registry();
                let tape = Tape::default();
                let account = delegated_account_with_algos(&registry, "A", "bybit", tape.clone(), true);
                let (mut session, mut sent) = joined(registry.clone(), "A", account.clone()).await;
                let (keeper, _kept, _) = Out::channel(256);
                account.hold_registration(9999, keeper.outbox(), Some(("valid-keeper".into(), crate::accounts::now_ms() + 60_000)), "synthetic-main", crate::envelope::AccountSigningMode::Delegated);
                session.identity.token = Some(("initiating-token".into(), crate::accounts::now_ms() + if control == "valid" { 60_000 } else { 500 }));
                let delay = if control == "expired" { 800 } else { 50 };
                let payload = json!({"kind":"algo","op":"exec","data":{"command":format!("sleep {delay}ms; {command}"),"symbol":"BTCUSDT"}});
                action(&mut session, payload, 1, false).await;
                let outcome = action_frame(&mut sent, "order.actionOutcome").await;
                assert_eq!(outcome["d"]["outcome"], "unknown");
                assert!(account.running.jobs().1 > 0, "EXEC must enter its sleep deferral");
                assert!(tape.writes.lock().unwrap().is_empty());
                tokio::time::sleep(Duration::from_millis(1_100)).await;
                assert_eq!(session.token_expired(), control != "valid");
                assert!(session.account_out("synthetic-main").action_active());
                assert!(account.running.io_allowed(), "the valid holder keeps account IO live");
                let writes = tape.writes.lock().unwrap().clone();
                let jobs = account.running.jobs().0;
                session.close();
                registry.dispose(&account, Disposal::PageDisposed);
                if control == "expired" {
                    assert!(writes.is_empty(), "{command}: expired EXEC continuation wrote {writes:?}");
                    assert!(jobs.is_empty(), "{command}: expired EXEC continuation created {jobs:?}");
                } else {
                    assert!(!writes.is_empty(), "{control} {command}: positive control did not write");
                    assert!(!jobs.is_empty(), "{control} {command}: accepted jobs keep account lifetime");
                }
            }
        }
    }).await;
}

async fn duplicate_order_payload_is_unsupported(mutation: &str) {
    tokio::task::LocalSet::new().run_until(async {
        for unique in [true, false] {
            let registry = crate::accounts::tests::registry();
            let tape = Tape::default();
            let account = delegated_account_with_algos(&registry, "A", "bybit", tape.clone(), true);
            let (mut session, mut sent) = joined(registry.clone(), "A", account.clone()).await;
            let mut order = json!({"symbol":"BTCUSDT","type":"limit","side":"buy","amount":0.001,"price":50000});
            let payload = if mutation == "reduceOnly" {
                order["side"] = "sell".into();
                order["reduceOnly"] = true.into();
                json!({"kind":"close","order":order})
            } else {
                if matches!(mutation, "bybitBbo" | "level") {
                    order.as_object_mut().unwrap().remove("price");
                    order["bybitBbo"] = json!({"sideType":"Queue","level":1});
                }
                json!({"kind":"place","orders":[order]})
            };
            let id = action_key();
            let fingerprint = crate::order_contract::action_wire_fingerprint("synthetic-main", &id, &payload, 1).unwrap();
            let wire = json!({"t":"order.action","d":{"version":1,"accountName":"synthetic-main",
                "intentId":id,"seq":1,"ageMs":0,"fingerprint":fingerprint,"action":payload}}).to_string();
            let wire = if unique { wire } else {
                let (field, duplicate) = match mutation {
                    "price" => ("\"price\":", "\"price\":0,\"price\":"),
                    "reduceOnly" => ("\"reduceOnly\":", "\"reduceOnly\":false,\"reduceOnly\":"),
                    "bybitBbo" => ("\"bybitBbo\":", "\"bybitBbo\":{\"future\":true},\"bybitBbo\":"),
                    "level" => ("\"level\":", "\"level\":0,\"level\":"),
                    _ => unreachable!(),
                };
                assert!(wire.contains(field));
                wire.replacen(field, duplicate, 1)
            };
            session.handle(&wire).await.unwrap();
            let mut replies = Vec::new();
            let outcome = tokio::time::timeout(Duration::from_secs(5), async {
                while let Some(text) = sent.recv().await {
                    let frame: Value = serde_json::from_str(&text).unwrap();
                    replies.push(frame.clone());
                    if frame["t"] == "order.actionOutcome" { return frame; }
                }
                panic!("missing placement/close outcome");
            }).await.expect("bounded placement/close outcome");
            let writes = tape.writes.lock().unwrap().clone();
            let jobs = account.running.jobs();
            session.close();
            registry.dispose(&account, Disposal::PageDisposed);
            assert_eq!(outcome["d"]["intentId"], id);
            assert_eq!(outcome["d"]["version"], 1);
            if unique {
                assert_eq!(outcome["d"]["outcome"], "applied", "{mutation}: {outcome}");
                assert_eq!(writes, vec!["create"], "{mutation}: unique-key control must sign and send");
                assert!(replies.iter().any(|frame| frame["t"] == "order.actionAck" && frame["d"]["received"] == true));
            } else {
                assert_eq!(outcome["d"]["outcome"], "unsupported", "{mutation}: {outcome}, writes={writes:?}, replies={replies:?}");
                assert_eq!(outcome["d"]["error"]["outcome"], "unsupported");
                assert!(outcome["d"]["result"].is_null());
                assert!(replies.iter().all(|frame| frame["t"] != "order.actionAck"));
                assert!(writes.is_empty(), "{mutation}: duplicate payload wrote {writes:?}");
                assert!(jobs.0.is_empty() && jobs.1 == 0, "{mutation}: duplicate payload admitted native work");
            }
        }
    }).await;
}

#[tokio::test]
async fn typed_place_rejects_duplicate_price_without_ack_job_or_write() {
    duplicate_order_payload_is_unsupported("price").await;
}

#[tokio::test]
async fn typed_close_rejects_duplicate_reduce_only_without_ack_job_or_write() {
    duplicate_order_payload_is_unsupported("reduceOnly").await;
}

#[tokio::test]
async fn typed_place_rejects_shadowed_bbo_without_ack_job_or_write() {
    duplicate_order_payload_is_unsupported("bybitBbo").await;
}

#[tokio::test]
async fn typed_place_rejects_duplicate_bbo_level_without_ack_job_or_write() {
    duplicate_order_payload_is_unsupported("level").await;
}

#[tokio::test]
async fn delegated_bybit_reduce_only_sell_limit_price_amend_reaches_native_once() {
    tokio::task::LocalSet::new().run_until(async {
        let registry = crate::accounts::tests::registry();
        let tape = Tape { closing_limit: true, ..Default::default() };
        let account = delegated_account(&registry, "A", "bybit", tape.clone());
        let (mut session, mut sent) = joined(registry.clone(), "A", account.clone()).await;
        let payload = json!({"kind":"amend","order":{"id":"resting-order","symbol":"BTCUSDT"},"update":{"price":51000}});
        action(&mut session, payload, 1, false).await;
        let result = action_frame(&mut sent, "order.actionOutcome").await;
        assert_eq!(result["d"]["outcome"], "applied", "{result}");
        assert_eq!(*tape.writes.lock().unwrap(), vec!["amend"]);
        let requests = native_request_rows(&tape, "amend");
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0]["orderId"], "resting-order");
        assert_eq!(requests[0]["price"], "51000");
        assert!(requests[0].get("qty").is_none());
        assert!(requests[0].get("orderLinkId").is_none());
        session.close(); registry.dispose(&account, Disposal::PageDisposed);
    }).await;
}

#[tokio::test]
async fn delegated_predispatch_refusals_have_closed_bounded_audit_lines() {
    tokio::task::LocalSet::new().run_until(async {
        for case in ["version", "fingerprint", "schema", "binding", "admission", "expiry"] {
            let registry = crate::accounts::tests::registry();
            let tape = Tape { closing_limit: true, ..Default::default() };
            let account = delegated_account(&registry, "A", "bybit", tape.clone());
            let (mut session, mut sent) = joined(registry.clone(), "A", account.clone()).await;
            let mut payload = json!({"kind":"amend","order":{"id":"resting-order","symbol":"BTCUSDT"},"update":{"price":51000}});
            if case == "schema" { payload["order"]["type"] = "limit".into(); }
            if case == "admission" { session.order_frames_enabled = false; }
            let id = if case == "expiry" { { let hex = format!("{:012x}", crate::accounts::now_ms() - 10_001); format!("{}-{}-7101-8101-010101010101", &hex[..8], &hex[8..]) } } else { action_key() };
            let fp = crate::order_contract::action_wire_fingerprint("synthetic-main", &id, &payload, 1).unwrap();
            let capture = crate::state::log_capture::capture();
            session.handle(&json!({"t":"order.action","d":{"version":if case=="version"{2}else{1},
                "accountName":"synthetic-main","instanceId":if case=="binding"{Some("foreign")}else{None},
                "intentId":id,"seq":1,"ageMs":0,"fingerprint":if case=="fingerprint"{"0".repeat(64)}else{fp},"action":payload}}).to_string()).await.unwrap();
            let lines: Vec<_> = capture.finish().into_iter().filter(|line|line.contains("order.pre_dispatch_refused")).collect();
            let result = action_frame(&mut sent, "order.actionOutcome").await;
            assert_eq!(result["d"]["outcome"], if case == "schema" { "unsupported" } else { "refused" });
            assert!(tape.writes.lock().unwrap().is_empty());
            assert_eq!(lines.len(), 1, "{case}: missing bounded pre-dispatch audit");
            assert!(lines[0].len() < 512);
            let outer: Value = serde_json::from_str(&lines[0]).unwrap();
            assert_eq!(outer["level"], "info");
            let fields: Value = serde_json::from_str(outer["msg"].as_str().unwrap()).unwrap();
            let reason = match case {
                "version" => "unsupported_version",
                "fingerprint" => "fingerprint_mismatch",
                "schema" => "invalid_amendment",
                "binding" => "registration_mismatch",
                "admission" => "runtime_disabled",
                "expiry" => "expired_intent",
                _ => unreachable!(),
            };
            assert_eq!(fields, json!({"event":"order.pre_dispatch_refused","venue":"bybit","op":"amend","reason_class":reason}));
            assert!(!lines[0].contains("resting-order") && !lines[0].contains("synthetic-main") && !lines[0].contains(&id));
            session.close(); registry.dispose(&account, Disposal::PageDisposed);
        }
    }).await;
}

#[tokio::test]
async fn expired_queue_cancellations_and_oversized_orders_keep_errors_and_emit_audit() {
    tokio::task::LocalSet::new().run_until(async {
        for kind in ["order.cancelQueued", "order.actionCancelQueued", "order.action", "order.submit"] {
            let registry = crate::accounts::tests::registry();
            let tape = Tape::default();
            let account = delegated_account(&registry, "A", "bybit", tape.clone());
            let (mut session, mut sent) = joined(registry.clone(), "A", account.clone()).await;
            while sent.try_recv().is_ok() {}
            session.identity.token = Some(("synthetic-expired".into(), crate::accounts::now_ms()));
            let mut data = json!({"version":1,"accountName":"synthetic-main","intentId":action_key(),"seq":1,"fingerprint":"0".repeat(64)});
            if kind == "order.cancelQueued" { data.as_object_mut().unwrap().remove("version"); }
            if kind == "order.action" {
                data["ageMs"] = json!(0);
                data["action"] = json!({"kind":"cancelAll","padding":"x".repeat(crate::order_contract::SUBMIT_MAX)});
            }
            if kind == "order.submit" {
                data.as_object_mut().unwrap().remove("version");
                data["ageMs"] = json!(0);
                data["params"] = json!({"padding":"x".repeat(crate::order_contract::SUBMIT_MAX)});
            }
            let capture = crate::state::log_capture::capture();
            session.handle(&json!({"t":kind,"d":data}).to_string()).await.unwrap();
            let lines: Vec<_> = capture.finish().into_iter().filter(|line|line.contains("order.pre_dispatch_refused")).collect();
            let frames: Vec<Value> = std::iter::from_fn(||sent.try_recv().ok()).map(|line|serde_json::from_str(&line).unwrap()).collect();
            assert!(frames.iter().any(|frame|frame["t"]=="msg" && frame["d"]["op"]=="error" && frame["d"]["data"][0]==crate::auth::TOKEN_EXPIRED), "{kind}: {frames:?}");
            assert!(frames.iter().all(|frame|!frame["t"].as_str().unwrap_or("").starts_with("order.")), "expiry fallback must not fabricate a business receipt");
            assert!(tape.writes.lock().unwrap().is_empty());
            assert!(account.running.io_allowed());
            assert!(registry.holds(&account, session.socket));
            assert_eq!(lines.len(), 1, "{kind}: expiry fallback needs one audit line");
            let outer: Value = serde_json::from_str(&lines[0]).unwrap();
            let fields: Value = serde_json::from_str(outer["msg"].as_str().unwrap()).unwrap();
            assert_eq!(fields["reason_class"], "auth_expired");
            assert_eq!(fields["op"], kind);
            session.close(); registry.dispose(&account, Disposal::PageDisposed);
        }
    }).await;
}

#[tokio::test]
async fn legacy_order_command_guards_without_typed_receipts_have_audit() {
    tokio::task::LocalSet::new().run_until(async {
        for (case, reason) in [("lease", "lease_fenced"), ("capacity", "capacity"), ("command_id", "command_ids_exhausted")] {
            let registry = Arc::new(Registry::new(crate::threads::EngineThreads::start(1).unwrap(), Duration::from_millis(1), Duration::from_secs(60)).with_router_lease(crate::router_lease::Config { enforce: true, box_id: Some("test-box".into()), ..Default::default() }));
            let grant = |owner_epoch| {
                let now = crate::accounts::now_ms();
                registry.router_leases.accept(&crate::router_lease::Heartbeat {
                    r#box: "test-box".into(), issued_at: now,
                    users: vec![crate::router_lease::Assertion { user_id: "A".into(), owner_epoch, sequence: 1, not_after: now + 45_000 }],
                }).unwrap();
            };
            grant(1);
            let tape = Tape::default();
            let account = delegated_account(&registry, "A", "bybit", tape.clone());
            let (mut session, mut sent) = joined(registry.clone(), "A", account.clone()).await;
            let _held = if case == "capacity" {
                Some(account.reads.clone().acquire_many_owned(account.reads.available_permits() as u32).await.unwrap())
            } else { None };
            if case == "lease" { grant(2); assert!(!account.running.io_allowed()); }
            if case == "command_id" { session.joined.get_mut("synthetic-main").unwrap().next_command = u32::MAX; }
            let capture = crate::state::log_capture::capture();
            session.send_command("synthetic-main", &json!("legacy-amend"), "updateOrder", &None,
                json!({"op":"amendOrder","id":"resting-order","price":51000}), methods::Reply::OrderIds, case == "capacity", None);
            let lines: Vec<_> = capture.finish().into_iter().filter(|line|line.contains("order.pre_dispatch_refused")).collect();
            let outcome = reply(&mut sent, "legacy-amend").await;
            assert_eq!(outcome["success"], false);
            if case == "lease" { assert_eq!(outcome["result"]["outcome"], "notSent"); }
            else { assert!(outcome["result"].get("outcome").is_none(), "do not invent a proof for the existing generic reply"); }
            assert!(tape.writes.lock().unwrap().is_empty());
            assert_eq!(lines.len(), 1, "{case}: legacy pre-dispatch refusal needs an audit line");
            let outer: Value = serde_json::from_str(&lines[0]).unwrap();
            let fields: Value = serde_json::from_str(outer["msg"].as_str().unwrap()).unwrap();
            assert_eq!(fields, json!({"event":"order.pre_dispatch_refused","reason_class":reason,"venue":"bybit","op":"updateOrder"}));
            session.close(); registry.dispose(&account, Disposal::PageDisposed);
        }
    }).await;
}

#[tokio::test]
async fn delegated_price_amend_tolerates_small_clock_skew_without_extending_expiry() {
    tokio::task::LocalSet::new().run_until(async {
        for (offset, expected) in [(0_i64, "applied"), (500, "applied"), (60_000, "refused"), (-10_001, "refused")] {
            let registry = crate::accounts::tests::registry();
            let tape = Tape::default();
            let account = delegated_account(&registry, "A", "bybit", tape.clone());
            let (mut session, mut sent) = joined(registry.clone(), "A", account.clone()).await;
            let now = crate::accounts::now_ms();
            let created = now.checked_add_signed(offset).unwrap();
            let hex = format!("{created:012x}");
            let id = format!("{}-{}-7101-8101-010101010101", &hex[..8], &hex[8..]);
            let payload = json!({"kind":"amend","order":{"id":"resting-order","symbol":"BTCUSDT"},"update":{"price":51000}});
            let fingerprint = crate::order_contract::action_wire_fingerprint("synthetic-main", &id, &payload, 1).unwrap();
            session.handle(&json!({"t":"order.action","d":{"version":1,"accountName":"synthetic-main",
                "intentId":id,"seq":1,"ageMs":0,"fingerprint":fingerprint,"action":payload}}).to_string()).await.unwrap();
            let outcome = action_frame(&mut sent, "order.actionOutcome").await;
            let writes = tape.writes.lock().unwrap().clone();
            session.close(); registry.dispose(&account, Disposal::PageDisposed);
            assert_eq!(outcome["d"]["intentId"], id);
            assert_eq!(outcome["d"]["outcome"], expected, "offset={offset}: {outcome}");
            if expected == "applied" {
                assert_eq!(writes, vec!["amend"]);
                let rows = native_request_rows(&tape, "amend");
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0]["orderId"], "resting-order");
                assert_eq!(rows[0]["price"], "51000");
                assert!(rows[0].get("qty").is_none());
                assert!(rows[0].get("orderLinkId").is_none());
            } else {
                assert!(writes.is_empty());
                assert_eq!(outcome["d"]["error"]["outcome"], "notSent");
                assert_eq!(outcome["d"]["error"]["message"], if offset > 0 {"not sent: invalid key time"} else {"not sent: expired"});
            }
        }
    }).await;
}

fn actor_refusal_audits(lines: Vec<String>, op: &str) -> Vec<Value> {
    bounded_refusal_audits(lines, op, "order.pre_dispatch_refused")
}

fn grouped_refusal_audits(lines: Vec<String>, op: &str) -> Vec<Value> {
    assert!(
        lines
            .iter()
            .all(|line| !line.contains("order.pre_dispatch_refused")),
        "one grouped leg cannot claim whole-action pre-dispatch: {lines:?}"
    );
    bounded_refusal_audits(lines, op, "order.leg_pre_dispatch_refused")
}

fn bounded_refusal_audits(lines: Vec<String>, op: &str, event: &str) -> Vec<Value> {
    lines
        .into_iter()
        .filter(|line| line.contains(event))
        .map(|line| {
            assert!(line.len() < 512);
            let outer: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(outer["level"], "info");
            let fields: Value = serde_json::from_str(outer["msg"].as_str().unwrap()).unwrap();
            assert_eq!(fields.as_object().unwrap().len(), 4);
            assert_eq!(fields["event"], event);
            assert_eq!(fields["venue"], "bybit");
            assert_eq!(fields["op"], op);
            fields
        })
        .collect()
}

#[tokio::test]
async fn queued_actor_io_refusals_keep_existing_receipts_and_emit_bounded_audit() {
    tokio::task::LocalSet::new().run_until(async {
        for (kind, stage) in [("nuke", "pre_actor"), ("nuke", "actor"), ("algo", "actor")] {
            let registry = Arc::new(Registry::new(crate::threads::EngineThreads::start(1).unwrap(), Duration::from_millis(1), Duration::from_secs(60))
                .with_router_lease(crate::router_lease::Config { enforce: true, box_id: Some("test-box".into()), ..Default::default() }));
            let grant = |owner_epoch| {
                let now = crate::accounts::now_ms();
                registry.router_leases.accept(&crate::router_lease::Heartbeat {
                    r#box: "test-box".into(), issued_at: now,
                    users: vec![crate::router_lease::Assertion { user_id: "A".into(), owner_epoch, sequence: 1, not_after: now + 45_000 }],
                }).unwrap();
            };
            grant(1);
            let tape = Tape::default();
            let (account, mut inbox) = delegated_account_with_algo_inbox(&registry, "A", "bybit", tape.clone());
            let (mut session, mut sent) = joined(registry.clone(), "A", account.clone()).await;
            let payload = if kind == "nuke" { json!({"kind":"nuke"}) } else {
                json!({"kind":"algo","op":"exec","data":{"command":"buy $100","symbol":"BTCUSDT"}})
            };
            action(&mut session, payload, 1, false).await;
            assert_eq!(action_frame(&mut sent, "order.actionAck").await["d"]["received"], true);
            if stage == "actor" {
                // Observe the genuine Session handoff before fencing the lease.
                // Requeue it unchanged; the actor still has not started.
                let input = tokio::time::timeout(Duration::from_secs(3), async {
                    loop {
                        let input = inbox.recv().await.expect("live actor inbox");
                        if matches!(&input, crate::algos::AlgoInput::Nuke { action: Some(_), .. }
                            | crate::algos::AlgoInput::Op { action: Some(_), .. }) { break input; }
                    }
                }).await.expect("Session must hand off before the actor IO fence");
                assert!(account.algos.as_ref().unwrap().send(input).is_ok());
            }
            grant(2);
            assert!(!account.running.io_allowed());
            assert!(session.account_out("synthetic-main").action_active());
            let capture = crate::state::log_capture::capture();
            let account = testing::run_algos(account, SignerLink::new(0, Arc::new(|_| false)), inbox);
            let outcome = action_frame(&mut sent, "order.actionOutcome").await;
            assert_eq!(outcome["d"]["outcome"], if kind == "nuke" {"refused"} else {"unknown"});
            if stage == "pre_actor" {
                assert_eq!(outcome["d"]["error"]["message"], "This action couldn’t start because the account connection changed");
            }
            assert_eq!(outcome["d"]["error"]["outcome"], if kind == "nuke" {"notSent"} else {"unknown"});
            assert!(tape.writes.lock().unwrap().is_empty());
            let audits = actor_refusal_audits(capture.finish(), kind);
            assert_eq!(audits.len(), 1, "{kind}/{stage}: IO refusal needs one line");
            assert_eq!(audits[0]["reason_class"], "io_fenced");
            session.close(); registry.dispose(&account, Disposal::PageDisposed);
        }
    }).await;
}

#[tokio::test]
async fn nuke_post_store_lease_fence_audits_io_without_changing_receipt() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let registry = Arc::new(
                Registry::new(
                    crate::threads::EngineThreads::start(1).unwrap(),
                    Duration::from_millis(1),
                    Duration::from_secs(60),
                )
                .with_router_lease(crate::router_lease::Config {
                    enforce: true,
                    box_id: Some("test-box".into()),
                    ..Default::default()
                }),
            );
            let grant = |owner_epoch| {
                let now = crate::accounts::now_ms();
                registry
                    .router_leases
                    .accept(&crate::router_lease::Heartbeat {
                        r#box: "test-box".into(),
                        issued_at: now,
                        users: vec![crate::router_lease::Assertion {
                            user_id: "A".into(),
                            owner_epoch,
                            sequence: 1,
                            not_after: now + 45_000,
                        }],
                    })
                    .unwrap();
            };
            grant(1);
            let tape = Tape::default();
            let (account, inbox) =
                delegated_account_with_algo_inbox(&registry, "A", "bybit", tape.clone());
            let (mut session, mut sent) = joined(registry.clone(), "A", account.clone()).await;
            let (after_read, resume) = account.running.pause_next_nuke_after_read();
            let account =
                testing::run_algos(account, SignerLink::new(0, Arc::new(|_| false)), inbox);
            let capture = crate::state::log_capture::capture();
            action(&mut session, json!({"kind":"nuke"}), 1, false).await;
            assert_eq!(
                action_frame(&mut sent, "order.actionAck").await["d"]["received"],
                true
            );
            tokio::time::timeout(Duration::from_secs(3), after_read)
                .await
                .unwrap()
                .unwrap();
            assert!(account.running.io_allowed());
            assert!(session.account_out("synthetic-main").action_active());
            assert!(!session.token_expired());
            grant(2);
            assert!(!account.running.io_allowed());
            assert!(
                session.account_out("synthetic-main").action_active(),
                "lease fencing does not retire registration"
            );
            resume.send(()).unwrap();
            let outcome = action_frame(&mut sent, "order.actionOutcome").await;
            assert_eq!(outcome["d"]["outcome"], "refused");
            assert_eq!(outcome["d"]["error"]["outcome"], "notSent");
            assert_eq!(
                outcome["d"]["error"]["message"],
                "This action couldn’t start because the account connection changed"
            );
            assert!(tape.writes.lock().unwrap().is_empty());
            let audits = actor_refusal_audits(capture.finish(), "nuke");
            assert_eq!(audits.len(), 1);
            assert_eq!(
                audits[0]["reason_class"], "io_fenced",
                "post-store lease refusal must not claim registration retirement"
            );
            session.close();
            registry.dispose(&account, Disposal::PageDisposed);
        })
        .await;
}
