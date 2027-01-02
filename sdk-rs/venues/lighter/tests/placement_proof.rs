//! AGT-45: a sendTx acknowledgement is the sequencer's queueing, not the order.
//! Placement results follow the venue's own order state or failed transaction.
mod support;
use safe_cex_engine::model::*;
use safe_cex_engine::{
    Action, Command, Engine, ErrorKind, Event, HttpRequest, Notice, Outcome, VenueError,
};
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

/// Three limits in one batch, acknowledged; returns the first proof read and their client indexes.
fn acknowledged_ladder(e: &mut Engine<Lighter>, timers: &mut Timers) -> (HttpRequest, Vec<String>) {
    let order: PlaceOrderOpts = serde_json::from_value(limit()).unwrap();
    e.handle(
        NOW,
        Event::Command(Command::PlaceOrders {
            command: 7,
            orders: vec![order; 3],
        }),
    );
    let out = drain(e, timers);
    let nonce = find(&out, "nextNonce").expect("nonce read");
    reply(e, &nonce, 200, r#"{"code":200,"nonce":10}"#);
    let out = drain(e, timers);
    let send = find(&out, "sendTxBatch").expect("one batch");
    reply(
        e,
        &send,
        200,
        r#"{"code":200,"tx_hash":["0xa","0xb","0xc"]}"#,
    );
    let out = drain(e, timers);
    let proof = find(&out, "/api/v1/accountOrders?").expect("immediate proof read");
    let ids = proof_ids(&proof);
    assert_eq!(ids.len(), 3, "{}", proof.url);
    (proof, ids)
}
fn ladder_rows(rows: &[(&String, &str)]) -> String {
    let rows: Vec<Value> = rows
        .iter()
        .map(|(id, status)| {
            json!({"client_order_index": id.parse::<u64>().unwrap(), "market_index":1,
                "status":status, "filled_base_amount":"0"})
        })
        .collect();
    json!({"code":200,"orders":rows}).to_string()
}

/// TEALSTREET-NEXT-FGM: every order's fate was known, yet the ladder ended "couldn't confirm".
#[test]
fn a_partly_refused_ladder_is_a_known_partial_result() {
    let (mut e, mut timers) = ready_testnet();
    let (proof, ids) = acknowledged_ladder(&mut e, &mut timers);
    let rows = ladder_rows(&[
        (&ids[0], "open"),
        (&ids[1], "canceled-margin-not-allowed"),
        (&ids[2], "canceled-margin-not-allowed"),
    ]);
    reply(&mut e, &proof, 200, &rows);
    let out = drain(&mut e, &mut timers);
    let Some(Err(error)) = terminal(&out) else {
        panic!("a partly refused ladder fails: {out:?}");
    };
    assert!(
        error
            .message
            .starts_with("Lighter placed 1 of 3 orders and refused 2: "),
        "{error:?}"
    );
    assert_eq!(
        error.message.matches("not enough margin").count(),
        1,
        "{error:?}"
    );
    assert!(!error.message.contains(ENGINE_UNKNOWN_TEXT), "{error:?}");
    assert_eq!(error.outcome, None, "known, but not effects-free");
    assert_eq!(error.kind, Some(ErrorKind::InsufficientBalance));
    assert_eq!(error.partial.as_ref().unwrap().order_ids, [ids[0].as_str()]);
    assert!(e.store().order(&ids[0]).is_some(), "the placed row stays");
    for id in &ids[1..] {
        assert!(e.store().order(id).is_none(), "the refused rows go");
    }
    assert!(find(&out, "sendTx").is_none(), "nothing is resent");
}

/// A ladder whose first order rests; each later one is refused by its row's status, by its
/// failed transaction's `event_info`, or by the error of a transaction that ran.
fn ladder_refused_by(second: Refusal, third: Refusal) -> VenueError {
    let (mut e, mut timers) = ready_testnet();
    let (proof, ids) = acknowledged_ladder(&mut e, &mut timers);
    let refusals = [("0xb", second), ("0xc", third)];
    let mut listed = vec![(&ids[0], "open")];
    for (id, (_, refusal)) in ids[1..].iter().zip(&refusals) {
        if let Refusal::Row(status) = refusal {
            listed.push((id, *status));
        }
    }
    let listed = ladder_rows(&listed);
    let (mut reads, mut at) = (vec![proof], NOW);
    loop {
        for read in &reads {
            if read.url.contains("/api/v1/accountOrders?") {
                reply_at(&mut e, at, read, 200, &listed);
                continue;
            }
            if !read.url.contains("/api/v1/tx?") {
                continue;
            }
            let answer = refusals.iter().find_map(|(hash, refusal)| match refusal {
                _ if !read.url.ends_with(hash) => None,
                Refusal::Tx(info) => {
                    Some(json!({"code":200,"status":0,"event_info":info}).to_string())
                }
                Refusal::Ran(code, words) => Some(undone(*code, words)),
                Refusal::Row(_) => None,
            });
            let answer = answer.unwrap_or_else(|| panic!("unexpected read: {}", read.url));
            reply_at(&mut e, at, read, 200, &answer);
        }
        let out = drain_at(&mut e, &mut timers, at);
        if let Some(result) = terminal(&out) {
            return result.expect_err("a partly refused ladder fails");
        }
        reads = out
            .into_iter()
            .filter_map(|action| match action {
                Action::Http(read) => Some(read),
                _ => None,
            })
            .collect();
        if reads.is_empty() {
            let (timer, when) = timers
                .iter()
                .copied()
                .min_by(|a, b| a.1.total_cmp(&b.1))
                .expect("a pending proof keeps a timer");
            assert!(when < NOW + 10_000.0, "the ladder was never decided");
            timers.retain(|(t, _)| *t != timer);
            at = when;
            e.handle(at, Event::TimerFired { timer });
            for action in drain_at(&mut e, &mut timers, at) {
                if let Action::Http(read) = action {
                    reads.push(read);
                }
            }
        }
    }
}
enum Refusal {
    Row(&'static str),
    Tx(&'static str),
    Ran(u64, &'static str),
}

/// The kind says margin only when it explains every refused order, a later nonce failure included.
#[test]
fn a_partly_refused_ladder_is_short_of_margin_only_when_every_refusal_is() {
    use Refusal::{Ran, Row, Tx};
    const MARGIN: &str = r#"{"code":21739,"message":"not enough margin to create the order"}"#;
    const NONCE: &str = r#"{"code":21104,"message":"invalid nonce"}"#;
    let status = "canceled-margin-not-allowed";
    for (second, third, short) in [
        (Tx(MARGIN), Tx(NONCE), true),
        (
            Tx("not enough margin to create the order"),
            Tx("invalid nonce"),
            true,
        ),
        (Tx(MARGIN), Row(status), true),
        (Ran(21739, "not enough margin"), Row(status), true),
        // It ran, so it used its nonce and explains no nonce failure.
        (Ran(21739, "not enough margin"), Tx(NONCE), false),
        // Nothing shows the nonce failure came from margin.
        (Tx(NONCE), Tx(MARGIN), false),
        (Row(status), Tx(NONCE), false),
        (Tx(NONCE), Tx(NONCE), false),
        (Tx(MARGIN), Row("canceled-too-much-slippage"), false),
        (
            Tx(MARGIN),
            Tx(r#"{"code":21000,"message":"not enough margin tier"}"#),
            false,
        ),
    ] {
        let case = format!("{} then {}", second.words(), third.words());
        let error = ladder_refused_by(second, third);
        let kind = if short {
            ErrorKind::InsufficientBalance
        } else {
            ErrorKind::Rejected
        };
        assert_eq!(error.kind, Some(kind), "{case}: {error:?}");
        assert_eq!(error.outcome, None, "{case}");
        assert_eq!(error.partial.as_ref().unwrap().order_ids.len(), 1, "{case}");
    }
}
impl Refusal {
    fn words(&self) -> &'static str {
        match self {
            Self::Row(words) | Self::Tx(words) | Self::Ran(_, words) => words,
        }
    }
}

#[test]
fn a_ladder_with_an_undecided_order_is_not_a_known_partial_result() {
    let (mut e, mut timers) = ready_testnet();
    let (proof, ids) = acknowledged_ladder(&mut e, &mut timers);
    let rows = ladder_rows(&[
        (&ids[0], "open"),
        (&ids[1], "canceled-margin-not-allowed"),
        (&ids[2], "in-progress"),
    ]);
    reply(&mut e, &proof, 200, &rows);
    let out = drain(&mut e, &mut timers);
    assert_eq!(terminal(&out), None, "one order is still open: {out:?}");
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
    let event_info =
        json!({"ms":1,"m":1,"t":{"p":0,"s":0},"to":{"i":0,"st":0},"ae":ae}).to_string();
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

fn market() -> Value {
    json!({"symbol":"ETH","type":"market","side":"buy","amount":0.2})
}
fn ioc() -> Value {
    json!({"symbol":"ETH","type":"limit","side":"buy","amount":0.2,"price":90,
        "timeInForce":"ImmediateOrCancel"})
}
/// An order whose transaction ran with an error, up to the read that starts after it.
fn errored(order: Value, code: u64) -> (Engine<Lighter>, Timers, String, HttpRequest) {
    let (mut e, mut timers) = ready_testnet();
    let (out, id) = acknowledged(&mut e, &mut timers, order);
    let tx = no_row(&mut e, &mut timers, &out);
    reply(&mut e, &tx, 200, &undone(code, "a rule of the venue"));
    let out = drain(&mut e, &mut timers);
    assert_eq!(
        terminal(&out),
        None,
        "{code} alone refuses nothing: {out:?}"
    );
    let out = advance(&mut e, &mut timers, NOW + 300.0);
    let read = find(&out, "/api/v1/accountOrders?").expect("a read after the transaction");
    assert_eq!(proof_ids(&read), std::slice::from_ref(&id));
    (e, timers, id, read)
}

/// Lighter can fill part of an order and then report an error for the rest.
#[test]
fn a_partly_filled_order_is_never_refused_for_its_transaction_error() {
    for order in [market(), ioc()] {
        for code in [29999, 21738] {
            for status in ["canceled", "canceled-too-much-slippage"] {
                let (mut e, mut timers, id, read) = errored(order.clone(), code);
                reply_at(&mut e, NOW + 300.0, &read, 200, &rows(&id, status, "0.1"));
                let out = drain_at(&mut e, &mut timers, NOW + 300.0);
                let placed = Some(Ok(format!("[\"{id}\"]")));
                assert_eq!(terminal(&out), placed, "{order} {code} {status}: {out:?}");
            }
        }
    }
}

/// Answer every order read with `orders` and every transaction read with `tx` until it ends.
fn ends_with(order: Value, orders: (u16, &str), tx: &str) -> Result<String, VenueError> {
    let (mut e, mut timers) = ready_testnet();
    let (mut out, _) = acknowledged(&mut e, &mut timers, order);
    let mut at = NOW;
    loop {
        if let Some(result) = terminal(&out) {
            return result;
        }
        let reads: Vec<HttpRequest> = out
            .iter()
            .filter_map(|a| match a {
                Action::Http(r) if r.url.contains("/api/v1/tx?") => Some(r.clone()),
                Action::Http(r) if r.url.contains("/api/v1/accountOrders?") => Some(r.clone()),
                _ => None,
            })
            .collect();
        for read in &reads {
            if read.url.contains("/api/v1/tx?") {
                reply_at(&mut e, at, read, 200, tx);
            } else {
                reply_at(&mut e, at, read, orders.0, orders.1);
            }
        }
        if reads.is_empty() {
            let (timer, when) = timers
                .iter()
                .copied()
                .min_by(|a, b| a.1.total_cmp(&b.1))
                .expect("a pending proof keeps a timer");
            assert!(when < NOW + 15_000.0, "the proof bound never expired");
            timers.retain(|(t, _)| *t != timer);
            at = when;
            e.handle(at, Event::TimerFired { timer });
        }
        out = drain_at(&mut e, &mut timers, at);
    }
}
const NO_ORDERS: &str = r#"{"code":200,"orders":[]}"#;

/// Only `to.i` and `t.s`, both there and both zero, say that a transaction made nothing.
#[test]
fn a_transaction_that_does_not_say_it_made_nothing_is_never_refused() {
    let ae = |code: u64| json!({"code":code,"message":"a rule of the venue"}).to_string();
    let zero = [json!({"i":0}), json!({"s":0})];
    let unproven = [
        json!({}),
        json!({"to":null,"t":null}),
        json!({"to":{},"t":{}}),
        json!({"to":zero[0]}),
        json!({"t":zero[1]}),
        json!({"to":zero[0],"t":{"p":0}}),
        json!({"to":{"st":0},"t":zero[1]}),
        json!({"to":zero[0],"t":[]}),
        json!({"to":zero[0],"t":[{"s":0}]}),
        json!({"to":zero[0],"t":{"s":"0.1"}}),
        json!({"to":zero[0],"t":{"s":null}}),
        json!({"to":{"i":-1},"t":zero[1]}),
        json!({"to":{"i":77},"t":zero[1]}),
        json!({"to":zero[0],"t":{"s":20}}),
    ];
    for (order, code) in [(market(), 29999), (ioc(), 29999), (stop(), 21738)] {
        for info in &unproven {
            let mut info = info.clone();
            info["ae"] = json!(ae(code));
            let tx = json!({"code":200,"status":2,"event_info":info.to_string()}).to_string();
            let error = ends_with(order.clone(), (200, NO_ORDERS), &tx)
                .expect_err("nothing proved the order");
            assert_eq!(error.outcome, Some(Outcome::Unknown), "{info}: {error:?}");
        }
        for zeros in [json!([0, 0]), json!(["0", "0"])] {
            let info = json!({"to":{"i":zeros[0]},"t":{"s":zeros[1]},"ae":ae(code)});
            let tx = json!({"code":200,"status":2,"event_info":info.to_string()}).to_string();
            let error = ends_with(order.clone(), (200, NO_ORDERS), &tx).expect_err("refused");
            assert_eq!(error.outcome, Some(Outcome::Rejected), "{info}: {error:?}");
        }
    }
}

/// An order read shows that an order is missing only with a list whose every row says whose it is.
#[test]
fn an_unreadable_order_read_never_shows_an_order_missing() {
    for orders in [
        (429, "<html>Too many requests</html>"),
        (200, r#"{"code":200}"#),
        (200, r#"{"code":200,"orders":null}"#),
        (
            200,
            r#"{"code":200,"orders":[{"status":"filled","filled_base_amount":"0.2"}]}"#,
        ),
        (200, r#"{"code":21500,"orders":[]}"#),
    ] {
        let tx = undone(29999, "a rule of the venue");
        let error = ends_with(market(), orders, &tx).expect_err("nothing proved the order");
        assert_eq!(
            error.outcome,
            Some(Outcome::Unknown),
            "{orders:?}: {error:?}"
        );
    }
}

/// A row that ended without saying how much filled may have filled in part.
#[test]
fn an_ended_order_without_a_readable_fill_is_not_refused() {
    for status in ["canceled", "canceled-too-much-slippage"] {
        for fill in [
            None,
            Some(json!(null)),
            Some(json!("")),
            Some(json!("none")),
        ] {
            let (mut e, mut timers) = ready_testnet();
            let (out, id) = acknowledged(&mut e, &mut timers, market());
            let mut row = json!({"client_order_index":id.parse::<u64>().unwrap(),"status":status});
            if let Some(fill) = &fill {
                row["filled_base_amount"] = fill.clone();
            }
            let proof = find(&out, "/api/v1/accountOrders?").unwrap();
            let body = json!({"code":200,"orders":[row]}).to_string();
            reply(&mut e, &proof, 200, &body);
            let out = advance(&mut e, &mut timers, NOW + 300.0);
            assert_eq!(terminal(&out), None, "{status} {fill:?}: {out:?}");
        }
    }
}

#[test]
fn an_order_still_missing_after_its_transaction_error_is_refused_in_the_venue_words() {
    for order in [limit(), market(), stop()] {
        let (mut e, mut timers, id, read) = errored(order, 29999);
        reply_at(
            &mut e,
            NOW + 300.0,
            &read,
            200,
            r#"{"code":200,"orders":[]}"#,
        );
        let out = drain_at(&mut e, &mut timers, NOW + 300.0);
        let Some(Err(error)) = terminal(&out) else {
            panic!("a dropped order fails: {out:?}");
        };
        assert_eq!(
            error.message,
            "Lighter did not place the order: a rule of the venue"
        );
        assert_eq!(error.outcome, Some(Outcome::Rejected), "{error:?}");
        assert!(e.store().order(&id).is_none(), "its row is withdrawn");
    }
}

/// Lighter gives one answer for no position and for a position on the other side.
#[test]
fn only_an_account_without_a_position_is_told_it_has_none() {
    use safe_cex_engine::ErrorCause::ReduceOnlyNoPosition;
    for (size, cause) in [("0", Some(ReduceOnlyNoPosition)), ("2", None)] {
        let mut opts = options();
        opts.testnet = true;
        let (mut e, socket, mut timers) = ready_tracked(opts);
        message(
            &mut e,
            socket,
            NOW,
            &json!({"type":"update/account_all","channel":"account_all:718895",
                "positions":{"1":{"market_id":1,"position":size,"sign":-1,"avg_entry_price":"100"}}})
            .to_string(),
        );
        drain(&mut e, &mut timers);
        let held = e.store().positions().iter().any(|p| p.contracts > 0.0);
        assert_eq!(held, cause.is_none(), "the account holds {size}");
        let (out, _) = acknowledged(&mut e, &mut timers, stop());
        let tx = no_row(&mut e, &mut timers, &out);
        reply(
            &mut e,
            &tx,
            200,
            &undone(21738, "invalid reduce only direction"),
        );
        let out = drain(&mut e, &mut timers);
        let Some(Err(error)) = terminal(&out) else {
            panic!("a dropped stop fails: {out:?}");
        };
        assert_eq!(error.cause_code, cause, "{size}: {error:?}");
        assert_eq!(error.message, safe_cex_engine::error::REDUCE_ONLY_REFUSED);
    }
}

#[test]
fn a_transaction_error_that_starts_with_cancel_keeps_its_words() {
    let (mut e, mut timers) = ready_testnet();
    let (out, _) = acknowledged(&mut e, &mut timers, market());
    let tx = no_row(&mut e, &mut timers, &out);
    reply(&mut e, &tx, 200, &undone(29999, "cancel only mode"));
    let out = advance(&mut e, &mut timers, NOW + 300.0);
    let read = find(&out, "/api/v1/accountOrders?").expect("a read after the transaction");
    reply_at(
        &mut e,
        NOW + 300.0,
        &read,
        200,
        r#"{"code":200,"orders":[]}"#,
    );
    let out = drain_at(&mut e, &mut timers, NOW + 300.0);
    let Some(Err(error)) = terminal(&out) else {
        panic!("a dropped order fails: {out:?}");
    };
    assert_eq!(
        error.message,
        "Lighter did not place the order: cancel only mode"
    );
}

/// A slow read is joined by a second one, and whichever answers first proves the order.
#[test]
fn a_slow_read_still_proves_its_order() {
    for late in [true, false] {
        let (mut e, mut timers) = ready_testnet();
        let (out, id) = acknowledged(&mut e, &mut timers, limit());
        let slow = find(&out, "/api/v1/accountOrders?").unwrap();
        let out = advance(&mut e, &mut timers, NOW + 4_100.0);
        let second = find(&out, "/api/v1/accountOrders?").expect("a second read");
        assert_eq!(terminal(&out), None, "{out:?}");
        let (read, at) = if late {
            (slow, NOW + 9_500.0)
        } else {
            (second, NOW + 4_300.0)
        };
        let out = advance(&mut e, &mut timers, at - 1.0);
        assert_eq!(terminal(&out), None, "{out:?}");
        reply_at(&mut e, at, &read, 200, &rows(&id, "open", "0"));
        let out = drain_at(&mut e, &mut timers, at);
        assert_eq!(terminal(&out), Some(Ok(format!("[\"{id}\"]"))), "{out:?}");
    }
}

/// The late answer of a read sent before the transaction ran cannot say that nothing filled.
#[test]
fn a_late_answer_from_an_earlier_read_refuses_nothing() {
    let (mut e, mut timers) = ready_testnet();
    let (out, id) = acknowledged(&mut e, &mut timers, market());
    let early = find(&out, "/api/v1/accountOrders?").unwrap();
    let out = advance(&mut e, &mut timers, NOW + 4_000.0);
    let second = find(&out, "/api/v1/accountOrders?").expect("a second read");
    let at = NOW + 4_100.0;
    reply_at(&mut e, at, &second, 200, r#"{"code":200,"orders":[]}"#);
    let out = drain_at(&mut e, &mut timers, at);
    let tx = find(&out, "/api/v1/tx?by=hash").expect("tx status read");
    reply_at(&mut e, at, &tx, 200, &undone(29999, "a rule of the venue"));
    let mut out = drain_at(&mut e, &mut timers, at);
    reply_at(&mut e, at, &early, 200, r#"{"code":200,"orders":[]}"#);
    out.extend(drain_at(&mut e, &mut timers, at));
    assert_eq!(terminal(&out), None, "{out:?}");
    // The read that does start after it finds the part that filled.
    let out = advance(&mut e, &mut timers, NOW + 6_000.0);
    let read = find(&out, "/api/v1/accountOrders?").expect("a read after the transaction");
    reply_at(
        &mut e,
        NOW + 6_000.0,
        &read,
        200,
        &rows(&id, "canceled", "0.1"),
    );
    let out = drain_at(&mut e, &mut timers, NOW + 6_000.0);
    assert_eq!(terminal(&out), Some(Ok(format!("[\"{id}\"]"))), "{out:?}");
}

#[test]
fn an_executed_transaction_without_a_reason_decides_nothing() {
    for event_info in [
        r#"{\"ae\":\"\"}"#,
        r#"{\"ae\":\"{}\"}"#,
        r#"{\"ae\":\"null\"}"#,
        r#"{\"ae\":\"0\"}"#,
        "",
        "{}",
    ] {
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

/// The account's own stream lists `id` as Lighter order `native`, in the given state.
fn streamed(native: u64, id: &str, stop: bool, status: &str) -> String {
    let (kind, trigger) = if stop {
        ("stop-loss", "80")
    } else {
        ("limit", "0")
    };
    json!({"type":"update/account_all_orders","channel":"account_all_orders:718895",
        "orders":{"1":[{"order_index":native,"client_order_index":id.parse::<u64>().unwrap(),
            "market_index":1,"type":kind,"status":status,"is_ask":stop,
            "reduce_only":stop,"trigger_price":trigger,"price":"80",
            "time_in_force":"good-till-time","initial_base_amount":"0.2",
            "remaining_base_amount":"0.2","filled_base_amount":"0"}]}})
    .to_string()
}
const NO_ROWS: (u16, &str) = (200, r#"{"code":200,"orders":[]}"#);
const REFUSED_READ: (u16, &str) = (429, "<html>Too many requests</html>");

/// The account's own stream names the order while the reads that would prove it say nothing.
/// Only a stop Lighter has taken is placed: one still in progress, or a limit order, can
/// still be refused, so it waits for a read.
#[test]
fn a_stop_counts_as_placed_only_once_the_account_lists_it_as_taken() {
    for (stop_order, status, placed) in [
        (true, "pending", true),
        (true, "open", true),
        (true, "in-progress", false),
        (true, "a-new-status", false),
        (false, "open", false),
    ] {
        for (http, body) in [NO_ROWS, REFUSED_READ] {
            let mut opts = options();
            opts.testnet = true;
            let (mut e, socket, mut timers) = ready_tracked(opts);
            let order = if stop_order { stop() } else { limit() };
            let (out, id) = acknowledged(&mut e, &mut timers, order);
            let row = streamed(77, &id, stop_order, status);
            message(&mut e, socket, NOW, &row);
            drain(&mut e, &mut timers);
            assert!(e.store().order("77").is_some(), "the stream lists it");
            let proof = find(&out, "/api/v1/accountOrders?").unwrap();
            reply(&mut e, &proof, http, body);
            let out = drain(&mut e, &mut timers);
            let expected = placed.then(|| Ok(format!("[\"{id}\"]")));
            assert_eq!(terminal(&out), expected, "{status} {http}: {out:?}");
            assert!(find(&out, "sendTx").is_none(), "nothing is resent");
            assert!(
                !placed || find(&out, "/api/v1/tx?by=hash").is_none(),
                "no further read"
            );
        }
    }
}

/// An in-progress stop is placed by the read that follows its next stream row.
#[test]
fn a_stop_in_progress_is_placed_once_lighter_lists_it_as_pending() {
    let mut opts = options();
    opts.testnet = true;
    let (mut e, socket, mut timers) = ready_tracked(opts);
    let (out, id) = acknowledged(&mut e, &mut timers, stop());
    message(&mut e, socket, NOW, &streamed(77, &id, true, "in-progress"));
    let proof = find(&out, "/api/v1/accountOrders?").unwrap();
    reply(&mut e, &proof, REFUSED_READ.0, REFUSED_READ.1);
    let out = advance(&mut e, &mut timers, NOW + 300.0);
    assert_eq!(terminal(&out), None, "{out:?}");
    let next = find(&out, "/api/v1/accountOrders?").expect("a later read");
    let row = streamed(77, &id, true, "pending");
    message(&mut e, socket, NOW + 300.0, &row);
    reply_at(&mut e, NOW + 300.0, &next, REFUSED_READ.0, REFUSED_READ.1);
    let out = drain_at(&mut e, &mut timers, NOW + 300.0);
    assert_eq!(terminal(&out), Some(Ok(format!("[\"{id}\"]"))), "{out:?}");
}

/// Lighter's own order numbers and ours can overlap.
#[test]
fn a_listed_stop_whose_native_number_equals_ours_is_placed() {
    let mut opts = options();
    opts.testnet = true;
    let (mut e, socket, mut timers) = ready_tracked(opts);
    let (out, id) = acknowledged(&mut e, &mut timers, stop());
    let proof = find(&out, "/api/v1/accountOrders?").unwrap();
    // Our own row for the stop, before Lighter lists it, proves nothing.
    assert!(e.store().order(&id).is_some());
    reply(&mut e, &proof, REFUSED_READ.0, REFUSED_READ.1);
    let out = advance(&mut e, &mut timers, NOW + 300.0);
    assert_eq!(terminal(&out), None, "{out:?}");
    let next = find(&out, "/api/v1/accountOrders?").expect("a later read");
    let row = streamed(id.parse().unwrap(), &id, true, "pending");
    message(&mut e, socket, NOW + 300.0, &row);
    reply_at(&mut e, NOW + 300.0, &next, REFUSED_READ.0, REFUSED_READ.1);
    let out = drain_at(&mut e, &mut timers, NOW + 300.0);
    assert_eq!(terminal(&out), Some(Ok(format!("[\"{id}\"]"))), "{out:?}");
}

/// The first read's late answer asks about the transaction; the order is still read again on time.
#[test]
fn a_late_empty_answer_keeps_the_next_order_read() {
    let (mut e, mut timers) = ready_testnet();
    let (out, id) = acknowledged(&mut e, &mut timers, limit());
    let first = find(&out, "/api/v1/accountOrders?").unwrap();
    let out = advance(&mut e, &mut timers, NOW + 4_000.0);
    find(&out, "/api/v1/accountOrders?").expect("a second read");
    let at = NOW + 7_900.0;
    reply_at(&mut e, at, &first, NO_ROWS.0, NO_ROWS.1);
    let out = drain_at(&mut e, &mut timers, at);
    find(&out, "/api/v1/tx?by=hash").expect("tx status read");
    // Neither the second read nor the transaction read answers.
    let at = NOW + 8_100.0;
    let out = advance(&mut e, &mut timers, at);
    let third = find(&out, "/api/v1/accountOrders?").expect("a third order read");
    reply_at(&mut e, at, &third, 200, &rows(&id, "open", "0"));
    let out = drain_at(&mut e, &mut timers, at);
    assert_eq!(terminal(&out), Some(Ok(format!("[\"{id}\"]"))), "{out:?}");
}

/// Lighter's stream may tell all of an order before or after the transaction's answer, which names only
/// our client index. Cancel all then asks for nothing that ended, and for all that is left.
#[test]
fn cancel_all_knows_an_order_that_ended_before_its_answer() {
    for (status, filled, left, rests) in [
        ("filled", "0.2", "0", false),
        ("canceled", "0.1", "0.1", false),
        ("open", "0.1", "0.1", true),
    ] {
        for before in [true, false] {
            let case = format!("{status}, before {before}");
            let mut opts = options();
            opts.testnet = true;
            let (mut e, socket, mut timers) = ready_tracked(opts);
            e.store_mut().remove_orders(&["42"]);
            e.handle(
                NOW,
                Event::Command(Command::PlaceOrders {
                    command: 7,
                    orders: vec![serde_json::from_value(limit()).unwrap()],
                }),
            );
            let nonce = find(&drain(&mut e, &mut timers), "nextNonce").unwrap();
            reply(&mut e, &nonce, 200, r#"{"code":200,"nonce":10}"#);
            let send = find(&drain(&mut e, &mut timers), "sendTx").unwrap();
            let id = {
                let body = send.body.as_deref().unwrap();
                let at = body.split("ClientOrderIndex%22%3A").nth(1).unwrap();
                at.split('%').next().unwrap().to_owned()
            };
            let tell = |e: &mut Engine<Lighter>, timers: &mut Timers| {
                message(e, socket, NOW, &streamed(77, &id, false, "open"));
                drain(e, timers);
                let last = streamed(77, &id, false, status)
                    .replace(
                        r#""filled_base_amount":"0""#,
                        &format!(r#""filled_base_amount":"{filled}""#),
                    )
                    .replace(
                        r#""remaining_base_amount":"0.2""#,
                        &format!(r#""remaining_base_amount":"{left}""#),
                    );
                message(e, socket, NOW + 1.0, &last);
                drain(e, timers);
            };
            if before {
                tell(&mut e, &mut timers);
            }
            reply(&mut e, &send, 200, r#"{"code":200,"tx_hash":"0xplaced"}"#);
            let out = drain(&mut e, &mut timers);
            let proof = find(&out, "/api/v1/accountOrders?").unwrap();
            if !before {
                tell(&mut e, &mut timers);
            }
            reply(&mut e, &proof, 200, &rows(&id, status, filled));
            let out = drain(&mut e, &mut timers);
            assert_eq!(terminal(&out), Some(Ok(format!("[\"{id}\"]"))), "{case}");
            let symbol = "ETH".into();
            e.handle(
                NOW,
                Event::Command(Command::CancelSymbolOrders { command: 8, symbol }),
            );
            let mut out = drain(&mut e, &mut timers);
            if let Some(read) = find(&out, "nextNonce") {
                reply(&mut e, &read, 200, r#"{"code":200,"nonce":20}"#);
                out.extend(drain(&mut e, &mut timers));
            }
            let sent = find(&out, "sendTx").and_then(|r| r.body);
            assert_eq!(sent.is_some(), rests, "{case}: {sent:?}");
            assert!(
                // Lighter takes either number.
                sent.is_none_or(|body| ["77", id.as_str()]
                    .iter()
                    .any(|own| body.contains(&format!("%22Index%22%3A{own}%2C")))),
                "{case}"
            );
            let ends = |a: &Action| match a {
                Action::Notice(Notice::CommandDone { command: 8, .. }) => Some(true),
                Action::Notice(Notice::CommandFailed { command: 8, .. }) => Some(false),
                _ => None,
            };
            let end = out.iter().find_map(ends);
            assert_eq!(end, (!rests).then_some(true), "{case}");
        }
    }
}
