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
