//! Editing a partly filled limit never buys its filled part again (TEAL-1185).
//! Hyperliquid's `orderStatus` keeps an open order's placement size, so every status here
//! says nothing has filled and only the open-orders listing tells the truth.
mod support;
use safe_cex_engine::log::LogEvent;
use safe_cex_engine::{Action, Command, Engine, Event, HttpRequest, Notice, Outcome, VenueError};
use safe_cex_venue_hyperliquid::Hyperliquid;
use serde_json::{Value, json};
use std::collections::VecDeque;
use support::*;

const CLOID: &str = "0x00000000000000000000000000000001";
const START: f64 = 2001.;
/// Longer than every read, retry and bound one amend can use.
const SETTLED: f64 = 30_000.;

/// A scripted Hyperliquid for order 9 and what replaces it.
struct Script {
    orig: f64,
    /// What each listing read says is still open; the last one repeats. `None`: not listed.
    listed: VecDeque<Option<f64>>,
    /// Each ended order's final `(status, original, unfilled)`; `None` never answers usefully.
    finals: VecDeque<Option<(&'static str, f64, f64)>>,
    /// The order's status once the listing has missed it.
    unlisted: &'static str,
    writes: VecDeque<Value>,
}
#[derive(Default, Debug)]
struct Seen {
    writes: Vec<Value>,
    done: Option<Value>,
    failed: Option<VenueError>,
    notices: Vec<LogEvent>,
}
impl Seen {
    fn sizes(&self) -> Vec<&str> {
        self.writes
            .iter()
            .map(|w| match w["type"].as_str() {
                Some("batchModify") => w["modifies"][0]["order"]["s"].as_str().unwrap(),
                Some("order") => w["orders"][0]["s"].as_str().unwrap(),
                Some("cancel" | "cancelByCloid") => "cancel",
                other => other.unwrap(),
            })
            .collect()
    }
    fn warned(&self, text: &str) -> bool {
        self.notices
            .iter()
            .any(|event| event.message.contains(text))
    }
    fn refused(&self) -> &VenueError {
        assert!(self.writes.is_empty(), "nothing is sent: {self:?}");
        let error = self.failed.as_ref().unwrap_or_else(|| panic!("{self:?}"));
        assert_eq!(error.outcome, Some(Outcome::NotSent), "{error:?}");
        error
    }
}

fn quote(
    e: &mut Engine<Hyperliquid>,
    socket: safe_cex_engine::SocketId,
    coin: &str,
    time: f64,
    bid: f64,
    ask: f64,
) {
    let symbol = if coin == "BTC" {
        "BTC-PERP"
    } else {
        "XYZ|FOO-PERP"
    };
    let now = safe_cex_engine::test_support::dispatch_now(e).max(1900.);
    e.handle(
        now,
        Event::Command(Command::SubscribeOrderBook {
            symbol: symbol.into(),
        }),
    );
    prepared_now(e);
    message(e, socket, now + 1., &json!({"channel":"bbo","data":{"coin":coin,"time":time,"bbo":[{"px":bid.to_string(),"sz":"1","n":1},{"px":ask.to_string(),"sz":"1","n":1}]}}).to_string());
    prepared_now(e);
}
fn row(oid: Value, orig: f64, open: f64) -> Value {
    json!({"coin":"BTC","oid":oid,"cloid":CLOID,"side":"B","limitPx":"90","origSz":orig.to_string(),
        "sz":open.to_string(),"reduceOnly":false,"orderType":"Limit","tif":"Gtc",
        "isTrigger":false,"children":[]})
}
fn rested(oid: u64) -> Value {
    json!({"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":oid}}]}}})
}
fn cancelled() -> Value {
    json!({"status":"ok","response":{"type":"cancel","data":{"statuses":["success"]}}})
}
fn refused(text: &str) -> Value {
    json!({"status":"ok","response":{"type":"order","data":{"statuses":[{"error":text}]}}})
}

fn drive(script: Script, price: Option<f64>, amount: Option<f64>) -> (Engine<Hyperliquid>, Seen) {
    drive_from(script, price, amount, |_, _| {})
}
/// Edits order 9 and answers everything Hyperliquid is asked until the engine goes quiet.
fn drive_from(
    mut script: Script,
    price: Option<f64>,
    amount: Option<f64>,
    before_final: impl Fn(&mut Engine<Hyperliquid>, safe_cex_engine::SocketId),
) -> (Engine<Hyperliquid>, Seen) {
    answer_listing_by_hand();
    answer_final_by_hand();
    let (mut e, socket) = ready("disabled");
    quote(&mut e, socket, "BTC", 1900., 99., 101.);
    let frame = json!({"channel":"orderUpdates","data":[
        {"order":row(json!(9), script.orig, script.orig),"status":"open"}]});
    message(&mut e, socket, 1900., &frame.to_string());
    prepared_now(&mut e);
    e.handle(
        START,
        Event::Command(Command::AmendOrder {
            command: 7,
            id: "9".into(),
            price,
            amount,
        }),
    );
    let mut seen = Seen::default();
    let mut timers: Vec<(safe_cex_engine::TimerId, f64)> = Vec::new();
    let mut now = START;
    let mut name = "open";
    while now < SETTLED {
        let mut requests: Vec<HttpRequest> = Vec::new();
        for action in prepared_now(&mut e) {
            match action {
                Action::Http(r) => requests.push(r),
                Action::SetTimer { timer, at_ms } => {
                    timers.retain(|(t, _)| *t != timer);
                    timers.push((timer, at_ms));
                }
                Action::ClearTimer { timer } => timers.retain(|(t, _)| *t != timer),
                Action::Notice(Notice::CommandDone { command: 7, result }) => {
                    assert!(seen.done.is_none() && seen.failed.is_none(), "one outcome");
                    seen.done = Some(serde_json::from_str(&result).unwrap());
                }
                Action::Notice(Notice::CommandFailed { command: 7, error }) => {
                    assert!(seen.done.is_none() && seen.failed.is_none(), "one outcome");
                    seen.failed = Some(error);
                }
                Action::Notice(Notice::Event(event)) => seen.notices.push(event),
                _ => {}
            }
        }
        let mut answered = false;
        for r in &requests {
            let sent: Value = serde_json::from_str(r.body.as_deref().unwrap_or("{}")).unwrap();
            let body = if r.url.ends_with("/exchange") {
                seen.writes.push(sent["action"].clone());
                script.writes.pop_front().expect("an unscripted write")
            } else if kind(r) == "frontendOpenOrders" && seen.writes.is_empty() {
                let open = match script.listed.len() {
                    1 => script.listed[0],
                    _ => script.listed.pop_front().unwrap(),
                };
                if open.is_none() {
                    name = script.unlisted;
                }
                match open {
                    Some(open) => json!([row(json!(9), script.orig, open)]),
                    None => json!([]),
                }
            } else if kind(r) == "orderStatus" {
                let status = |status: &str, orig: f64, open: f64| {
                    json!({"status":"order",
                    "order":{"order":row(sent["oid"].clone(), orig, open),"status":status}})
                };
                if seen.writes.is_empty() {
                    status(name, script.orig, script.orig)
                } else {
                    before_final(&mut e, socket);
                    match script.finals.pop_front().flatten() {
                        Some((name, orig, open)) => status(name, orig, open),
                        // Still called open, with the placement size it keeps while open.
                        None => status("open", script.orig, script.orig),
                    }
                }
            } else {
                continue;
            };
            reply(&mut e, r, 200, &body.to_string());
            answered = true;
        }
        if answered {
            continue;
        }
        timers.sort_by(|a, b| b.1.total_cmp(&a.1));
        let Some((timer, at)) = timers.pop() else {
            break;
        };
        now = at.max(now);
        if now < SETTLED {
            e.handle(now, Event::TimerFired { timer });
        }
    }
    (e, seen)
}
/// Partly filled, then left alone: the native modify's own final read agrees.
fn quiet(orig: f64, filled: f64) -> Script {
    Script {
        orig,
        listed: [Some(orig - filled)].into(),
        finals: [Some(("canceled", orig, orig - filled))].into(),
        unlisted: "open",
        writes: [rested(12)].into(),
    }
}

#[test]
fn a_smaller_total_sends_only_what_is_left_of_it() {
    let (e, seen) = drive(quiet(340., 160.), None, Some(250.));
    assert_eq!(seen.sizes(), ["90"], "{seen:?}");
    assert_eq!(seen.done.as_ref().unwrap()["orderIds"], json!(["12"]));
    assert!(
        seen.notices
            .iter()
            .all(|n| n.level < safe_cex_engine::log::Level::Warn),
        "{seen:?}"
    );
    assert!(e.store().order("9").is_none());
}
#[test]
fn a_larger_total_and_a_new_price_send_only_what_is_left() {
    // The app's own size edit: it asks for filled plus the open size the user typed.
    let (_, seen) = drive(quiet(340., 160.), Some(85.), Some(160. + 250.));
    assert_eq!(seen.sizes(), ["250"], "{seen:?}");
    assert_eq!(seen.writes[0]["modifies"][0]["order"]["p"], "85");
}
#[test]
fn a_price_only_edit_keeps_what_is_left() {
    let (_, seen) = drive(quiet(380., 190.), Some(85.), None);
    assert_eq!(seen.sizes(), ["190"], "{seen:?}");
}
#[test]
fn an_unfilled_order_keeps_its_whole_size() {
    let (_, seen) = drive(quiet(380., 0.), Some(85.), None);
    assert_eq!(seen.sizes(), ["380"], "{seen:?}");
}
#[test]
fn a_total_at_or_below_the_filled_part_is_refused_unsent() {
    for total in [200., 270.] {
        let (e, seen) = drive(quiet(450., 270.), None, Some(total));
        let error = seen.refused();
        assert!(
            error.message.contains("must exceed the 270 already filled"),
            "{error:?}"
        );
        let order = e.store().order("9").unwrap();
        assert_eq!(order.status, safe_cex_engine::model::OrderStatus::Open);
    }
}
#[test]
fn an_order_with_nothing_left_sends_nothing_and_says_it_filled() {
    let (_, seen) = drive(quiet(340., 340.), Some(85.), None);
    assert!(seen.refused().message.contains("filled"), "{seen:?}");
}
#[test]
fn an_order_missing_from_the_listing_is_read_again_then_refused_unsent() {
    let found = Script {
        listed: [None, Some(180.)].into(),
        ..quiet(340., 160.)
    };
    let (_, seen) = drive(found, Some(85.), None);
    assert_eq!(
        seen.sizes(),
        ["180"],
        "a lagging listing recovers: {seen:?}"
    );
    let (_, seen) = drive(
        Script {
            listed: [None].into(),
            ..quiet(340., 160.)
        },
        Some(85.),
        None,
    );
    assert!(
        seen.refused()
            .message
            .contains("how much of this order has filled could not be confirmed"),
        "{seen:?}"
    );
}
#[test]
fn an_order_that_filled_before_the_listing_says_so() {
    let script = Script {
        listed: [None].into(),
        unlisted: "filled",
        ..quiet(340., 340.)
    };
    let (_, seen) = drive(script, Some(85.), None);
    assert!(
        seen.refused().message.contains("already filled"),
        "{seen:?}"
    );
}
#[test]
fn what_is_left_rounds_down_to_the_lot() {
    let (_, seen) = drive(quiet(3., 1.), Some(85.), Some(2.123459));
    assert_eq!(seen.sizes(), ["1.12345"], "{seen:?}");
}

#[test]
fn a_fill_between_the_read_and_the_modify_cuts_the_new_order_down() {
    let script = Script {
        finals: [
            // Still called open once, then ended with 30 more filled than was read.
            None,
            Some(("canceled", 340., 150.)),
            Some(("canceled", 90., 90.)),
        ]
        .into(),
        writes: [rested(12), rested(13)].into(),
        ..quiet(340., 160.)
    };
    let (e, seen) = drive(script, None, Some(250.));
    // 250 asked, 190 filled in the end: 60 rests.
    assert_eq!(seen.sizes(), ["90", "60"], "{seen:?}");
    assert_eq!(
        seen.writes[1]["modifies"][0]["oid"], 12,
        "the new order is cut"
    );
    assert_eq!(
        seen.done.as_ref().unwrap()["orderIds"],
        json!(["13"]),
        "{seen:?}"
    );
    assert!(e.store().order("12").is_none() && e.store().order("13").is_some());
}
#[test]
fn a_fill_while_the_cut_is_sent_is_cut_too() {
    let script = Script {
        finals: [
            Some(("canceled", 340., 150.)),
            Some(("canceled", 90., 80.)),
            Some(("canceled", 60., 60.)),
        ]
        .into(),
        writes: [rested(12), rested(13), rested(14)].into(),
        ..quiet(340., 160.)
    };
    let (_, seen) = drive(script, None, Some(250.));
    assert_eq!(seen.sizes(), ["90", "60", "50"], "{seen:?}");
    assert_eq!(seen.done.as_ref().unwrap()["orderIds"], json!(["14"]));
}
#[test]
fn a_fill_that_leaves_nothing_cancels_the_new_order() {
    let script = Script {
        finals: [Some(("filled", 340., 0.))].into(),
        writes: [rested(12), cancelled()].into(),
        ..quiet(340., 160.)
    };
    let (e, seen) = drive(script, Some(85.), None);
    assert_eq!(seen.sizes(), ["180", "cancel"], "{seen:?}");
    // The new order kept the client ID.
    let cloid = &seen.writes[0]["modifies"][0]["order"]["c"];
    assert_eq!(&seen.writes[1]["cancels"][0]["cloid"], cloid);
    assert!(
        seen.warned("filled further while it was being changed"),
        "{seen:?}"
    );
    assert!(e.store().order("12").is_none());
}
#[test]
fn a_cut_that_fails_is_shown() {
    let script = Script {
        finals: [Some(("canceled", 340., 150.))].into(),
        writes: [
            rested(12),
            refused("Price must be divisible by tick size. asset=0"),
        ]
        .into(),
        ..quiet(340., 160.)
    };
    let (e, seen) = drive(script, None, Some(250.));
    assert_eq!(seen.sizes(), ["90", "60"], "never resent: {seen:?}");
    let error = seen.failed.as_ref().unwrap_or_else(|| panic!("{seen:?}"));
    assert!(
        error
            .message
            .contains("may still be open for more than you asked"),
        "{error:?}"
    );
    assert!(e.store().order("12").is_some(), "the new order still rests");
}
#[test]
fn final_fills_that_never_arrive_are_shown_and_nothing_is_resent() {
    let script = Script {
        finals: [None].into(),
        ..quiet(340., 160.)
    };
    let (_, seen) = drive(script, None, Some(250.));
    assert_eq!(seen.sizes(), ["90"], "{seen:?}");
    assert_eq!(seen.done.as_ref().unwrap()["orderIds"], json!(["12"]));
    assert!(
        seen.warned("may still be open for more than you asked"),
        "{seen:?}"
    );
}
#[test]
fn an_unconfirmed_modify_stays_unknown_and_is_never_sent_again() {
    let script = Script {
        writes: [json!({"status":"ok"})].into(),
        ..quiet(340., 160.)
    };
    let (_, seen) = drive(script, None, Some(250.));
    assert_eq!(seen.sizes(), ["90"], "{seen:?}");
    assert_eq!(
        seen.failed.as_ref().unwrap().outcome,
        Some(Outcome::Unknown),
        "{seen:?}"
    );
}

/// A price the market already reached cannot use HL's post-only modify, so the order is
/// cancelled first; its final fills then size the replacement exactly.
fn crossing(finals: impl Into<VecDeque<Option<(&'static str, f64, f64)>>>) -> Seen {
    let script = Script {
        finals: finals.into(),
        writes: [cancelled(), rested(12)].into(),
        ..quiet(340., 160.)
    };
    drive(script, Some(105.), Some(250.)).1
}
#[test]
fn a_cancelled_order_is_replaced_by_what_its_final_fills_leave() {
    let seen = crossing([None, Some(("canceled", 340., 150.))]);
    assert_eq!(seen.sizes(), ["cancel", "60"], "{seen:?}");
    assert_eq!(seen.done.as_ref().unwrap()["orderIds"], json!(["12"]));
}
#[test]
fn an_order_filled_before_its_cancel_is_not_replaced() {
    for last in [("filled", 340., 0.), ("canceled", 340., 90.)] {
        let seen = crossing([Some(last)]);
        assert_eq!(seen.sizes(), ["cancel"], "{seen:?}");
        let error = seen.failed.as_ref().unwrap();
        assert!(
            error.message.contains("nothing more was placed"),
            "{error:?}"
        );
        assert!(!error.message.contains("replacement"), "{error:?}");
    }
}
#[test]
fn a_cancelled_order_with_unknown_fills_is_not_replaced() {
    let seen = crossing([None]);
    assert_eq!(seen.sizes(), ["cancel"], "{seen:?}");
    let error = seen.failed.as_ref().unwrap();
    assert!(error.message.contains("was not placed again"), "{error:?}");
    assert!(
        error
            .message
            .contains("Check your open orders and position"),
        "{error:?}"
    );
}
#[test]
fn the_streams_own_cancel_frame_does_not_end_the_amend() {
    let script = Script {
        writes: [cancelled(), rested(12)].into(),
        ..quiet(340., 160.)
    };
    let (_, seen) = drive_from(script, Some(105.), Some(250.), |e, socket| {
        let frame = json!({"channel":"orderUpdates","data":[
            {"order":row(json!(9), 340., 180.),"status":"canceled"}]});
        let now = safe_cex_engine::test_support::dispatch_now(e);
        message(e, socket, now, &frame.to_string());
    });
    assert_eq!(seen.sizes(), ["cancel", "90"], "{seen:?}");
    assert!(seen.done.is_some(), "{seen:?}");
}
