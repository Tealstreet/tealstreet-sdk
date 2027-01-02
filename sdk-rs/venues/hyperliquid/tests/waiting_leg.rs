//! Hyperliquid moves the TP or SL of an entry that still waits in place: it gets a new order ID and
//! stays tied to its entry (live 2027-01-02, TEAL-1600).
mod support;
use safe_cex_engine::engine::{Action, Command, Notice};
use safe_cex_engine::model::OrderStatus;
use safe_cex_engine::{Engine, Event, HttpRequest, Outcome, VenueError};
use safe_cex_venue_hyperliquid::Hyperliquid;
use serde_json::{Value, json};
use support::*;

const ENTRY: &str = "0x00000000000000000000000000000aaa";
const STOP: &str = "0x00000000000000000000000000000bbb";

fn entry(side: &str, left: &str) -> Value {
    json!({"coin":"BTC","oid":9,"cloid":ENTRY,"side":side,"limitPx":"90","origSz":"1","sz":left,
        "reduceOnly":false,"orderType":"Limit","tif":"Gtc"})
}
fn leg(side: &str, kind: &str, trigger: &str) -> Value {
    json!({"coin":"BTC","oid":10,"cloid":STOP,"side":side,"limitPx":trigger,"triggerPx":trigger,
        "origSz":"1","sz":"1","reduceOnly":true,"orderType":kind,"children":[],"isTrigger":true,
        "isPositionTpsl":false})
}
/// The stream tells of both, as it does live: without saying that they belong together.
fn waiting(entry: &Value, leg: &Value) -> (Engine<Hyperliquid>, safe_cex_engine::SocketId) {
    let (mut e, socket) = ready("disabled");
    let frame = json!({"channel":"orderUpdates","data":[
        {"order":entry,"status":"open"},{"order":leg,"status":"open"}]});
    message(&mut e, socket, 1900., &frame.to_string());
    prepared_now(&mut e);
    (e, socket)
}
fn amend(e: &mut Engine<Hyperliquid>, price: f64, amount: Option<f64>) -> Vec<Action> {
    let id = "10".into();
    let price = Some(price);
    e.handle(
        2000.,
        Event::Command(Command::AmendOrder {
            command: 7,
            id,
            price,
            amount,
        }),
    );
    prepared_now(e)
}
fn read(actions: &[Action], wanted: &str) -> Option<HttpRequest> {
    actions.iter().find_map(|a| match a {
        Action::Http(r) if r.url.ends_with("/info") && kind(r) == wanted => Some(r.clone()),
        _ => None,
    })
}
fn write(actions: &[Action]) -> Option<HttpRequest> {
    actions.iter().find_map(|a| match a {
        Action::Http(r) if r.url.ends_with("/exchange") => Some(r.clone()),
        _ => None,
    })
}
fn failure(actions: &[Action]) -> Option<VenueError> {
    actions.iter().find_map(|a| match a {
        Action::Notice(Notice::CommandFailed { command: 7, error }) => Some(error.clone()),
        _ => None,
    })
}
fn done(actions: &[Action]) -> bool {
    (actions.iter()).any(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 7, .. })))
}
/// Answers the leg's own status and the open orders, which are asked together.
fn answer_reads(
    e: &mut Engine<Hyperliquid>,
    actions: &[Action],
    entry: &Value,
    leg: &Value,
) -> Vec<Action> {
    let mut parent = entry.clone();
    parent["children"] = json!([leg]);
    let list = read(actions, "frontendOpenOrders").expect("whether it belongs to an entry is read");
    let status = read(actions, "orderStatus").expect("its own state is read");
    let body = json!({"status":"order","order":{"order":leg,"status":"open"}});
    reply(e, &status, 200, &body.to_string());
    let early = prepared_now(e);
    assert!(write(&early).is_none(), "its entry is not known yet");
    reply(e, &list, 200, &json!([parent, leg]).to_string());
    prepared_now(e)
}
fn resting(oid: u64) -> String {
    json!({"status":"ok","response":{"type":"order","data":{"statuses":[
        {"resting":{"oid":oid,"cloid":STOP}}]}}})
    .to_string()
}

#[test]
fn a_waiting_stop_or_target_moves_in_place_and_stays_with_its_entry() {
    for (side, closing, native, from, to, tpsl) in [
        ("B", "A", "Stop Market", "80", 75., "sl"),
        ("B", "A", "Take Profit Market", "120", 95., "tp"),
        ("A", "B", "Stop Market", "120", 125., "sl"),
        ("A", "B", "Take Profit Market", "80", 75., "tp"),
    ] {
        let (entry, leg) = (entry(side, "1"), leg(closing, native, from));
        let (mut e, _) = waiting(&entry, &leg);
        // No position: that is no reason to refuse.
        e.store_mut().set_positions(vec![]);
        let actions = amend(&mut e, to, None);
        let actions = answer_reads(&mut e, &actions, &entry, &leg);
        let sent = write(&actions).unwrap_or_else(|| panic!("{native}: {:?}", failure(&actions)));
        let action = serde_json::from_str::<Value>(sent.body.as_deref().unwrap()).unwrap();
        let action = &action["action"];
        assert_eq!(action["type"], "batchModify");
        let [modify] = action["modifies"].as_array().unwrap().as_slice() else {
            panic!("{action}");
        };
        let order = &modify["order"];
        assert_eq!(modify["oid"], 10);
        assert_eq!((&order["s"], &order["r"]), (&json!("1"), &json!(true)));
        assert_eq!(order["c"], STOP, "it stays the same order to everyone");
        assert_eq!(order["t"]["trigger"]["triggerPx"], to.to_string());
        assert_eq!(order["t"]["trigger"]["tpsl"], tpsl);
        reply(&mut e, &sent, 200, &resting(12));
        let actions = prepared_now(&mut e);
        assert!(done(&actions), "{:?}", failure(&actions));
        assert!(e.store().order("10").is_none());
        let moved = e.store().order("12").expect("under its new ID");
        assert_eq!((moved.price, moved.amount), (to, 1.));
        assert_eq!(moved.parent_id.as_deref(), Some("9"));
        assert!(e.store().order("9").is_some(), "the entry is untouched");

        // The next move already knows its entry and reads no list for it.
        let id = "12".into();
        let price = Some(if to > 90. { to + 1. } else { to - 1. });
        e.handle(
            9000.,
            Event::Command(Command::AmendOrder {
                command: 8,
                id,
                price,
                amount: None,
            }),
        );
        let actions = prepared_now(&mut e);
        assert!(read(&actions, "frontendOpenOrders").is_none());
        assert!(read(&actions, "orderStatus").is_some(), "{actions:?}");
    }
}

/// A stop past its order's price would close the position the moment it opens.
#[test]
fn a_waiting_stop_or_target_stays_on_its_side_of_the_order() {
    for (native, from, to, words) in [
        (
            "Stop Market",
            "80",
            91.,
            "Your BTC-PERP stop-loss was not moved: it must stay below your order’s price of 90.",
        ),
        (
            "Take Profit Market",
            "120",
            89.,
            "Your BTC-PERP take-profit was not moved: it must stay above your order’s price of 90.",
        ),
    ] {
        let (entry, leg) = (entry("B", "1"), leg("A", native, from));
        let (mut e, _) = waiting(&entry, &leg);
        let actions = amend(&mut e, to, None);
        let actions = answer_reads(&mut e, &actions, &entry, &leg);
        assert!(write(&actions).is_none());
        let error = failure(&actions).expect("refused");
        assert_eq!(error.outcome, Some(Outcome::NotSent));
        assert!(error.message.contains(words), "{error:?}");
        assert!(e.store().order("10").is_some());
    }
}

/// Its size is its order's, and a part-filled order's stop is handled on its own (TEAL-1267).
#[test]
fn a_waiting_stop_keeps_its_size_and_is_left_alone_once_its_order_fills_in_part() {
    for (left, amount) in [("1", Some(0.5)), ("0.4", None)] {
        let (entry, leg) = (entry("B", left), leg("A", "Stop Market", "80"));
        let (mut e, _) = waiting(&entry, &leg);
        let actions = amend(&mut e, 75., amount);
        let actions = answer_reads(&mut e, &actions, &entry, &leg);
        assert!(write(&actions).is_none());
        let error = failure(&actions).expect("refused");
        assert_eq!(error.outcome, Some(Outcome::NotSent));
        assert!(
            error.message.contains("attached to an entry order"),
            "{error:?}"
        );
    }
}

/// With a position open too, it must never become a stop of that position.
#[test]
fn a_waiting_stop_beside_a_position_is_not_replaced_by_a_working_one() {
    let (entry, leg) = (entry("B", "1"), leg("A", "Stop Market", "80"));
    let (mut e, _) = waiting(&entry, &leg);
    assert!(!e.store().positions().is_empty());
    let actions = amend(&mut e, 75., None);
    let actions = answer_reads(&mut e, &actions, &entry, &leg);
    let sent = write(&actions).expect("moved in place");
    assert!(sent.body.as_deref().unwrap().contains("batchModify"));
}

/// Hyperliquid leaves it as it was when it refuses the new price (live 2027-01-02).
#[test]
fn a_refused_move_leaves_the_waiting_stop_as_it_was() {
    let (entry, leg) = (entry("B", "1"), leg("A", "Stop Market", "80"));
    let (mut e, _) = waiting(&entry, &leg);
    let actions = amend(&mut e, 75., None);
    let actions = answer_reads(&mut e, &actions, &entry, &leg);
    let refused = r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"error":"Order has invalid price."}]}}}"#;
    reply(&mut e, &write(&actions).unwrap(), 200, refused);
    let actions = prepared_now(&mut e);
    let error = failure(&actions).expect("told");
    assert_eq!(error.outcome, Some(Outcome::Rejected), "{error:?}");
    assert!(error.message.contains("was not changed"), "{error:?}");
    assert_eq!(e.store().order("10").unwrap().price, 80.);
}

/// What the stream says of an edit: the old order ID ended, the new one rests. No client ID is
/// dropped and nothing says which entry a leg belongs to.
fn edited(
    e: &mut Engine<Hyperliquid>,
    socket: safe_cex_engine::SocketId,
    old: &Value,
    new: &Value,
) {
    let at = safe_cex_engine::test_support::dispatch_now(e);
    let frame = json!({"channel":"orderUpdates","data":[
        {"order":old,"status":"canceled"},{"order":new,"status":"open"}]});
    message(e, socket, at, &frame.to_string());
}

/// Moving the order and then its stop, as often as the trader likes. After a move Hyperliquid's own
/// status of the order lists no stop under it, or the one from before (live 2027-01-02).
#[test]
fn an_order_and_its_stop_can_be_moved_again_and_again() {
    answer_listing_by_hand();
    for told_first in [false, true] {
        let (mut entry_row, mut leg_row) = (entry("B", "1"), leg("A", "Stop Market", "80"));
        let (mut e, socket) = waiting(&entry_row, &leg_row);
        let mut at = 2_000.;
        let mut named_by_status = json!([leg_row]);
        for (step, (of_entry, price)) in [
            (true, 89.),
            (false, 79.),
            (false, 78.),
            (true, 88.),
            (false, 77.),
        ]
        .into_iter()
        .enumerate()
        {
            let case = format!("step {step}, stream first: {told_first}");
            let command = 100 + step as u32;
            let row = if of_entry { &entry_row } else { &leg_row };
            let id = row["oid"].to_string();
            at += 5_000.;
            e.handle(
                at,
                Event::Command(Command::AmendOrder {
                    command,
                    id,
                    price: Some(price),
                    amount: None,
                }),
            );
            let mut actions = prepared_now(&mut e);
            let mut parent = entry_row.clone();
            parent["children"] = json!([leg_row]);
            let mut sent = None;
            for _ in 0..8 {
                if let Some(request) = write(&actions) {
                    sent = Some(request);
                    break;
                }
                let refused = actions.iter().find_map(|a| match a {
                    Action::Notice(Notice::CommandFailed { error, .. }) => {
                        Some(error.message.clone())
                    }
                    _ => None,
                });
                assert_eq!(refused, None, "{case}");
                let quote = json!({"coin":"BTC","time":at,"levels":[
                    [{"px":"99","sz":"1","n":1}],[{"px":"101","sz":"1","n":1}]]});
                let own = if of_entry {
                    let mut own = entry_row.clone();
                    own["children"] = named_by_status.clone();
                    own
                } else {
                    leg_row.clone()
                };
                let mut next = vec![];
                for (wanted, body) in [
                    ("frontendOpenOrders", json!([parent, leg_row])),
                    (
                        "orderStatus",
                        json!({"status":"order","order":{"order":own,"status":"open"}}),
                    ),
                    ("l2Book", quote),
                ] {
                    if let Some(request) = read(&actions, wanted) {
                        reply(&mut e, &request, 200, &body.to_string());
                        next.extend(prepared_now(&mut e));
                    }
                }
                actions = next;
            }
            let sent = sent.unwrap_or_else(|| panic!("{case}: nothing was sent"));
            let old = row.clone();
            let mut new = old.clone();
            new["oid"] = json!(20 + step);
            new[if of_entry { "limitPx" } else { "triggerPx" }] = json!(price.to_string());
            if told_first {
                edited(&mut e, socket, &old, &new);
            }
            let answer = json!({"status":"ok","response":{"type":"order","data":{"statuses":[
                {"resting":{"oid":new["oid"],"cloid":new["cloid"]}}]}}});
            reply(&mut e, &sent, 200, &answer.to_string());
            let mut actions = prepared_now(&mut e);
            if !told_first {
                edited(&mut e, socket, &old, &new);
                actions.extend(prepared_now(&mut e));
            }
            if let Some(last) = read(&actions, "orderStatus") {
                let body = json!({"status":"order","order":{"order":old,"status":"canceled"}});
                reply(&mut e, &last, 200, &body.to_string());
                prepared_now(&mut e);
            }
            if of_entry {
                entry_row = new
            } else {
                leg_row = new
            }
            if of_entry {
                named_by_status = json!([]);
            }
            let (own, parent) = (leg_row["oid"].to_string(), entry_row["oid"].to_string());
            let listed = e
                .store()
                .order(&own)
                .unwrap_or_else(|| panic!("{case}: stop gone"));
            assert_eq!(listed.parent_id.as_ref(), Some(&parent), "{case}");
        }
    }
}

/// Moved elsewhere before this engine saw it: its status names no stop, the open orders list does.
#[test]
fn an_order_whose_status_names_no_stop_keeps_the_one_the_list_shows() {
    answer_listing_by_hand();
    for (amount, sends) in [(None, true), (Some(0.5), false)] {
        let (mut entry, leg) = (entry("B", "1"), leg("A", "Stop Market", "80"));
        let (mut e, socket) = waiting(&entry, &leg);
        let book = json!({"channel":"l2Book","data":{"coin":"BTC","time":2_000,"levels":[
            [{"px":"99","sz":"1","n":1}],[{"px":"101","sz":"1","n":1}]]}});
        message(&mut e, socket, 1_950., &book.to_string());
        let (id, price) = ("9".into(), Some(89.));
        e.handle(
            2_000.,
            Event::Command(Command::AmendOrder {
                command: 7,
                id,
                price,
                amount,
            }),
        );
        let mut actions = prepared_now(&mut e);
        entry["children"] = json!([]);
        let status = json!({"status":"order","order":{"order":entry,"status":"open"}});
        let mut parent = entry.clone();
        parent["children"] = json!([leg]);
        for _ in 0..6 {
            let mut next = vec![];
            for (wanted, body) in [
                ("orderStatus", status.clone()),
                ("frontendOpenOrders", json!([parent, leg])),
                ("l2Book", book["data"].clone()),
            ] {
                if let Some(request) = read(&actions, wanted) {
                    reply(&mut e, &request, 200, &body.to_string());
                    next.extend(prepared_now(&mut e));
                }
            }
            if write(&actions).is_some() || failure(&actions).is_some() {
                break;
            }
            actions = next;
        }
        if sends {
            let sent = write(&actions).unwrap_or_else(|| panic!("{:?}", failure(&actions)));
            assert!(sent.body.as_deref().unwrap().contains("batchModify"));
            continue;
        }
        assert!(
            write(&actions).is_none(),
            "a new size would leave its stop behind"
        );
        let error = failure(&actions).expect("refused");
        assert!(
            error.message.contains("With TP/SL attached"),
            "{}",
            error.message
        );
    }
}

/// A stop's move waits for its two reads at once, its own status first. Whichever comes first, or has to be
/// asked again, the move goes out once, in place, and never on the status alone.
#[test]
fn a_waiting_stop_is_read_with_its_list_in_any_order_and_after_a_busy_answer() {
    answer_listing_by_hand();
    let (entry, leg) = (entry("B", "1"), leg("A", "Stop Market", "80"));
    let mut parent = entry.clone();
    parent["children"] = json!([leg]);
    let list = json!([parent, leg]).to_string();
    let status = json!({"status":"order","order":{"order":leg,"status":"open"}}).to_string();
    let (own, all) = ("orderStatus", "frontendOpenOrders");
    for (order, busy) in [
        ([own, all], vec![]),
        ([all, own], vec![]),
        ([own, all], vec![all]),
        ([own, all], vec![own]),
        ([all, own], vec![own]),
        ([all, own], vec![all]),
        ([own, all], vec![own, all]),
        ([all, own], vec![own, all]),
    ] {
        let what = format!("{order:?}, busy {busy:?}");
        let (mut e, _) = waiting(&entry, &leg);
        let mut actions = amend(&mut e, 75., None);
        let kinds: Vec<_> = actions
            .iter()
            .filter_map(|a| match a {
                Action::Http(r) => Some((kind(r), e.http_read_class(r.id))),
                _ => None,
            })
            .collect();
        let critical = safe_cex_engine::HttpReadClass::Critical;
        assert_eq!(kinds, [(own.into(), critical), (all.into(), critical)]);
        let mut asked = std::collections::BTreeMap::new();
        let mut writes = 0;
        for _ in 0..4 {
            for a in &actions {
                if let Action::Http(r) = a
                    && [own, all].contains(&kind(r).as_str())
                {
                    *asked.entry(kind(r)).or_insert(0) += 1;
                }
            }
            let mut next = Vec::new();
            for wanted in order {
                let Some(request) = read(&actions, wanted) else {
                    continue;
                };
                if busy.contains(&wanted) && asked[wanted] == 1 {
                    reply(&mut e, &request, 429, "");
                } else {
                    let body = if wanted == own { &status } else { &list };
                    reply(&mut e, &request, 200, body);
                }
                next.extend(prepared_now(&mut e));
            }
            let until = safe_cex_engine::test_support::dispatch_now(&e) + 1_000.;
            actions = advance_packet_timers(&mut e, next, until);
            if let Some(sent) = write(&actions) {
                writes += 1;
                assert!(
                    sent.body.as_deref().unwrap().contains("batchModify"),
                    "{what}"
                );
                break;
            }
            assert!(
                failure(&actions).is_none(),
                "{what}: {:?}",
                failure(&actions)
            );
        }
        assert_eq!(writes, 1, "{what}");
        for wanted in [own, all] {
            let times = 1 + usize::from(busy.contains(&wanted));
            assert_eq!(
                asked[wanted], times,
                "{what}: {wanted} is asked no more than needed"
            );
        }
    }
}

/// Without both reads nothing is sent: the move ends within its time limit, says why, and the stop stays.
#[test]
fn a_move_without_one_of_its_reads_is_not_sent_and_the_stop_stays() {
    answer_listing_by_hand();
    let (entry, leg) = (entry("B", "1"), leg("A", "Stop Market", "80"));
    let mut parent = entry.clone();
    parent["children"] = json!([leg]);
    let list = json!([parent, leg]).to_string();
    let status = json!({"status":"order","order":{"order":leg,"status":"open"}}).to_string();
    let (own, all) = ("orderStatus", "frontendOpenOrders");
    for lost in [own, all] {
        // Refused, unreadable, busy for good, and never answered.
        for answer in [Some((500, "")), Some((200, "{")), Some((429, "")), None] {
            let what = format!("{lost}: {answer:?}");
            let (mut e, _) = waiting(&entry, &leg);
            let mut actions = amend(&mut e, 75., None);
            let start = safe_cex_engine::test_support::dispatch_now(&e);
            let mut timers = Vec::new();
            let error = loop {
                assert!(write(&actions).is_none(), "{what}");
                if let Some(error) = failure(&actions) {
                    break error;
                }
                for action in &actions {
                    match action {
                        Action::SetTimer { timer, at_ms } => timers.push((*timer, *at_ms)),
                        Action::ClearTimer { timer } => timers.retain(|(t, _)| t != timer),
                        _ => {}
                    }
                }
                let mut answered = false;
                for wanted in [own, all] {
                    let Some(request) = read(&actions, wanted) else {
                        continue;
                    };
                    let good = if wanted == own { &status } else { &list };
                    let Some((code, body)) = (match wanted == lost {
                        true => answer,
                        false => Some((200, good.as_str())),
                    }) else {
                        continue;
                    };
                    reply(&mut e, &request, code, body);
                    answered = true;
                }
                if !answered {
                    timers.sort_by(|a, b| b.1.total_cmp(&a.1));
                    let (timer, at) = timers.pop().expect("the move's own limit");
                    let now = safe_cex_engine::test_support::dispatch_now(&e).max(at);
                    assert!(now <= start + 5_000., "{what}: still waiting at {now}");
                    e.handle(now, Event::TimerFired { timer });
                }
                actions = prepared_now(&mut e);
            };
            assert_eq!(error.outcome, Some(Outcome::NotSent), "{what}: {error:?}");
            assert!(
                error.message.contains("not sent: "),
                "{what}: {}",
                error.message
            );
            let stop = e.store().order("10").expect("the stop stays");
            assert_eq!(
                (stop.price, stop.status),
                (80., OrderStatus::Open),
                "{what}"
            );
        }
    }
}

/// Only the list told that it waits. A first move that is refused before anything is sent must not make the
/// second one forget that: it would cancel the waiting stop and place one that works at once.
#[test]
fn a_refused_first_move_does_not_make_the_second_one_replace_the_waiting_stop() {
    answer_listing_by_hand();
    for positioned in [true, false] {
        let (entry, leg) = (entry("B", "1"), leg("A", "Stop Market", "80"));
        let (mut e, _) = waiting(&entry, &leg);
        if !positioned {
            e.store_mut().set_positions(vec![]);
        }
        let actions = amend(&mut e, 91., None);
        let actions = answer_reads(&mut e, &actions, &entry, &leg);
        assert!(write(&actions).is_none());
        assert!(failure(&actions).is_some(), "past its order's price");

        let (id, price) = ("10".into(), Some(75.));
        e.handle(
            8_000.,
            Event::Command(Command::AmendOrder {
                command: 7,
                id,
                price,
                amount: None,
            }),
        );
        let mut actions = prepared_now(&mut e);
        if read(&actions, "frontendOpenOrders").is_some() {
            actions = answer_reads(&mut e, &actions, &entry, &leg);
        } else {
            let status = read(&actions, "orderStatus").expect("its own state is read");
            let body = json!({"status":"order","order":{"order":leg,"status":"open"}});
            reply(&mut e, &status, 200, &body.to_string());
            actions = prepared_now(&mut e);
        }
        let sent = write(&actions).unwrap_or_else(|| panic!("{:?}", failure(&actions)));
        assert!(
            sent.body.as_deref().unwrap().contains("batchModify"),
            "{positioned}"
        );
        reply(&mut e, &sent, 200, &resting(12));
        let until = safe_cex_engine::test_support::dispatch_now(&e) + 3_000.;
        let prepared = prepared_now(&mut e);
        let actions = advance_packet_timers(&mut e, prepared, until);
        assert!(done(&actions), "{:?}", failure(&actions));
        assert!(write(&actions).is_none(), "one change and nothing else");
    }
}

/// Should Hyperliquid ever end the old one and refuse the new, the trader learns that the stop is gone.
#[test]
fn a_waiting_stop_lost_in_a_move_is_told_as_a_stop() {
    for refusal in ["Order has invalid price.", "Order has zero size."] {
        let (entry, leg) = (entry("B", "1"), leg("A", "Stop Market", "80"));
        let (mut e, _) = waiting(&entry, &leg);
        let actions = amend(&mut e, 75., None);
        let actions = answer_reads(&mut e, &actions, &entry, &leg);
        let text = format!("Error placing new order during modify: {refusal}");
        let body =
            json!({"status":"ok","response":{"type":"order","data":{"statuses":[{"error":text}]}}});
        reply(&mut e, &write(&actions).unwrap(), 200, &body.to_string());
        let error = failure(&prepared_now(&mut e)).expect("told");
        assert_eq!(error.outcome, Some(Outcome::Unknown), "{}", error.message);
        assert!(error.message.contains("stop"), "{}", error.message);
        assert!(
            !error.message.contains("Your BTC-PERP order was cancelled"),
            "{}",
            error.message
        );
    }
}
