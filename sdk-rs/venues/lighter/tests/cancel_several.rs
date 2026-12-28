//! TEAL-1303: every order of a cancel request gets its own cancel and its own outcome. An
//! order that is already gone, or one Lighter refuses or leaves unanswered, stops no other.
mod support;
use safe_cex_engine::model::*;
use safe_cex_engine::{
    Action, Command, Engine, ErrorCause, Event, HttpRequest, Notice, Outcome, VenueError,
};
use safe_cex_venue_lighter::Lighter;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use support::*;

const OWNER: u32 = 8;
const SENT: &str = r#"{"code":200,"tx_hash":"cancel-hash"}"#;

/// Scripted venue: what each cancel answers and how Lighter lists each order after it.
struct Venue {
    engine: Engine<Lighter>,
    socket: safe_cex_engine::SocketId,
    timers: Timers,
    /// `sendTx` answers by order index, taken in turn; without one the ACK.
    answers: HashMap<u64, Vec<(u16, &'static str)>>,
    /// Orders whose cancel gets no answer at all.
    lost: HashSet<u64>,
    /// `(status, filled, size)` by order index, once its cancel was sent.
    rows: HashMap<u64, (&'static str, &'static str, &'static str)>,
    sent: Vec<u64>,
    proofs: usize,
    nonce: u64,
}

fn param(r: &HttpRequest, key: &str) -> String {
    let body = r.body.as_deref().unwrap();
    let raw = body
        .split('&')
        .find_map(|p| p.strip_prefix(key)?.strip_prefix('='))
        .unwrap();
    let mut out = Vec::new();
    let mut bytes = raw.bytes();
    while let Some(b) = bytes.next() {
        if b == b'%' {
            let pair = [bytes.next().unwrap(), bytes.next().unwrap()];
            out.push(u8::from_str_radix(std::str::from_utf8(&pair).unwrap(), 16).unwrap());
        } else {
            out.push(if b == b'+' { b' ' } else { b });
        }
    }
    String::from_utf8(out).unwrap()
}

impl Venue {
    /// Orders 42 (from the first list) and `others` rest on ETH.
    fn new(others: &[u64]) -> Self {
        let mut opts = options();
        opts.testnet = true;
        let (engine, socket, timers) = ready_tracked(opts);
        let mut venue = Self {
            engine,
            socket,
            timers,
            answers: HashMap::new(),
            lost: HashSet::new(),
            rows: HashMap::new(),
            sent: Vec::new(),
            proofs: 0,
            nonce: 10,
        };
        let base = venue.engine.store().order("42").unwrap().clone();
        let mut rows = vec![base.clone()];
        rows.extend(others.iter().map(|id| Order {
            id: id.to_string(),
            ..base.clone()
        }));
        venue.engine.store_mut().set_orders(rows);
        venue
    }
    fn ends(mut self, id: u64, status: &'static str, filled: &'static str) -> Self {
        self.rows.insert(id, (status, filled, "2"));
        self
    }
    fn cancel(&mut self, ids: &[u64]) -> Result<(), VenueError> {
        self.run(Command::CancelOrders {
            command: OWNER,
            ids: ids.iter().map(u64::to_string).collect(),
        })
    }
    fn stream(&mut self, now: f64, row: Value) {
        let text = json!({"channel":"account_all_orders:718895","orders":{"1":[row]}}).to_string();
        message(&mut self.engine, self.socket, now, &text);
    }
    /// Runs one command to its end, answering every request; `Err` is its failure.
    fn run(&mut self, command: Command) -> Result<(), VenueError> {
        self.engine.handle(NOW, Event::Command(command));
        let mut now = NOW;
        for _ in 0..4_000 {
            let actions = drain_at(&mut self.engine, &mut self.timers, now);
            let mut answered = false;
            for action in actions {
                match action {
                    Action::Notice(Notice::CommandDone { command: OWNER, .. }) => return Ok(()),
                    Action::Notice(Notice::CommandFailed {
                        command: OWNER,
                        error,
                    }) => return Err(error),
                    Action::Http(r) => {
                        answered = true;
                        self.answer(now, &r);
                    }
                    _ => {}
                }
            }
            if answered {
                continue;
            }
            let (timer, at) = self
                .timers
                .iter()
                .copied()
                .min_by(|a, b| a.1.total_cmp(&b.1))
                .expect("the command still waits on something");
            assert!(at < NOW + 60_000.0, "the command ends within its bound");
            self.timers.retain(|(own, _)| *own != timer);
            now = now.max(at);
            self.engine.handle(now, Event::TimerFired { timer });
        }
        panic!("the command never ended");
    }
    fn answer(&mut self, now: f64, r: &HttpRequest) {
        if r.url.contains("nextNonce") {
            let body = json!({"code":200,"nonce":self.nonce}).to_string();
            reply_at(&mut self.engine, now, r, 200, &body);
        } else if r.url.contains("sendTx") {
            assert_eq!(param(r, "tx_type"), "15", "only cancels are sent");
            let tx: Value = serde_json::from_str(&param(r, "tx_info")).unwrap();
            let id = tx["Index"].as_u64().unwrap();
            self.sent.push(id);
            self.nonce = tx["Nonce"].as_u64().unwrap() + 1;
            if self.lost.contains(&id) {
                self.engine.handle(
                    now,
                    Event::HttpFailed {
                        request: r.id,
                        error: "connection reset",
                    },
                );
                return;
            }
            let script = self.answers.get_mut(&id).filter(|v| !v.is_empty());
            let (status, body) = script.map_or((200, SENT), |script| script.remove(0));
            reply_at(&mut self.engine, now, r, status, body);
        } else if r.url.contains("accountOrders?") || r.url.contains("accountInactiveOrders?") {
            self.proofs += 1;
            // At most 100 rows a page, newest first; a client-index read has no match here.
            let mut ids: Vec<u64> = self.rows.keys().copied().collect();
            ids.sort_unstable_by(|a, b| b.cmp(a));
            let from: usize = r
                .url
                .split_once("cursor=")
                .map_or(0, |(_, at)| at.split('&').next().unwrap().parse().unwrap());
            let more = ids.len() > from + 100;
            let rows: Vec<Value> = ids
                .iter()
                .skip(from)
                .take(100)
                .map(|id| (id, self.rows[id]))
                .map(|(id, (status, filled, size))| {
                    json!({"order_index":id,"client_order_index":0,"market_id":1,"status":status,
                        "filled_base_amount":filled,"initial_base_amount":size})
                })
                .collect();
            let mut body = json!({"code":200,"orders":rows});
            if more {
                body["next_cursor"] = json!((from + 100).to_string());
            }
            reply_at(&mut self.engine, now, r, 200, &body.to_string());
        } else if r.url.contains("accountActiveOrders") {
            // Unanswered: a list read later must not settle a cancel by itself.
        } else {
            let body = if r.url.contains("/account?") {
                ACCOUNT
            } else {
                r#"{"code":200}"#
            };
            reply_at(&mut self.engine, now, r, 200, body);
        }
    }
}

/// `(status, error outcome)` of each order the request named, in its order.
fn elements(error: &VenueError) -> Vec<(String, Option<Outcome>)> {
    error
        .elements
        .as_ref()
        .expect("each order has its own row")
        .iter()
        .map(|row| {
            let wire = serde_json::to_value(row).unwrap();
            let outcome = wire["error"]["outcome"].as_str().map(|text| {
                serde_json::from_value::<Outcome>(json!(text)).unwrap_or(Outcome::Unknown)
            });
            (wire["status"].as_str().unwrap().to_owned(), outcome)
        })
        .collect()
}
fn statuses(error: &VenueError) -> Vec<String> {
    elements(error).into_iter().map(|(s, _)| s).collect()
}

/// The reported defect: an id the store does not know sat between two resting orders, and
/// neither of them was cancelled.
#[test]
fn an_order_already_gone_never_stops_the_others() {
    let mut v = Venue::new(&[43])
        .ends(42, "canceled", "0")
        .ends(43, "canceled", "0");
    let error = v.cancel(&[42, 777, 43]).unwrap_err();
    assert_eq!(v.sent, [42, 43], "both resting orders get their cancel");
    assert_eq!(error.outcome, Some(Outcome::Unknown), "{error:?}");
    assert_eq!(statuses(&error), ["applied", "unknown", "applied"]);
    assert!(error.message.contains("Check your fills"), "{error:?}");
    assert!(v.engine.store().order("42").is_none());
    assert!(v.engine.store().order("43").is_none());
}

/// The recent-orders read settles the gone one too, when Lighter lists it.
#[test]
fn a_gone_order_lighter_lists_as_cancelled_leaves_the_request_a_success() {
    let mut v = Venue::new(&[])
        .ends(42, "canceled", "0")
        .ends(777, "canceled", "0");
    v.cancel(&[777, 42]).unwrap();
    assert_eq!(v.sent, [42]);
}

#[test]
fn a_gone_order_lighter_lists_as_filled_is_already_filled() {
    let mut v = Venue::new(&[])
        .ends(42, "canceled", "0")
        .ends(777, "filled", "2");
    let error = v.cancel(&[777, 42]).unwrap_err();
    assert_eq!(v.sent, [42]);
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert_eq!(statuses(&error), ["notSent", "applied"]);
    assert!(error.message.contains("already filled"), "{error:?}");
}

#[test]
fn when_every_order_is_gone_nothing_is_sent_and_the_answer_says_so() {
    let mut v = Venue::new(&[]);
    let error = v.cancel(&[777, 778]).unwrap_err();
    assert!(v.sent.is_empty());
    assert_eq!(error.outcome, Some(Outcome::NotSent), "{error:?}");
    assert!(error.message.contains("777 not found"), "{error:?}");
    assert!(error.message.contains("778 not found"), "{error:?}");
}

/// Lighter's ACK only queues the transaction; the order may have filled first.
#[test]
fn an_acknowledged_cancel_of_a_filled_order_is_not_a_success() {
    let mut v = Venue::new(&[]).ends(42, "filled", "2");
    let error = v.cancel(&[42]).unwrap_err();
    assert_eq!(v.sent, [42]);
    assert_eq!(error.outcome, Some(Outcome::Rejected), "{error:?}");
    assert_eq!(error.cause_code, Some(ErrorCause::OrderGone), "{error:?}");
    assert_eq!(
        error.message,
        "Your ETH order had already filled (2 of 2) before the cancel, so it was not cancelled."
    );
}

#[test]
fn several_orders_all_filled_first_are_one_refusal() {
    let mut v = Venue::new(&[43])
        .ends(42, "filled", "2")
        .ends(43, "filled", "2");
    let error = v.cancel(&[42, 43]).unwrap_err();
    assert_eq!(error.outcome, Some(Outcome::Rejected), "{error:?}");
    assert_eq!(error.cause_code, Some(ErrorCause::OrderGone), "{error:?}");
    assert_eq!(statuses(&error), ["notSent", "notSent"]);
}

#[test]
fn a_part_filled_order_that_was_cancelled_is_a_success() {
    let mut v = Venue::new(&[]).ends(42, "canceled", "1");
    v.cancel(&[42]).unwrap();
    assert!(v.engine.store().order("42").is_none());
}

/// Nothing proves this one ended: it stays in the store and is never sent again.
#[test]
fn an_unproven_cancel_is_unknown_and_keeps_its_row() {
    let mut v = Venue::new(&[43]).ends(43, "canceled", "0");
    let error = v.cancel(&[42, 43]).unwrap_err();
    assert_eq!(v.sent, [42, 43], "never resent");
    assert_eq!(error.outcome, Some(Outcome::Unknown), "{error:?}");
    assert_eq!(statuses(&error), ["unknown", "applied"]);
    assert!(error.message.contains("may still be open"), "{error:?}");
    assert!(error.message.contains("fills"), "{error:?}");
    assert!(v.engine.store().order("42").is_some());
}

#[test]
fn a_refused_cancel_never_stops_the_ones_after_it() {
    let mut v = Venue::new(&[43, 44])
        .ends(43, "canceled", "0")
        .ends(44, "canceled", "0");
    v.answers
        .insert(42, vec![(200, r#"{"code":21707,"message":"refused"}"#)]);
    let error = v.cancel(&[42, 43, 44]).unwrap_err();
    assert_eq!(v.sent, [42, 43, 44]);
    assert_eq!(statuses(&error), ["notSent", "applied", "applied"]);
    assert!(error.message.contains("refused"), "{error:?}");
}

#[test]
fn a_cancel_without_an_answer_never_stops_the_ones_after_it() {
    for first in [true, false] {
        let mut v = Venue::new(&[43, 44])
            .ends(42, "canceled", "0")
            .ends(44, "canceled", "0")
            .ends(43, "canceled", "0");
        let lost = if first { 42 } else { 43 };
        v.rows.remove(&lost);
        v.lost.insert(lost);
        let error = v.cancel(&[42, 43, 44]).unwrap_err();
        assert_eq!(v.sent, [42, 43, 44], "each once, none resent");
        assert_eq!(error.outcome, Some(Outcome::Unknown), "{error:?}");
        let mut expected = ["applied"; 3];
        expected[usize::from(!first)] = "unknown";
        assert_eq!(statuses(&error), expected);
    }
}

/// The same for the last one, and for an unproven answer (5xx).
#[test]
fn a_last_cancel_without_an_answer_still_proves_the_others() {
    let mut v = Venue::new(&[43]).ends(42, "canceled", "0");
    v.answers.insert(43, vec![(503, "busy")]);
    let error = v.cancel(&[42, 43]).unwrap_err();
    assert_eq!(v.sent, [42, 43]);
    assert_eq!(statuses(&error), ["applied", "unknown"]);
    assert_eq!(error.outcome, Some(Outcome::Unknown));
}

/// Rule 3: an out-of-date list dropped the row; its kept copy still addresses the order.
#[test]
fn an_order_missing_from_the_list_still_gets_its_cancel() {
    for by_symbol in [false, true] {
        let mut v = Venue::new(&[43])
            .ends(42, "canceled", "0")
            .ends(43, "canceled", "0");
        let kept = v.engine.store().order("42").unwrap().clone();
        v.engine.store_mut().set_orders(vec![kept]);
        assert!(v.engine.store().order("43").is_none());
        if by_symbol {
            v.run(Command::CancelSymbolOrders {
                command: OWNER,
                symbol: "ETH".into(),
            })
            .unwrap();
        } else {
            v.cancel(&[42, 43]).unwrap();
        }
        assert_eq!(v.sent, [42, 43]);
    }
}

#[test]
fn a_cancel_by_symbol_reports_each_order() {
    let mut v = Venue::new(&[43, 44])
        .ends(42, "canceled", "0")
        .ends(43, "filled", "2")
        .ends(44, "canceled", "0");
    let error = v
        .run(Command::CancelSymbolOrders {
            command: OWNER,
            symbol: "ETH".into(),
        })
        .unwrap_err();
    assert_eq!(v.sent, [42, 43, 44]);
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert_eq!(statuses(&error), ["applied", "notSent", "applied"]);
}

/// The private stream says how an order ended: no later read is needed for it.
#[test]
fn an_order_the_stream_showed_ended_is_not_sent_again() {
    let row = |status: &str, filled: &str| {
        json!({"order_index":"43","market_id":1,"status":status,"type":"limit","time_in_force":1,
            "is_ask":false,"initial_base_amount":"2","filled_base_amount":filled,
            "remaining_base_amount":"0","price":"90"})
    };
    let mut v = Venue::new(&[43]).ends(42, "canceled", "0");
    v.stream(NOW + 1.0, row("canceled", "0"));
    v.cancel(&[43, 42]).unwrap();
    assert_eq!(v.sent, [42]);

    let mut v = Venue::new(&[43]).ends(42, "canceled", "0");
    v.stream(NOW + 1.0, row("filled", "2"));
    let error = v.cancel(&[43, 42]).unwrap_err();
    assert_eq!(v.sent, [42]);
    assert!(error.message.contains("already filled"), "{error:?}");
    let error = v.cancel(&[43]).unwrap_err();
    assert!(error.message.contains("already filled"), "{error:?}");
}

/// The same order named twice, by either of its ids, is one cancel.
#[test]
fn an_order_named_twice_is_cancelled_once() {
    let mut v = Venue::new(&[]).ends(42, "canceled", "0");
    v.cancel(&[42, 42]).unwrap();
    assert_eq!(v.sent, [42]);
}

/// More orders than the engine's independent-write allowance all get their cancel.
#[test]
fn a_very_large_cancel_sends_every_one() {
    let others: Vec<u64> = (100..230).collect();
    let mut v = Venue::new(&others).ends(42, "canceled", "0");
    for id in &others {
        v.rows.insert(*id, ("canceled", "0", "2"));
    }
    let mut ids = vec![42];
    ids.extend(&others);
    v.cancel(&ids).unwrap();
    assert_eq!(v.sent, ids);
}
