//! TEAL-1267: an attached stop names its entry (`parent_id`) while that entry can still fill, and
//! only when Hyperliquid's own listing puts it under the entry.
mod support;
use safe_cex_engine::error::ErrorCause;
use safe_cex_engine::{Action, Command, Engine, Event, Notice, SocketId};
use safe_cex_venue_hyperliquid::Hyperliquid;
use serde_json::{Value, json};
use support::*;

fn leg(oid: u64, kind: &str, trigger: &str) -> Value {
    json!({"coin":"BTC","oid":oid,"side":"A","limitPx":"70","triggerPx":trigger,
        "origSz":"3","sz":"3","reduceOnly":true,"orderType":kind,
        "children":[],"isTrigger":true,"isPositionTpsl":false,"cloid":null})
}
fn stop(oid: u64) -> Value {
    leg(oid, "Stop Market", "80")
}
fn entry(oid: u64, open: &str, legs: &[Value]) -> Value {
    json!({"coin":"BTC","oid":oid,"side":"B","limitPx":"99","triggerPx":"0.0",
        "origSz":"3","sz":open,"reduceOnly":false,"orderType":"Limit","tif":"Gtc",
        "children":legs,"isTrigger":false,"isPositionTpsl":false,"cloid":null})
}
/// What the order stream sends: no type, no trigger, no children.
fn basic(oid: u64, side: &str, price: &str, open: &str) -> Value {
    json!({"coin":"BTC","oid":oid,"side":side,"limitPx":price,"origSz":"3","sz":open,"timestamp":1})
}

struct Run {
    e: Engine<Hyperliquid>,
    socket: SocketId,
    now: f64,
}
impl Run {
    /// A new page whose first full listing is `rows`.
    fn listed(rows: &[Value]) -> Self {
        let (e, socket) = ready("disabled");
        let mut run = Self {
            e,
            socket,
            now: 2000.,
        };
        run.reconnect(rows);
        run
    }
    fn reconnect(&mut self, rows: &[Value]) {
        (self.socket, self.now) = reconnect(&mut self.e, self.socket, self.now + 1000.);
        for action in prepared_now(&mut self.e) {
            let Action::Http(request) = action else {
                continue;
            };
            let body = match kind(&request).as_str() {
                "clearinghouseState" => STATE.to_owned(),
                "frontendOpenOrders" => json!(rows).to_string(),
                _ => "[]".to_owned(),
            };
            reply(&mut self.e, &request, 200, &body);
        }
        prepared_now(&mut self.e);
    }
    fn stream(&mut self, row: Value, status: &str) {
        self.now += 10.;
        let frame = json!({"channel":"orderUpdates","data":[
            {"order":row,"status":status,"statusTimestamp":self.now}]});
        message(&mut self.e, self.socket, self.now, &frame.to_string());
        prepared_now(&mut self.e);
    }
    fn entry_of(&self, id: &str) -> Option<&str> {
        let order = self.e.store().order(id);
        order.expect("the order is listed").parent_id.as_deref()
    }
}
fn bracket() -> [Value; 3] {
    let legs = [stop(10), leg(11, "Take Profit Market", "120")];
    let [stop, profit] = legs.clone();
    [entry(9, "3", &legs), stop, profit]
}

#[test]
fn a_listed_child_names_its_entry_whatever_the_order_of_the_rows() {
    let [entry, stop, profit] = bracket();
    for rows in [
        vec![entry.clone(), stop.clone(), profit.clone()],
        vec![profit, stop, entry],
    ] {
        let run = Run::listed(&rows);
        assert_eq!(run.entry_of("10"), Some("9"));
        assert_eq!(run.entry_of("11"), Some("9"));
        assert_eq!(run.entry_of("9"), None);
    }
}

#[test]
fn a_stop_no_entry_lists_names_none_however_alike() {
    // Same market, side and size as a stop of the entry would have.
    let run = Run::listed(&[entry(9, "3", &[]), stop(10)]);
    assert_eq!(run.entry_of("10"), None);
    let run = Run::listed(&[entry(9, "3", &[stop(10)]), stop(10), stop(12)]);
    assert_eq!(run.entry_of("10"), Some("9"));
    assert_eq!(run.entry_of("12"), None);
}

#[test]
fn the_link_outlives_stream_rows_a_part_fill_and_a_reconnect() {
    let mut run = Run::listed(&bracket());
    run.stream(basic(10, "A", "80", "3"), "open");
    assert_eq!(run.entry_of("10"), Some("9"));
    run.stream(basic(9, "B", "99", "2"), "open");
    assert_eq!(run.entry_of("10"), Some("9"));
    assert_eq!(run.e.store().order("9").unwrap().filled, 1.);
    let [_, stop, profit] = bracket();
    run.reconnect(&[entry(9, "1", &[stop.clone(), profit.clone()]), stop, profit]);
    assert_eq!(run.entry_of("10"), Some("9"));
    assert_eq!(run.entry_of("11"), Some("9"));
}

#[test]
fn a_repeated_listing_changes_no_order() {
    let mut run = Run::listed(&bracket());
    let before = run.e.store().orders().to_vec();
    run.reconnect(&bracket());
    let links = |rows: &[safe_cex_engine::model::Order]| {
        let mut links: Vec<_> = rows
            .iter()
            .map(|row| (row.id.clone(), row.parent_id.clone()))
            .collect();
        links.sort();
        links
    };
    assert_eq!(links(&before), links(run.e.store().orders()));
}

#[test]
fn the_stop_stops_naming_an_entry_that_filled_whole() {
    let mut run = Run::listed(&bracket());
    run.stream(basic(9, "B", "99", "0"), "filled");
    assert_eq!(run.entry_of("10"), None);
    assert_eq!(run.entry_of("11"), None);
    // Nor when it filled while the page was away.
    let mut run = Run::listed(&bracket());
    let [_, stop, profit] = bracket();
    run.reconnect(&[stop, profit]);
    assert_eq!(run.entry_of("10"), None);
    assert_eq!(run.entry_of("11"), None);
}

#[test]
fn a_linked_stop_is_still_an_order_of_its_own_to_cancel() {
    let mut run = Run::listed(&bracket());
    for (command, id) in [(90, "10"), (91, "11")] {
        run.e.handle(
            run.now + 1.,
            Event::Command(Command::CancelOrders {
                command,
                ids: vec![id.into()],
            }),
        );
    }
    let actions = prepared_now(&mut run.e);
    let failed = |a: &Action| matches!(a, Action::Notice(Notice::CommandFailed { .. }));
    assert!(!actions.iter().any(failed), "{actions:?}");
}

#[test]
fn moving_a_linked_stop_is_refused_unsent_as_before() {
    let mut run = Run::listed(&bracket());
    run.e.handle(
        run.now + 1.,
        Event::Command(Command::AmendOrder {
            command: 90,
            id: "10".into(),
            price: Some(75.),
            amount: None,
        }),
    );
    let actions = prepared_now(&mut run.e);
    let error = actions.iter().find_map(|a| match a {
        Action::Notice(Notice::CommandFailed { command: 90, error }) => Some(error),
        _ => None,
    });
    let error = error.expect("refused");
    assert_eq!(error.cause_code, Some(ErrorCause::ProtectiveAmendRefused));
    let sent = |a: &Action| matches!(a, Action::Http(r) if r.url.ends_with("/exchange"));
    assert!(!actions.iter().any(sent));
}
