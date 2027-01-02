use super::super::delegated_retention_tests::{resident_with_identity, resident_with_venue};
use super::*;
use crate::algos::AlgoInput;
use crate::user_automations::Told;
use safe_cex_engine::Store;
use safe_cex_engine::model::{Order, OrderType, Position};
use serde_json::from_value;

const MINUTE: Duration = Duration::from_secs(60);

fn box_with_sleep(on: bool) -> Registry {
    super::super::tests::registry_value().with_sleep(on)
}

type Inbox = mpsc::UnboundedReceiver<AlgoInput>;

/// An account with nothing to do whose one client, 7, is still connected.
fn idle_account(registry: &Registry, user: &str) -> (Arc<Account>, Inbox) {
    let (account, inbox) = resident_with_identity(registry, user, Some("synthetic-key"));
    nothing_to_do(registry, &account);
    (account, inbox)
}

fn nothing_to_do(registry: &Registry, account: &Account) {
    let user = &account.user;
    account
        .running
        .report_auto_stop(1, &json!({"enabled": false}));
    registry
        .user_automations
        .heard(user, Told::parse(r#"{"present":false,"revision":1}"#));
    // The fixture holds an open position, which alone is no job.
    registry
        .fill_notices
        .heard(user, false, Duration::from_secs(48 * 60 * 60));
}

fn ended(inbox: &mut Inbox) -> Option<String> {
    std::iter::from_fn(|| inbox.try_recv().ok()).find_map(|input| match input {
        AlgoInput::Dispose { reason, .. } => Some(reason),
        _ => None,
    })
}

fn chase() -> safe_cex_chaser::ActiveChaser {
    from_value(
        json!({"id": "c", "symbol": "BTCUSDT", "side": "buy", "size": 1.0, "attempts": 0,
        "maxAttempts": 10.0, "isStopped": false, "stopReason": "", "currentOrderIds": []}),
    )
    .unwrap()
}

async fn run<F: std::future::Future<Output = ()>>(test: impl FnOnce() -> F) {
    tokio::task::LocalSet::new().run_until(test()).await;
}

#[tokio::test(start_paused = true)]
async fn an_account_without_a_job_ends_quietly_ten_minutes_after_its_last_client() {
    run(async || {
        let registry = Arc::new(box_with_sleep(true));
        let (account, mut inbox) = idle_account(&registry, "A");
        let provider = account.delegated().unwrap().provider();
        let key = safe_cex_engine::signing::KeyRef("primary.signing".into());
        let signs = || {
            provider.can_sign(&key, safe_cex_engine::signing::Algorithm::HmacSha256)
                == safe_cex_engine::signing::Capability::Supported
        };
        tokio::time::sleep(30 * MINUTE).await;
        assert_eq!(registry.account_count(), 1, "a client is connected");
        registry.park("resume".into(), "A", vec![(account.clone(), 7)]);
        tokio::time::sleep(10 * MINUTE - Duration::from_secs(1)).await;
        assert!(signs() && registry.account_count() == 1);
        assert_eq!(registry.sleep_counts()["unattended"], 1);
        assert_eq!(registry.sleep_counts()["idle"], 1);
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(registry.account_count(), 0);
        assert!(!signs(), "the key is erased");
        assert_eq!(
            ended(&mut inbox).as_deref(),
            Some("nothing to do for 10 minutes")
        );
        assert!(
            registry.notices.lock().unwrap().is_empty(),
            "nothing to tell"
        );
        let counts = registry.sleep_counts();
        assert_eq!(
            (&counts["slept"], &counts["unattended"]),
            (&json!(1), &json!(0))
        );
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn each_job_keeps_an_account_awake_and_ten_minutes_count_from_its_end() {
    run(async || {
        type Set = fn(&Registry, &Account, bool);
        let jobs: [(Job, Set); 4] = [
            (Job::Algo, |_, account, on| {
                let chases = if on { vec![chase()] } else { Vec::new() };
                account.running.refresh(&chases, &[], 0);
            }),
            (Job::AutoStop, |_, account, on| {
                let mode = json!({"enabled": true, "autoStopLoss": on});
                account.running.report_auto_stop(2, &mode);
            }),
            (Job::FillNotice, |registry, account, on| {
                let lease = Duration::from_secs(48 * 60 * 60);
                registry.fill_notices.heard(&account.user, on, lease);
            }),
            (Job::Automation, |registry, account, on| {
                let told = Told {
                    present: on,
                    revision: Some(2),
                };
                registry.user_automations.heard(&account.user, Some(told));
            }),
        ];
        for (job, set) in jobs {
            let registry = Arc::new(box_with_sleep(true));
            let (account, _inbox) = idle_account(&registry, "A");
            set(&registry, &account, true);
            registry.release(&account, 7, Disposal::SocketClosed);
            tokio::time::sleep(60 * MINUTE).await;
            assert_eq!(registry.account_count(), 1, "{job:?}");
            assert_eq!(registry.sleep_counts()["jobs"][job.as_str()], 1);
            set(&registry, &account, false);
            tokio::time::sleep(9 * MINUTE).await;
            assert_eq!(registry.account_count(), 1, "{job:?}");
            tokio::time::sleep(2 * MINUTE).await;
            assert_eq!(registry.account_count(), 0, "{job:?}");
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn what_nobody_has_said_keeps_it_awake() {
    run(async || {
        let registry = Arc::new(box_with_sleep(true));
        let (account, _inbox) = resident_with_identity(&registry, "A", Some("synthetic-key"));
        tokio::time::sleep(Duration::from_secs(1)).await; // its lists are in
        let jobs = registry.jobs(&account).await;
        assert!(jobs.contains(&Job::Unread), "no risk settings reported");
        assert!(jobs.contains(&Job::Automation), "the router has not spoken");
        assert!(
            jobs.contains(&Job::FillNotice),
            "nor the gateway, and a position is open"
        );
        registry.fill_notices.heard("A", false, MINUTE);
        assert!(!registry.jobs(&account).await.contains(&Job::FillNotice));
        tokio::time::sleep(2 * MINUTE).await;
        assert!(
            registry.jobs(&account).await.contains(&Job::FillNotice),
            "run out"
        );
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_client_that_returns_in_the_last_second_starts_the_time_again() {
    run(async || {
        let registry = Arc::new(box_with_sleep(true));
        let (account, mut inbox) = idle_account(&registry, "A");
        registry.release(&account, 7, Disposal::SocketClosed);
        tokio::time::sleep(10 * MINUTE - Duration::from_secs(1)).await;
        let live = || Live {
            outbox: Arc::new(|_| true),
            token: None,
        };
        account.hold(8, live());
        tokio::time::sleep(60 * MINUTE).await;
        assert_eq!(registry.account_count(), 1);
        // Of two devices, one leaves.
        account.hold(9, live());
        registry.release(&account, 8, Disposal::SocketClosed);
        tokio::time::sleep(60 * MINUTE).await;
        assert_eq!(registry.account_count(), 1);
        assert!(ended(&mut inbox).is_none());
        registry.release(&account, 9, Disposal::SocketClosed);
        tokio::time::sleep(9 * MINUTE).await;
        assert_eq!(registry.account_count(), 1);
        tokio::time::sleep(2 * MINUTE).await;
        assert_eq!(registry.account_count(), 0);
    })
    .await;
}

/// The last look found no job, and one starts before the account is ended.
#[tokio::test(start_paused = true)]
async fn work_or_a_client_that_arrives_in_the_same_moment_wins() {
    run(async || {
        let registry = Arc::new(box_with_sleep(true));
        let (account, mut inbox) = idle_account(&registry, "A");
        registry.release(&account, 7, Disposal::SocketClosed);
        let clock = || {
            account
                .holders
                .lock()
                .unwrap()
                .retention
                .as_ref()
                .unwrap()
                .generation
        };
        account.running.refresh(&[chase()], &[], 0);
        assert!(!registry.fall_asleep(&account, clock()), "a chase started");
        account.running.refresh(&[], &[], 1);
        assert!(
            !registry.fall_asleep(&account, clock()),
            "an algo is settling"
        );
        account.running.refresh(&[], &[], 0);
        let first = clock();
        account.hold(
            8,
            Live {
                outbox: Arc::new(|_| true),
                token: None,
            },
        );
        assert!(!registry.fall_asleep(&account, first), "a client came back");
        registry.release(&account, 8, Disposal::SocketClosed);
        assert!(!registry.fall_asleep(&account, first), "another absence");
        assert!(ended(&mut inbox).is_none() && registry.account_count() == 1);
        assert!(registry.fall_asleep(&account, clock()));
        assert_eq!(registry.account_count(), 0);
        assert!(!registry.fall_asleep(&account, first), "only once");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn switched_off_it_only_counts() {
    run(async || {
        let registry = Arc::new(box_with_sleep(false));
        let (account, _inbox) = idle_account(&registry, "A");
        registry.release(&account, 7, Disposal::SocketClosed);
        tokio::time::sleep(60 * MINUTE).await;
        assert_eq!(registry.account_count(), 1);
        let counts = registry.sleep_counts();
        assert_eq!((&counts["on"], &counts["idle"]), (&json!(false), &json!(1)));
    })
    .await;
}

#[test]
fn only_an_entry_the_server_covers_or_a_possible_fill_message_counts_in_the_lists() {
    let order = |kind: OrderType, stop: Option<f64>, reduce_only: bool| {
        let mut order: Order = safe_cex_engine::model::CancelOrderRef {
            id: "o".into(),
            symbol: "BTCUSDT".into(),
        }
        .limit_stand_in();
        (order.kind, order.stop_loss, order.reduce_only) = (kind, stop, reduce_only);
        order
    };
    let read = |orders: Vec<Order>, covers: bool| {
        let mut store = Store::default();
        store.set_orders(orders);
        store.set_positions(Vec::<Position>::new());
        jobs_in(&store, covers)
    };
    let jobs = |jobs: &[Job]| Some(jobs.iter().copied().collect::<Jobs>());
    let entry = || order(OrderType::Limit, Some(90.0), false);
    assert_eq!(read(Vec::new(), true), jobs(&[]));
    assert_eq!(
        read(vec![entry()], true),
        jobs(&[Job::FilledPart, Job::FillNotice])
    );
    assert_eq!(read(vec![entry()], false), jobs(&[Job::FillNotice]));
    for plain in [
        order(OrderType::Limit, None, false),
        order(OrderType::StopLoss, None, true),
    ] {
        assert_eq!(read(vec![plain], true), jobs(&[Job::FillNotice]));
    }
    assert_eq!(jobs_in(&Store::default(), true), None, "not loaded");
}

/// An entry that fills in part, is cancelled five seconds later, and leaves the separate stop its
/// filled part was given.
struct LeavesItsStop;
impl LeavesItsStop {
    fn list(cx: &mut safe_cex_engine::Cx<'_, ()>, order: Order) {
        cx.store.set_orders(vec![order]);
    }
    fn entry() -> Order {
        let mut entry: Order = safe_cex_engine::model::CancelOrderRef {
            id: "entry".into(),
            symbol: "BTCUSDT".into(),
        }
        .limit_stand_in();
        (entry.amount, entry.filled, entry.remaining) = (10.0, 4.0, 6.0);
        entry.stop_loss = Some(90.0);
        entry
    }
    fn stop() -> Order {
        const RULES: safe_cex_engine::cover::Rules = safe_cex_engine::cover::Rules {
            venue: "fixture",
            least: |_| 0.0,
            last_resort: 0.0,
            keep: 2,
        };
        let mut stop = Self::entry();
        (stop.id, stop.kind) = ("stop".into(), OrderType::StopLoss);
        (stop.reduce_only, stop.stop_loss) = (true, None);
        stop.side = safe_cex_engine::model::OrderSide::Sell;
        stop.client_order_id = Some(RULES.tied("0".repeat(32), "entry"));
        stop
    }
}
impl safe_cex_engine::Venue for LeavesItsStop {
    type Pending = ();
    fn capabilities(&self) -> safe_cex_engine::Capabilities {
        safe_cex_engine::Capabilities {
            attached_stop_starts_when_whole: true,
            ..safe_cex_engine::Capabilities::BASE
        }
    }
    fn start(&mut self, cx: &mut safe_cex_engine::Cx<'_, ()>) {
        cx.store.set_positions(Vec::<Position>::new());
        Self::list(cx, Self::entry());
        cx.set_timer(5_000.0);
    }
    fn on_timer(&mut self, cx: &mut safe_cex_engine::Cx<'_, ()>, _: safe_cex_engine::TimerId) {
        Self::list(cx, Self::stop());
    }
    fn on_open(&mut self, _: &mut safe_cex_engine::Cx<'_, ()>, _: safe_cex_engine::SocketId) {}
    fn on_message(
        &mut self,
        _: &mut safe_cex_engine::Cx<'_, ()>,
        _: safe_cex_engine::SocketId,
        _: &str,
    ) {
    }
    fn on_close(
        &mut self,
        _: &mut safe_cex_engine::Cx<'_, ()>,
        _: safe_cex_engine::SocketId,
        _: u16,
    ) {
    }
    fn on_response(
        &mut self,
        _: &mut safe_cex_engine::Cx<'_, ()>,
        _: (),
        _: safe_cex_engine::Response<'_>,
    ) {
    }
    fn on_request_failed(&mut self, _: &mut safe_cex_engine::Cx<'_, ()>, _: (), _: &str) {}
    fn on_command(&mut self, _: &mut safe_cex_engine::Cx<'_, ()>, _: safe_cex_engine::Command) {}
    fn book(&self, _: &str) -> Option<&safe_cex_engine::book::Book> {
        None
    }
    fn books(&self) -> Box<dyn Iterator<Item = (&str, &safe_cex_engine::book::Book)> + '_> {
        Box::new(std::iter::empty())
    }
}

/// Nobody else takes that stop back once its position closes, so its account must not sleep.
#[tokio::test(start_paused = true)]
async fn a_filled_parts_stop_that_outlived_its_entry_keeps_the_account_awake() {
    run(async || {
        for looked_after in [true, false] {
            let registry = Arc::new(box_with_sleep(true));
            let (account, _inbox) = resident_with_venue(LeavesItsStop, &registry, "A");
            nothing_to_do(&registry, &account);
            let mut due = account.handle.join(5, false).await.unwrap();
            if looked_after {
                // As the resident asks while the entry rests, and again once it has ended.
                for command in [1, 2] {
                    assert!(account.handle.command(
                        5,
                        safe_cex_engine::Command::Venue {
                            command,
                            action: safe_cex_engine::VenueAction::FilledPartsDue,
                        },
                    ));
                    tokio::time::sleep(Duration::from_secs(10)).await;
                }
            }
            while due.outgoing.try_recv().is_ok() {}
            registry.release(&account, 7, Disposal::SocketClosed);
            tokio::time::sleep(60 * MINUTE).await;
            assert_eq!(registry.account_count(), usize::from(looked_after));
            if looked_after {
                assert_eq!(registry.sleep_counts()["jobs"]["filledPart"], 1);
                assert_eq!(registry.sleep_counts()["jobs"]["openWrite"], 0);
            }
        }
    })
    .await;
}

/// Where a venue does not enforce reduce-only, only the server cancels its own Auto SL stop after
/// the position has closed, also with Auto SL off.
#[tokio::test(start_paused = true)]
async fn a_resting_stop_of_the_servers_auto_sl_keeps_the_account_awake() {
    run(async || {
        let registry = Arc::new(box_with_sleep(true));
        let (account, _inbox) = idle_account(&registry, "A");
        let holds = registry.resident_holds("A", account.registry_name());
        let stop = safe_cex_enforced_risk::host::state::ScopedStop {
            id: "stop".into(),
            symbol: "BTCUSDT".into(),
            side: safe_cex_enforced_risk::types::PositionSide::Long,
            at: 1.0,
        };
        let now = safe_cex_algos::executor::now_ms();
        holds.lock().unwrap().keep_confirmed([stop], None, now);
        registry.release(&account, 7, Disposal::SocketClosed);
        tokio::time::sleep(60 * MINUTE).await;
        assert_eq!(registry.sleep_counts()["jobs"]["autoStop"], 1);
        // An orders read no longer lists it.
        let gone = Some(&BTreeSet::new());
        holds.lock().unwrap().keep_confirmed([], gone, now);
        tokio::time::sleep(11 * MINUTE).await;
        assert_eq!(registry.account_count(), 0);
    })
    .await;
}

/// A write of the resident Auto SL that began after the last look holds the signer until it settles.
#[tokio::test(start_paused = true)]
async fn a_write_of_the_servers_auto_sl_in_the_last_moment_is_not_cut_off() {
    run(async || {
        let registry = Arc::new(box_with_sleep(true));
        let (account, _inbox) = idle_account(&registry, "A");
        registry.release(&account, 7, Disposal::SocketClosed);
        let clock = {
            let holders = account.holders.lock().unwrap();
            holders.retention.as_ref().unwrap().generation
        };
        let write = account.signing.hold_resident().expect("a resident key");
        assert!(!registry.fall_asleep(&account, clock));
        drop(write);
        assert!(registry.fall_asleep(&account, clock));
    })
    .await;
}
