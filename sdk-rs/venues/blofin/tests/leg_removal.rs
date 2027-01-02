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

// Until TEAL-1547 a leg could also be cancelled with its whole order and the other one placed again.
// The tests of that path in trading.rs, after_failure.rs and audit_findings.rs went with it. What
// replaced it is at the end of this file: BloFin's list is read first, and only a leg that BloFin
// dropped after accepting the removal is placed again.

/// BloFin refuses the first removal and lists both legs: that pair stays and the next one still goes.
#[test]
fn a_refused_pair_stays_and_the_next_one_still_goes() {
    let mut h = cancel(&[TP, "501__take_profit"]);
    h.reply(
        "amend-tpsl",
        r#"{"code":"102014","msg":"refused","data":null}"#,
    );
    h.reply("tpslId=500", &listed("65000", "55000"));
    h.reply("amend-tpsl", &second(ACCEPTED.into()));
    h.reply("tpslId=501", &second(listed("", "55000")));
    assert_eq!(writes(&h), ["amend-tpsl", "amend-tpsl"]);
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

const REFUSED: &str = r#"{"code":"102014","msg":"refused","data":null}"#;
const NO_ROWS: &str = r#"{"code":"0","data":[]}"#;

/// Cancels `leg` of the order; BloFin refuses its removal and the list is read next.
fn refused(leg: &str) -> Harness {
    let mut h = cancel(&[leg]);
    h.reply("amend-tpsl", REFUSED);
    h
}
/// The order's past row, with the legs it still had when it ended.
fn past(tp: &str, sl: &str, state: &str) -> String {
    listed(tp, sl).replace("\"live\"", &format!("\"{state}\""))
}
fn position(size: &str) -> String {
    format!(
        r#"{{"code":"0","data":[{{"instId":"BTC-USDT","positionSide":"net","marginMode":"cross","positions":"{size}","averagePrice":"60000","markPrice":"60000","leverage":"20"}}]}}"#
    )
}
/// BloFin accepted removing `leg`, and then lists the order no more.
fn dropped(leg: &str) -> Harness {
    let mut h = removal(leg);
    h.reply("tpslId=500", NO_ROWS);
    h
}
fn placed(h: &mut Harness) -> serde_json::Value {
    let request = h.take("order-tpsl");
    let body = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
    h.accept_tpsl(request, "700");
    body
}
fn warnings(h: &Harness) -> Vec<&str> {
    (h.actions.iter())
        .filter_map(|a| match a {
            Action::Notice(Notice::Event(event)) if event.code == "order.part_unprotected" => {
                Some(&*event.message)
            }
            _ => None,
        })
        .collect()
}
fn failure(h: &Harness) -> &safe_cex_engine::VenueError {
    let [error] = h.failures.as_slice() else {
        panic!("one failure: {:?}", h.failures)
    };
    error
}

/// BloFin still lists both legs, so both stay, and the trader is told that it didn't work.
#[test]
fn a_refused_removal_keeps_both_legs() {
    for leg in [TP, SL] {
        let mut h = refused(leg);
        h.reply("tpslId=500", &listed("65000", "55000"));
        assert_eq!(writes(&h), ["amend-tpsl"]);
        assert!(!done(&h) && open(&h, TP) && open(&h, SL), "{leg}");
        let message = &failure(&h).message;
        assert!(
            message.contains("both stay open") && message.contains("refused"),
            "{message}"
        );
    }
}

/// The other leg was taken off on BloFin itself: nothing is left to keep, so the order goes.
#[test]
fn a_refused_removal_cancels_an_order_without_another_leg() {
    for (leg, kept, body) in [(TP, SL, listed("65000", "")), (SL, TP, listed("", "55000"))] {
        let mut h = refused(leg);
        h.reply("tpslId=500", &body);
        h.reply(
            "cancel-tpsl",
            r#"{"code":"0","data":[{"tpslId":"500","code":"0","msg":null}]}"#,
        );
        assert!(done(&h), "{:?}", h.failures);
        assert_eq!(writes(&h), ["amend-tpsl", "cancel-tpsl"]);
        assert!(gone(&h, leg) && gone(&h, kept));
    }
}

/// The removal names the stop's trigger type, which BloFin refuses once the stop is off (102034).
#[test]
fn a_type_refused_for_a_missing_leg_still_cancels_the_order() {
    let mut h = cancel(&[TP]);
    let request = h.take("amend-tpsl");
    assert!(
        request
            .body
            .as_deref()
            .unwrap()
            .contains("newSlTriggerPriceType")
    );
    h.respond(
        request,
        r#"{"code":"102034","msg":"SL trigger price cannot be empty.","data":null}"#,
    );
    h.reply("tpslId=500", &listed("65000", ""));
    h.reply(
        "cancel-tpsl",
        r#"{"code":"0","data":[{"tpslId":"500","code":"0","msg":null}]}"#,
    );
    assert!(done(&h) && h.failures.is_empty(), "{:?}", h.failures);
    assert_eq!(writes(&h), ["amend-tpsl", "cancel-tpsl"]);
}

/// The leg is off already, whatever BloFin answered: the cancel worked and the other one rests.
#[test]
fn a_refused_removal_of_a_leg_already_off_is_done() {
    for (leg, kept, body) in [(TP, SL, listed("", "55000")), (SL, TP, listed("65000", ""))] {
        let mut h = refused(leg);
        h.reply("tpslId=500", &body);
        assert!(done(&h) && h.failures.is_empty(), "{:?}", h.failures);
        assert_eq!(writes(&h), ["amend-tpsl"]);
        assert!(gone(&h, leg) && open(&h, kept));
    }
}

/// The whole order is gone: done when it was cancelled, and told when it had fired.
#[test]
fn a_refused_removal_of_an_order_that_ended_reads_how() {
    for (state, cancelled) in [("canceled", true), ("effective", false)] {
        let mut h = refused(TP);
        h.reply("tpslId=500", NO_ROWS);
        h.reply("orders-tpsl-history", &past("65000", "55000", state));
        assert_eq!(writes(&h), ["amend-tpsl"]);
        assert_eq!(done(&h), cancelled, "{state}: {:?}", h.failures);
        assert_eq!(h.failures.is_empty(), cancelled, "{state}");
        assert!(gone(&h, TP) && gone(&h, SL), "{state}");
    }
}

/// An unread list proves nothing: it is asked for once and nothing else is sent.
#[test]
fn a_refused_removal_sends_nothing_when_the_list_cannot_be_read() {
    for status in [Some(503), None] {
        let mut h = refused(TP);
        let request = h.take("tpslId=500");
        match status {
            Some(status) => h.respond_status(request, status, ""),
            None => h.handle(
                h.now,
                Event::HttpFailed {
                    request: request.id,
                    error: "socket closed",
                },
            ),
        }
        h.collect();
        assert_eq!(writes(&h), ["amend-tpsl"]);
        assert!(open(&h, TP) && open(&h, SL));
        let message = &failure(&h).message;
        assert!(message.contains("could not be read"), "{message}");
        assert!(message.contains("Nothing else was sent"), "{message}");
    }
}

/// An accepted removal that never applies, on an order whose other leg is gone: the order goes.
#[test]
fn an_order_left_with_only_the_leg_to_remove_is_cancelled() {
    let mut h = removal(TP);
    for read in 0..3 {
        if read > 0 {
            next_read(&mut h);
        }
        assert_eq!(writes(&h), ["amend-tpsl"]);
        h.reply("tpslId=500", &listed("65000", ""));
    }
    h.reply(
        "cancel-tpsl",
        r#"{"code":"0","data":[{"tpslId":"500","code":"0","msg":null}]}"#,
    );
    assert!(done(&h), "{:?}", h.failures);
    assert_eq!(writes(&h), ["amend-tpsl", "cancel-tpsl"]);
    assert!(gone(&h, TP) && gone(&h, SL));
}

/// The stop was taken off on BloFin itself, so removing the take profit ended the order. It is not
/// placed again, and the app drops it too.
#[test]
fn a_leg_taken_off_on_blofin_is_not_placed_again() {
    for (leg, body) in [
        (TP, past("65000", "", "canceled")),
        (SL, past("", "55000", "canceled")),
    ] {
        let mut h = dropped(leg);
        h.reply("orders-tpsl-history", &body);
        assert!(done(&h) && h.failures.is_empty(), "{:?}", h.failures);
        assert_eq!(writes(&h), ["amend-tpsl"]);
        assert!(gone(&h, TP) && gone(&h, SL));
        assert!(warnings(&h).is_empty());
    }
}

/// The order fired: nothing is placed again.
#[test]
fn a_leg_of_an_order_that_fired_is_not_placed_again() {
    let mut h = dropped(TP);
    h.reply("orders-tpsl-history", &past("", "55000", "effective"));
    assert_eq!(writes(&h), ["amend-tpsl"]);
    assert!(!done(&h));
    assert!(
        failure(&h).message.contains("triggered"),
        "{:?}",
        h.failures
    );
}

/// BloFin dropped the leg that should have stayed: it goes back once, as it was, and the trader is told.
#[test]
fn a_leg_blofin_dropped_is_placed_again_once() {
    for (leg, kept, body) in [
        (TP, SL, past("", "55000", "canceled")),
        (SL, TP, past("65000", "", "canceled")),
    ] {
        let mut h = dropped(leg);
        h.reply("orders-tpsl-history", &body);
        h.reply("account/positions", &position("4"));
        let sent = placed(&mut h);
        assert!(done(&h) && h.failures.is_empty(), "{:?}", h.failures);
        assert_eq!(writes(&h), ["amend-tpsl", "order-tpsl"]);
        assert_eq!(sent["size"], "4");
        assert_eq!(sent["side"], "sell");
        if kept == SL {
            assert_eq!(sent["slTriggerPrice"], "55000");
            assert_eq!(sent["slTriggerPriceType"], "mark");
            assert!(sent.get("tpTriggerPrice").is_none(), "{sent}");
        } else {
            assert_eq!(sent["tpTriggerPrice"], "65000");
            assert!(sent.get("slTriggerPrice").is_none(), "{sent}");
        }
        assert!(gone(&h, TP) && gone(&h, SL));
        let [told] = warnings(&h)[..] else {
            panic!("told once: {:?}", warnings(&h))
        };
        assert!(told.contains("placed again"), "{told}");
    }
}

/// Both legs in the past row: the removal never applied, and the whole order was cancelled elsewhere.
#[test]
fn an_order_cancelled_whole_elsewhere_is_not_placed_again() {
    let mut h = dropped(TP);
    h.reply("orders-tpsl-history", &past("65000", "55000", "canceled"));
    assert!(done(&h) && h.failures.is_empty(), "{:?}", h.failures);
    assert_eq!(writes(&h), ["amend-tpsl"]);
    assert!(gone(&h, TP) && gone(&h, SL));
}

/// Changed on another device meanwhile: it goes back as BloFin last had it.
#[test]
fn a_leg_placed_again_has_the_price_and_size_blofin_last_had() {
    let mut h = dropped(TP);
    let body = past("", "56000", "canceled").replace(r#""size":"4""#, r#""size":"2""#);
    h.reply("orders-tpsl-history", &body);
    h.reply("account/positions", &position("4"));
    let sent = placed(&mut h);
    assert_eq!(
        (&sent["slTriggerPrice"], &sent["size"]),
        (&"56000".into(), &"2".into())
    );
    assert!(done(&h), "{:?}", h.failures);
}

/// Everything about it is BloFin's last state: whole or sized, its execution price and trigger type.
#[test]
fn a_leg_placed_again_is_whole_or_sized_as_blofin_last_had_it() {
    let whole = r#""size":null"#;
    for (planned, last, sent, amount) in [
        (r#""size":"4""#, whole, "-1", 0.0),
        (r#""size":"-1""#, r#""size":"2""#, "2", 0.002),
        (r#""size":"-1""#, whole, "-1", 0.0),
        (r#""size":"-1""#, r#""size":"9""#, "4", 0.004),
    ] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        let pair = row("65000", "55000").replace(r#""size":"4""#, planned);
        h.ws(&format!(
            r#"{{"arg":{{"channel":"orders-algo"}},"data":[{pair}]}}"#
        ));
        h.handle(
            1.0,
            Event::Command(Command::CancelOrders {
                command: 7,
                ids: vec![TP.into()],
            }),
        );
        h.collect();
        h.reply("amend-tpsl", ACCEPTED);
        h.reply("tpslId=500", NO_ROWS);
        let ended = past("", "55000", "canceled")
            .replace(r#""size":"4""#, last)
            .replace(r#""slOrderPrice":"-1""#, r#""slOrderPrice":"54900""#)
            .replace(
                r#""slTriggerPriceType":"mark""#,
                r#""slTriggerPriceType":"index""#,
            );
        h.reply("orders-tpsl-history", &ended);
        h.reply("account/positions", &position("4"));
        let shown =
            h.e.store()
                .orders()
                .iter()
                .find(|o| o.status == OrderStatus::Creating);
        assert!(
            shown.is_some_and(|o| (o.amount - amount).abs() < 1e-12),
            "{last}: {shown:?}"
        );
        let body = placed(&mut h);
        assert_eq!(body["size"], sent, "{planned} {last}");
        assert_eq!(body["slOrderPrice"], "54900");
        assert_eq!(body["slTriggerPriceType"], "index");
        assert!(done(&h), "{:?}", h.failures);
    }
}

/// Nothing is open to protect, or less than the leg covered.
#[test]
fn a_leg_placed_again_never_covers_more_than_the_position() {
    for (size, sent) in [
        ("0", None),
        ("-4", None),
        ("3", Some("3")),
        ("9", Some("4")),
    ] {
        let mut h = dropped(TP);
        h.reply("orders-tpsl-history", &past("", "55000", "canceled"));
        h.reply("account/positions", &position(size));
        match sent {
            Some(sent) => assert_eq!(placed(&mut h)["size"], sent, "{size}"),
            None => assert_eq!(writes(&h), ["amend-tpsl"], "{size}"),
        }
        assert!(
            done(&h) && h.failures.is_empty(),
            "{size}: {:?}",
            h.failures
        );
    }
}

/// BloFin refuses it, or never answers: it is not sent a second time, and the trader is told.
#[test]
fn a_leg_that_cannot_be_placed_again_is_told() {
    for lost in [false, true] {
        let mut h = dropped(TP);
        h.reply("orders-tpsl-history", &past("", "55000", "canceled"));
        h.reply("account/positions", &position("4"));
        let request = h.take("order-tpsl");
        let (status, body) = if lost {
            (502, "bad gateway")
        } else {
            (200, REFUSED)
        };
        h.respond_status(request, status, body);
        assert_eq!(writes(&h), ["amend-tpsl", "order-tpsl"]);
        assert!(!done(&h) && warnings(&h).is_empty());
        let message = &failure(&h).message;
        let said = if lost {
            "wasn’t confirmed"
        } else {
            "has no stop"
        };
        assert!(message.contains(said), "{message}");
    }
}

/// How the order ended stays unclear: only a stop goes back, and only when BloFin lists none.
#[test]
fn an_unclear_end_places_only_a_missing_stop() {
    let other = listed("", "54000").replace("500\"", "501\"");
    let isolated = other.replace("\"cross\"", "\"isolated\"");
    for (leg, stops, size, sent) in [
        (TP, Some(NO_ROWS), "4", true),
        (TP, Some(NO_ROWS), "0", false),
        (TP, Some(other.as_str()), "4", false),
        // The isolated position's stop protects nothing here (TEAL-1603).
        (TP, Some(isolated.as_str()), "4", true),
        (SL, None, "4", false),
    ] {
        let mut h = dropped(leg);
        for read in 0..3 {
            if read > 0 {
                next_read(&mut h);
            }
            h.reply("orders-tpsl-history", NO_ROWS);
        }
        if let Some(stops) = stops {
            h.reply("orders-tpsl-pending?instId=BTC-USDT&limit", stops);
        }
        if sent || stops == Some(NO_ROWS) {
            h.reply("account/positions", &position(size));
            if sent {
                assert_eq!(placed(&mut h)["slTriggerPrice"], "55000");
            }
            assert!(done(&h), "{:?}", h.failures);
        } else {
            let message = &failure(&h).message;
            assert!(message.contains("Nothing was placed again"), "{message}");
        }
        let expected: &[&str] = if sent {
            &["amend-tpsl", "order-tpsl"]
        } else {
            &["amend-tpsl"]
        };
        assert_eq!(writes(&h), expected, "{leg} {size}");
    }
}

/// Without a readable position nothing is placed, and the trader is asked to look.
#[test]
fn an_unread_position_places_nothing() {
    let mut h = dropped(TP);
    h.reply("orders-tpsl-history", &past("", "55000", "canceled"));
    for read in 0..3 {
        if read > 0 {
            next_read(&mut h);
        }
        let request = h.take("account/positions");
        h.respond_status(request, 503, "");
    }
    assert_eq!(writes(&h), ["amend-tpsl"]);
    let message = &failure(&h).message;
    assert!(message.contains("position could not be read"), "{message}");
}
