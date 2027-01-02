//! Orderly keeps a side's whole-position stop and take profit in one algo. Cancelling one leg
//! switches it off in place, so the other never leaves the exchange (TEAL-1546).
//! The shapes follow Orderly's documentation and its web SDK; they were not captured live.
mod support;
use safe_cex_engine::model::{OrderStatus, OrderType};
use safe_cex_engine::{Action, Command, Event, Method, Notice, Outcome, TimerId, VenueError};
use support::*;

#[derive(Clone, Copy, PartialEq)]
enum Leg {
    On,
    /// Off, with its last price still listed.
    Off,
    /// Off, and listed without a price.
    Unset,
}
use Leg::{Off, On, Unset};

fn child(id: u32, kind: &str, price: u32, leg: Leg) -> String {
    let price = if leg == Unset {
        String::new()
    } else {
        format!(r#""trigger_price":{price},"#)
    };
    format!(
        r#"{{"algo_order_id":{id},"root_algo_order_id":100,"algo_type":"{kind}","side":"SELL","algo_status":"NEW",{price}"type":"CLOSE_POSITION","reduce_only":true,"quantity":0,"is_activated":{}}}"#,
        leg == On
    )
}
/// The open algo list holding one pair: root 100, stop 101 and take profit 102.
fn pair(stop: Leg, take: Leg) -> String {
    format!(
        r#"[{{"algo_order_id":100,"root_algo_order_id":100,"symbol":"PERP_BTC_USDC","algo_type":"POSITIONAL_TP_SL","algo_status":"NEW","margin_mode":"CROSS","is_activated":true,"child_orders":[{},{}]}}]"#,
        child(101, "STOP_LOSS", 49000, stop),
        child(102, "TAKE_PROFIT", 55000, take),
    )
}

struct Ran {
    /// Every write, as its method, its path and its body.
    writes: Vec<(Method, String, String)>,
    result: Result<String, VenueError>,
}

/// Answers the command's writes from `answers` and each algo list from `lists`; the last of each
/// repeats. Status 0 loses the answer.
fn run(
    (e, tick): (&mut Driver, TimerId),
    ids: &[&str],
    answers: &[(u16, &str)],
    lists: &[&str],
) -> Ran {
    let mut now = 2000.0;
    let (mut writes, mut read) = (Vec::new(), 0);
    let mut timers = Vec::new();
    let ids = ids.iter().map(|id| (*id).to_owned()).collect();
    e.handle(
        now,
        Event::Command(Command::CancelOrders { command: 1, ids }),
    );
    for _ in 0..400 {
        let mut idle = true;
        let out = actions(e);
        for action in &out {
            match action {
                Action::SetTimer { timer, at_ms } => timers.push((*timer, *at_ms)),
                Action::Notice(Notice::CommandDone { command: 1, result }) => {
                    let result = Ok(result.clone());
                    return Ran { writes, result };
                }
                Action::Notice(Notice::CommandFailed { command: 1, error }) => {
                    let result = Err(error.clone());
                    return Ran { writes, result };
                }
                _ => (),
            }
        }
        for action in out {
            let Action::Http(r) = action else { continue };
            if r.method == Method::Get {
                let list = lists[read.min(lists.len() - 1)];
                read += usize::from(r.url.contains("/v1/algo/orders"));
                reply(e, &r, 200, &account_body(&r.url, ORDER, list, POSITIONS));
            } else {
                let (status, body) = answers[writes.len().min(answers.len() - 1)];
                let at = r.url.find("/v1/").unwrap();
                writes.push((
                    r.method,
                    r.url[at..].to_owned(),
                    r.body.clone().unwrap_or_default(),
                ));
                if status == 0 {
                    let error = "connection lost";
                    e.handle(
                        now,
                        Event::HttpFailed {
                            request: r.id,
                            error,
                        },
                    );
                } else {
                    reply(e, &r, status, body);
                }
            }
            idle = false;
        }
        if idle {
            timers.sort_by(|a, b| b.1.total_cmp(&a.1));
            let (timer, at) = timers.pop().unwrap_or((tick, now + 1000.0));
            now = f64::max(now, at);
            e.handle(now, Event::TimerFired { timer });
        }
    }
    panic!("no result after {writes:?}");
}
fn account(list: &str) -> (Driver, TimerId) {
    let (mut e, _, tick) = ready_ticking(ORDER, list, POSITIONS);
    // Reads already under way answer with the same list.
    for r in requests(&mut e) {
        reply(
            &mut e,
            &r,
            200,
            &account_body(&r.url, ORDER, list, POSITIONS),
        );
    }
    (e, tick)
}
fn legs(e: &Driver) -> Vec<(OrderType, f64, OrderStatus)> {
    e.store()
        .orders()
        .iter()
        .filter(|o| o.parent_id.as_deref() == Some("100"))
        .map(|o| (o.kind, o.price, o.status))
        .collect()
}
const STOP: (OrderType, f64, OrderStatus) = (OrderType::StopLoss, 49000.0, OrderStatus::Open);
const TAKE: (OrderType, f64, OrderStatus) = (OrderType::TakeProfit, 55000.0, OrderStatus::Open);
const EDITED: (u16, &str) = (200, r#"{"success":true,"data":{"status":"EDIT_SENT"}}"#);
const SENT: (u16, &str) = (200, r#"{"success":true,"data":{"status":"CANCEL_SENT"}}"#);
const REFUSED: (u16, &str) = (
    400,
    r#"{"success":false,"code":-1005,"message":"edit refused"}"#,
);

fn is_edit(write: &(Method, String, String), id: &str) {
    assert_eq!((write.0, write.1.as_str()), (Method::Put, "/v1/algo/order"));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&write.2).unwrap(),
        serde_json::json!({
            "order_id": 100,
            "child_orders": [{"order_id": id, "is_activated": false}],
        })
    );
}

#[test]
fn cancelling_one_leg_switches_it_off_and_leaves_the_other_alone() {
    let both = pair(On, On);
    for off in [Off, Unset] {
        for (id, list, left) in [("102", pair(On, off), STOP), ("101", pair(off, On), TAKE)] {
            let (mut e, tick) = account(&both);
            assert_eq!(legs(&e), [STOP, TAKE]);
            let ran = run((&mut e, tick), &[id], &[EDITED], &[&list]);
            assert_eq!(ran.writes.len(), 1, "{:?}", ran.writes);
            is_edit(&ran.writes[0], id);
            assert_eq!(ran.result.unwrap(), "[]");
            assert_eq!(legs(&e), [left]);
        }
    }
}

#[test]
fn a_refused_switch_off_changes_nothing_and_cancels_nothing() {
    let both = pair(On, On);
    let (mut e, tick) = account(&both);
    let ran = run((&mut e, tick), &["102"], &[REFUSED], &[&both]);
    assert_eq!(ran.writes.len(), 1);
    is_edit(&ran.writes[0], "102");
    assert_eq!(ran.result.unwrap_err().outcome, Some(Outcome::Rejected));
    assert_eq!(legs(&e), [STOP, TAKE]);
}

#[test]
fn a_switch_off_without_an_answer_is_never_resent_or_turned_into_a_cancel() {
    let both = pair(On, On);
    let (mut e, tick) = account(&both);
    let ran = run((&mut e, tick), &["102"], &[(0, "")], &[&both]);
    assert_eq!(ran.writes.len(), 1);
    assert_eq!(ran.result.unwrap_err().outcome, Some(Outcome::Unknown));
}

#[test]
fn a_leg_that_stays_listed_is_unconfirmed_and_nothing_else_is_sent() {
    let both = pair(On, On);
    let (mut e, tick) = account(&both);
    let ran = run((&mut e, tick), &["102"], &[EDITED], &[&both]);
    assert_eq!(ran.writes.len(), 1);
    assert_eq!(ran.result.unwrap_err().outcome, Some(Outcome::Unknown));
}

#[test]
fn a_pair_with_both_legs_off_is_cancelled() {
    // The other leg was cancelled at the same moment, from another device.
    let (both, empty) = (pair(On, On), pair(Unset, Unset));
    let (mut e, tick) = account(&both);
    let ran = run((&mut e, tick), &["102"], &[EDITED, SENT], &[&empty]);
    assert_eq!(ran.writes.len(), 2, "{:?}", ran.writes);
    is_edit(&ran.writes[0], "102");
    assert_eq!(ran.writes[1].0, Method::Delete);
    assert!(ran.writes[1].1.starts_with("/v1/algo/order?order_id=100&"));
    assert_eq!(ran.result.unwrap(), "[]");
    assert_eq!(legs(&e), []);
}

#[test]
fn a_leg_listed_as_off_is_no_order_and_does_not_hide_the_other() {
    for off in [Off, Unset] {
        assert_eq!(legs(&account(&pair(On, off)).0), [STOP]);
        assert_eq!(legs(&account(&pair(off, On)).0), [TAKE]);
    }
    // Cancelling the one leg that is on ends the whole pair.
    let list = pair(On, Unset);
    let (mut e, tick) = account(&list);
    let ran = run((&mut e, tick), &["101"], &[SENT], &["[]"]);
    assert_eq!(ran.writes.len(), 1);
    assert_eq!(ran.writes[0].0, Method::Delete);
}

#[test]
fn a_pair_whose_root_reads_as_off_too_is_cancelled() {
    let root_on = r#""margin_mode":"CROSS","is_activated":true"#;
    let empty = pair(Off, Off).replace(root_on, r#""margin_mode":"CROSS","is_activated":false"#);
    let (mut e, tick) = account(&pair(On, On));
    let ran = run((&mut e, tick), &["102"], &[EDITED, SENT], &[&empty]);
    assert_eq!(ran.writes.len(), 2, "{:?}", ran.writes);
    assert_eq!(ran.writes[1].0, Method::Delete);
    assert_eq!(ran.result.unwrap(), "[]");
    assert_eq!(legs(&e), []);
}

#[test]
fn a_pair_is_not_cancelled_while_a_leg_that_is_off_is_filling() {
    let empty = pair(Unset, Unset);
    let filling = empty.replacen(
        r#""algo_status":"NEW","type""#,
        r#""algo_status":"FILLED","type""#,
        1,
    );
    assert_ne!(filling, empty);
    let (mut e, tick) = account(&pair(On, On));
    let ran = run((&mut e, tick), &["102"], &[EDITED], &[&filling]);
    assert_eq!(ran.writes.len(), 1, "{:?}", ran.writes);
}

/// The stream sends each leg as its own row.
fn report(status: &str, root: u32, seq: u32) -> String {
    format!(
        r#"{{"topic":"algoexecutionreportv2","ts":3000,"data":{{"algoOrderId":102,"rootAlgoOrderId":{root},"symbol":"PERP_BTC_USDC","algoType":"TAKE_PROFIT","algoStatus":"{status}","side":"SELL","triggerPrice":56000,"quantity":0,"isActivated":false,"seq":{seq}}}}}"#
    )
}

#[test]
fn a_stream_row_never_opens_a_leg_that_is_off() {
    let (mut e, socket, _) = ready_ticking(ORDER, &pair(On, Off), POSITIONS);
    assert_eq!(legs(&e), [STOP]);
    ws(&mut e, socket, &report("NEW", 100, 1));
    assert_eq!(legs(&e), [STOP]);
}

#[test]
fn a_stream_row_that_ends_a_leg_is_heard_even_if_it_reads_as_off() {
    let (mut e, socket, _) = ready_ticking(ORDER, &pair(On, On), POSITIONS);
    assert_eq!(legs(&e), [STOP, TAKE]);
    ws(&mut e, socket, &report("CANCELLED", 100, 1));
    assert!(!legs(&e).contains(&TAKE), "{:?}", legs(&e));
}

/// An entry's legs read `is_activated: false` until it fills. They are set, so they stay listed.
#[test]
fn legs_waiting_for_their_entry_stay_listed() {
    let waiting = |kind, id, price| child(id, kind, price, Off);
    let bracket = format!(
        r#"[{{"algo_order_id":100,"root_algo_order_id":100,"symbol":"PERP_BTC_USDC","algo_type":"BRACKET","algo_status":"NEW","side":"BUY","type":"LIMIT","price":50000,"quantity":1,"margin_mode":"CROSS","is_activated":true,"child_orders":[{{"algo_order_id":110,"root_algo_order_id":100,"algo_type":"POSITIONAL_TP_SL","algo_status":"NEW","is_activated":false,"child_orders":[{},{}]}}]}}]"#,
        waiting("STOP_LOSS", 101, 49000),
        waiting("TAKE_PROFIT", 102, 55000),
    );
    let (mut e, socket, _) = ready_ticking(ORDER, &bracket, POSITIONS);
    let listed = legs(&e);
    assert!(listed.contains(&STOP), "{listed:?}");
    assert!(listed.contains(&TAKE), "{listed:?}");
    // A stream row moves one: its entry is an order, so the leg is still waiting, not off.
    ws(&mut e, socket, &report("NEW", 100, 1));
    let take = e.store().order("102").expect("the take profit is listed");
    assert_eq!((take.price, take.status), (56000.0, OrderStatus::Open));
}
