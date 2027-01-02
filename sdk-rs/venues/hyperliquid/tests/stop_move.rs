//! TEAL-1158: a stop, whole-position or sized, moves by placing the new one first, and the old one
//! is cancelled only once an order list shows the new one.
mod support;
use safe_cex_engine::model::OrderStatus;
use safe_cex_engine::{
    Action, Command, Engine, Event, HttpRequest, Notice, Outcome, SocketId, VenueError,
};
use safe_cex_venue_hyperliquid::Hyperliquid;
use serde_json::{Value, json};
use support::*;

const TAGGED: &str = "0x74736173aaaaaaaaaaaaaaaaaaaaaaaa";
const TRADERS: &str = "0x11111111111111111111111111111111";
const WAITING: &str =
    r#"{"status":"ok","response":{"type":"order","data":{"statuses":["waitingForTrigger"]}}}"#;
const RESTING: &str =
    r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":12}}]}}}"#;
const CANCELLED: &str =
    r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":["success"]}}}"#;

fn stop(oid: u64, trigger: &str, size: &str, cloid: &Value) -> Value {
    json!({"coin":"BTC","oid":oid,"side":"A","limitPx":"70","triggerPx":trigger,
        "origSz":size,"sz":size,"reduceOnly":true,"orderType":"Stop Market",
        "children":[],"isTrigger":true,"isPositionTpsl":size=="0","cloid":cloid})
}
fn stream(e: &mut Engine<Hyperliquid>, s: SocketId, row: &Value, status: &str) -> Vec<Action> {
    let now = safe_cex_engine::test_support::dispatch_now(e);
    let frame = json!({"channel":"orderUpdates","data":[{"order":row,"status":status}]});
    message(e, s, now, &frame.to_string());
    prepared_now(e)
}
fn writes(actions: &[Action]) -> Vec<&HttpRequest> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Http(r) if r.url.ends_with("/exchange") => Some(r),
            _ => None,
        })
        .collect()
}
fn action(r: &HttpRequest) -> Value {
    serde_json::from_str::<Value>(r.body.as_deref().unwrap()).unwrap()["action"].clone()
}
fn failure(actions: &[Action]) -> Option<&VenueError> {
    actions.iter().find_map(|a| match a {
        Action::Notice(Notice::CommandFailed { command: 90, error }) => Some(error),
        _ => None,
    })
}
fn show_error(error: &VenueError) -> String {
    serde_json::to_string(error).unwrap()
}
fn done(actions: &[Action]) -> bool {
    actions
        .iter()
        .any(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 90, .. })))
}
/// Fires every timer set so far that is due by `until`, and those they set.
struct Clock(Vec<Action>);
impl Clock {
    fn run(&mut self, e: &mut Engine<Hyperliquid>, more: Vec<Action>, until: f64) -> Vec<Action> {
        self.0.extend(more);
        let mut seen = Vec::new();
        loop {
            let due = self
                .0
                .iter()
                .enumerate()
                .filter_map(|(i, a)| match a {
                    Action::SetTimer { timer, at_ms } if *at_ms <= until => {
                        Some((i, *timer, *at_ms))
                    }
                    _ => None,
                })
                .min_by(|a, b| a.2.total_cmp(&b.2));
            let Some((index, timer, at)) = due else {
                return seen;
            };
            self.0.remove(index);
            e.handle(
                at.max(safe_cex_engine::test_support::dispatch_now(e)),
                Event::TimerFired { timer },
            );
            for next in prepared_now(e) {
                match next {
                    Action::SetTimer { .. } => self.0.push(next),
                    _ => seen.push(next),
                }
            }
        }
    }
}
struct Moving {
    e: Engine<Hyperliquid>,
    s: SocketId,
    clock: Clock,
    place: HttpRequest,
    size: &'static str,
}
fn moving(cloid: &Value) -> Moving {
    moving_a(cloid, "0")
}
/// Moves a stop of this size from 80 to 75; "0" is the whole position.
fn moving_a(cloid: &Value, size: &'static str) -> Moving {
    let row = stop(9, "80", size, cloid);
    let (mut e, s) = ready("disabled");
    let mut clock = Clock(Vec::new());
    clock.0.extend(stream(&mut e, s, &row, "open"));
    e.handle(
        2000.,
        Event::Command(Command::AmendOrder {
            command: 90,
            id: "9".into(),
            price: Some(75.),
            amount: None,
        }),
    );
    let actions = prepared_now(&mut e);
    let read = actions
        .iter()
        .find_map(|a| match a {
            Action::Http(r) if kind(r) == "orderStatus" => Some(r.clone()),
            _ => None,
        })
        .unwrap();
    clock.0.extend(actions);
    let text = json!({"status":"order","order":{"order":row,"status":"open"}}).to_string();
    reply(&mut e, &read, 200, &text);
    let actions = prepared_now(&mut e);
    let place = writes(&actions)[0].clone();
    clock.0.extend(actions);
    let sent = action(&place);
    assert_eq!(sent["type"], "order", "the new stop goes first");
    let grouping = if size == "0" { "positionTpsl" } else { "na" };
    assert_eq!(sent["grouping"], grouping);
    assert_eq!(sent["orders"][0]["r"], true);
    assert_eq!(sent["orders"][0]["t"]["trigger"]["triggerPx"], "75");
    assert_eq!(sent["orders"][0]["s"], size);
    assert_eq!(e.store().order("9").unwrap().status, OrderStatus::Open);
    Moving {
        e,
        s,
        clock,
        place,
        size,
    }
}
impl Moving {
    fn cloid(&self) -> Value {
        action(&self.place)["orders"][0]["c"].clone()
    }
    fn answer(&mut self, request: &HttpRequest, body: &str) -> Vec<Action> {
        reply(&mut self.e, request, 200, body);
        prepared_now(&mut self.e)
    }
    fn accept(&mut self) {
        let place = self.place.clone();
        // HL answers a sized stop with its order ID, also one that fires at once.
        let answer = if self.size == "0" { WAITING } else { RESTING };
        let actions = self.answer(&place, answer);
        assert!(
            writes(&actions).is_empty(),
            "an answer proves nothing rests"
        );
        assert!(!done(&actions));
        self.clock.0.extend(actions);
    }
    fn show(&mut self) {
        let row = stop(12, "75", self.size, &self.cloid());
        let actions = stream(&mut self.e, self.s, &row, "open");
        self.clock.0.extend(actions);
    }
    fn until(&mut self, at: f64) -> Vec<Action> {
        self.clock.run(&mut self.e, Vec::new(), at)
    }
    fn positions(&mut self, at: f64, open: bool) {
        let state = state(at, open);
        let frame = json!({"channel":"clearinghouseState","data":{
            "user":"0x14791697260e4c9a71f18484c9f997b308e59325","dex":"","clearinghouseState":state}});
        message(&mut self.e, self.s, at, &frame.to_string());
        let actions = prepared_now(&mut self.e);
        self.clock.0.extend(actions);
    }
}
fn state(at: f64, open: bool) -> Value {
    let rows = if open {
        json!([{"position":{"coin":"BTC","szi":"2","entryPx":"100","positionValue":"200",
            "unrealizedPnl":"0","liquidationPx":"50","marginUsed":"20",
            "leverage":{"type":"cross","value":10}}}])
    } else {
        json!([])
    };
    json!({"assetPositions":rows,"marginSummary":{"accountValue":"1000","totalMarginUsed":"0"},"time":at})
}

#[test]
fn the_old_stop_is_cancelled_only_once_a_list_shows_the_new_one() {
    for (cloid, tagged, size) in [
        (json!(TAGGED), true, "0"),
        (json!(TRADERS), false, "0"),
        (Value::Null, false, "0"),
        (json!(TAGGED), true, "1"),
        (json!(TRADERS), false, "1"),
    ] {
        let mut m = moving_a(&cloid, size);
        let new = m.cloid();
        assert_eq!(new.as_str().unwrap().starts_with("0x74736173"), tagged);
        assert_ne!(new, cloid);
        m.accept();
        assert!(writes(&m.until(4000.)).is_empty());
        assert_eq!(m.e.store().order("9").unwrap().status, OrderStatus::Open);
        m.show();
        let actions = m.until(5000.);
        let sent = writes(&actions);
        assert_eq!(sent.len(), 1, "{actions:?}");
        assert_eq!(cancelled_oids(&action(sent[0])), [9]);
        let cancel = sent[0].clone();
        let actions = m.answer(&cancel, CANCELLED);
        assert!(done(&actions), "{actions:?}");
        assert!(m.e.store().order("9").is_none());
        assert_eq!(m.e.store().order("12").unwrap().price, 75.);
    }
}

#[test]
fn a_native_answer_naming_the_new_stop_is_not_a_list() {
    let mut m = moving(&json!(TRADERS));
    let place = m.place.clone();
    let resting = r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":12}}]}}}"#;
    let actions = m.answer(&place, resting);
    m.clock.0.extend(actions);
    assert!(writes(&m.until(4000.)).is_empty());
    m.show();
    assert_eq!(writes(&m.until(5000.)).len(), 1);
}

#[test]
fn a_refused_new_stop_leaves_the_old_one_untouched() {
    let mut m = moving(&json!(TAGGED));
    let before = m.e.store().order("9").unwrap().clone();
    let place = m.place.clone();
    let actions = m.answer(
        &place,
        r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"error":"Invalid TP/SL price."}]}}}"#,
    );
    let error = failure(&actions).expect("told");
    assert_eq!(error.outcome, Some(Outcome::Rejected));
    assert_eq!(error.protection, None);
    assert_eq!(
        error.message,
        "Invalid TP/SL price; Your BTC-PERP stop was not moved, and the old stop at 80 is still in place"
    );
    m.clock.0.extend(actions);
    assert!(
        writes(&m.until(20_000.)).is_empty(),
        "no cancel and no put-back"
    );
    assert_eq!(m.e.store().order("9"), Some(&before));
}

#[test]
fn a_new_stop_refused_for_its_distance_leaves_the_old_one_untouched() {
    let mut m = moving(&json!(TAGGED));
    let before = m.e.store().order("9").unwrap().clone();
    let place = m.place.clone();
    let actions = m.answer(
        &place,
        r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"error":"Order price cannot be more than 80% away from the reference price"}]}}}"#,
    );
    let error = failure(&actions).expect("told");
    assert_eq!(error.outcome, Some(Outcome::Rejected));
    assert_eq!(
        error.message,
        "Order price cannot be more than 80% away from the reference price; Your BTC-PERP stop was not moved, and the old stop at 80 is still in place"
    );
    m.clock.0.extend(actions);
    assert!(
        writes(&m.until(20_000.)).is_empty(),
        "no cancel and no put-back"
    );
    assert_eq!(m.e.store().order("9"), Some(&before));
}

#[test]
fn an_unknown_answer_or_a_stop_never_listed_keeps_the_old_one() {
    for lost in [true, false] {
        let mut m = moving(&json!(TRADERS));
        let actions = if lost {
            m.e.handle(
                2334.,
                Event::HttpFailed {
                    request: m.place.id,
                    error: "reply lost after send",
                },
            );
            prepared_now(&mut m.e)
        } else {
            m.accept();
            assert!(failure(&m.until(11_000.)).is_none());
            m.until(13_000.)
        };
        let error = failure(&actions).expect("told").clone();
        // Accepted and never listed is the engine's partial: no outcome, and its id is named.
        let outcome = lost.then_some(Outcome::Unknown);
        assert_eq!(error.outcome, outcome, "{}", show_error(&error));
        assert_eq!(error.partial.is_none(), lost);
        for part in ["80", "75", "may still be open", "heck your open orders"] {
            assert!(
                error.message.contains(part),
                "lost={lost}: {}",
                error.message
            );
        }
        m.clock.0.extend(actions);
        m.show();
        assert!(writes(&m.until(30_000.)).is_empty(), "lost={lost}");
        assert_eq!(m.e.store().order("9").unwrap().status, OrderStatus::Open);
    }
}

#[test]
fn a_cancel_that_fails_names_both_stops() {
    for lost in [true, false] {
        let mut m = moving(&json!(TRADERS));
        m.accept();
        m.show();
        let actions = m.until(5000.);
        let cancel = writes(&actions)[0].clone();
        let actions = if lost {
            m.e.handle(
                5000.,
                Event::HttpFailed {
                    request: cancel.id,
                    error: "reply lost after send",
                },
            );
            prepared_now(&mut m.e)
        } else {
            m.answer(
                &cancel,
                r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":[{"error":"Cancel refused."}]}}}"#,
            )
        };
        let error = failure(&actions).expect("told");
        assert_eq!(
            error.outcome,
            Some(Outcome::Unknown),
            "{}",
            show_error(error)
        );
        let told = "The new stop at 75 is open, and the old one at 80 may still be open too";
        assert!(error.message.contains(told), "{}", show_error(error));
        assert!(m.e.store().order("12").is_some());
        m.clock.0.extend(actions);
        assert!(
            writes(&m.until(30_000.)).is_empty(),
            "never resent or put back"
        );
    }
}

#[test]
fn a_closed_position_is_cleaned_up_only_on_a_fresh_read() {
    for still_open in [false, true] {
        let mut m = moving(&json!(TRADERS));
        m.accept();
        m.show();
        m.positions(2400., false);
        assert!(m.e.store().positions().is_empty());
        let actions = m.until(3000.);
        assert!(
            writes(&actions).is_empty(),
            "a stream frame alone proves nothing"
        );
        let read = actions
            .iter()
            .find_map(|a| match a {
                Action::Http(r) if kind(r) == "clearinghouseState" => Some(r.clone()),
                _ => None,
            })
            .expect("a fresh position read");
        // TEAL-797: the move waits on it, so background reads cannot hold it back.
        assert_eq!(
            m.e.http_read_class(read.id),
            safe_cex_engine::HttpReadClass::Critical
        );
        let body = state(3100., still_open).to_string();
        let actions = m.answer(&read, &body);
        m.clock.0.extend(actions);
        let actions = m.until(4000.);
        let cancel = writes(&actions)[0].clone();
        let mut oids = vec![9];
        if !still_open {
            oids.push(12);
        }
        assert_eq!(cancelled_oids(&action(&cancel)), oids);
        let two = r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":["success","success"]}}}"#;
        let actions = m.answer(&cancel, if still_open { CANCELLED } else { two });
        assert_eq!(done(&actions), still_open);
        if !still_open {
            let error = failure(&actions).expect("told");
            assert!(
                error
                    .message
                    .contains("position closed while its stop was moving")
            );
        }
    }
}

#[test]
fn other_orders_go_out_while_a_new_stop_is_awaited() {
    let mut m = moving(&json!(TRADERS));
    m.accept();
    let now = safe_cex_engine::test_support::dispatch_now(&m.e);
    m.e.handle(
        now,
        Event::Command(Command::PlaceOrders {
            command: 91,
            orders: vec![
                serde_json::from_str(
                    r#"{"symbol":"BTC-PERP","type":"limit","side":"sell","price":110,"amount":1,"reduceOnly":true}"#,
                )
                .unwrap(),
            ],
        }),
    );
    let mut actions = prepared_now(&mut m.e);
    let later = m.clock.run(&mut m.e, actions.clone(), 3000.);
    actions.extend(later);
    let close = writes(&actions)[0].clone();
    assert_eq!(action(&close)["orders"][0]["p"], "110");
    let resting = r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":20}}]}}}"#;
    let actions = m.answer(&close, resting);
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 91, .. })))
    );
    m.clock.0.extend(actions);
    m.show();
    let actions = m.until(5000.);
    let cancel = writes(&actions)[0].clone();
    assert_eq!(cancelled_oids(&action(&cancel)), [9]);
    // Already gone when the cancel lands: the move still ends cleanly.
    let gone = r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":[{"error":"Order was never placed, already canceled, or filled."}]}}}"#;
    let actions = m.answer(&cancel, gone);
    assert!(done(&old_stop_is(&mut m, &actions, "canceled", &[])));
}
/// The client ID a status read names, if it names one.
fn asked_by(read: &HttpRequest) -> Value {
    let body: Value = serde_json::from_str(read.body.as_deref().unwrap()).unwrap();
    Some(body["oid"].clone())
        .filter(Value::is_string)
        .unwrap_or_default()
}
/// Answers what the old stop's own status says, and then the open orders.
fn old_stop_is(m: &mut Moving, actions: &[Action], status: &str, open: &[Value]) -> Vec<Action> {
    let read = actions.iter().find_map(|a| match a {
        Action::Http(r) if kind(r) == "orderStatus" => Some(r.clone()),
        _ => None,
    });
    let mut old = stop(9, "80", "0", &Value::Null);
    old["cloid"] = asked_by(read.as_ref().expect("its final status is read"));
    let body = json!({"status":"order","order":{"order":old,"status":status}});
    reply(&mut m.e, &read.unwrap(), 200, &body.to_string());
    let mut actions = prepared_now(&mut m.e);
    actions.extend(answer_open_orders(&mut m.e, &actions, open));
    actions
}

/// An edit elsewhere may rest the old stop under a new order ID, without its client ID (TEAL-1596).
#[test]
fn an_old_stop_the_cancel_could_not_find_is_looked_for() {
    let gone = r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":[{"error":"Order was never placed, already canceled, or filled."}]}}}"#;
    // (what its status reads, or nothing; whether an edited one is listed; whether the move is done)
    for (status, listed, moved) in [
        (Some("canceled"), true, false),
        (Some("canceled"), false, true),
        (Some("filled"), false, true),
        (Some("triggered"), false, true),
        (None, false, false),
    ] {
        for (cloid, size) in [
            (json!(TRADERS), "0"),
            (Value::Null, "0"),
            (json!(TRADERS), "1"),
            (Value::Null, "1"),
        ] {
            let mut edited = stop(1_013, "79", size, &Value::Null);
            edited["timestamp"] = 0.into();
            let mut m = moving_a(&cloid, size);
            m.accept();
            m.show();
            let actions = m.until(5000.);
            let cancel = writes(&actions)[0].clone();
            assert_eq!(cancelled_oids(&action(&cancel)), [9]);
            let actions = m.answer(&cancel, gone);
            let case = format!("{status:?} {listed} {cloid} size {size}");
            let actions = match status {
                Some(status) => {
                    let open = if listed { vec![edited.clone()] } else { vec![] };
                    old_stop_is(&mut m, &actions, status, &open)
                }
                None => {
                    m.clock.0.extend(actions);
                    m.until(20_000.)
                }
            };
            if moved {
                assert!(done(&actions), "{case}: {actions:?}");
                continue;
            }
            let error = failure(&actions).unwrap_or_else(|| panic!("{case}: {actions:?}"));
            assert!(
                error.message.contains("may still be open"),
                "{case}: {}",
                error.message
            );
        }
    }
}

#[test]
fn a_new_stop_gone_before_the_cancel_keeps_the_old_one() {
    let mut m = moving(&json!(TRADERS));
    m.accept();
    m.show();
    let gone = stop(12, "75", "0", &m.cloid());
    let actions = stream(&mut m.e, m.s, &gone, "canceled");
    m.clock.0.extend(actions);
    let actions = m.until(20_000.);
    assert!(writes(&actions).is_empty());
    assert!(
        failure(&actions)
            .unwrap()
            .message
            .contains("The old stop at 80 was kept")
    );
}

/// The position is 2 and the stop 1, so the other half still needs a stop.
#[test]
fn a_sized_stop_that_fires_meanwhile_leaves_the_new_one_for_the_rest() {
    let mut m = moving_a(&json!(TRADERS), "1");
    m.accept();
    let row = stop(9, "80", "1", &json!(TRADERS));
    let actions = stream(&mut m.e, m.s, &row, "filled");
    m.clock.0.extend(actions);
    let fill = json!({"channel":"userFills","data":{"user":"0x14791697260e4c9a71f18484c9f997b308e59325",
        "fills":[{"coin":"BTC","px":"80","sz":"1","side":"A","time":2300,"startPosition":"2",
            "dir":"Close Long","closedPnl":"0","hash":"0x1","oid":9,"crossed":true,"fee":"0","tid":7,
            "feeToken":"USDC"}]}});
    message(&mut m.e, m.s, 2300., &fill.to_string());
    let actions = prepared_now(&mut m.e);
    m.clock.0.extend(actions);
    m.show();
    let actions = m.until(3000.);
    assert!(writes(&actions).is_empty(), "{actions:?}");
    let read = actions.iter().find_map(|a| match a {
        Action::Http(r) if kind(r) == "clearinghouseState" => Some(r.clone()),
        _ => None,
    });
    let mut seen = actions.clone();
    if let Some(read) = read {
        let actions = m.answer(&read, &state(3100., true).to_string());
        m.clock.0.extend(actions);
        seen.extend(m.until(4000.));
    }
    assert!(writes(&seen).is_empty(), "the new stop stays: {seen:?}");
    let error = failure(&seen).expect("told");
    for text in [
        "80 was reached while it was moving",
        "75 stays for what is left",
    ] {
        assert!(error.message.contains(text), "{}", show_error(error));
    }
    assert!(m.e.store().order("12").is_some());
}

/// Two stops that are not reduce-only could both open, and one that has partly filled is not whole.
#[test]
fn other_sized_stops_still_cancel_first() {
    for change in ["not reduce-only", "partly filled"] {
        let mut row = stop(9, "80", "1", &json!(TRADERS));
        match change {
            "partly filled" => row["origSz"] = json!("2"),
            _ => row["reduceOnly"] = json!(false),
        }
        let (mut e, s) = ready("disabled");
        stream(&mut e, s, &row, "open");
        let amend = Command::AmendOrder {
            command: 90,
            id: "9".into(),
            price: Some(75.),
            amount: None,
        };
        e.handle(2000., Event::Command(amend));
        let actions = prepared_now(&mut e);
        let read = actions.iter().find_map(|a| match a {
            Action::Http(r) if kind(r) == "orderStatus" => Some(r),
            _ => None,
        });
        let text = json!({"status":"order","order":{"order":row,"status":"open"}}).to_string();
        reply(&mut e, read.unwrap(), 200, &text);
        let sent = prepared_now(&mut e);
        let first = writes(&sent)
            .first()
            .map(|write| action(write)["type"].clone());
        assert_ne!(first, Some(json!("order")), "{change}");
    }
}

// TEAL-797, live 2026-12-27: a history backfill slowed the order list, so the new stop showed
// about six seconds after the amend was sized. The cancel then inherited the amend's 5 s sizing
// bound and was never released ("HTTP request was not released"), leaving both stops open.
#[test]
fn a_new_stop_listed_after_the_amend_bound_still_cancels_the_old_one() {
    let mut m = moving(&json!(TRADERS));
    m.accept();
    assert!(writes(&m.until(8000.)).is_empty());
    m.show();
    let actions = m.until(9000.);
    assert!(failure(&actions).is_none(), "{actions:?}");
    let sent = writes(&actions);
    assert_eq!(
        sent.len(),
        1,
        "the old stop's cancel is released: {actions:?}"
    );
    assert_eq!(cancelled_oids(&action(sent[0])), [9]);
    let cancel = sent[0].clone();
    assert!(done(&m.answer(&cancel, CANCELLED)));
    assert!(m.e.store().order("9").is_none());
}

// TEAL-797: the order list the move waits on is a fence read, critical and unstaged, so a
// history backfill or background reads holding the shared budget cannot hold it back.
#[test]
fn the_list_a_move_waits_on_is_a_critical_read() {
    let mut m = moving(&json!(TRADERS));
    let place = m.place.clone();
    let mut actions = m.answer(&place, WAITING);
    m.clock.0.extend(
        actions
            .iter()
            .filter(|a| matches!(a, Action::SetTimer { .. }))
            .cloned(),
    );
    actions.extend(m.until(5000.));
    let reads: Vec<_> = actions
        .iter()
        .filter_map(|a| match a {
            Action::Http(r) if kind(r) == "frontendOpenOrders" => Some(r),
            _ => None,
        })
        .collect();
    assert!(!reads.is_empty(), "the move asks for a list: {actions:?}");
    for read in reads {
        assert_eq!(
            m.e.http_read_class(read.id),
            safe_cex_engine::HttpReadClass::Critical
        );
    }
}

/// Fires the timers due by `until`, refusing the next `refuse` cancels at their release, as the
/// live "HTTP request was not released" was: prepared and bound, never sent.
fn refusing_cancels(m: &mut Moving, until: f64, mut refuse: usize) -> Vec<Action> {
    use safe_cex_engine::request_context::{Claim, Error, HttpAction, Prepared};
    let mut seen = Vec::new();
    loop {
        let due = m
            .clock
            .0
            .iter()
            .enumerate()
            .filter_map(|(i, a)| match a {
                Action::SetTimer { timer, at_ms } if *at_ms <= until => Some((i, *timer, *at_ms)),
                _ => None,
            })
            .min_by(|a, b| a.2.total_cmp(&b.2));
        let Some((index, timer, at)) = due else {
            return seen;
        };
        m.clock.0.remove(index);
        let now = at.max(safe_cex_engine::test_support::dispatch_now(&m.e));
        m.e.handle(now, Event::TimerFired { timer });
        m.e.prepare_dispatch(now);
        let mut queue: std::collections::VecDeque<_> = m.e.drain_actions().collect();
        while let Some(next) = queue.pop_front() {
            match next {
                Action::ManagedHttp(http) => match *http {
                    HttpAction::Prepare {
                        preparation,
                        request,
                        ..
                    } if m.e.http_preparation_pending(preparation) => m.e.http_prepared(
                        now,
                        preparation,
                        Prepared {
                            id: request.id.0,
                            expires_at: None,
                        },
                    ),
                    HttpAction::Bind {
                        preparation,
                        request,
                        ..
                    } if refuse > 0 && request.url.ends_with("/exchange") => {
                        refuse -= 1;
                        m.e.http_preparation_failed(
                            now,
                            preparation,
                            Error::TimedOut,
                            VenueError::new("HTTP request was not released"),
                        );
                    }
                    HttpAction::Bind {
                        permit, request, ..
                    } => {
                        if let Ok(Claim::Released(_)) = m.e.claim_http(now, permit) {
                            seen.push(Action::Http(request));
                        }
                    }
                    _ => {}
                },
                Action::SetTimer { .. } => m.clock.0.push(next),
                other => seen.push(other),
            }
            queue.extend(m.e.drain_actions());
        }
    }
}

// TEAL-797: a cancel refused before it was sent was not cancelled: say so plainly. It is
// not tried again: the engine seals a command with a failed write as failed.
#[test]
fn a_cancel_that_never_leaves_says_the_old_stop_is_still_open() {
    let mut m = moving(&json!(TRADERS));
    m.accept();
    m.show();
    let actions = refusing_cancels(&mut m, 5000., 1);
    assert!(writes(&actions).is_empty(), "{actions:?}");
    let error = failure(&actions).expect("told");
    // "may still be open" keeps NX's order-risk toast on screen.
    let told = "The new BTC-PERP stop at 75 is open, and the old one at 80 was not cancelled, so it may still be open too";
    assert!(error.message.contains(told), "{}", show_error(error));
    assert_eq!(m.e.store().order("9").unwrap().status, OrderStatus::Open);
}

#[test]
fn one_check_decides_whether_a_stop_can_be_moved_in_place() {
    for held in [false, true] {
        let mut row = stop(9, "80", "0", &json!(TRADERS));
        let (mut e, s) = ready("disabled");
        stream(&mut e, s, &row, "open");
        if held {
            let entry =
                json!({"symbol":"BTC-PERP","type":"limit","side":"buy","amount":1,"price":50});
            let orders = vec![serde_json::from_value(entry).unwrap()];
            e.handle(
                1900.,
                Event::Command(Command::PlaceOrders {
                    command: 80,
                    orders,
                }),
            );
            let actions = prepared_now(&mut e);
            let request = writes(&actions)[0].id;
            e.handle(
                1901.,
                Event::HttpFailed {
                    request,
                    error: "reply lost",
                },
            );
            prepared_now(&mut e);
        }
        let amend = Command::AmendOrder {
            command: 90,
            id: "9".into(),
            price: Some(75.),
            amount: None,
        };
        e.handle(2000., Event::Command(amend));
        let actions = prepared_now(&mut e);
        assert!(failure(&actions).is_none(), "admitted: {actions:?}");
        let read = actions
            .iter()
            .find_map(|a| match a {
                Action::Http(r) if kind(r) == "orderStatus" => Some(r),
                _ => None,
            })
            .unwrap();
        row["isPositionTpsl"] = json!(false);
        let text = json!({"status":"order","order":{"order":row,"status":"open"}}).to_string();
        reply(&mut e, read, 200, &text);
        let actions = prepared_now(&mut e);
        if held {
            assert!(writes(&actions).is_empty(), "nothing is cancelled");
            let error = failure(&actions).unwrap();
            assert_eq!(error.outcome, Some(Outcome::NotSent));
            assert!(error.message.contains("The old stop is still active."));
            assert_eq!(e.store().order("9").unwrap().status, OrderStatus::Open);
        } else {
            assert_eq!(cancelled_oids(&action(writes(&actions)[0])), [9]);
        }
    }
}
