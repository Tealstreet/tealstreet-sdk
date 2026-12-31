//! TEAL-1306: a cancel of several orders sends every cancel it can, in Binance's own
//! batches, and answers for each order.
use super::*;
use safe_cex_engine::{ErrorKind, VenueError};

const REFUSED: (i64, &str) = (-2010, "cancel rejected");

fn resting(ids: std::ops::Range<u64>) -> Harness {
    let rows: Vec<_> = ids
        .map(|id| {
            entry_row(&format!("plain-{id}"), "0")
                .replace(r#""orderId":77"#, &format!(r#""orderId":{id}"#))
        })
        .collect();
    ready_with_rows(false, &format!("[{}]", rows.join(",")), "[]")
}

fn accepted(id: &str) -> String {
    format!(
        r#"{{"symbol":"BTCUSDT","orderId":{id},"clientOrderId":"plain-{id}","origQty":"0.010","executedQty":"0","status":"CANCELED","side":"BUY","positionSide":"BOTH","type":"LIMIT","updateTime":2}}"#
    )
}

fn cancel_all(h: &mut Harness, ids: &[&str]) {
    h.event(Event::Command(Command::CancelOrders {
        command: 9,
        ids: ids.iter().map(|id| (*id).into()).collect(),
    }));
}

/// The IDs each cancel request names, each answered by `answer`, `None` being accepted.
fn settle(
    h: &mut Harness,
    mut answer: impl FnMut(&str) -> Option<(i64, &'static str)>,
) -> Vec<Vec<String>> {
    let mut sent = Vec::new();
    for _ in 0..40 {
        while let Some(at) = h.requests.iter().position(|r| r.method == Method::Delete) {
            let request = h.requests.remove(at);
            let list = param(&request.url, "orderIdList").map(|list| urlencoding_decode(&list));
            let ids: Vec<String> = match &list {
                Some(list) => serde_json::from_str::<Vec<u64>>(list)
                    .unwrap()
                    .iter()
                    .map(u64::to_string)
                    .collect(),
                None => vec![param(&request.url, "orderId").unwrap()],
            };
            let rows: Vec<String> = ids
                .iter()
                .map(|id| {
                    answer(id).map_or_else(
                        || accepted(id),
                        |(code, msg)| format!(r#"{{"code":{code},"msg":"{msg}"}}"#),
                    )
                })
                .collect();
            let body = if list.is_some() {
                format!("[{}]", rows.join(","))
            } else {
                rows[0].clone()
            };
            let status = if list.is_none() && answer(&ids[0]).is_some() {
                400
            } else {
                200
            };
            h.reply(request.id, status, "", &body);
            sent.push(ids);
        }
        h.advance(100.0);
    }
    sent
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

fn failure(h: &Harness) -> &VenueError {
    assert_eq!(
        h.done.iter().filter(|(command, _)| *command == 9).count(),
        1
    );
    &h.failures.last().expect("a failure").1
}

#[test]
fn a_missing_order_in_any_place_blocks_no_other() {
    for at in 0..=3 {
        let mut h = resting(81..84);
        let mut ids = vec!["81", "82", "83"];
        ids.insert(at, "404");
        cancel_all(&mut h, &ids);
        assert_eq!(settle(&mut h, |_| None), [["81", "82", "83"]]);
        let error = failure(&h);
        assert_eq!(error.outcome, None);
        let mut expected = ["applied"; 4];
        expected[at] = "notSent";
        assert_eq!(statuses(error), expected);
    }
}

#[test]
fn a_refused_row_in_any_place_is_its_own_orders_result() {
    for at in ["81", "82", "83"] {
        let mut h = resting(81..84);
        cancel_all(&mut h, &["81", "82", "83"]);
        settle(&mut h, |id| (id == at).then_some(REFUSED));
        let error = failure(&h);
        assert_eq!(error.outcome, None);
        let expected = ["81", "82", "83"].map(|id| if id == at { "notSent" } else { "applied" });
        assert_eq!(statuses(error), expected);
        assert_eq!(
            h.engine.store().order(at).unwrap().status,
            OrderStatus::Open
        );
    }
}

/// Binance's refusal rows name no order, so two different ones can't be told apart.
#[test]
fn different_refusals_in_one_batch_are_not_guessed() {
    let mut h = resting(81..84);
    cancel_all(&mut h, &["81", "82", "83"]);
    let sent = settle(&mut h, |id| match id {
        "81" => Some(REFUSED),
        "83" => Some((-4131, "another reason")),
        _ => None,
    });
    assert_eq!(sent.len(), 1, "an unknown cancel is never sent again");
    let error = failure(&h);
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert_eq!(statuses(error), ["unknown", "applied", "unknown"]);
}

#[test]
fn a_refused_row_leaves_the_next_batch_its_cancels() {
    let ids: Vec<String> = (81..94).map(|id| id.to_string()).collect();
    let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
    let mut h = resting(81..94);
    cancel_all(&mut h, &ids);
    let sent = settle(&mut h, |id| (id == "83").then_some(REFUSED));
    assert_eq!(sent.iter().map(Vec::len).collect::<Vec<_>>(), [10, 3]);
    let mut expected = vec!["applied"; 13];
    expected[2] = "notSent";
    assert_eq!(statuses(failure(&h)), expected);
}

#[test]
fn a_rate_limit_or_a_key_problem_stops_the_rest_unsent() {
    for (status, body, kind) in [
        (
            429,
            r#"{"code":-1003,"msg":"Too many requests"}"#,
            ErrorKind::RateLimited,
        ),
        (
            401,
            r#"{"code":-2015,"msg":"Invalid API-key, IP, or permissions for action"}"#,
            ErrorKind::AuthInvalid,
        ),
    ] {
        let ids: Vec<String> = (81..94).map(|id| id.to_string()).collect();
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        let mut h = resting(81..94);
        cancel_all(&mut h, &ids);
        let first = h.take("/fapi/v1/batchOrders");
        h.reply(first.id, status, "", body);
        assert!(settle(&mut h, |_| None).is_empty(), "{kind:?}");
        let error = failure(&h);
        assert_eq!(error.kind, Some(kind));
        assert_eq!(statuses(error)[10..], ["notSent"; 3]);
        assert!(!statuses(error).contains(&"applied".to_owned()));
    }
}

/// A list read that dropped a resting order is no proof that it ended.
#[test]
fn an_order_an_out_of_date_list_dropped_still_gets_its_cancel() {
    let mut h = resting(81..84);
    let kept = h.engine.store().orders()[..1].to_vec();
    h.engine.store_mut().set_orders(kept);
    cancel_all(&mut h, &["81", "82", "83"]);
    assert_eq!(settle(&mut h, |_| None), [["81", "82", "83"]]);
    assert!(h.result(9).unwrap().is_ok());
}

/// A linked entry shares the batch: a plain order's refusal beside it is told on its own, and
/// the entry's stop, which that refusal left unchecked, is still named.
#[test]
fn a_refusal_beside_a_cancelled_linked_entry_still_names_its_stop() {
    let plain = entry_row("plain-81", "0").replace(r#""orderId":77"#, r#""orderId":81"#);
    let linked = entry_row(&format!("{LINK}B"), "0");
    let mut h = ready_with_rows(false, &format!("[{linked},{plain}]"), "[]");
    cancel_all(&mut h, &["77", "81"]);
    let sent = settle(&mut h, |id| (id == "81").then_some(REFUSED));
    assert_eq!(sent, [["77", "81"]]);
    let error = failure(&h);
    assert_eq!(statuses(error), ["applied", "notSent"]);
    assert!(error.message.contains("77"), "{}", error.message);
    assert!(
        error.message.contains("may still be open"),
        "{}",
        error.message
    );
}

/// Portfolio margin proves a stop's cancel by its own read: refused or never proven, the stop
/// has its own result beside the cancelled entry's.
#[test]
fn a_portfolio_margin_stop_answers_beside_its_cancelled_entry() {
    for refused in [true, false] {
        let algo = algo_row(301, 's', "STOP_MARKET", true, "BOTH").replace(LINK, PM_LINK);
        let mut h = pm_ready_with_algos(&format!("[{algo}]"));
        let (entry, stop) = (format!("{PM_LINK}S"), format!("{PM_LINK}s"));
        cancel_all(&mut h, &[&stop, &entry]);
        let cancel = h.take("/papi/v1/um/order");
        assert_eq!(param(&cancel.url, "origClientOrderId"), Some(entry.clone()));
        h.reply(
            cancel.id,
            200,
            "",
            &format!(r#"{{"symbol":"BTCUSDT","orderId":77,"clientOrderId":"{entry}","origQty":"0.010","executedQty":"0","status":"CANCELED"}}"#),
        );
        let delete = h.take("/papi/v1/um/algo/order");
        assert_eq!(delete.method, Method::Delete);
        if refused {
            h.reply(delete.id, 400, "", r#"{"code":-4001,"msg":"refused"}"#);
        } else {
            h.reply(delete.id, 200, "", r#"{"complete":true}"#);
        }
        for _ in 0..200 {
            if h.result(9).is_some() {
                break;
            }
            if let Some(at) = (h.requests.iter()).position(|r| r.url.contains("/papi/v1/um/")) {
                let read = h.requests.remove(at);
                assert_eq!(read.method, Method::Get, "nothing goes twice: {}", read.url);
                let body = if read.url.contains("algoOrder") {
                    r#"{"code":-2013,"msg":"Order does not exist."}"#.to_owned()
                } else {
                    read_back("CANCELED", "0", "BOTH").replace(&format!("{LINK}B"), &entry)
                };
                let status = if read.url.contains("algoOrder") {
                    400
                } else {
                    200
                };
                h.reply(read.id, status, "", &body);
            }
            h.advance(100.0);
        }
        let error = failure(&h);
        let own = if refused { "notSent" } else { "unknown" };
        assert_eq!(statuses(error), [own, "applied"], "{}", error.message);
        assert!(
            error.message.contains("may still be open"),
            "{}",
            error.message
        );
    }
}

const GONE: &str = r#"{"code":-2011,"msg":"Unknown order sent."}"#;

const PART_FILLED: &str =
    "Order 201 was not cancelled: part of its entry had already filled, so it was kept.";

/// A linked entry (77) with its stop-loss (201), beside a plain order (81).
fn linked_with_stop() -> Harness {
    let plain = entry_row("plain-81", "0").replace(r#""orderId":77"#, r#""orderId":81"#);
    let linked = entry_row(&format!("{LINK}S"), "0");
    let stop = algo_row(201, 's', "STOP_MARKET", true, "BOTH");
    let mut h = ready_with_rows(false, &format!("[{linked},{plain}]"), &format!("[{stop}]"));
    h.now += SETTLED_MS;
    h
}

fn entry_read(status: &str, filled: &str) -> (u16, String) {
    let row = read_back(status, filled, "BOTH");
    (200, row.replace(&format!("{LINK}B"), &format!("{LINK}S")))
}

/// Answers `cancel` for the entry, `read` for its own row and everything else as cancelled.
/// Gives each request that touched the entry or its stop, in the order they went out.
fn settle_gone(h: &mut Harness, cancel: (u16, &str), read: &(u16, String)) -> Vec<String> {
    let mut sent = Vec::new();
    for _ in 0..400 {
        if h.result(9).is_some() {
            break;
        }
        let own = |r: &safe_cex_engine::HttpRequest| {
            r.method == Method::Delete || r.url.contains("/order?") || r.url.contains("algoOrder?")
        };
        let Some(at) = h.requests.iter().position(own) else {
            h.advance(100.0);
            continue;
        };
        let request = h.requests.remove(at);
        let path = request.url.split('?').next().unwrap();
        let path = path.rsplit('/').next().unwrap();
        sent.push(format!("{:?} {path}", request.method));
        let (status, body) = match (request.method, path) {
            (Method::Delete, "algoOrder") => {
                (200, r#"{"algoId":201,"code":"200","msg":"success"}"#.into())
            }
            (_, "algoOrder") => (200, algo_row(201, 's', "STOP_MARKET", true, "BOTH")),
            (Method::Delete, _) => (cancel.0, cancel.1.to_owned()),
            _ => read.clone(),
        };
        h.reply(request.id, status, "", &body);
    }
    sent
}

/// TEAL-1361: "Unknown order" says the entry is not open, never that nothing of it filled.
#[test]
fn an_entry_already_gone_keeps_its_stop_unless_it_ended_unfilled() {
    let batch = format!("[{GONE},{}]", accepted("81"));
    let cases = [
        (entry_read("CANCELED", "0"), "applied", true),
        (entry_read("EXPIRED", "0"), "applied", true),
        (entry_read("CANCELED", "0.004"), "applied", false),
        (entry_read("CANCELED", ""), "applied", false),
        (entry_read("FILLED", "0.010"), "notSent", false),
        (entry_read("NEW", "0"), "unknown", false),
        (entry_read("PARTIALLY_FILLED", "0.004"), "unknown", false),
        (
            (
                400,
                r#"{"code":-2013,"msg":"Order does not exist."}"#.into(),
            ),
            "unknown",
            false,
        ),
        ((503, String::new()), "unknown", false),
    ];
    for (read, entry, released) in cases {
        for ids in [vec!["201", "77"], vec!["77", "201", "81"]] {
            let mut h = linked_with_stop();
            cancel_all(&mut h, &ids);
            let cancel = match ids.len() {
                2 => (400, GONE),
                _ => (200, batch.as_str()),
            };
            let sent = settle_gone(&mut h, cancel, &read);
            let case = format!("{ids:?} {read:?} {sent:?}");
            assert_eq!(sent[1], "Get order", "the entry's row comes first: {case}");
            assert_eq!(
                sent.contains(&"Delete algoOrder".to_owned()),
                released,
                "{case}"
            );
            let result = h.result(9).cloned().expect("an end");
            if released {
                continue;
            }
            assert!(result.is_err(), "{case}");
            let own = |id: &str| match id {
                "77" => entry,
                "201" => "notSent",
                _ => "applied",
            };
            let expected: Vec<_> = ids.iter().map(|id| own(id)).collect();
            assert_eq!(statuses(failure(&h)), expected, "{case}");
            let message = &failure(&h).message;
            let told = read == entry_read("CANCELED", "0.004");
            assert_eq!(message.contains(PART_FILLED), told, "{case} {message}");
        }
    }
}

/// A stop is tied to its entry by its client ID, or by symbol and side when that never arrived.
#[test]
fn only_the_gone_entrys_own_stop_is_kept() {
    let filled = entry_read("FILLED", "0.010");
    let own = algo_row(201, 's', "STOP_MARKET", true, "BOTH");
    let id = format!(r#""clientAlgoId":"{LINK}s","#);
    for (stop, kept) in [
        (own.replace(&id, ""), true),
        (own.replace(&id, r#""clientAlgoId":"plain","#), false),
    ] {
        let entry = entry_row(&format!("{LINK}S"), "0");
        let mut h = ready_with_rows(false, &format!("[{entry}]"), &format!("[{stop}]"));
        h.now += SETTLED_MS;
        cancel_all(&mut h, &["77", "201"]);
        let sent = settle_gone(&mut h, (400, GONE), &filled);
        let cancelled = sent.contains(&"Delete algoOrder".to_owned());
        assert_eq!(cancelled, !kept, "{stop} {sent:?}");
    }
}

/// A fill Binance streams after its row said none was filled still keeps the stop.
#[test]
fn a_fill_streamed_after_the_read_keeps_the_stop() {
    let linked = entry_row(&format!("{LINK}S"), "0");
    let stop = algo_row(201, 's', "STOP_MARKET", true, "BOTH");
    let mut h = ready_with_rows(false, &format!("[{linked}]"), &format!("[{stop}]"));
    cancel_all(&mut h, &["77", "201"]);
    let cancel = h.take("/fapi/v1/order");
    h.reply(cancel.id, 400, "", GONE);
    let read = h.take("/fapi/v1/order");
    assert_eq!(read.method, Method::Get);
    h.reply(read.id, 200, "", &entry_read("CANCELED", "0").1);
    let leg = take_leg_read(&mut h, 's');
    entry_fill_frame(&mut h, "0.004");
    let row = algo_row(201, 's', "STOP_MARKET", true, "BOTH");
    h.reply(leg.id, 200, "", &row);
    assert!(no_leg_cancel(&h), "{:?}", h.paths());
    assert_eq!(statuses(failure(&h)), ["applied", "notSent"]);
    let message = &failure(&h).message;
    assert!(message.contains(PART_FILLED), "{message}");
}

#[test]
fn a_portfolio_margin_entry_already_gone_keeps_its_stop_unless_it_ended_unfilled() {
    for (status, filled, released) in [
        ("CANCELED", "0", true),
        ("CANCELED", "0.004", false),
        ("FILLED", "0.010", false),
    ] {
        let algo = algo_row(301, 's', "STOP_MARKET", true, "BOTH").replace(LINK, PM_LINK);
        let mut h = pm_ready_with_algos(&format!("[{algo}]"));
        let (entry, stop) = (format!("{PM_LINK}S"), format!("{PM_LINK}s"));
        cancel_all(&mut h, &[&stop, &entry]);
        let cancel = h.take("/papi/v1/um/order");
        assert_eq!(cancel.method, Method::Delete);
        h.reply(cancel.id, 400, "", GONE);
        let read = h.take("/papi/v1/um/order");
        assert_eq!(read.method, Method::Get, "the entry's row comes first");
        let row = read_back(status, filled, "BOTH").replace(&format!("{LINK}B"), &entry);
        h.reply(read.id, 200, "", &row);
        let mut deletes = 0;
        for _ in 0..50 {
            while let Some(at) = h.requests.iter().position(|r| r.url.contains("/um/algo")) {
                let request = h.requests.remove(at);
                deletes += usize::from(request.method == Method::Delete);
                h.reply(request.id, 200, "", &algo);
            }
            h.advance(100.0);
        }
        assert_eq!(deletes, usize::from(released), "{status} {filled}");
        if !released {
            let error = failure(&h);
            let own = if status == "FILLED" {
                "notSent"
            } else {
                "applied"
            };
            assert_eq!(statuses(error), ["notSent", own], "{}", error.message);
        }
    }
}

/// A read of the gone entry that fails in any way keeps its own stop and no other: the cancels
/// of another entry, its stop, a separate stop and 26 plain orders all still go out.
#[test]
fn a_failed_read_of_a_gone_entry_keeps_only_its_own_stop() {
    let other = LINK.replace("AbCd", "DcBa");
    assert_ne!(other, LINK);
    let row = |id: u64, client: &str| {
        entry_row(client, "0").replace(r#""orderId":77"#, &format!(r#""orderId":{id}"#))
    };
    let stop = |id: u64, client: &str| {
        algo_row(id, 's', "STOP_MARKET", true, "BOTH").replace(&format!("{LINK}s"), client)
    };
    let mut entries = vec![
        row(77, &format!("{LINK}S")),
        row(87, &format!("{other}S")),
        row(81, "plain-81"),
    ];
    entries.extend((1000..1025).map(|id| row(id, &format!("plain-{id}"))));
    let entries = entries.join(",");
    let stops = [
        stop(201, &format!("{LINK}s")),
        stop(202, &format!("{other}s")),
        stop(203, "standalone"),
    ];
    for lost in ["503", "unreadable", "dropped", "timed out"] {
        let mut h = ready_with_rows(
            false,
            &format!("[{entries}]"),
            &format!("[{}]", stops.join(",")),
        );
        h.now += SETTLED_MS;
        let mut ids: Vec<String> = ["77", "201", "87", "202", "203", "81"]
            .map(Into::into)
            .into();
        ids.extend((1000..1025).map(|id| id.to_string()));
        cancel_all(&mut h, &ids.iter().map(String::as_str).collect::<Vec<_>>());
        let mut stops_cancelled = Vec::new();
        let mut reads = 0;
        for _ in 0..600 {
            if h.result(9).is_some() {
                break;
            }
            let own = |r: &safe_cex_engine::HttpRequest| {
                r.method == Method::Delete
                    || r.url.contains("/order?")
                    || r.url.contains("algoOrder?")
            };
            let Some(at) = h.requests.iter().position(own) else {
                h.advance(100.0);
                continue;
            };
            let request = h.requests.remove(at);
            let algo = request.url.contains("algoOrder");
            if request.method == Method::Delete && algo {
                let id = param(&request.url, "algoId").unwrap();
                let body = format!(r#"{{"algoId":{id},"code":"200","msg":"success"}}"#);
                h.reply(request.id, 200, "", &body);
                stops_cancelled.push(id);
            } else if request.method == Method::Delete {
                let list = param(&request.url, "orderIdList").expect("one batch");
                let ids: Vec<u64> = serde_json::from_str(&urlencoding_decode(&list)).unwrap();
                let answers = ids.iter().map(|id| match id {
                    77 => GONE.to_owned(),
                    87 => accepted("87").replace("plain-87", &format!("{other}S")),
                    id => accepted(&id.to_string()),
                });
                let answers: Vec<_> = answers.collect();
                h.reply(request.id, 200, "", &format!("[{}]", answers.join(",")));
            } else if algo {
                h.reply(request.id, 200, "", &stops[1]);
            } else if param(&request.url, "orderId").as_deref() == Some("77") {
                reads += 1;
                match lost {
                    "503" => h.reply(request.id, 503, "", ""),
                    "unreadable" => h.reply(request.id, 200, "", "<html>"),
                    "dropped" => h.event(Event::HttpFailed {
                        request: request.id,
                        error: "connection lost",
                    }),
                    // Nothing comes: the call's own bound ends it.
                    _ => {}
                }
            } else {
                let read = read_back("CANCELED", "0", "BOTH")
                    .replace(&format!("{LINK}B"), &format!("{other}S"))
                    .replace(r#""orderId":77"#, r#""orderId":87"#);
                h.reply(request.id, 200, "", &read);
            }
        }
        assert_eq!(reads, 1, "{lost}");
        stops_cancelled.sort();
        assert_eq!(stops_cancelled, ["202", "203"], "{lost}");
        let error = failure(&h);
        let mut expected = vec!["unknown", "notSent"];
        expected.resize(ids.len(), "applied");
        assert_eq!(statuses(error), expected, "{lost} {}", error.message);
    }
}

/// The bound of an entry's clean-up is not for the stops named beside it: with a gone entry in it,
/// a cancel of any size reaches every other order. `lost` stops get no answer to their cancel.
fn cancel_many_stops(lost: Option<u64>) -> (Harness, Vec<String>, Vec<String>) {
    let plain = entry_row("plain-81", "0").replace(r#""orderId":77"#, r#""orderId":81"#);
    let linked = entry_row(&format!("{LINK}S"), "0");
    let stop = |id: u64, client: String| {
        algo_row(id, 's', "STOP_MARKET", true, "BOTH").replace(&format!("{LINK}s"), &client)
    };
    let mut stops = vec![stop(201, format!("{LINK}s"))];
    stops.extend((1000..1150).map(|id| stop(id, format!("plain-{id}"))));
    let mut h = ready_with_rows(
        false,
        &format!("[{linked},{plain}]"),
        &format!("[{}]", stops.join(",")),
    );
    h.now += SETTLED_MS;
    let mut ids: Vec<String> = vec!["77".into(), "201".into(), "81".into()];
    ids.extend((1000..1150).map(|id| id.to_string()));
    cancel_all(&mut h, &ids.iter().map(String::as_str).collect::<Vec<_>>());
    let mut cancelled = Vec::new();
    for _ in 0..3000 {
        if h.result(9).is_some() {
            break;
        }
        let Some(at) = h.requests.iter().position(|r| {
            r.method == Method::Delete || r.url.contains("/order?") || r.url.contains("algoOrder?")
        }) else {
            h.advance(100.0);
            continue;
        };
        let r = h.requests.remove(at);
        let body = match (r.method == Method::Delete, r.url.contains("algoOrder")) {
            (true, true) => {
                let id = param(&r.url, "algoId").unwrap().to_string();
                if lost.is_some_and(|lost| lost.to_string() == id) {
                    h.event(Event::HttpFailed {
                        request: r.id,
                        error: "connection reset",
                    });
                    continue;
                }
                let body = format!(r#"{{"algoId":{id},"code":"200","msg":"success"}}"#);
                cancelled.push(id);
                body
            }
            (true, false) => format!("[{GONE},{}]", accepted("81")),
            (false, true) => algo_row(201, 's', "STOP_MARKET", true, "BOTH")
                .replace(r#""algoStatus":"NEW""#, r#""algoStatus":"CANCELED""#),
            _ => entry_read("CANCELED", "0").1,
        };
        h.reply(r.id, 200, "", &body);
    }
    (h, ids, cancelled)
}

#[test]
fn a_gone_entry_does_not_cut_a_large_cancel_short() {
    let (h, _, cancelled) = cancel_many_stops(None);
    assert_eq!(cancelled.len(), 151);
    assert!(h.result(9).expect("settled").is_ok());
}

/// A stop's cancel that got no answer ends the command there: every order behind it is told as not
/// sent in its own place, none is left out and none reads as cancelled.
#[test]
fn a_large_cancel_cut_short_tells_each_order_its_own_result() {
    for lost in [201, 1000] {
        let (h, ids, cancelled) = cancel_many_stops(Some(lost));
        let error = failure(&h);
        let rows = statuses(error);
        assert_eq!(rows.len(), ids.len());
        for (id, row) in ids.iter().zip(&rows) {
            let expected = if *id == lost.to_string() {
                "unknown"
            } else if ["77", "81"].contains(&&**id) || cancelled.contains(id) {
                "applied"
            } else {
                "notSent"
            };
            assert_eq!(row, expected, "{lost} {id}");
        }
        assert!(
            error.message.contains("may still be open"),
            "{}",
            error.message
        );
    }
}

/// Order 81 rests and a stop is still being placed when the whole symbol is cancelled: 81 goes by ID
/// at once, and its row is back after that. Returns the stop's request.
fn cancel_all_beside_a_stop() -> (Harness, safe_cex_engine::HttpRequest) {
    let mut h = resting(81..82);
    let rows = h.engine.store().orders().to_vec();
    let stop = r#"{"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":0.01,"price":80,"reduceOnly":true}"#;
    h.event(Event::Command(Command::PlaceOrders {
        command: 8,
        orders: vec![serde_json::from_str(stop).unwrap()],
    }));
    let stop = h.take("/fapi/v1/algoOrder");
    h.event(Event::Command(Command::CancelSymbolOrders {
        command: 9,
        symbol: "BTCUSDT".into(),
    }));
    assert!(!h.has_request("/fapi/v1/allOpenOrders"));
    let first = h.take("/fapi/v1/order");
    assert_eq!(first.method, Method::Delete);
    assert_eq!(param(&first.url, "orderId").as_deref(), Some("81"));
    h.reply(first.id, 200, "", &accepted("81"));
    h.engine.store_mut().set_orders(rows);
    (h, stop)
}

/// The requests for the whole symbol also reach an order that isn't in the list yet.
#[test]
fn a_cancel_all_reaches_an_order_that_is_not_listed_yet() {
    let (mut h, stop) = cancel_all_beside_a_stop();
    h.reply(
        stop.id,
        400,
        "",
        r#"{"code":-4045,"msg":"Reach max stop order limit."}"#,
    );
    assert!(matches!(h.result(8), Some(Err(_))));
    for path in ["/fapi/v1/allOpenOrders", "/fapi/v1/algoOpenOrders"] {
        let cancel = h.take(path);
        assert_eq!(cancel.method, Method::Delete);
        assert_eq!(param(&cancel.url, "symbol").as_deref(), Some("BTCUSDT"));
        h.reply(cancel.id, 200, "", r#"{"code":200,"msg":"success"}"#);
    }
    assert!(matches!(h.result(9), Some(Ok(_))), "{:?}", h.failures);
}

/// The requests for the whole symbol would take the new stop too.
#[test]
fn a_cancel_all_names_only_its_orders_when_a_stop_was_placed_meanwhile() {
    let (mut h, stop) = cancel_all_beside_a_stop();
    h.reply(stop.id, 200, "", r#"{"algoId":2146761}"#);
    for path in ["/fapi/v1/allOpenOrders", "/fapi/v1/algoOpenOrders"] {
        assert!(!h.has_request(path), "{path}");
    }
    assert_eq!(
        failure(&h).message,
        safe_cex_engine::error::KEPT_AFTER_CANCEL_ALL
    );
}

/// A stop without an answer may be there, so the requests for the whole symbol do not go out.
#[test]
fn a_cancel_all_beside_a_stop_that_timed_out_spares_it() {
    let (mut h, stop) = cancel_all_beside_a_stop();
    h.event(Event::HttpFailed {
        request: stop.id,
        error: "timed out",
    });
    for path in ["/fapi/v1/allOpenOrders", "/fapi/v1/algoOpenOrders"] {
        assert!(!h.has_request(path), "{path}");
    }
    let error = failure(&h);
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert_eq!(
        error.message,
        safe_cex_engine::error::UNCERTAIN_AFTER_CANCEL_ALL
    );
}
