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
                let part = "Order 22 was not cancelled: part of its entry had already filled, so it was kept.";
                let told = *body == ended("CANCELLED", "0.4");
                assert_eq!(
                    error.message.contains(part),
                    told,
                    "{case} {}",
                    error.message
                );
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

/// How the read of a gone entry can fail without saying anything of it.
#[derive(Clone, Copy, Debug)]
enum Lost {
    Status(u16),
    Unreadable,
    Dropped,
    TimedOut,
}
const LOST: [Lost; 4] = [
    Lost::Status(503),
    Lost::Unreadable,
    Lost::Dropped,
    Lost::TimedOut,
];

/// Answers the cancel of 21 as gone and loses the read of it; what was cancelled, in order.
fn settle_lost(h: &mut Harness, lost: Lost) -> Vec<String> {
    let mut sent = Vec::new();
    while !h.requests.is_empty() {
        let request = &h.requests[0];
        if request.method == Method::Get {
            match (request.url.contains("orderId=21"), lost) {
                (false, _) => h.reply(r#"{"code":0,"data":{"orders":[]}}"#),
                (true, Lost::Status(status)) => h.reply_status(status, ""),
                (true, Lost::Unreadable) => h.reply("<html>"),
                (true, Lost::Dropped) => h.failed(),
                (true, Lost::TimedOut) => h.timed_out(),
            }
            continue;
        }
        let id = named(&request.url);
        match &*id {
            "21" => h.reply(GONE[0]),
            id => h.reply(&accepted(id)),
        }
        sent.push(id);
    }
    sent
}

/// No answer to that read proves nothing: that entry's stop is kept, and only that one. Every
/// cancel behind the read still goes out.
#[test]
fn an_entry_already_gone_keeps_only_its_own_stop_when_its_read_fails() {
    for lost in LOST {
        let mut h = linked_as("es", 0.0);
        cancel(&mut h, &["21", "22"]);
        assert_eq!(settle_lost(&mut h, lost), ["21"], "{lost:?}");
        assert_eq!(statuses(failure(&h)), ["unknown", "notSent"], "{lost:?}");

        let mut h = linked_as("es", 0.0);
        cancel(&mut h, &["21", "22", "23"]);
        assert_eq!(settle_lost(&mut h, lost), ["21", "23"], "{lost:?}");
        let rows = statuses(failure(&h));
        assert_eq!(rows, ["unknown", "notSent", "applied"], "{lost:?}");

        let mut h = linked_as("es", 0.0);
        let mut rows = h.engine.store().orders().to_vec();
        for (id, from, mark) in [("31", "21", "es"), ("32", "22", "s"), ("42", "22", "")] {
            let row = rows.iter().find(|row| row.id == from).unwrap().clone();
            let client = match mark {
                "" => "standalone".into(),
                mark => format!("{}{mark}", STEM.replace("0123", "3210")),
            };
            rows.push(Order {
                id: id.into(),
                client_order_id: Some(client),
                ..row
            });
        }
        h.engine.store_mut().set_orders(rows);
        cancel(&mut h, &["21", "31", "22", "32", "42", "23"]);
        let mut sent = settle_lost(&mut h, lost);
        sent.sort();
        assert_eq!(sent, ["21", "23", "31", "32", "42"], "{lost:?}");
        let error = failure(&h);
        let expected = [
            "unknown", "applied", "notSent", "applied", "applied", "applied",
        ];
        assert_eq!(statuses(error), expected, "{lost:?} {}", error.message);
        assert!(error.message.contains("it was kept"), "{}", error.message);
        assert!(!error.message.contains("HTTP 0"), "{}", error.message);
    }
}

/// A stop no saved link names may be the entry's when it closes that symbol from the other
/// side. One with a client ID of its own, another symbol or the same side is not.
#[test]
fn a_stop_missing_from_the_saved_links_waits_for_the_gone_entry() {
    let stop = |client: Option<&str>, symbol: &str, side| Order {
        id: "22".into(),
        kind: OrderType::StopLoss,
        reduce_only: true,
        client_order_id: client.map(str::to_owned),
        symbol: symbol.into(),
        side,
        ..order()
    };
    let own = order().symbol;
    let cases = [
        (stop(None, &own, OrderSide::Sell), true),
        (stop(Some(""), &own, OrderSide::Sell), true),
        (stop(Some("plain-22"), &own, OrderSide::Sell), false),
        (stop(None, &own, OrderSide::Buy), false),
    ];
    for (stop, waits) in cases {
        for (status, filled, released) in [("FILLED", "1", false), ("CANCELLED", "0", true)] {
            for ids in [["21", "22"], ["22", "21"]] {
                let mut h = linked_as("es", 0.0);
                let mut rows = h.engine.store().orders().to_vec();
                rows.retain(|row| row.id != "22");
                rows.push(stop.clone());
                h.engine.store_mut().set_orders(rows);
                cancel(&mut h, &ids);
                let sent = settle_reading(&mut h, GONE[0], (200, &ended(status, filled)));
                let case = format!("{ids:?} {:?} {status} {sent:?}", stop.client_order_id);
                let cancelled = sent.contains(&"22".to_owned());
                assert_eq!(cancelled, released || !waits, "{case}");
            }
        }
    }
}

/// Adds `count` plain orders and names them behind `ids`.
fn with_many(h: &mut Harness, ids: &[&str], count: usize) -> Vec<String> {
    let mut rows = h.engine.store().orders().to_vec();
    let many = (1_000..1_000 + count).map(|id| id.to_string());
    rows.extend(many.clone().map(|id| Order {
        client_order_id: Some(format!("plain-{id}")),
        id,
        ..order()
    }));
    h.engine.store_mut().set_orders(rows);
    ids.iter().map(|id| (*id).to_owned()).chain(many).collect()
}

/// The bound of an entry's clean-up is not for the orders named beside it: a gone entry and the
/// read of it leave a cancel of any size its other orders.
#[test]
fn a_gone_entry_does_not_cut_a_large_cancel_short() {
    for lost in [None].into_iter().chain(LOST.map(Some)) {
        let mut h = linked_as("es", 0.0);
        let ids = with_many(&mut h, &["21", "22"], 150);
        cancel(&mut h, &ids.iter().map(String::as_str).collect::<Vec<_>>());
        let sent = match lost {
            Some(lost) => settle_lost(&mut h, lost),
            None => settle_reading(&mut h, GONE[0], (200, &ended("FILLED", "1"))),
        };
        assert_eq!(sent.len(), 151, "{lost:?}");
        let rows = statuses(failure(&h));
        let own = if lost.is_some() { "unknown" } else { "notSent" };
        assert_eq!(rows.len(), ids.len(), "{lost:?}");
        assert_eq!(rows[..2], [own, "notSent"], "{lost:?}");
        assert!(rows[2..].iter().all(|row| row == "applied"), "{rows:?}");
    }
}

/// `count` entries, each with its own stop: IDs from 500 and from 700.
fn closed_entries(h: &mut Harness, count: usize) -> (Vec<String>, Vec<String>) {
    let mut rows = h.engine.store().orders().to_vec();
    for at in 0..count {
        let stem = format!("tslk{:032x}", 0xabc0_0000 + at);
        rows.push(Order {
            id: (500 + at).to_string(),
            client_order_id: Some(format!("{stem}es")),
            ..order()
        });
        rows.push(Order {
            id: (700 + at).to_string(),
            kind: OrderType::StopLoss,
            side: OrderSide::Sell,
            reduce_only: true,
            client_order_id: Some(format!("{stem}s")),
            ..order()
        });
    }
    h.engine.store_mut().set_orders(rows);
    let ids = |from: usize| (from..from + count).map(|id| id.to_string()).collect();
    (ids(500), ids(700))
}

/// Answers every call, the cancels of `closed` as gone and of `refused` as refused, and their
/// reads as `lost` says, else as cancelled unfilled. Every call, in order.
fn settle_closed(
    h: &mut Harness,
    closed: &[String],
    refused: Option<&str>,
    lost: Option<Lost>,
) -> Vec<String> {
    let mut calls = Vec::new();
    while !h.requests.is_empty() {
        let request = &h.requests[0];
        if request.method == Method::Get {
            let Some(id) = (request.url.contains("orderId=")).then(|| named(&request.url)) else {
                h.reply(r#"{"code":0,"data":{"orders":[]}}"#);
                continue;
            };
            calls.push(format!("read {id}"));
            match lost {
                Some(Lost::Status(status)) => h.reply_status(status, ""),
                Some(Lost::Unreadable) => h.reply("<html>"),
                Some(Lost::Dropped) => h.failed(),
                Some(Lost::TimedOut) => h.timed_out(),
                None => h.reply(&accepted(&id)),
            }
            continue;
        }
        let id = named(&request.url);
        match &*id {
            id if closed.iter().any(|closed| closed == id) => h.reply(GONE[0]),
            id if refused == Some(id) => h.reply(REFUSED),
            id => h.reply(&accepted(id)),
        }
        calls.push(id);
    }
    calls
}

/// TEAL-1367: a closed entry's read may take 20 s, just when orders are filling. Every other
/// cancel goes out before it, and only that entry's own stop waits for it.
#[test]
fn no_other_cancel_waits_for_a_closed_entrys_read() {
    for lost in [None].into_iter().chain(LOST.map(Some)) {
        let mut h = resting();
        let (entries, stops) = closed_entries(&mut h, 2);
        let mut ids = vec![&*entries[0], &*stops[0], &*entries[1], &*stops[1]];
        ids.extend(IDS);
        cancel(&mut h, &ids);
        let calls = settle_closed(&mut h, &entries, None, lost);
        let first = calls.iter().position(|call| call.starts_with("read"));
        let mut before = calls[..first.expect("a read")].to_vec();
        before.sort();
        assert_eq!(before, ["11", "12", "13", "500", "501"], "{lost:?}");
        for (entry, stop) in entries.iter().zip(&stops) {
            assert!(calls.contains(&format!("read {entry}")), "{lost:?}");
            assert_eq!(calls.contains(stop), lost.is_none(), "{lost:?} {calls:?}");
        }
        if lost.is_some() {
            let rows = statuses(failure(&h));
            assert_eq!(rows[..4], ["unknown", "notSent", "unknown", "notSent"]);
            assert!(rows[4..].iter().all(|row| row == "applied"), "{rows:?}");
        }
    }
}

/// Each read that comes back in time lets the next take a new bound. Where none does, five fit
/// one bound: the entries left keep their stops unread, and every order has its own result.
#[test]
fn many_lost_reads_of_closed_entries_stop_no_other_cancel() {
    for lost in LOST {
        let expected = if matches!(lost, Lost::TimedOut) {
            5
        } else {
            45
        };
        let mut h = resting();
        let (entries, stops) = closed_entries(&mut h, 45);
        let mut ids: Vec<&str> = entries.iter().chain(&stops).map(String::as_str).collect();
        ids.extend(IDS);
        cancel(&mut h, &ids);
        let calls = settle_closed(&mut h, &entries, None, Some(lost));
        let reads = calls.iter().filter(|call| call.starts_with("read"));
        assert_eq!(reads.count(), expected, "{lost:?}");
        let rows = statuses(failure(&h));
        assert_eq!(rows.len(), ids.len());
        assert!(rows[..45].iter().all(|row| row == "unknown"), "{rows:?}");
        assert!(rows[45..90].iter().all(|row| row == "notSent"), "{rows:?}");
        assert!(rows[90..].iter().all(|row| row == "applied"), "{rows:?}");
    }
}

/// BingX refuses the last cancel before the reads, so the engine gives no bound for the first.
/// It still goes out: its answer decides its own stop, and no answer keeps the stops.
#[test]
fn a_refused_last_cancel_still_lets_a_closed_entry_be_read() {
    for lost in [None].into_iter().chain(LOST.map(Some)) {
        let mut h = resting();
        let (entries, stops) = closed_entries(&mut h, 2);
        let mut ids: Vec<&str> = entries.iter().chain(&stops).map(String::as_str).collect();
        ids.extend(IDS);
        cancel(&mut h, &ids);
        let calls = settle_closed(&mut h, &entries, Some("13"), lost);
        assert!(calls.contains(&"read 500".to_owned()), "{lost:?} {calls:?}");
        let rows = statuses(failure(&h));
        let stop = if lost.is_none() { "applied" } else { "notSent" };
        assert_eq!(
            rows[2..],
            [stop, stop, "applied", "applied", "notSent"],
            "{lost:?}"
        );
    }
}
