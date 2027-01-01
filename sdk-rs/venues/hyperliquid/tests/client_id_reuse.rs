//! TEAL-48: HL accepts a cloid already on a live order, so a second placement with it
//! would leave two live orders sharing one client ID. It is refused before any write.
mod support;
use safe_cex_engine::model::PlaceOrderOpts;
use safe_cex_engine::{
    Action, Command, CommandId, Engine, Event, HttpRequest, Notice, Outcome, VenueError,
};
use safe_cex_venue_hyperliquid::Hyperliquid;
use serde_json::json;
use support::*;

const CLOID: &str = "0x0000000000000000000000000000000c";
const OTHER: &str = "0x0000000000000000000000000000000d";

fn limit(cloid: &str, price: f64) -> PlaceOrderOpts {
    serde_json::from_value(json!({
        "symbol":"BTC-PERP","type":"limit","side":"buy","price":price,"amount":1,"clientOrderId":cloid
    }))
    .unwrap()
}
fn place(e: &mut Engine<Hyperliquid>, command: CommandId, orders: Vec<PlaceOrderOpts>) {
    // Never earlier than the last event: a placement follows the frames before it.
    let now = safe_cex_engine::test_support::dispatch_now(e).max(2001.0);
    e.handle(
        now,
        Event::Command(Command::PlaceOrders { command, orders }),
    );
}
// Follow only emitted readiness/pacing timers, never the live 20-second call timeout.
fn fire_timers(e: &mut Engine<Hyperliquid>) -> Vec<Action> {
    let actions = e.drain_plain().collect();
    let end = safe_cex_engine::test_support::dispatch_now(e) + 334.0;
    advance_packet_timers(e, actions, end)
}
fn writes(actions: &[Action]) -> Vec<HttpRequest> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Http(r) if r.url.ends_with("/exchange") => Some(r.clone()),
            _ => None,
        })
        .collect()
}
fn failed(actions: &[Action], command: CommandId) -> Option<VenueError> {
    actions.iter().find_map(|a| match a {
        Action::Notice(Notice::CommandFailed { command: c, error }) if *c == command => {
            Some(error.clone())
        }
        _ => None,
    })
}
fn resting(oid: u64, cloid: &str) -> String {
    json!({"status":"ok","response":{"type":"order","data":{"statuses":[
        {"resting":{"oid":oid,"cloid":cloid}}
    ]}}})
    .to_string()
}
fn refused_unsent(actions: &[Action], command: CommandId) {
    let error = failed(actions, command).unwrap_or_else(|| panic!("{actions:?}"));
    assert_eq!(error.outcome, Some(Outcome::NotSent), "{error:?}");
    assert!(error.message.contains(CLOID), "{error:?}");
}

#[test]
fn a_placement_queued_behind_an_unstored_placement_of_its_client_id_is_not_sent() {
    let (mut e, _) = ready("disabled");
    place(&mut e, 7, vec![limit(CLOID, 80.0)]);
    let first = writes(&fire_timers(&mut e));
    assert_eq!(first.len(), 1, "{first:?}");
    // The first is out and not yet stored when the second arrives.
    place(&mut e, 8, vec![limit(CLOID, 81.0)]);
    let mut actions = fire_timers(&mut e);
    reply(&mut e, &first[0], 200, &resting(12, CLOID));
    actions.extend(fire_timers(&mut e));
    refused_unsent(&actions, 8);
    assert!(writes(&actions).is_empty(), "{actions:?}");
}

#[test]
fn a_batch_queued_behind_an_unstored_placement_of_one_of_its_client_ids_is_not_sent() {
    let (mut e, _) = ready("disabled");
    place(&mut e, 7, vec![limit(CLOID, 80.0)]);
    let first = writes(&fire_timers(&mut e));
    assert_eq!(first.len(), 1, "{first:?}");
    place(&mut e, 8, vec![limit(OTHER, 79.0), limit(CLOID, 81.0)]);
    let mut actions = fire_timers(&mut e);
    reply(&mut e, &first[0], 200, &resting(12, CLOID));
    actions.extend(fire_timers(&mut e));
    refused_unsent(&actions, 8);
    assert!(writes(&actions).is_empty(), "{actions:?}");
}

#[test]
fn a_placement_whose_client_id_went_live_while_it_waited_is_not_sent() {
    let (mut e, socket) = ready("disabled");
    place(&mut e, 7, vec![limit(OTHER, 80.0)]);
    let first = writes(&fire_timers(&mut e));
    assert_eq!(first.len(), 1, "{first:?}");
    // Nothing holds the cloid at admission; another session's order takes it while it waits.
    place(&mut e, 8, vec![limit(CLOID, 81.0)]);
    let mut actions = fire_timers(&mut e);
    assert!(failed(&actions, 8).is_none(), "admitted: {actions:?}");
    let frame = json!({"channel":"orderUpdates","data":[{"order":{"coin":"BTC","oid":50,
        "cloid":CLOID,"side":"B","limitPx":"70","origSz":"1","sz":"1","reduceOnly":false,
        "orderType":"Limit","tif":"Gtc"},"status":"open"}]});
    message(&mut e, socket, 2100.0, &frame.to_string());
    reply(&mut e, &first[0], 200, &resting(12, OTHER));
    actions.extend(fire_timers(&mut e));
    refused_unsent(&actions, 8);
    assert!(writes(&actions).is_empty(), "{actions:?}");
}

/// Sends a BTC-PERP limit with `CLOID` whose answer is lost, so it may be live unstored.
fn unknown_placement(e: &mut Engine<Hyperliquid>) {
    place(e, 7, vec![limit(CLOID, 80.0)]);
    let first = writes(&fire_timers(e));
    assert_eq!(first.len(), 1, "{first:?}");
    reply(e, &first[0], 503, "unavailable");
    let actions = fire_timers(e);
    let error = failed(&actions, 7).expect("reported");
    assert_eq!(error.outcome, Some(Outcome::Unknown), "{error:?}");
}

#[test]
fn an_unknown_placement_holds_its_client_id_on_another_symbol() {
    // The uncertain-placement fence is per symbol; a cloid is account-wide on HL.
    let (mut e, _) = ready("disabled");
    unknown_placement(&mut e);
    let eth: PlaceOrderOpts = serde_json::from_value(json!({
        "symbol":"ETH-PERP","type":"limit","side":"buy","price":1,"amount":20,"clientOrderId":CLOID
    }))
    .unwrap();
    place(&mut e, 8, vec![eth]);
    let actions = fire_timers(&mut e);
    refused_unsent(&actions, 8);
    assert!(writes(&actions).is_empty(), "{actions:?}");
}

#[test]
fn an_unknown_placement_holds_its_client_id_against_an_enforced_close() {
    // An enforced reduce-only close passes the uncertain-placement fence.
    let (mut e, _) = ready("disabled");
    unknown_placement(&mut e);
    let close: PlaceOrderOpts = serde_json::from_value(json!({
        "symbol":"BTC-PERP","type":"limit","side":"sell","price":120,"amount":1,
        "reduceOnly":true,"clientOrderId":CLOID
    }))
    .unwrap();
    place(&mut e, 8, vec![close]);
    let actions = fire_timers(&mut e);
    refused_unsent(&actions, 8);
    assert!(writes(&actions).is_empty(), "{actions:?}");
}

fn full_position_stop(cloid: &str) -> PlaceOrderOpts {
    serde_json::from_value(json!({
        "symbol":"BTC-PERP","type":"stop_market","side":"sell","price":80,"amount":0,
        "reduceOnly":true,"clientOrderId":cloid
    }))
    .unwrap()
}
const WAITING: &str =
    r#"{"status":"ok","response":{"type":"order","data":{"statuses":["waitingForTrigger"]}}}"#;
const CANCELLED: &str =
    r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":["success"]}}}"#;

#[test]
fn a_placement_after_an_accepted_full_position_stop_of_its_client_id_is_not_sent() {
    // HL acknowledges a full-position trigger with no oid, so no row is stored yet.
    let (mut e, _) = ready("disabled");
    place(&mut e, 7, vec![full_position_stop(CLOID)]);
    let first = writes(&fire_timers(&mut e));
    assert_eq!(first.len(), 1, "{first:?}");
    reply(&mut e, &first[0], 200, WAITING);
    let actions = fire_timers(&mut e);
    assert!(failed(&actions, 7).is_none(), "{actions:?}");
    place(&mut e, 8, vec![limit(CLOID, 81.0)]);
    let actions = fire_timers(&mut e);
    refused_unsent(&actions, 8);
    assert!(writes(&actions).is_empty(), "{actions:?}");
}

#[test]
fn a_placement_queued_behind_a_full_position_stop_of_its_client_id_is_not_sent() {
    let (mut e, _) = ready("disabled");
    place(&mut e, 7, vec![full_position_stop(CLOID)]);
    let first = writes(&fire_timers(&mut e));
    assert_eq!(first.len(), 1, "{first:?}");
    place(&mut e, 8, vec![limit(CLOID, 81.0)]);
    let mut actions = fire_timers(&mut e);
    reply(&mut e, &first[0], 200, WAITING);
    actions.extend(fire_timers(&mut e));
    refused_unsent(&actions, 8);
    assert!(writes(&actions).is_empty(), "{actions:?}");
}

#[test]
fn a_rejected_placement_frees_its_client_id_for_a_retry() {
    let (mut e, _) = ready("disabled");
    place(&mut e, 7, vec![limit(CLOID, 80.0)]);
    let first = writes(&fire_timers(&mut e));
    reply(
        &mut e,
        &first[0],
        200,
        &json!({"status":"ok","response":{"type":"order","data":{"statuses":[
            {"error":"Insufficient margin to place order. asset=0"}
        ]}}})
        .to_string(),
    );
    let actions = fire_timers(&mut e);
    assert_eq!(
        failed(&actions, 7).expect("refused").outcome,
        Some(Outcome::Rejected)
    );
    // Nothing rests under the cloid, so the caller may place with it again.
    place(&mut e, 8, vec![limit(CLOID, 79.0)]);
    let actions = fire_timers(&mut e);
    assert!(failed(&actions, 8).is_none(), "{actions:?}");
    assert_eq!(writes(&actions).len(), 1, "{actions:?}");
}

#[test]
fn a_second_placement_of_a_queued_client_id_is_refused_at_once() {
    let (mut e, _) = ready("disabled");
    place(&mut e, 6, vec![limit(OTHER, 80.0)]);
    let first = writes(&fire_timers(&mut e));
    assert_eq!(first.len(), 1, "{first:?}");
    // The first placement of the cloid waits behind another write.
    place(&mut e, 7, vec![limit(CLOID, 81.0)]);
    place(&mut e, 8, vec![limit(CLOID, 82.0)]);
    let actions = fire_timers(&mut e);
    refused_unsent(&actions, 8);
    assert!(failed(&actions, 7).is_none(), "{actions:?}");
    assert!(writes(&actions).is_empty(), "{actions:?}");
}

#[test]
fn a_placement_of_a_client_id_in_a_queued_batch_is_refused_at_once() {
    let (mut e, _) = ready("disabled");
    place(&mut e, 6, vec![limit(OTHER, 80.0)]);
    assert_eq!(writes(&fire_timers(&mut e)).len(), 1);
    let third = "0x0000000000000000000000000000000e";
    place(&mut e, 7, vec![limit(third, 79.0), limit(CLOID, 81.0)]);
    place(&mut e, 8, vec![limit(CLOID, 82.0)]);
    let actions = fire_timers(&mut e);
    refused_unsent(&actions, 8);
    assert!(failed(&actions, 7).is_none(), "{actions:?}");
    assert!(writes(&actions).is_empty(), "{actions:?}");
}

#[test]
fn a_placement_of_a_stored_client_id_is_refused_at_once_behind_another_write() {
    let (mut e, socket) = ready("disabled");
    let frame = json!({"channel":"orderUpdates","data":[{"order":{"coin":"BTC","oid":50,
        "cloid":CLOID,"side":"B","limitPx":"70","origSz":"1","sz":"1","reduceOnly":false,
        "orderType":"Limit","tif":"Gtc"},"status":"open"}]});
    message(&mut e, socket, 1900.0, &frame.to_string());
    place(&mut e, 6, vec![limit(OTHER, 80.0)]);
    assert_eq!(writes(&fire_timers(&mut e)).len(), 1);
    // Refused on admission, not after the write ahead of it is answered.
    place(&mut e, 8, vec![limit(CLOID, 82.0)]);
    let actions = fire_timers(&mut e);
    refused_unsent(&actions, 8);
    assert!(writes(&actions).is_empty(), "{actions:?}");
}

#[test]
fn a_placement_hl_refused_outright_frees_its_client_id() {
    let (mut e, _) = ready("disabled");
    place(&mut e, 7, vec![limit(CLOID, 80.0)]);
    let first = writes(&fire_timers(&mut e));
    reply(
        &mut e,
        &first[0],
        200,
        r#"{"status":"err","response":"User or API Wallet 0x0000000000000000000000000000000000000001 does not exist."}"#,
    );
    let actions = fire_timers(&mut e);
    assert_eq!(
        failed(&actions, 7).expect("refused").outcome,
        Some(Outcome::Rejected)
    );
    place(&mut e, 8, vec![limit(CLOID, 79.0)]);
    let actions = fire_timers(&mut e);
    assert!(failed(&actions, 8).is_none(), "{actions:?}");
    assert_eq!(writes(&actions).len(), 1, "{actions:?}");
}

#[test]
fn an_order_that_ended_frees_its_client_id() {
    let (mut e, socket) = ready("disabled");
    place(&mut e, 7, vec![limit(CLOID, 80.0)]);
    let first = writes(&fire_timers(&mut e));
    reply(&mut e, &first[0], 200, &resting(12, CLOID));
    fire_timers(&mut e);
    let frame = json!({"channel":"orderUpdates","data":[{"order":{"coin":"BTC","oid":12,
        "cloid":CLOID,"side":"B","limitPx":"80","origSz":"1","sz":"1","reduceOnly":false,
        "orderType":"Limit","tif":"Gtc"},"status":"canceled"}]});
    message(&mut e, socket, 2200.0, &frame.to_string());
    place(&mut e, 8, vec![limit(CLOID, 79.0)]);
    let actions = fire_timers(&mut e);
    assert!(failed(&actions, 8).is_none(), "{actions:?}");
    assert_eq!(writes(&actions).len(), 1, "{actions:?}");
}

#[test]
fn a_placement_refused_before_release_frees_its_client_id() {
    use safe_cex_engine::request_context::HttpAction;
    let (mut e, _) = ready("disabled");
    place(&mut e, 7, vec![limit(CLOID, 80.0)]);
    let mut timers = Vec::new();
    let preparation = (0..8)
        .find_map(|_| {
            let now = safe_cex_engine::test_support::dispatch_now(&e);
            e.prepare_dispatch(now);
            let actions: Vec<_> = e.drain_actions().collect();
            let found = actions.iter().find_map(|a| match a {
                Action::ManagedHttp(a) => match a.as_ref() {
                    HttpAction::Prepare {
                        preparation,
                        request,
                        ..
                    } if request.url.ends_with("/exchange") => Some(*preparation),
                    _ => None,
                },
                _ => None,
            });
            timers.extend(actions.into_iter().filter_map(|a| match a {
                Action::SetTimer { timer, at_ms } => Some((timer, at_ms)),
                _ => None,
            }));
            if found.is_none()
                && let Some((timer, at)) = timers.pop()
            {
                e.handle(at.max(now), Event::TimerFired { timer });
            }
            found
        })
        .expect("the placement's preparation");
    e.http_preparation_failed(
        safe_cex_engine::test_support::dispatch_now(&e),
        preparation,
        safe_cex_engine::request_context::Error::State,
        VenueError::new("fixture signing refused"),
    );
    let actions = fire_timers(&mut e);
    assert_eq!(
        failed(&actions, 7).expect("refused").outcome,
        Some(Outcome::NotSent)
    );
    place(&mut e, 8, vec![limit(CLOID, 79.0)]);
    let actions = fire_timers(&mut e);
    assert!(failed(&actions, 8).is_none(), "{actions:?}");
    assert_eq!(writes(&actions).len(), 1, "{actions:?}");
}

#[test]
fn an_immediately_filled_placement_frees_its_client_id_after_the_record_expires() {
    let (mut e, _) = ready("disabled");
    place(&mut e, 7, vec![limit(CLOID, 80.0)]);
    let first = writes(&fire_timers(&mut e));
    reply(
        &mut e,
        &first[0],
        200,
        &json!({"status":"ok","response":{"type":"order","data":{"statuses":[
        {"filled":{"oid":12,"totalSz":"1","avgPx":"80"}}]}}})
        .to_string(),
    );
    fire_timers(&mut e);
    let later = 2001.0 + 31.0 * 60_000.0;
    e.handle(
        later,
        Event::Command(Command::PlaceOrders {
            command: 8,
            orders: vec![limit(CLOID, 79.0)],
        }),
    );
    let actions = fire_timers(&mut e);
    assert!(failed(&actions, 8).is_none(), "{:?}", failed(&actions, 8));
}

#[test]
fn a_repeated_terminal_frame_for_an_old_order_keeps_a_newer_placements_hold() {
    let (mut e, socket) = ready("disabled");
    place(&mut e, 6, vec![limit(CLOID, 80.0)]);
    let first = writes(&fire_timers(&mut e));
    reply(&mut e, &first[0], 200, &resting(12, CLOID));
    fire_timers(&mut e);
    let cancelled = json!({"channel":"orderUpdates","data":[{"order":{"coin":"BTC","oid":12,
        "cloid":CLOID,"side":"B","limitPx":"80","origSz":"1","sz":"1","reduceOnly":false,
        "orderType":"Limit","tif":"Gtc"},"status":"canceled"}]})
    .to_string();
    message(&mut e, socket, 2100.0, &cancelled);
    // The cloid is free again; a new placement reuses it and its answer is lost.
    place(&mut e, 7, vec![limit(CLOID, 79.0)]);
    let second = writes(&fire_timers(&mut e));
    assert_eq!(second.len(), 1, "{second:?}");
    message(&mut e, socket, 2200.0, &cancelled);
    reply(&mut e, &second[0], 503, "unavailable");
    fire_timers(&mut e);
    let eth: PlaceOrderOpts = serde_json::from_value(json!({
        "symbol":"ETH-PERP","type":"limit","side":"buy","price":1,"amount":20,"clientOrderId":CLOID
    }))
    .unwrap();
    place(&mut e, 8, vec![eth]);
    let actions = fire_timers(&mut e);
    refused_unsent(&actions, 8);
    assert!(writes(&actions).is_empty(), "{actions:?}");
}

#[test]
fn the_record_cap_never_evicts_a_cloid_only_its_record_holds() {
    record_cap_keeps_the_trigger_hold(resting);
}

#[test]
fn filled_placements_never_push_a_lone_client_id_hold_out_of_the_record_cap() {
    // A filled answer keeps a record with no stored row, like the trigger's.
    record_cap_keeps_the_trigger_hold(|oid, _| {
        json!({"status":"ok","response":{"type":"order","data":{"statuses":[
            {"filled":{"oid":oid,"totalSz":"1","avgPx":"50"}}
        ]}}})
        .to_string()
    });
}

fn record_cap_keeps_the_trigger_hold(answer: impl Fn(u64, &str) -> String) {
    // An oid-less full-position stop is held only by its record; 500 later placements
    // that rest (and so are stored) must not push that record out of the cap.
    let (mut e, _) = ready("disabled");
    place(&mut e, 7, vec![full_position_stop(CLOID)]);
    let first = writes(&fire_timers(&mut e));
    reply(&mut e, &first[0], 200, WAITING);
    fire_timers(&mut e);
    for n in 0..500u64 {
        let cloid = format!("0x{:032x}", 0x1000 + n);
        // Each later placement is strictly newer, so the stop's record is the oldest.
        let now = safe_cex_engine::test_support::dispatch_now(&e) + 10.0;
        e.handle(
            now,
            Event::Command(Command::PlaceOrders {
                command: 100 + n as CommandId,
                orders: vec![limit(&cloid, 50.0)],
            }),
        );
        let sent = writes(&fire_timers(&mut e));
        assert_eq!(sent.len(), 1, "placement {n}: {sent:?}");
        reply(&mut e, &sent[0], 200, &answer(1000 + n, &cloid));
        fire_timers(&mut e);
    }
    let now = safe_cex_engine::test_support::dispatch_now(&e);
    e.handle(
        now,
        Event::Command(Command::PlaceOrders {
            command: 8,
            orders: vec![limit(CLOID, 81.0)],
        }),
    );
    let actions = fire_timers(&mut e);
    refused_unsent(&actions, 8);
    assert!(writes(&actions).is_empty(), "{actions:?}");
}

#[test]
fn a_full_position_stop_that_ended_frees_its_client_id() {
    let (mut e, socket) = ready("disabled");
    place(&mut e, 7, vec![full_position_stop(CLOID)]);
    let first = writes(&fire_timers(&mut e));
    reply(&mut e, &first[0], 200, WAITING);
    fire_timers(&mut e);
    let cancelled = json!({"channel":"orderUpdates","data":[{"order":{"coin":"BTC","oid":77,
        "cloid":CLOID,"side":"A","limitPx":"80","origSz":"2","sz":"2","reduceOnly":true,
        "orderType":"Stop Market","triggerPx":"80","isTrigger":true,"isPositionTpsl":true},
        "status":"canceled"}]});
    message(&mut e, socket, 2200.0, &cancelled.to_string());
    place(&mut e, 8, vec![limit(CLOID, 79.0)]);
    let actions = fire_timers(&mut e);
    assert!(failed(&actions, 8).is_none(), "{:?}", failed(&actions, 8));
    assert_eq!(writes(&actions).len(), 1, "{actions:?}");
}

#[test]
fn a_cancelled_full_position_stop_frees_its_client_id() {
    let (mut e, socket) = ready("disabled");
    place(&mut e, 7, vec![full_position_stop(CLOID)]);
    let first = writes(&fire_timers(&mut e));
    reply(&mut e, &first[0], 200, WAITING);
    fire_timers(&mut e);
    let row = |status: &str| {
        json!({"channel":"orderUpdates","data":[{"order":{"coin":"BTC","oid":77,
        "cloid":CLOID,"side":"A","limitPx":"80","origSz":"2","sz":"2","reduceOnly":true,
        "orderType":"Stop Market","triggerPx":"80","isTrigger":true,"isPositionTpsl":true},
        "status":status}]})
        .to_string()
    };
    message(&mut e, socket, 2100.0, &row("open"));
    assert!(e.store().order("77").is_some(), "stored");
    e.handle(
        2150.0,
        Event::Command(Command::CancelOrders {
            command: 9,
            ids: vec!["77".into()],
        }),
    );
    let cancel = writes(&fire_timers(&mut e));
    assert_eq!(cancel.len(), 1, "{cancel:?}");
    reply(
        &mut e,
        &cancel[0],
        200,
        r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":["success"]}}}"#,
    );
    fire_timers(&mut e);
    // HL's frame follows our cancel ack.
    let now = safe_cex_engine::test_support::dispatch_now(&e) + 10.0;
    message(&mut e, socket, now, &row("canceled"));
    place(&mut e, 8, vec![limit(CLOID, 79.0)]);
    // Let the write pacing after the cancel run out.
    let actions = e.drain_plain().collect();
    let until = safe_cex_engine::test_support::dispatch_now(&e) + 2_000.0;
    let actions = advance_packet_timers(&mut e, actions, until);
    assert!(failed(&actions, 8).is_none(), "{:?}", failed(&actions, 8));
    assert_eq!(writes(&actions).len(), 1, "{actions:?}");
}

#[test]
fn a_queued_placement_whose_client_id_went_live_never_joins_its_neighbours_batch() {
    // AGT-145 batches queued placements into one action, which this cloid would
    // refuse whole: it stays out, and only its own command is refused.
    const BEFORE: &str = "0x0000000000000000000000000000000e";
    const AFTER: &str = "0x0000000000000000000000000000000f";
    let (mut e, socket) = ready("disabled");
    place(&mut e, 7, vec![limit(OTHER, 80.0)]);
    let first = writes(&fire_timers(&mut e));
    assert_eq!(first.len(), 1, "{first:?}");
    place(&mut e, 8, vec![limit(BEFORE, 79.0)]);
    place(&mut e, 9, vec![limit(CLOID, 81.0)]);
    place(&mut e, 10, vec![limit(AFTER, 78.0)]);
    let mut actions = fire_timers(&mut e);
    let frame = json!({"channel":"orderUpdates","data":[{"order":{"coin":"BTC","oid":50,
        "cloid":CLOID,"side":"B","limitPx":"70","origSz":"1","sz":"1","reduceOnly":false,
        "orderType":"Limit","tif":"Gtc"},"status":"open"}]});
    message(&mut e, socket, 2100.0, &frame.to_string());
    reply(&mut e, &first[0], 200, &resting(12, OTHER));
    let mut sent = Vec::new();
    for oid in 13.. {
        actions.extend(fire_timers(&mut e));
        let Some(write) = writes(&actions).into_iter().find(|w| !sent.contains(&w.id)) else {
            break;
        };
        sent.push(write.id);
        let body: serde_json::Value = serde_json::from_str(write.body.as_deref().unwrap()).unwrap();
        let cloids: Vec<_> = body["action"]["orders"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["c"].as_str().unwrap().to_owned())
            .collect();
        assert!(!cloids.iter().any(|c| c == CLOID), "{cloids:?}");
        assert_eq!(
            cloids.len(),
            1,
            "no neighbour shares its action: {cloids:?}"
        );
        reply(&mut e, &write, 200, &resting(oid, &cloids[0]));
    }
    assert_eq!(sent.len(), 2, "{actions:?}");
    refused_unsent(&actions, 9);
    for command in [8, 10] {
        assert!(
            failed(&actions, command).is_none(),
            "{command}: {actions:?}"
        );
        assert!(
            actions.iter().any(|a| matches!(a,
                Action::Notice(Notice::CommandDone { command: c, .. }) if *c == command)),
            "{command}: {actions:?}"
        );
    }
}

fn stop_row(oid: u64, cloid: &str) -> String {
    json!({"channel":"orderUpdates","data":[{"order":{"coin":"BTC","oid":oid,"cloid":cloid,
        "side":"A","limitPx":"76","triggerPx":"80","origSz":"0","sz":"0","reduceOnly":true,
        "orderType":"Stop Market","isTrigger":true,"isPositionTpsl":true},"status":"open"}]})
    .to_string()
}
fn cancel(e: &mut Engine<Hyperliquid>, command: u32, id: &str, named: Option<bool>) {
    e.handle(
        safe_cex_engine::test_support::dispatch_now(e).max(2001.0),
        Event::Command(match named {
            None => Command::CancelOrders {
                command,
                ids: vec![id.into()],
            },
            Some(own_orders) => Command::CancelOrdersWithSymbols {
                command,
                orders: vec![safe_cex_engine::model::CancelOrderRef {
                    id: id.into(),
                    symbol: "BTC-PERP".into(),
                }],
                own_orders,
            },
        }),
    );
}

fn accepted_stop() -> (Engine<Hyperliquid>, safe_cex_engine::SocketId) {
    let (mut e, socket) = ready("disabled");
    place(&mut e, 7, vec![full_position_stop(CLOID)]);
    let first = writes(&fire_timers(&mut e));
    reply(&mut e, &first[0], 200, WAITING);
    fire_timers(&mut e);
    (e, socket)
}
fn assert_cancels_oid_50(actions: &[Action], command: CommandId) {
    assert!(failed(actions, command).is_none(), "{actions:?}");
    let sent = writes(actions);
    assert_eq!(sent.len(), 1, "{actions:?}");
    let body: serde_json::Value = serde_json::from_str(sent[0].body.as_deref().unwrap()).unwrap();
    assert_eq!(
        body["action"],
        json!({"type":"cancel","cancels":[{"a":0,"o":50}]})
    );
}

/// TEAL-1121: an accepted full-position stop answers with no oid, so its cloid is the ID
/// the caller holds. It cancels the listed row by that row's oid.
#[test]
fn a_full_position_stop_is_cancelled_by_the_client_id_its_placement_returned() {
    for named in [None, Some(false), Some(true)] {
        let (mut e, socket) = accepted_stop();
        message(&mut e, socket, 2001.0, &stop_row(50, CLOID));
        cancel(&mut e, 9, CLOID, named);
        assert_cancels_oid_50(&fire_timers(&mut e), 9);
    }
}

/// A cancel sent before the row is listed waits for it, then goes out at once.
#[test]
fn a_cancel_by_client_id_goes_out_as_soon_as_its_stop_is_listed() {
    let (mut e, socket) = accepted_stop();
    cancel(&mut e, 9, CLOID, None);
    let actions = fire_timers(&mut e);
    assert!(writes(&actions).is_empty(), "{actions:?}");
    assert!(failed(&actions, 9).is_none(), "{actions:?}");
    let now = safe_cex_engine::test_support::dispatch_now(&e);
    message(&mut e, socket, now, &stop_row(50, CLOID));
    assert_cancels_oid_50(&fire_timers(&mut e), 9);
}

/// Never listed: the refusal says that, never that the order is not open.
#[test]
fn a_stop_never_listed_refuses_its_cancel_as_not_listed_yet() {
    for named in [None, Some(false), Some(true)] {
        let (mut e, _) = accepted_stop();
        cancel(&mut e, 9, CLOID, named);
        let actions = e.drain_plain().collect();
        let until = safe_cex_engine::test_support::dispatch_now(&e) + 10_001.0;
        let actions = advance_packet_timers(&mut e, actions, until);
        assert!(writes(&actions).is_empty(), "{named:?}: {actions:?}");
        let error = failed(&actions, 9).expect("refused");
        assert_eq!(error.outcome, Some(Outcome::NotSent), "{named:?}");
        assert!(error.message.contains("hasn’t listed order"), "{error:?}");
    }
}

#[test]
fn a_client_id_two_open_orders_share_cancels_neither() {
    let (mut e, socket) = ready("disabled");
    message(&mut e, socket, 1900.0, &stop_row(50, CLOID));
    message(&mut e, socket, 1901.0, &stop_row(51, CLOID));
    cancel(&mut e, 8, CLOID, None);
    let actions = fire_timers(&mut e);
    assert!(writes(&actions).is_empty(), "{actions:?}");
    let error = failed(&actions, 8).expect("ambiguous");
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert!(
        error.message.contains("More than one open order"),
        "{error:?}"
    );
}

#[test]
fn a_client_id_never_sent_or_listed_is_not_among_the_open_orders() {
    let (mut e, _) = ready("disabled");
    cancel(&mut e, 8, OTHER, None);
    let actions = fire_timers(&mut e);
    let error = failed(&actions, 8).expect("unknown");
    assert!(
        error.message.contains("isn’t among your open orders"),
        "{error:?}"
    );
}

fn trigger_row(oid: u64, cloid: &str, kind: &str, trigger: f64) -> String {
    json!({"channel":"orderUpdates","data":[{"order":{"coin":"BTC","oid":oid,"cloid":cloid,
        "side":"A","limitPx":"76","triggerPx":trigger.to_string(),"origSz":"0","sz":"0",
        "reduceOnly":true,"orderType":kind,"children":[],"isTrigger":true,"isPositionTpsl":true},"status":"open"}]})
    .to_string()
}
fn amend(e: &mut Engine<Hyperliquid>, command: u32, id: &str, price: f64) {
    e.handle(
        safe_cex_engine::test_support::dispatch_now(e).max(2001.0),
        Event::Command(Command::AmendOrder {
            command,
            id: id.into(),
            price: Some(price),
            amount: None,
        }),
    );
}
/// HL re-reads a trigger before replacing it: the read an amend starts with, by the row's oid.
fn amend_read(actions: &[Action], command: CommandId) -> HttpRequest {
    assert!(failed(actions, command).is_none(), "{actions:?}");
    let read = actions.iter().find_map(|a| match a {
        Action::Http(r) if kind(r) == "orderStatus" => Some(r.clone()),
        _ => None,
    });
    let read = read.unwrap_or_else(|| panic!("{actions:?}"));
    let body: serde_json::Value = serde_json::from_str(read.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["oid"], 50, "{body}");
    read
}

/// The one write `actions` holds, as its request and its action.
fn only_write(actions: &[Action]) -> (HttpRequest, serde_json::Value) {
    let mut sent = writes(actions);
    assert_eq!(sent.len(), 1, "{:?}", failed(actions, 9).map(|e| e.message));
    let write = sent.remove(0);
    let body: serde_json::Value = serde_json::from_str(write.body.as_deref().unwrap()).unwrap();
    (write, body["action"].clone())
}
fn assert_replacement(action: &serde_json::Value, tag: &str, price: f64) {
    let sent = &action["orders"][0]["t"]["trigger"];
    assert_eq!(sent["tpsl"], tag);
    assert_eq!(sent["triggerPx"], price.to_string());
}

/// TEAL-1124: an edit by the returned client ID replaces the listed row, as one by its oid does.
#[test]
fn a_full_position_trigger_is_amended_by_the_client_id_its_placement_returned() {
    for (kind, tag, trigger, price) in [
        ("Stop Market", "sl", 80.0, 82.0),
        ("Take Profit Market", "tp", 120.0, 122.0),
    ] {
        for id in ["50", CLOID] {
            let (mut e, socket) = accepted_stop();
            let frame = trigger_row(50, CLOID, kind, trigger);
            message(&mut e, socket, 2001.0, &frame);
            amend(&mut e, 9, id, price);
            let read = amend_read(&fire_timers(&mut e), 9);
            let frame: serde_json::Value = serde_json::from_str(&frame).unwrap();
            let row = &frame["data"][0]["order"];
            let status = json!({"status":"order","order":{"order":row,"status":"open"}});
            reply(&mut e, &read, 200, &status.to_string());
            // A whole stop is placed first and cancelled once the new one is listed (TEAL-1158).
            let placed_first = tag == "sl";
            if placed_first {
                let (place, sent) = only_write(&fire_timers(&mut e));
                assert_replacement(&sent, tag, price);
                reply(&mut e, &place, 200, WAITING);
                let new = sent["orders"][0]["c"].as_str().unwrap();
                let now = safe_cex_engine::test_support::dispatch_now(&e);
                message(&mut e, socket, now, &trigger_row(51, new, kind, price));
                assert!(e.store().order("50").is_some(), "{id}: still resting");
            }
            let actions = e.drain_plain().collect();
            let until = safe_cex_engine::test_support::dispatch_now(&e) + 1_000.0;
            let (cancel, sent) = only_write(&advance_packet_timers(&mut e, actions, until));
            let old = json!({"type":"cancel","cancels":[{"a":0,"o":50}]});
            assert_eq!(sent, old, "{id}");
            reply(&mut e, &cancel, 200, CANCELLED);
            if !placed_first {
                assert_replacement(&only_write(&fire_timers(&mut e)).1, tag, price);
            }
            assert!(e.store().order("50").is_none(), "{id}: the old row is gone");
        }
    }
}

/// An edit sent before the row is listed waits for it, then goes out at once.
#[test]
fn an_amend_by_client_id_goes_out_as_soon_as_its_stop_is_listed() {
    let (mut e, socket) = accepted_stop();
    subscribe_amend_quote(&mut e, socket, 2001.0);
    amend(&mut e, 9, CLOID, 82.0);
    let actions = fire_timers(&mut e);
    assert!(writes(&actions).is_empty(), "{actions:?}");
    assert!(failed(&actions, 9).is_none(), "{actions:?}");
    let now = safe_cex_engine::test_support::dispatch_now(&e);
    message(&mut e, socket, now, &stop_row(50, CLOID));
    amend_read(&fire_timers(&mut e), 9);
}

#[test]
fn a_stop_never_listed_refuses_its_amend_as_not_listed_yet() {
    let (mut e, _) = accepted_stop();
    amend(&mut e, 9, CLOID, 82.0);
    let actions = e.drain_plain().collect();
    let until = safe_cex_engine::test_support::dispatch_now(&e) + 10_001.0;
    let actions = advance_packet_timers(&mut e, actions, until);
    assert!(writes(&actions).is_empty(), "{actions:?}");
    let error = failed(&actions, 9).expect("refused");
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert!(error.message.contains("hasn’t listed order"), "{error:?}");
    assert!(error.message.contains("wasn’t changed"), "{error:?}");
}

/// The engine's own stop check judges the listed order: listed already, or listed while it waited.
#[test]
fn an_unsafe_stop_edit_by_client_id_is_refused_as_it_is_by_oid() {
    for (id, listed_first) in [("50", true), (CLOID, true), (CLOID, false)] {
        let (mut e, socket) = accepted_stop();
        subscribe_amend_quote(&mut e, socket, 2001.0);
        let row = stop_row(50, CLOID);
        if listed_first {
            message(&mut e, socket, 2001.0, &row);
        }
        amend(&mut e, 9, id, 5_000.0);
        if !listed_first {
            message(&mut e, socket, 2001.0, &row);
        }
        let actions = fire_timers(&mut e);
        assert!(writes(&actions).is_empty(), "{id}: {actions:?}");
        let error = failed(&actions, 9).expect("refused");
        assert_eq!(error.outcome, Some(Outcome::NotSent), "{id}");
        assert!(error.message.contains("x away from the"), "{id}: {error:?}");
    }
}

#[test]
fn a_second_amend_by_client_id_conflicts_with_the_one_in_flight() {
    let (mut e, socket) = accepted_stop();
    subscribe_amend_quote(&mut e, socket, 2001.0);
    message(&mut e, socket, 2001.0, &stop_row(50, CLOID));
    amend(&mut e, 9, "50", 82.0);
    amend_read(&fire_timers(&mut e), 9);
    amend(&mut e, 10, CLOID, 83.0);
    let actions = fire_timers(&mut e);
    assert!(writes(&actions).is_empty(), "{actions:?}");
    assert!(failed(&actions, 10).is_some(), "{actions:?}");
}

#[test]
fn a_client_id_two_open_orders_share_amends_neither() {
    let (mut e, socket) = ready("disabled");
    message(&mut e, socket, 1900.0, &stop_row(50, CLOID));
    message(&mut e, socket, 1901.0, &stop_row(51, CLOID));
    amend(&mut e, 8, CLOID, 82.0);
    let actions = fire_timers(&mut e);
    assert!(writes(&actions).is_empty(), "{actions:?}");
    let error = failed(&actions, 8).expect("ambiguous");
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert!(
        error.message.contains("More than one open order"),
        "{error:?}"
    );
}
