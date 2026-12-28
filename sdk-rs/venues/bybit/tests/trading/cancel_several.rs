//! TEAL-1306: a cancel of several orders sends every cancel it can and answers for each
//! order, over Bybit's batch and its single endpoint alike.
use super::*;
use safe_cex_engine::{ErrorKind, Outcome, VenueError};

const IDS: [&str; 3] = ["o-1", "o-2", "o-3"];
const ACCEPTED: (i64, &str) = (0, "OK");
const REFUSED: (i64, &str) = (10001, "native refusal");

/// One request for the whole group, or one each.
const BOTH: [Variant; 2] = [Variant::Demo, Variant::Spot];

fn resting(variant: Variant, ids: &[&str]) -> Harness {
    let mut h = ready(variant);
    seed_applied_cancel_orders(&mut h);
    let row = h.engine.store().order("cancel-0").unwrap().clone();
    let rows = ids.iter().map(|id| safe_cex_engine::model::Order {
        id: (*id).into(),
        ..row.clone()
    });
    h.engine.store_mut().set_orders(rows.collect());
    h.requests.clear();
    h
}

fn cancel(h: &mut Harness, ids: &[&str]) {
    h.command(Command::CancelOrders {
        command: 7,
        ids: ids.iter().map(|id| (*id).into()).collect(),
    });
}

/// The IDs each cancel request names, every one answered by `answer`.
fn settle(
    h: &mut Harness,
    mut answer: impl FnMut(&str) -> (i64, &'static str),
) -> Vec<Vec<String>> {
    let mut sent = Vec::new();
    for _ in 0..8 {
        while h.has_request("/v5/order/cancel") {
            let request = h.take("/v5/order/cancel");
            let wire: serde_json::Value = serde_json::from_str(body(&request)).unwrap();
            let batch = wire["request"].as_array();
            let ids: Vec<String> = batch
                .map_or(std::slice::from_ref(&wire), Vec::as_slice)
                .iter()
                .map(|row| row["orderId"].as_str().unwrap().to_owned())
                .collect();
            let rows: Vec<_> = ids.iter().map(|id| answer(id)).collect();
            let reply = if batch.is_some() {
                serde_json::json!({
                    "retCode":0,
                    "result":{"list":ids.iter().map(|id| serde_json::json!({"orderId":id})).collect::<Vec<_>>()},
                    "retExtInfo":{"list":rows.iter().map(|(code, msg)| serde_json::json!({"code":code,"msg":msg})).collect::<Vec<_>>()}
                })
            } else {
                match rows[0] {
                    (0, _) => serde_json::json!({"retCode":0,"result":{"orderId":ids[0]}}),
                    (code, reason) => {
                        serde_json::json!({"retCode":code,"retMsg":reason,"result":{}})
                    }
                }
            };
            h.reply(request.id, 200, &reply.to_string());
            sent.push(ids);
        }
        h.advance(1_000.0);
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

#[test]
fn a_missing_order_in_any_place_blocks_no_other() {
    for variant in BOTH {
        for at in 0..=3 {
            let mut h = resting(variant, &IDS);
            let mut ids = IDS.to_vec();
            ids.insert(at, "gone");
            cancel(&mut h, &ids);
            assert_eq!(settle(&mut h, |_| ACCEPTED).concat(), IDS);
            let error = applied_failure(&h, 7);
            assert_eq!(error.outcome, None);
            let mut expected = ["applied"; 4];
            expected[at] = "notSent";
            assert_eq!(statuses(error), expected);
            assert_eq!(
                error.message,
                "Order gone isn’t in your open orders list, so nothing was sent for it."
            );
        }
    }
}

#[test]
fn a_refused_cancel_in_any_place_stops_no_other() {
    for variant in BOTH {
        for at in 0..3 {
            let mut h = resting(variant, &IDS);
            cancel(&mut h, &IDS);
            let sent = settle(&mut h, |id| if id == IDS[at] { REFUSED } else { ACCEPTED });
            assert_eq!(sent.concat(), IDS);
            let error = applied_failure(&h, 7);
            assert_eq!(error.outcome, None);
            let mut expected = ["applied"; 3];
            expected[at] = "notSent";
            assert_eq!(statuses(error), expected);
            for (index, id) in IDS.iter().enumerate() {
                let open = h
                    .engine
                    .store()
                    .order(id)
                    .is_some_and(|row| row.status == safe_cex_engine::model::OrderStatus::Open);
                assert_eq!(open, index == at);
            }
        }
    }
}

/// Without a batch endpoint, a rate limit or a key problem ends the sending there.
#[test]
fn a_rate_limit_or_a_key_problem_stops_the_rest_unsent() {
    for (code, kind) in [
        (10006, ErrorKind::RateLimited),
        (10003, ErrorKind::AuthInvalid),
        (10005, ErrorKind::AuthPermission),
    ] {
        for at in 0..3 {
            let mut h = resting(Variant::Spot, &IDS);
            cancel(&mut h, &["o-1", "o-2", "o-3", "gone"]);
            let sent = settle(&mut h, |id| {
                if id == IDS[at] {
                    (code, "native refusal")
                } else {
                    ACCEPTED
                }
            });
            assert_eq!(sent.concat(), IDS[..=at]);
            let error = applied_failure(&h, 7);
            assert_eq!(error.kind, Some(kind));
            assert_ne!(error.outcome, Some(Outcome::Unknown));
            let mut expected = vec!["notSent"; 4];
            expected[..at].fill("applied");
            assert_eq!(statuses(error), expected);
            assert!(
                error.message.contains("may still be open"),
                "{}",
                error.message
            );
        }
    }
}

/// More than one batch: a row refused in the first leaves the second its cancels.
#[test]
fn more_orders_than_a_batch_holds_go_out_in_whole_batches() {
    let ids: Vec<String> = (0..23).map(|at| format!("many-{at}")).collect();
    let mut ids: Vec<&str> = ids.iter().map(String::as_str).collect();
    let mut h = resting(Variant::Demo, &ids);
    ids.insert(4, "gone");
    cancel(&mut h, &ids);
    let sent = settle(&mut h, |id| if id == "many-2" { REFUSED } else { ACCEPTED });
    assert_eq!(sent.iter().map(Vec::len).collect::<Vec<_>>(), [10, 10, 3]);
    let error = applied_failure(&h, 7);
    let mut expected = vec!["applied"; 24];
    expected[2] = "notSent";
    expected[4] = "notSent";
    assert_eq!(statuses(error), expected);
}

/// A list read that dropped a resting order is no proof that it ended.
#[test]
fn an_order_an_out_of_date_list_dropped_still_gets_its_cancel() {
    for variant in BOTH {
        let mut h = resting(variant, &IDS);
        let kept = h.engine.store().orders()[..2].to_vec();
        h.engine.store_mut().set_orders(kept);
        cancel(&mut h, &IDS);
        assert_eq!(settle(&mut h, |_| ACCEPTED).concat(), IDS);
        assert_eq!(h.result(7), Some(&Ok("[]".into())));
    }
}

/// An entry's own stop-loss and take-profit go with it, in its one request.
#[test]
fn an_entry_and_its_attached_legs_are_one_cancel() {
    let mut h = ready(Variant::Spot);
    seed_applied_cancel_orders(&mut h);
    cancel(&mut h, &["parent__stop_loss", "cancel-0", "parent"]);
    assert_eq!(settle(&mut h, |_| ACCEPTED), [["parent"], ["cancel-0"]]);
    assert_eq!(h.result(7), Some(&Ok("[]".into())));
}
