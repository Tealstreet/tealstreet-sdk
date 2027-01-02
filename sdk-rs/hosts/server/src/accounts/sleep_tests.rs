use super::super::delegated_retention_tests::resident_with_identity;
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
    (account, inbox)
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
