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
    e.handle(
        2001.0,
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

#[test]
fn a_placement_reusing_the_client_id_of_an_unknown_placement_is_not_sent() {
    let (mut e, _) = ready("disabled");
    place(&mut e, 7, vec![limit(CLOID, 80.0)]);
    let first = writes(&fire_timers(&mut e));
    assert_eq!(first.len(), 1, "{first:?}");
    // A lost answer: the first order may be live on HL without a stored row.
    reply(&mut e, &first[0], 503, "unavailable");
    let actions = fire_timers(&mut e);
    let error = failed(&actions, 7).expect("reported");
    assert_eq!(error.outcome, Some(Outcome::Unknown), "{error:?}");
    // The uncertain-placement fence refuses it until a fresh read; that read then stores
    // a live order under the cloid, which the client-ID check refuses.
    place(&mut e, 8, vec![limit(CLOID, 81.0)]);
    let actions = fire_timers(&mut e);
    let error = failed(&actions, 8).unwrap_or_else(|| panic!("{actions:?}"));
    assert_eq!(error.outcome, Some(Outcome::NotSent), "{error:?}");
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
