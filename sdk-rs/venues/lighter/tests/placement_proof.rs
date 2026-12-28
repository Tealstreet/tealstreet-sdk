//! AGT-45: a sendTx acknowledgement is the sequencer's queueing, not the order.
//! Placement results follow the venue's own order state or failed transaction.
mod support;
use safe_cex_engine::model::*;
use safe_cex_engine::{Action, Command, Engine, Event, HttpRequest, Notice, Outcome, VenueError};
use safe_cex_venue_lighter::Lighter;
use serde_json::json;
use support::*;

fn ready_testnet() -> (Engine<Lighter>, Timers) {
    let mut opts = options();
    opts.testnet = true;
    let (e, _, timers) = ready_tracked(opts);
    (e, timers)
}
fn find(actions: &[Action], path: &str) -> Option<HttpRequest> {
    actions.iter().find_map(|a| match a {
        Action::Http(r) if r.url.contains(path) => Some(r.clone()),
        _ => None,
    })
}
fn terminal(actions: &[Action]) -> Option<Result<String, VenueError>> {
    actions.iter().find_map(|a| match a {
        Action::Notice(Notice::CommandDone { command: 7, result }) => Some(Ok(result.clone())),
        Action::Notice(Notice::CommandFailed { command: 7, error }) => Some(Err(error.clone())),
        _ => None,
    })
}
/// Place one order and acknowledge its transaction; returns the actions the
/// acknowledgement produced and the minted client index.
fn acknowledged(
    e: &mut Engine<Lighter>,
    timers: &mut Timers,
    order: Value,
) -> (Vec<Action>, String) {
    let order: PlaceOrderOpts = serde_json::from_value(order).unwrap();
    e.handle(
        NOW,
        Event::Command(Command::PlaceOrders {
            command: 7,
            orders: vec![order],
        }),
    );
    let out = drain(e, timers);
    let nonce = find(&out, "nextNonce").expect("nonce read");
    reply(e, &nonce, 200, r#"{"code":200,"nonce":10}"#);
    let out = drain(e, timers);
    let send = find(&out, "sendTx").expect("placement write");
    reply(e, &send, 200, r#"{"code":200,"tx_hash":"0xplaced"}"#);
    let out = drain(e, timers);
    let proof = find(&out, "/api/v1/accountOrders?").expect("immediate proof read");
    let ids = proof_ids(&proof);
    assert_eq!(ids.len(), 1, "{}", proof.url);
    (out, ids[0].clone())
}
use serde_json::Value;
fn limit() -> Value {
    json!({"symbol":"ETH","type":"limit","side":"buy","amount":0.2,"price":90})
}
fn rows(id: &str, status: &str, filled: &str) -> String {
    json!({"code":200,"orders":[{"client_order_index": id.parse::<u64>().unwrap(),
        "order_index":"281474976710700","market_index":1,"status":status,
        "filled_base_amount":filled}]})
    .to_string()
}

#[test]
fn an_acknowledged_placement_is_not_success_until_its_order_appears() {
    let (mut e, mut timers) = ready_testnet();
    let (out, id) = acknowledged(&mut e, &mut timers, limit());
    assert_eq!(
        terminal(&out),
        None,
        "the ACK alone completes nothing: {out:?}"
    );
    let proof = find(&out, "/api/v1/accountOrders?").unwrap();
    reply(&mut e, &proof, 200, &rows(&id, "open", "0"));
    let out = drain(&mut e, &mut timers);
    assert_eq!(terminal(&out), Some(Ok(format!("[\"{id}\"]"))), "{out:?}");
}

#[test]
fn a_filled_market_order_is_proven_by_its_fill() {
    let (mut e, mut timers) = ready_testnet();
    let market = json!({"symbol":"ETH","type":"market","side":"buy","amount":0.2});
    let (out, id) = acknowledged(&mut e, &mut timers, market);
    let proof = find(&out, "/api/v1/accountOrders?").unwrap();
    reply(&mut e, &proof, 200, &rows(&id, "filled", "0.2"));
    let out = drain(&mut e, &mut timers);
    assert_eq!(terminal(&out), Some(Ok(format!("[\"{id}\"]"))), "{out:?}");
}

#[test]
fn an_order_the_venue_cancels_for_margin_fails_rejected_with_the_reason() {
    for (status, reason) in [
        ("canceled-margin-not-allowed", "not enough margin"),
        ("canceled-reduce-only", "would not reduce a position"),
        ("canceled-not-enough-liquidity", "not enough liquidity"),
    ] {
        let (mut e, mut timers) = ready_testnet();
        let (out, id) = acknowledged(&mut e, &mut timers, limit());
        assert!(
            e.store().order(&id).is_some(),
            "optimistic row while proving"
        );
        let proof = find(&out, "/api/v1/accountOrders?").unwrap();
        reply(&mut e, &proof, 200, &rows(&id, status, "0"));
        let out = drain(&mut e, &mut timers);
        let Some(Err(error)) = terminal(&out) else {
            panic!("{status}: a refused placement fails: {out:?}");
        };
        assert_eq!(error.outcome, Some(Outcome::Rejected), "{error:?}");
        assert!(error.message.contains(reason), "{error:?}");
        assert_eq!(error.venue_message.as_deref(), Some(status));
        assert!(
            e.store().order(&id).is_none(),
            "the refused row is withdrawn"
        );
        assert!(find(&out, "sendTx").is_none(), "nothing is resent");
    }
}

#[test]
fn a_post_only_refusal_keeps_its_words_and_ends_with_the_engine_reason() {
    use safe_cex_engine::error::POST_ONLY_REFUSED;
    let (mut e, mut timers) = ready_testnet();
    let (out, id) = acknowledged(&mut e, &mut timers, limit());
    let proof = find(&out, "/api/v1/accountOrders?").unwrap();
    reply(&mut e, &proof, 200, &rows(&id, "canceled-post-only", "0"));
    let out = drain(&mut e, &mut timers);
    let Some(Err(error)) = terminal(&out) else {
        panic!("a refused placement fails: {out:?}");
    };
    assert_eq!(
        error.message,
        format!(
            "Lighter did not place the order: the post-only order would have crossed the book: \
             {POST_ONLY_REFUSED}"
        )
    );
    assert_eq!(error.kind, Some(safe_cex_engine::ErrorKind::Rejected));
    assert_eq!(error.outcome, Some(Outcome::Rejected));
    assert_eq!(error.venue_message.as_deref(), Some("canceled-post-only"));
    assert_eq!(
        error.cause_code,
        Some(safe_cex_engine::ErrorCause::PostOnlyWouldTake)
    );
}

#[test]
fn a_reduce_only_refusal_reads_as_the_engine_reason() {
    use safe_cex_engine::error::REDUCE_ONLY_REFUSED;
    let (mut e, mut timers) = ready_testnet();
    let (out, id) = acknowledged(&mut e, &mut timers, limit());
    let proof = find(&out, "/api/v1/accountOrders?").unwrap();
    reply(&mut e, &proof, 200, &rows(&id, "canceled-reduce-only", "0"));
    let out = drain(&mut e, &mut timers);
    let Some(Err(error)) = terminal(&out) else {
        panic!("a refused placement fails: {out:?}");
    };
    assert_eq!(error.message, REDUCE_ONLY_REFUSED);
    assert_eq!(error.kind, Some(safe_cex_engine::ErrorKind::Rejected));
    assert_eq!(error.outcome, Some(Outcome::Rejected));
    assert_eq!(error.venue_message.as_deref(), Some("canceled-reduce-only"));
}

#[test]
fn a_failed_transaction_with_no_order_fails_rejected_with_its_text() {
    let (mut e, mut timers) = ready_testnet();
    let (out, id) = acknowledged(&mut e, &mut timers, limit());
    let proof = find(&out, "/api/v1/accountOrders?").unwrap();
    reply(&mut e, &proof, 200, r#"{"code":200,"orders":[]}"#);
    let out = drain(&mut e, &mut timers);
    let tx = find(&out, "/api/v1/tx?by=hash&value=0xplaced").expect("tx status read");
    assert!(terminal(&out).is_none());
    reply(
        &mut e,
        &tx,
        200,
        r#"{"code":200,"hash":"0xplaced","status":0,"event_info":"{\"ae\":\"not enough margin to place order\"}"}"#,
    );
    let out = drain(&mut e, &mut timers);
    let Some(Err(error)) = terminal(&out) else {
        panic!("a failed transaction fails the placement: {out:?}");
    };
    assert_eq!(error.outcome, Some(Outcome::Rejected), "{error:?}");
    assert!(
        error.message.contains("not enough margin to place order"),
        "{error:?}"
    );
    assert!(e.store().order(&id).is_none());
}

#[test]
fn an_unproven_placement_polls_then_reports_unknown_never_ok() {
    let (mut e, mut timers) = ready_testnet();
    let (mut out, id) = acknowledged(&mut e, &mut timers, limit());
    let (mut at, mut proofs) = (NOW, 0);
    // The row never appears and the transaction stays pending.
    loop {
        if let Some(result) = terminal(&out) {
            let Err(error) = result else {
                panic!("an unproven placement is never ok: {result:?}");
            };
            assert_eq!(error.outcome, Some(Outcome::Unknown), "{error:?}");
            assert!(error.message.contains(ENGINE_UNKNOWN_TEXT), "{error:?}");
            assert!(error.message.contains(&id), "{error:?}");
            assert!(
                (NOW + 9_999.0..NOW + 10_500.0).contains(&at),
                "bounded wait: {at}"
            );
            assert!((3..=8).contains(&proofs), "bounded polling: {proofs}");
            return;
        }
        let reads: Vec<HttpRequest> = out
            .iter()
            .filter_map(|a| match a {
                Action::Http(r) => Some(r.clone()),
                _ => None,
            })
            .collect();
        for read in &reads {
            if read.url.contains("/api/v1/accountOrders?") {
                proofs += 1;
                assert_eq!(proof_ids(read), std::slice::from_ref(&id));
                reply_at(&mut e, at, read, 200, r#"{"code":200,"orders":[]}"#);
            } else if read.url.contains("/api/v1/tx?") {
                reply_at(&mut e, at, read, 200, r#"{"code":200,"status":1}"#);
            }
        }
        out = drain_at(&mut e, &mut timers, at);
        if terminal(&out).is_some() || out.iter().any(|a| matches!(a, Action::Http(_))) {
            continue;
        }
        let (timer, when) = timers
            .iter()
            .copied()
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .expect("a pending proof keeps a timer");
        assert!(when < NOW + 15_000.0, "the proof bound never expired");
        timers.retain(|(t, _)| *t != timer);
        at = when;
        e.handle(at, Event::TimerFired { timer });
        out = drain_at(&mut e, &mut timers, at);
    }
}

#[test]
fn a_late_row_after_a_miss_still_proves_the_placement() {
    let (mut e, mut timers) = ready_testnet();
    let (out, id) = acknowledged(&mut e, &mut timers, limit());
    let proof = find(&out, "/api/v1/accountOrders?").unwrap();
    reply(&mut e, &proof, 200, r#"{"code":200,"orders":[]}"#);
    let out = drain(&mut e, &mut timers);
    let tx = find(&out, "/api/v1/tx?").unwrap();
    reply(
        &mut e,
        &tx,
        200,
        r#"{"code":21500,"message":"transaction not found"}"#,
    );
    let out = advance(&mut e, &mut timers, NOW + 300.0);
    let proof = find(&out, "/api/v1/accountOrders?").expect("a backed-off second read");
    reply_at(&mut e, NOW + 300.0, &proof, 200, &rows(&id, "open", "0"));
    let out = drain_at(&mut e, &mut timers, NOW + 300.0);
    assert_eq!(terminal(&out), Some(Ok(format!("[\"{id}\"]"))), "{out:?}");
}

/// Review of AGT-45: only exact statuses resolve a proof. In-progress, an
/// unlisted cancellation and a non-trigger `pending` wait for a later read.
#[test]
fn unproven_statuses_keep_polling_instead_of_succeeding() {
    for status in [
        "in-progress",
        "pending",
        "canceled-some-new-reason",
        "rejected",
    ] {
        let (mut e, mut timers) = ready_testnet();
        let (out, id) = acknowledged(&mut e, &mut timers, limit());
        let proof = find(&out, "/api/v1/accountOrders?").unwrap();
        reply(&mut e, &proof, 200, &rows(&id, status, "0"));
        let out = advance(&mut e, &mut timers, NOW + 300.0);
        assert_eq!(terminal(&out), None, "{status} proves nothing: {out:?}");
        assert!(
            find(&out, "/api/v1/accountOrders?").is_some(),
            "{status}: a later read follows: {out:?}"
        );
    }
}

#[test]
fn an_unfilled_market_order_that_ended_is_refused_but_a_resting_cancel_is_placed() {
    let market = json!({"symbol":"ETH","type":"market","side":"buy","amount":0.2});
    for status in ["canceled", "canceled-expired"] {
        let (mut e, mut timers) = ready_testnet();
        let (out, id) = acknowledged(&mut e, &mut timers, market.clone());
        let proof = find(&out, "/api/v1/accountOrders?").unwrap();
        reply(&mut e, &proof, 200, &rows(&id, status, "0"));
        let out = drain(&mut e, &mut timers);
        let Some(Err(error)) = terminal(&out) else {
            panic!("{status}: an unfilled market order had no effect: {out:?}");
        };
        assert_eq!(error.outcome, Some(Outcome::Rejected), "{error:?}");
        assert!(error.message.contains("without filling"), "{error:?}");
    }
    let (mut e, mut timers) = ready_testnet();
    let (out, id) = acknowledged(&mut e, &mut timers, limit());
    let proof = find(&out, "/api/v1/accountOrders?").unwrap();
    reply(&mut e, &proof, 200, &rows(&id, "canceled", "0"));
    let out = drain(&mut e, &mut timers);
    assert_eq!(terminal(&out), Some(Ok(format!("[\"{id}\"]"))), "{out:?}");
}

#[test]
fn an_untriggered_stop_is_proven_by_its_pending_row() {
    let (mut e, mut timers) = ready_testnet();
    let stop = json!({"symbol":"ETH","type":"stop_market","side":"sell","amount":0.2,"price":80});
    let (out, id) = acknowledged(&mut e, &mut timers, stop);
    let proof = find(&out, "/api/v1/accountOrders?").unwrap();
    reply(&mut e, &proof, 200, &rows(&id, "pending", "0"));
    let out = drain(&mut e, &mut timers);
    assert_eq!(terminal(&out), Some(Ok(format!("[\"{id}\"]"))), "{out:?}");
}

#[test]
fn a_failed_placement_transaction_resyncs_the_nonce_for_the_next_write() {
    // AGT-77: a failed tx may not consume its nonce, so the next write refetches it.
    let (mut e, mut timers) = ready_testnet();
    let (out, _) = acknowledged(&mut e, &mut timers, limit());
    let proof = find(&out, "/api/v1/accountOrders?").unwrap();
    reply(&mut e, &proof, 200, r#"{"code":200,"orders":[]}"#);
    let out = drain(&mut e, &mut timers);
    let tx = find(&out, "/api/v1/tx?by=hash&value=0xplaced").expect("tx status read");
    reply(
        &mut e,
        &tx,
        200,
        r#"{"code":200,"status":0,"event_info":"{\"ae\":\"not enough margin\"}"}"#,
    );
    let out = drain(&mut e, &mut timers);
    assert!(matches!(terminal(&out), Some(Err(_))), "{out:?}");
    let order: PlaceOrderOpts = serde_json::from_value(limit()).unwrap();
    e.handle(
        NOW,
        Event::Command(Command::PlaceOrders {
            command: 9,
            orders: vec![order],
        }),
    );
    let out = drain(&mut e, &mut timers);
    assert!(find(&out, "sendTx").is_none(), "{out:?}");
    assert!(find(&out, "nextNonce").is_some(), "{out:?}");
}

fn stop() -> Value {
    json!({"symbol":"ETH","type":"stop_market","side":"sell","amount":0.2,"price":80})
}
/// Lighter's answer for a transaction that ran but could not carry out its order.
fn undone(code: u64, message: &str) -> String {
    let ae = json!({"code":code,"message":message}).to_string();
    let event_info = json!({"ms":1,"m":1,"ae":ae}).to_string();
    json!({"code":200,"hash":"0xplaced","status":2,"event_info":event_info}).to_string()
}
/// The transaction read that follows an empty first `accountOrders` read.
fn no_row(e: &mut Engine<Lighter>, timers: &mut Timers, out: &[Action]) -> HttpRequest {
    let proof = find(out, "/api/v1/accountOrders?").unwrap();
    reply(e, &proof, 200, r#"{"code":200,"orders":[]}"#);
    let out = drain(e, timers);
    find(&out, "/api/v1/tx?by=hash&value=0xplaced").expect("tx status read")
}

/// TEALSTREET-NEXT-FGM: recorded live for a stop with no position to close.
#[test]
fn a_stop_with_nothing_to_close_is_refused_at_once_with_the_reason() {
    use safe_cex_engine::error::REDUCE_ONLY_REFUSED;
    let (mut e, mut timers) = ready_testnet();
    let (out, id) = acknowledged(&mut e, &mut timers, stop());
    let tx = no_row(&mut e, &mut timers, &out);
    let native = "invalid reduce only direction";
    reply(&mut e, &tx, 200, &undone(21738, native));
    let out = drain(&mut e, &mut timers);
    let Some(Err(error)) = terminal(&out) else {
        panic!("a dropped stop fails: {out:?}");
    };
    assert_eq!(error.message, REDUCE_ONLY_REFUSED);
    assert_eq!(error.outcome, Some(Outcome::Rejected), "{error:?}");
    assert_eq!(error.venue_message.as_deref(), Some(native));
    assert_eq!(
        error.cause_code,
        Some(safe_cex_engine::ErrorCause::ReduceOnlyNoPosition)
    );
    assert!(e.store().order(&id).is_none(), "its row is withdrawn");
    assert!(find(&out, "sendTx").is_none(), "nothing is resent");

    // The transaction ran, so it used its nonce: the next write needs no fresh one.
    let order: PlaceOrderOpts = serde_json::from_value(limit()).unwrap();
    e.handle(
        NOW,
        Event::Command(Command::PlaceOrders {
            command: 9,
            orders: vec![order],
        }),
    );
    let out = drain(&mut e, &mut timers);
    assert!(find(&out, "nextNonce").is_none(), "{out:?}");
    assert!(find(&out, "sendTx").is_some(), "{out:?}");
}

#[test]
fn an_order_its_transaction_could_not_place_is_refused_in_the_venue_words() {
    let (mut e, mut timers) = ready_testnet();
    let (out, _) = acknowledged(&mut e, &mut timers, limit());
    let tx = no_row(&mut e, &mut timers, &out);
    reply(&mut e, &tx, 200, &undone(29999, "a rule of the venue"));
    let out = drain(&mut e, &mut timers);
    let Some(Err(error)) = terminal(&out) else {
        panic!("a dropped order fails: {out:?}");
    };
    assert_eq!(
        error.message,
        "Lighter did not place the order: a rule of the venue"
    );
    assert_eq!(error.outcome, Some(Outcome::Rejected), "{error:?}");
}

#[test]
fn an_executed_transaction_without_a_reason_decides_nothing() {
    for event_info in [r#"{\"ae\":\"\"}"#, r#"{\"ae\":\"{}\"}"#, "", "{}"] {
        let (mut e, mut timers) = ready_testnet();
        let (out, _) = acknowledged(&mut e, &mut timers, stop());
        let tx = no_row(&mut e, &mut timers, &out);
        let body = format!(r#"{{"code":200,"status":2,"event_info":"{event_info}"}}"#);
        reply(&mut e, &tx, 200, &body);
        let out = advance(&mut e, &mut timers, NOW + 300.0);
        assert_eq!(terminal(&out), None, "{event_info}: {out:?}");
        assert!(
            find(&out, "/api/v1/accountOrders?").is_some(),
            "{event_info}: a later read follows: {out:?}"
        );
    }
}

/// The account's own stream names the order while the reads that would prove it are refused.
#[test]
fn a_stop_the_account_lists_is_placed_even_when_its_reads_fail() {
    for (order, placed) in [(stop(), true), (limit(), false)] {
        let mut opts = options();
        opts.testnet = true;
        let (mut e, socket, mut timers) = ready_tracked(opts);
        let (out, id) = acknowledged(&mut e, &mut timers, order);
        let (kind, status, trigger) = if placed {
            ("stop-loss", "pending", "80")
        } else {
            ("limit", "open", "0")
        };
        message(
            &mut e,
            socket,
            NOW,
            &json!({"type":"update/account_all_orders","channel":"account_all_orders:718895",
                "orders":{"1":[{"order_index":77,"client_order_index":id.parse::<u64>().unwrap(),
                    "market_index":1,"type":kind,"status":status,"is_ask":placed,
                    "reduce_only":placed,"trigger_price":trigger,"price":"80",
                    "time_in_force":"good-till-time","initial_base_amount":"0.2",
                    "remaining_base_amount":"0.2","filled_base_amount":"0"}]}})
            .to_string(),
        );
        drain(&mut e, &mut timers);
        assert!(e.store().order("77").is_some(), "the stream lists it");
        let proof = find(&out, "/api/v1/accountOrders?").unwrap();
        reply(&mut e, &proof, 429, "<html>Too many requests</html>");
        let out = drain(&mut e, &mut timers);
        // A listed limit order can still be refused, so it waits for a read.
        let expected = placed.then(|| Ok(format!("[\"{id}\"]")));
        assert_eq!(terminal(&out), expected, "{out:?}");
        assert!(find(&out, "sendTx").is_none(), "nothing is resent");
    }
}
