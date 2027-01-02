use super::*;
use std::sync::Arc;
use std::time::Duration;
use tealstreet_events::v1::{
    AlgoStopCause, AlgoStoppedT0, AlgoType, EpochStatus, EventClass, EventMeta, FillT0, FillT1,
    FillVerb, Interest, OrderSide, ShutdownCause, ShutdownT0, Source, StepSide, V1,
};

const OWNER: &str = "disrupt:auth0|owner";

fn account() -> AccountRef {
    AccountRef {
        digest: "a".repeat(64),
        venue: "bybit".into(),
    }
}

fn other_account() -> AccountRef {
    AccountRef {
        digest: "c".repeat(64),
        venue: "bybit".into(),
    }
}

fn job(id: &str) -> EpochJob {
    EpochJob {
        job_id: id.into(),
        venue: String::new(),
        symbol: Some("BTCUSDT".into()),
        side: Some(OrderSide::Buy),
        algo: AlgoType::Chase,
    }
}

fn outbox() -> Arc<Outbox> {
    Outbox::new("exchange-01")
}

type Identity = Arc<dyn std::any::Any + Send + Sync>;

fn identity() -> Identity {
    Arc::new(())
}

/// One resident's epoch, minted with `jobs`.
fn resident(outbox: &Outbox, who: &Identity, generation: u64, jobs: Vec<EpochJob>) -> String {
    outbox
        .resident(OWNER, account(), who, generation, Some(7), move || jobs)
        .expect("an epoch")
}

fn event(key: &str, body: AccountBody) -> AccountEventV1 {
    let kind = body.kind().unwrap();
    AccountEventV1 {
        owner: OWNER.into(),
        meta: EventMeta {
            v: V1,
            id: tealstreet_events::v1::event_id(OWNER, &account().digest, kind, key),
            class: EventClass::Transition,
            account: Some(account()),
            stream: None,
            occurred_at: None,
            observed_at: 1,
            source: Source::Venue,
            correlation: None,
            causation: None,
            replayed: false,
            client_present: Some(false),
            collapse_key: None,
        },
        body,
        push: None,
    }
}

fn fill(key: &str) -> AccountEventV1 {
    event(
        key,
        AccountBody::Fill {
            t0: FillT0 {
                symbol: "BTCUSDT".into(),
                side: OrderSide::Buy,
                verb: FillVerb::Filled,
                algo: None,
                fill_key: "f".repeat(64),
                placed_here: true,
            },
            t1: T1::Present(FillT1 {
                quantity: Some(0.5),
                average_price: Some(65_000.0),
                fee: None,
                realized_pnl: None,
            }),
        },
    )
}

fn stopped(key: &str, cause: AlgoStopCause) -> AccountEventV1 {
    event(
        key,
        AccountBody::AlgoStopped {
            t0: AlgoStoppedT0 {
                algo: AlgoType::Chase,
                cause,
                symbol: Some("BTCUSDT".into()),
                side: Some(StepSide::Buy),
            },
            t1: T1::Absent,
        },
    )
}

fn shutdown(key: &str) -> AccountEventV1 {
    event(
        key,
        AccountBody::Shutdown {
            t0: ShutdownT0 {
                cause: Some(ShutdownCause::NoClient48h),
                deadline: None,
            },
        },
    )
}

fn t1_interest(kinds: Vec<AccountKind>, lease_ms: u64) -> Interest {
    Interest {
        owner: OWNER.into(),
        account: None,
        target: tealstreet_events::v1::InterestTarget::Kinds(kinds),
        cadence_ms: 1_000,
        t1: true,
        lease_ms,
    }
}

fn events_of(frames: &[BoxFrame]) -> Vec<AccountEventV1> {
    frames
        .iter()
        .flat_map(|frame| match frame {
            BoxFrame::Events { events } => events.clone(),
            _ => Vec::new(),
        })
        .collect()
}

fn epochs_of(frames: &[BoxFrame]) -> Vec<LinkEpoch> {
    frames
        .iter()
        .filter_map(|frame| match frame {
            BoxFrame::Epoch(epoch) => Some(epoch.clone()),
            _ => None,
        })
        .collect()
}

fn ids(frames: &[BoxFrame]) -> Vec<String> {
    frames
        .iter()
        .flat_map(|frame| match frame {
            BoxFrame::Events { events } => events.iter().map(|e| e.meta.id.clone()).collect(),
            BoxFrame::Epoch(epoch) => vec![epoch.id.clone()],
            BoxFrame::Gap(gap) => vec![gap.id.clone()],
            _ => Vec::new(),
        })
        .collect()
}

#[tokio::test(start_paused = true)]
async fn transitions_carry_their_epoch_owner_epoch_and_a_gapless_seq() {
    let outbox = outbox();
    let who = identity();
    let epoch = resident(&outbox, &who, 2, Vec::new());
    assert!(tealstreet_events::v1::valid_epoch(&epoch), "{epoch}");
    outbox.push(fill("one"), Some(&epoch));
    outbox.push(stopped("two", AlgoStopCause::Error), Some(&epoch));
    outbox.push(shutdown("three"), None);
    let frames = outbox.unsent();
    for frame in &frames {
        frame.validate().unwrap();
    }
    let events = events_of(&frames);
    let streams: Vec<_> = events.iter().map(|e| e.meta.stream.clone()).collect();
    assert_eq!(
        streams,
        vec![
            Some(Stream {
                epoch: Some(epoch.clone()),
                owner_epoch: Some(7),
                seq: Some(1),
                as_of_seq: None
            }),
            Some(Stream {
                epoch: Some(epoch.clone()),
                owner_epoch: Some(7),
                seq: Some(2),
                as_of_seq: None
            }),
            None,
        ],
        "an event with no live epoch has no stream"
    );
}

#[tokio::test(start_paused = true)]
async fn t1_goes_only_under_a_live_kinds_lease_and_reads_null_when_not_captured() {
    let outbox = outbox();
    outbox.push(fill("before"), None);
    outbox.apply_interest(
        &t1_interest(vec![AccountKind::Fill, AccountKind::AlgoStopped], 120_000),
        tokio::time::Instant::now(),
    );
    outbox.push(fill("under"), None);
    outbox.push(stopped("asked", AlgoStopCause::Error), None);
    tokio::time::advance(Duration::from_secs(121)).await;
    outbox.push(fill("lapsed"), None);
    let events = events_of(&outbox.unsent());
    let t1 = |event: &AccountEventV1| serde_json::to_value(event).unwrap().get("t1").cloned();
    assert_eq!(t1(&events[0]), None, "no lease, no amounts");
    assert_eq!(t1(&events[1]).unwrap()["quantity"], 0.5);
    assert_eq!(
        t1(&events[2]),
        Some(serde_json::Value::Null),
        "asked for and not captured reads null, never zeros"
    );
    assert_eq!(t1(&events[3]), None, "a lapsed lease sends none");

    outbox.apply_interest(
        &t1_interest(vec![AccountKind::Fill], 120_000),
        tokio::time::Instant::now(),
    );
    outbox.apply_interest(
        &t1_interest(vec![AccountKind::Fill], 0),
        tokio::time::Instant::now(),
    );
    outbox.push(fill("withdrawn"), None);
    assert_eq!(t1(&events_of(&outbox.unsent())[0]), None);
}

#[test]
fn a_resident_starts_one_epoch_with_its_jobs_and_a_new_signer_starts_the_next() {
    let outbox = outbox();
    let who = identity();
    let first = resident(&outbox, &who, 2, vec![job("chase-1")]);
    assert_eq!(resident(&outbox, &who, 2, vec![job("other")]), first);
    let upgraded = resident(&outbox, &who, 4, vec![job("chase-1")]);
    assert_ne!(
        upgraded, first,
        "an in-place upgrade or re-claim is a new epoch"
    );
    let rebuilt = resident(&outbox, &identity(), 4, Vec::new());
    assert_ne!(rebuilt, upgraded, "a new account object is a new epoch");
    let starts = epochs_of(&outbox.unsent());
    assert_eq!(starts.len(), 3);
    assert_eq!(starts[0].epoch, first);
    assert_eq!(starts[0].revision, 1);
    assert_eq!(starts[0].status, EpochStatus::Running);
    assert_eq!(starts[0].jobs[0].job_id, "chase-1");
    assert_eq!(starts[0].jobs[0].venue, "bybit", "the account's venue");
    assert_eq!(
        starts[1].jobs.len(),
        1,
        "an upgrade lists the jobs it adopts"
    );
    assert_eq!(
        outbox.lookup(OWNER, &account().digest, &who, 2),
        None,
        "only the current resident is looked up"
    );
    assert_eq!(
        outbox.lookup(OWNER, &account().digest, &who, 4),
        None,
        "the newer object replaced it"
    );
}

#[test]
fn lists_go_on_change_only_and_nothing_follows_the_end() {
    let outbox = outbox();
    let who = identity();
    let epoch = resident(&outbox, &who, 2, Vec::new());
    outbox.list(&epoch, Vec::new());
    outbox.list(&epoch, vec![job("twap-1")]);
    outbox.list(&epoch, vec![job("twap-1")]);
    outbox.end(&epoch, EpochEnd::Fence, vec![job("twap-1")], 9);
    outbox.list(&epoch, Vec::new());
    outbox.end(&epoch, EpochEnd::Stop, Vec::new(), 10);
    let frames = epochs_of(&outbox.unsent());
    let revisions: Vec<_> = frames.iter().map(|f| (f.revision, f.status)).collect();
    assert_eq!(
        revisions,
        vec![
            (1, EpochStatus::Running),
            (2, EpochStatus::Running),
            (3, EpochStatus::Ended)
        ]
    );
    assert_eq!(frames[2].end, Some(EpochEnd::Fence));
    assert_eq!(frames[2].clean, Some(false));
    assert_eq!(frames[2].jobs[0].job_id, "twap-1");
    outbox.end("exchange-01:unknown:9", EpochEnd::Stop, Vec::new(), 1);
    assert!(outbox.unsent().is_empty(), "an unknown epoch sends nothing");
}

#[test]
fn an_epoch_holds_at_most_a_start_the_newest_list_an_end_and_a_gap() {
    let outbox = outbox();
    let who = identity();
    let epoch = resident(&outbox, &who, 2, Vec::new());
    for round in 0..50 {
        outbox.list(&epoch, vec![job(&format!("chase-{round}"))]);
        if round % 7 == 0 {
            let _ = outbox.unsent();
        }
    }
    for n in 0..(MAX_USER_OUTBOX + 20) {
        outbox.push(
            stopped(&format!("live-{n}"), AlgoStopCause::User),
            Some(&epoch),
        );
    }
    outbox.end(&epoch, EpochEnd::Stop, Vec::new(), 1);
    assert!(
        outbox.epoch_frames(&epoch) <= 3,
        "{}",
        outbox.epoch_frames(&epoch)
    );
    outbox.reconnected();
    let frames = outbox.unsent();
    let gaps = frames
        .iter()
        .filter(|f| matches!(f, BoxFrame::Gap(_)))
        .count();
    assert_eq!(epochs_of(&frames).len(), 3, "start, newest list, end");
    assert_eq!(gaps, 1, "evictions name one gap per epoch");
    let lists: Vec<_> = epochs_of(&frames).into_iter().map(|f| f.revision).collect();
    assert_eq!(
        lists,
        vec![1, 51, 52],
        "the newest list replaced the older ones"
    );
}

#[test]
fn frames_go_in_order_batched_and_the_end_follows_the_epochs_events() {
    let outbox = outbox();
    let who = identity();
    let epoch = resident(&outbox, &who, 2, Vec::new());
    for n in 0..60 {
        outbox.push(fill(&format!("f{n}")), Some(&epoch));
    }
    outbox.list(&epoch, vec![job("chase-1")]);
    outbox.push(fill("after-list"), Some(&epoch));
    outbox.end(&epoch, EpochEnd::Stop, vec![job("chase-1")], 5);
    let frames = outbox.unsent();
    let shape: Vec<_> = frames
        .iter()
        .map(|frame| match frame {
            BoxFrame::Events { events } => format!("events:{}", events.len()),
            BoxFrame::Epoch(epoch) => format!("epoch:{}", epoch.revision),
            _ => "other".into(),
        })
        .collect();
    assert_eq!(
        shape,
        vec![
            "epoch:1",
            "events:50",
            "events:10",
            "epoch:2",
            "events:1",
            "epoch:3"
        ]
    );
    assert!(outbox.unsent().is_empty(), "sent frames wait for their ack");
    outbox.reconnected();
    assert_eq!(
        ids(&outbox.unsent()),
        ids(&frames),
        "a new link resends all"
    );
}

#[tokio::test(start_paused = true)]
async fn acks_and_refusals_retire_frames_and_an_acked_end_forgets_its_epoch() {
    let outbox = outbox();
    let who = identity();
    let epoch = resident(&outbox, &who, 2, Vec::new());
    outbox.push(fill("one"), Some(&epoch));
    outbox.push(fill("two"), Some(&epoch));
    outbox.end(&epoch, EpochEnd::Stop, Vec::new(), 5);
    let frames = outbox.unsent();
    let all = ids(&frames);
    assert!(!outbox.flush(Duration::from_millis(10)).await, "unacked");
    outbox.ack(&all[..2], &[]);
    let refused = vec![LinkRefusal {
        id: all[2].clone(),
        reason: "notOwner".into(),
    }];
    let waiter = {
        let outbox = outbox.clone();
        tokio::spawn(async move { outbox.flush(Duration::from_secs(3)).await })
    };
    tokio::task::yield_now().await;
    outbox.ack(&all[3..], &refused);
    assert!(waiter.await.unwrap(), "idle once every frame is retired");
    assert!(outbox.queued().is_empty());
    assert_eq!(outbox.epoch_frames(&epoch), 0);
    outbox.reconnected();
    assert!(outbox.unsent().is_empty(), "nothing retired is resent");
    outbox.list(&epoch, vec![job("late")]);
    assert!(outbox.unsent().is_empty(), "an ended epoch takes no list");
}

fn of_owner(owner: &str, mut event: AccountEventV1) -> AccountEventV1 {
    event.owner = owner.into();
    event
}

#[test]
fn a_full_user_evicts_live_only_then_fills_then_stored_and_names_the_span() {
    let outbox = outbox();
    let who = identity();
    let epoch = resident(&outbox, &who, 2, Vec::new());
    outbox.push(stopped("live", AlgoStopCause::User), Some(&epoch));
    outbox.push(shutdown("priority"), Some(&epoch));
    for n in 0..(MAX_USER_OUTBOX - 2) {
        outbox.push(fill(&format!("fill-{n}")), Some(&epoch));
    }
    // A live-only arrival with no live-only event to evict... has one: the first.
    outbox.push(stopped("live-2", AlgoStopCause::User), Some(&epoch));
    let queued = outbox.queued();
    assert_eq!(queued.len(), MAX_USER_OUTBOX);
    assert!(queued.iter().all(|e| !e.meta.id.is_empty()));
    assert_eq!(
        queued
            .iter()
            .filter(|e| matches!(&e.body, AccountBody::AlgoStopped { .. }))
            .count(),
        1,
        "the older live-only event went first"
    );
    // Now none is live-only but the newest: another live-only arrival evicts it.
    outbox.push(stopped("live-3", AlgoStopCause::User), Some(&epoch));
    // Stored stops evict that live-only event, then the oldest fill, never
    // the priority shutdown.
    outbox.push(stopped("error", AlgoStopCause::Error), Some(&epoch));
    outbox.push(stopped("error-2", AlgoStopCause::Error), Some(&epoch));
    let queued = outbox.queued();
    assert!(
        queued
            .iter()
            .any(|e| matches!(&e.body, AccountBody::Shutdown { .. }))
    );
    assert!(!queued.iter().any(|e| e.meta.id == fill("fill-0").meta.id));
    // Another user is untouched.
    outbox.push(of_owner("disrupt:auth0|other", fill("theirs")), None);
    assert_eq!(outbox.queued().len(), MAX_USER_OUTBOX + 1);
    let gap = outbox
        .unsent()
        .into_iter()
        .find_map(|frame| match frame {
            BoxFrame::Gap(gap) => Some(gap),
            _ => None,
        })
        .expect("evictions are named");
    assert_eq!((gap.from_seq, gap.reason.as_str()), (1, "outboxEvicted"));
    assert!(gap.to_seq >= 3, "{}", gap.to_seq);
}

#[test]
fn a_live_only_arrival_never_evicts_a_stored_event() {
    let outbox = outbox();
    for n in 0..MAX_USER_OUTBOX {
        outbox.push(fill(&format!("fill-{n}")), None);
    }
    outbox.push(stopped("live", AlgoStopCause::User), None);
    let queued = outbox.queued();
    assert_eq!(queued.len(), MAX_USER_OUTBOX);
    assert!(
        queued
            .iter()
            .all(|e| matches!(&e.body, AccountBody::Fill { .. }))
    );
}

#[test]
fn the_box_total_cap_holds_across_users() {
    let outbox = outbox();
    for user in 0..(MAX_OUTBOX / MAX_USER_OUTBOX + 1) {
        for n in 0..MAX_USER_OUTBOX {
            outbox.push(
                of_owner(&format!("disrupt:auth0|u{user}"), fill(&format!("{n}"))),
                None,
            );
        }
    }
    assert_eq!(outbox.queued().len(), MAX_OUTBOX);
    outbox.push(of_owner("disrupt:auth0|u0", shutdown("s")), None);
    assert_eq!(outbox.queued().len(), MAX_OUTBOX);
    assert!(
        outbox
            .queued()
            .iter()
            .any(|e| matches!(&e.body, AccountBody::Shutdown { .. }))
    );
}

#[test]
fn an_invalid_transition_is_dropped_before_it_takes_a_seq() {
    let outbox = outbox();
    let who = identity();
    let epoch = resident(&outbox, &who, 2, Vec::new());
    let mut bad = fill("bad");
    if let AccountBody::Fill { t0, .. } = &mut bad.body {
        t0.symbol = "not a symbol".into();
    }
    outbox.push(bad, Some(&epoch));
    outbox.push(fill("good"), Some(&epoch));
    let events = events_of(&outbox.unsent());
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].meta.stream.as_ref().unwrap().seq, Some(1));
}

#[test]
fn the_other_accounts_epoch_is_its_own() {
    let outbox = outbox();
    let who = identity();
    let mine = resident(&outbox, &who, 2, Vec::new());
    let theirs = outbox
        .resident(OWNER, other_account(), &who, 2, None, Vec::new)
        .unwrap();
    assert_ne!(mine, theirs);
}

// TEAL-1080: a hub older than these reasons refuses them, and the trader must still hear.
#[test]
fn a_past_max_loss_reason_the_hub_refuses_goes_again_once_in_words_it_knows() {
    use tealstreet_events::v1::{
        AUTO_STOP_PAST_MAX_LOSS_REASONS, AUTO_STOP_UNCONFIRMED, PositionSide, RiskAutoStopFailedT0,
    };
    let refuse = |outbox: &Outbox, reason: &str| {
        let refusal = LinkRefusal {
            id: outbox.queued()[0].meta.id.clone(),
            reason: reason.into(),
        };
        outbox.ack(&[], &[refusal]);
    };
    for reason in AUTO_STOP_PAST_MAX_LOSS_REASONS {
        let queued = || {
            let outbox = outbox();
            let epoch = resident(&outbox, &identity(), 1, Vec::new());
            let mut failed = event(
                "risk",
                AccountBody::RiskAutoStopFailed {
                    t0: RiskAutoStopFailedT0 {
                        symbol: "BTCUSDT".into(),
                        side: PositionSide::Long,
                        reason: reason.into(),
                        still_open: true,
                        position: Some("0123456789abcdef".into()),
                    },
                    t1: T1::Absent,
                },
            );
            failed.meta.client_present = None;
            outbox.push(failed, Some(&epoch));
            outbox
        };
        let outbox = queued();
        let sent = outbox.queued()[0].clone();
        refuse(&outbox, "invalid");
        let again = outbox.queued();
        assert_eq!(again.len(), 1, "{reason}");
        assert_ne!(again[0].meta.id, sent.meta.id, "its own event");
        assert_eq!(again[0].meta.stream, sent.meta.stream);
        assert_eq!(again[0].validate(), Ok(()));
        match &again[0].body {
            AccountBody::RiskAutoStopFailed { t0, .. } => {
                assert_eq!(t0.reason, AUTO_STOP_UNCONFIRMED);
                assert!(!t0.still_open && t0.position.is_none());
            }
            _ => panic!("the same kind"),
        }
        refuse(&outbox, "invalid");
        assert!(outbox.queued().is_empty(), "{reason}: once");

        let foreign = queued();
        refuse(&foreign, "notOwner");
        assert!(foreign.queued().is_empty(), "{reason}: another refusal");
    }
}
