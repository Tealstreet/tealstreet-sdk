//! Grouped limit entry with TP/SL (TS d94e9d744f1): one create_grouped_orders
//! transaction, proven leg by leg from the private stream before Done.
mod support;
use safe_cex_engine::model::*;
use safe_cex_engine::{Action, Command, Engine, Event, HttpRequest, Notice, Outcome, SocketId};
use safe_cex_venue_lighter::Lighter;
use serde_json::{Value, json};
use support::*;

const BOUND: f64 = 10_000.0;

fn order(value: Value) -> PlaceOrderOpts {
    serde_json::from_value(value).unwrap()
}
fn grouped() -> PlaceOrderOpts {
    order(
        json!({"symbol":"ETH","type":"limit","side":"buy","amount":0.2,"price":90,"stopLoss":80,"takeProfit":100}),
    )
}
fn ready_grouped() -> (Engine<Lighter>, SocketId, Timers) {
    let mut opts = options();
    opts.testnet = true;
    ready_tracked(opts)
}
fn find(actions: &[Action], path: &str) -> Option<HttpRequest> {
    actions.iter().find_map(|a| match a {
        Action::Http(r) if r.url.contains(path) => Some(r.clone()),
        _ => None,
    })
}
fn count(actions: &[Action], path: &str) -> usize {
    actions
        .iter()
        .filter(|a| matches!(a, Action::Http(r) if r.url.contains(path)))
        .count()
}
fn terminals(actions: &[Action], command: u32) -> Vec<Notice> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Notice(n @ Notice::CommandDone { command: c, .. })
            | Action::Notice(n @ Notice::CommandFailed { command: c, .. })
                if *c == command =>
            {
                Some(n.clone())
            }
            _ => None,
        })
        .collect()
}
fn decode(text: &str) -> String {
    let mut out = Vec::new();
    let mut bytes = text.bytes();
    while let Some(b) = bytes.next() {
        if b == b'%' {
            let pair = [bytes.next().unwrap(), bytes.next().unwrap()];
            out.push(u8::from_str_radix(std::str::from_utf8(&pair).unwrap(), 16).unwrap());
        } else {
            out.push(if b == b'+' { b' ' } else { b });
        }
    }
    String::from_utf8(out).unwrap()
}
fn param(r: &HttpRequest, key: &str) -> String {
    r.body
        .as_ref()
        .unwrap()
        .split('&')
        .find_map(|p| {
            let (k, v) = p.split_once('=')?;
            (k == key).then(|| decode(v))
        })
        .unwrap()
}
fn wire(r: &HttpRequest) -> Value {
    serde_json::from_str(&param(r, "tx_info")).unwrap()
}
fn ids(r: &HttpRequest) -> Vec<String> {
    wire(r)["Orders"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["ClientOrderIndex"].to_string())
        .collect()
}

/// Places `orders` as command 7 and returns the signed submission.
fn submit(e: &mut Engine<Lighter>, t: &mut Timers, orders: Vec<PlaceOrderOpts>) -> HttpRequest {
    e.handle(
        NOW,
        Event::Command(Command::PlaceOrders { command: 7, orders }),
    );
    let nonce = find(&drain(e, t), "nextNonce").expect("nonce read");
    reply(e, &nonce, 200, r#"{"code":200,"nonce":10}"#);
    find(&drain(e, t), "sendTx").expect("grouped submission")
}
fn ack(e: &mut Engine<Lighter>, t: &mut Timers, r: &HttpRequest) -> Vec<Action> {
    reply(e, r, 200, r#"{"code":200,"tx_hash":"transaction-hash"}"#);
    drain(e, t)
}
/// A distinct native order index for leg `i`; our minted index rides in
/// `client_order_index` only, as Lighter reports it.
fn native(i: usize) -> String {
    (900_001 + i).to_string()
}
/// One private-stream frame carrying `rows` (each `(order_index, client_index, status)`).
fn stream(e: &mut Engine<Lighter>, s: SocketId, now: f64, rows: &[(&str, Option<&str>, &str)]) {
    let rows: Vec<Value> = rows
        .iter()
        .map(|(id, client, status)| {
            let filled = if *status == "filled" { "0.2" } else { "0" };
            let mut row = json!({"order_index":id,"market_id":1,"status":status,"initial_base_amount":"0.2","filled_base_amount":filled,"price":"90"});
            if let Some(client) = client {
                row["client_order_index"] = json!(client);
            }
            row
        })
        .collect();
    let frame = json!({"channel":"account_all_orders:718895","orders":{"1":rows}});
    message(e, s, now, &frame.to_string());
}
/// A complete active-orders answer; each row is `(order_index, client_order_index)`.
fn snapshot(rows: &[(String, &str)]) -> String {
    let rows: Vec<Value> = rows
        .iter()
        .map(|(id, client)| json!({"order_index":id,"client_order_index":client,"market_id":1,"status":"open","type":"limit","time_in_force":1,"is_ask":false,"initial_base_amount":"0.2","filled_base_amount":"0","remaining_base_amount":"0.2","price":"90"}))
        .collect();
    json!({"code":200,"orders":rows}).to_string()
}

#[test]
fn limit_with_sl_and_tp_is_one_otoco_transaction_parent_then_sl_then_tp() {
    let (mut e, _, mut t) = ready_grouped();
    let send = submit(&mut e, &mut t, vec![grouped()]);
    assert_eq!(param(&send, "tx_type"), "28");
    let tx = wire(&send);
    assert_eq!(tx["GroupingType"], 3);
    let orders = tx["Orders"].as_array().unwrap();
    assert_eq!(orders.len(), 3);
    assert_eq!(
        (orders[0]["IsAsk"].clone(), orders[0]["Type"].clone()),
        (json!(0), json!(0))
    );
    assert!(orders[0]["BaseAmount"].as_u64().unwrap() > 0);
    for (leg, kind, trigger) in [(&orders[1], 2, 8_000), (&orders[2], 4, 10_000)] {
        assert_eq!(leg["IsAsk"], 1, "opposite side");
        assert_eq!(leg["Type"], kind);
        assert_eq!(leg["BaseAmount"], 0, "children close the filled parent");
        assert_eq!(leg["ReduceOnly"], 1);
        assert_eq!(leg["TimeInForce"], 0, "immediate or cancel");
        assert_eq!(leg["TriggerPrice"], trigger);
        assert!(leg["Price"].as_u64().unwrap() > 0, "execution guard price");
    }
}

#[test]
fn stop_loss_only_is_one_oto_transaction() {
    let (mut e, _, mut t) = ready_grouped();
    let mut entry = grouped();
    entry.take_profit = None;
    let send = submit(&mut e, &mut t, vec![entry]);
    let tx = wire(&send);
    assert_eq!(param(&send, "tx_type"), "28");
    assert_eq!(tx["GroupingType"], 1);
    assert_eq!(tx["Orders"].as_array().unwrap().len(), 2);
}

#[test]
fn a_multi_lot_parent_or_invalid_trigger_is_refused_before_any_request() {
    for bad in [
        json!({"symbol":"ETH","type":"limit","side":"buy","amount":1_500_000,"price":90,"stopLoss":80}),
        json!({"symbol":"ETH","type":"limit","side":"buy","amount":0.2,"price":90,"stopLoss":-1}),
    ] {
        let (mut e, _, mut t) = ready_grouped();
        e.handle(
            NOW,
            Event::Command(Command::PlaceOrders {
                command: 7,
                orders: vec![order(bad.clone())],
            }),
        );
        let out = drain(&mut e, &mut t);
        assert!(!out.iter().any(|a| matches!(a, Action::Http(_))), "{bad}");
        let failed = terminals(&out, 7);
        assert!(
            matches!(&failed[..], [Notice::CommandFailed { error, .. }] if error.outcome == Some(Outcome::NotSent)),
            "{bad}: {failed:?}"
        );
    }
}

#[test]
fn market_entry_protections_keep_their_separate_transactions() {
    let (mut e, _, mut t) = ready_grouped();
    let mut entry = grouped();
    entry.kind = OrderType::Market;
    entry.price = None;
    let send = submit(&mut e, &mut t, vec![entry]);
    assert_eq!(param(&send, "tx_type"), "14");
}

#[test]
fn every_leg_proven_by_the_stream_completes_with_all_ids_parent_first() {
    let (mut e, s, mut t) = ready_grouped();
    let send = submit(&mut e, &mut t, vec![grouped()]);
    let legs = ids(&send);
    assert!(
        terminals(&ack(&mut e, &mut t, &send), 7).is_empty(),
        "an ACK alone is not Done"
    );
    stream(
        &mut e,
        s,
        NOW + 1.0,
        &[
            (&native(0), Some(&legs[0]), "open"),
            (&native(1), Some(&legs[1]), "pending"),
            (&native(2), Some(&legs[2]), "pending"),
        ],
    );
    let out = advance(&mut e, &mut t, NOW + 2.0);
    let done = terminals(&out, 7);
    assert!(
        matches!(&done[..], [Notice::CommandDone { result, .. }] if serde_json::from_str::<Vec<String>>(result).unwrap() == legs),
        "{done:?}"
    );
    assert_eq!(count(&out, "sendTx"), 0);
}

/// The owner of the private stream (the worker, or the server signing for the user) proves a
/// group from it alone; only a frame-fed engine reads the legs by client index (TEAL-1278).
#[test]
fn an_engine_with_a_stream_never_reads_a_groups_legs() {
    let (mut e, _, mut t) = ready_grouped();
    let send = submit(&mut e, &mut t, vec![grouped()]);
    let mut out = ack(&mut e, &mut t, &send);
    out.extend(advance(&mut e, &mut t, NOW + BOUND));
    assert_eq!(count(&out, "client_order_indexes="), 0, "{out:?}");
    assert_eq!(count(&out, "/api/v1/tx?"), 0, "{out:?}");
    assert!(
        matches!(&terminals(&out, 7)[..], [Notice::CommandFailed { error, .. }]
            if error.outcome == Some(Outcome::Unknown)),
        "{out:?}"
    );
}

#[test]
fn two_of_three_legs_never_release_and_the_bound_reports_unknown_with_every_id() {
    let (mut e, s, mut t) = ready_grouped();
    let send = submit(&mut e, &mut t, vec![grouped()]);
    let legs = ids(&send);
    let mut out = ack(&mut e, &mut t, &send);
    stream(
        &mut e,
        s,
        NOW + 1.0,
        &[
            (&native(0), Some(&legs[0]), "open"),
            (&native(1), Some(&legs[1]), "pending"),
        ],
    );
    out.extend(advance(&mut e, &mut t, NOW + BOUND - 100.0));
    assert!(
        terminals(&out, 7).is_empty(),
        "a partial sighting never releases"
    );
    out.extend(advance(&mut e, &mut t, NOW + BOUND + 1_000.0));
    let failed = terminals(&out, 7);
    let [Notice::CommandFailed { error, .. }] = &failed[..] else {
        panic!("one terminal expected: {failed:?}");
    };
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    for leg in &legs {
        assert!(error.message.contains(leg.as_str()), "{}", error.message);
    }
    assert_eq!(count(&out, "sendTx"), 0, "nothing is replayed");
}

#[test]
fn ready_handler_seals_an_unproven_settled_group_as_unknown_with_every_id() {
    // 8x5tm1/dazzy3 pin: a released settled Plan has no bound left, so the ready
    // handler must end it even when the proof set is incomplete (stream lost).
    let (mut e, s, mut t) = ready_grouped();
    let send = submit(&mut e, &mut t, vec![grouped()]);
    let legs = ids(&send);
    let mut out = ack(&mut e, &mut t, &send);
    stream(
        &mut e,
        s,
        NOW + 1.0,
        &[(&native(0), Some(&legs[0]), "open")],
    );
    e.handle(
        NOW + 2.0,
        Event::WsClosed {
            socket: s,
            code: 1006,
        },
    );
    out.extend(advance(&mut e, &mut t, NOW + 3.0));
    let failed = terminals(&out, 7);
    let [Notice::CommandFailed { error, .. }] = &failed[..] else {
        panic!("the ready handler must seal exactly once: {failed:?}");
    };
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert!(legs.iter().all(|leg| error.message.contains(leg.as_str())));
    // Never parked: nothing further happens at or past the original bound.
    let later = advance(&mut e, &mut t, NOW + BOUND * 3.0);
    assert!(terminals(&later, 7).is_empty());
    assert_eq!(count(&later, "sendTx"), 0);
}

#[test]
fn grouped_5xx_and_nonce_refusal_are_unknown_and_never_resent() {
    for (status, body) in [
        (503, r#"{"code":500,"message":"unavailable"}"#),
        (400, r#"{"code":21104,"message":"invalid nonce"}"#),
    ] {
        let (mut e, _, mut t) = ready_grouped();
        let send = submit(&mut e, &mut t, vec![grouped()]);
        reply(&mut e, &send, status, body);
        let out = advance(&mut e, &mut t, NOW + BOUND * 2.0);
        let failed = terminals(&out, 7);
        assert!(
            matches!(&failed[..], [Notice::CommandFailed { error, .. }] if error.outcome == Some(Outcome::Unknown)),
            "{status}: {failed:?}"
        );
        assert_eq!(
            count(&out, "sendTx"),
            0,
            "{status}: no second grouped submission"
        );
    }
}

/// How the separate placement after an acknowledged group ends.
#[derive(Clone, Copy)]
enum After {
    /// A definitive refusal the venue never retries.
    Refused,
    /// A first 21104, whose fresh-nonce read then fails before any resend.
    StaleNonceThenReadFails,
    /// A first 21104, whose fresh-nonce read is then lost in transport.
    StaleNonceThenReadLost,
    /// A first 21104, then its fresh-nonce resend's reply proves nothing (23000).
    StaleNonceThenUnknown,
    /// An HTTP 503 the engine seals as Unknown without the venue's terminal.
    Unavailable,
    /// The signer refuses the separate placement before any release.
    SignerRefuses,
    /// A first 21104, then the signer refuses its fresh-nonce resend.
    StaleNonceThenSignerRefuses,
    /// The remaining legs are proved while the separate placement is in flight,
    /// then it gets an HTTP 503.
    ProvedThenUnavailable,
}
struct Ending {
    legs: Vec<String>,
    plain: String,
    plain_sends: usize,
    error: safe_cex_engine::VenueError,
    placed_telemetry: Vec<String>,
}
/// The JSON id list after `label` in `message`, empty when absent.
fn listed(message: &str, label: &str) -> Vec<String> {
    message
        .split_once(label)
        .map(|(_, rest)| {
            serde_json::Deserializer::from_str(rest)
                .into_iter::<Vec<String>>()
                .next()
                .unwrap()
                .unwrap()
        })
        .unwrap_or_default()
}
fn unknown_listed(error: &safe_cex_engine::VenueError) -> Vec<String> {
    listed(&error.message, "unknown order indexes: ")
}
fn placed_listed(error: &safe_cex_engine::VenueError) -> Vec<String> {
    listed(&error.message, "previously placed order indexes: ")
}

/// Places an acknowledged group then a separate limit that ends as `after`;
/// `proven` legs reach the stream first. Counts every submission it answers.
fn group_then_separate_placement(proven: usize, after: After) -> Ending {
    let refuse = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (mut e, s, mut t) = {
        let mut opts = options();
        opts.testnet = true;
        let mut e = engine(opts);
        let inner = e.signer().unwrap();
        e.set_signer(Some(std::sync::Arc::new(
            safe_cex_engine::test_support::RefusingSigner {
                inner,
                refuse: refuse.clone(),
            },
        )))
        .unwrap();
        ready_engine_meta(e, META)
    };
    let plain = order(json!({"symbol":"BTC","type":"limit","side":"buy","amount":0.1,"price":90}));
    let send = submit(&mut e, &mut t, vec![grouped(), plain]);
    let legs = ids(&send);
    let mut out = ack(&mut e, &mut t, &send);
    let rows: Vec<(String, String)> = legs
        .iter()
        .take(proven)
        .enumerate()
        .map(|(i, leg)| (native(i), leg.clone()))
        .collect();
    let rows: Vec<(&str, Option<&str>, &str)> = rows
        .iter()
        .map(|(id, leg)| (id.as_str(), Some(leg.as_str()), "open"))
        .collect();
    stream(&mut e, s, NOW + 1.0, &rows);
    if matches!(after, After::SignerRefuses) {
        refuse.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    let mut all = out.clone();
    let mut plain_indexes = Vec::new();
    let mut nonce_refused = false;
    let mut at = NOW + 2.0;
    let error = loop {
        let fired = advance(&mut e, &mut t, at);
        all.extend(fired.iter().cloned());
        out.extend(fired);
        if let Some(Notice::CommandFailed { error, .. }) = terminals(&out, 7).into_iter().next() {
            break error;
        }
        if let Some(nonce) = find(&out, "nextNonce") {
            if nonce_refused && matches!(after, After::StaleNonceThenReadLost) {
                e.handle(
                    at,
                    Event::HttpFailed {
                        request: nonce.id,
                        error: "transport lost",
                    },
                );
            } else if nonce_refused {
                reply_at(
                    &mut e,
                    at,
                    &nonce,
                    500,
                    r#"{"code":500,"message":"unavailable"}"#,
                );
            } else {
                reply_at(&mut e, at, &nonce, 200, r#"{"code":200,"nonce":20}"#);
            }
        } else if let Some(send) = find(&out, "sendTx") {
            plain_indexes.push(wire(&send)["ClientOrderIndex"].to_string());
            let (status, body) = match after {
                After::Refused => (
                    400,
                    r#"{"code":21701,"message":"invalid order base amount"}"#,
                ),
                After::StaleNonceThenReadFails | After::StaleNonceThenReadLost => {
                    nonce_refused = true;
                    (400, r#"{"code":21104,"message":"invalid nonce"}"#)
                }
                After::StaleNonceThenUnknown if plain_indexes.len() == 1 => {
                    (400, r#"{"code":21104,"message":"invalid nonce"}"#)
                }
                After::StaleNonceThenUnknown => (400, r#"{"code":23000,"message":"busy"}"#),
                After::StaleNonceThenSignerRefuses => {
                    refuse.store(true, std::sync::atomic::Ordering::SeqCst);
                    (400, r#"{"code":21104,"message":"invalid nonce"}"#)
                }
                After::SignerRefuses => unreachable!("the signer refuses before release"),
                After::Unavailable => (503, r#"{"code":500,"message":"unavailable"}"#),
                After::ProvedThenUnavailable => {
                    let late: Vec<(String, String)> = legs
                        .iter()
                        .enumerate()
                        .skip(proven)
                        .map(|(i, leg)| (native(i), leg.clone()))
                        .collect();
                    let late: Vec<(&str, Option<&str>, &str)> = late
                        .iter()
                        .map(|(id, leg)| (id.as_str(), Some(leg.as_str()), "open"))
                        .collect();
                    stream(&mut e, s, at, &late);
                    (503, r#"{"code":500,"message":"unavailable"}"#)
                }
            };
            reply_at(&mut e, at, &send, status, body);
        }
        out = drain_at(&mut e, &mut t, at);
        all.extend(out.iter().cloned());
        at += 50.0;
        assert!(at < NOW + BOUND, "no terminal: {out:?}");
    };
    all.extend(advance(&mut e, &mut t, at + BOUND * 2.0));
    plain_indexes.dedup();
    assert!(
        plain_indexes.len() <= 1,
        "one separate placement: {plain_indexes:?}"
    );
    let plain_sends = count(&all, "sendTx");
    let placed_telemetry = all
        .iter()
        .filter_map(|a| match a {
            Action::Notice(Notice::Event(event)) if event.code == "order.outcome_unknown" => event
                .fields
                .iter()
                .find(|(k, _)| *k == "placedOrderIds")
                .map(|(_, v)| {
                    v.as_str()
                        .unwrap()
                        .split(',')
                        .filter(|id| !id.is_empty())
                        .map(String::from)
                        .collect::<Vec<_>>()
                }),
            _ => None,
        })
        .reduce(|_, latest| latest)
        .unwrap_or_default();
    Ending {
        legs,
        plain: plain_indexes.pop().unwrap_or_default(),
        plain_sends,
        error,
        placed_telemetry,
    }
}

/// TEAL-913: a refusal after an acknowledged group whose legs the stream has not
/// proved is Unknown, listing exactly those legs as unknown and the proved one as
/// placed; the refused order is neither, and is never resent.
#[test]
fn a_refusal_after_an_unproven_acknowledged_group_is_unknown_with_its_legs() {
    for after in [
        After::Refused,
        After::StaleNonceThenReadFails,
        After::StaleNonceThenReadLost,
    ] {
        let end = group_then_separate_placement(1, after);
        let message = &end.error.message;
        assert_eq!(end.error.outcome, Some(Outcome::Unknown), "{message}");
        assert_eq!(unknown_listed(&end.error), end.legs[1..], "{message}");
        assert_eq!(placed_listed(&end.error), end.legs[..1], "{message}");
        assert!(!message.contains(end.plain.as_str()), "{message}");
        assert_eq!(end.placed_telemetry, end.legs[..1], "{message}");
        assert_eq!(end.plain_sends, 1, "the separate placement is sent once");
    }
}

/// Control: once every group leg is proved, the same refusal stays partial.
#[test]
fn a_refusal_after_a_fully_proven_group_stays_partial() {
    for after in [After::Refused, After::StaleNonceThenReadFails] {
        let end = group_then_separate_placement(3, after);
        assert_eq!(end.error.outcome, None, "{}", end.error.message);
        assert!(
            unknown_listed(&end.error).is_empty(),
            "{}",
            end.error.message
        );
        assert_eq!(end.plain_sends, 1, "the separate placement is sent once");
    }
}

/// A signer refusal is NotSent: the separate placement never reached the wire,
/// so only the unproven legs are unknown, on a first attempt or a nonce resend.
#[test]
fn a_signer_refusal_after_an_unproven_group_lists_only_its_legs_unknown() {
    for (after, sends) in [
        (After::SignerRefuses, 0),
        (After::StaleNonceThenSignerRefuses, 1),
    ] {
        let end = group_then_separate_placement(1, after);
        let message = &end.error.message;
        assert_eq!(end.error.outcome, Some(Outcome::Unknown), "{message}");
        assert_eq!(unknown_listed(&end.error), end.legs[1..], "{message}");
        assert_eq!(placed_listed(&end.error), end.legs[..1], "{message}");
        assert_eq!(end.plain_sends, sends, "{message}");
    }
}

/// A fresh-nonce resend is a new transaction: once its reply proves nothing, the
/// earlier refusal no longer clears the order, which is unknown with the legs.
#[test]
fn an_unknown_resend_after_a_nonce_refusal_lists_the_order_unknown() {
    let end = group_then_separate_placement(1, After::StaleNonceThenUnknown);
    let message = &end.error.message;
    assert_eq!(end.error.outcome, Some(Outcome::Unknown), "{message}");
    let mut unknown = end.legs[1..].to_vec();
    unknown.push(end.plain.clone());
    assert_eq!(unknown_listed(&end.error), unknown, "{message}");
    assert_eq!(placed_listed(&end.error), end.legs[..1], "{message}");
    assert_eq!(end.plain_sends, 2, "one fresh-nonce resend, never a third");
}

/// An engine-sealed 503 never reaches the venue's terminal: the staged words
/// still list the unproven legs and the submission as unknown, and telemetry
/// reports only the proved leg as placed.
#[test]
fn an_engine_sealed_503_after_an_unproven_group_lists_its_legs_unknown() {
    let end = group_then_separate_placement(1, After::Unavailable);
    let message = &end.error.message;
    assert_eq!(end.error.outcome, Some(Outcome::Unknown), "{message}");
    let mut unknown = end.legs[1..].to_vec();
    unknown.push(end.plain.clone());
    assert_eq!(unknown_listed(&end.error), unknown, "{message}");
    assert_eq!(placed_listed(&end.error), end.legs[..1], "{message}");
    assert_eq!(end.placed_telemetry, end.legs[..1], "{message}");
    assert_eq!(end.plain_sends, 1, "an uncertain placement is never resent");

    let proven = group_then_separate_placement(3, After::Unavailable);
    assert_eq!(
        unknown_listed(&proven.error),
        std::slice::from_ref(&proven.plain),
        "{}",
        proven.error.message
    );
    assert_eq!(
        proven.placed_telemetry, proven.legs,
        "{}",
        proven.error.message
    );
    assert_eq!(
        proven.plain_sends, 1,
        "an uncertain placement is never resent"
    );
}

/// A leg proved while the separate placement is in flight restages the words:
/// its engine-sealed 503 lists only that placement unknown, never the proved leg.
#[test]
fn a_leg_proved_during_the_separate_submission_leaves_the_unknown_list() {
    let end = group_then_separate_placement(1, After::ProvedThenUnavailable);
    let message = &end.error.message;
    assert_eq!(end.error.outcome, Some(Outcome::Unknown), "{message}");
    assert_eq!(
        unknown_listed(&end.error),
        std::slice::from_ref(&end.plain),
        "{message}"
    );
    assert_eq!(placed_listed(&end.error), end.legs, "{message}");
    assert_eq!(end.placed_telemetry, end.legs, "{message}");
    assert_eq!(end.plain_sends, 1, "an uncertain placement is never resent");
}

#[test]
fn cancel_or_amend_of_a_pending_group_leg_is_refused_before_any_request() {
    let (mut e, _, mut t) = ready_grouped();
    let send = submit(&mut e, &mut t, vec![grouped()]);
    let legs = ids(&send);
    ack(&mut e, &mut t, &send);
    e.handle(
        NOW + 1.0,
        Event::Command(Command::CancelOrders {
            command: 8,
            ids: vec![legs[1].clone()],
        }),
    );
    e.handle(
        NOW + 1.0,
        Event::Command(Command::AmendOrder {
            command: 9,
            id: legs[0].clone(),
            price: Some(91.0),
            amount: None,
        }),
    );
    let out = drain_at(&mut e, &mut t, NOW + 1.0);
    assert!(!out.iter().any(|a| matches!(a, Action::Http(_))));
    for command in [8, 9] {
        let failed = terminals(&out, command);
        assert!(
            matches!(&failed[..], [Notice::CommandFailed { error, .. }] if error.outcome == Some(Outcome::NotSent) && error.message.contains("awaiting confirmation of its grouped placement")),
            "{command}: {failed:?}"
        );
    }
}

#[test]
fn a_later_complete_snapshot_reconciles_an_unknown_group_into_the_store() {
    let (mut e, _, mut t) = ready_grouped();
    let send = submit(&mut e, &mut t, vec![grouped()]);
    let legs = ids(&send);
    let mut out = ack(&mut e, &mut t, &send);
    out.extend(advance(&mut e, &mut t, NOW + BOUND + 1_000.0));
    assert!(
        matches!(&terminals(&out, 7)[..], [Notice::CommandFailed { error, .. }] if error.outcome == Some(Outcome::Unknown))
    );
    let now = NOW + BOUND + 2_000.0;
    let read = find(&out, "accountActiveOrders")
        .or_else(|| find(&advance(&mut e, &mut t, now), "accountActiveOrders"))
        .expect("the Unknown group schedules a reconciling orders snapshot");
    let rows: Vec<(String, &str)> = (0..3).map(|i| (native(i), legs[i].as_str())).collect();
    reply_at(&mut e, now, &read, 200, &snapshot(&rows));
    let mut stored: Vec<String> = e.store().orders().iter().map(|o| o.id.clone()).collect();
    stored.sort();
    assert_eq!(
        stored,
        vec![native(0), native(1), native(2)],
        "the store is exactly the reconciling snapshot"
    );
    let next = advance(&mut e, &mut t, now + BOUND);
    assert!(
        terminals(&next, 7).is_empty(),
        "the Unknown group never turns into Done"
    );
}

#[test]
fn a_snapshot_missing_one_leg_reports_it_missing_and_never_done() {
    let (mut e, _, mut t) = ready_grouped();
    let send = submit(&mut e, &mut t, vec![grouped()]);
    let legs = ids(&send);
    let mut out = ack(&mut e, &mut t, &send);
    out.extend(advance(&mut e, &mut t, NOW + BOUND + 1_000.0));
    let now = NOW + BOUND + 2_000.0;
    let read = find(&out, "accountActiveOrders")
        .or_else(|| find(&advance(&mut e, &mut t, now), "accountActiveOrders"))
        .expect("reconciling orders snapshot");
    reply_at(
        &mut e,
        now,
        &read,
        200,
        &snapshot(&[(native(0), &legs[0]), (native(1), &legs[1])]),
    );
    assert!(e.store().order(&native(0)).is_some());
    assert!(
        e.store().order(&native(2)).is_none() && e.store().order(&legs[2]).is_none(),
        "the missing take profit is not invented"
    );
    let later = advance(&mut e, &mut t, now + BOUND);
    assert!(terminals(&later, 7).is_empty(), "no Done after the Unknown");
    assert!(
        terminals(&out, 7)
            .iter()
            .all(|n| matches!(n, Notice::CommandFailed { error, .. } if error.outcome == Some(Outcome::Unknown)))
    );
}

#[test]
fn a_native_index_equal_to_a_leg_client_index_never_proves_it() {
    // dazzy3: native order indexes and minted client indexes share the u64 space.
    let (mut e, s, mut t) = ready_grouped();
    let send = submit(&mut e, &mut t, vec![grouped()]);
    let legs = ids(&send);
    let mut out = ack(&mut e, &mut t, &send);
    stream(
        &mut e,
        s,
        NOW + 1.0,
        &[
            (&native(0), Some(&legs[0]), "open"),
            (&native(1), Some(&legs[1]), "pending"),
            // An unrelated order whose NATIVE index coincides with the TP's client index.
            (&legs[2], Some("123"), "open"),
        ],
    );
    out.extend(advance(&mut e, &mut t, NOW + BOUND - 100.0));
    assert!(
        terminals(&out, 7).is_empty(),
        "a coincident native index never releases"
    );
    out.extend(advance(&mut e, &mut t, NOW + BOUND + 1_000.0));
    assert!(
        matches!(&terminals(&out, 7)[..], [Notice::CommandFailed { error, .. }] if error.outcome == Some(Outcome::Unknown)),
        "{:?}",
        terminals(&out, 7)
    );
}

#[test]
fn a_complete_snapshot_with_client_indexes_proves_the_group() {
    let (mut e, _, mut t) = ready_grouped();
    let send = submit(&mut e, &mut t, vec![grouped()]);
    let legs = ids(&send);
    let out = ack(&mut e, &mut t, &send);
    let read = find(&out, "accountActiveOrders").expect("the ACK refreshes active orders");
    let rows: Vec<(String, &str)> = (0..3).map(|i| (native(i), legs[i].as_str())).collect();
    reply_at(&mut e, NOW + 1.0, &read, 200, &snapshot(&rows));
    let done = terminals(&advance(&mut e, &mut t, NOW + 2.0), 7);
    assert!(
        matches!(&done[..], [Notice::CommandDone { result, .. }] if serde_json::from_str::<Vec<String>>(result).unwrap() == legs),
        "{done:?}"
    );
}

#[test]
fn a_snapshot_row_still_in_progress_proves_no_leg() {
    let (mut e, _, mut t) = ready_grouped();
    let send = submit(&mut e, &mut t, vec![grouped()]);
    let legs = ids(&send);
    let out = ack(&mut e, &mut t, &send);
    let read = find(&out, "accountActiveOrders").expect("the ACK refreshes active orders");
    let rows: Vec<(String, &str)> = (0..3).map(|i| (native(i), legs[i].as_str())).collect();
    let body = snapshot(&rows).replacen(r#""status":"open""#, r#""status":"in-progress""#, 1);
    assert!(body.contains("in-progress"));
    reply_at(&mut e, NOW + 1.0, &read, 200, &body);
    let actions = advance(&mut e, &mut t, NOW + 2.0);
    assert!(terminals(&actions, 7).is_empty(), "{actions:?}");
    let accepted = legs[1..].iter().map(|leg| ("order.accepted", leg.clone()));
    assert_eq!(order_decisions(&actions), accepted.collect::<Vec<_>>());
}

/// TEALSTREET-NEXT-FC5 review: a separate placement that exhausts its 21104 retry
/// after an acknowledged, unproven group must not tell the user to try again, nor
/// carry the expected-refusal cause: the group's legs may have landed.
#[test]
fn a_final_nonce_refusal_after_an_acknowledged_group_never_says_try_again() {
    let (mut e, _, mut t) = ready_grouped();
    let plain = order(json!({"symbol":"BTC","type":"limit","side":"buy","amount":0.1,"price":90}));
    let send = submit(&mut e, &mut t, vec![grouped(), plain]);
    assert_eq!(ids(&send).len(), 3, "the group goes first");
    let mut out = ack(&mut e, &mut t, &send);
    let refused = r#"{"code":21104,"message":"invalid nonce"}"#;
    let mut sends = 0;
    let mut at = NOW;
    let error = loop {
        out.extend(advance(&mut e, &mut t, at));
        if let Some(Notice::CommandFailed { error, .. }) = terminals(&out, 7).into_iter().next() {
            break error;
        }
        if let Some(nonce) = find(&out, "nextNonce") {
            reply_at(&mut e, at, &nonce, 200, r#"{"code":200,"nonce":20}"#);
        } else if let Some(send) = find(&out, "sendTx") {
            sends += 1;
            assert!(sends <= 2, "never a third send: {out:?}");
            reply_at(&mut e, at, &send, 200, refused);
        }
        out = drain_at(&mut e, &mut t, at);
        at += 50.0;
        assert!(at < NOW + BOUND, "no terminal: {out:?}");
    };
    assert_eq!(sends, 2, "one fresh-nonce retry of the separate placement");
    assert_eq!(error.cause_code, None, "{error:?}");
    assert!(!error.message.contains("Try again"), "{error:?}");
}

fn order_decisions(actions: &[Action]) -> Vec<(&'static str, String)> {
    use safe_cex_engine::log::{Value as Field, code};
    actions
        .iter()
        .filter_map(|action| match action {
            Action::Notice(Notice::Event(event))
                if matches!(event.code, code::ORDER_ACCEPTED | code::ORDER_REJECTED) =>
            {
                event.fields.iter().find_map(|(name, value)| match value {
                    Field::Str(id) if *name == "orderId" => Some((event.code, id.to_string())),
                    _ => None,
                })
            }
            _ => None,
        })
        .collect()
}

/// A refused group once finished as placed: a cancelled leg's row counted as proof it was live.
#[test]
fn each_grouped_leg_is_decided_under_the_id_its_placement_returned() {
    let ioc = || PlaceOrderOpts {
        time_in_force: Some(safe_cex_engine::model::TimeInForce::ImmediateOrCancel),
        ..grouped()
    };
    for (entry, statuses, expected) in [
        (grouped(), ["open", "open", "open"], ["order.accepted"; 3]),
        // An IOC entry that ends unfilled never rested, unlike a resting one that expires.
        (
            ioc(),
            ["canceled-expired", "canceled-child", "canceled-child"],
            ["order.rejected"; 3],
        ),
        (
            ioc(),
            ["canceled", "canceled-child", "canceled-child"],
            ["order.rejected"; 3],
        ),
        (
            ioc(),
            ["filled", "pending", "pending"],
            ["order.accepted"; 3],
        ),
        (
            grouped(),
            ["canceled-expired", "canceled-child", "canceled-child"],
            ["order.accepted", "order.rejected", "order.rejected"],
        ),
        (
            grouped(),
            ["canceled-post-only", "canceled-child", "canceled-child"],
            ["order.rejected"; 3],
        ),
        (
            grouped(),
            ["open", "open", "canceled-reduce-only"],
            ["order.accepted", "order.accepted", "order.rejected"],
        ),
    ] {
        let (mut e, s, mut t) = ready_grouped();
        let send = submit(&mut e, &mut t, vec![entry]);
        let legs = ids(&send);
        ack(&mut e, &mut t, &send);
        // Not decided yet: neither an event nor proof.
        stream(
            &mut e,
            s,
            NOW + 50.0,
            &[(&native(0), Some(&legs[0]), "in-progress")],
        );
        let undecided = drain(&mut e, &mut t);
        assert_eq!(order_decisions(&undecided), []);
        assert!(terminals(&undecided, 7).is_empty());
        for (i, leg) in legs.iter().enumerate() {
            stream(
                &mut e,
                s,
                NOW + 100.0 + i as f64,
                &[(&native(i), Some(leg), statuses[i])],
            );
        }
        let actions = drain(&mut e, &mut t);
        let named: Vec<_> = expected.into_iter().zip(legs.iter().cloned()).collect();
        assert_eq!(order_decisions(&actions), named, "{statuses:?}");
        // The user hears of an entry once, never of legs that only ended with it.
        let told = actions.iter().filter(|action| {
            matches!(action, Action::Notice(Notice::Event(event))
                if event.code == "order.rejected" && event.level == safe_cex_engine::Level::Error)
        });
        let refused = expected
            .iter()
            .zip(statuses)
            .filter(|(code, status)| **code == "order.rejected" && *status != "canceled-child");
        assert_eq!(told.count(), refused.count(), "{statuses:?}");
        assert!(matches!(
            terminals(&actions, 7)[..],
            [Notice::CommandDone { .. }]
        ));
    }
}
