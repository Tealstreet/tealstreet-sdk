use super::*;
use crate::automation::{Limits, Source};
use serde_json::json;

/// A dispatch minted now for `account`, live for `life_ms`.
fn dispatch(owner: &str, account: &str, n: u32, life_ms: u64) -> Dispatch {
    let now = now_ms();
    let ms = format!("{now:012x}");
    Dispatch {
        v: 1,
        owner: owner.into(),
        account_digest: account.repeat(64),
        venue: "bybit".into(),
        trigger_id: "trg_1".into(),
        automation_id: "auto_1".into(),
        source: Source::Webhook,
        intent_id: format!("{}-{}-7000-8000-{n:012x}", &ms[..8], &ms[8..]),
        fingerprint: format!("fingerprint-{n}"),
        limits: Limits::default(),
        risk_revision: 1,
        expires_at_ms: now + life_ms,
        action: json!({}),
    }
}

/// Enters at the moment it was minted, so a slow machine never finds it expired already.
fn mine(lanes: &Arc<Lanes>, dispatch: &Dispatch) -> Ticket {
    let minted = crate::order_contract::key_time(&dispatch.intent_id).unwrap();
    match lanes.enter(dispatch, minted) {
        Entry::Mine(ticket) => ticket,
        _ => panic!("not a first copy"),
    }
}

fn repeat(lanes: &Arc<Lanes>, dispatch: &Dispatch, now: u64) -> Repeat {
    match lanes.enter(dispatch, now) {
        Entry::Repeat(repeat) => repeat,
        _ => panic!("not a repeat"),
    }
}

/// Lets every spawned task run until it waits.
async fn settle() {
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn calls_on_one_account_run_one_at_a_time_in_arrival_order() {
    let lanes = Arc::new(Lanes::default());
    let log: Arc<Mutex<Vec<String>>> = Arc::default();
    let done = Arc::new(tokio::sync::Semaphore::new(0));
    let mut tasks = Vec::new();
    for n in 0..3 {
        let ticket = mine(&lanes, &dispatch("A", "a", n, 9_000));
        let (log, done) = (log.clone(), done.clone());
        tasks.push(tokio::spawn(async move {
            let (_answer, turn) = ticket.turn().await;
            let _turn = turn.unwrap();
            log.lock().unwrap().push(format!("start {n}"));
            done.acquire().await.unwrap().forget();
            log.lock().unwrap().push(format!("end {n}"));
        }));
        settle().await;
    }
    assert_eq!(*log.lock().unwrap(), ["start 0"]);
    for task in tasks {
        done.add_permits(1);
        task.await.unwrap();
    }
    assert_eq!(
        *log.lock().unwrap(),
        ["start 0", "end 0", "start 1", "end 1", "start 2", "end 2"]
    );
}

#[tokio::test]
async fn different_accounts_and_owners_run_side_by_side() {
    let lanes = Arc::new(Lanes::default());
    let mut held = Vec::new();
    for (n, (owner, account)) in [("A", "a"), ("A", "b"), ("B", "a")].into_iter().enumerate() {
        let ticket = mine(&lanes, &dispatch(owner, account, n as u32, 9_000));
        let turn = tokio::time::timeout(Duration::from_secs(1), ticket.turn());
        held.push(turn.await.expect("no other account is waited for"));
    }
    assert!(held.iter().all(|(_, turn)| turn.is_ok()));
}

#[tokio::test]
async fn a_call_that_expires_while_waiting_is_refused_and_never_runs() {
    let lanes = Arc::new(Lanes::default());
    let (_first, turn) = mine(&lanes, &dispatch("A", "a", 1, 9_000)).turn().await;
    let late = dispatch("A", "a", 2, 60);
    let (answer, refused) = mine(&lanes, &late).turn().await;
    assert_eq!(refused.err(), Some(Reason::Expired));
    answer.answered((200, json!("expired")));
    drop(turn);
    // Its repeat hears the refusal, even though the turn is free now.
    let again = repeat(&lanes, &late, now_ms()).answer().await;
    assert_eq!(again, Some((200, json!("expired"))));
    let (_, turn) = mine(&lanes, &dispatch("A", "a", 3, 9_000)).turn().await;
    assert!(turn.is_ok());
}

#[tokio::test]
async fn a_repeat_hears_its_first_copy_while_it_waits_runs_or_has_ended() {
    let lanes = Arc::new(Lanes::default());
    let (_blocker, blocking) = mine(&lanes, &dispatch("A", "a", 1, 9_000)).turn().await;
    let first = dispatch("A", "a", 2, 9_000);
    let ticket = mine(&lanes, &first);
    let while_waiting = tokio::spawn(repeat(&lanes, &first, now_ms()).answer());
    drop(blocking);
    let (answer, turn) = ticket.turn().await;
    let _turn = turn.unwrap();
    // Past its life the first copy still runs, so "expired, not sent" would be untrue.
    let while_running = tokio::spawn(repeat(&lanes, &first, now_ms() + 30_000).answer());
    settle().await;
    assert!(!while_waiting.is_finished() && !while_running.is_finished());

    let placed = (200, json!({"outcome": "placed"}));
    answer.answered(placed.clone());
    assert_eq!(while_waiting.await.unwrap(), Some(placed.clone()));
    assert_eq!(while_running.await.unwrap(), Some(placed.clone()));
    let after = repeat(&lanes, &first, now_ms() + 30_000).answer().await;
    assert_eq!(after, Some(placed));

    // Forgotten only once the router has long given up; by then it is expired.
    let much_later = now_ms() + ANSWER_KEPT_MS + 1_000;
    assert!(matches!(lanes.enter(&first, much_later), Entry::Expired));
}

#[tokio::test]
async fn one_triggers_next_action_is_no_repeat_and_a_reused_intent_proves_nothing() {
    let lanes = Arc::new(Lanes::default());
    let first = dispatch("A", "a", 1, 9_000);
    let (_answer, turn) = mine(&lanes, &first).turn().await;
    drop(turn);
    let next = dispatch("A", "a", 2, 9_000);
    assert_eq!(first.trigger_id, next.trigger_id);
    assert!(mine(&lanes, &next).turn().await.1.is_ok());

    let mut other = first.clone();
    other.fingerprint = "another action".into();
    assert!(matches!(lanes.enter(&other, now_ms()), Entry::Conflict));
}

#[tokio::test]
async fn a_dropped_or_panicked_call_lets_the_next_one_run() {
    let lanes = Arc::new(Lanes::default());
    // Dropped before its turn.
    let (_a, held) = mine(&lanes, &dispatch("A", "a", 1, 9_000)).turn().await;
    let waiting = dispatch("A", "a", 2, 9_000);
    let task = tokio::spawn(mine(&lanes, &waiting).turn());
    settle().await;
    task.abort();
    assert!(task.await.is_err());
    assert_eq!(repeat(&lanes, &waiting, now_ms()).answer().await, None);

    // Dropped and panicked while holding it.
    drop(held);
    let running = mine(&lanes, &dispatch("A", "a", 3, 9_000));
    let task = tokio::spawn(async move {
        let _held = running.turn().await;
        std::future::pending::<()>().await;
    });
    settle().await;
    task.abort();
    assert!(task.await.is_err());
    let failing = mine(&lanes, &dispatch("A", "a", 4, 9_000));
    let task = tokio::spawn(async move {
        let _held = failing.turn().await;
        panic!("synthetic failure");
    });
    assert!(task.await.unwrap_err().is_panic());

    // A route that is gone still leaves the turn to the work it handed over.
    let (answer, turn) = mine(&lanes, &dispatch("A", "a", 5, 9_000)).turn().await;
    let turn = turn.unwrap();
    let work = turn.clone();
    drop((answer, turn));
    let next = tokio::spawn(mine(&lanes, &dispatch("A", "a", 6, 9_000)).turn());
    settle().await;
    assert!(!next.is_finished());
    drop(work);
    assert!(next.await.unwrap().1.is_ok());
}

#[tokio::test(start_paused = true)]
async fn a_call_that_never_ends_gives_its_turn_back_at_the_limit() {
    let lanes = Arc::new(Lanes::default());
    let (_answer, turn) = mine(&lanes, &dispatch("A", "a", 1, 9_000)).turn().await;
    let turn = turn.unwrap();
    assert_eq!(turn.ends() - tokio::time::Instant::now(), TURN_MAX);
    // Its own millisecond must end well before the turn does.
    tokio::time::sleep(TURN_MAX - Duration::from_millis(100)).await;
    let blocked = mine(&lanes, &dispatch("A", "a", 2, 1)).turn().await;
    assert_eq!(blocked.1.err(), Some(Reason::Expired));
    tokio::time::sleep(Duration::from_millis(101)).await;
    let next = mine(&lanes, &dispatch("A", "a", 3, 9_000)).turn().await;
    assert!(next.1.is_ok(), "the hung call still holds its work");
}

#[tokio::test]
async fn calls_beyond_the_waiting_limit_are_refused_and_remembered() {
    let lanes = Arc::new(Lanes::default());
    let (_answer, held) = mine(&lanes, &dispatch("A", "a", 0, 9_000)).turn().await;
    let waiting: Vec<_> = (1..=WAITING_MAX as u32)
        .map(|n| mine(&lanes, &dispatch("A", "a", n, 9_000)))
        .collect();
    let extra = dispatch("A", "a", 100, 9_000);
    let (answer, refused) = mine(&lanes, &extra).turn().await;
    assert_eq!(refused.err(), Some(Reason::Busy));
    answer.answered((200, json!("busy")));
    // Another account has its own places.
    assert!(
        mine(&lanes, &dispatch("A", "b", 101, 9_000))
            .turn()
            .await
            .1
            .is_ok()
    );

    drop((waiting, held));
    let again = repeat(&lanes, &extra, now_ms()).answer().await;
    assert_eq!(
        again,
        Some((200, json!("busy"))),
        "a refusal never runs later"
    );
    assert!(
        mine(&lanes, &dispatch("A", "a", 102, 9_000))
            .turn()
            .await
            .1
            .is_ok()
    );
}

#[tokio::test]
async fn an_idle_account_leaves_nothing_behind() {
    let lanes = Arc::new(Lanes::default());
    drop(mine(&lanes, &dispatch("A", "a", 1, 9_000)).turn().await);
    let later = now_ms() + ANSWER_KEPT_MS + 1_000;
    assert!(matches!(
        lanes.enter(&dispatch("B", "b", 2, 9_000), later),
        Entry::Expired
    ));
    assert!(lanes.lock().is_empty());
}

/// One finished dispatch, minted at `now`, whose answer is its own number.
async fn finished(lanes: &Arc<Lanes>, owner: &str, n: u32) -> Dispatch {
    let dispatch = dispatch(owner, "a", n, 9_000);
    let (answer, _) = mine(lanes, &dispatch).turn().await;
    answer.answered((200, json!(n)));
    dispatch
}

/// Lanes whose rate refuses nothing.
fn unlimited() -> Arc<Lanes> {
    Arc::new(Lanes {
        rate: crate::access::Limiter::keyed(1e9, 1e9),
        ..Lanes::default()
    })
}

#[test]
fn an_account_remembers_everything_its_rate_admits_while_answers_are_kept() {
    let kept_s = (ANSWER_KEPT_MS + crate::automation::ENVELOPE_TTL_MS) as f64 / 1000.;
    assert!(SEEN_MAX as f64 > RATE.0 + RATE.1 * kept_s);
    // The router: 300 triggers a minute, 16 actions each.
    assert!(RATE.1 * 60. >= 300. * 16.);
}

#[tokio::test]
async fn a_full_memory_forgets_its_oldest_finished_call_and_never_a_running_one() {
    let lanes = unlimited();
    let running = dispatch("A", "a", 0, 9_000);
    let (answer, turn) = mine(&lanes, &running).turn().await;
    let key = (running.owner.clone(), running.account_digest.clone());
    let now = now_ms();
    for n in 1..SEEN_MAX as u32 {
        let seen = Seen {
            fingerprint: format!("fingerprint-{n}"),
            answer: watch::channel(Some((200, json!(n)))).1,
            deadline_ms: now + 9_000,
            ended_ms: Some(now + u64::from(n)),
        };
        let intent = dispatch("A", "a", n, 9_000).intent_id;
        lanes
            .lock()
            .get_mut(&key)
            .unwrap()
            .seen
            .insert(intent, seen);
    }
    assert_eq!(lanes.lock()[&key].seen.len(), SEEN_MAX);

    let next = dispatch("A", "a", 9_999_999, 9_000);
    let waiting = mine(&lanes, &next);
    let numbered = |n: usize| {
        let suffix = format!("{n:012x}");
        lanes.lock()[&key]
            .seen
            .keys()
            .any(|intent| intent.ends_with(&suffix))
    };
    assert_eq!(lanes.lock()[&key].seen.len(), SEEN_MAX);
    assert!(!numbered(1) && numbered(2) && numbered(SEEN_MAX - 1));
    // The running one is older than all of them and still answers its repeat.
    let again = repeat(&lanes, &running, now_ms());
    answer.answered((200, json!("placed")));
    assert_eq!(again.answer().await, Some((200, json!("placed"))));
    drop(turn);
    assert!(waiting.turn().await.1.is_ok());
}

#[tokio::test(start_paused = true)]
async fn an_owner_past_its_rate_is_refused_busy_and_its_repeat_hears_the_same() {
    let lanes = Arc::new(Lanes::default());
    // A bar close: the whole burst at once, over several accounts' turns.
    for n in 0..RATE.0 as u32 {
        let dispatch = finished(&lanes, "A", n).await;
        let answer = repeat(&lanes, &dispatch, now_ms()).answer().await;
        assert_eq!(answer, Some((200, json!(n))), "repeats cost nothing");
    }
    let over = dispatch("A", "a", 1_000, 9_000);
    let (answer, refused) = mine(&lanes, &over).turn().await;
    assert_eq!(refused.err(), Some(Reason::Busy));
    answer.answered((200, json!("busy")));
    // Another owner has its own.
    finished(&lanes, "B", 0).await;

    tokio::time::advance(Duration::from_secs(1)).await;
    let again = repeat(&lanes, &over, now_ms()).answer().await;
    assert_eq!(again, Some((200, json!("busy"))));
    for n in 0..RATE.1 as u32 {
        let (_, turn) = mine(&lanes, &dispatch("A", "a", 2_000 + n, 9_000))
            .turn()
            .await;
        assert!(turn.is_ok(), "{n}");
    }
}
