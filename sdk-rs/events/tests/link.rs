//! The event link's frames (§7, §8): the box and the hub both compile these
//! types, so each spelling is pinned here as JSON.
use serde_json::json;
use tealstreet_events::v1::{
    AccountBody, AccountEventV1, AccountKind, AccountRef, AlgoType, BoxFrame, EpochEnd, EpochJob,
    EventClass, EventMeta, HubFrame, Interest, InterestTarget, Invalid, LinkEpoch, LinkGap,
    LinkRefusal, LinkReplay, MAX_EPOCH_JOBS, MAX_REPLAY_WINDOW_MS, MAX_WRITERS, OrderSide,
    PositionRowT0, PositionRowT1, PositionSide, PositionsT0, PositionsT1, ShutdownT0, Source,
    StopCover, StopWriter, Stream, T1, Totals, V1, event_id, replayed_fill_key,
};

const OWNER: &str = "disrupt:auth0|user";

fn digest() -> String {
    "b".repeat(64)
}

fn account() -> AccountRef {
    AccountRef {
        digest: digest(),
        venue: "bybit".into(),
    }
}

fn positions(t1: T1<PositionsT1>) -> AccountEventV1 {
    AccountEventV1 {
        owner: OWNER.into(),
        meta: EventMeta {
            v: V1,
            id: event_id(OWNER, &digest(), AccountKind::Positions, "k"),
            class: EventClass::State,
            account: Some(account()),
            stream: Some(Stream {
                epoch: Some("exchange-01.tokyo:3f0c:1".into()),
                owner_epoch: Some(7),
                seq: None,
                as_of_seq: None,
            }),
            occurred_at: None,
            observed_at: 1_765_800_000_000,
            source: Source::Venue,
            correlation: None,
            causation: None,
            replayed: false,
            client_present: None,
            collapse_key: None,
        },
        body: AccountBody::Positions {
            t0: PositionsT0 {
                loaded: true,
                rows: vec![PositionRowT0 {
                    symbol: "BTCUSDT".into(),
                    side: PositionSide::Long,
                    upnl_currency: Some("USDT".into()),
                    size_currency: Some("BTC".into()),
                }],
                row_count: 1,
            },
            t1,
        },
        push: None,
    }
}

fn amounts() -> PositionsT1 {
    PositionsT1 {
        rows: vec![PositionRowT1 {
            size: Some(0.25),
            entry_price: Some(100_000.0),
            mark_price: Some(101_000.0),
            upnl: Some(250.0),
            liquidation_price: None,
        }],
        totals: Some(Totals {
            upnl: Some(250.0),
            currency: Some("USDT".into()),
        }),
    }
}

#[test]
fn writers_name_the_stops_a_box_places_by_owner_and_key() {
    let writer = StopWriter {
        owner: "auth0|someone".into(),
        lease: "asl:0123abcd".into(),
        covers: vec![StopCover::AutoStop, StopCover::FilledPart],
        asks: false,
    };
    let frame = |writers| BoxFrame::Writers { writers };
    let one = frame(vec![writer.clone()]);
    let wire = serde_json::to_value(&one).unwrap();
    assert_eq!(
        wire,
        json!({"type":"writers","writers":[
            {"owner":"auth0|someone","lease":"asl:0123abcd","covers":["autoStop","filledPart"]}
        ]})
    );
    assert!(serde_json::from_value::<BoxFrame>(wire).unwrap() == one);
    one.validate().unwrap();
    let shown = format!("{one:?}");
    assert!(
        !shown.contains("someone") && !shown.contains("asl:"),
        "{shown}"
    );
    let ended = StopWriter {
        covers: Vec::new(),
        ..writer.clone()
    };
    frame(vec![ended]).validate().unwrap();
    assert_eq!(frame(Vec::new()).validate(), Err(Invalid::Bounds));
    let many = vec![writer.clone(); MAX_WRITERS + 1];
    assert_eq!(frame(many).validate(), Err(Invalid::Bounds));
    for lease in ["", "has space", &"x".repeat(129)] {
        let bad = StopWriter {
            lease: lease.to_owned(),
            ..writer.clone()
        };
        assert_eq!(frame(vec![bad]).validate(), Err(Invalid::Account));
    }
}

/// A box newer than its hub: the kinds both know still count, the new one is passed on as unknown
/// and never reads as an account whose cover ended.
#[test]
fn a_kind_of_stop_newer_than_this_build_costs_neither_its_frame_nor_itself() {
    let wire = json!({"type":"writers","writers":[
        {"owner":"auth0|one","lease":"asl:1","covers":["autoStop","trailingStop"]},
        {"owner":"auth0|two","lease":"asl:2","covers":["trailingStop"]},
    ]});
    let frame = serde_json::from_value::<BoxFrame>(wire).unwrap();
    frame.validate().unwrap();
    let BoxFrame::Writers { writers } = &frame else {
        panic!("a writers frame")
    };
    assert_eq!(writers[0].covers, [StopCover::AutoStop, StopCover::Unknown]);
    assert_eq!(writers[1].covers, [StopCover::Unknown]);
    let passed_on = serde_json::to_value(&frame).unwrap();
    assert_eq!(
        passed_on["writers"][0]["covers"],
        json!(["autoStop", "unknown"])
    );
    assert!(serde_json::from_value::<BoxFrame>(passed_on).unwrap() == frame);
}

#[test]
fn a_box_that_asks_is_answered_with_what_the_page_places() {
    let asks = json!({"type":"writers","writers":[
        {"owner":"auth0|someone","lease":"asl:0123abcd","covers":[],"asks":true}
    ]});
    let frame = serde_json::from_value::<BoxFrame>(asks.clone()).unwrap();
    frame.validate().unwrap();
    assert_eq!(serde_json::to_value(&frame).unwrap(), asks);

    let page = |lease: &str, expires: u64| {
        json!({"type":"pages","pages":[
            {"owner":"auth0|someone","lease":lease,"covers":["autoStop"],"expiresInMs":expires}
        ]})
    };
    let read = |wire| serde_json::from_value::<HubFrame>(wire).unwrap();
    let wire = page("asl:0123abcd", 8_000);
    let answer = read(wire.clone());
    answer.validate().unwrap();
    assert_eq!(serde_json::to_value(&answer).unwrap(), wire);
    let shown = format!("{answer:?}");
    assert!(
        !shown.contains("someone") && !shown.contains("asl:"),
        "{shown}"
    );
    assert_eq!(read(page("", 0)).validate(), Err(Invalid::Account));
    let long = read(page("asl:0123abcd", 60_001));
    assert_eq!(long.validate(), Err(Invalid::Bounds));
    let none = read(json!({"type":"pages","pages":[]}));
    assert_eq!(none.validate(), Err(Invalid::Bounds));
}

#[test]
fn hello_names_box_boot_and_protocol() {
    let hello = BoxFrame::Hello {
        box_id: "exchange-01".into(),
        boot: "3f0c9a1e-0000-4000-8000-000000000001".into(),
        protocol: 1,
    };
    let wire = serde_json::to_value(&hello).unwrap();
    assert_eq!(
        wire,
        json!({"type":"hello","box":"exchange-01","boot":"3f0c9a1e-0000-4000-8000-000000000001","protocol":1})
    );
    assert!(serde_json::from_value::<BoxFrame>(wire).unwrap() == hello);
    hello.validate().unwrap();
    let future = BoxFrame::Hello {
        box_id: "exchange-01".into(),
        boot: "b".into(),
        protocol: 2,
    };
    assert_eq!(future.validate(), Err(Invalid::Bounds));
}

#[test]
fn a_state_frame_carries_one_envelope_and_round_trips() {
    for t1 in [T1::Absent, T1::Present(amounts())] {
        let frame = BoxFrame::State {
            envelope: Box::new(positions(t1)),
        };
        let wire = serde_json::to_value(&frame).unwrap();
        assert_eq!(wire["type"], "state");
        assert_eq!(
            wire.as_object().unwrap().keys().collect::<Vec<_>>(),
            ["envelope", "type"],
            "§7: state {{envelope}}"
        );
        assert_eq!(wire["envelope"]["kind"], "positions");
        assert_eq!(wire["envelope"]["stream"]["ownerEpoch"], 7);
        assert_eq!(
            wire["envelope"]["stream"]["epoch"],
            "exchange-01.tokyo:3f0c:1"
        );
        assert!(serde_json::from_value::<BoxFrame>(wire).unwrap() == frame);
        frame.validate().unwrap();
    }
    let wire = serde_json::to_value(BoxFrame::State {
        envelope: Box::new(positions(T1::Absent)),
    })
    .unwrap();
    assert!(
        wire["envelope"].get("t1").is_none(),
        "without T1 interest the amounts are absent"
    );
}

fn state(event: AccountEventV1) -> BoxFrame {
    BoxFrame::State {
        envelope: Box::new(event),
    }
}

#[test]
fn a_state_frame_needs_its_stream_identity() {
    let mut event = positions(T1::Absent);
    event.meta.stream = None;
    assert_eq!(
        state(event).validate(),
        Err(Invalid::Stream),
        "every link frame says which epoch it is from"
    );
    let mut event = positions(T1::Absent);
    event.meta.stream.as_mut().unwrap().epoch = None;
    assert_eq!(state(event).validate(), Err(Invalid::Stream));
    let mut event = positions(T1::Absent);
    event.meta.stream.as_mut().unwrap().owner_epoch = None;
    assert_eq!(
        state(event).validate(),
        Err(Invalid::Stream),
        "a leased per-account stream names the lease's ownerEpoch"
    );
    for malformed in [
        "box with space:3f0c:1",
        "exchange-01:1",
        "exchange-01:3f0c:1:2",
        "exchange-01:3f0c:0",
        "exchange-01:3f0c:x",
        ":3f0c:1",
        "exchange-01::1",
    ] {
        let mut event = positions(T1::Absent);
        event.meta.stream.as_mut().unwrap().epoch = Some(malformed.into());
        assert_eq!(state(event).validate(), Err(Invalid::Stream), "{malformed}");
    }
}

#[test]
fn the_structured_epoch_binds_the_link_not_every_v1_producer() {
    // NX's delivery fixtures and other producers keep any v1 id as an epoch.
    let mut event = positions(T1::Absent);
    event.meta.stream.as_mut().unwrap().epoch = Some("box01-boot1-1".into());
    event.validate().unwrap();
    assert_eq!(state(event.clone()).validate(), Err(Invalid::Stream));
    event.meta.class = EventClass::Transition;
    let stream = event.meta.stream.as_mut().unwrap();
    stream.seq = Some(1);
    event.body = AccountBody::OrderCancelled {
        t0: tealstreet_events::v1::OrderCancelledT0 {
            symbol: "BTCUSDT".into(),
            side: tealstreet_events::v1::OrderSide::Buy,
            cause: tealstreet_events::v1::CancelCause::User,
        },
    };
    event.validate().unwrap();
    let batch = |event: AccountEventV1| BoxFrame::Events {
        events: vec![event],
    };
    assert_eq!(batch(event.clone()).validate(), Err(Invalid::Stream));
    event.meta.stream.as_mut().unwrap().epoch = Some("exchange-01:3f0c:1".into());
    batch(event).validate().unwrap();
}

#[test]
fn a_link_state_frame_refuses_a_missing_or_null_owner_epoch() {
    let mut wire = serde_json::to_value(state(positions(T1::Absent))).unwrap();
    wire["envelope"]["stream"]
        .as_object_mut()
        .unwrap()
        .remove("ownerEpoch");
    let missing: BoxFrame = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(missing.validate(), Err(Invalid::Stream));
    wire["envelope"]["stream"]["ownerEpoch"] = json!(null);
    let null: BoxFrame = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(null.validate(), Err(Invalid::Stream));
    // Outside the link a v1 envelope may still omit it, as NX's fixtures do.
    let envelope: AccountEventV1 = serde_json::from_value(wire["envelope"].clone()).unwrap();
    envelope.validate().unwrap();
}

#[test]
fn an_owner_level_state_frame_may_send_a_null_owner_epoch() {
    let algos = json!({"type":"state","envelope":{"owner":OWNER,"v":1,"id":"a".repeat(64),
        "class":"state","account":null,"stream":{"ownerEpoch":null},"observedAt":1,
        "source":"system","kind":"algos","t0":{"loaded":true,"ownerEpoch":null,"accounts":[]}}});
    let frame: BoxFrame = serde_json::from_value(algos.clone()).unwrap();
    frame.validate().unwrap();
    let emitted = serde_json::to_value(&frame).unwrap();
    assert_eq!(
        emitted["envelope"]["stream"],
        json!({"ownerEpoch": null}),
        "an emitted owner-level frame states its null ownerEpoch"
    );
}

#[test]
fn an_envelope_with_an_empty_stream_still_parses_outside_the_link() {
    // NX's widget fixture (`events/widget/tests.rs` `position()`) sends `"stream":{}`.
    let mut wire = serde_json::to_value(positions(T1::Absent)).unwrap();
    wire["stream"] = json!({});
    let envelope: AccountEventV1 = serde_json::from_value(wire).unwrap();
    envelope.validate().unwrap();
    assert_eq!(
        state(envelope).validate(),
        Err(Invalid::Stream),
        "the link still needs the epoch and ownerEpoch"
    );
}

#[test]
fn an_unknown_kind_in_a_batch_does_not_refuse_its_siblings() {
    let mut known = positions(T1::Absent);
    known.meta.class = EventClass::Transition;
    known.meta.stream = Some(Stream {
        epoch: Some("exchange-01:3f0c:1".into()),
        owner_epoch: Some(7),
        seq: Some(1),
        as_of_seq: None,
    });
    known.body = AccountBody::OrderCancelled {
        t0: tealstreet_events::v1::OrderCancelledT0 {
            symbol: "BTCUSDT".into(),
            side: tealstreet_events::v1::OrderSide::Buy,
            cause: tealstreet_events::v1::CancelCause::User,
        },
    };
    let mut wire = serde_json::to_value(BoxFrame::Events {
        events: vec![known.clone(), known],
    })
    .unwrap();
    wire["events"][1]["kind"] = json!("order.future");
    wire["events"][1]["t0"] = json!({"anything": true});
    let frame: BoxFrame = serde_json::from_value(wire).unwrap();
    frame.validate().unwrap();
    let BoxFrame::Events { events } = frame else {
        panic!("not events")
    };
    assert!(events[1].body == AccountBody::Unknown);
}

#[test]
fn a_gap_names_its_span_and_is_keyed_by_its_revision() {
    let gap = LinkGap::new(
        OWNER,
        account(),
        "exchange-01:3f0c:1",
        3,
        5,
        "outboxEvicted",
        0,
    );
    let wire = serde_json::to_value(BoxFrame::Gap(gap.clone())).unwrap();
    assert_eq!(
        wire,
        json!({"type":"gap","id":gap.id,"owner":OWNER,"account":{"digest":digest(),"venue":"bybit"},
            "epoch":"exchange-01:3f0c:1","fromSeq":3,"toSeq":5,"reason":"outboxEvicted"})
    );
    assert!(serde_json::from_value::<BoxFrame>(wire).unwrap() == BoxFrame::Gap(gap.clone()));
    BoxFrame::Gap(gap.clone()).validate().unwrap();
    let widened = LinkGap::new(
        OWNER,
        account(),
        "exchange-01:3f0c:1",
        3,
        9,
        "outboxEvicted",
        1,
    );
    assert_ne!(widened.id, gap.id, "a widened gap is a new revision to ack");
    let mut backwards = gap.clone();
    backwards.from_seq = 6;
    assert_eq!(BoxFrame::Gap(backwards).validate(), Err(Invalid::Stream));
    let mut free_text = gap;
    free_text.reason = "the outbox was full".into();
    assert_eq!(BoxFrame::Gap(free_text).validate(), Err(Invalid::Reason));
}

#[test]
fn interest_names_owner_account_stream_cadence_t1_and_lease() {
    let wire = json!({"type":"interest","owner":OWNER,"account":"*","stream":"positions",
        "cadenceMs":60_000,"t1":true,"leaseMs":120_000});
    let frame: HubFrame = serde_json::from_value(wire.clone()).unwrap();
    let HubFrame::Interest(interest) = &frame else {
        panic!("not interest")
    };
    assert_eq!(interest.owner, OWNER);
    assert_eq!(interest.account, None, "`*`: every account the box holds");
    assert_eq!(
        interest.target,
        InterestTarget::Stream(AccountKind::Positions)
    );
    assert_eq!(
        (interest.cadence_ms, interest.t1, interest.lease_ms),
        (60_000, true, 120_000)
    );
    frame.validate().unwrap();
    assert_eq!(serde_json::to_value(&frame).unwrap(), wire);

    let one = json!({"type":"interest","owner":OWNER,"account":digest(),"stream":"positions",
        "cadenceMs":60_000,"t1":false,"leaseMs":0});
    let frame: HubFrame = serde_json::from_value(one.clone()).unwrap();
    let HubFrame::Interest(interest) = &frame else {
        panic!("not interest")
    };
    assert_eq!(interest.account.as_deref(), Some(digest().as_str()));
    frame.validate().unwrap();
    assert_eq!(serde_json::to_value(&frame).unwrap(), one);
}

#[test]
fn interest_may_name_transition_kinds_instead_of_a_stream() {
    let wire = json!({"type":"interest","owner":OWNER,"account":"*","kinds":["fill","order.rejected"],
        "cadenceMs":60_000,"t1":true,"leaseMs":120_000});
    let frame: HubFrame = serde_json::from_value(wire.clone()).unwrap();
    let HubFrame::Interest(interest) = &frame else {
        panic!("not interest")
    };
    assert_eq!(
        interest.target,
        InterestTarget::Kinds(vec![AccountKind::Fill, AccountKind::OrderRejected])
    );
    frame.validate().unwrap();
    assert_eq!(serde_json::to_value(&frame).unwrap(), wire);
    let neither = json!({"type":"interest","owner":OWNER,"account":"*",
        "cadenceMs":60_000,"t1":true,"leaseMs":120_000});
    assert!(serde_json::from_value::<HubFrame>(neither).is_err());
    let both = json!({"type":"interest","owner":OWNER,"account":"*","stream":"positions",
        "kinds":["fill"],"cadenceMs":60_000,"t1":true,"leaseMs":120_000});
    assert!(
        serde_json::from_value::<HubFrame>(both).is_err(),
        "exactly one selector, never one silently winning"
    );
    for nulled in [
        json!({"stream":"positions","kinds":null}),
        json!({"kinds":["fill"],"stream":null}),
        json!({"stream":null}),
        json!({"kinds":null}),
    ] {
        let mut frame = json!({"type":"interest","owner":OWNER,"account":"*",
            "cadenceMs":60_000,"t1":true,"leaseMs":120_000});
        for (key, value) in nulled.as_object().unwrap() {
            frame[key] = value.clone();
        }
        assert!(
            serde_json::from_value::<HubFrame>(frame).is_err(),
            "a null selector key is refused: {nulled}"
        );
    }
    let additive = json!({"type":"interest","owner":OWNER,"account":"*","stream":"positions",
        "cadenceMs":60_000,"t1":true,"leaseMs":120_000,"later":{"field":1}});
    serde_json::from_value::<HubFrame>(additive)
        .unwrap()
        .validate()
        .unwrap();
}

#[test]
fn interest_outside_its_bounds_is_invalid() {
    let base = Interest {
        owner: OWNER.into(),
        account: None,
        target: InterestTarget::Stream(AccountKind::Positions),
        cadence_ms: 60_000,
        t1: false,
        lease_ms: 120_000,
    };
    let check = |change: fn(&mut Interest), why| {
        let mut interest = base.clone();
        change(&mut interest);
        assert_eq!(HubFrame::Interest(interest).validate(), Err(why));
    };
    check(
        |i| i.target = InterestTarget::Stream(AccountKind::Fill),
        Invalid::Class,
    );
    check(|i| i.target = InterestTarget::Kinds(vec![]), Invalid::Class);
    check(
        |i| i.target = InterestTarget::Kinds(vec![AccountKind::Positions]),
        Invalid::Class,
    );
    check(|i| i.cadence_ms = 999, Invalid::Bounds);
    check(|i| i.cadence_ms = 3_600_001, Invalid::Bounds);
    check(|i| i.lease_ms = 120_001, Invalid::Bounds);
    check(
        |i| i.account = Some("not-a-digest".into()),
        Invalid::Account,
    );
    check(|i| i.owner = String::new(), Invalid::Owner);
    let wire = json!({"type":"interest","owner":OWNER,"account":"","stream":"positions",
        "cadenceMs":60_000,"t1":false,"leaseMs":0});
    let frame: HubFrame = serde_json::from_value(wire).unwrap();
    assert_eq!(frame.validate(), Err(Invalid::Account));
}

#[test]
fn ack_slow_and_unknown_hub_frames() {
    let ack: HubFrame = serde_json::from_value(json!({"type":"ack","ids":["a".repeat(64)],
        "refused":[{"id":"c".repeat(64),"reason":"notOwner"}]}))
    .unwrap();
    assert!(
        ack == HubFrame::Ack {
            ids: vec!["a".repeat(64)],
            refused: vec![LinkRefusal {
                id: "c".repeat(64),
                reason: "notOwner".into(),
            }],
        }
    );
    ack.validate().unwrap();
    let bare: HubFrame = serde_json::from_value(json!({"type":"ack","ids":[]})).unwrap();
    assert!(
        bare == HubFrame::Ack {
            ids: vec![],
            refused: vec![]
        }
    );
    let slow: HubFrame =
        serde_json::from_value(json!({"type":"slow","stateFloorMs":5_000})).unwrap();
    assert!(
        slow == HubFrame::Slow {
            state_floor_ms: 5_000
        }
    );
    slow.validate().unwrap();
    assert_eq!(
        HubFrame::Slow {
            state_floor_ms: 3_600_001
        }
        .validate(),
        Err(Invalid::Bounds)
    );
    let later: HubFrame =
        serde_json::from_value(json!({"type":"rewind","owner":OWNER,"fromMs":1})).unwrap();
    assert!(
        later == HubFrame::Unknown,
        "a frame this build does not know is ignored"
    );
}

#[test]
fn debug_never_prints_the_owner_or_an_amount() {
    let frames = [
        format!(
            "{:?}",
            BoxFrame::State {
                envelope: Box::new(positions(T1::Present(amounts())))
            }
        ),
        format!(
            "{:?}",
            BoxFrame::Gap(LinkGap::new(
                OWNER,
                account(),
                "e:1",
                1,
                1,
                "outboxEvicted",
                0
            ))
        ),
        format!(
            "{:?}",
            HubFrame::Interest(Interest {
                owner: OWNER.into(),
                account: Some(digest()),
                target: InterestTarget::Stream(AccountKind::Positions),
                cadence_ms: 60_000,
                t1: true,
                lease_ms: 120_000,
            })
        ),
    ];
    for text in frames {
        assert!(!text.contains("auth0"), "{text}");
        assert!(!text.contains("250"), "{text}");
        assert!(!text.contains(&digest()), "{text}");
    }
}

fn epoch_job() -> EpochJob {
    EpochJob {
        job_id: "twap-1".into(),
        venue: "bybit".into(),
        symbol: Some("BTCUSDT".into()),
        side: Some(OrderSide::Buy),
        algo: AlgoType::Twap,
    }
}

#[test]
fn an_epoch_frame_names_its_resident_jobs_and_revision() {
    let start = LinkEpoch::running(
        OWNER,
        account(),
        "exchange-01:3f0c:1",
        Some(7),
        1,
        1_765_800_000_000,
        vec![epoch_job()],
    );
    let wire = serde_json::to_value(BoxFrame::Epoch(start.clone())).unwrap();
    assert_eq!(
        wire,
        json!({"type":"epoch","id":start.id,"owner":OWNER,
            "account":{"digest":digest(),"venue":"bybit"},"epoch":"exchange-01:3f0c:1",
            "ownerEpoch":7,"revision":1,"started":1_765_800_000_000u64,"status":"running",
            "jobs":[{"jobId":"twap-1","venue":"bybit","symbol":"BTCUSDT","side":"buy","type":"twap"}],
            "jobCount":1})
    );
    assert!(serde_json::from_value::<BoxFrame>(wire).unwrap() == BoxFrame::Epoch(start.clone()));
    BoxFrame::Epoch(start.clone()).validate().unwrap();
    assert_eq!(
        start.id,
        LinkEpoch::frame_id(OWNER, &digest(), "exchange-01:3f0c:1", 1)
    );

    let end = start
        .clone()
        .ended(2, 1_765_800_009_000, EpochEnd::Fence, vec![epoch_job()]);
    assert_ne!(end.id, start.id, "every revision is its own id to ack");
    assert_eq!(
        end.clean,
        Some(false),
        "a fence that found a running job is not clean"
    );
    let wire = serde_json::to_value(BoxFrame::Epoch(end.clone())).unwrap();
    assert_eq!(wire["status"], "ended");
    assert_eq!(wire["end"], "fence");
    assert_eq!(wire["endedAt"], 1_765_800_009_000u64);
    assert_eq!(wire["clean"], false);
    BoxFrame::Epoch(end.clone()).validate().unwrap();
    let emptied = start.clone().ended(2, 1, EpochEnd::Stop, Vec::new());
    assert_eq!(emptied.clean, Some(true));
    assert_eq!(emptied.job_count, 0);
}

#[test]
fn an_epoch_frame_refuses_bad_shapes() {
    let start = LinkEpoch::running(OWNER, account(), "exchange-01:3f0c:1", None, 1, 1, vec![]);
    BoxFrame::Epoch(start.clone()).validate().unwrap();
    let mut no_revision = start.clone();
    no_revision.revision = 0;
    assert_eq!(
        BoxFrame::Epoch(no_revision).validate(),
        Err(Invalid::Stream)
    );
    let mut bad_epoch = start.clone();
    bad_epoch.epoch = "free text".into();
    assert_eq!(BoxFrame::Epoch(bad_epoch).validate(), Err(Invalid::Stream));
    let mut half_ended = start.clone();
    half_ended.clean = Some(true);
    assert_eq!(BoxFrame::Epoch(half_ended).validate(), Err(Invalid::Stream));
    let mut free_text_job = start.clone();
    free_text_job.jobs = vec![EpochJob {
        job_id: "a job with spaces".into(),
        ..epoch_job()
    }];
    free_text_job.job_count = 1;
    assert_eq!(BoxFrame::Epoch(free_text_job).validate(), Err(Invalid::Id));
    let mut undercounted = start.clone();
    undercounted.jobs = vec![epoch_job(), epoch_job()];
    undercounted.job_count = 1;
    assert_eq!(
        BoxFrame::Epoch(undercounted).validate(),
        Err(Invalid::Bounds)
    );
    let many: Vec<_> = (0..MAX_EPOCH_JOBS + 1).map(|_| epoch_job()).collect();
    let capped = LinkEpoch::running(OWNER, account(), "exchange-01:3f0c:1", None, 1, 1, many);
    assert_eq!(capped.jobs.len(), MAX_EPOCH_JOBS, "the list is capped");
    assert_eq!(
        capped.job_count as usize,
        MAX_EPOCH_JOBS + 1,
        "the count stays true"
    );
    BoxFrame::Epoch(capped).validate().unwrap();
    assert!(!format!("{:?}", BoxFrame::Epoch(start)).contains(OWNER));
}

#[test]
fn a_shutdown_warning_carries_its_deadline() {
    let t0: ShutdownT0 =
        serde_json::from_value(json!({"cause":"noClient48h","deadline":1_765_800_000_000u64}))
            .unwrap();
    assert_eq!(t0.deadline, Some(1_765_800_000_000));
    let older: ShutdownT0 = serde_json::from_value(json!({"cause":"noClient48h"})).unwrap();
    assert_eq!(older.deadline, None);
    assert_eq!(
        serde_json::to_value(&older).unwrap(),
        json!({"cause":"noClient48h"})
    );
}

const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

#[test]
fn replay_frame_spelling_and_bounds() {
    let wire = json!({"type":"replay","owner":OWNER,"account":DIGEST,
        "fromMs":1_700_000_000_000u64,"toMs":1_700_000_600_000u64});
    let frame: HubFrame = serde_json::from_value(wire.clone()).unwrap();
    assert!(
        frame
            == HubFrame::Replay(LinkReplay {
                owner: OWNER.into(),
                account: DIGEST.into(),
                from_ms: 1_700_000_000_000,
                to_ms: 1_700_000_600_000,
            })
    );
    assert_eq!(serde_json::to_value(&frame).unwrap(), wire);
    frame.validate().unwrap();
    let debug = format!("{frame:?}");
    assert!(!debug.contains(OWNER), "{debug}");

    let invalid = |edit: fn(&mut LinkReplay), why: Invalid| {
        let mut replay = LinkReplay {
            owner: OWNER.into(),
            account: DIGEST.into(),
            from_ms: 1_000,
            to_ms: 2_000,
        };
        edit(&mut replay);
        assert_eq!(HubFrame::Replay(replay).validate(), Err(why));
    };
    invalid(|r| r.owner = String::new(), Invalid::Owner);
    invalid(|r| r.account = "*".into(), Invalid::Account);
    invalid(|r| r.to_ms = r.from_ms, Invalid::Bounds);
    invalid(|r| r.to_ms = r.from_ms - 1, Invalid::Bounds);
    invalid(
        |r| r.to_ms = r.from_ms + MAX_REPLAY_WINDOW_MS + 1,
        Invalid::Bounds,
    );
    let widest = LinkReplay {
        owner: OWNER.into(),
        account: DIGEST.into(),
        from_ms: 1_000,
        to_ms: 1_000 + MAX_REPLAY_WINDOW_MS,
    };
    HubFrame::Replay(widest).validate().unwrap();
    // Every field is required: a replay without its account names nothing to read.
    let partial = json!({"type":"replay","owner":OWNER,"fromMs":1,"toMs":2});
    assert!(serde_json::from_value::<HubFrame>(partial).is_err());
}

#[test]
fn replayed_fill_keys_never_meet_live_keys() {
    let key = replayed_fill_key("BTCUSDT", "o123", "exec-9");
    assert_eq!(key, "replay\0BTCUSDT\0o123\0exec-9");
    assert_ne!(key, replayed_fill_key("BTCUSDT", "o123", "exec-10"));
    assert_ne!(key, replayed_fill_key("BTCUSDT", "o1230", "exec-9"));
    // A live fill's key starts with its symbol, never with the replay prefix.
    let live = "BTCUSDT\0o123\0filled";
    assert_ne!(
        event_id(OWNER, DIGEST, AccountKind::Fill, &key),
        event_id(OWNER, DIGEST, AccountKind::Fill, live)
    );
}
