//! AGT-77: a ModifyOrder acknowledgement is the sequencer's queueing, not the
//! edit. A size-up the venue refuses for margin fails its transaction; the amend
//! must report that refusal, and the next write must not reuse a skipped nonce.
mod support;
use safe_cex_engine::model::*;
use safe_cex_engine::{Action, Command, Engine, Event, HttpRequest, Notice, Outcome, VenueError};
use safe_cex_venue_lighter::Lighter;
use serde_json::{Value, json};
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
fn terminal(actions: &[Action], command: u32) -> Option<Result<String, VenueError>> {
    actions.iter().find_map(|a| match a {
        Action::Notice(Notice::CommandDone { command: c, result }) if *c == command => {
            Some(Ok(result.clone()))
        }
        Action::Notice(Notice::CommandFailed { command: c, error }) if *c == command => {
            Some(Err(error.clone()))
        }
        _ => None,
    })
}
fn tx_nonce(r: &HttpRequest) -> u64 {
    let body = r.body.as_deref().unwrap();
    let info = body
        .split('&')
        .find_map(|p| p.strip_prefix("tx_info="))
        .unwrap();
    let mut decoded = Vec::new();
    let mut bytes = info.bytes();
    while let Some(b) = bytes.next() {
        if b == b'%' {
            let pair = [bytes.next().unwrap(), bytes.next().unwrap()];
            decoded.push(u8::from_str_radix(std::str::from_utf8(&pair).unwrap(), 16).unwrap());
        } else {
            decoded.push(if b == b'+' { b' ' } else { b });
        }
    }
    let tx: Value = serde_json::from_slice(&decoded).unwrap();
    tx["Nonce"].as_u64().unwrap()
}

/// Size the resting order up and acknowledge its modify at nonce 10.
fn acknowledged_size_up(e: &mut Engine<Lighter>, timers: &mut Timers) -> Vec<Action> {
    e.handle(
        NOW,
        Event::Command(Command::AmendOrder {
            command: 8,
            id: "42".into(),
            price: None,
            amount: Some(3.0),
        }),
    );
    let out = drain(e, timers);
    let nonce = find(&out, "nextNonce").expect("nonce read");
    reply(e, &nonce, 200, r#"{"code":200,"nonce":10}"#);
    let out = drain(e, timers);
    let modify = find(&out, "sendTx").expect("modify write");
    assert_eq!(tx_nonce(&modify), 10);
    reply(e, &modify, 200, r#"{"code":200,"tx_hash":"0xmodify"}"#);
    drain(e, timers)
}

/// The next write: a plain limit placement, returning its nonce read or submit.
fn next_write(e: &mut Engine<Lighter>, timers: &mut Timers) -> Vec<Action> {
    let order: PlaceOrderOpts = serde_json::from_value(
        json!({"symbol":"ETH","type":"limit","side":"buy","amount":0.2,"price":90}),
    )
    .unwrap();
    e.handle(
        NOW + 20_000.0,
        Event::Command(Command::PlaceOrders {
            command: 9,
            orders: vec![order],
        }),
    );
    drain_at(e, timers, NOW + 20_000.0)
}

#[test]
fn a_modify_ack_alone_is_not_success() {
    let (mut e, mut timers) = ready_testnet();
    let out = acknowledged_size_up(&mut e, &mut timers);
    assert_eq!(
        terminal(&out, 8),
        None,
        "the ACK alone completes nothing: {out:?}"
    );
    assert!(
        find(&out, "/api/v1/tx?by=hash&value=0xmodify").is_some(),
        "the modify's transaction is read: {out:?}"
    );
}

#[test]
fn a_failed_modify_transaction_is_rejected_with_the_venue_reason_and_resyncs_the_nonce() {
    let (mut e, mut timers) = ready_testnet();
    let out = acknowledged_size_up(&mut e, &mut timers);
    let tx = find(&out, "/api/v1/tx?by=hash&value=0xmodify").expect("tx status read");
    reply(
        &mut e,
        &tx,
        200,
        r#"{"code":200,"hash":"0xmodify","status":0,"event_info":"{\"ae\":\"not enough margin to modify order\"}"}"#,
    );
    let out = drain(&mut e, &mut timers);
    let Some(Err(error)) = terminal(&out, 8) else {
        panic!("a failed modify transaction fails the amend: {out:?}");
    };
    assert_eq!(error.outcome, Some(Outcome::Rejected), "{error:?}");
    assert!(
        error.message.contains("Lighter order not changed"),
        "{error:?}"
    );
    assert!(error.message.contains("not enough margin"), "{error:?}");
    assert!(find(&out, "sendTx").is_none(), "nothing is resent");
    assert!(e.store().order("42").is_some(), "the original order stays");

    // The refused transaction did not take nonce 10's successor for granted.
    let out = next_write(&mut e, &mut timers);
    assert!(
        find(&out, "sendTx").is_none(),
        "no submit on a stale nonce: {out:?}"
    );
    let nonce = find(&out, "nextNonce").expect("the nonce is fetched again");
    reply_at(
        &mut e,
        NOW + 20_000.0,
        &nonce,
        200,
        r#"{"code":200,"nonce":10}"#,
    );
    let out = drain_at(&mut e, &mut timers, NOW + 20_000.0);
    let send = find(&out, "sendTx").expect("the next write is sent");
    assert_eq!(tx_nonce(&send), 10, "the venue's own nonce is used");
}

/// Recorded live for an edit of an order that had ended: the transaction runs and changes nothing.
#[test]
fn an_executed_modify_that_changed_nothing_is_not_success() {
    let (mut e, mut timers) = ready_testnet();
    let before = e.store().order("42").unwrap().amount;
    let out = acknowledged_size_up(&mut e, &mut timers);
    let tx = find(&out, "/api/v1/tx?by=hash&value=0xmodify").expect("tx status read");
    let ae = json!({"code":21700,"message":"invalid order index"}).to_string();
    let event_info = json!({ "ae": ae }).to_string();
    let body = json!({"code":200,"hash":"0xmodify","status":2,"event_info":event_info});
    reply(&mut e, &tx, 200, &body.to_string());
    let out = drain(&mut e, &mut timers);
    let Some(Err(error)) = terminal(&out, 8) else {
        panic!("an edit that changed nothing fails: {out:?}");
    };
    assert_eq!(
        error.message,
        "Lighter order not changed: the order is no longer open"
    );
    assert_eq!(
        error.cause_code,
        Some(safe_cex_engine::ErrorCause::OrderGone)
    );
    assert_eq!(error.venue_message.as_deref(), Some("invalid order index"));
    assert_eq!(error.outcome, Some(Outcome::Rejected), "{error:?}");
    assert_eq!(e.store().order("42").map(|o| o.amount), Some(before));

    let out = next_write(&mut e, &mut timers);
    let send = find(&out, "sendTx").expect("the transaction used its nonce");
    assert_eq!(tx_nonce(&send), 11);
}

/// A moved limit order can fill before the error, so only the answer known to change nothing refuses.
#[test]
fn a_modify_with_another_transaction_error_is_neither_done_nor_refused() {
    let (mut e, mut timers) = ready_testnet();
    let out = acknowledged_size_up(&mut e, &mut timers);
    let tx = find(&out, "/api/v1/tx?by=hash&value=0xmodify").expect("tx status read");
    let ae = json!({"code":29999,"message":"a rule of the venue"}).to_string();
    let event_info = json!({ "ae": ae }).to_string();
    let body = json!({"code":200,"hash":"0xmodify","status":2,"event_info":event_info});
    reply(&mut e, &tx, 200, &body.to_string());
    let out = advance(&mut e, &mut timers, NOW + 300.0);
    assert_eq!(terminal(&out, 8), None, "{out:?}");
    let out = advance(&mut e, &mut timers, NOW + 10_500.0);
    let Some(Err(error)) = terminal(&out, 8) else {
        panic!("an unproven edit ends: {out:?}");
    };
    assert_eq!(error.outcome, Some(Outcome::Unknown), "{error:?}");
}

/// Lighter sends a blank `ae` for every edit that worked. Without one, nothing says it did.
#[test]
fn an_executed_modify_that_does_not_say_it_worked_is_not_success() {
    for event_info in [
        "",
        "{}",
        "[]",
        r#"{"ae":null}"#,
        r#"{"ae":7}"#,
        r#"{"ae":"null"}"#,
    ] {
        let (mut e, mut timers) = ready_testnet();
        let before = e.store().order("42").unwrap().amount;
        let out = acknowledged_size_up(&mut e, &mut timers);
        let tx = find(&out, "/api/v1/tx?by=hash&value=0xmodify").expect("tx status read");
        let body = json!({"code":200,"hash":"0xmodify","status":2,"event_info":event_info});
        reply(&mut e, &tx, 200, &body.to_string());
        let out = advance(&mut e, &mut timers, NOW + 10_500.0);
        let Some(Err(error)) = terminal(&out, 8) else {
            panic!("{event_info}: an unproven edit ends: {out:?}");
        };
        assert_eq!(
            error.outcome,
            Some(Outcome::Unknown),
            "{event_info}: {error:?}"
        );
        assert_eq!(e.store().order("42").map(|o| o.amount), Some(before));
    }
}

#[test]
fn an_executed_modify_succeeds_and_keeps_the_nonce_sequence() {
    let (mut e, mut timers) = ready_testnet();
    let out = acknowledged_size_up(&mut e, &mut timers);
    let tx = find(&out, "/api/v1/tx?by=hash&value=0xmodify").expect("tx status read");
    reply(
        &mut e,
        &tx,
        200,
        r#"{"code":200,"hash":"0xmodify","status":2,"event_info":"{\"ae\":\"\"}"}"#,
    );
    let out = drain(&mut e, &mut timers);
    assert_eq!(terminal(&out, 8), Some(Ok(r#"["42"]"#.into())), "{out:?}");

    let out = next_write(&mut e, &mut timers);
    assert!(find(&out, "nextNonce").is_none(), "{out:?}");
    let send = find(&out, "sendTx").expect("the next write uses the local sequence");
    assert_eq!(tx_nonce(&send), 11);
}

#[test]
fn an_unproven_modify_reports_unknown_and_resyncs_the_nonce() {
    let (mut e, mut timers) = ready_testnet();
    let mut out = acknowledged_size_up(&mut e, &mut timers);
    let mut at = NOW;
    let error = loop {
        if let Some(result) = terminal(&out, 8) {
            break result.expect_err("an unproven modify is never ok");
        }
        for read in out.iter().filter_map(|a| match a {
            Action::Http(r) if r.url.contains("/api/v1/tx?") => Some(r.clone()),
            _ => None,
        }) {
            reply_at(&mut e, at, &read, 200, r#"{"code":200,"status":1}"#);
        }
        out = drain_at(&mut e, &mut timers, at);
        if terminal(&out, 8).is_some() || out.iter().any(|a| matches!(a, Action::Http(_))) {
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
    };
    assert_eq!(error.outcome, Some(Outcome::Unknown), "{error:?}");
    assert!(error.message.contains(ENGINE_UNKNOWN_TEXT), "{error:?}");
    assert_eq!(
        row(&e),
        (90.0, 2.0, 0.0, 2.0),
        "an unproven edit moves nothing"
    );
    // The Unknown fences placements and amends; a cancel is the next write.
    e.handle(
        at,
        Event::Command(Command::CancelOrders {
            command: 9,
            ids: vec!["42".into()],
        }),
    );
    let out = drain_at(&mut e, &mut timers, at);
    assert!(find(&out, "sendTx").is_none(), "{out:?}");
    assert!(find(&out, "nextNonce").is_some(), "{out:?}");
}

// TEAL-219: a proven modify moves the stored row at once; nothing else would
// with the private socket down, since a successful proof runs no refresh.
fn ready_live() -> (Engine<Lighter>, safe_cex_engine::SocketId, Timers) {
    let mut opts = options();
    opts.testnet = true;
    ready_tracked(opts)
}
/// Send one plain limit edit through its ACK, answering a nonce read if asked.
fn acknowledged_edit(
    e: &mut Engine<Lighter>,
    timers: &mut Timers,
    command: u32,
    price: Option<f64>,
    amount: Option<f64>,
    hash: &str,
) -> Vec<Action> {
    e.handle(
        NOW,
        Event::Command(Command::AmendOrder {
            command,
            id: "42".into(),
            price,
            amount,
        }),
    );
    let mut out = drain(e, timers);
    if let Some(nonce) = find(&out, "nextNonce") {
        reply(e, &nonce, 200, r#"{"code":200,"nonce":10}"#);
        out = drain(e, timers);
    }
    let modify = find(&out, "sendTx").expect("modify write");
    reply(
        e,
        &modify,
        200,
        &format!(r#"{{"code":200,"tx_hash":"{hash}"}}"#),
    );
    drain(e, timers)
}
/// Prove the acknowledged edit's transaction with `status`.
fn prove(e: &mut Engine<Lighter>, timers: &mut Timers, out: &[Action], hash: &str, status: u8) {
    let tx = find(out, &format!("/api/v1/tx?by=hash&value={hash}")).expect("tx status read");
    reply(
        e,
        &tx,
        200,
        &format!(
            r#"{{"code":200,"hash":"{hash}","status":{status},"event_info":"{{\"ae\":\"\"}}"}}"#
        ),
    );
    drain(e, timers);
}
fn row(e: &Engine<Lighter>) -> (f64, f64, f64, f64) {
    let o = e.store().order("42").expect("order 42");
    (o.price, o.amount, o.filled, o.remaining)
}
fn order_frame(price: &str, amount: &str, filled: &str) -> String {
    format!(
        r#"{{"channel":"account_all_orders:718895","orders":{{"1":[{{"order_index":"42","market_id":1,"status":"open","type":"limit","initial_base_amount":"{amount}","filled_base_amount":"{filled}","price":"{price}"}}]}}}}"#
    )
}

/// TEALSTREET-NEXT-FH3: the order filled before the edit was sent, so nothing is left to change.
#[test]
fn an_edit_of_a_filled_order_says_so_and_sends_nothing() {
    let (mut e, socket, mut timers) = ready_live();
    let filled = order_frame("90", "2", "2").replace(r#""status":"open""#, r#""status":"filled""#);
    message(&mut e, socket, NOW + 1.0, &filled);
    drain_at(&mut e, &mut timers, NOW + 1.0);
    assert_eq!(e.store().order("42").unwrap().status, OrderStatus::Closed);
    e.handle(
        NOW + 2.0,
        Event::Command(Command::AmendOrder {
            command: 8,
            id: "42".into(),
            price: Some(95.0),
            amount: None,
        }),
    );
    let out = drain_at(&mut e, &mut timers, NOW + 2.0);
    let Some(Err(error)) = terminal(&out, 8) else {
        panic!("an edit of a filled order fails: {out:?}");
    };
    assert_eq!(
        error.message,
        "Lighter order was already filled or cancelled; check Open Orders"
    );
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert_eq!(
        error.cause_code,
        Some(safe_cex_engine::ErrorCause::OrderGone)
    );
    assert!(find(&out, "sendTx").is_none(), "{out:?}");
}

/// A cancelled order's row is dropped, and a missing row is no proof of a cancel.
#[test]
fn an_edit_of_a_cancelled_order_is_not_found_and_sends_nothing() {
    let (mut e, socket, mut timers) = ready_live();
    let cancelled =
        order_frame("90", "2", "0").replace(r#""status":"open""#, r#""status":"canceled""#);
    message(&mut e, socket, NOW + 1.0, &cancelled);
    drain_at(&mut e, &mut timers, NOW + 1.0);
    assert!(e.store().order("42").is_none());
    e.handle(
        NOW + 2.0,
        Event::Command(Command::AmendOrder {
            command: 8,
            id: "42".into(),
            price: Some(95.0),
            amount: None,
        }),
    );
    let out = drain_at(&mut e, &mut timers, NOW + 2.0);
    let Some(Err(error)) = terminal(&out, 8) else {
        panic!("an edit of a cancelled order fails: {out:?}");
    };
    assert_eq!(error.message, "Lighter order not found");
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert_eq!(error.cause_code, None);
    assert!(find(&out, "sendTx").is_none(), "{out:?}");
}

#[test]
fn a_proven_modify_moves_the_stored_row_with_the_private_socket_down() {
    let (mut e, socket, mut timers) = ready_live();
    e.handle(NOW, Event::WsClosed { socket, code: 1006 });
    drain(&mut e, &mut timers);

    let out = acknowledged_edit(&mut e, &mut timers, 8, Some(95.0), None, "0xprice");
    assert_eq!(
        row(&e),
        (90.0, 2.0, 0.0, 2.0),
        "the ACK alone moves nothing"
    );
    let tx = find(&out, "/api/v1/tx?by=hash&value=0xprice").expect("tx status read");
    reply(
        &mut e,
        &tx,
        200,
        r#"{"code":200,"hash":"0xprice","status":2,"event_info":"{\"ae\":\"\"}"}"#,
    );
    let out = drain(&mut e, &mut timers);
    assert_eq!(row(&e), (95.0, 2.0, 0.0, 2.0), "the proof moves the price");
    // The census the proof asks reads the state the tx left.
    let census = find(&out, "accountActiveOrders").expect("the proof asks a census");
    reply(
        &mut e,
        &census,
        200,
        &OPEN.replace(r#""price":"90""#, r#""price":"95""#),
    );
    drain(&mut e, &mut timers);
    assert_eq!(row(&e), (95.0, 2.0, 0.0, 2.0));

    let out = acknowledged_edit(&mut e, &mut timers, 9, None, Some(3.0), "0xsize");
    prove(&mut e, &mut timers, &out, "0xsize", 2);
    assert_eq!(row(&e), (95.0, 3.0, 0.0, 3.0), "the proof moves the size");
}

#[test]
fn a_failed_modify_transaction_leaves_the_stored_row() {
    let (mut e, mut timers) = ready_testnet();
    let out = acknowledged_edit(&mut e, &mut timers, 8, Some(95.0), Some(3.0), "0xmodify");
    prove(&mut e, &mut timers, &out, "0xmodify", 0);
    assert_eq!(row(&e), (90.0, 2.0, 0.0, 2.0));
}

#[test]
fn a_frame_showing_another_edit_before_the_proof_is_not_overwritten() {
    let (mut e, socket, mut timers) = ready_live();
    let out = acknowledged_edit(&mut e, &mut timers, 8, Some(95.0), None, "0xmodify");
    // An edit made elsewhere lands between the ACK and the proof.
    message(&mut e, socket, NOW + 1.0, &order_frame("97", "2", "0"));
    assert_eq!(row(&e).0, 97.0);
    prove(&mut e, &mut timers, &out, "0xmodify", 2);
    assert_eq!(row(&e), (97.0, 2.0, 0.0, 2.0), "the newer frame wins");
}

/// Prove the acknowledged edit with an executed tx carrying its venue time (µs).
fn prove_at(e: &mut Engine<Lighter>, timers: &mut Timers, out: &[Action], hash: &str, time: u64) {
    let tx = find(out, &format!("/api/v1/tx?by=hash&value={hash}")).expect("tx status read");
    reply(
        e,
        &tx,
        200,
        &format!(
            r#"{{"code":200,"hash":"{hash}","status":2,"event_info":"{{\"ae\":\"\"}}","transaction_time":{time}}}"#
        ),
    );
    drain(e, timers);
}
/// An order frame stamped with the venue time (µs) of the tx it reflects.
fn order_frame_at(price: &str, amount: &str, filled: &str, time: u64) -> String {
    format!(
        r#"{{"channel":"account_all_orders:718895","transaction_time":{time},"orders":{{"1":[{{"order_index":"42","market_id":1,"status":"open","type":"limit","initial_base_amount":"{amount}","filled_base_amount":"{filled}","price":"{price}"}}]}}}}"#
    )
}
/// Venue times (µs) a few milliseconds apart.
const T0: u64 = 1_796_213_362_250_877;
const T1: u64 = T0 + 4_000;
const T2: u64 = T0 + 8_000;
const T3: u64 = T0 + 12_000;

#[test]
fn a_frame_older_than_the_proven_tx_is_stale() {
    let (mut e, socket, mut timers) = ready_live();
    let out = acknowledged_edit(&mut e, &mut timers, 8, Some(95.0), Some(3.0), "0xmodify");
    prove_at(&mut e, &mut timers, &out, "0xmodify", T1);
    assert_eq!(row(&e), (95.0, 3.0, 0.0, 3.0));
    message(
        &mut e,
        socket,
        NOW + 1.0,
        &order_frame_at("90", "2", "0.5", T0),
    );
    assert_eq!(row(&e), (95.0, 3.0, 0.0, 3.0), "sent before the edit");
    // The edit's own frame carries its tx time; a later frame lands too.
    message(
        &mut e,
        socket,
        NOW + 2.0,
        &order_frame_at("95", "3", "0.5", T1),
    );
    assert_eq!(row(&e), (95.0, 3.0, 0.5, 2.5));
    message(
        &mut e,
        socket,
        NOW + 3.0,
        &order_frame_at("90", "3", "0.5", T2),
    );
    assert_eq!(
        row(&e),
        (90.0, 3.0, 0.5, 2.5),
        "a later edit back to 90 lands"
    );
}

/// Codex review on #4024: an edit made elsewhere that the store never saw (90 → 92,
/// its frame delayed) before this one executed (→ 95) must not roll the row back.
#[test]
fn an_unseen_intermediate_edit_older_than_the_proof_is_stale() {
    let (mut e, socket, mut timers) = ready_live();
    let out = acknowledged_edit(&mut e, &mut timers, 8, Some(95.0), None, "0xmodify");
    prove_at(&mut e, &mut timers, &out, "0xmodify", T2);
    message(
        &mut e,
        socket,
        NOW + 1.0,
        &order_frame_at("92", "2", "0", T1),
    );
    assert_eq!(row(&e).0, 95.0);
    message(
        &mut e,
        socket,
        NOW + 2.0,
        &order_frame_at("90", "2", "0", T0),
    );
    assert_eq!(row(&e).0, 95.0);
}

/// Claude review on #4024: after 90 → 95 → 90, a pre-edit frame reading 90 and
/// the first edit's late 95 frame both predate the second edit.
#[test]
fn editing_back_to_an_earlier_price_keeps_every_older_frame_stale() {
    let (mut e, socket, mut timers) = ready_live();
    let out = acknowledged_edit(&mut e, &mut timers, 8, Some(95.0), None, "0xup");
    prove_at(&mut e, &mut timers, &out, "0xup", T1);
    let out = acknowledged_edit(&mut e, &mut timers, 9, Some(90.0), None, "0xback");
    prove_at(&mut e, &mut timers, &out, "0xback", T2);
    assert_eq!(row(&e).0, 90.0);
    message(
        &mut e,
        socket,
        NOW + 0.5,
        &order_frame_at("90", "2", "0", T0),
    );
    message(
        &mut e,
        socket,
        NOW + 1.0,
        &order_frame_at("95", "2", "0", T1),
    );
    assert_eq!(row(&e).0, 90.0, "the first edit's late frame is stale");
    message(
        &mut e,
        socket,
        NOW + 2.0,
        &order_frame_at("90", "2", "0", T2),
    );
    message(
        &mut e,
        socket,
        NOW + 3.0,
        &order_frame_at("96", "2", "0", T3),
    );
    assert_eq!(row(&e).0, 96.0, "a later edit lands");
}

/// Codex review on #4024 at 990b465: a frame carrying no venue time cannot be
/// ordered against the proof, so a local receipt time behind the venue clock must
/// not drop it.
#[test]
fn an_untimed_frame_after_the_proof_is_never_dropped_by_it() {
    let (mut e, socket, mut timers) = ready_live();
    let out = acknowledged_edit(&mut e, &mut timers, 8, Some(95.0), None, "0xmodify");
    // The venue clock (T1) runs years ahead of the local one (NOW).
    prove_at(&mut e, &mut timers, &out, "0xmodify", T1);
    assert_eq!(row(&e).0, 95.0);
    message(&mut e, socket, NOW + 2.0, &order_frame("97", "2", "0"));
    assert_eq!(row(&e).0, 97.0, "an untimed later frame lands");
    // A timed frame older than the proof is still stale.
    message(
        &mut e,
        socket,
        NOW + 3.0,
        &order_frame_at("90", "2", "0", T0),
    );
    assert_eq!(row(&e).0, 97.0);
}

/// Claude review on #4024 at 990b465: with the tx time known, a frame stamped after
/// it (an edit made elsewhere back to the planned 90) is newer than the proof.
#[test]
fn a_frame_after_the_tx_that_returns_to_the_planned_value_is_not_overwritten() {
    let (mut e, socket, mut timers) = ready_live();
    let out = acknowledged_edit(&mut e, &mut timers, 8, Some(95.0), None, "0xmodify");
    message(
        &mut e,
        socket,
        NOW + 1.0,
        &order_frame_at("95", "2", "0", T1),
    );
    message(
        &mut e,
        socket,
        NOW + 2.0,
        &order_frame_at("90", "2", "0", T2),
    );
    assert_eq!(row(&e).0, 90.0);
    prove_at(&mut e, &mut timers, &out, "0xmodify", T1);
    assert_eq!(row(&e).0, 90.0, "the venue is at 90");
}

/// With the tx time known, a frame stamped before it that landed between plan and
/// proof (an edit made elsewhere to 92) is older than the modify, which still moves.
#[test]
fn a_frame_before_the_tx_landing_before_the_proof_does_not_block_it() {
    let (mut e, socket, mut timers) = ready_live();
    let out = acknowledged_edit(&mut e, &mut timers, 8, Some(95.0), None, "0xmodify");
    message(
        &mut e,
        socket,
        NOW + 1.0,
        &order_frame_at("92", "2", "0", T0),
    );
    assert_eq!(row(&e).0, 92.0);
    prove_at(&mut e, &mut timers, &out, "0xmodify", T1);
    assert_eq!(row(&e).0, 95.0, "the tx executed after that edit");
}

/// Only `transaction_time` shares the tx's clock and resolution: a row stamped by
/// `updated_at` alone (whole seconds) in the tx's second is not ordered against it.
#[test]
fn a_frame_stamped_only_in_seconds_is_not_dropped_by_the_proof() {
    let (mut e, socket, mut timers) = ready_live();
    let out = acknowledged_edit(&mut e, &mut timers, 8, Some(95.0), None, "0xmodify");
    prove_at(&mut e, &mut timers, &out, "0xmodify", T1);
    let seconds = T1 / 1_000_000;
    message(
        &mut e,
        socket,
        NOW + 2.0,
        &format!(
            r#"{{"channel":"account_all_orders:718895","orders":{{"1":[{{"order_index":"42","market_id":1,"status":"open","type":"limit","initial_base_amount":"2","filled_base_amount":"0","price":"97","updated_at":{seconds}}}]}}}}"#
        ),
    );
    assert_eq!(row(&e).0, 97.0);
}

/// A tx time that is not a plain integer must not turn a proven modify into Unknown.
#[test]
fn a_fractional_tx_time_still_proves_the_modify() {
    let (mut e, _, mut timers) = ready_live();
    let out = acknowledged_edit(&mut e, &mut timers, 8, Some(95.0), None, "0xmodify");
    let tx = find(&out, "/api/v1/tx?by=hash&value=0xmodify").expect("tx status read");
    reply(
        &mut e,
        &tx,
        200,
        r#"{"code":200,"hash":"0xmodify","status":2,"event_info":"{\"ae\":\"\"}","transaction_time":1796213362254877.5}"#,
    );
    let out = drain(&mut e, &mut timers);
    assert!(matches!(terminal(&out, 8), Some(Ok(_))), "{out:?}");
    assert_eq!(row(&e).0, 95.0);
}

/// Codex review on #4024 at 367e635: an untimed frame landing after the edit was
/// planned cannot be ordered against the tx, even one back at the planned value.
#[test]
fn an_untimed_frame_since_planning_blocks_the_move_even_at_the_planned_value() {
    let (mut e, socket, mut timers) = ready_live();
    let out = acknowledged_edit(&mut e, &mut timers, 8, Some(95.0), None, "0xmodify");
    message(&mut e, socket, NOW + 1.0, &order_frame("90", "2", "0"));
    prove_at(&mut e, &mut timers, &out, "0xmodify", T1);
    assert_eq!(row(&e).0, 90.0);
}

/// The census asked at the ACK, answered before the proof with `row`'s price.
fn census_before_proof(row_fields: &str) -> (Engine<Lighter>, f64) {
    let (mut e, _, mut timers) = ready_live();
    let out = acknowledged_edit(&mut e, &mut timers, 8, Some(95.0), None, "0xmodify");
    // A periodic census answered between planning and the proof.
    let census = (1..=12)
        .find_map(|step| {
            find(
                &advance(&mut e, &mut timers, NOW + f64::from(step) * 1_000.0),
                "accountActiveOrders",
            )
        })
        .expect("a census before the proof");
    let body = OPEN.replace(r#""price":"90""#, &format!(r#""price":"92"{row_fields}"#));
    reply(&mut e, &census, 200, &body);
    drain(&mut e, &mut timers);
    assert_eq!(row(&e).0, 92.0, "the census landed");
    prove_at(&mut e, &mut timers, &out, "0xmodify", T1);
    let price = row(&e).0;
    (e, price)
}

/// Codex review on #4024 at 367e635: a census row since planning cannot be ordered
/// against the tx, so it blocks the move.
#[test]
fn a_census_since_planning_blocks_the_move() {
    assert_eq!(census_before_proof("").1, 92.0, "an untimed census row");
    assert_eq!(
        census_before_proof(&format!(r#","transaction_time":{T2}"#)).1,
        92.0,
        "a census row stamped after the tx is newer"
    );
    // Nothing shows a Lighter order row's own `transaction_time` advances on every
    // change, so a census row is never ordered by it (Claude review at 367e635).
    assert_eq!(
        census_before_proof(&format!(r#","transaction_time":{T0}"#)).1,
        92.0,
        "a census row's own time does not order it"
    );
}

/// Claude review on #4024 at 367e635: only a frame-level `transaction_time` orders a
/// frame against the proof; a row's own time is not shown to advance on every change.
#[test]
fn a_frame_with_only_a_row_level_time_is_never_dropped_by_the_proof() {
    let (mut e, socket, mut timers) = ready_live();
    let out = acknowledged_edit(&mut e, &mut timers, 8, Some(95.0), None, "0xmodify");
    prove_at(&mut e, &mut timers, &out, "0xmodify", T1);
    message(
        &mut e,
        socket,
        NOW + 2.0,
        &format!(
            r#"{{"channel":"account_all_orders:718895","orders":{{"1":[{{"order_index":"42","market_id":1,"status":"open","type":"limit","initial_base_amount":"2","filled_base_amount":"0.5","price":"95","transaction_time":{T0}}}]}}}}"#
        ),
    );
    assert_eq!(row(&e), (95.0, 2.0, 0.5, 1.5), "its fill lands");
}

/// Claude review on #4024 at 367e635: the tx time goes through the same unit
/// detection as frame times, so one read back in ms still orders frames.
#[test]
fn a_tx_time_in_milliseconds_orders_frames_like_one_in_microseconds() {
    let (mut e, socket, mut timers) = ready_live();
    let out = acknowledged_edit(&mut e, &mut timers, 8, Some(95.0), None, "0xmodify");
    prove_at(&mut e, &mut timers, &out, "0xmodify", T1 / 1000);
    assert_eq!(row(&e).0, 95.0);
    message(
        &mut e,
        socket,
        NOW + 1.0,
        &order_frame_at("90", "2", "0", T0),
    );
    assert_eq!(row(&e).0, 95.0, "a frame stamped before the tx is stale");
    message(
        &mut e,
        socket,
        NOW + 2.0,
        &order_frame_at("97", "2", "0", T2),
    );
    assert_eq!(row(&e).0, 97.0);
}

/// Codex review on #4024 at e29be08: a terminal frame the source guard rejects as
/// stale must not erase the record of a newer write the proof is checked against.
#[test]
fn a_stale_terminal_frame_keeps_the_newer_write_the_proof_checks() {
    let (mut e, socket, mut timers) = ready_live();
    let out = acknowledged_edit(&mut e, &mut timers, 8, Some(95.0), None, "0xmodify");
    message(
        &mut e,
        socket,
        NOW + 1.0,
        &order_frame_at("97", "2", "0", T3),
    );
    let canceled =
        order_frame_at("97", "2", "0", T2).replace(r#""status":"open""#, r#""status":"canceled""#);
    message(&mut e, socket, NOW + 2.0, &canceled);
    assert_eq!(row(&e).0, 97.0, "the delayed cancel is stale");
    prove_at(&mut e, &mut timers, &out, "0xmodify", T1);
    assert_eq!(row(&e).0, 97.0, "the T3 write is newer than the tx");
}

/// Claude review on #4024 at e29be08: a census asked at the ACK usually answers
/// before the tx read-back and would block the move, so a plain modify asks for its
/// census once the proof concludes, when it reads the state the tx left.
#[test]
fn a_proven_modify_asks_its_census_after_the_proof() {
    let (mut e, socket, mut timers) = ready_live();
    e.handle(NOW, Event::WsClosed { socket, code: 1006 });
    drain(&mut e, &mut timers);
    let out = acknowledged_edit(&mut e, &mut timers, 8, Some(95.0), None, "0xmodify");
    assert!(
        find(&out, "accountActiveOrders").is_none(),
        "no census at the ACK"
    );
    let tx = find(&out, "/api/v1/tx?by=hash&value=0xmodify").expect("tx status read");
    reply(
        &mut e,
        &tx,
        200,
        &format!(
            r#"{{"code":200,"hash":"0xmodify","status":2,"event_info":"{{\"ae\":\"\"}}","transaction_time":{T1}}}"#
        ),
    );
    let out = drain(&mut e, &mut timers);
    assert_eq!(row(&e).0, 95.0, "the proof moves the row");
    let census = find(&out, "accountActiveOrders").expect("the proof asks a census");
    reply(
        &mut e,
        &census,
        200,
        &OPEN.replace(r#""price":"90""#, r#""price":"95""#),
    );
    drain(&mut e, &mut timers);
    assert_eq!(row(&e).0, 95.0);
}

/// Claude review on #4024 at e29be08: when every write since planning predates
/// the tx, the row's filled amount is the one at execution, so a size edit's total
/// is that plus the size the modify left.
#[test]
fn a_fill_before_the_tx_counts_in_a_size_edits_total() {
    let (mut e, socket, mut timers) = ready_live();
    let out = acknowledged_edit(&mut e, &mut timers, 8, None, Some(3.0), "0xsize");
    message(
        &mut e,
        socket,
        NOW + 1.0,
        &order_frame_at("90", "2", "0.5", T0),
    );
    assert_eq!(row(&e), (90.0, 2.0, 0.5, 1.5));
    prove_at(&mut e, &mut timers, &out, "0xsize", T1);
    assert_eq!(row(&e), (90.0, 3.5, 0.5, 3.0));
}

/// CodeRabbit on #4024: without a tx time nothing says whether a fill landed
/// before the modify executed, so a changed fill leaves a size edit for the census.
#[test]
fn an_untimed_proof_leaves_a_size_edit_whose_fill_changed() {
    let (mut e, socket, mut timers) = ready_live();
    let out = acknowledged_edit(&mut e, &mut timers, 8, None, Some(3.0), "0xsize");
    message(&mut e, socket, NOW + 1.0, &order_frame("90", "2", "0.5"));
    prove(&mut e, &mut timers, &out, "0xsize", 2);
    assert_eq!(row(&e), (90.0, 2.0, 0.5, 1.5));
}

/// CodeRabbit and Codex on #4024 at 3ca6a08: a price-only modify also sends the
/// remaining size, so a fill before the tx makes its total that fill plus it.
#[test]
fn a_fill_before_the_tx_counts_in_a_price_edits_total() {
    let (mut e, socket, mut timers) = ready_live();
    let out = acknowledged_edit(&mut e, &mut timers, 8, Some(95.0), None, "0xprice");
    message(
        &mut e,
        socket,
        NOW + 1.0,
        &order_frame_at("90", "2", "0.5", T0),
    );
    prove_at(&mut e, &mut timers, &out, "0xprice", T1);
    assert_eq!(row(&e), (95.0, 2.5, 0.5, 2.0));
}

/// Codex review on #4024 at 1624271: a fill the store has not seen when the proof
/// arrives cannot be counted, since the tx read-back carries no fill. The row's
/// remaining is exact (the size the modify left), its total short by the unseen
/// fill until the edit's own frame or the census the proof asks carries it; each
/// heals it alone (Claude review at 3648845).
#[test]
fn an_unseen_fill_before_the_tx_heals_from_the_proofs_census_and_own_frame() {
    let proven = |socket_down: bool| {
        let (mut e, socket, mut timers) = ready_live();
        if socket_down {
            e.handle(NOW, Event::WsClosed { socket, code: 1006 });
            drain(&mut e, &mut timers);
        }
        let out = acknowledged_edit(&mut e, &mut timers, 8, None, Some(3.0), "0xsize");
        let tx = find(&out, "/api/v1/tx?by=hash&value=0xsize").expect("tx status read");
        reply(
            &mut e,
            &tx,
            200,
            &format!(
                r#"{{"code":200,"hash":"0xsize","status":2,"event_info":"{{\"ae\":\"\"}}","transaction_time":{T1}}}"#
            ),
        );
        let out = drain(&mut e, &mut timers);
        assert_eq!(row(&e), (90.0, 3.0, 0.0, 3.0), "remaining is the size left");
        let census = find(&out, "accountActiveOrders").expect("the proof asks a census");
        (e, socket, timers, census)
    };
    // Socket up, census unanswered: the fill's older frame is stale, the edit's lands.
    let (mut e, socket, _, _) = proven(false);
    message(
        &mut e,
        socket,
        NOW + 1.0,
        &order_frame_at("90", "2", "0.5", T0),
    );
    assert_eq!(row(&e), (90.0, 3.0, 0.0, 3.0));
    message(
        &mut e,
        socket,
        NOW + 2.0,
        &order_frame_at("90", "3.5", "0.5", T1),
    );
    assert_eq!(row(&e), (90.0, 3.5, 0.5, 3.0));
    // Socket down: the census the proof asks carries the fill.
    let (mut e, _, mut timers, census) = proven(true);
    let body = OPEN
        .replace(
            r#""initial_base_amount":"2""#,
            r#""initial_base_amount":"3.5""#,
        )
        .replace(
            r#""filled_base_amount":"0""#,
            r#""filled_base_amount":"0.5""#,
        )
        .replace(
            r#""remaining_base_amount":"2""#,
            r#""remaining_base_amount":"3""#,
        );
    reply(&mut e, &census, 200, &body);
    drain(&mut e, &mut timers);
    assert_eq!(row(&e), (90.0, 3.5, 0.5, 3.0));
}

/// Codex review on #4024 at 3648845: a census already in flight when the proof
/// concludes predates the move, so the proof's own census follows once it settles,
/// whether that census answers or fails.
#[test]
fn a_census_in_flight_at_the_proof_is_followed_by_the_proofs_own() {
    for answer in [Some(OPEN), None] {
        let (mut e, _, mut timers) = ready_live();
        // A periodic census goes out and is still unanswered when the edit is made.
        let (running, at) = (1..=12)
            .find_map(|step| {
                let at = NOW + f64::from(step) * 1_000.0;
                find(&advance(&mut e, &mut timers, at), "accountActiveOrders").map(|r| (r, at))
            })
            .expect("a periodic census");
        e.handle(
            at,
            Event::Command(Command::AmendOrder {
                command: 8,
                id: "42".into(),
                price: Some(95.0),
                amount: None,
            }),
        );
        let mut out = drain_at(&mut e, &mut timers, at);
        if let Some(nonce) = find(&out, "nextNonce") {
            reply_at(&mut e, at, &nonce, 200, r#"{"code":200,"nonce":10}"#);
            out = drain_at(&mut e, &mut timers, at);
        }
        let modify = find(&out, "sendTx").expect("modify write");
        reply_at(
            &mut e,
            at,
            &modify,
            200,
            r#"{"code":200,"tx_hash":"0xmodify"}"#,
        );
        let out = drain_at(&mut e, &mut timers, at);
        let tx = find(&out, "/api/v1/tx?by=hash&value=0xmodify").expect("tx status read");
        reply_at(
            &mut e,
            at,
            &tx,
            200,
            &format!(
                r#"{{"code":200,"hash":"0xmodify","status":2,"event_info":"{{\"ae\":\"\"}}","transaction_time":{T1}}}"#
            ),
        );
        let out = drain_at(&mut e, &mut timers, at);
        assert_eq!(row(&e).0, 95.0, "the proof moves the row");
        assert!(
            find(&out, "accountActiveOrders").is_none(),
            "one census at a time"
        );
        match answer {
            Some(body) => reply_at(&mut e, at, &running, 200, body),
            None => reply_at(&mut e, at, &running, 500, ""),
        }
        let out = drain_at(&mut e, &mut timers, at);
        assert!(
            find(&out, "accountActiveOrders").is_some(),
            "the proof's census follows: {answer:?}"
        );
    }
}

/// Prove a price edit to 95 at venue `t0 + 4 ms` over a frame at `t0` (90, total 2,
/// filled 0.5), then queue an edit to (96, 3) behind an in-flight leverage write.
/// Returns the leverage write and the proven tx time (µs).
fn queued_amend_after_proof(
    e: &mut Engine<Lighter>,
    socket: safe_cex_engine::SocketId,
    timers: &mut Timers,
    t0: u64,
) -> (HttpRequest, u64) {
    let t1 = t0 + 4_000;
    message(e, socket, NOW, &order_frame_at("90", "2", "0.5", t0));
    drain(e, timers);
    let out = acknowledged_edit(e, timers, 8, Some(95.0), None, "0xfirst");
    prove_at(e, timers, &out, "0xfirst", t1);
    assert_eq!(row(e), (95.0, 2.0, 0.5, 1.5));
    e.handle(
        NOW,
        Event::Command(Command::SetLeverage {
            command: 20,
            symbol: "BTC".into(),
            leverage: 5.0,
            side: None,
        }),
    );
    let out = drain(e, timers);
    let setting = find(&out, "sendTx").expect("hold an unrelated setting write");
    e.handle(
        NOW,
        Event::Command(Command::AmendOrder {
            command: 9,
            id: "42".into(),
            price: Some(96.0),
            amount: Some(3.0),
        }),
    );
    let out = drain(e, timers);
    assert!(find(&out, "sendTx").is_none(), "amend waits behind setting");
    (setting, t1)
}
/// An execution of order 42 at venue time `ms`, with no order frame.
fn execution_at(trade_id: u32, ms: u64) -> String {
    format!(
        r#"{{"type":"update/account_all","channel":"account_all:718895","trades":{{"1":[{{"trade_id":{trade_id},"market_id":1,"price":"90","size":"0.5","timestamp":{ms},"bid_account_id":718895,"ask_account_id":2,"bid_id":"42"}}]}}}}"#
    )
}
/// Release the queued edit and prove it executed, expecting it to complete.
fn queued_amend_completes(
    e: &mut Engine<Lighter>,
    timers: &mut Timers,
    setting: &HttpRequest,
    t1: u64,
) {
    reply(e, setting, 200, r#"{"code":200,"tx_hash":"0xsetting"}"#);
    let out = drain(e, timers);
    assert!(
        terminal(&out, 9).is_none(),
        "an already-counted fill must not refuse a routine amend: {out:?}"
    );
    let modify = find(&out, "sendTx").expect("queued amend is sent");
    reply(e, &modify, 200, r#"{"code":200,"tx_hash":"0xsecond"}"#);
    let out = drain(e, timers);
    let tx = find(&out, "/api/v1/tx?by=hash&value=0xsecond").expect("second proof read");
    reply(
        e,
        &tx,
        200,
        &format!(
            r#"{{"code":200,"hash":"0xsecond","status":2,"event_info":"{{\"ae\":\"\"}}","transaction_time":{}}}"#,
            t1 + 4_000
        ),
    );
    let out = drain(e, timers);
    assert!(
        matches!(terminal(&out, 9), Some(Ok(_))),
        "routine amend completes: {out:?}"
    );
}
/// Release the queued edit, expecting the new fill to refuse it unsent.
fn queued_amend_refused(e: &mut Engine<Lighter>, timers: &mut Timers, setting: &HttpRequest) {
    reply(e, setting, 200, r#"{"code":200,"tx_hash":"0xsetting"}"#);
    let out = drain(e, timers);
    assert!(find(&out, "sendTx").is_none(), "{out:?}");
    let error = terminal(&out, 9)
        .expect("the new fill refuses the amend")
        .expect_err("refused");
    assert!(
        error.message.contains("changed during amendment"),
        "{error:?}"
    );
}
/// Local clock ten seconds behind the venue's, in µs.
const BEHIND: u64 = (NOW as u64 + 10_000) * 1000;
/// Local clock ten seconds ahead of the venue's, in µs.
const AHEAD: u64 = (NOW as u64 - 10_000) * 1000;

/// Codex review on #4024 at 500aadc5: the proof's move stamped the local clock, so
/// with it behind the venue's a delayed execution the last frame already counted
/// latched the queued amend's fill veto and refused it, where master sends it.
#[test]
fn an_older_execution_after_a_proof_does_not_refuse_a_queued_amend_with_the_clock_behind() {
    let (mut e, socket, mut timers) = ready_live();
    let (setting, t1) = queued_amend_after_proof(&mut e, socket, &mut timers, BEHIND);
    message(
        &mut e,
        socket,
        NOW + 1.0,
        &execution_at(991, BEHIND / 1000 - 1),
    );
    drain(&mut e, &mut timers);
    queued_amend_completes(&mut e, &mut timers, &setting, t1);
}

#[test]
fn an_older_execution_after_a_proof_does_not_refuse_a_queued_amend_with_the_clock_ahead() {
    let (mut e, socket, mut timers) = ready_live();
    let (setting, t1) = queued_amend_after_proof(&mut e, socket, &mut timers, AHEAD);
    message(
        &mut e,
        socket,
        NOW + 1.0,
        &execution_at(991, AHEAD / 1000 - 1),
    );
    drain(&mut e, &mut timers);
    queued_amend_completes(&mut e, &mut timers, &setting, t1);
}

/// Claude review on #4024 at 500aadc5: with the local clock ahead of the venue's, a
/// fill after the proof stamped inside the skew must still veto the queued amend.
#[test]
fn a_new_execution_after_a_proof_refuses_a_queued_amend_with_the_clock_ahead() {
    let (mut e, socket, mut timers) = ready_live();
    let (setting, t1) = queued_amend_after_proof(&mut e, socket, &mut timers, AHEAD);
    message(&mut e, socket, NOW + 1.0, &execution_at(992, t1 / 1000 + 1));
    drain(&mut e, &mut timers);
    queued_amend_refused(&mut e, &mut timers, &setting);
}

#[test]
fn a_new_execution_after_a_proof_refuses_a_queued_amend_with_the_clock_behind() {
    let (mut e, socket, mut timers) = ready_live();
    let (setting, t1) = queued_amend_after_proof(&mut e, socket, &mut timers, BEHIND);
    message(&mut e, socket, NOW + 1.0, &execution_at(992, t1 / 1000 + 1));
    drain(&mut e, &mut timers);
    queued_amend_refused(&mut e, &mut timers, &setting);
}

/// Claude review on #4024 at 500aadc5: without a tx time, an edit made elsewhere one
/// tick from the planned price is not "as planned", however large the price.
#[test]
fn an_untimed_proof_leaves_an_edit_one_tick_away_at_a_large_price() {
    let (mut e, socket, mut timers) = ready_live();
    message(&mut e, socket, NOW, &order_frame("10000000", "2", "0"));
    drain(&mut e, &mut timers);
    let out = acknowledged_edit(&mut e, &mut timers, 8, Some(10_000_001.0), None, "0xmodify");
    message(
        &mut e,
        socket,
        NOW + 1.0,
        &order_frame("10000000.01", "2", "0"),
    );
    prove(&mut e, &mut timers, &out, "0xmodify", 2);
    assert_eq!(row(&e).0, 10_000_000.01, "the edit made elsewhere stands");
}

/// Claude review on #4024 at 500aadc5: a resubscribe snapshot stamped at the proven
/// tx lands, as does a later frame.
#[test]
fn a_resubscribe_snapshot_after_a_proven_modify_lands() {
    let (mut e, socket, mut timers) = ready_live();
    let out = acknowledged_edit(&mut e, &mut timers, 8, Some(95.0), None, "0xmodify");
    prove_at(&mut e, &mut timers, &out, "0xmodify", T1);
    assert_eq!(row(&e), (95.0, 2.0, 0.0, 2.0));
    let snapshot = order_frame_at("95", "2", "0.5", T1).replacen(
        '{',
        r#"{"type":"subscribed/account_all_orders","#,
        1,
    );
    message(&mut e, socket, NOW + 1.0, &snapshot);
    assert_eq!(row(&e), (95.0, 2.0, 0.5, 1.5), "the snapshot lands");
    message(
        &mut e,
        socket,
        NOW + 2.0,
        &order_frame_at("96", "2", "0.75", T2),
    );
    assert_eq!(row(&e), (96.0, 2.0, 0.75, 1.25), "a later frame lands");
}
