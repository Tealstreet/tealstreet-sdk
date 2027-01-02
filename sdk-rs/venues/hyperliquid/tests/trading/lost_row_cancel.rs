//! A cancel of an order whose row a snapshot dropped while it was open still reaches
//! Hyperliquid, by the row's kept copy (AGT-394, TEAL-289; Sentry "requires its
//! market"). A rowless id with no copy is refused unsent and never guessed onto an
//! asset (TEAL-23).
use super::*;
use safe_cex_engine::Outcome;
use safe_cex_engine::model::OrderStatus;

const STOP: &str = r#"{"channel":"orderUpdates","data":[{"order":{"coin":"BTC","oid":9,"side":"A","limitPx":"80","triggerPx":"80","origSz":"0","sz":"0","reduceOnly":true,"orderType":"Stop Market","isTrigger":true,"isPositionTpsl":true},"status":"open"}]}"#;
const CANCELLED: &str =
    r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":["success"]}}}"#;

fn cancel(e: &mut Engine<Hyperliquid>, command: u32, id: &str) {
    e.handle(
        2000.0,
        Event::Command(Command::CancelOrders {
            command,
            ids: vec![id.into()],
        }),
    );
}

fn failed(actions: &[Action], command: u32) -> Option<&safe_cex_engine::VenueError> {
    actions.iter().find_map(|a| match a {
        Action::Notice(Notice::CommandFailed { command: id, error }) if *id == command => {
            Some(error)
        }
        _ => None,
    })
}

fn done(actions: &[Action], command: u32) -> bool {
    actions.iter().any(
        |a| matches!(a, Action::Notice(Notice::CommandDone { command: id, .. }) if *id == command),
    )
}

fn writes(actions: &[Action]) -> usize {
    actions
        .iter()
        .filter(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange")))
        .count()
}

/// A ready engine whose open BTC row (`frame`) a snapshot then dropped.
fn dropped(frame: &str) -> Engine<Hyperliquid> {
    let (mut e, socket) = ready("disabled");
    message(&mut e, socket, 1900.0, frame);
    assert!(e.store().order("9").is_some());
    e.store_mut().set_orders(vec![]);
    assert!(e.store().lost_order("9").is_some());
    e.drain_plain().for_each(drop);
    e
}

fn dropped_limit() -> Engine<Hyperliquid> {
    let (mut e, socket) = ready("disabled");
    open_order(&mut e, socket, 1900.0);
    e.store_mut().set_orders(vec![]);
    assert!(e.store().lost_order("9").is_some());
    e.drain_plain().for_each(drop);
    e
}

fn page(frames: &[&[u8]]) -> Engine<Hyperliquid> {
    let mut e = private_engine(
        safe_cex_venue_hyperliquid::Options {
            key: Some("0x14791697260e4c9a71f18484c9f997b308e59325".into()),
            ..safe_cex_venue_hyperliquid::Options::default()
        },
        TEST_SECRET.into(),
        false,
    );
    e.set_frame_fed().unwrap();
    e.start(1000.0);
    for _ in 0..20 {
        let actions = prepared_now(&mut e);
        if actions.is_empty() {
            break;
        }
        for action in actions {
            if let Action::Http(r) = action {
                let body = match kind(&r).as_str() {
                    "metaAndAssetCtxs" => META.to_owned(),
                    "perpDexs" => "[null]".into(),
                    other => panic!("frame-fed start read {other}"),
                };
                reply(&mut e, &r, 200, &body);
            }
        }
    }
    for frame in frames {
        e.apply_frame(1500.0, frame, true).unwrap();
    }
    e.drain_plain().for_each(drop);
    e
}

#[test]
fn a_dropped_open_limit_is_cancelled_on_its_own_asset() {
    let mut e = dropped_limit();
    cancel(&mut e, 7, "9");
    let request = write(&mut e);
    assert_eq!(body(&request)["action"]["type"], "cancel");
    assert_eq!(
        body(&request)["action"]["cancels"][0],
        serde_json::json!({"a":0,"o":9})
    );
    reply_at(&mut e, &request, 2001.0, CANCELLED);
    let actions = fire_timers(&mut e);
    assert!(done(&actions, 7), "{actions:?}");
    assert!(e.store().lost_order("9").is_none());
}

/// Hyperliquid's "never placed, already canceled, or filled" proves it already
/// ended: the copy goes, and the cancel answers as a listed row's does.
#[test]
fn a_dropped_row_the_venue_no_longer_has_ends_its_copy() {
    let mut e = dropped_limit();
    cancel(&mut e, 7, "9");
    let request = write(&mut e);
    reply_at(
        &mut e,
        &request,
        2001.0,
        r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":[{"error":"Order was never placed, already canceled, or filled. asset=0"}]}}}"#,
    );
    let actions = fire_timers(&mut e);
    assert!(!done(&actions, 7), "held for the final status: {actions:?}");
    let read = cancel_after_fill::status_read(&actions).expect("its final status");
    support::answer_final(&mut e, &read, "canceled", 1., 1.);
    let actions = fire_timers(&mut e);
    let actions = support::answer_open_orders(&mut e, &actions, &[]);
    assert!(done(&actions, 7), "{actions:?}");
    assert!(e.store().lost_order("9").is_none());
    assert!(e.store().order("9").is_none());
}

/// An unknown cancel of a kept copy is never resent: the copy stays for the census.
#[test]
fn an_unknown_cancel_of_a_dropped_row_is_not_resent() {
    let mut e = dropped_limit();
    cancel(&mut e, 7, "9");
    let request = write(&mut e);
    e.handle(
        2001.0,
        Event::HttpFailed {
            request: request.id,
            error: "connection reset",
        },
    );
    let mut actions = fire_timers(&mut e);
    actions.extend(advance_packet_timers(&mut e, Vec::new(), 20_000.0));
    assert_eq!(
        failed(&actions, 7).and_then(|error| error.outcome),
        Some(Outcome::Unknown),
        "{actions:?}"
    );
    assert_eq!(writes(&actions), 0, "never resent: {actions:?}");
    assert!(e.store().lost_order("9").is_some());
}

/// An Unknown or refused cancel of a dropped whole-position stop (size 0) keeps its
/// kept copy, so the user can still cancel it.
#[test]
fn an_unknown_or_refused_cancel_keeps_a_dropped_whole_position_stop() {
    for refused in [false, true] {
        let mut e = dropped(STOP);
        cancel(&mut e, 8, "9");
        let request = write(&mut e);
        if refused {
            reply_at(
                &mut e,
                &request,
                2001.0,
                r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":[{"error":"Too many cancels"}]}}}"#,
            );
        } else {
            e.handle(
                2001.0,
                Event::HttpFailed {
                    request: request.id,
                    error: "connection reset",
                },
            );
        }
        let actions = fire_timers(&mut e);
        assert!(failed(&actions, 8).is_some(), "{refused}: {actions:?}");
        assert_eq!(writes(&actions), 0, "{refused}: never resent");
        assert!(
            e.store().lost_order("9").is_some(),
            "{refused}: the copy stays"
        );
    }
}

#[test]
fn a_rowless_id_with_no_copy_is_refused_unsent_and_says_so_plainly() {
    let (mut e, _) = ready("disabled");
    e.drain_plain().for_each(drop);
    cancel(&mut e, 9, "77");
    let actions = fire_timers(&mut e);
    assert_eq!(writes(&actions), 0, "{actions:?}");
    let error = failed(&actions, 9).expect("a refusal");
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert!(
        error.message.contains("isn’t among your open orders"),
        "{}",
        error.message
    );
}

/// A named cancel of a dropped row goes by the kept copy's own asset, never the
/// name's (TEAL-23).
#[test]
fn a_named_cancel_of_a_dropped_row_goes_by_its_kept_copy() {
    let mut e = dropped_limit();
    e.handle(
        2000.0,
        Event::Command(Command::CancelOrdersWithSymbols {
            command: 11,
            orders: vec![safe_cex_engine::model::CancelOrderRef {
                id: "9".into(),
                symbol: "ETH-PERP".into(),
            }],
            own_orders: false,
        }),
    );
    let request = write(&mut e);
    assert_eq!(
        body(&request)["action"]["cancels"][0],
        serde_json::json!({"a":0,"o":9})
    );
}

/// The page engine drops a row when a later source snapshot omits it; the user's
/// cancel of the row it still shows reaches Hyperliquid.
#[test]
fn a_page_engine_cancels_a_row_a_later_snapshot_dropped() {
    let (mut source, socket) = ready("disabled");
    open_order(&mut source, socket, 1200.0);
    let listed = source.snapshot_frame(1500.0).to_vec();
    source.store_mut().set_orders(vec![]);
    let without = source.snapshot_frame(1500.0).to_vec();
    let mut e = page(&[&listed, &without]);
    assert!(e.store().order("9").is_none());
    cancel(&mut e, 7, "9");
    let request = write(&mut e);
    assert_eq!(
        body(&request)["action"]["cancels"][0],
        serde_json::json!({"a":0,"o":9})
    );
}

/// A source snapshot without its orders leaves the page engine with none loaded: a
/// rowless id is "still loading", not "not found". A row it dropped on the way still
/// reaches Hyperliquid from its kept copy.
#[test]
fn a_page_engine_without_its_sources_orders_says_they_are_still_loading() {
    let (mut source, socket) = ready("disabled");
    open_order(&mut source, socket, 1200.0);
    let listed = source.snapshot_frame(1500.0).to_vec();
    source.store_mut().reset_account();
    let unloaded = source.snapshot_frame(1500.0).to_vec();
    let mut e = page(&[&listed, &unloaded]);
    assert!(!e.store().loaded().orders);
    cancel(&mut e, 9, "77");
    let actions = fire_timers(&mut e);
    assert_eq!(writes(&actions), 0, "{actions:?}");
    let error = failed(&actions, 9).expect("a refusal");
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert!(error.message.contains("still loading"), "{}", error.message);
    cancel(&mut e, 10, "9");
    // An unloaded list cannot say whether the order carries a stop, so it is read first (TEAL-1267).
    for (name, body) in [
        ("userRole", r#"{"role":"user"}"#),
        ("frontendOpenOrders", "[]"),
    ] {
        let actions = fire_timers(&mut e);
        assert_eq!(writes(&actions), 0, "{actions:?}");
        let read = actions.iter().find_map(|a| match a {
            Action::Http(r) if kind(r) == name => Some(r.clone()),
            _ => None,
        });
        reply(
            &mut e,
            &read.unwrap_or_else(|| panic!("{name}: {actions:?}")),
            200,
            body,
        );
    }
    write(&mut e);
}

#[test]
fn named_cancels_use_loading_aware_refusals_without_sending() {
    for loaded in [false, true] {
        let (mut source, _) = ready("disabled");
        if !loaded {
            source.store_mut().reset_account();
        }
        let frame = source.snapshot_frame(1500.0).to_vec();
        let mut e = page(&[&frame]);
        e.handle(
            2000.0,
            Event::Command(Command::CancelOrdersWithSymbols {
                command: 12,
                orders: vec![safe_cex_engine::model::CancelOrderRef {
                    id: "77".into(),
                    symbol: "BTC-PERP".into(),
                }],
                own_orders: false,
            }),
        );
        let actions = fire_timers(&mut e);
        assert_eq!(writes(&actions), 0, "{actions:?}");
        let error = failed(&actions, 12).expect("a refusal");
        assert_eq!(error.outcome, Some(Outcome::NotSent));
        let wording = if loaded {
            "isn’t among your open orders"
        } else {
            "Open orders are still loading"
        };
        assert!(error.message.contains(wording), "{error:?}");
    }
}

/// Pending local status is not evidence of a cancel outcome. Only the venue's
/// success may retire the copy; an Unknown or refusal leaves its identity usable.
#[test]
fn pending_copies_survive_unconfirmed_cancels_and_end_on_success() {
    for status in [OrderStatus::Creating, OrderStatus::Updating] {
        for answer in [None, Some("refused"), Some("success")] {
            let (mut e, socket) = ready("disabled");
            open_order(&mut e, socket, 1900.0);
            e.store_mut().set_order_status("9", status);
            e.store_mut().set_orders(vec![]);
            assert_eq!(e.store().lost_order("9").unwrap().status, status);
            e.drain_plain().for_each(drop);
            cancel(&mut e, 13, "9");
            let request = write(&mut e);
            match answer {
                None => e.handle(
                    2001.0,
                    Event::HttpFailed {
                        request: request.id,
                        error: "connection reset",
                    },
                ),
                Some("refused") => reply_at(
                    &mut e,
                    &request,
                    2001.0,
                    r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":[{"error":"Too many cancels"}]}}}"#,
                ),
                Some(_) => reply_at(&mut e, &request, 2001.0, CANCELLED),
            }
            let mut actions = fire_timers(&mut e);
            actions.extend(advance_packet_timers(&mut e, Vec::new(), 20_000.0));
            assert_eq!(writes(&actions), 0, "never resent: {actions:?}");
            if answer == Some("success") {
                assert!(done(&actions, 13), "{actions:?}");
                assert!(e.store().lost_order("9").is_none());
            } else {
                assert!(!done(&actions, 13), "{actions:?}");
                let error = failed(&actions, 13).expect("cancel did not succeed");
                if answer.is_none() {
                    assert_eq!(error.outcome, Some(Outcome::Unknown));
                }
                assert_eq!(e.store().lost_order("9").unwrap().status, status);
                assert!(e.store().order("9").is_none());
            }
        }
    }
}
