//! AGT-71: Bitunix holds ONE position TP/SL order per position, carrying both legs under one id
//! ("Each position can only have one Position TP/SL Order"). Placing one leg without the other
//! replaces the order, so the existing leg must ride along. The REST pending list carries no
//! `type`, so a refresh must not forget that a known id is the position TP/SL.
mod support;
use safe_cex_engine::model::*;
use safe_cex_engine::test_support::prepared_now;
use safe_cex_engine::{Action, Command, Event, HttpRequest, Method, SocketId};
use support::*;

const NO_TPSL: &str = r#"{"code":0,"data":[]}"#;
const SL_ONLY: &str = r#"{"code":0,"data":[{"symbol":"BTCUSDT","id":"pos-tpsl","positionId":"position-1","slPrice":"100000","slQty":"0.01","slStopType":"MARK_PRICE"}]}"#;
const BOTH: &str = r#"{"code":0,"data":[{"symbol":"BTCUSDT","id":"pos-tpsl","positionId":"position-1","tpPrice":"90000","slPrice":"100000","tpQty":"0.01","slQty":"0.01","tpStopType":"MARK_PRICE","slStopType":"MARK_PRICE"}]}"#;
const WS_SL: &str = r#"{"ch":"tpsl","data":{"event":"CREATE","symbol":"BTCUSDT","orderId":"pos-tpsl","positionId":"position-1","side":"Sell","positionMode":"HEDGE","status":"NEW","type":"POSITION_TPSL","slStopType":"MARK_PRICE","slPrice":"100000"}}"#;

const WS_BOTH: &str = r#"{"ch":"tpsl","data":{"event":"UPDATE","symbol":"BTCUSDT","orderId":"pos-tpsl","positionId":"position-1","side":"Sell","positionMode":"HEDGE","status":"NEW","type":"POSITION_TPSL","tpQty":"0","slQty":"0","tpStopType":"MARK_PRICE","tpPrice":"90000","slStopType":"MARK_PRICE","slPrice":"100000"}}"#;

fn protection(kind: OrderType, price: f64) -> PlaceOrderOpts {
    let mut o: PlaceOrderOpts = serde_json::from_str(&format!(
        r#"{{"symbol":"BTCUSDT","type":"limit","side":"buy","price":{price},"amount":0}}"#
    ))
    .unwrap();
    o.kind = kind;
    o
}

/// Answers every read with `tpsl` for the TP/SL list, fires the timers it arms (a bounded number
/// of rounds) and returns the writes sent.
fn drive(e: &mut TestEngine, mut actions: Vec<Action>, tpsl: &str) -> Vec<HttpRequest> {
    let mut sent = Vec::new();
    let mut timers = Vec::new();
    for _ in 0..60 {
        let reads: Vec<_> = actions
            .iter()
            .filter_map(|a| match a {
                Action::Http(r) if r.method == Method::Get => Some(r.clone()),
                _ => None,
            })
            .collect();
        sent.extend(actions.iter().filter_map(|a| match a {
            Action::Http(r) if r.method != Method::Get => Some(r.clone()),
            _ => None,
        }));
        timers.extend(actions.iter().filter_map(|a| match a {
            Action::SetTimer { timer, at_ms } => Some((*timer, *at_ms)),
            _ => None,
        }));
        actions = Vec::new();
        if reads.is_empty() {
            // Writes wait for the test; only fire timers while nothing is in flight.
            if !sent.is_empty() || timers.is_empty() {
                break;
            }
            timers.sort_by(|a, b| a.1.total_cmp(&b.1));
            let (timer, at) = timers.remove(0);
            e.handle(at, Event::TimerFired { timer });
            actions = safe_cex_engine::test_support::prepared_actions(e, at);
            continue;
        }
        for r in reads {
            let answer = if r.url.ends_with("/trading_pairs") {
                PAIRS
            } else if r.url.ends_with("/tickers") {
                TICKERS
            } else if r.url.contains("/tpsl/") {
                tpsl
            } else if r.url.contains("get_pending_positions") {
                POSITIONS
            } else if r.url.contains("get_pending_orders") {
                r#"{"code":0,"data":{"orderList":[]}}"#
            } else {
                ACCOUNT
            };
            reply(e, r.id, answer);
            actions.extend(prepared_now(e));
        }
    }
    sent
}

fn place(e: &mut TestEngine, command: u32, o: PlaceOrderOpts, tpsl: &str) -> HttpRequest {
    e.handle(
        1.0,
        Event::Command(Command::PlaceOrders {
            command,
            orders: vec![o],
        }),
    );
    let actions = prepared_now(e);
    drive(e, actions, tpsl)
        .into_iter()
        .find(|r| r.url.contains("/tpsl/position/place_order"))
        .expect("a position TP/SL write")
}

/// A full SL is placed and acknowledged; `ws` says whether its POSITION_TPSL push arrives.
fn with_full_stop(ws: bool) -> (TestEngine, SocketId) {
    let (mut e, socket) = startup();
    let actions = prepared_now(&mut e);
    drive(&mut e, actions, NO_TPSL);
    let write = place(
        &mut e,
        2,
        protection(OrderType::StopLoss, 100000.0),
        NO_TPSL,
    );
    reply(
        &mut e,
        write.id,
        r#"{"code":0,"data":{"orderId":"pos-tpsl"}}"#,
    );
    let actions = prepared_now(&mut e);
    drive(&mut e, actions, SL_ONLY);
    if ws {
        event(&mut e, socket, WS_SL);
        let actions = prepared_now(&mut e);
        drive(&mut e, actions, SL_ONLY);
    }
    (e, socket)
}

#[test]
fn adding_a_full_tp_keeps_the_full_stop_after_a_typeless_rest_refresh() {
    for ws in [true, false] {
        let (mut e, _) = with_full_stop(ws);
        let write = place(
            &mut e,
            3,
            protection(OrderType::TakeProfit, 90000.0),
            SL_ONLY,
        );
        let p: serde_json::Value = serde_json::from_str(write.body.as_deref().unwrap()).unwrap();
        assert_eq!(p["tpPrice"], "90000", "ws={ws} {p}");
        assert_eq!(
            p["slPrice"], "100000",
            "ws={ws}: the stop must ride along {p}"
        );
        assert_eq!(p["positionId"], "position-1");
    }
}

/// The pending list gives a size and no reduce-only; the row still closes the whole position.
/// So does a two-leg order not yet named: only a position TP/SL lists two legs at one size
/// unless an edit made it so (TEAL-972).
#[test]
fn a_known_position_stop_is_listed_whole_after_a_rest_refresh() {
    let listed = |e: &TestEngine, id: &str| {
        let store = e.store();
        let row = store.orders().iter().find(|o| o.id == id).unwrap();
        (row.amount, row.remaining, row.reduce_only)
    };
    for ws in [true, false] {
        let (e, _) = with_full_stop(ws);
        assert_eq!(listed(&e, "pos-tpsl"), (0.0, 0.0, true), "ws={ws}");
    }
    let (e, _) = startup();
    let unknown = listed(&e, "protect__position-1__sl");
    assert_eq!(unknown, (0.0, 0.0, true));
}

/// After a reload the first typed message is often an UPDATE: it lists the row whole, and so does
/// every later read. A size in a live update never comes back onto a whole stop (TEAL-939).
#[test]
fn a_live_update_lists_a_position_stop_whole_whatever_size_it_carries() {
    let listed = |e: &TestEngine, id: &str| {
        let row = e.store().order(id).unwrap();
        (row.amount, row.remaining, row.reduce_only, row.price)
    };
    let update = |id: &str, kind: &str, price: u32| {
        format!(
            r#"{{"ch":"tpsl","data":{{"event":"UPDATE","symbol":"BTCUSDT","orderId":"{id}","positionId":"position-1","side":"BUY","status":"NEW"{kind},"slQty":"0.01","slStopType":"MARK_PRICE","slPrice":"{price}"}}}}"#
        )
    };
    let whole = r#","type":"POSITION_TPSL""#;

    let (mut e, socket) = startup();
    let sl = "protect__position-1__sl";
    assert_eq!(
        listed(&e, sl),
        (0.0, 0.0, true, 100000.0),
        "first seen on REST"
    );
    event(
        &mut e,
        socket,
        &update("protect", r#","type":"TPSL""#, 101000),
    );
    assert_eq!(
        listed(&e, sl),
        (0.01, 0.01, true, 101000.0),
        "a sized stop keeps its size"
    );
    event(&mut e, socket, &update("protect", whole, 102000));
    assert_eq!(listed(&e, sl), (0.0, 0.0, true, 102000.0), "typed");
    let actions = prepared_now(&mut e);
    drive(&mut e, actions, TPSL);
    assert_eq!(
        listed(&e, sl),
        (0.0, 0.0, true, 100000.0),
        "after the next read"
    );

    let (mut e, socket) = with_full_stop(true);
    for kind in [whole, ""] {
        event(&mut e, socket, &update("pos-tpsl", kind, 103000));
        assert_eq!(
            listed(&e, "pos-tpsl"),
            (0.0, 0.0, true, 103000.0),
            "known, kind {kind:?}"
        );
    }
}

/// The two startup order reads are published together, so an update between them reaches no listed row.
/// The rows already read must still be listed whole (TEAL-939).
#[test]
fn an_update_between_the_startup_reads_lists_the_position_stop_whole() {
    let started = |update: Option<&str>| {
        let mut e = engine(Options {
            key: Some("replay-key".into()),
            secret: Some("replay-secret".into()),
            ..Options::default()
        });
        e.start(0.0);
        let mut private = None;
        let mut orders = None;
        let mut tpsl_read = false;
        for _ in 0..20 {
            for action in prepared_now(&mut e) {
                match action {
                    Action::WsConnect { socket, url, .. } => {
                        if url.contains("/private/") {
                            private = Some(socket);
                        }
                        e.handle(0.0, Event::WsOpened { socket });
                    }
                    Action::Http(r) if r.url.contains("/trade/get_pending_orders") => {
                        orders = Some(r.id)
                    }
                    Action::Http(r) => {
                        tpsl_read |= r.url.contains("/tpsl/");
                        let body = if r.url.ends_with("/trading_pairs") {
                            PAIRS
                        } else if r.url.ends_with("/tickers") {
                            TICKERS
                        } else if r.url.contains("get_pending_positions") {
                            POSITIONS
                        } else if r.url.contains("/tpsl/") {
                            TPSL
                        } else {
                            ACCOUNT
                        };
                        reply(&mut e, r.id, body);
                    }
                    _ => {}
                }
            }
        }
        assert!(tpsl_read && !e.store().loaded().orders, "one read is out");
        if let Some(update) = update {
            event(&mut e, private.unwrap(), update);
        }
        reply(&mut e, orders.unwrap(), ORDERS);
        assert!(e.store().loaded().orders);
        ["protect__position-1__sl", "protect__position-1__tp"].map(|id| {
            let row = e.store().order(id).unwrap();
            (row.amount, row.remaining, row.reduce_only)
        })
    };
    assert_eq!(started(None), [(0.0, 0.0, true); 2], "untyped");
    let update = r#"{"ch":"tpsl","data":{"event":"UPDATE","symbol":"BTCUSDT","orderId":"protect","positionId":"position-1","side":"BUY","status":"NEW","type":"POSITION_TPSL","slQty":"0.01","slStopType":"MARK_PRICE","slPrice":"100000"}}"#;
    assert_eq!(started(Some(update)), [(0.0, 0.0, true); 2]);
    // An update that names it sized reaches rows already read too (TEAL-972).
    let sized = update.replace("POSITION_TPSL", "TPSL");
    assert_eq!(started(Some(&sized)), [(0.01, 0.01, true); 2]);
}

/// The pending list as Bitunix answered it live on 2026-12-21 (TEAL-960), scaled to the fixture
/// position. A position TP/SL with one leg still sizes the leg it does not hold; a sized TP/SL,
/// an entry's attached legs included, leaves that size null. A sized TP/SL given a second leg
/// by an edit sizes both, as a position TP/SL with both legs does; the position holds only one
/// position TP/SL, so beside "whole" it is a sized one.
const LIVE_PENDING: &str = r#"{"code":0,"data":[{"id":"whole","positionId":"position-1","symbol":"BTCUSDT","base":"BTC","quote":"USDT","tpPrice":null,"tpStopType":"LAST_PRICE","slPrice":"100000","slStopType":"MARK_PRICE","tpOrderType":null,"tpOrderPrice":null,"slOrderType":"MARKET","slOrderPrice":null,"tpQty":"0.01","slQty":"0.01"},{"id":"part","positionId":"position-1","symbol":"BTCUSDT","base":"BTC","quote":"USDT","tpPrice":null,"tpStopType":"LAST_PRICE","slPrice":"101000","slStopType":"MARK_PRICE","tpOrderType":null,"tpOrderPrice":null,"slOrderType":"MARKET","slOrderPrice":null,"tpQty":null,"slQty":"0.004"},{"id":"sized","positionId":"position-1","symbol":"BTCUSDT","base":"BTC","quote":"USDT","tpPrice":"90000","tpStopType":"MARK_PRICE","slPrice":null,"slStopType":"LAST_PRICE","tpOrderType":"MARKET","tpOrderPrice":null,"slOrderType":null,"slOrderPrice":null,"tpQty":"0.01","slQty":null},{"id":"edited","positionId":"position-1","symbol":"BTCUSDT","base":"BTC","quote":"USDT","tpPrice":"89500","tpStopType":"MARK_PRICE","slPrice":"102000","slStopType":"MARK_PRICE","tpOrderType":"MARKET","tpOrderPrice":null,"slOrderType":"MARKET","slOrderPrice":null,"tpQty":"0.004","slQty":"0.004"}]}"#;

/// A fresh engine, as after a page reload, whose first TP/SL read is `tpsl`.
fn reloaded(tpsl: &str) -> (TestEngine, SocketId) {
    reloaded_with(tpsl, POSITIONS, PAIRS, ACCOUNT).0
}
/// The same with its own position and that position's fills; counts the fills reads.
fn reloaded_with(
    tpsl: &str,
    positions: &str,
    pairs: &str,
    fills: &str,
) -> ((TestEngine, SocketId), usize) {
    let mut e = engine(Options {
        key: Some("replay-key".into()),
        secret: Some("replay-secret".into()),
        ..Options::default()
    });
    e.start(0.0);
    let (socket, reads, _) = answer_reads(&mut e, 0.0, tpsl, positions, pairs, fills);
    assert!(e.store().loaded().orders);
    ((e, socket.unwrap()), reads)
}
/// Answers every read until none is out; returns the private socket, the fills reads and the
/// timers armed.
fn answer_reads(
    e: &mut TestEngine,
    now: f64,
    tpsl: &str,
    positions: &str,
    pairs: &str,
    fills: &str,
) -> (
    Option<SocketId>,
    usize,
    Vec<(safe_cex_engine::TimerId, f64)>,
) {
    let (mut private, mut fill_reads, mut timers) = (None, 0, vec![]);
    for _ in 0..20 {
        for action in prepared_now(e) {
            match action {
                Action::WsConnect { socket, url, .. } => {
                    if url.contains("/private/") {
                        private = Some(socket);
                    }
                    e.handle(now, Event::WsOpened { socket });
                }
                Action::SetTimer { timer, at_ms } => timers.push((timer, at_ms)),
                Action::Http(r) => {
                    let body = if r.url.ends_with("/trading_pairs") {
                        pairs
                    } else if r.url.ends_with("/tickers") {
                        TICKERS
                    } else if r.url.contains("get_pending_positions") {
                        positions
                    } else if r.url.contains("/trade/get_history_trades") {
                        assert!(r.url.contains("positionId=position-1"), "{}", r.url);
                        fill_reads += 1;
                        fills
                    } else if r.url.contains("/tpsl/") {
                        tpsl
                    } else if r.url.contains("get_pending_orders") {
                        r#"{"code":0,"data":{"orderList":[]}}"#
                    } else {
                        ACCOUNT
                    };
                    e.handle(
                        now,
                        Event::HttpResponse {
                            request: r.id,
                            response: safe_cex_engine::Response {
                                status: 200,
                                headers: "",
                                body,
                            },
                        },
                    );
                }
                _ => {}
            }
        }
    }
    (private, fill_reads, timers)
}

fn listed(e: &TestEngine, id: &str) -> (f64, f64, bool, f64) {
    let row = e.store().order(id).unwrap();
    (row.amount, row.remaining, row.reduce_only, row.price)
}

/// After a reload nothing typed has named the position TP/SL yet; its shape in the pending list
/// still says it covers the whole position, and a sized TP/SL keeps its size (TEAL-960).
#[test]
fn a_position_stop_is_listed_whole_after_a_reload() {
    let (mut e, _) = reloaded(LIVE_PENDING);
    assert_eq!(listed(&e, "whole"), (0.0, 0.0, true, 100000.0));
    assert_eq!(listed(&e, "part"), (0.004, 0.004, true, 101000.0));
    assert_eq!(listed(&e, "sized"), (0.01, 0.01, true, 90000.0));
    assert_eq!(
        listed(&e, "edited__position-1__sl"),
        (0.004, 0.004, true, 102000.0)
    );
    // The engine treats it as the position's own: a whole TP keeps the trader's stop on it.
    let write = place(
        &mut e,
        3,
        protection(OrderType::TakeProfit, 89000.0),
        LIVE_PENDING,
    );
    let p: serde_json::Value = serde_json::from_str(write.body.as_deref().unwrap()).unwrap();
    assert_eq!(
        (&p["tpPrice"], &p["slPrice"]),
        (&"89000".into(), &"100000".into()),
        "{p}"
    );
}

/// The pending list never says reduce-only. Unmarked, a long's own stop counts as a short entry and
/// the trader is told to cancel it (TEAL-1145).
#[test]
fn every_tpsl_on_a_position_is_listed_as_closing_it() {
    for (tpsl, positions, pairs, rows, closes) in [
        (LIVE_PENDING, POSITIONS, PAIRS, 5, OrderSide::Buy),
        (LIVE_EDITED, LIVE_POSITION, XRP_PAIRS, 2, OrderSide::Sell),
        (
            &two_unproven(),
            LIVE_POSITION,
            XRP_PAIRS,
            4,
            OrderSide::Sell,
        ),
    ] {
        let ((e, _), _) = reloaded_with(tpsl, positions, pairs, LIVE_FILLS);
        let orders = e.store().orders();
        assert_eq!(orders.len(), rows);
        for o in orders {
            assert!(o.side == closes && o.reduce_only, "{} {:?}", o.id, o.kind);
        }
    }
}

/// Only a positive size proves a leg the order does not hold (TEAL-960).
#[test]
fn a_zero_size_does_not_list_a_stop_whole() {
    let zero = LIVE_PENDING.replacen(r#""tpQty":"0.01""#, r#""tpQty":"0""#, 1);
    let (e, _) = reloaded(&zero);
    assert_eq!(listed(&e, "whole").0, 0.01);
}

/// Only the pending list is proven to null the unpriced leg's size, so a typeless push never
/// proves a position TP/SL by shape (TEAL-960).
#[test]
fn a_typeless_push_with_an_unpriced_size_keeps_its_size() {
    let (mut e, socket) = reloaded(NO_TPSL);
    event(
        &mut e,
        socket,
        r#"{"ch":"tpsl","data":{"event":"CREATE","symbol":"BTCUSDT","orderId":"pushed","positionId":"position-1","side":"BUY","status":"NEW","tpQty":"0.004","slQty":"0.004","slStopType":"MARK_PRICE","slPrice":"101000"}}"#,
    );
    assert_eq!(listed(&e, "pushed"), (0.004, 0.004, true, 101000.0));
}

/// A live update after a reload, typed or not, never puts its size on the position stop (TEAL-960).
#[test]
fn a_sized_live_update_after_a_reload_keeps_the_position_stop_whole() {
    for kind in ["", r#","type":"POSITION_TPSL""#] {
        let (mut e, socket) = reloaded(LIVE_PENDING);
        event(
            &mut e,
            socket,
            &format!(
                r#"{{"ch":"tpsl","data":{{"event":"UPDATE","symbol":"BTCUSDT","orderId":"whole","positionId":"position-1","side":"BUY","status":"NEW"{kind},"slQty":"0.01","slStopType":"MARK_PRICE","slPrice":"100500"}}}}"#
            ),
        );
        assert_eq!(
            listed(&e, "whole"),
            (0.0, 0.0, true, 100500.0),
            "kind {kind:?}"
        );
        let actions = prepared_now(&mut e);
        drive(&mut e, actions, LIVE_PENDING);
        assert_eq!(
            listed(&e, "whole").0,
            0.0,
            "kind {kind:?}, after the next read"
        );
    }
}

const XRP_PAIRS: &str = r#"{"code":0,"data":[{"symbol":"XRPUSDT","base":"XRP","quote":"USDT","symbolStatus":"OPEN","basePrecision":2,"quotePrecision":4,"maxLimitOrderVolume":"1000000"}]}"#;
/// Captured live on 2026-12-23 (TEAL-972), ids replaced and amounts scaled: a position TP/SL
/// with both legs; the position after an add and a partial close; and that position's fills, newest first.
const LIVE_BOTH: &str = r#"{"code":0,"data":[{"id":"whole","positionId":"position-1","symbol":"XRPUSDT","base":"XRP","quote":"USDT","tpPrice":"1.0007","tpStopType":"MARK_PRICE","slPrice":"0.6264","slStopType":"MARK_PRICE","tpOrderType":"MARKET","tpOrderPrice":null,"slOrderType":"MARKET","slOrderPrice":null,"tpQty":"0.5","slQty":"0.5"}],"msg":"Success"}"#;
/// A sized stop given a take profit by an edit: the same fields, at its own size.
const LIVE_EDITED: &str = r#"{"code":0,"data":[{"id":"edited","positionId":"position-1","symbol":"XRPUSDT","base":"XRP","quote":"USDT","tpPrice":"1.0319","tpStopType":"MARK_PRICE","slPrice":"0.5733","slStopType":"MARK_PRICE","tpOrderType":"MARKET","tpOrderPrice":null,"slOrderType":"MARKET","slOrderPrice":null,"tpQty":"0.2","slQty":"0.2"}],"msg":"Success"}"#;
const LIVE_POSITION: &str = r#"{"code":0,"data":[{"positionId":"position-1","symbol":"XRPUSDT","marginCoin":null,"qty":"0.4","entryValue":"0","side":"BUY","marginMode":"CROSS","positionMode":"HEDGE","leverage":20,"fee":"0","funding":"0","realizedPNL":"0","margin":"0","unrealizedPNL":"0","liqPrice":"0","avgOpenPrice":"0.764","marginRate":"0.0005","ctime":"1700000001000","mtime":"1700000012000"}],"msg":"Success"}"#;
const LIVE_FILLS: &str = r#"{"code":0,"data":{"total":"3","tradeList":[{"tradeId":"3","orderId":"c","marginCoin":null,"symbol":"XRPUSDT","qty":"0.35","positionMode":"HEDGE","marginMode":"CROSS","leverage":20,"price":"0.7639","side":"SELL","orderType":"MARKET","effect":null,"clientId":null,"reduceOnly":true,"status":null,"fee":"0","realizedPNL":"0","ctime":"1700000012000","roleType":"TAKER"},{"tradeId":"2","orderId":"b","marginCoin":null,"symbol":"XRPUSDT","qty":"0.25","positionMode":"HEDGE","marginMode":"CROSS","leverage":20,"price":"0.764","side":"BUY","orderType":"MARKET","effect":null,"clientId":null,"reduceOnly":false,"status":null,"fee":"0","realizedPNL":"0","ctime":"1700000006000","roleType":"TAKER"},{"tradeId":"1","orderId":"a","marginCoin":null,"symbol":"XRPUSDT","qty":"0.5","positionMode":"HEDGE","marginMode":"CROSS","leverage":20,"price":"0.764","side":"BUY","orderType":"MARKET","effect":null,"clientId":null,"reduceOnly":false,"status":null,"fee":"0","realizedPNL":"0","ctime":"1700000001000","roleType":"TAKER"}]},"msg":"Success"}"#;

fn legs(e: &TestEngine, id: &str) -> [(f64, f64, bool, f64); 2] {
    ["sl", "tp"].map(|leg| listed(e, &format!("{id}__position-1__{leg}")))
}

/// The trader's whole stop sharing its order with a take profit stays whole after a reload, also
/// once the position has changed size, and a move names that order with both its legs.
#[test]
fn a_position_tpsl_with_both_legs_is_listed_whole_after_a_reload() {
    let whole = [(0.0, 0.0, true, 0.6264), (0.0, 0.0, true, 1.0007)];
    let same = LIVE_POSITION.replace(r#""qty":"0.4""#, r#""qty":"0.5""#);
    let ((e, _), reads) = reloaded_with(LIVE_BOTH, &same, XRP_PAIRS, LIVE_FILLS);
    assert_eq!((legs(&e, "whole"), reads), (whole, 0), "size unchanged");

    let ((mut e, socket), reads) = reloaded_with(LIVE_BOTH, LIVE_POSITION, XRP_PAIRS, LIVE_FILLS);
    assert_eq!((legs(&e, "whole"), reads), (whole, 1), "read once");
    // A typeless live change says nothing about the kind and never puts a size back.
    event(
        &mut e,
        socket,
        r#"{"ch":"tpsl","data":{"event":"UPDATE","symbol":"XRPUSDT","orderId":"whole","positionId":"position-1","side":"Sell","status":"NEW","tpQty":"0.5","slQty":"0.5","slStopType":"Mark","slPrice":"0.63"}}"#,
    );
    assert_eq!(legs(&e, "whole")[0], (0.0, 0.0, true, 0.63));
    e.handle(
        200.0,
        Event::Command(Command::AmendOrder {
            command: 9,
            id: "whole__position-1__sl".into(),
            price: Some(0.64),
            amount: None,
        }),
    );
    let write = requests(&mut e)
        .into_iter()
        .find(|r| r.method == Method::Post)
        .unwrap();
    // Named by its ID with the listed size: nothing has proven it the position's own.
    assert!(write.url.ends_with("/futures/tpsl/modify_order"));
    let p: serde_json::Value = serde_json::from_str(write.body.as_deref().unwrap()).unwrap();
    assert_eq!(
        (&p["orderId"], &p["slPrice"], &p["slQty"]),
        (&"whole".into(), &"0.64".into(), &"0.5".into())
    );
    assert_eq!(
        (&p["tpPrice"], &p["tpQty"]),
        (&"1.0007".into(), &"0.5".into())
    );
}

/// Fires the timers due by `until`, answering every read; returns the fills reads made.
fn run_until(e: &mut TestEngine, timers: &mut Timers, until: f64, answers: [&str; 3]) -> usize {
    let mut reads = 0;
    for _ in 0..2_000 {
        timers.sort_by(|a, b| a.1.total_cmp(&b.1));
        if timers.first().is_none_or(|(_, at)| *at > until) {
            return reads;
        }
        let (timer, at) = timers.remove(0);
        e.handle(at, Event::TimerFired { timer });
        let [tpsl, positions, fills] = answers;
        let (_, more, armed) = answer_reads(e, at, tpsl, positions, XRP_PAIRS, fills);
        reads += more;
        timers.extend(armed);
    }
    panic!("timers never pass {until} ms");
}
type Timers = Vec<(safe_cex_engine::TimerId, f64)>;
fn reloaded_timed(answers: [&str; 3]) -> (TestEngine, usize, Timers, SocketId) {
    let mut e = engine(Options {
        key: Some("replay-key".into()),
        secret: Some("replay-secret".into()),
        ..Options::default()
    });
    e.start(0.0);
    let [tpsl, positions, fills] = answers;
    let (socket, reads, timers) = answer_reads(&mut e, 0.0, tpsl, positions, XRP_PAIRS, fills);
    (e, reads, timers, socket.unwrap())
}
const SIZED: [(f64, f64, bool, f64); 2] = [(0.2, 0.2, true, 0.5733), (0.2, 0.2, true, 1.0319)];
const WHOLE: [(f64, f64, bool, f64); 2] = [(0.0, 0.0, true, 0.5733), (0.0, 0.0, true, 1.0319)];

/// The list gives a position TP/SL a size its position had; one it never had is a sized TP/SL.
#[test]
fn an_edited_sized_tpsl_is_told_apart_by_the_positions_fills() {
    let listing = |tpsl: &str, fills: &str| {
        let answers = [tpsl, LIVE_POSITION, fills];
        let (mut e, reads, mut timers, _) = reloaded_timed(answers);
        let more = run_until(&mut e, &mut timers, 2_500.0, answers);
        (legs(&e, "edited"), reads + more)
    };
    assert_eq!(listing(LIVE_EDITED, LIVE_FILLS), (SIZED, 2));
    // In whatever order the fills come.
    let mut turned: serde_json::Value = serde_json::from_str(LIVE_FILLS).unwrap();
    turned["data"]["tradeList"]
        .as_array_mut()
        .unwrap()
        .reverse();
    assert_eq!(listing(LIVE_EDITED, &turned.to_string()), (SIZED, 2));
    // Fills that are not all there, or do not add up to the position now, prove nothing.
    let partial = LIVE_FILLS.replace(r#""total":"3""#, r#""total":"103""#);
    assert_eq!(listing(LIVE_EDITED, &partial), (WHOLE, 1));
    let behind = LIVE_FILLS.replacen(r#""qty":"0.35""#, r#""qty":"0.3""#, 1);
    assert_eq!(listing(LIVE_EDITED, &behind).0, WHOLE);
    assert_eq!(
        listing(LIVE_EDITED, r#"{"code":10006,"msg":"busy"}"#).0,
        WHOLE
    );
    // Nor does a history still empty; it is read again until it answers.
    let empty = r#"{"code":0,"data":{"total":"0","tradeList":[]}}"#;
    let (mut e, _, mut timers, _) = reloaded_timed([LIVE_EDITED, LIVE_POSITION, empty]);
    assert_eq!(legs(&e, "edited"), WHOLE);
    let answers = [LIVE_EDITED, LIVE_POSITION, LIVE_FILLS];
    run_until(&mut e, &mut timers, 60_000.0, answers);
    assert_eq!(legs(&e, "edited"), SIZED);
    // Its own fields can say it too, with no read.
    let unequal = LIVE_EDITED.replace(r#""tpQty":"0.2""#, r#""tpQty":"0.15""#);
    let (rows, reads) = listing(&unequal, LIVE_FILLS);
    assert_eq!((rows[0].0, rows[1].0, reads), (0.2, 0.15, 0));
    let limit = LIVE_EDITED.replace(r#""tpOrderType":"MARKET""#, r#""tpOrderType":"LIMIT""#);
    assert_eq!(listing(&limit, LIVE_FILLS), (SIZED, 0));
}

/// The position and its fills can both be one add behind the list, and still add up.
#[test]
fn fills_one_add_behind_the_list_do_not_make_a_whole_stop_sized() {
    let grown = LIVE_BOTH.replace(r#"Qty":"0.5""#, r#"Qty":"0.6""#);
    let (mut e, reads, mut timers, _) = reloaded_timed([&grown, LIVE_POSITION, LIVE_FILLS]);
    let whole = [(0.0, 0.0, true, 0.6264), (0.0, 0.0, true, 1.0007)];
    assert_eq!((legs(&e, "whole"), reads), (whole, 1));
    let add = LIVE_FILLS
        .replace(r#""total":"3""#, r#""total":"4""#)
        .replacen(
            r#""tradeList":["#,
            r#""tradeList":[{"tradeId":"4","orderId":"d","symbol":"XRPUSDT","qty":"0.2","side":"BUY","ctime":"1700000013000"},"#,
            1,
        );
    let now = LIVE_POSITION.replace(r#""qty":"0.4""#, r#""qty":"0.6""#);
    run_until(&mut e, &mut timers, 60_000.0, [&grown, &now, &add]);
    assert_eq!(legs(&e, "whole"), whole);
}

/// Fills that never add up are asked for ever more rarely.
#[test]
fn fills_that_never_add_up_back_off() {
    let behind = LIVE_FILLS.replacen(r#""qty":"0.35""#, r#""qty":"0.3""#, 1);
    let answers = [LIVE_EDITED, LIVE_POSITION, behind.as_str()];
    let (mut e, _, mut timers, _) = reloaded_timed(answers);
    let early = run_until(&mut e, &mut timers, 60_000.0, answers);
    let late = run_until(&mut e, &mut timers, 120_000.0, answers);
    assert!(late <= early && late < 10, "{early} then {late}");
    assert_eq!(legs(&e, "edited"), WHOLE);
}

/// One position's whole TP/SL and a partial one with the same fields, both at a size the position
/// has had, so neither its fields nor its fills tell which is whole.
fn two_unproven() -> String {
    let mut rows: serde_json::Value = serde_json::from_str(LIVE_BOTH).unwrap();
    let edited: serde_json::Value = serde_json::from_str(LIVE_EDITED).unwrap();
    let mut part = edited["data"][0].clone();
    (part["tpQty"], part["slQty"]) = ("0.4".into(), "0.4".into());
    rows["data"].as_array_mut().unwrap().insert(0, part);
    rows.to_string()
}

/// Live 2026-12-23: the position endpoint names no order, so an edit of the partial TP/SL sent
/// there moved the trader's whole stop instead.
#[test]
fn of_two_unproven_tpsls_on_a_position_one_is_whole_and_each_edit_names_its_order() {
    for (id, size, price) in [("edited", "0.4", 0.5733), ("whole", "0.5", 0.6264)] {
        let ((mut e, socket), _) =
            reloaded_with(&two_unproven(), LIVE_POSITION, XRP_PAIRS, LIVE_FILLS);
        let part = [(0.4, 0.4, true, 0.5733), (0.4, 0.4, true, 1.0319)];
        assert_eq!(legs(&e, "edited"), part);
        assert_eq!(legs(&e, "whole").map(|leg| leg.0), [0.0, 0.0]);
        // A typeless push proves nothing and keeps the size listed.
        event(
            &mut e,
            socket,
            r#"{"ch":"tpsl","data":{"event":"UPDATE","symbol":"XRPUSDT","orderId":"edited","positionId":"position-1","side":"Sell","status":"NEW","tpQty":"0.4","slQty":"0.4","slStopType":"Mark","slPrice":"0.5733"}}"#,
        );
        assert_eq!(legs(&e, "edited"), part);
        assert_eq!(legs(&e, id)[0].3, price);
        e.handle(
            200.0,
            Event::Command(Command::AmendOrder {
                command: 9,
                id: format!("{id}__position-1__sl"),
                price: Some(0.6),
                amount: None,
            }),
        );
        let write = requests(&mut e)
            .into_iter()
            .find(|r| r.method == Method::Post)
            .unwrap();
        assert!(
            write.url.ends_with("/futures/tpsl/modify_order"),
            "{}",
            write.url
        );
        let p: serde_json::Value = serde_json::from_str(write.body.as_deref().unwrap()).unwrap();
        assert_eq!(p["orderId"], id);
        assert!(p.get("positionId").is_none(), "{p}");
        assert_eq!((&p["slPrice"], &p["slQty"]), (&"0.6".into(), &size.into()));
        let tp = if id == "whole" { "1.0007" } else { "1.0319" };
        assert_eq!((&p["tpPrice"], &p["tpQty"]), (&tp.into(), &size.into()));
    }
}

/// At one size, the older order is the whole one, whatever the IDs: the list is newest first.
#[test]
fn of_two_unproven_tpsls_at_one_size_the_older_is_listed_whole() {
    for (part, whole) in [("9", "1"), ("1", "9")] {
        let two = two_unproven()
            .replace(r#""0.4""#, r#""0.5""#)
            .replace(r#""edited""#, &format!(r#""{part}""#))
            .replace(r#""whole""#, &format!(r#""{whole}""#));
        let ((e, _), _) = reloaded_with(&two, LIVE_POSITION, XRP_PAIRS, LIVE_FILLS);
        assert_eq!(legs(&e, part).map(|leg| leg.0), [0.5, 0.5]);
        assert_eq!(legs(&e, whole).map(|leg| leg.0), [0.0, 0.0]);
    }
}

/// Cancelling one leg names its order too, so the other order keeps both its legs.
#[test]
fn one_leg_of_two_unproven_tpsls_is_removed_by_its_orders_id() {
    for (id, size, stop) in [("edited", "0.4", "0.5733"), ("whole", "0.5", "0.6264")] {
        let ((mut e, _), _) = reloaded_with(&two_unproven(), LIVE_POSITION, XRP_PAIRS, LIVE_FILLS);
        prepared_now(&mut e);
        e.handle(
            200.0,
            Event::Command(Command::CancelOrders {
                command: 9,
                ids: vec![format!("{id}__position-1__tp")],
            }),
        );
        let write = requests(&mut e)
            .into_iter()
            .find(|r| r.method == Method::Post)
            .unwrap();
        assert!(write.url.ends_with("/futures/tpsl/modify_order"));
        let p: serde_json::Value = serde_json::from_str(write.body.as_deref().unwrap()).unwrap();
        assert_eq!(
            (&p["orderId"], &p["slPrice"], &p["slQty"]),
            (&id.into(), &stop.into(), &size.into())
        );
        assert!(p.get("tpPrice").is_none() && p.get("positionId").is_none());
    }
}

/// A new whole stop would copy the take profit of an order that may not be the position's own.
#[test]
fn a_whole_stop_is_refused_while_two_tpsls_could_be_the_positions() {
    let two = two_unproven();
    let ((mut e, _), _) = reloaded_with(&two, LIVE_POSITION, XRP_PAIRS, LIVE_FILLS);
    prepared_now(&mut e);
    let mut stop = protection(OrderType::StopLoss, 0.6);
    (stop.symbol, stop.side) = ("XRPUSDT".into(), OrderSide::Sell);
    e.handle(
        200.0,
        Event::Command(Command::PlaceOrders {
            command: 9,
            orders: vec![stop],
        }),
    );
    for _ in 0..10 {
        for action in prepared_now(&mut e) {
            match action {
                Action::Http(r) => {
                    assert_eq!(r.method, Method::Get, "{}", r.url);
                    let body = if r.url.contains("get_pending_positions") {
                        LIVE_POSITION
                    } else if r.url.contains("/tpsl/") {
                        &two
                    } else if r.url.contains("get_pending_orders") {
                        r#"{"code":0,"data":{"orderList":[]}}"#
                    } else {
                        ACCOUNT
                    };
                    reply(&mut e, r.id, body);
                }
                Action::Notice(safe_cex_engine::Notice::CommandFailed { command: 9, error }) => {
                    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::NotSent));
                    assert!(error.message.contains("covers the whole position"));
                    return;
                }
                _ => {}
            }
        }
    }
    panic!("no answer");
}

/// Once one of them is proven, the other is the only one that can be whole.
#[test]
fn a_typed_push_settles_which_of_two_tpsls_is_whole() {
    let two = two_unproven();
    let answers = [two.as_str(), LIVE_POSITION, LIVE_FILLS];
    let (mut e, _, mut timers, socket) = reloaded_timed(answers);
    event(
        &mut e,
        socket,
        r#"{"ch":"tpsl","data":{"event":"UPDATE","symbol":"XRPUSDT","orderId":"edited","positionId":"position-1","side":"Sell","status":"NEW","type":"POSITION_TPSL","tpQty":"0.4","slQty":"0.4","slStopType":"Mark","slPrice":"0.5733"}}"#,
    );
    assert_eq!(legs(&e, "edited").map(|leg| leg.0), [0.0, 0.0]);
    let [tpsl, positions, fills] = answers;
    let (_, _, armed) = answer_reads(&mut e, 100.0, tpsl, positions, XRP_PAIRS, fills);
    timers.extend(armed);
    run_until(&mut e, &mut timers, 5_000.0, answers);
    assert_eq!(legs(&e, "edited").map(|leg| leg.0), [0.0, 0.0]);
    assert_eq!(legs(&e, "whole").map(|leg| leg.0), [0.5, 0.5]);
}

/// A push typed `TPSL` names an untyped order sized, and later lists keep it so.
#[test]
fn a_typed_sized_push_takes_an_untyped_order_off_the_position() {
    let same = LIVE_POSITION.replace(r#""qty":"0.4""#, r#""qty":"0.2""#);
    let ((mut e, socket), _) = reloaded_with(LIVE_EDITED, &same, XRP_PAIRS, LIVE_FILLS);
    assert_eq!(legs(&e, "edited")[0], (0.0, 0.0, true, 0.5733));
    event(
        &mut e,
        socket,
        r#"{"ch":"tpsl","data":{"event":"UPDATE","symbol":"XRPUSDT","orderId":"edited","positionId":"position-1","leverage":"20","side":"Sell","positionMode":"HEDGE","status":"NEW","type":"TPSL","tpQty":"0.2","slQty":"0.2","tpStopType":"Mark","tpPrice":"1.0319","tpOrderType":"Market","tpOrderPrice":"0","slStopType":"Mark","slPrice":"0.5733","slOrderType":"Market","slOrderPrice":"0"}}"#,
    );
    assert_eq!(legs(&e, "edited")[0], (0.2, 0.2, true, 0.5733));
    let actions = prepared_now(&mut e);
    drive(&mut e, actions, LIVE_EDITED);
    assert_eq!(legs(&e, "edited")[0], (0.2, 0.2, true, 0.5733), "re-listed");
}

#[test]
fn a_position_tpsl_with_both_legs_lists_two_orders() {
    let (mut e, socket) = with_full_stop(false);
    let write = place(
        &mut e,
        3,
        protection(OrderType::TakeProfit, 90000.0),
        SL_ONLY,
    );
    reply(
        &mut e,
        write.id,
        r#"{"code":0,"data":{"orderId":"pos-tpsl"}}"#,
    );
    // The venue now holds both legs: it pushes the order, and the follow-up read lists it.
    prepared_now(&mut e);
    event(&mut e, socket, WS_BOTH);
    let actions = prepared_now(&mut e);
    drive(&mut e, actions, BOTH);
    let legs: Vec<_> = e
        .store()
        .orders()
        .iter()
        .filter(|o| o.status == OrderStatus::Open && o.id.starts_with("pos-tpsl"))
        .map(|o| (o.id.clone(), o.kind, o.price))
        .collect();
    assert_eq!(legs.len(), 2, "{legs:?}");
    assert!(
        legs.iter()
            .any(|(_, k, p)| *k == OrderType::StopLoss && *p == 100000.0),
        "{legs:?}"
    );
    assert!(
        legs.iter()
            .any(|(_, k, p)| *k == OrderType::TakeProfit && *p == 90000.0),
        "{legs:?}"
    );
    assert_ne!(legs[0].0, legs[1].0);
}

const PROVEN_PENDING: &str = r#"{"code":0,"data":[{"symbol":"BTCUSDT","id":"pos-tpsl","positionId":"position-1","type":"POSITION_TPSL","side":"BUY","status":"NEW","slPrice":"100000","slStopType":"MARK_PRICE"}]}"#;

const NULL_ID_ACK: &str = r#"{"code":0,"data":{"orderId":null,"clientId":null},"msg":"Success"}"#;

fn settle_null_id(
    e: &mut TestEngine,
    write: HttpRequest,
    command: u32,
    pending: &str,
) -> Vec<Action> {
    reply(e, write.id, NULL_ID_ACK);
    let actions = prepared_now(e);
    for action in &actions {
        if let Action::Notice(safe_cex_engine::Notice::CommandFailed { command: id, error }) =
            action
        {
            assert_ne!(*id, command, "{}", error.message);
        }
    }
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.method == Method::Post))
    );
    let read = actions
        .iter()
        .find_map(|a| match a {
            Action::Http(r)
                if r.url
                    .contains("/tpsl/get_pending_orders?limit=100&positionId=")
                    && r.method == Method::Get =>
            {
                Some(r)
            }
            _ => None,
        })
        .expect("immediate pending TP/SL read after null ID");
    reply(e, read.id, pending);
    let actions = prepared_now(e);
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.method == Method::Post))
    );
    actions
}

#[test]
fn null_id_position_stop_and_edit_resolve_from_pending_protection() {
    let (mut e, socket) = startup();
    let mut stop = protection(OrderType::StopLoss, 43400.0);
    stop.sl_trigger_type = Some(StopTriggerType::MarkPrice);
    let write = place(&mut e, 92, stop, NO_TPSL);
    let pending = PROVEN_PENDING.replace("100000", "43400");
    let actions = settle_null_id(&mut e, write, 92, &pending);
    assert!(actions.iter().any(|a| matches!(a, Action::Notice(safe_cex_engine::Notice::CommandDone { command: 92, result }) if result == r#"["pos-tpsl"]"#)), "{actions:?}");

    event(&mut e, socket, &WS_SL.replace("100000", "43400"));
    let actions = prepared_now(&mut e);
    drive(&mut e, actions, &pending);
    e.store_mut()
        .update_ticker("BTCUSDT", |ticker| ticker.mark = 42000.0);
    e.handle(
        101.,
        Event::Command(Command::AmendOrder {
            command: 93,
            id: "pos-tpsl".into(),
            price: Some(43300.0),
            amount: None,
        }),
    );
    let actions = prepared_now(&mut e);
    for a in &actions {
        if let Action::Notice(safe_cex_engine::Notice::CommandFailed { command: 93, error }) = a {
            panic!("{}", error.message);
        }
    }
    let writes = drive(&mut e, actions, &pending);
    let write = writes
        .into_iter()
        .find(|r| r.url.ends_with("/tpsl/position/modify_order"))
        .expect("position TP/SL amend");
    let actions = settle_null_id(&mut e, write, 93, &pending.replace("43400", "43300"));
    assert!(actions.iter().any(|a| matches!(a, Action::Notice(safe_cex_engine::Notice::CommandDone { command: 93, result }) if result == r#"["pos-tpsl"]"#)), "{actions:?}");
    assert_eq!(e.store().order("pos-tpsl").unwrap().price, 43300.0);
}

/// TEAL-1409: a position's stop moves in place while another order is unconfirmed.
#[test]
fn a_position_stop_moves_beside_an_unconfirmed_order() {
    let (mut e, socket) = startup();
    event(&mut e, socket, &WS_SL.replace("100000", "43400"));
    prepared_now(&mut e);
    let limit = serde_json::from_str(
        r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","price":30000,"amount":0.01}"#,
    );
    e.handle(
        2.0,
        Event::Command(Command::PlaceOrders {
            command: 92,
            orders: vec![limit.unwrap()],
        }),
    );
    let actions = prepared_now(&mut e);
    let lost = drive(&mut e, actions, NO_TPSL).remove(0);
    e.handle(
        3.0,
        Event::HttpFailed {
            request: lost.id,
            error: "response lost",
        },
    );
    prepared_now(&mut e);
    e.store_mut()
        .update_ticker("BTCUSDT", |ticker| ticker.mark = 42000.0);
    e.handle(
        4.0,
        Event::Command(Command::AmendOrder {
            command: 93,
            id: "pos-tpsl".into(),
            price: Some(43300.0),
            amount: None,
        }),
    );
    let actions = prepared_now(&mut e);
    assert!(
        actions.iter().any(
            |a| matches!(a, Action::Http(r) if r.url.ends_with("/tpsl/position/modify_order"))
        ),
        "{actions:?}"
    );
}

#[test]
fn ambiguous_position_stop_identity_remains_unknown_without_resending() {
    for same_id in [false, true] {
        let (mut e, _) = startup();
        let mut stop = protection(OrderType::StopLoss, 100000.0);
        stop.sl_trigger_type = Some(StopTriggerType::MarkPrice);
        let write = place(&mut e, 94, stop, NO_TPSL);
        let mut pending: serde_json::Value = serde_json::from_str(PROVEN_PENDING).unwrap();
        let mut other = pending["data"][0].clone();
        if same_id {
            other["status"] = "CANCELED".into();
        } else {
            other["id"] = "another-id".into();
        }
        pending["data"].as_array_mut().unwrap().push(other);
        let actions = settle_null_id(&mut e, write, 94, &pending.to_string());
        assert!(actions.iter().any(|a| matches!(a, Action::Notice(safe_cex_engine::Notice::CommandFailed { command: 94, error }) if error.outcome == Some(safe_cex_engine::Outcome::Unknown))), "{actions:?}");
        assert!(e.store().order("pos-tpsl").is_none());
    }
}

#[test]
fn frame_fed_position_stop_resolves_the_same_null_id_reply() {
    let mut e = engine(Options {
        key: Some("replay-key".into()),
        secret: Some("replay-secret".into()),
        ..Default::default()
    });
    e.set_frame_fed().unwrap();
    e.start(-1000.0);
    let actions = prepared_now(&mut e);
    drive(&mut e, actions, NO_TPSL);
    let mut stop = protection(OrderType::StopLoss, 43400.0);
    stop.sl_trigger_type = Some(StopTriggerType::MarkPrice);
    let write = place(&mut e, 95, stop, NO_TPSL);
    let actions = settle_null_id(
        &mut e,
        write,
        95,
        &PROVEN_PENDING.replace("100000", "43400"),
    );
    assert!(actions.iter().any(|a| matches!(a, Action::Notice(safe_cex_engine::Notice::CommandDone { command: 95, result }) if result == r#"["pos-tpsl"]"#)), "{actions:?}");
}

#[test]
fn partial_untyped_and_preexisting_rows_cannot_prove_a_null_id_write() {
    // Same typeless partial row as audit_findings.rs, at the requested trigger.
    let partial = r#"{"code":0,"data":[{"symbol":"BTCUSDT","id":"half","positionId":"position-1","tpPrice":null,"slPrice":"100000","tpQty":null,"slQty":"0.005","slStopType":"MARK_PRICE","slOrderType":"MARKET"}]}"#;
    for (preexisting, pending) in [
        (NO_TPSL, SL_ONLY.to_owned()),
        (NO_TPSL, partial.to_owned()),
        (
            NO_TPSL,
            PROVEN_PENDING.replace(r#""slPrice":"#, r#""slQty":"0.01","slPrice":"#),
        ),
        (
            NO_TPSL,
            PROVEN_PENDING.replace(
                r#""slPrice":"#,
                r#""tpPrice":"90000","tpStopType":"MARK_PRICE","slPrice":"#,
            ),
        ),
        (PROVEN_PENDING, PROVEN_PENDING.to_owned()),
    ] {
        let (mut e, _) = startup();
        let mut stop = protection(OrderType::StopLoss, 100000.0);
        stop.sl_trigger_type = Some(StopTriggerType::MarkPrice);
        let write = place(&mut e, 96, stop, preexisting);
        let actions = settle_null_id(&mut e, write, 96, &pending);
        assert!(actions.iter().any(|a| matches!(a, Action::Notice(safe_cex_engine::Notice::CommandFailed { command: 96, error }) if error.outcome == Some(safe_cex_engine::Outcome::Unknown))), "{actions:?}");
    }
}

#[test]
fn positional_data_and_quoted_zero_do_not_authorize_position_identity_reads() {
    for ack in [
        r#"{"code":0,"data":[null,null],"msg":"Success"}"#,
        r#"{"code":"0","data":{"orderId":null,"clientId":null},"msg":"Success"}"#,
    ] {
        let (mut e, _) = startup();
        let write = place(
            &mut e,
            97,
            protection(OrderType::StopLoss, 43400.0),
            NO_TPSL,
        );
        reply(&mut e, write.id, ack);
        let actions = prepared_now(&mut e);
        assert!(actions.iter().any(|a| matches!(a, Action::Notice(safe_cex_engine::Notice::CommandFailed { command: 97, error }) if error.outcome == Some(safe_cex_engine::Outcome::Unknown))), "{actions:?}");
    }
}

#[test]
fn typeless_pending_shape_requires_released_private_full_position_proof() {
    // Private capture spelling differs from REST and carries no modification time.
    let private = WS_SL.replace("Sell", "BUY").replace("MARK_PRICE", "Last");
    let pending = SL_ONLY.replace("MARK_PRICE", "LAST_PRICE");
    for (before_ack, private, done) in [
        (true, private.clone(), true),
        (false, private.clone(), true),
        (false, private.replace("pos-tpsl", "other-id"), false),
        (false, private.replace("100000", "110000"), false),
    ] {
        let (mut e, socket) = startup();
        let write = place(
            &mut e,
            98,
            protection(OrderType::StopLoss, 100000.0),
            NO_TPSL,
        );
        if before_ack {
            event(&mut e, socket, &private);
        }
        reply(&mut e, write.id, NULL_ID_ACK);
        let read = requests(&mut e)
            .into_iter()
            .find(|r| {
                r.url
                    .contains("/tpsl/get_pending_orders?limit=100&positionId=")
            })
            .unwrap();
        if !before_ack {
            event(&mut e, socket, &private);
        }
        reply(&mut e, read.id, &pending);
        let actions = prepared_now(&mut e);
        assert_eq!(actions.iter().any(|a| matches!(a, Action::Notice(safe_cex_engine::Notice::CommandDone { command: 98, result }) if result == r#"["pos-tpsl"]"#)), done, "{actions:?}");
        assert_eq!(actions.iter().any(|a| matches!(a, Action::Notice(safe_cex_engine::Notice::CommandFailed { command: 98, error }) if error.outcome == Some(safe_cex_engine::Outcome::Unknown))), !done, "{actions:?}");
    }
}

#[test]
fn typed_pending_readback_cannot_override_private_close() {
    let close = WS_SL.replace("CREATE", "CLOSE").replace("NEW", "CANCELED");
    for (update, close) in [
        (Some(WS_SL.replace("Sell", "BUY")), close.clone()),
        (None, close.replace(r#""positionId":"position-1","#, "")),
    ] {
        let (mut e, socket) = startup();
        let mut stop = protection(OrderType::StopLoss, 100000.0);
        stop.sl_trigger_type = Some(StopTriggerType::MarkPrice);
        let write = place(&mut e, 98, stop, NO_TPSL);
        reply(&mut e, write.id, NULL_ID_ACK);
        let read = requests(&mut e)
            .into_iter()
            .find(|r| {
                r.url
                    .contains("/tpsl/get_pending_orders?limit=100&positionId=")
            })
            .unwrap();
        if let Some(update) = &update {
            event(&mut e, socket, update);
        }
        event(&mut e, socket, &close);
        reply(&mut e, read.id, PROVEN_PENDING);
        let actions = prepared_now(&mut e);
        assert!(actions.iter().any(|a| matches!(a, Action::Notice(safe_cex_engine::Notice::CommandFailed { command: 98, error }) if error.outcome == Some(safe_cex_engine::Outcome::Unknown))), "{actions:?}");
        assert!(
            !e.store()
                .orders()
                .iter()
                .any(|row| row.id == "pos-tpsl" && row.status == OrderStatus::Open)
        );
    }
}

#[test]
fn incomplete_position_amend_ack_cannot_reuse_the_old_id() {
    let (mut e, _) = with_full_stop(true);
    e.handle(
        101.,
        Event::Command(Command::AmendOrder {
            command: 99,
            id: "pos-tpsl".into(),
            price: Some(101000.0),
            amount: None,
        }),
    );
    let write = requests(&mut e)
        .into_iter()
        .find(|r| r.url.ends_with("/tpsl/position/modify_order"))
        .unwrap();
    reply(&mut e, write.id, r#"{"code":0,"data":{},"msg":"Success"}"#);
    let actions = prepared_now(&mut e);
    assert!(actions.iter().any(|a| matches!(a, Action::Notice(safe_cex_engine::Notice::CommandFailed { command: 99, error }) if error.outcome == Some(safe_cex_engine::Outcome::Unknown))), "{actions:?}");
}

#[test]
fn pending_sibling_cancel_blocks_other_full_position_attribution() {
    for cancel_in_flight in [false, true] {
        let (mut e, socket) = startup();
        event(
            &mut e,
            socket,
            &WS_BOTH.replace("UPDATE", "CREATE").replace("Sell", "BUY"),
        );
        if cancel_in_flight {
            let tp = e
                .store()
                .orders()
                .iter()
                .find(|row| {
                    row.id.starts_with("pos-tpsl")
                        && row.kind == OrderType::TakeProfit
                        && row.status == OrderStatus::Open
                })
                .unwrap()
                .id
                .clone();
            e.handle(
                101.0,
                Event::Command(Command::CancelOrders {
                    command: 100,
                    ids: vec![tp],
                }),
            );
            let actions = prepared_now(&mut e);
            let cancels = drive(&mut e, actions, BOTH);
            assert!(
                cancels
                    .iter()
                    .any(|request| request.url.contains("/tpsl/position/modify_order")),
                "{:?}",
                cancels
                    .iter()
                    .map(|request| &request.url)
                    .collect::<Vec<_>>()
            );
        }
        let mut stop = protection(OrderType::StopLoss, 101000.0);
        stop.sl_trigger_type = Some(StopTriggerType::MarkPrice);
        let write = place(&mut e, 101, stop, BOTH);
        let payload: serde_json::Value =
            serde_json::from_str(write.body.as_ref().unwrap()).unwrap();
        let mut row = payload;
        row["id"] = "pos-tpsl".into();
        row["type"] = "POSITION_TPSL".into();
        row["side"] = "BUY".into();
        row["status"] = "NEW".into();
        let pending = serde_json::json!({"code":0,"data":[row]});
        let actions = settle_null_id(&mut e, write, 101, &pending.to_string());
        assert_eq!(actions.iter().any(|a| matches!(a, Action::Notice(safe_cex_engine::Notice::CommandFailed { command: 101, error }) if error.outcome == Some(safe_cex_engine::Outcome::Unknown))), cancel_in_flight, "{actions:?}");
        assert_eq!(
            actions.iter().any(|a| matches!(
                a,
                Action::Notice(safe_cex_engine::Notice::CommandDone { command: 101, .. })
            )),
            !cancel_in_flight,
            "{actions:?}"
        );
    }
}

#[test]
fn sparse_private_amend_update_vetoes_stale_typed_readback() {
    for symbol in [r#""symbol":"BTCUSDT","#, ""] {
        let (mut e, socket) = with_full_stop(true);
        e.handle(
            101.,
            Event::Command(Command::AmendOrder {
                command: 102,
                id: "pos-tpsl".into(),
                price: Some(101000.0),
                amount: None,
            }),
        );
        let write = requests(&mut e)
            .into_iter()
            .find(|r| r.url.ends_with("/tpsl/position/modify_order"))
            .unwrap();
        reply(&mut e, write.id, NULL_ID_ACK);
        let read = requests(&mut e)
            .into_iter()
            .find(|r| {
                r.url
                    .contains("/tpsl/get_pending_orders?limit=100&positionId=")
            })
            .unwrap();
        event(
            &mut e,
            socket,
            &format!(
                r#"{{"ch":"tpsl","data":{{"event":"UPDATE",{symbol}"orderId":"pos-tpsl","status":"NEW","slPrice":"102000"}}}}"#
            ),
        );
        reply(&mut e, read.id, &PROVEN_PENDING.replace("100000", "101000"));
        let actions = prepared_now(&mut e);
        assert!(actions.iter().any(|a| matches!(a, Action::Notice(safe_cex_engine::Notice::CommandFailed { command: 102, error }) if error.outcome == Some(safe_cex_engine::Outcome::Unknown))), "{actions:?}");
    }
}

#[test]
fn refused_attempt_private_evidence_does_not_prove_a_replacement() {
    let (mut e, socket) = startup();
    let mut stop = protection(OrderType::StopLoss, 100000.0);
    stop.sl_trigger_type = Some(StopTriggerType::MarkPrice);
    let write = place(&mut e, 103, stop, NO_TPSL);
    event(&mut e, socket, &WS_SL.replace("Sell", "BUY"));
    reply(&mut e, write.id, r#"{"code":10007,"msg":"expired"}"#);
    let replacement = requests(&mut e)
        .into_iter()
        .find(|r| r.url.ends_with("/tpsl/position/place_order"))
        .unwrap();
    let actions = settle_null_id(&mut e, replacement, 103, SL_ONLY);
    assert!(actions.iter().any(|a| matches!(a, Action::Notice(safe_cex_engine::Notice::CommandFailed { command: 103, error }) if error.outcome == Some(safe_cex_engine::Outcome::Unknown))), "{actions:?}");
}

#[test]
fn second_leg_null_ack_can_use_update_for_trusted_full_position_id() {
    let (mut e, socket) = with_full_stop(true);
    let mut tp = protection(OrderType::TakeProfit, 90000.0);
    tp.tp_trigger_type = Some(StopTriggerType::MarkPrice);
    let write = place(&mut e, 104, tp, SL_ONLY);
    event(&mut e, socket, &WS_BOTH.replace("Sell", "BUY"));
    let actions = settle_null_id(&mut e, write, 104, BOTH);
    assert!(actions.iter().any(|a| matches!(a, Action::Notice(safe_cex_engine::Notice::CommandDone { command: 104, result }) if result == r#"["pos-tpsl"]"#)), "{actions:?}");
}

#[test]
fn last_leg_cancel_ack_blocks_stale_full_position_readback() {
    let (mut e, _) = with_full_stop(true);
    let mut stop = protection(OrderType::StopLoss, 101000.0);
    stop.sl_trigger_type = Some(StopTriggerType::MarkPrice);
    let write = place(&mut e, 105, stop, SL_ONLY);
    reply(&mut e, write.id, NULL_ID_ACK);
    let pending_read = requests(&mut e)
        .into_iter()
        .find(|r| {
            r.url
                .contains("/tpsl/get_pending_orders?limit=100&positionId=")
        })
        .unwrap();
    e.handle(
        101.0,
        Event::Command(Command::CancelOrders {
            command: 106,
            ids: vec!["pos-tpsl".into()],
        }),
    );
    let actions = prepared_now(&mut e);
    let cancel = drive(&mut e, actions, SL_ONLY)
        .into_iter()
        .find(|r| r.url.ends_with("/tpsl/cancel_order"))
        .unwrap();
    reply(&mut e, cancel.id, r#"{"code":0,"data":{}}"#);
    prepared_now(&mut e);
    assert_eq!(
        e.store().order("pos-tpsl").unwrap().status,
        OrderStatus::Canceled
    );
    reply(
        &mut e,
        pending_read.id,
        &PROVEN_PENDING.replace("100000", "101000"),
    );
    let actions = prepared_now(&mut e);
    assert!(actions.iter().any(|a| matches!(a, Action::Notice(safe_cex_engine::Notice::CommandFailed { command: 105, error }) if error.outcome == Some(safe_cex_engine::Outcome::Unknown))), "{actions:?}");
    assert_eq!(
        e.store().order("pos-tpsl").unwrap().status,
        OrderStatus::Canceled
    );
}

#[test]
fn replacement_clears_private_conflict_and_ignores_partial_baseline() {
    let (mut e, socket) = startup();
    let mut stop = protection(OrderType::StopLoss, 100000.0);
    stop.sl_trigger_type = Some(StopTriggerType::MarkPrice);
    let partial = SL_ONLY.replace("pos-tpsl", "partial-tpsl");
    let write = place(&mut e, 107, stop, &partial);
    event(
        &mut e,
        socket,
        &WS_SL
            .replace("CREATE", "CLOSE")
            .replace("pos-tpsl", "partial-tpsl"),
    );
    reply(&mut e, write.id, r#"{"code":10007,"msg":"expired"}"#);
    let replacement = requests(&mut e)
        .into_iter()
        .find(|r| r.url.ends_with("/tpsl/position/place_order"))
        .unwrap();
    event(&mut e, socket, &WS_SL.replace("Sell", "BUY"));
    let actions = settle_null_id(&mut e, replacement, 107, SL_ONLY);
    assert!(actions.iter().any(|a| matches!(a, Action::Notice(safe_cex_engine::Notice::CommandDone { command: 107, result }) if result == r#"["pos-tpsl"]"#)), "{actions:?}");
}

#[test]
fn full_position_placement_requires_native_identity_in_direct_ack() {
    for data in [
        r#"{"clientId":"only-client"}"#,
        r#"{"orderId":null,"clientId":"only-client"}"#,
        r#"{"orderId":" ","clientId":null}"#,
        r#"{"orderId":null,"id":"other","clientId":null}"#,
        r#"{"orderId":null,"orderId":null,"clientId":null}"#,
    ] {
        let (mut e, _) = startup();
        let write = place(
            &mut e,
            108,
            protection(OrderType::StopLoss, 100000.0),
            NO_TPSL,
        );
        reply(
            &mut e,
            write.id,
            &format!(r#"{{"code":0,"data":{data},"msg":"Success"}}"#),
        );
        let actions = prepared_now(&mut e);
        assert!(actions.iter().any(|a| matches!(a, Action::Notice(safe_cex_engine::Notice::CommandFailed { command: 108, error }) if error.outcome == Some(safe_cex_engine::Outcome::Unknown))), "{actions:?}");
        assert!(!actions.iter().any(|a| matches!(a, Action::Http(r) if r.method == Method::Post || r.url.contains("/tpsl/get_pending_orders?limit=100&positionId="))));
    }
}

#[test]
fn sparse_private_close_survives_signature_refusal_and_replacement() {
    for (status, after_resign, mtime, drop_snapshot, unknown) in [
        ("CANCELED", false, "", false, true),
        ("SYSTEM_CANCELED", true, "", false, true),
        ("NEW", true, "", false, false),
        ("", true, "", false, false),
        ("CANCELED", true, r#","mtime":"1""#, false, false),
        ("CANCELED", true, r#","mtime":"1""#, true, false),
    ] {
        let (mut e, socket) = with_full_stop(true);
        let mut tp = protection(OrderType::TakeProfit, 90000.0);
        tp.tp_trigger_type = Some(StopTriggerType::MarkPrice);
        let baseline = SL_ONLY.replace(r#""slPrice":"#, r#""mtime":"1000","slPrice":"#);
        let write = place(&mut e, 109, tp, &baseline);
        let status_field = if status.is_empty() {
            String::new()
        } else {
            format!(r#","status":"{status}""#)
        };
        let close = format!(
            r#"{{"ch":"tpsl","data":{{"event":"CLOSE","orderId":"pos-tpsl"{status_field}{mtime}}}}}"#
        );
        if !after_resign {
            event(&mut e, socket, &close);
        }
        reply(&mut e, write.id, r#"{"code":10007,"msg":"expired"}"#);
        let replacement = requests(&mut e)
            .into_iter()
            .find(|r| r.url.ends_with("/tpsl/position/place_order"))
            .unwrap();
        if after_resign {
            if !mtime.is_empty() {
                assert!(e.store().order("pos-tpsl").unwrap().last_update > 1.0);
            }
            if drop_snapshot {
                e.store_mut().set_orders(Vec::new());
                assert!(e.store().order("pos-tpsl").is_none());
                assert!(e.store().lost_order("pos-tpsl").unwrap().last_update > 1.0);
            }
            event(&mut e, socket, &close);
        }
        let actions = settle_null_id(
            &mut e,
            replacement,
            109,
            &BOTH
                .replace(
                    r#""symbol":"BTCUSDT""#,
                    r#""symbol":"BTCUSDT","type":"POSITION_TPSL","status":"NEW","side":"BUY""#,
                )
                .replace(r#""0.01""#, r#""0""#),
        );
        assert_eq!(actions.iter().any(|a| matches!(a, Action::Notice(safe_cex_engine::Notice::CommandFailed { command: 109, error }) if error.outcome == Some(safe_cex_engine::Outcome::Unknown))), unknown, "{status} {mtime} {after_resign}: {actions:?}");
        assert_eq!(
            actions.iter().any(|a| matches!(
                a,
                Action::Notice(safe_cex_engine::Notice::CommandDone { command: 109, .. })
            )),
            !unknown,
            "{actions:?}"
        );
    }
}

#[test]
fn sparse_close_uses_both_lost_leg_timestamps_after_tpsl_snapshot() {
    let (mut e, socket) = startup();
    let initial = prepared_now(&mut e);
    drive(&mut e, initial, NO_TPSL);
    let event_with_time = WS_BOTH
        .replace("pos-tpsl", "opaque__native-id")
        .replace(r#""event":"UPDATE""#, r#""event":"CREATE","mtime":"1000""#);
    event(&mut e, socket, &event_with_time);
    let snapshot = prepared_now(&mut e);
    drive(
        &mut e,
        snapshot,
        &BOTH
            .replace("pos-tpsl", "opaque__native-id")
            .replace(r#""tpPrice":"#, r#""mtime":"1000","tpPrice":"#),
    );
    let sl = "opaque__native-id__position-1__sl";
    let tp = "opaque__native-id__position-1__tp";
    assert!(e.store().order(sl).is_some() && e.store().order(tp).is_some());
    e.handle(
        101.0,
        Event::Command(Command::AmendOrder {
            command: 110,
            id: sl.into(),
            price: Some(101000.0),
            amount: None,
        }),
    );
    let write = requests(&mut e)
        .into_iter()
        .find(|r| r.url.ends_with("/tpsl/position/modify_order"))
        .unwrap();

    // An unrelated event schedules an ordinary snapshot while the write is released.
    event(
        &mut e,
        socket,
        r#"{"ch":"tpsl","data":{"event":"UPDATE","symbol":"BTCUSDT","orderId":"other"}}"#,
    );
    let snapshot = prepared_now(&mut e);
    drive(&mut e, snapshot, NO_TPSL);
    for id in [sl, tp] {
        assert!(e.store().order(id).is_none(), "{id}");
        assert!(e.store().lost_order(id).unwrap().last_update > 1.0, "{id}");
    }
    event(
        &mut e,
        socket,
        r#"{"ch":"tpsl","data":{"event":"CLOSE","orderId":"opaque__native-id","status":"CANCELED","mtime":"1"}}"#,
    );
    let pending = BOTH
        .replace("pos-tpsl", "opaque__native-id")
        .replace("100000", "101000")
        .replace(
            r#""symbol":"BTCUSDT""#,
            r#""symbol":"BTCUSDT","type":"POSITION_TPSL","status":"NEW","side":"BUY""#,
        )
        .replace(r#""0.01""#, r#""0""#);
    let actions = settle_null_id(&mut e, write, 110, &pending);
    assert!(
        actions.iter().any(|a| matches!(
            a,
            Action::Notice(safe_cex_engine::Notice::CommandDone { command: 110, .. })
        )),
        "{actions:?}"
    );
}

#[test]
fn sparse_terminal_close_before_native_id_is_known_blocks_placement_readback() {
    let (mut e, socket) = startup();
    let mut stop = protection(OrderType::StopLoss, 100000.0);
    stop.sl_trigger_type = Some(StopTriggerType::MarkPrice);
    let write = place(&mut e, 111, stop, NO_TPSL);
    event(
        &mut e,
        socket,
        r#"{"ch":"tpsl","data":{"event":"CLOSE","orderId":"pos-tpsl","status":"CANCELED"}}"#,
    );
    let actions = settle_null_id(&mut e, write, 111, PROVEN_PENDING);
    assert!(actions.iter().any(|a| matches!(a, Action::Notice(safe_cex_engine::Notice::CommandFailed { command: 111, error }) if error.outcome == Some(safe_cex_engine::Outcome::Unknown))), "{actions:?}");
    assert!(e.store().order("pos-tpsl").is_none());
}

#[test]
fn full_position_amend_accepts_lossless_numeric_native_ack() {
    const RAW: &str = "9007199254740993";
    let (mut e, socket) = startup();
    let initial = prepared_now(&mut e);
    drive(&mut e, initial, NO_TPSL);
    event(&mut e, socket, &WS_SL.replace("pos-tpsl", RAW));
    let snapshot = prepared_now(&mut e);
    drive(&mut e, snapshot, &SL_ONLY.replace("pos-tpsl", RAW));
    e.handle(
        101.,
        Event::Command(Command::AmendOrder {
            command: 112,
            id: RAW.into(),
            price: Some(101000.0),
            amount: None,
        }),
    );
    let write = requests(&mut e)
        .into_iter()
        .find(|r| r.url.ends_with("/tpsl/position/modify_order"))
        .unwrap();
    reply(
        &mut e,
        write.id,
        &format!(r#"{{"code":0,"data":{{"orderId":{RAW}}}}}"#),
    );
    let actions = prepared_now(&mut e);
    assert!(actions.iter().any(|a| matches!(a, Action::Notice(safe_cex_engine::Notice::CommandDone { command: 112, result }) if result == &format!(r#"["{RAW}"]"#))), "{actions:?}");
}

#[test]
fn display_leg_id_does_not_supply_freshness_or_terminal_state_for_another_native_id() {
    const COLLISION: &str = "pos-tpsl__position-2__sl";
    for close_candidate in [false, true] {
        let (mut e, socket) = startup();
        // A different position owns the derived display ID that equals this candidate's raw ID.
        let other_update = WS_BOTH
            .replace("position-1", "position-2")
            .replace(r#""event":"UPDATE""#, r#""event":"CREATE","mtime":"1000""#);
        let mut stop = protection(OrderType::StopLoss, 101000.0);
        stop.sl_trigger_type = Some(StopTriggerType::MarkPrice);
        let write = place(&mut e, 113, stop, NO_TPSL);
        event(&mut e, socket, &other_update);
        assert!(e.store().order(COLLISION).unwrap().last_update > 1.0);
        if close_candidate {
            event(
                &mut e,
                socket,
                &format!(
                    r#"{{"ch":"tpsl","data":{{"event":"CLOSE","orderId":"{COLLISION}","status":"CANCELED","mtime":"1"}}}}"#
                ),
            );
        } else {
            e.store_mut()
                .update_order(COLLISION, |row| row.status = OrderStatus::Canceled);
        }
        let pending = PROVEN_PENDING
            .replace("pos-tpsl", COLLISION)
            .replace("100000", "101000");
        let actions = settle_null_id(&mut e, write, 113, &pending);
        assert_eq!(
            actions.iter().any(|a| matches!(
                a,
                Action::Notice(safe_cex_engine::Notice::CommandDone { command: 113, .. })
            )),
            !close_candidate,
            "{actions:?}"
        );
    }
}

#[test]
fn sparse_update_for_unassigned_id_vetoes_only_its_readback_candidate() {
    for (raw, unknown) in [("pos-tpsl", true), ("other-id", false)] {
        let (mut e, socket) = startup();
        let mut stop = protection(OrderType::StopLoss, 100000.0);
        stop.sl_trigger_type = Some(StopTriggerType::MarkPrice);
        let write = place(&mut e, 114, stop, NO_TPSL);
        event(
            &mut e,
            socket,
            &format!(
                r#"{{"ch":"tpsl","data":{{"event":"UPDATE","orderId":"{raw}","positionId":"position-1","status":"NEW","slPrice":"102000"}}}}"#
            ),
        );
        let actions = settle_null_id(&mut e, write, 114, PROVEN_PENDING);
        assert_eq!(actions.iter().any(|a| matches!(a, Action::Notice(safe_cex_engine::Notice::CommandFailed { command: 114, error }) if error.outcome == Some(safe_cex_engine::Outcome::Unknown))), unknown, "{actions:?}");
        assert_eq!(
            actions.iter().any(|a| matches!(
                a,
                Action::Notice(safe_cex_engine::Notice::CommandDone { command: 114, .. })
            )),
            !unknown,
            "{actions:?}"
        );
    }
}

#[test]
fn confirmed_cancel_blocks_stale_readback_after_live_row_is_removed() {
    let (mut e, _) = with_full_stop(true);
    e.handle(
        101.,
        Event::Command(Command::CancelOrders {
            command: 115,
            ids: vec!["pos-tpsl".into()],
        }),
    );
    let actions = prepared_now(&mut e);
    let cancel = drive(&mut e, actions, SL_ONLY)
        .into_iter()
        .find(|r| r.url.ends_with("/tpsl/cancel_order"))
        .unwrap();
    reply(&mut e, cancel.id, r#"{"code":0,"data":{}}"#);
    prepared_now(&mut e);
    assert_eq!(
        e.store().order("pos-tpsl").unwrap().status,
        OrderStatus::Canceled
    );
    e.store_mut().set_orders(Vec::new());
    let mut stop = protection(OrderType::StopLoss, 100000.0);
    stop.sl_trigger_type = Some(StopTriggerType::MarkPrice);
    let write = place(&mut e, 116, stop, NO_TPSL);
    let actions = settle_null_id(&mut e, write, 116, PROVEN_PENDING);
    assert!(actions.iter().any(|a| matches!(a, Action::Notice(safe_cex_engine::Notice::CommandFailed { command: 116, error }) if error.outcome == Some(safe_cex_engine::Outcome::Unknown))), "{actions:?}");
    assert!(e.store().order("pos-tpsl").is_none());
}

#[test]
fn protection_cancel_ack_affects_only_the_native_order_sent() {
    const RAW: &str = "pos-tpsl__position-1__sl";
    let (mut e, socket) = startup();
    let initial = prepared_now(&mut e);
    drive(&mut e, initial, NO_TPSL);
    let existing = WS_BOTH.replace("UPDATE", "CREATE");
    event(&mut e, socket, &existing);
    let target = existing
        .replace("position-1", "position-2")
        .replace("pos-tpsl", RAW);
    event(&mut e, socket, &target);
    let ids = [
        format!("{RAW}__position-2__tp"),
        format!("{RAW}__position-2__sl"),
    ];
    e.handle(
        101.0,
        Event::Command(Command::CancelOrders {
            command: 117,
            ids: ids.to_vec(),
        }),
    );
    let mut pending: serde_json::Value = serde_json::from_str(BOTH).unwrap();
    let target_pending: serde_json::Value = serde_json::from_str(
        &BOTH
            .replace("position-1", "position-2")
            .replace("pos-tpsl", RAW),
    )
    .unwrap();
    pending["data"]
        .as_array_mut()
        .unwrap()
        .push(target_pending["data"][0].clone());
    let actions = prepared_now(&mut e);
    let cancel = drive(&mut e, actions, &pending.to_string())
        .into_iter()
        .find(|r| r.url.ends_with("/tpsl/cancel_order"))
        .unwrap();
    let body: serde_json::Value = serde_json::from_str(cancel.body.as_ref().unwrap()).unwrap();
    assert_eq!(body["orderId"], RAW);
    reply(&mut e, cancel.id, r#"{"code":0,"data":{}}"#);
    prepared_now(&mut e);
    for id in &ids {
        assert_eq!(e.store().order(id).unwrap().status, OrderStatus::Canceled);
    }
    assert_eq!(e.store().order(RAW).unwrap().status, OrderStatus::Open);
    event(&mut e, socket, &WS_BOTH.replace("100000", "102000"));
    assert_eq!(e.store().order(RAW).unwrap().price, 102000.0);
}

#[test]
fn full_position_placement_accepts_lossless_numeric_id_alias() {
    let (mut e, _) = startup();
    let write = place(
        &mut e,
        118,
        protection(OrderType::StopLoss, 100000.0),
        NO_TPSL,
    );
    reply(
        &mut e,
        write.id,
        r#"{"code":0,"data":{"id":9007199254740993}}"#,
    );
    let actions = prepared_now(&mut e);
    assert!(actions.iter().any(|a| matches!(a, Action::Notice(safe_cex_engine::Notice::CommandDone { command: 118, result }) if result == r#"["9007199254740993"]"#)), "{actions:?}");
}

#[test]
fn retired_private_socket_cannot_prove_typeless_readback() {
    let (mut e, socket) = startup();
    let mut stop = protection(OrderType::StopLoss, 100000.0);
    stop.sl_trigger_type = Some(StopTriggerType::MarkPrice);
    let write = place(&mut e, 119, stop, NO_TPSL);
    event(&mut e, socket, &WS_SL.replace("Sell", "BUY"));
    e.handle(101.0, Event::WsClosed { socket, code: 1006 });
    let actions = settle_null_id(&mut e, write, 119, SL_ONLY);
    assert!(actions.iter().any(|a| matches!(a, Action::Notice(safe_cex_engine::Notice::CommandFailed { command: 119, error }) if error.outcome == Some(safe_cex_engine::Outcome::Unknown))), "{actions:?}");
}

#[test]
fn an_unconfirmed_two_leg_cancel_leaves_both_legs_listed() {
    // A matching receipt reads TP/SL history first (protection_cancel_confirmation.rs).
    for (status, body) in [
        (
            200,
            r#"{"code":0,"data":{"failureList":[["pos-tpsl","Order not found",20007]]}}"#,
        ),
        (200, r#"{"code":0,"data":{"orderId":"foreign"}}"#),
        (
            200,
            r#"{"code":0,"data":{"successList":[{"orderId":"pos-tpsl","errorCode":20003}]}}"#,
        ),
        (
            200,
            r#"{"code":0,"data":{"successList":[{"orderId":"foreign"}]}}"#,
        ),
        (
            200,
            r#"{"code":0,"data":{"successList":[{"orderId":"pos-tpsl"},{"orderId":"pos-tpsl"}]}}"#,
        ),
        (
            200,
            r#"{"code":0,"data":{"successList":[{"orderId":"pos-tpsl"}],"failureList":[{"orderId":"pos-tpsl","errorCode":20003}]}}"#,
        ),
        (
            200,
            r#"{"code":0,"data":{"failureList":[{"errorCode":20003},{"errorCode":20003}]}}"#,
        ),
        (
            200,
            r#"{"code":0,"data":{"successList":[{"orderId":"pos-tpsl"}],"failureList":[{"orderId":"other","errorCode":20003}]}}"#,
        ),
        (
            200,
            r#"{"code":0,"data":{"failureList":[{"orderId":"pos-tpsl","errorCode":20003},{"orderId":"pos-tpsl","errorCode":20007}]}}"#,
        ),
        (
            200,
            r#"{"code":0,"data":{"failureList":[{"orderId":"pos-tpsl","errorCode":20003},{"orderId":"pos-tpsl","errorCode":20003}]}}"#,
        ),
        (
            200,
            r#"{"code":0,"data":{"failureList":[{"orderId":"pos-tpsl","errorCode":20003}]}}"#,
        ),
        (200, r#"{"code":20003,"msg":"business refusal"}"#),
        (503, r#"{"code":20007,"msg":"Order not found"}"#),
    ] {
        let (mut e, socket) = startup();
        event(&mut e, socket, &WS_BOTH.replace("UPDATE", "CREATE"));
        let actions = prepared_now(&mut e);
        drive(&mut e, actions, BOTH);
        e.handle(
            101.0,
            Event::Command(Command::CancelOrders {
                command: 120,
                ids: vec![
                    "pos-tpsl__position-1__tp".into(),
                    "pos-tpsl__position-1__sl".into(),
                ],
            }),
        );
        let actions = prepared_now(&mut e);
        let cancel = drive(&mut e, actions, BOTH)
            .into_iter()
            .find(|r| r.url.ends_with("/tpsl/cancel_order"))
            .unwrap();
        e.handle(
            0.0,
            Event::HttpResponse {
                request: cancel.id,
                response: safe_cex_engine::Response {
                    status,
                    headers: "",
                    body,
                },
            },
        );
        let actions = prepared_now(&mut e);
        assert!(
            actions.iter().any(|a| matches!(
                a,
                Action::Notice(safe_cex_engine::Notice::CommandFailed { command: 120, .. })
            )),
            "{actions:?}"
        );
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, Action::Http(r) if r.method == Method::Post))
        );
        let error = actions
            .iter()
            .find_map(|action| match action {
                Action::Notice(safe_cex_engine::Notice::CommandFailed {
                    command: 120,
                    error,
                }) => Some(error),
                _ => None,
            })
            .unwrap();
        let rejected = body.contains(r#""code":20003"#)
            || body
                == r#"{"code":0,"data":{"failureList":[{"orderId":"pos-tpsl","errorCode":20003}]}}"#;
        assert_eq!(
            error.outcome,
            Some(if rejected {
                safe_cex_engine::Outcome::Rejected
            } else {
                safe_cex_engine::Outcome::Unknown
            }),
            "{body}: {error:?}"
        );
        if status == 503 {
            assert_eq!(
                error.cause_code,
                Some(safe_cex_engine::ErrorCause::WriteHttp5xx)
            );
        }
        assert_eq!(
            e.store().order("pos-tpsl__position-1__tp").unwrap().status,
            OrderStatus::Open
        );
        // Parent remains live and its stream updates still apply.
        let sl = "pos-tpsl__position-1__sl";
        assert_eq!(e.store().order(sl).unwrap().status, OrderStatus::Open);
        event(&mut e, socket, &WS_BOTH.replace("100000", "102000"));
        assert_eq!(e.store().order(sl).unwrap().price, 102000.0);
    }
}

#[test]
fn colliding_display_id_is_not_a_parent_for_leg_add() {
    let (mut e, socket) = startup();
    let existing = WS_BOTH.replace("UPDATE", "CREATE");
    event(&mut e, socket, &existing);
    let collision = "pos-tpsl__position-1__sl";
    let update = WS_BOTH
        .replace("position-1", "position-2")
        .replace("pos-tpsl", collision);
    event(&mut e, socket, &update);
    assert_eq!(e.store().order(collision).unwrap().price, 100000.0);
    assert!(
        e.store()
            .order(&format!("{collision}__position-2__tp"))
            .is_none()
    );
}

#[test]
fn attributable_single_protection_cancel_failure_stays_rejected() {
    let (mut e, _) = with_full_stop(true);
    e.handle(
        101.,
        Event::Command(Command::CancelOrders {
            command: 121,
            ids: vec!["pos-tpsl".into()],
        }),
    );
    let actions = prepared_now(&mut e);
    let cancel = drive(&mut e, actions, SL_ONLY)
        .into_iter()
        .find(|r| r.url.ends_with("/tpsl/cancel_order"))
        .unwrap();
    reply(
        &mut e,
        cancel.id,
        r#"{"code":0,"data":{"failureList":[{"orderId":"pos-tpsl","errorCode":20003}]}}"#,
    );
    let actions = prepared_now(&mut e);
    assert!(actions.iter().any(|a| matches!(a, Action::Notice(safe_cex_engine::Notice::CommandFailed { command: 121, error }) if error.outcome == Some(safe_cex_engine::Outcome::Rejected))), "{actions:?}");
    assert_eq!(
        e.store().order("pos-tpsl").unwrap().status,
        OrderStatus::Open
    );
}

fn unknown(actions: &[Action], command: u32) -> bool {
    actions.iter().any(|a| matches!(a, Action::Notice(safe_cex_engine::Notice::CommandFailed { command: id, error }) if *id == command && error.outcome == Some(safe_cex_engine::Outcome::Unknown)))
}

fn mark_stop(price: f64) -> PlaceOrderOpts {
    let mut stop = protection(OrderType::StopLoss, price);
    stop.sl_trigger_type = Some(StopTriggerType::MarkPrice);
    stop
}

#[test]
fn null_id_readback_rejects_a_row_differing_in_one_identity_field() {
    for (from, to) in [
        (
            r#""positionId":"position-1""#,
            r#""positionId":"position-2""#,
        ),
        (r#""side":"BUY""#, r#""side":"SELL""#),
        (r#""symbol":"BTCUSDT""#, r#""symbol":"ETHUSDT""#),
        (
            r#""slStopType":"MARK_PRICE""#,
            r#""slStopType":"LAST_PRICE""#,
        ),
    ] {
        let (mut e, _) = startup();
        let write = place(&mut e, 130, mark_stop(100000.0), NO_TPSL);
        let pending = PROVEN_PENDING.replace(from, to);
        assert_ne!(pending, PROVEN_PENDING);
        let actions = settle_null_id(&mut e, write, 130, &pending);
        assert!(unknown(&actions, 130), "{to}: {actions:?}");
        assert!(e.store().order("pos-tpsl").is_none(), "{to}");
    }
}

#[test]
fn null_id_readback_picks_its_own_side_when_both_hedge_sides_are_protected() {
    let (mut e, _) = startup();
    let write = place(&mut e, 131, mark_stop(100000.0), NO_TPSL);
    let mut pending: serde_json::Value = serde_json::from_str(PROVEN_PENDING).unwrap();
    let mut other = pending["data"][0].clone();
    other["id"] = "other-side".into();
    other["positionId"] = "position-2".into();
    other["side"] = "SELL".into();
    pending["data"].as_array_mut().unwrap().insert(0, other);
    let actions = settle_null_id(&mut e, write, 131, &pending.to_string());
    assert!(actions.iter().any(|a| matches!(a, Action::Notice(safe_cex_engine::Notice::CommandDone { command: 131, result }) if result == r#"["pos-tpsl"]"#)), "{actions:?}");
}

#[test]
fn null_id_edit_never_adopts_another_id_at_the_new_trigger() {
    let (mut e, socket) = startup();
    let write = place(&mut e, 132, mark_stop(43400.0), NO_TPSL);
    let pending = PROVEN_PENDING.replace("100000", "43400");
    settle_null_id(&mut e, write, 132, &pending);
    event(&mut e, socket, &WS_SL.replace("100000", "43400"));
    let actions = prepared_now(&mut e);
    drive(&mut e, actions, &pending);
    e.store_mut()
        .update_ticker("BTCUSDT", |ticker| ticker.mark = 42000.0);
    e.handle(
        101.,
        Event::Command(Command::AmendOrder {
            command: 133,
            id: "pos-tpsl".into(),
            price: Some(43300.0),
            amount: None,
        }),
    );
    let actions = prepared_now(&mut e);
    let write = drive(&mut e, actions, &pending)
        .into_iter()
        .find(|r| r.url.ends_with("/tpsl/position/modify_order"))
        .expect("position TP/SL amend");
    let moved = pending
        .replace("43400", "43300")
        .replace("pos-tpsl", "other-id");
    let actions = settle_null_id(&mut e, write, 133, &moved);
    assert!(unknown(&actions, 133), "{actions:?}");
    assert!(
        !e.store()
            .orders()
            .iter()
            .any(|row| row.id.starts_with("other-id")),
        "{:?}",
        e.store().orders()
    );
}

#[test]
fn null_id_readback_is_one_bounded_read_and_its_failure_stays_unknown() {
    for failure in ["transport", "503", "non-json"] {
        let (mut e, _) = startup();
        let write = place(&mut e, 134, mark_stop(100000.0), NO_TPSL);
        reply(&mut e, write.id, NULL_ID_ACK);
        let read = prepared_now(&mut e)
            .into_iter()
            .find_map(|a| match a {
                Action::Http(r)
                    if r.url
                        .contains("/tpsl/get_pending_orders?limit=100&positionId=") =>
                {
                    Some(r)
                }
                _ => None,
            })
            .expect("pending TP/SL read after null ID");
        assert_eq!(read.timeout_ms, Some(5000), "{failure}");
        match failure {
            "transport" => e.handle(
                0.0,
                Event::HttpFailed {
                    request: read.id,
                    error: "timed out",
                },
            ),
            "503" => e.handle(
                0.0,
                Event::HttpResponse {
                    request: read.id,
                    response: safe_cex_engine::Response {
                        status: 503,
                        headers: "",
                        body: r#"{"code":503,"msg":"Service Unavailable"}"#,
                    },
                },
            ),
            _ => reply(&mut e, read.id, "<html>Bad gateway</html>"),
        }
        let actions = prepared_now(&mut e);
        assert!(unknown(&actions, 134), "{failure}: {actions:?}");
        assert!(
            !actions.iter().any(|a| matches!(a, Action::Http(r)
                if r.method == Method::Post || r.url.contains("/tpsl/get_pending_orders?limit=100&positionId="))),
            "{failure}: {actions:?}"
        );
    }
}

/// Live capture 2026-12-24 (TEAL-1144), ids replaced and prices scaled: moving a whole-position
/// stop or take profit answers null ids, and the stop's push leaves out a MARK `slStopType`.
fn live_whole_row(tp: Option<&str>, sl: Option<&str>) -> String {
    let price = |p: Option<&str>| p.map_or("null".to_owned(), |p| format!(r#""{p}""#));
    let basis = |p: Option<&str>| p.map_or("LAST_PRICE", |_| "MARK_PRICE");
    format!(
        r#"{{"code":0,"data":[{{"id":"whole","positionId":"position-1","symbol":"BTCUSDT","base":"BTC","quote":"USDT","tpPrice":{},"tpStopType":"{}","slPrice":{},"slStopType":"{}","tpOrderType":null,"tpOrderPrice":null,"slOrderType":null,"slOrderPrice":null,"tpQty":"0.01","slQty":"0.01"}}],"msg":"Success"}}"#,
        price(tp),
        basis(tp),
        price(sl),
        basis(sl)
    )
}
fn live_whole_push(legs: &str) -> String {
    format!(
        r#"{{"ch":"tpsl","ts":1,"data":{{"event":"UPDATE","symbol":"BTCUSDT","orderId":"whole","positionId":"position-1","leverage":"20","side":"Buy","positionMode":"HEDGE","status":"NEW","ctime":"2026-12-24T00:00:00.000000000Z","type":"POSITION_TPSL",{legs}}}}}"#
    )
}
const LIVE_SL_MOVE: &str =
    r#""slQty":"0","slPrice":"101000","slOrderType":"Market","slOrderPrice":"0""#;
const LIVE_TP_MOVE: &str = r#""tpQty":"0","tpStopType":"Mark","tpPrice":"89000","tpOrderType":"Market","tpOrderPrice":"0","slStopType":"Mark""#;

/// Moves the whole order listed as `before` through `edit` or a new placement. The venue answers
/// null ids, pushes `push`, then lists `after`. Returns the outcome of command 140.
fn live_move(
    edit: bool,
    kind: OrderType,
    price: f64,
    before: &str,
    push: &str,
    after: &str,
) -> (TestEngine, Vec<Action>) {
    let (mut e, socket) = reloaded(before);
    let write = if edit {
        let id = e
            .store()
            .orders()
            .iter()
            .find(|row| row.kind == kind)
            .unwrap()
            .id
            .clone();
        e.handle(
            101.0,
            Event::Command(Command::AmendOrder {
                command: 140,
                id,
                price: Some(price),
                amount: None,
            }),
        );
        let actions = prepared_now(&mut e);
        drive(&mut e, actions, before)
            .into_iter()
            .find(|r| r.url.ends_with("/tpsl/position/modify_order"))
            .expect("whole TP/SL edit")
    } else {
        let mut o = protection(kind, price);
        o.sl_trigger_type = Some(StopTriggerType::MarkPrice);
        o.tp_trigger_type = Some(StopTriggerType::MarkPrice);
        place(&mut e, 140, o, before)
    };
    reply(&mut e, write.id, NULL_ID_ACK);
    let actions = prepared_now(&mut e);
    event(&mut e, socket, push);
    let read = actions
        .iter()
        .find_map(|a| match a {
            Action::Http(r)
                if r.url
                    .contains("/tpsl/get_pending_orders?limit=100&positionId=") =>
            {
                Some(r.id)
            }
            _ => None,
        })
        .expect("pending TP/SL read after null IDs");
    reply(&mut e, read, after);
    let actions = prepared_now(&mut e);
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Http(r) if r.method == Method::Post)),
        "a move is never sent twice: {actions:?}"
    );
    (e, actions)
}

#[test]
fn a_live_whole_position_move_is_confirmed() {
    let (sl, tp) = (OrderType::StopLoss, OrderType::TakeProfit);
    let both = r#""tpQty":"0","slQty":"0","tpStopType":"Mark","tpPrice":"90000","tpOrderType":"Market","tpOrderPrice":"0","slStopType":"Mark","slPrice":"101000","slOrderType":"Market","slOrderPrice":"0""#;
    for edit in [true, false] {
        for (kind, price, before, legs, after) in [
            (
                sl,
                101000.0,
                live_whole_row(None, Some("100000")),
                LIVE_SL_MOVE,
                live_whole_row(None, Some("101000")),
            ),
            (
                tp,
                89000.0,
                live_whole_row(Some("90000"), None),
                LIVE_TP_MOVE,
                live_whole_row(Some("89000"), None),
            ),
        ] {
            let (e, actions) =
                live_move(edit, kind, price, &before, &live_whole_push(legs), &after);
            assert!(actions.iter().any(|a| matches!(a, Action::Notice(safe_cex_engine::Notice::CommandDone { command: 140, result }) if result == r#"["whole"]"#)), "edit={edit} {kind:?}: {actions:?}");
            let row = e.store().order("whole").unwrap();
            assert_eq!((row.price, row.amount), (price, 0.0));
            assert_eq!(row.trigger_type, Some(StopTriggerType::MarkPrice));
        }
    }
    // Both legs share the order; the push then names both trigger types.
    let (mut e, socket) = reloaded(&live_whole_row(None, Some("100000")));
    let write = place(
        &mut e,
        141,
        PlaceOrderOpts {
            tp_trigger_type: Some(StopTriggerType::MarkPrice),
            ..protection(tp, 90000.0)
        },
        &live_whole_row(None, Some("100000")),
    );
    reply(&mut e, write.id, NULL_ID_ACK);
    let read = requests(&mut e)
        .into_iter()
        .find(|r| {
            r.url
                .contains("/tpsl/get_pending_orders?limit=100&positionId=")
        })
        .unwrap();
    event(
        &mut e,
        socket,
        &live_whole_push(&both.replace("101000", "100000")),
    );
    reply(
        &mut e,
        read.id,
        &live_whole_row(Some("90000"), Some("100000")),
    );
    let actions = prepared_now(&mut e);
    assert!(
        actions.iter().any(|a| matches!(
            a,
            Action::Notice(safe_cex_engine::Notice::CommandDone { command: 141, .. })
        )),
        "{actions:?}"
    );
}

/// The omitted `slStopType` is only not stated: everything else must still prove the move.
#[test]
fn a_live_stop_move_stays_unknown_without_full_proof() {
    let push = live_whole_push(LIVE_SL_MOVE);
    let moved = live_whole_row(None, Some("101000"));
    let swap = |text: &str, from: &str, to: &str| {
        let changed = text.replace(from, to);
        assert_ne!(changed, text, "{from}");
        changed
    };
    for edit in [true, false] {
        for (why, push, after) in [
            (
                "old price listed",
                push.clone(),
                live_whole_row(None, Some("100000")),
            ),
            (
                "old price pushed",
                swap(&push, "101000", "100000"),
                moved.clone(),
            ),
            (
                "other trigger listed",
                push.clone(),
                swap(&moved, "MARK_PRICE", "LAST_PRICE"),
            ),
            (
                "no trigger listed",
                push.clone(),
                swap(&moved, r#""slStopType":"MARK_PRICE","#, ""),
            ),
            (
                "other trigger pushed",
                swap(&push, r#""slPrice""#, r#""slStopType":"Last","slPrice""#),
                moved.clone(),
            ),
            (
                "sized order pushed",
                swap(&push, "POSITION_TPSL", "TPSL"),
                moved.clone(),
            ),
            (
                "other side pushed",
                swap(&push, r#""Buy""#, r#""Sell""#),
                moved.clone(),
            ),
            (
                "other symbol pushed",
                swap(&push, "BTCUSDT", "ETHUSDT"),
                moved.clone(),
            ),
            (
                "other symbol listed",
                push.clone(),
                swap(&moved, "BTCUSDT", "ETHUSDT"),
            ),
            (
                "other position listed",
                push.clone(),
                swap(&moved, "position-1", "position-2"),
            ),
            (
                "stop pushed as a take profit",
                swap(&push, "slPrice", "tpPrice"),
                moved.clone(),
            ),
            ("nothing listed", push.clone(), NO_TPSL.to_owned()),
            (
                "nothing pushed",
                r#"{"op":"ping"}"#.to_owned(),
                moved.clone(),
            ),
        ] {
            let (_, actions) = live_move(
                edit,
                OrderType::StopLoss,
                101000.0,
                &live_whole_row(None, Some("100000")),
                &push,
                &after,
            );
            assert!(unknown(&actions, 140), "edit={edit} {why}: {actions:?}");
        }
    }
}

/// A stop on the last price always states its trigger, so a push without one is not its proof.
#[test]
fn a_last_price_stop_move_needs_its_trigger_on_the_push() {
    let last = |price| live_whole_row(None, Some(price)).replace("MARK_PRICE", "LAST_PRICE");
    let silent = live_whole_push(LIVE_SL_MOVE);
    let stated = silent.replace(r#""slPrice""#, r#""slStopType":"Last","slPrice""#);
    for (push, confirmed) in [(stated, true), (silent, false)] {
        let (_, actions) = live_move(
            true,
            OrderType::StopLoss,
            101000.0,
            &last("100000"),
            &push,
            &last("101000"),
        );
        assert_eq!(unknown(&actions, 140), !confirmed, "{push}: {actions:?}");
        assert_eq!(
            actions.iter().any(|a| matches!(
                a,
                Action::Notice(safe_cex_engine::Notice::CommandDone { command: 140, .. })
            )),
            confirmed,
            "{push}: {actions:?}"
        );
    }
}
