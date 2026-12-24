//! AGT-333 through the real OKX engine: TP/SL legs placed with an order, and
//! a full-position leg that joins another login's held algo. Receipts,
//! completions, `OrderTriggered` notices and fills go through the same ledger
//! calls the account actor makes, for the placing login and for a second login
//! sharing the venue account.
//!
//! This SDK never sends OKX `attachAlgoOrds`: an order's stop-loss and
//! take-profit are their own `order-algo` writes, so each leg's `algoId` is in
//! its own acknowledgement. The acks follow OKX's published "Place order",
//! "Place algo order" and "Amend algo order" responses; the triggered child is
//! the published `orders` push example with only the documented triggered-child
//! fields changed (as in `venues/okx/tests/account.rs`). Docs-derived, not live
//! captures.
#![cfg(not(target_arch = "wasm32"))]
#![allow(dead_code)]

#[path = "../../../venues/okx/tests/support/mod.rs"]
mod support;

use safe_cex_engine::{Action, Command, Engine, Event, Fill, Method, Notice};
use safe_cex_native::own_placements::{JoinCommand, OwnPlacements, leg_kinds};
use safe_cex_venue_okx::Okx;
use support::*;

const SYMBOL: &str = "BTCUSDT";
const SL_ALGO: &str = "452197707845865000";
const TP_ALGO: &str = "452197707845865001";
const CHILD: &str = "452197707845865472";

/// OKX's published `orders` push example as a filled stop-market child of
/// `algo` (`algoId` and its `algoClOrdId`, `source` 7, `ordType` market), as
/// in the venue tests.
fn triggered_child(algo: &str, client: &str) -> String {
    format!(
        r#"{{"arg":{{"channel":"orders","instType":"SWAP","instId":"BTC-USDT-SWAP","uid":"614488474791936"}},"data":[{{"accFillSz":"1","algoClOrdId":"{client}","algoId":"{algo}","amendResult":"","amendSource":"","avgPx":"31527.1","cancelSource":"","category":"normal","ccy":"","clOrdId":"","code":"0","cTime":"1654084334977","execType":"T","fee":"-0.02522168","feeCcy":"USDT","fillFee":"-0.02522168","fillFeeCcy":"USDT","fillNotionalUsd":"31.50818374","fillPx":"31527.1","fillSz":"1","fillPnl":"0.01","fillTime":"1654084353263","instId":"BTC-USDT-SWAP","instType":"SWAP","lever":"10","msg":"","notionalUsd":"31.50818374","ordId":"{CHILD}","ordType":"market","pnl":"0","posSide":"net","px":"","rebate":"0","rebateCcy":"USDT","reduceOnly":"true","reqId":"","side":"sell","attachAlgoClOrdId":"","slOrdPx":"","slTriggerPx":"","slTriggerPxType":"last","source":"7","state":"filled","stpId":"","stpMode":"","sz":"1","tag":"","tdMode":"cross","tgtCcy":"","tpOrdPx":"","tpTriggerPx":"","tpTriggerPxType":"last","attachAlgoOrds":[],"tradeId":"242589207","uTime":"1654084353264","isTpLimit":"false","linkedAlgoOrd":{{"algoId":""}}}}]}}"#
    )
}

type Socket = safe_cex_engine::SocketId;

/// A ready account with authenticated private and business sockets.
fn ready() -> (Engine<Okx>, Socket, Socket) {
    let mut e = engine(FixtureOptions {
        key: Some("test-key".into()),
        secret: Some("test-secret".into()),
        passphrase: Some("test-passphrase".into()),
        ..FixtureOptions::default()
    });
    e.start(0.0);
    let a = take_http(&mut prepared(&mut e, 0.0));
    reply(&mut e, &a, &envelope(MARKET), 1.0);
    let mut initial = prepared(&mut e, 1.0);
    let a = take_http(&mut initial);
    reply(&mut e, &a, &envelope(TICKER), 2.0);
    initial.extend(prepared(&mut e, 2.0));
    let socket = |actions: &[Action], suffix: &str| {
        actions.iter().find_map(|a| match a {
            Action::WsConnect { socket, url, .. } if url.ends_with(suffix) => Some(*socket),
            _ => None,
        })
    };
    let business = socket(&initial, "/business").unwrap();
    let config = initial
        .iter()
        .find(|a| is_get(a, "/api/v5/account/config"))
        .unwrap();
    reply(
        &mut e,
        config,
        &envelope(r#"{"posMode":"net_mode","acctLv":"2"}"#),
        3.0,
    );
    let mut reads = prepared(&mut e, 3.0);
    let private = socket(&reads, "/private").unwrap();
    for socket in [private, business] {
        e.handle(4.0, Event::WsOpened { socket });
        reads.extend(prepared(&mut e, 4.0));
        ws(&mut e, socket, r#"{"event":"login","code":"0","msg":""}"#);
        let subscribed = prepared(&mut e, 4.0);
        reads.extend(release_paced(&mut e, 4.0, subscribed));
    }
    while let Some(a) = reads.pop() {
        let Action::Http(r) = &a else {
            continue;
        };
        let body = if r.url.contains("account-position-risk") {
            envelope(r#"{"balData":[{"ccy":"USDT","eq":"5000"}]}"#)
        } else {
            envelope("")
        };
        reply(&mut e, &a, &body, 5.0);
        reads.extend(prepared(&mut e, 5.0));
    }
    (e, private, business)
}

fn place(e: &mut Engine<Okx>, order: &str) -> Vec<Action> {
    e.handle(
        6.0,
        Event::Command(Command::PlaceOrders {
            command: 1,
            orders: vec![serde_json::from_str(order).unwrap()],
        }),
    );
    prepared(e, 6.0)
}

fn write(actions: &[Action]) -> &Action {
    actions
        .iter()
        .find(|a| matches!(a, Action::Http(r) if r.method != Method::Get))
        .unwrap_or_else(|| panic!("a write: {actions:?}"))
}

/// Answer each write with its ack in turn; every action the command produced.
fn acknowledge(e: &mut Engine<Okx>, mut out: Vec<Action>, acks: &[(&str, &str)]) -> Vec<Action> {
    let mut all = out.clone();
    for (index, (path, ack)) in acks.iter().enumerate() {
        let request = write(&out).clone();
        assert!(
            matches!(&request, Action::Http(r) if r.url.contains(path)),
            "{path}: {request:?}"
        );
        let at = 7.0 + index as f64;
        reply(e, &request, &envelope(ack), at);
        out = prepared(e, at);
        all.extend(out.iter().cloned());
    }
    all
}

/// What the placing login's actor records for command 1 placing `order` (no
/// caller ids).
fn record(ledger: &mut OwnPlacements, order: &str, actions: &[Action], held: &[String]) {
    record_joining(ledger, order, actions, held, &[]);
}

/// `record` for a placement dispatched with `joinable` own orders.
fn record_joining(
    ledger: &mut OwnPlacements,
    order: &str,
    actions: &[Action],
    held: &[String],
    joinable: &[String],
) {
    let symbols = [SYMBOL.to_owned()];
    let legs = [(SYMBOL.to_owned(), None)];
    let kinds = leg_kinds(&[serde_json::from_str(order).unwrap()]);
    for action in actions {
        match action {
            Action::Notice(Notice::CommandProgress {
                command: 1,
                receipts,
            }) => {
                ledger.record_receipts(&symbols, &legs, receipts, Some(&kinds));
            }
            Action::Notice(Notice::CommandDone { command: 1, result }) => {
                ledger.record_completion(&symbols, &legs, result, held, Some(&kinds));
                ledger.settle(
                    &symbols,
                    Some(result),
                    joinable,
                    Some(&kinds),
                    &[],
                    &JoinCommand::new(1, &[]),
                );
            }
            // Not a definitive refusal: the receipts stay recorded.
            Action::Notice(Notice::CommandFailed { command: 1, .. }) => {
                ledger.settle(&symbols, None, &[], None, &[], &JoinCommand::new(1, &[]));
            }
            _ => {}
        }
    }
}

/// The child's fill, after both logins applied its `OrderTriggered` link.
fn fire(
    e: &mut Engine<Okx>,
    private: safe_cex_engine::SocketId,
    algo: &str,
    ledgers: [&mut OwnPlacements; 2],
) -> Vec<Fill> {
    fire_named(e, private, algo, "", ledgers)
}

/// `fire` for a child that also names its algo's `algoClOrdId`.
fn fire_named(
    e: &mut Engine<Okx>,
    private: safe_cex_engine::SocketId,
    algo: &str,
    client: &str,
    ledgers: [&mut OwnPlacements; 2],
) -> Vec<Fill> {
    e.take_frame(20.0);
    ws(e, private, &triggered_child(algo, client));
    let actions = prepared(e, 20.0);
    let links: Vec<_> = actions
        .iter()
        .filter_map(|action| match action {
            Action::Notice(Notice::OrderTriggered {
                symbol,
                order_id,
                by,
            }) => Some((symbol, order_id, by)),
            _ => None,
        })
        .collect();
    assert_eq!(links.len(), 1, "the child names its algo: {actions:?}");
    let (symbol, order_id, by) = links[0];
    for ledger in ledgers {
        ledger.link(symbol, order_id, by);
    }
    e.take_frame(21.0)
        .and_then(safe_cex_engine::wire::fills)
        .unwrap_or_default()
}

const BRACKET: &str = r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":2,"price":38000,"stopLoss":36000,"takeProfit":42000}"#;

/// The stop-loss and take-profit placed with a limit are separate algos whose
/// ids the placing login records from their acks; the child either one's
/// trigger creates is claimed by that login, never by the other.
#[test]
fn a_brackets_triggered_leg_is_claimed_by_the_placing_login_only() {
    for (leg, algo) in [("stop-loss", SL_ALGO), ("take-profit", TP_ALGO)] {
        let (mut e, private, _) = ready();
        let out = place(&mut e, BRACKET);
        let actions = acknowledge(
            &mut e,
            out,
            &[
                (
                    "/batch-orders",
                    r#"{"clOrdId":"","ordId":"612","tag":"","ts":"1695190491421","sCode":"0","sMsg":""}"#,
                ),
                (
                    "/order-algo",
                    &format!(
                        r#"{{"algoClOrdId":"","algoId":"{SL_ALGO}","clOrdId":"","sCode":"0","sMsg":"","tag":""}}"#
                    ),
                ),
                (
                    "/order-algo",
                    &format!(
                        r#"{{"algoClOrdId":"","algoId":"{TP_ALGO}","clOrdId":"","sCode":"0","sMsg":"","tag":""}}"#
                    ),
                ),
            ],
        );
        let mut placer = OwnPlacements::default();
        let mut other = OwnPlacements::default();
        record(&mut placer, BRACKET, &actions, &[]);
        assert!(placer.placed(SYMBOL, algo), "{leg}: its ack's algoId");
        let fills = fire(&mut e, private, algo, [&mut placer, &mut other]);
        assert_eq!(fills.len(), 1, "{leg}");
        assert_eq!(fills[0].order_id, CHILD);
        assert!(placer.placed(SYMBOL, CHILD), "{leg}: the placer claims it");
        assert!(
            !other.placed(SYMBOL, CHILD),
            "{leg}: the other login does not"
        );
    }
}

/// OKX `orders-algo` rows for full-position algo `77` (as in the venue's
/// AGT-98 test): its stop alone, then the `oco` a joined take-profit makes.
const STOP_ONLY: &str = r#"{"instId":"BTC-USDT-SWAP","algoId":"77","ordType":"conditional","state":"live","side":"sell","sz":"","closeFraction":"1","slTriggerPx":"36000","slOrdPx":"-1","slTriggerPxType":"mark","reduceOnly":"true"}"#;
const JOINED: &str = r#"{"instId":"BTC-USDT-SWAP","algoId":"77","ordType":"oco","state":"live","side":"sell","sz":"","closeFraction":"1","slTriggerPx":"36000","slOrdPx":"-1","slTriggerPxType":"mark","tpTriggerPx":"42000","tpOrdPx":"-1","tpTriggerPxType":"last","reduceOnly":"true"}"#;
const FULL_SL: &str =
    r#"{"symbol":"BTCUSDT","type":"stop_market","side":"sell","amount":0,"price":36000}"#;
const FULL_TP: &str =
    r#"{"symbol":"BTCUSDT","type":"take_profit_market","side":"sell","amount":0,"price":42000}"#;
const JOIN_ACK: &str = r#"{"algoClOrdId":"","algoId":"77","reqId":"","sCode":"0","sMsg":""}"#;

fn algo_row(e: &mut Engine<Okx>, business: Socket, row: &str) {
    ws(
        e,
        business,
        &format!(r#"{{"arg":{{"channel":"orders-algo"}},"data":[{row}]}}"#),
    );
    let _ = prepared(e, 10.0);
}

/// What the actor's `observe_legs` sees: this resident's store, with its own
/// command on the symbol in flight or not.
fn observe(ledger: &mut OwnPlacements, e: &Engine<Okx>, in_flight: bool) {
    ledger.observe_legs(e.store().orders(), |_| in_flight.then_some(u32::MAX));
}

/// Login A places full-position stop `77`; it is A's, and its child is A's.
fn a_places_the_stop() -> (Engine<Okx>, Socket, Socket, OwnPlacements) {
    let (mut e, private, business) = ready();
    let out = place(&mut e, FULL_SL);
    let actions = acknowledge(
        &mut e,
        out,
        &[(
            "/order-algo",
            r#"{"algoClOrdId":"","algoId":"77","clOrdId":"","sCode":"0","sMsg":"","tag":""}"#,
        )],
    );
    let mut ledger = OwnPlacements::default();
    record(&mut ledger, FULL_SL, &actions, &[]);
    observe(&mut ledger, &e, false);
    algo_row(&mut e, business, STOP_ONLY);
    observe(&mut ledger, &e, false);
    assert!(ledger.placed(SYMBOL, "77"));
    (e, private, business, ledger)
}

/// Review A/B blocker: B's full TP joins A's full stop `77`, which becomes
/// an `oco` of A's SL and B's TP. The child of either leg names only `77`,
/// so neither login may claim it: B records nothing for the joined algo, and
/// A's resident, seeing `77` gain a leg no command of its own added, stops
/// linking its children. Both logins are notified (fail open).
#[test]
fn a_joined_algo_is_claimed_by_neither_login() {
    let (mut a, a_private, a_business, mut a_ledger) = a_places_the_stop();
    let (mut b, b_private, b_business) = ready();
    algo_row(&mut b, b_business, STOP_ONLY);
    let mut b_ledger = OwnPlacements::default();
    let held = b_ledger.held_rows(&[SYMBOL.into()], b.store().orders());
    assert_eq!(held, ["77_sl"]);
    let out = place(&mut b, FULL_TP);
    let actions = acknowledge(&mut b, out, &[("/amend-algos", JOIN_ACK)]);
    assert!(
        actions.iter().any(|a| matches!(
            a,
            Action::Notice(Notice::CommandDone { command: 1, result }) if result == r#"["77"]"#
        )),
        "{actions:?}"
    );
    record(&mut b_ledger, FULL_TP, &actions, &held);
    assert!(!b_ledger.placed(SYMBOL, "77"), "the joiner never claims 77");
    // Each resident's stream now carries the two-leg algo.
    for (e, business) in [(&mut a, a_business), (&mut b, b_business)] {
        algo_row(e, business, JOINED);
    }
    observe(&mut a_ledger, &a, false);
    observe(&mut b_ledger, &b, false);
    let mut nobody = OwnPlacements::default();
    let a_fills = fire(&mut a, a_private, "77", [&mut a_ledger, &mut nobody]);
    let b_fills = fire(&mut b, b_private, "77", [&mut b_ledger, &mut nobody]);
    assert_eq!((a_fills.len(), b_fills.len()), (1, 1));
    assert!(!a_ledger.placed(SYMBOL, CHILD), "A never claims B's leg");
    assert!(!b_ledger.placed(SYMBOL, CHILD), "B never claims A's leg");
}

/// Review C (5cdc577d): A first sees its stop `77` only once B has joined it
/// (a census or reconnect after a missed push). The TP leg A never sent makes
/// it joint, so A never claims B's child.
#[test]
fn a_late_first_look_at_a_joined_algo_is_claimed_by_neither_login() {
    let (mut a, a_private, a_business) = ready();
    let out = place(&mut a, FULL_SL);
    let actions = acknowledge(
        &mut a,
        out,
        &[(
            "/order-algo",
            r#"{"algoClOrdId":"","algoId":"77","clOrdId":"","sCode":"0","sMsg":"","tag":""}"#,
        )],
    );
    let mut a_ledger = OwnPlacements::default();
    record(&mut a_ledger, FULL_SL, &actions, &[]);
    observe(&mut a_ledger, &a, false);
    algo_row(&mut a, a_business, JOINED);
    observe(&mut a_ledger, &a, false);
    let mut nobody = OwnPlacements::default();
    let fills = fire(&mut a, a_private, "77", [&mut a_ledger, &mut nobody]);
    assert_eq!(fills.len(), 1);
    assert!(!a_ledger.placed(SYMBOL, CHILD), "A never claims B's leg");
}

/// The failures `how_pool` reports for an order it had sent: a tunnel closed at its token's
/// expiry, and one refused there. Neither may read as rejected by the exchange.
#[test]
fn an_order_lost_with_its_tunnel_is_unknown_and_never_resent() {
    for error in [
        "HTTP tunnel closed: tunnel closed",
        "tunnel request failed: Unauthorized: Please authenticate first",
    ] {
        let (mut e, _, _) = ready();
        let out = place(&mut e, FULL_SL);
        let Action::Http(sent) = write(&out).clone() else {
            unreachable!()
        };
        let request = sent.id;
        e.handle(7.0, Event::HttpFailed { request, error });
        let after = prepared(&mut e, 7.0);
        let outcome = after.iter().find_map(|action| match action {
            Action::Notice(Notice::CommandFailed {
                command: 1, error, ..
            }) => error.outcome,
            _ => None,
        });
        assert_eq!(outcome, Some(safe_cex_engine::Outcome::Unknown), "{error}");
        assert!(
            !after
                .iter()
                .any(|a| matches!(a, Action::Http(r) if r.method != Method::Get)),
            "{after:?}"
        );
    }
}

/// Review A (8e01a745a1): A's full stop times out (Unknown), so `77` is never
/// recorded, but its receipt's `algoClOrdId` is, and a child names it too.
/// The rows carry that client id, so A still tracks `77`'s legs; after B's
/// join, neither login claims the child.
#[test]
fn a_joined_algo_whose_ack_was_lost_is_claimed_by_neither_login() {
    let (mut a, a_private, a_business) = ready();
    let out = place(&mut a, FULL_SL);
    let request = write(&out).clone();
    let Action::Http(sent) = &request else {
        unreachable!()
    };
    let mut actions = out.clone();
    a.handle(
        7.0,
        Event::HttpFailed {
            request: sent.id,
            error: "lost response after acceptance",
        },
    );
    actions.extend(prepared(&mut a, 7.0));
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 1, .. }))),
        "{actions:?}"
    );
    let client = actions
        .iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandProgress {
                command: 1,
                receipts,
            }) => receipts.first().map(|r| r.identity.clone()),
            _ => None,
        })
        .expect("the stop's generated algoClOrdId");
    let mut a_ledger = OwnPlacements::default();
    record(&mut a_ledger, FULL_SL, &actions, &[]);
    assert!(!a_ledger.placed(SYMBOL, "77") && a_ledger.placed(SYMBOL, &client));
    let with_client = |row: &str| {
        row.replace(
            r#""algoId":"77","#,
            &format!(r#""algoId":"77","algoClOrdId":"{client}","#),
        )
    };
    algo_row(&mut a, a_business, &with_client(STOP_ONLY));
    observe(&mut a_ledger, &a, false);
    let (mut b, b_private, b_business) = ready();
    algo_row(&mut b, b_business, &with_client(STOP_ONLY));
    let mut b_ledger = OwnPlacements::default();
    let held = b_ledger.held_rows(&[SYMBOL.into()], b.store().orders());
    let out = place(&mut b, FULL_TP);
    let joined = acknowledge(&mut b, out, &[("/amend-algos", JOIN_ACK)]);
    record(&mut b_ledger, FULL_TP, &joined, &held);
    for (e, business) in [(&mut a, a_business), (&mut b, b_business)] {
        algo_row(e, business, &with_client(JOINED));
    }
    observe(&mut a_ledger, &a, false);
    observe(&mut b_ledger, &b, false);
    let mut nobody = OwnPlacements::default();
    fire_named(
        &mut a,
        a_private,
        "77",
        &client,
        [&mut a_ledger, &mut nobody],
    );
    fire_named(
        &mut b,
        b_private,
        "77",
        &client,
        [&mut b_ledger, &mut nobody],
    );
    assert!(!a_ledger.placed(SYMBOL, CHILD), "A never claims B's leg");
    assert!(!b_ledger.placed(SYMBOL, CHILD), "B never claims A's leg");
}

/// A's own TP joins A's own stop, with the two-leg row arriving before or
/// after the join's acknowledgement: A still claims its child, the other
/// login never does.
#[test]
fn joining_this_logins_own_algo_keeps_it_claimed() {
    for row_first in [true, false] {
        let (mut e, private, business, mut own) = a_places_the_stop();
        let held = own.held_rows(&[SYMBOL.into()], e.store().orders());
        assert!(held.is_empty(), "{held:?}");
        let joinable = own.joinable(&[SYMBOL.into()]);
        assert_eq!(joinable, ["77"]);
        let out = place(&mut e, FULL_TP);
        let request = write(&out).clone();
        if row_first {
            algo_row(&mut e, business, JOINED);
            observe(&mut own, &e, true);
        }
        reply(&mut e, &request, &envelope(JOIN_ACK), 8.0);
        let actions = prepared(&mut e, 8.0);
        record_joining(&mut own, FULL_TP, &actions, &held, &joinable);
        observe(&mut own, &e, false);
        if !row_first {
            algo_row(&mut e, business, JOINED);
            observe(&mut own, &e, false);
        }
        let mut other = OwnPlacements::default();
        fire(&mut e, private, "77", [&mut own, &mut other]);
        assert!(own.placed(SYMBOL, CHILD), "row first: {row_first}");
        assert!(!other.placed(SYMBOL, CHILD));
    }
}

/// A dispatches a join before seeing B's join, then receives both prices.
/// A's successful re-price must not erase the intervening foreign evidence.
#[test]
fn a_lagging_join_that_reprices_another_logins_leg_is_claimed_by_neither() {
    for row_first in [false, true] {
        let (mut a, a_private, a_business, mut a_ledger) = a_places_the_stop();
        let (mut b, b_private, b_business) = ready();
        algo_row(&mut b, b_business, STOP_ONLY);
        let mut b_ledger = OwnPlacements::default();
        let held = b_ledger.held_rows(&[SYMBOL.into()], b.store().orders());
        let out = place(&mut b, FULL_TP);
        let actions = acknowledge(&mut b, out, &[("/amend-algos", JOIN_ACK)]);
        record(&mut b_ledger, FULL_TP, &actions, &held);

        let own_tp = FULL_TP.replace("42000", "43000");
        let joinable = a_ledger.joinable(&[SYMBOL.into()]);
        let out = place(&mut a, &own_tp);
        let request = write(&out).clone();
        assert!(matches!(&request, Action::Http(r) if r.url.contains("/amend-algos")));
        if row_first {
            algo_row(&mut a, a_business, JOINED);
            observe(&mut a_ledger, &a, true);
            algo_row(&mut a, a_business, &JOINED.replace("42000", "43000"));
            observe(&mut a_ledger, &a, true);
        }
        reply(&mut a, &request, &envelope(JOIN_ACK), 11.0);
        let mut actions = out;
        actions.extend(prepared(&mut a, 11.0));
        record_joining(&mut a_ledger, &own_tp, &actions, &[], &joinable);
        if !row_first {
            algo_row(&mut a, a_business, JOINED);
            observe(&mut a_ledger, &a, false);
            algo_row(&mut a, a_business, &JOINED.replace("42000", "43000"));
            observe(&mut a_ledger, &a, false);
        }
        let mut nobody = OwnPlacements::default();
        assert_eq!(
            fire(&mut a, a_private, "77", [&mut a_ledger, &mut nobody]).len(),
            1
        );
        assert_eq!(
            fire(&mut b, b_private, "77", [&mut b_ledger, &mut nobody]).len(),
            1
        );
        assert!(!a_ledger.placed(SYMBOL, CHILD), "row_first={row_first}");
        assert!(!b_ledger.placed(SYMBOL, CHILD));
    }
}

/// A single-leg algo nobody joined stays A's: the control for the above.
#[test]
fn an_unjoined_full_position_stop_stays_claimed_by_its_placer() {
    let (mut e, private, _, mut own) = a_places_the_stop();
    let mut other = OwnPlacements::default();
    fire(&mut e, private, "77", [&mut own, &mut other]);
    assert!(own.placed(SYMBOL, CHILD) && !other.placed(SYMBOL, CHILD));
}
