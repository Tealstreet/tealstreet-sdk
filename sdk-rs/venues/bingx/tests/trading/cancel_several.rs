//! TEAL-1306: every order of a cancel request gets its own cancel and its own result.
//! BingX cancels one order at a time; a linked entry keeps its own legs' cancels with it.
use super::*;
use safe_cex_engine::{ErrorKind, Method, Outcome, VenueError};

const IDS: [&str; 3] = ["11", "12", "13"];
const STEM: &str = "tslk0123456789abcdef0123456789abcdef";
const REFUSED: &str = r#"{"code":101400,"msg":"cancel refused"}"#;

fn resting() -> Harness {
    let mut h = Harness::new(None);
    let rows = IDS.map(|id| Order {
        id: id.into(),
        client_order_id: Some(format!("plain-{id}")),
        ..order()
    });
    h.engine.store_mut().set_orders(rows.to_vec());
    h
}

fn cancel(h: &mut Harness, ids: &[&str]) {
    h.command(Command::CancelOrders {
        command: 1,
        ids: ids.iter().map(|id| (*id).into()).collect(),
    });
}

fn named(url: &str) -> String {
    let id = url.split("orderId=").nth(1).unwrap();
    id.split('&').next().unwrap().to_owned()
}

fn accepted(id: &str) -> String {
    format!(
        r#"{{"code":0,"data":{{"order":{{"symbol":"BTC-USDT","orderId":{id},"side":"BUY","positionSide":"BOTH","type":"LIMIT","origQty":"1","executedQty":"0","status":"CANCELLED"}}}}}}"#
    )
}

/// The order each cancel names; `None` accepts it.
fn settle(
    h: &mut Harness,
    mut answer: impl FnMut(&str) -> Option<(u16, &'static str)>,
) -> Vec<String> {
    let mut sent = Vec::new();
    while !h.requests.is_empty() {
        assert_eq!(
            h.requests[0].method,
            Method::Delete,
            "{}",
            h.requests[0].url
        );
        let id = named(&h.requests[0].url);
        match answer(&id) {
            None => h.reply(&accepted(&id)),
            Some((status, body)) => h.reply_status(status, body),
        }
        sent.push(id);
    }
    sent
}

fn failure(h: &Harness) -> &VenueError {
    assert_eq!(h.done.len(), 1, "one terminal: {:?}", h.done);
    h.failures.last().expect("a failure")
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
        let mut h = resting();
        let mut ids = IDS.to_vec();
        ids.insert(at, "404");
        cancel(&mut h, &ids);
        assert_eq!(settle(&mut h, |_| None), IDS);
        let error = failure(&h);
        assert_eq!(error.outcome, None);
        let mut expected = ["applied"; 4];
        expected[at] = "notSent";
        assert_eq!(statuses(error), expected);
    }
}

#[test]
fn a_refused_cancel_in_any_place_stops_no_other() {
    for at in 0..3 {
        let mut h = resting();
        cancel(&mut h, &IDS);
        let sent = settle(&mut h, |id| (id == IDS[at]).then_some((200, REFUSED)));
        assert_eq!(sent, IDS);
        let error = failure(&h);
        assert_eq!(error.outcome, None);
        let mut expected = ["applied"; 3];
        expected[at] = "notSent";
        assert_eq!(statuses(error), expected);
        assert_eq!(
            h.engine.store().order(IDS[at]).unwrap().status,
            OrderStatus::Open
        );
    }
}

#[test]
fn a_rate_limit_or_a_key_problem_stops_the_rest_unsent() {
    for (body, kind) in [
        (
            r#"{"code":100410,"msg":"rate limited"}"#,
            ErrorKind::RateLimited,
        ),
        (
            r#"{"code":100413,"msg":"Incorrect apiKey"}"#,
            ErrorKind::AuthInvalid,
        ),
    ] {
        for at in 0..3 {
            let mut h = resting();
            cancel(&mut h, &IDS);
            let sent = settle(&mut h, |id| (id == IDS[at]).then_some((200, body)));
            assert_eq!(sent, IDS[..=at], "{kind:?}");
            let error = failure(&h);
            assert_eq!(error.kind, Some(kind));
            let rows = statuses(error);
            assert!(rows[..at].iter().all(|row| row == "applied"), "{rows:?}");
            assert_ne!(rows[at], "applied");
            assert!(
                rows[at + 1..].iter().all(|row| row == "notSent"),
                "{rows:?}"
            );
        }
    }
}

/// No answer to one cancel: it is unknown, never sent again, and the rest stay unsent.
#[test]
fn an_unanswered_cancel_stops_the_rest_and_is_not_resent() {
    let mut h = resting();
    cancel(&mut h, &IDS);
    h.reply(&accepted("11"));
    h.failed();
    assert!(h.requests.is_empty());
    let error = failure(&h);
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert_eq!(statuses(error), ["applied", "unknown", "notSent"]);
}

/// The stop 22 of the linked entry 21, and a plain order.
fn linked(filled: f64) -> Harness {
    linked_as("eb", filled)
}

/// `mark` names the legs the entry was placed with.
fn linked_as(mark: &str, filled: f64) -> Harness {
    let mut h = Harness::new(None);
    let entry = Order {
        id: "21".into(),
        client_order_id: Some(format!("{STEM}{mark}")),
        filled,
        ..order()
    };
    let stop = Order {
        id: "22".into(),
        kind: OrderType::StopLoss,
        side: OrderSide::Sell,
        reduce_only: true,
        client_order_id: Some(format!("{STEM}s")),
        ..order()
    };
    let plain = Order {
        id: "23".into(),
        client_order_id: Some("plain".into()),
        ..order()
    };
    h.engine.store_mut().set_orders(vec![stop, plain, entry]);
    h
}

/// A refused entry is still live, so its named stop is held back: cancelling it would leave the
/// entry without one. Every other order still gets its cancel.
#[test]
fn a_linked_entry_that_is_refused_keeps_its_stop_and_stops_no_other() {
    for filled in [0.0, 0.4] {
        let mut h = linked(filled);
        cancel(&mut h, &["22", "23", "21"]);
        let sent = settle(&mut h, |id| (id == "21").then_some((200, REFUSED)));
        assert_eq!(sent, ["21", "23"], "entries go before any leg");
        let error = failure(&h);
        assert_eq!(statuses(error), ["notSent", "applied", "notSent"]);
        assert!(error.message.contains("its entry"), "{}", error.message);
        let stop = h.engine.store().order("22").unwrap();
        assert_eq!(stop.status, OrderStatus::Open);
    }
}

/// The same with a linked entry in the request, whose cancel runs as one ordered job.
#[test]
fn a_rate_limit_or_a_key_problem_on_a_linked_entry_stops_the_rest_unsent() {
    for (body, kind) in [
        (
            r#"{"code":100410,"msg":"rate limited"}"#,
            ErrorKind::RateLimited,
        ),
        (
            r#"{"code":100413,"msg":"Incorrect apiKey"}"#,
            ErrorKind::AuthInvalid,
        ),
    ] {
        for at in ["21", "23"] {
            let mut h = linked(0.0);
            cancel(&mut h, &["22", "21", "23"]);
            let sent = settle(&mut h, |id| (id == at).then_some((200, body)));
            let all = ["21", "23"];
            let last = all.iter().position(|id| *id == at).unwrap();
            assert_eq!(sent, all[..=last], "{kind:?}");
            let error = failure(&h);
            assert_eq!(error.kind, Some(kind));
            let rows = statuses(error);
            assert_eq!(rows[0], "notSent", "the stop was never sent");
            assert_eq!(rows[1] == "applied", at == "23");
            if at == "21" {
                assert_eq!(rows[2], "notSent");
            } else {
                assert_ne!(rows[2], "applied");
            }
        }
    }
}

/// BingX's two recorded answers to a cancel of an order that is no longer open.
const GONE: [&str; 2] = [
    r#"{"code":80016,"msg":"order not exist"}"#,
    r#"{"code":109421,"msg":"order not exist"}"#,
];

fn ended(status: &str, filled: &str) -> String {
    accepted("21").replace("CANCELLED", status).replace(
        r#""executedQty":"0""#,
        &format!(r#""executedQty":"{filled}""#),
    )
}

/// Answers cancels as `settle` does and each read by `read`; what was cancelled, in order.
fn settle_reading(h: &mut Harness, gone: &'static str, read: (u16, &str)) -> Vec<String> {
    let mut sent = Vec::new();
    while !h.requests.is_empty() {
        let request = &h.requests[0];
        if request.method == Method::Get {
            match request.url.contains("orderId=21") {
                true => h.reply_status(read.0, read.1),
                false => h.reply(r#"{"code":0,"data":{"orders":[]}}"#),
            }
            continue;
        }
        let id = named(&request.url);
        match &*id {
            "21" => h.reply(gone),
            id => h.reply(&accepted(id)),
        }
        sent.push(id);
    }
    sent
}

/// TEAL-1361: an entry that filled just before its cancel leaves a position, and its stop with
/// it. Only a read that shows the entry cancelled with nothing filled lets the stop go.
#[test]
fn an_entry_already_gone_keeps_its_stop_unless_it_ended_unfilled() {
    let cases = [
        ((200, ended("CANCELLED", "0")), "applied", false),
        ((200, ended("CANCELLED", "0.4")), "applied", true),
        ((200, ended("CANCELLED", "")), "applied", true),
        ((200, ended("FILLED", "1")), "notSent", true),
        ((200, ended("NEW", "0")), "unknown", true),
        ((200, ended("PARTIALLY_FILLED", "0.4")), "unknown", true),
        ((200, GONE[0].to_owned()), "unknown", true),
        ((503, String::new()), "unknown", true),
    ];
    for gone in GONE {
        for ids in [&["22", "23", "21"][..], &["21", "22"]] {
            for ((status, body), entry, kept) in &cases {
                let mut h = linked_as("es", 0.0);
                cancel(&mut h, ids);
                let sent = settle_reading(&mut h, gone, (*status, body));
                let case = format!("{ids:?} {status} {body}");
                assert_eq!(sent.contains(&"22".to_owned()), !kept, "{case}");
                assert_eq!(
                    sent.contains(&"23".to_owned()),
                    ids.contains(&"23"),
                    "{case}"
                );
                if !kept {
                    assert!(h.failures.is_empty(), "{case}: {:?}", h.failures);
                    continue;
                }
                let error = failure(&h);
                let expected: Vec<&str> = (ids.iter())
                    .map(|id| match *id {
                        "21" => entry,
                        "22" => "notSent",
                        _ => "applied",
                    })
                    .collect();
                assert_eq!(statuses(error), expected, "{case}");
                assert!(error.message.contains("it was kept"), "{}", error.message);
                if expected.contains(&"applied") {
                    let told = error.outcome;
                    assert!(
                        told.is_none_or(|own| own == Outcome::Unknown),
                        "{case}: {told:?}"
                    );
                }
                let stop = h.engine.store().order("22").unwrap();
                assert_eq!(stop.status, OrderStatus::Open);
            }
        }
    }
}

/// The same when its fill arrives first and takes its row from the open orders, or when part
/// of it had already filled.
#[test]
fn a_fill_that_arrives_before_the_answer_keeps_the_stop() {
    for filled in [0.0, 0.4] {
        let mut h = linked_as("es", filled);
        cancel(&mut h, &["21", "22"]);
        h.engine.store_mut().remove_orders(&["21"]);
        let sent = settle_reading(&mut h, GONE[0], (200, &ended("FILLED", "1")));
        assert_eq!(sent, ["21"]);
        assert_eq!(statuses(failure(&h))[1], "notSent");
    }
}

/// No answer to that read proves nothing: the stop's cancel is never sent.
#[test]
fn an_entry_already_gone_keeps_its_stop_when_its_read_gets_no_answer() {
    let mut h = linked_as("es", 0.0);
    cancel(&mut h, &["21", "22"]);
    h.reply(GONE[0]);
    assert_eq!(h.requests[0].method, Method::Get);
    h.failed();
    assert!(h.requests.is_empty(), "{:?}", h.requests[0].url);
    assert_eq!(statuses(failure(&h)), ["unknown", "notSent"]);
}
