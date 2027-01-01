//! TEAL-1306: a cancel of several orders sends every cancel it can and answers for each
//! order, over Bybit's batch and its single endpoint alike.
use super::*;
use safe_cex_engine::{ErrorKind, Outcome, VenueError};

const IDS: [&str; 3] = ["o-1", "o-2", "o-3"];
const ACCEPTED: (i64, &str) = (0, "OK");
const REFUSED: (i64, &str) = (10001, "native refusal");
const GONE: (i64, &str) = (110001, "order not exists or too late to cancel");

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

/// Longer than Bybit's own pacing between two cancels, so only a real wait keeps one back.
const PACED: f64 = 300.0;

fn terminals(h: &Harness) -> usize {
    let own = |notice: &&safe_cex_engine::Notice| {
        matches!(
            notice,
            safe_cex_engine::Notice::CommandDone { command: 7, .. }
                | safe_cex_engine::Notice::CommandFailed { command: 7, .. }
        )
    };
    h.notices.iter().filter(own).count()
}

/// Answers the one cancel request that is out, without letting any time pass.
fn answer_cancel(h: &mut Harness, mut answer: impl FnMut(&str) -> (i64, &'static str)) {
    let request = h.take("/v5/order/cancel");
    let wire: serde_json::Value = serde_json::from_str(body(&request)).unwrap();
    let reply = if let Some(batch) = wire["request"].as_array() {
        let rows = batch.iter().map(|row| {
            let (code, msg) = answer(row["orderId"].as_str().unwrap());
            serde_json::json!({"code":code,"msg":msg})
        });
        serde_json::json!({
            "retCode":0,
            "result":{"list":batch.iter().map(|row| serde_json::json!({"orderId":row["orderId"]})).collect::<Vec<_>>()},
            "retExtInfo":{"list":rows.collect::<Vec<_>>()}
        })
    } else {
        let id = wire["orderId"].as_str().unwrap();
        let (code, msg) = answer(id);
        serde_json::json!({"retCode":code,"retMsg":msg,"result":{"orderId":id}})
    };
    h.reply(request.id, 200, &reply.to_string());
}

/// Answers the status read of `id`.
fn prove(h: &mut Harness, id: &str, status: &str, filled: &str) {
    let read = h.take(&format!("orderId={id}"));
    h.reply(
        read.id,
        200,
        &format!(
            r#"{{"retCode":0,"result":{{"list":[{{"symbol":"BTCUSDT","orderId":"{id}","orderStatus":"{status}","orderType":"Limit","side":"Buy","price":"100","qty":"1","cumExecQty":"{filled}","leavesQty":"0"}}]}}}}"#
        ),
    );
}

/// The next cancel waits for the proof of an order found gone, and each keeps its own result.
#[test]
fn a_gone_order_is_proven_before_the_next_cancel_goes_out() {
    for (status, filled, result) in [
        ("Cancelled", "0", "applied"),
        ("Filled", "1", "notSent"),
        ("Triggered", "0", "unknown"),
    ] {
        for at in 0..3 {
            let mut h = resting(Variant::Spot, &IDS);
            cancel(&mut h, &IDS);
            for id in &IDS[..at] {
                answer_cancel(&mut h, |own| {
                    assert_eq!(own, *id);
                    ACCEPTED
                });
            }
            answer_cancel(&mut h, |_| GONE);
            h.advance(PACED);
            assert!(!h.has_request("/v5/order/cancel"), "the next one waits");
            assert_eq!(terminals(&h), 0);
            prove(&mut h, IDS[at], status, filled);
            for _ in at + 1..3 {
                answer_cancel(&mut h, |_| ACCEPTED);
            }
            assert_eq!(terminals(&h), 1);
            if result == "applied" {
                assert!(matches!(h.result(7), Some(Ok(_))));
                continue;
            }
            let error = applied_failure(&h, 7);
            let unknown = result == "unknown";
            assert_eq!(error.outcome, unknown.then_some(Outcome::Unknown));
            assert_eq!(error.cause_code, None);
            let mut expected = ["applied"; 3];
            expected[at] = result;
            assert_eq!(statuses(error), expected);
            assert!(
                !error.message.contains("may still be open"),
                "{}",
                error.message
            );
        }
    }
}

/// One batch request: each of its gone orders gets its own proof and its own result.
#[test]
fn each_gone_order_of_a_batch_is_proven() {
    let mut h = resting(Variant::Demo, &IDS);
    cancel(&mut h, &["o-1", "missing", "o-2", "o-3"]);
    answer_cancel(&mut h, |id| if id == "o-2" { ACCEPTED } else { GONE });
    prove(&mut h, "o-1", "Filled", "1");
    assert_eq!(terminals(&h), 0);
    prove(&mut h, "o-3", "Cancelled", "0");
    assert_eq!(terminals(&h), 1);
    let error = applied_failure(&h, 7);
    assert_eq!(error.outcome, None);
    assert_eq!(
        statuses(error),
        ["notSent", "notSent", "applied", "applied"]
    );
    assert_eq!(
        error.message,
        "Your BTCUSDT order had already filled (1 of 1) before the cancel, so it was not cancelled. Order missing isn’t in your open orders list, so nothing was sent for it."
    );
}

/// "Order not exists" for a whole batch names no order, so every one of them is read.
#[test]
fn a_whole_batch_answered_gone_proves_each_order() {
    let mut h = resting(Variant::Demo, &IDS);
    cancel(&mut h, &IDS);
    let request = h.take("/v5/order/cancel");
    h.reply(
        request.id,
        200,
        r#"{"retCode":110001,"retMsg":"order not exists or too late to cancel","result":{},"retExtInfo":{}}"#,
    );
    prove(&mut h, "o-1", "Cancelled", "0");
    prove(&mut h, "o-2", "Filled", "1");
    prove(&mut h, "o-3", "Cancelled", "0");
    assert_eq!(terminals(&h), 1);
    let error = applied_failure(&h, 7);
    assert_eq!(statuses(error), ["applied", "notSent", "applied"]);
}

/// A proof that never comes leaves its own order unknown and still frees the next cancel.
#[test]
fn an_order_that_is_never_proven_does_not_hold_the_rest_for_good() {
    let mut h = resting(Variant::Spot, &IDS);
    cancel(&mut h, &IDS);
    answer_cancel(&mut h, |_| GONE);
    let mut waited = 0;
    while !h.has_request("/v5/order/cancel") {
        if h.has_request("orderId=o-1") {
            prove(&mut h, "o-1", "New", "0");
        }
        h.advance(200.0);
        waited += 1;
        assert!(waited < 40, "bounded");
    }
    assert!(waited > 20, "the whole bound was used");
    answer_cancel(&mut h, |_| ACCEPTED);
    answer_cancel(&mut h, |_| ACCEPTED);
    assert_eq!(terminals(&h), 1);
    let error = applied_failure(&h, 7);
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert_eq!(statuses(error), ["unknown", "applied", "applied"]);
}

/// While a proof is out the command is still running: its ID is taken.
#[test]
fn a_command_waiting_for_a_proof_keeps_its_id() {
    let mut h = resting(Variant::Spot, &IDS);
    cancel(&mut h, &IDS[..2]);
    answer_cancel(&mut h, |_| ACCEPTED);
    answer_cancel(&mut h, |_| GONE);
    cancel(&mut h, &["o-3"]);
    h.advance(PACED);
    assert!(!h.has_request("/v5/order/cancel"));
    prove(&mut h, "o-2", "Cancelled", "0");
    assert_eq!(terminals(&h), 1);
    assert!(matches!(h.result(7), Some(Ok(_))));
}

/// The host's send authority (TEAL-872) outlives the wait for a proof, and ends with the command.
#[test]
fn a_proof_keeps_the_send_authority_for_the_next_part() {
    for revoked in [false, true] {
        let mut h = resting(Variant::Spot, &IDS);
        assert!(h.engine.set_command_authority(
            h.now,
            7,
            std::sync::Arc::new(|| {
                Some(Box::new(()) as safe_cex_engine::engine::AuthorityGuard)
            }),
        ));
        cancel(&mut h, &IDS[..2]);
        answer_cancel(&mut h, |_| GONE);
        if revoked {
            h.engine.clear_command_authority(7);
        }
        prove(&mut h, "o-1", "Cancelled", "0");
        h.advance(PACED);
        assert_eq!(h.has_request("/v5/order/cancel"), !revoked);
        if revoked {
            assert_eq!(statuses(applied_failure(&h, 7)), ["applied", "notSent"]);
        } else {
            answer_cancel(&mut h, |_| GONE);
            assert!(h.engine.has_command_authority(7));
            prove(&mut h, "o-2", "Cancelled", "0");
            assert!(matches!(h.result(7), Some(Ok(_))));
        }
        assert_eq!(terminals(&h), 1);
        assert!(!h.engine.has_command_authority(7));
    }
}

/// An entry that filled may have armed its stop-loss, so the leg is never called cancelled.
#[test]
fn a_leg_of_a_filled_entry_is_not_called_cancelled() {
    let mut h = ready(Variant::Spot);
    seed_applied_cancel_orders(&mut h);
    cancel(&mut h, &["parent__stop_loss", "parent", "cancel-0"]);
    answer_cancel(&mut h, |_| GONE);
    prove_until_given_up(&mut h, "parent", "Filled", "1");
    answer_cancel(&mut h, |_| ACCEPTED);
    let error = applied_failure(&h, 7);
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert_eq!(statuses(error), ["unknown", "notSent", "applied"]);
    assert!(error.message.contains("may still be open"));
}

/// Answers every status read of `id` alike until the cancel ends or sends its next part.
fn prove_until_given_up(h: &mut Harness, id: &str, status: &str, filled: &str) {
    for _ in 0..40 {
        if terminals(h) > 0 || h.has_request("/v5/order/cancel") {
            return;
        }
        if h.has_request(&format!("orderId={id}")) {
            prove(h, id, status, filled);
        }
        h.advance(200.0);
    }
    panic!("bounded");
}

/// Bybit lists a partly filled entry as `Cancelled` with a fill, and keeps a stop of its own for
/// the filled part (live 2026-12-28), so only an entry cancelled unfilled takes its leg along.
#[test]
fn a_leg_of_a_partly_filled_entry_is_not_called_cancelled() {
    for variant in [Variant::Demo, Variant::Spot, Variant::Hyrotrader] {
        for (filled, leg) in [("0", "applied"), ("0.1", "unknown"), ("", "unknown")] {
            let mut h = ready(variant);
            seed_applied_cancel_orders(&mut h);
            h.requests.clear();
            cancel(&mut h, &["parent", "parent__stop_loss"]);
            answer_cancel(&mut h, |id| {
                assert_eq!(id, "parent");
                GONE
            });
            prove_until_given_up(&mut h, "parent", "Cancelled", filled);
            assert_eq!(terminals(&h), 1);
            if leg == "applied" {
                assert_eq!(h.result(7), Some(&Ok("[]".into())));
                continue;
            }
            let error = applied_failure(&h, 7);
            assert_eq!(error.outcome, Some(Outcome::Unknown));
            assert_eq!(statuses(error), ["applied", leg]);
            assert!(error.message.contains("may still be open"));
        }
    }
}

/// A whole batch answered gone covers the legs named with its entries too.
#[test]
fn a_whole_batch_answered_gone_reads_the_legs_it_named() {
    let mut h = ready(Variant::Demo);
    seed_applied_cancel_orders(&mut h);
    cancel(&mut h, &["parent", "parent__stop_loss"]);
    let request = h.take("/v5/order/cancel");
    h.reply(
        request.id,
        200,
        r#"{"retCode":110001,"retMsg":"order not exists or too late to cancel","result":{},"retExtInfo":{}}"#,
    );
    prove_until_given_up(&mut h, "parent", "Cancelled", "0.1");
    assert_eq!(statuses(applied_failure(&h, 7)), ["applied", "unknown"]);
}

/// A leg its caller did not name is not part of that cancel's answer.
#[test]
fn a_leg_nobody_named_is_not_reported() {
    let mut h = ready(Variant::Demo);
    seed_applied_cancel_orders(&mut h);
    cancel(&mut h, &["parent"]);
    answer_cancel(&mut h, |_| GONE);
    prove(&mut h, "parent", "Cancelled", "0.1");
    assert_eq!(h.result(7), Some(&Ok("[]".into())));
}

/// HyroTrader cancels a market order by order: only legs it lists are read.
#[test]
fn a_hyrotrader_cancel_all_reads_only_the_legs_it_lists() {
    let mut h = ready(Variant::Hyrotrader);
    seed_applied_cancel_orders(&mut h);
    h.requests.clear();
    h.command(Command::CancelSymbolOrders {
        command: 7,
        symbol: "BTCUSDT".into(),
    });
    while h.has_request("/v5/order/cancel") {
        answer_cancel(&mut h, |id| if id == "cancel-1" { ACCEPTED } else { GONE });
        h.advance(1_000.0);
    }
    prove(&mut h, "parent", "Cancelled", "0");
    prove(&mut h, "parent", "Cancelled", "0");
    prove(&mut h, "cancel-0", "Cancelled", "0");
    prove(&mut h, "cancel-2", "Cancelled", "0");
    assert_eq!(h.result(7), Some(&Ok("[]".into())));
}
