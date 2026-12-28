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

/// A ladder whose first order rests; each later one is refused by its row's status, or by its
/// failed transaction's `event_info`.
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
            let info = refusals.iter().find_map(|(hash, refusal)| match refusal {
                Refusal::Tx(info) if read.url.ends_with(hash) => Some(*info),
                _ => None,
            });
            let info = info.unwrap_or_else(|| panic!("unexpected read: {}", read.url));
            let failed = json!({"code":200,"status":0,"event_info":info}).to_string();
            reply_at(&mut e, at, read, 200, &failed);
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
}

/// The kind says margin only when it explains every refused order, a later nonce failure included.
#[test]
fn a_partly_refused_ladder_is_short_of_margin_only_when_every_refusal_is() {
    use Refusal::{Row, Tx};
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
            Self::Row(words) | Self::Tx(words) => words,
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
