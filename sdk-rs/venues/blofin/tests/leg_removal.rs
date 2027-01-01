//! Cancelling one leg of a TP/SL order removes it in place (TEAL-868). BloFin accepting the
//! edit is not proof: the read-back must list the kept leg without the removed one, and a
//! read that proves nothing never cancels the leg that still rests.
#[allow(dead_code)]
mod support;
use safe_cex_engine::model::OrderStatus;
use safe_cex_engine::write_plan::ElementResult;
use safe_cex_engine::{Action, Command, Event, Method, Notice};
use support::*;

const TP: &str = "500__take_profit";
const SL: &str = "500__stop_loss";
const ACCEPTED: &str =
    r#"{"code":"0","msg":"success","data":{"tpslId":"500","code":"0","msg":null}}"#;

/// The TP/SL order with these triggers; an empty one is a leg it does not have.
fn row(tp: &str, sl: &str) -> String {
    let price = |p: &str| {
        if p.is_empty() {
            "null".to_owned()
        } else {
            format!(r#""{p}""#)
        }
    };
    format!(
        r#"{{"instId":"BTC-USDT","tpslId":"500","side":"sell","size":"4","marginMode":"cross","positionSide":"net","tpTriggerPrice":{},"tpOrderPrice":"-1","slTriggerPrice":{},"slOrderPrice":"-1","slTriggerPriceType":"mark","state":"live"}}"#,
        price(tp),
        price(sl)
    )
}
fn frame(h: &mut Harness, tp: &str, sl: &str) {
    h.ws(&format!(
        r#"{{"arg":{{"channel":"orders-algo"}},"data":[{}]}}"#,
        row(tp, sl)
    ));
}
fn listed(tp: &str, sl: &str) -> String {
    format!(r#"{{"code":"0","data":[{}]}}"#, row(tp, sl))
}
/// Cancels `leg` of the order; BloFin accepts its removal and the read-back is next.
fn removal(leg: &str) -> Harness {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    frame(&mut h, "65000", "55000");
    h.requests.clear();
    h.handle(
        1.0,
        Event::Command(Command::CancelOrders {
            command: 7,
            ids: vec![leg.into()],
        }),
    );
    h.collect();
    h.reply("amend-tpsl", ACCEPTED);
    h
}
fn status(h: &Harness, id: &str) -> Option<OrderStatus> {
    h.e.store().order(id).map(|o| o.status)
}
fn open(h: &Harness, id: &str) -> bool {
    status(h, id) == Some(OrderStatus::Open)
}
fn gone(h: &Harness, id: &str) -> bool {
    matches!(status(h, id), None | Some(OrderStatus::Canceled))
}
fn done(h: &Harness) -> bool {
    h.actions
        .iter()
        .any(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 7, .. })))
}
fn writes(h: &Harness) -> Vec<&str> {
    h.requests
        .iter()
        .filter(|(method, _)| *method == Method::Post)
        .map(|(_, url)| url.rsplit('/').next().unwrap())
        .collect()
}
/// Fires the 500 ms pause before the next read.
fn next_read(h: &mut Harness) {
    let at = h.now + 500.0;
    let timer = h
        .actions
        .iter()
        .rev()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms == at => Some(*timer),
            _ => None,
        })
        .expect("the read is repeated after a pause");
    h.handle(at, Event::TimerFired { timer });
    h.collect();
}

#[test]
fn a_removal_is_proven_by_a_read_without_the_leg() {
    for (leg, kept, body) in [(TP, SL, listed("", "55000")), (SL, TP, listed("65000", ""))] {
        let mut h = removal(leg);
        assert!(!gone(&h, leg), "{leg}: accepted is not proven");
        h.reply("tpslId=500", &body);
        assert!(done(&h), "{:?}", h.failures);
        assert!(gone(&h, leg), "{leg}");
        assert!(open(&h, kept), "{kept}");
        assert_eq!(writes(&h), ["amend-tpsl"]);
    }
}

/// BloFin applies an accepted edit after its answer, so a read can still list the leg.
#[test]
fn a_read_still_listing_the_leg_is_read_again() {
    let mut h = removal(TP);
    h.reply("tpslId=500", &listed("65000", "55000"));
    assert!(!done(&h) && h.failures.is_empty());
    next_read(&mut h);
    h.reply("tpslId=500", &listed("", "55000"));
    assert!(done(&h), "{:?}", h.failures);
    assert!(gone(&h, TP) && open(&h, SL));
    assert_eq!(writes(&h), ["amend-tpsl"]);
}

/// A leg BloFin keeps listing was not removed: the cancel must not report success or hide it.
#[test]
fn a_leg_that_stays_listed_is_reported_and_stays_open() {
    for (leg, name) in [(TP, "take profit"), (SL, "stop")] {
        let mut h = removal(leg);
        for read in 0..3 {
            if read > 0 {
                next_read(&mut h);
            }
            h.reply("tpslId=500", &listed("65000", "55000"));
        }
        assert!(!done(&h), "{leg}");
        let error = h.failures.last().expect("the removal is unconfirmed");
        assert!(
            error.message.contains(name)
                && error.message.contains("still lists it")
                && error.message.contains("Check Open Orders"),
            "{}",
            error.message
        );
        assert!(open(&h, TP) && open(&h, SL), "both legs still rest");
        assert_eq!(
            writes(&h),
            ["amend-tpsl"],
            "nothing is re-sent or cancelled"
        );
        assert!(
            h.pending.iter().any(|r| r.url.contains("orders-pending")),
            "a census settles it"
        );
    }
}

/// A read that fails says nothing about the kept stop, so it is never cancelled for one.
#[test]
fn a_failed_read_never_cancels_the_kept_stop() {
    let misread = "(the read was not understood)";
    for (code, body, cause) in [
        (503, String::new(), "(the read answered HTTP 503)"),
        (
            403,
            "<html>\n<body>Request blocked</body>\n</html>\n".to_owned(),
            "(the read answered HTTP 403)",
        ),
        (
            502,
            "<html>\r\n<h1>502 Bad Gateway</h1>\r\n</html>".to_owned(),
            "(the read answered HTTP 502)",
        ),
        (
            503,
            r#"{"code":"50001","msg":"Service unavailable"}"#.to_owned(),
            "(BloFin HTTP 503: Service unavailable)",
        ),
        (
            429,
            r#"{"code":"429","msg":"Too Many Requests"}"#.to_owned(),
            "(BloFin HTTP 429: Too Many Requests)",
        ),
        (
            200,
            r#"{"code":"152405","msg":"expired","data":null}"#.to_owned(),
            "device clock is set automatically). Check Open Orders",
        ),
        (
            200,
            r#"{"code":"500","msg":"busy","data":null}"#.to_owned(),
            "(BloFin 500: busy)",
        ),
        (200, "not json".to_owned(), misread),
        (
            200,
            listed("65000", "55000").replace("65000", "bad"),
            misread,
        ),
        (200, listed("", "55000").replace("55000", "bad"), misread),
    ] {
        // Bounded reads that never answer leave the stop resting.
        let mut h = removal(TP);
        for read in 0..3 {
            if read > 0 {
                next_read(&mut h);
            }
            let request = h.take("tpslId=500");
            h.respond_status(request, code, &body);
        }
        let error = h.failures.last().expect("the removal is unconfirmed");
        assert!(
            error.message.contains("could not be read back")
                && error.message.contains(cause)
                && !error.message.contains("HTTP 200")
                && !error.message.contains(['<', '\n', '\r']),
            "{cause}: {}",
            error.message
        );
        assert_eq!(writes(&h), ["amend-tpsl"], "{code} {body}");
        assert!(open(&h, SL), "{code} {body}");
        // One that answers after a failure proves the removal.
        let mut h = removal(TP);
        let request = h.take("tpslId=500");
        h.respond_status(request, code, &body);
        next_read(&mut h);
        h.reply("tpslId=500", &listed("", "55000"));
        assert!(done(&h), "{:?}", h.failures);
        assert!(gone(&h, TP) && open(&h, SL));
    }
}

/// The next stop edit must not expect the take-profit the proof removed, whether or not a
/// frame sent before the removal still shows it.
#[test]
fn a_stop_edit_after_a_removal_does_not_expect_the_removed_leg() {
    for stale in [None, Some(true), Some(false)] {
        let mut h = removal(TP);
        if stale == Some(true) {
            frame(&mut h, "65000", "55000");
        }
        h.reply("tpslId=500", &listed("", "55000"));
        assert!(done(&h), "{stale:?}: {:?}", h.failures);
        if stale == Some(false) {
            frame(&mut h, "65000", "55000");
        }
        assert!(gone(&h, TP), "{stale:?}: the removed leg stays removed");
        h.actions.clear();
        h.handle(
            h.now + 1.0,
            Event::Command(Command::AmendOrder {
                command: 7,
                id: SL.into(),
                price: Some(56000.0),
                amount: None,
            }),
        );
        h.collect();
        h.reply("amend-tpsl", ACCEPTED);
        h.reply("tpslId=500", &listed("", "56000"));
        assert!(done(&h), "{stale:?}: {:?}", h.failures);
        assert_eq!(h.e.store().order(SL).unwrap().price, 56000.0);
    }
}

/// A frame moving the leg after the removal was planned is a newer edit than the proof.
#[test]
fn a_leg_moved_since_the_removal_is_left_open() {
    let mut h = removal(TP);
    let read = h.take("tpslId=500");
    frame(&mut h, "66000", "55000");
    h.respond(read, &listed("", "55000"));
    assert!(done(&h), "{:?}", h.failures);
    assert!(open(&h, TP) && open(&h, SL));
    assert_eq!(h.e.store().order(TP).unwrap().price, 66000.0);
}

/// A second TP/SL order beside 500, with both its legs.
fn second(text: String) -> String {
    text.replace("500\"", "501\"")
}
fn cancel(ids: &[&str]) -> Harness {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    frame(&mut h, "65000", "55000");
    h.ws(&second(format!(
        r#"{{"arg":{{"channel":"orders-algo"}},"data":[{}]}}"#,
        row("65000", "55000")
    )));
    h.requests.clear();
    h.handle(
        1.0,
        Event::Command(Command::CancelOrders {
            command: 7,
            ids: ids.iter().map(|id| (*id).into()).collect(),
        }),
    );
    h.collect();
    h
}

/// TEAL-1547: sent together, they cancelled both orders and placed the stops again, so the position
/// had none for 0.7 s and more (live 2027-01-01).
#[test]
fn take_profits_cancelled_together_never_take_their_stops_off() {
    let mut h = cancel(&[TP, "501__take_profit"]);
    h.reply("amend-tpsl", ACCEPTED);
    h.reply("tpslId=500", &listed("", "55000"));
    assert!(!done(&h), "the second one is still to go");
    h.reply("amend-tpsl", &second(ACCEPTED.into()));
    h.reply("tpslId=501", &second(listed("", "55000")));
    assert!(done(&h), "{:?}", h.failures);
    assert!(h.failures.is_empty(), "{:?}", h.failures);
    assert_eq!(writes(&h), ["amend-tpsl", "amend-tpsl"]);
    for (gone_leg, kept) in [(TP, SL), ("501__take_profit", "501__stop_loss")] {
        assert!(gone(&h, gone_leg) && open(&h, kept), "{kept}");
    }
}

/// Both legs of one order are still one cancel, also beside a single leg of another.
#[test]
fn both_legs_of_an_order_go_with_one_cancel() {
    let mut h = cancel(&[TP, SL, "501__take_profit"]);
    h.reply(
        "cancel-tpsl",
        r#"{"code":"0","data":[{"tpslId":"500","code":"0","msg":null}]}"#,
    );
    h.reply("amend-tpsl", &second(ACCEPTED.into()));
    h.reply("tpslId=501", &second(listed("", "55000")));
    assert!(done(&h), "{:?}", h.failures);
    assert_eq!(writes(&h), ["cancel-tpsl", "amend-tpsl"]);
    assert!(gone(&h, TP) && gone(&h, SL));
    assert!(gone(&h, "501__take_profit") && open(&h, "501__stop_loss"));
}

// Until TEAL-1547 legs of several pairs shared one cancel of the whole orders, each put back after it.
// The tests of that path in trading.rs and after_failure.rs went with it: its put-backs, its chunks and
// its checks at release. What is left of it is one pair at a time, after a refused removal.

/// BloFin refuses the first removal, and the cancel after it: that pair stays and the next one still goes.
#[test]
fn a_refused_pair_stays_and_the_next_one_still_goes() {
    let mut h = cancel(&[TP, "501__take_profit"]);
    h.reply(
        "amend-tpsl",
        r#"{"code":"102014","msg":"refused","data":null}"#,
    );
    h.reply(
        "cancel-tpsl",
        r#"{"code":"0","data":[{"tpslId":"500","code":"102014","msg":"refused"}]}"#,
    );
    h.reply("amend-tpsl", &second(ACCEPTED.into()));
    h.reply("tpslId=501", &second(listed("", "55000")));
    assert_eq!(writes(&h), ["amend-tpsl", "cancel-tpsl", "amend-tpsl"]);
    assert!(open(&h, TP) && open(&h, SL));
    assert!(gone(&h, "501__take_profit") && open(&h, "501__stop_loss"));
    let [error] = h.failures.as_slice() else {
        panic!("one failure: {:?}", h.failures)
    };
    assert!(error.message.contains("refused"), "{}", error.message);
    let results: Vec<_> = (error.elements.as_ref().unwrap().iter())
        .map(|row| &row.result)
        .collect();
    assert!(
        matches!(results[0], ElementResult::NotSent { .. })
            && matches!(results[1], ElementResult::Applied { .. }),
        "{}",
        error.message
    );
}

/// An answer that proves nothing stops the rest, and the trader is told that it was not sent.
#[test]
fn after_an_unclear_answer_the_pairs_not_sent_are_named() {
    let mut h = cancel(&[TP, "501__take_profit"]);
    let request = h.take("amend-tpsl");
    h.respond_status(request, 502, "bad gateway");
    assert_eq!(writes(&h), ["amend-tpsl"]);
    for leg in [TP, SL, "501__take_profit", "501__stop_loss"] {
        assert!(open(&h, leg), "{leg}");
    }
    let [error] = h.failures.as_slice() else {
        panic!("one failure: {:?}", h.failures)
    };
    assert!(error.message.contains("was not sent"), "{}", error.message);
    let results: Vec<_> = (error.elements.as_ref().unwrap().iter())
        .map(|row| &row.result)
        .collect();
    assert!(
        matches!(results[0], ElementResult::Unknown { .. })
            && matches!(results[1], ElementResult::NotSent { .. }),
        "{}",
        error.message
    );
}
