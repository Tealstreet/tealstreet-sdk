//! TEAL-1306: a cancel of several orders sends every cancel it can, in Bitget's own
//! batches, and answers for each order.
mod support;
use safe_cex_engine::model::{CancelOrderRef, Order, OrderStatus, OrderType};
use safe_cex_engine::{Command, ErrorKind, Outcome, VenueError};
use serde_json::{Value, json};
use support::*;

const PLAN: &str = r#"{"arg":{"channel":"orders-algo"},"data":[{"orderId":"plan","symbol":"BTCUSDT","size":"1","triggerPrice":"79","side":"sell","holdSide":"long","planType":"loss_plan","status":"live"}]}"#;

/// Orders `1..=count` rest on one symbol.
fn resting(count: usize) -> Harness {
    let mut h = Harness::classic();
    let row = h.engine.store().order("1").unwrap().clone();
    let rows = (1..=count).map(|id| Order {
        id: id.to_string(),
        client_order_id: Some(format!("plain-{id}")),
        ..row.clone()
    });
    h.engine.store_mut().set_orders(rows.collect());
    h.requests.clear();
    h
}

fn cancel(h: &mut Harness, ids: &[String]) {
    h.command(Command::CancelOrders {
        command: 7,
        ids: ids.to_vec(),
    });
}

fn ids(range: std::ops::RangeInclusive<usize>) -> Vec<String> {
    range.map(|id| id.to_string()).collect()
}

/// The IDs each batch names; `refused` ones come back as failures with that code.
fn settle(h: &mut Harness, refused: &[(&str, &str)]) -> Vec<Vec<String>> {
    let mut sent = Vec::new();
    while let Some(at) = (h.requests.iter()).position(|r| r.url.contains("/batch-cancel-orders")) {
        let request = h.requests.remove(at);
        let body: Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
        let named: Vec<String> = body["orderIdList"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["orderId"].as_str().unwrap().to_owned())
            .collect();
        let code = |id: &String| refused.iter().find(|(own, _)| own == id);
        let done: Vec<_> = (named.iter().filter(|id| code(id).is_none()))
            .map(|id| json!({"orderId":id}))
            .collect();
        let failed: Vec<_> = named
            .iter()
            .filter_map(code)
            .map(|(id, code)| json!({"orderId":id,"errorCode":code,"errorMsg":"cancel refused"}))
            .collect();
        let reply = json!({"code":"00000","data":{"successList":done,"failureList":failed}});
        h.reply(request.id, 200, &reply.to_string());
        sent.push(named);
    }
    sent
}

fn failure(h: &Harness) -> &VenueError {
    assert_eq!(h.failures.len(), 1, "one terminal: {:?}", h.done);
    &h.failures[0]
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
        let mut h = resting(3);
        let mut named = ids(1..=3);
        named.insert(at, "404".into());
        cancel(&mut h, &named);
        assert_eq!(settle(&mut h, &[]), [["1", "2", "3"]]);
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
        let mut h = resting(3);
        cancel(&mut h, &ids(1..=3));
        let refused = ids(1..=3).remove(at);
        settle(&mut h, &[(&refused, "40762")]);
        let error = failure(&h);
        assert_eq!(error.outcome, None);
        let mut expected = ["applied"; 3];
        expected[at] = "notSent";
        assert_eq!(statuses(error), expected);
        assert_eq!(
            h.engine.store().order(&refused).unwrap().status,
            OrderStatus::Open
        );
    }
}

/// A cancel that names each order's symbol goes out in the same batches.
#[test]
fn a_refused_cancel_with_its_symbol_keeps_every_other_result() {
    for own_orders in [false, true] {
        for at in 0..3 {
            let mut h = resting(3);
            let named = ids(1..=3);
            h.command(Command::CancelOrdersWithSymbols {
                command: 7,
                orders: (named.iter())
                    .map(|id| CancelOrderRef {
                        id: id.clone(),
                        symbol: "BTCUSDT".into(),
                    })
                    .collect(),
                own_orders,
            });
            assert_eq!(settle(&mut h, &[(&named[at], "40762")]), [["1", "2", "3"]]);
            let error = failure(&h);
            assert_eq!(error.outcome, None);
            let mut expected = ["applied"; 3];
            expected[at] = "notSent";
            assert_eq!(statuses(error), expected);
        }
    }
}

#[test]
fn a_refused_row_leaves_the_next_batch_and_the_plans_their_cancels() {
    let mut h = resting(52);
    h.private_message(PLAN);
    assert_eq!(
        h.engine.store().order("plan").unwrap().kind,
        OrderType::StopLoss
    );
    let mut named = ids(1..=52);
    named.push("plan".into());
    cancel(&mut h, &named);
    let sent = settle(&mut h, &[("4", "40762")]);
    assert_eq!(sent.iter().map(Vec::len).collect::<Vec<_>>(), [50, 2]);
    let plan = h.take("/cancel-plan-order");
    h.reply(
        plan.id,
        200,
        r#"{"code":"00000","data":{"successList":[{"orderId":"plan"}],"failureList":[]}}"#,
    );
    let mut expected = vec!["applied"; 53];
    expected[3] = "notSent";
    assert_eq!(statuses(failure(&h)), expected);
}

#[test]
fn an_unanswered_batch_stops_the_rest_unsent() {
    for (status, body, kind) in [
        (
            429,
            r#"{"code":"429","msg":"Too Many Requests"}"#,
            ErrorKind::RateLimited,
        ),
        (
            400,
            r#"{"code":"40006","msg":"Invalid ACCESS_KEY"}"#,
            ErrorKind::AuthInvalid,
        ),
    ] {
        let mut h = resting(52);
        cancel(&mut h, &ids(1..=52));
        let first = h.take("/batch-cancel-orders");
        h.reply(first.id, status, body);
        assert!(settle(&mut h, &[]).is_empty(), "{kind:?}");
        let error = failure(&h);
        assert_eq!(error.kind, Some(kind));
        assert_eq!(statuses(error)[50..], ["notSent"; 2]);
        assert!(!statuses(error).contains(&"applied".to_owned()));
    }
}

/// A row Bitget left out of its answer is unknown: its cancel is never sent again.
#[test]
fn a_row_the_answer_leaves_out_is_unknown_and_not_resent() {
    let mut h = resting(3);
    cancel(&mut h, &ids(1..=3));
    let request = h.take("/batch-cancel-orders");
    h.reply(
        request.id,
        200,
        r#"{"code":"00000","data":{"successList":[{"orderId":"1"},{"orderId":"3"}],"failureList":[]}}"#,
    );
    assert!(settle(&mut h, &[]).is_empty());
    let error = failure(&h);
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert_eq!(statuses(error), ["applied", "unknown", "applied"]);
}

/// A list read that dropped a resting order is no proof that it ended.
#[test]
fn an_order_an_out_of_date_list_dropped_still_gets_its_cancel() {
    let mut h = resting(3);
    let kept = h.engine.store().orders()[..1].to_vec();
    h.engine.store_mut().set_orders(kept);
    h.requests.clear();
    cancel(&mut h, &ids(1..=3));
    assert_eq!(settle(&mut h, &[]), [["1", "2", "3"]]);
    assert!(h.done.iter().any(|(id, end)| *id == 7 && end.is_ok()));
}
