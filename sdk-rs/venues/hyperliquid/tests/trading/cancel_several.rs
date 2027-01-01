//! TEAL-1306: every order of a cancel request gets its cancel and its own result. One
//! signed Hyperliquid action holds them all and answers for each.
use super::*;
use safe_cex_engine::{Outcome, VenueError};

/// BTC orders 9, 10 and 11 rest.
fn resting() -> Engine<Hyperliquid> {
    let (mut e, socket) = ready("disabled");
    open_order(&mut e, socket, 1500.);
    message(
        &mut e,
        socket,
        1501.,
        r#"{"channel":"orderUpdates","data":[{"order":{"coin":"BTC","oid":10,"side":"B","limitPx":"90","origSz":"1","sz":"1","orderType":"Limit","tif":"Gtc"},"status":"open"},{"order":{"coin":"BTC","oid":11,"side":"B","limitPx":"90","origSz":"1","sz":"1","orderType":"Limit","tif":"Gtc"},"status":"open"}]}"#,
    );
    e.drain_plain().for_each(drop);
    e
}

/// Sends the cancel; returns its one action and the oids it names.
fn cancel(e: &mut Engine<Hyperliquid>, ids: &[&str]) -> (HttpRequest, Vec<u64>) {
    e.handle(
        2000.,
        Event::Command(Command::CancelOrders {
            command: 81,
            ids: ids.iter().map(|id| (*id).into()).collect(),
        }),
    );
    let request = write(e);
    let named = body(&request)["action"]["cancels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["o"].as_u64().unwrap())
        .collect();
    (request, named)
}

fn answer(e: &mut Engine<Hyperliquid>, request: &HttpRequest, rows: &[Value]) -> Vec<Action> {
    let reply = serde_json::json!({"status":"ok","response":{
        "type":"cancel","data":{"statuses":rows}
    }});
    reply_at(e, request, 2001., &reply.to_string());
    let actions = fire_timers(e);
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.url.ends_with("/exchange"))),
        "nothing is sent twice"
    );
    actions
}

fn failure(actions: &[Action]) -> &VenueError {
    let mut own = actions.iter().filter_map(|a| match a {
        Action::Notice(Notice::CommandFailed { command: 81, error }) => Some(error),
        _ => None,
    });
    let error = own.next().expect("a failure");
    assert!(own.next().is_none(), "one terminal");
    error
}

fn statuses(error: &VenueError) -> Vec<String> {
    let rows = serde_json::to_value(error.elements.as_ref().unwrap()).unwrap();
    let rows = rows.as_array().unwrap().iter().enumerate();
    rows.map(|(index, row)| {
        assert_eq!(row["index"], index, "the caller's order");
        row["status"].as_str().unwrap().to_owned()
    })
    .collect()
}

#[test]
fn a_missing_order_in_any_place_blocks_no_other() {
    for at in 0..=3 {
        let mut e = resting();
        let mut ids = vec!["9", "10", "11"];
        ids.insert(at, "404");
        let (request, named) = cancel(&mut e, &ids);
        assert_eq!(named, [9, 10, 11]);
        let actions = answer(&mut e, &request, &vec!["success".into(); 3]);
        let error = failure(&actions);
        assert_eq!(error.outcome, None);
        let mut expected = ["applied"; 4];
        expected[at] = "notSent";
        assert_eq!(statuses(error), expected);
        assert!(error.message.contains("404"), "{}", error.message);
    }
}

#[test]
fn a_failed_row_beside_a_missing_order_keeps_every_result_in_place() {
    let mut e = resting();
    let (request, _) = cancel(&mut e, &["9", "404", "10", "11"]);
    let unclear = serde_json::json!({"error":"unclassified cancel result"});
    let actions = answer(
        &mut e,
        &request,
        &["success".into(), unclear, "success".into()],
    );
    let error = failure(&actions);
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert_eq!(
        statuses(error),
        ["applied", "notSent", "unknown", "applied"]
    );
}
