//! TEAL-219: a native amend OKX proves (envelope `0`, one ack with sCode `0`
//! naming the edited order) moves the stored row at once, with no frame or census.
#![allow(dead_code)]
mod support;
use crate::support::FixtureOptions as Options;
use crate::support::*;
use safe_cex_engine::model::{Order, OrderExtra, OrderSide, OrderStatus, OrderType};
use safe_cex_engine::model::{StopTriggerType, TimeInForce};
use safe_cex_engine::{Action, Command, Engine, Event, Method, Notice, Response, SocketId};
use safe_cex_venue_okx::Okx;

const ORDER: &str = r#"{"instId":"BTC-USDT-SWAP","ordId":"123","ordType":"limit","state":"live","side":"buy","sz":"4","accFillSz":"1","px":"38000","lever":"10","reduceOnly":"false"}"#;
const OCO: &str = r#"{"instId":"BTC-USDT-SWAP","algoId":"91","ordType":"oco","state":"live","side":"sell","sz":"2","slTriggerPx":"36000","slOrdPx":"-1","slTriggerPxType":"last","tpTriggerPx":"42000","tpOrdPx":"-1","tpTriggerPxType":"last","reduceOnly":"true"}"#;
const TRIGGER: &str = r#"{"instId":"BTC-USDT-SWAP","algoId":"88","ordType":"trigger","state":"live","side":"sell","sz":"1","triggerPx":"39000","triggerPxType":"last","ordPx":"-1","reduceOnly":"true"}"#;

/// A ready account with both private sockets logged in and an empty census.
fn live() -> (Engine<Okx>, SocketId, SocketId) {
    let (e, private, business, pending) = started();
    let mut e = e;
    answer(&mut e, pending, "", 5.0);
    (e, private, business)
}

/// Sockets logged in; the startup census still out.
fn started() -> (Engine<Okx>, SocketId, SocketId, Vec<Action>) {
    let mut e = crate::support::engine(Options {
        key: Some("test-key".into()),
        secret: Some("test-secret".into()),
        passphrase: Some("test-passphrase".into()),
        ..Options::default()
    });
    e.start(0.0);
    let a = take_http(&mut prepared(&mut e, 0.0));
    reply(&mut e, &a, &envelope(MARKET), 1.0);
    let mut initial = prepared(&mut e, 1.0);
    let a = take_http(&mut initial);
    reply(&mut e, &a, &envelope(TICKER), 2.0);
    initial.extend(prepared(&mut e, 2.0));
    let socket = |actions: &[Action], suffix: &str| {
        actions
            .iter()
            .find_map(|a| match a {
                Action::WsConnect { socket, url, .. } if url.ends_with(suffix) => Some(*socket),
                _ => None,
            })
            .unwrap()
    };
    let business = socket(&initial, "/business");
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
    let pending = prepared(&mut e, 3.0);
    let private = socket(&pending, "/private");
    for socket in [private, business] {
        e.handle(4.0, Event::WsOpened { socket });
        let _ = prepared(&mut e, 4.0);
        frame_at(
            &mut e,
            socket,
            r#"{"event":"login","code":"0","msg":""}"#,
            4.0,
        );
        let out = prepared(&mut e, 4.0);
        for action in out {
            if let Action::SetTimer { timer, at_ms } = action
                && at_ms == 4.0
            {
                e.handle(4.0, Event::TimerFired { timer });
                let _ = prepared(&mut e, 4.0);
            }
        }
    }
    let pending = pending
        .into_iter()
        .filter(|a| matches!(a, Action::Http(_)))
        .collect();
    (e, private, business, pending)
}

/// Answers the account reads in `requests`, and any they lead to; `orders` is the census.
fn answer(e: &mut Engine<Okx>, mut requests: Vec<Action>, orders: &str, at: f64) {
    while let Some(a) = requests.pop() {
        let Action::Http(r) = &a else {
            continue;
        };
        let body = if r.url.contains("account-position-risk") {
            envelope(r#"{"balData":[{"ccy":"USDT","eq":"5000"}]}"#)
        } else if r.url.contains("orders-pending") {
            envelope(orders)
        } else {
            envelope("")
        };
        reply(e, &a, &body, at);
        requests.extend(
            prepared(e, at)
                .into_iter()
                .filter(|a| matches!(a, Action::Http(_))),
        );
    }
}

fn frame_at(e: &mut Engine<Okx>, socket: SocketId, text: &str, now: f64) {
    e.handle(now, Event::WsMessage { socket, text });
}
fn orders_frame(e: &mut Engine<Okx>, socket: SocketId, row: &str, now: f64) {
    let channel = if row.contains("\"algoId\"") && !row.contains("\"ordId\"") {
        "orders-algo"
    } else {
        "orders"
    };
    frame_at(
        e,
        socket,
        &format!(r#"{{"arg":{{"channel":"{channel}"}},"data":[{row}]}}"#),
        now,
    );
    let _ = prepared(e, now);
}

/// Sends an amend and returns its one write.
fn amend(
    e: &mut Engine<Okx>,
    command: u32,
    id: &str,
    price: Option<f64>,
    amount: Option<f64>,
    now: f64,
) -> Action {
    e.handle(
        now,
        Event::Command(Command::AmendOrder {
            command,
            id: id.into(),
            price,
            amount,
        }),
    );
    let out = prepared(e, now);
    out.iter()
        .find(|a| matches!(a, Action::Http(r) if r.method == Method::Post))
        .cloned()
        .unwrap_or_else(|| panic!("an amend write: {out:?}"))
}

fn answer_write(
    e: &mut Engine<Okx>,
    write: &Action,
    status: u16,
    body: &str,
    now: f64,
) -> Vec<Action> {
    let Action::Http(r) = write else {
        panic!("expected request")
    };
    e.handle(
        now,
        Event::HttpResponse {
            request: r.id,
            response: Response {
                status,
                headers: "",
                body,
            },
        },
    );
    prepared(e, now)
}

fn done(out: &[Action], command: u32) -> bool {
    out.iter().any(
        |a| matches!(a, Action::Notice(Notice::CommandDone { command: c, .. }) if *c == command),
    )
}

fn ord_ack(id: &str) -> String {
    envelope(&format!(
        r#"{{"ordId":"{id}","clOrdId":"","reqId":"","sCode":"0","sMsg":""}}"#
    ))
}
fn algo_ack(id: &str) -> String {
    envelope(&format!(
        r#"{{"algoId":"{id}","algoClOrdId":"","reqId":"","sCode":"0","sMsg":""}}"#
    ))
}

fn row(e: &Engine<Okx>, id: &str) -> Order {
    e.store().order(id).cloned().expect("stored row")
}

fn stored_limit() -> Order {
    Order {
        id: "41".into(),
        parent_id: None,
        status: OrderStatus::Open,
        symbol: "BTCUSDT".into(),
        kind: OrderType::Limit,
        side: OrderSide::Buy,
        price: 38000.0,
        amount: 4.0,
        filled: 0.01,
        remaining: 0.03,
        reduce_only: false,
        close: None,
        client_order_id: None,
        time_in_force: Some(TimeInForce::GoodTillCancel),
        last_update: 0.0,
        trigger_type: None,
        take_profit: None,
        stop_loss: None,
        extra: Some(OrderExtra {
            remaining_native: Some(3.0),
            filled_in_placement_units: Some(1.0),
            ..OrderExtra::default()
        }),
    }
}

#[test]
fn a_proven_limit_amend_moves_price_and_size_with_the_socket_down() {
    let mut e = trading_engine();
    e.store_mut().upsert_order(stored_limit());
    let write = amend(&mut e, 2, "41", Some(38500.0), Some(5.0), 5.0);
    let out = answer_write(&mut e, &write, 200, &ord_ack("41"), 6.0);
    assert!(done(&out, 2), "{out:?}");
    let moved = row(&e, "41");
    assert_eq!(moved.status, OrderStatus::Open);
    assert_eq!(moved.price, 38500.0);
    assert_eq!(moved.amount, 5.0);
    assert!((moved.remaining - 0.04).abs() < 1e-12, "{moved:?}");
    assert_eq!(moved.extra.as_ref().unwrap().remaining_native, Some(4.0));
    assert_eq!(moved.filled, 0.01);

    // A price-only edit keeps the size.
    let write = amend(&mut e, 3, "41", Some(38600.0), None, 7.0);
    answer_write(&mut e, &write, 200, &ord_ack("41"), 8.0);
    assert_eq!(row(&e, "41").price, 38600.0);
    assert_eq!(row(&e, "41").amount, 5.0);
}

#[test]
fn a_proven_conditional_amend_moves_trigger_and_size_with_the_socket_down() {
    let mut e = trading_engine();
    let mut conditional = stored_limit();
    conditional.id = "77".into();
    conditional.kind = OrderType::Conditional;
    conditional.price = 41000.0;
    conditional.amount = 2.0;
    conditional.filled = 0.0;
    conditional.remaining = 0.02;
    conditional.trigger_type = Some(StopTriggerType::LastPrice);
    conditional.extra = Some(OrderExtra {
        remaining_native: Some(2.0),
        ..OrderExtra::default()
    });
    e.store_mut().upsert_order(conditional);
    let write = amend(&mut e, 2, "77", Some(41500.0), Some(3.0), 5.0);
    assert!(matches!(&write, Action::Http(r) if r.url.ends_with("/amend-algos")));
    let out = answer_write(&mut e, &write, 200, &algo_ack("77"), 6.0);
    assert!(done(&out, 2), "{out:?}");
    let moved = row(&e, "77");
    assert_eq!((moved.price, moved.amount), (41500.0, 3.0));
    assert!((moved.remaining - 0.03).abs() < 1e-12, "{moved:?}");
}

#[test]
fn a_proven_oco_leg_amend_moves_that_trigger_and_both_legs_size() {
    let (mut e, _, business) = live();
    orders_frame(&mut e, business, OCO, 5.0);
    let write = amend(&mut e, 2, "91_tp", Some(42500.0), Some(3.0), 6.0);
    assert!(matches!(&write, Action::Http(r) if r.url.ends_with("/amend-algos")));
    answer_write(&mut e, &write, 200, &algo_ack("91"), 7.0);
    let tp = row(&e, "91_tp");
    let sl = row(&e, "91_sl");
    assert_eq!((tp.price, tp.amount), (42500.0, 3.0));
    assert_eq!((sl.price, sl.amount), (36000.0, 3.0));
    assert_eq!(tp.status, OrderStatus::Open);
}

#[test]
fn an_unproven_refused_or_foreign_amend_leaves_the_row() {
    let refused = r#"{"code":"1","msg":"","data":[{"ordId":"41","clOrdId":"","reqId":"","sCode":"51006","sMsg":"Order price is not within the price limit"}]}"#;
    for (status, body) in [
        (200, ord_ack("999")),
        (
            200,
            envelope(r#"{"ordId":"","clOrdId":"","reqId":"","sCode":"0","sMsg":""}"#),
        ),
        (200, refused.to_owned()),
        (500, "gateway".to_owned()),
    ] {
        let mut e = trading_engine();
        e.store_mut().upsert_order(stored_limit());
        let write = amend(&mut e, 2, "41", Some(38500.0), Some(5.0), 5.0);
        answer_write(&mut e, &write, status, &body, 6.0);
        let kept = row(&e, "41");
        assert_eq!((kept.price, kept.amount), (38000.0, 4.0), "{body}");
    }
}

#[test]
fn a_trigger_amend_that_would_change_its_leg_kind_leaves_the_row() {
    let (mut e, _, business) = live();
    orders_frame(&mut e, business, TRIGGER, 5.0);
    assert_eq!(row(&e, "88_sl").kind, OrderType::StopLoss);
    // Staying below the 40000 last, the same stop-loss row moves.
    let write = amend(&mut e, 2, "88_sl", Some(38500.0), None, 6.0);
    answer_write(&mut e, &write, 200, &algo_ack("88"), 7.0);
    assert_eq!(row(&e, "88_sl").price, 38500.0);
    // The last falls below the new trigger while the edit is in flight: OKX now
    // files the sell trigger as a take-profit, another row, so this one stays.
    let write = amend(&mut e, 3, "88_sl", Some(38200.0), None, 8.0);
    e.store_mut().update_ticker("BTCUSDT", |t| t.last = 38000.0);
    answer_write(&mut e, &write, 200, &algo_ack("88"), 9.0);
    assert_eq!(row(&e, "88_sl").price, 38500.0);
}

#[test]
fn a_frame_showing_an_edit_made_elsewhere_before_the_proof_wins() {
    let (mut e, private, _) = live();
    orders_frame(&mut e, private, ORDER, 5.0);
    let write = amend(&mut e, 2, "123", Some(38500.0), None, 6.0);
    orders_frame(&mut e, private, &ORDER.replace("38000", "39000"), 6.5);
    answer_write(&mut e, &write, 200, &ord_ack("123"), 7.0);
    assert_eq!(row(&e, "123").price, 39000.0);
}

#[test]
fn a_stale_frame_after_the_proof_moves_nothing_back_but_fills_still_advance() {
    let (mut e, private, _) = live();
    orders_frame(&mut e, private, ORDER, 5.0);
    let write = amend(&mut e, 2, "123", Some(38500.0), Some(5.0), 6.0);
    answer_write(&mut e, &write, 200, &ord_ack("123"), 7.0);
    assert_eq!(
        (row(&e, "123").price, row(&e, "123").amount),
        (38500.0, 5.0)
    );

    // Sent before the edit: old price and size, one more contract filled.
    let stale = ORDER
        .replace("\"accFillSz\":\"1\"", "\"accFillSz\":\"2\"")
        .replace("\"live\"", "\"partially_filled\"");
    orders_frame(&mut e, private, &stale, 8.0);
    let kept = row(&e, "123");
    assert_eq!((kept.price, kept.amount), (38500.0, 5.0));
    assert!((kept.filled - 0.02).abs() < 1e-12, "{kept:?}");
    assert!((kept.remaining - 0.03).abs() < 1e-12, "{kept:?}");

    // The edit's own frame lands, and so does a later edit made elsewhere.
    let shown = stale
        .replace("38000", "38500")
        .replace("\"sz\":\"4\"", "\"sz\":\"5\"");
    orders_frame(&mut e, private, &shown, 9.0);
    assert_eq!(row(&e, "123").price, 38500.0);
    orders_frame(&mut e, private, &shown.replace("38500", "37000"), 10.0);
    assert_eq!(row(&e, "123").price, 37000.0);
    // The fence is gone: the pre-edit pair is now just another edit.
    orders_frame(&mut e, private, &stale, 11.0);
    assert_eq!(row(&e, "123").price, 38000.0);
}

#[test]
fn a_stale_algo_frame_after_the_proof_moves_no_leg_back() {
    let (mut e, _, business) = live();
    orders_frame(&mut e, business, OCO, 5.0);
    let write = amend(&mut e, 2, "91_tp", Some(42500.0), None, 6.0);
    answer_write(&mut e, &write, 200, &algo_ack("91"), 7.0);
    orders_frame(&mut e, business, OCO, 8.0);
    assert_eq!(row(&e, "91_tp").price, 42500.0);
    assert_eq!(row(&e, "91_sl").price, 36000.0);
    orders_frame(&mut e, business, &OCO.replace("42000", "42500"), 9.0);
    orders_frame(&mut e, business, &OCO.replace("42000", "43000"), 10.0);
    assert_eq!(row(&e, "91_tp").price, 43000.0);
}

/// OKX documents that an accepted amend can still fail afterwards; its frame
/// says so in `amendResult` and is never stale.
#[test]
fn a_frame_reporting_the_amend_failed_restores_the_row() {
    let (mut e, private, _) = live();
    orders_frame(&mut e, private, ORDER, 5.0);
    let write = amend(&mut e, 2, "123", Some(38500.0), None, 6.0);
    answer_write(&mut e, &write, 200, &ord_ack("123"), 7.0);
    assert_eq!(row(&e, "123").price, 38500.0);
    let failed = ORDER.replace("\"live\"", "\"live\",\"amendResult\":\"-1\"");
    orders_frame(&mut e, private, &failed, 8.0);
    assert_eq!(row(&e, "123").price, 38000.0);
}

#[test]
fn editing_back_to_an_earlier_price_keeps_the_first_edits_frame_stale() {
    let (mut e, private, _) = live();
    orders_frame(&mut e, private, ORDER, 5.0);
    let write = amend(&mut e, 2, "123", Some(38500.0), None, 6.0);
    answer_write(&mut e, &write, 200, &ord_ack("123"), 7.0);
    let write = amend(&mut e, 3, "123", Some(38000.0), None, 8.0);
    answer_write(&mut e, &write, 200, &ord_ack("123"), 9.0);
    assert_eq!(row(&e, "123").price, 38000.0);
    // The original frame reads like the latest edit; the first edit's own follows it.
    orders_frame(&mut e, private, ORDER, 10.0);
    orders_frame(&mut e, private, &ORDER.replace("38000", "38500"), 11.0);
    assert_eq!(row(&e, "123").price, 38000.0);
}

#[test]
fn a_census_started_before_the_proof_does_not_restore_the_pre_edit_row() {
    let (mut e, _, _, pending) = started();
    // The census running at the subscribe is read again; that second census stays out.
    let mut requests = pending;
    let mut census = Vec::new();
    while let Some(a) = requests.pop() {
        let Action::Http(r) = &a else {
            continue;
        };
        if e.store().loaded().orders && r.url.contains("orders-pending") {
            census.push(a);
            continue;
        }
        let body = if r.url.contains("account-position-risk") {
            envelope(r#"{"balData":[{"ccy":"USDT","eq":"5000"}]}"#)
        } else {
            envelope("")
        };
        reply(&mut e, &a, &body, 5.0);
        requests.extend(
            prepared(&mut e, 5.0)
                .into_iter()
                .filter(|a| matches!(a, Action::Http(_))),
        );
    }
    assert!(!census.is_empty(), "a second census is out");
    let mut stored = stored_limit();
    stored.id = "123".into();
    e.store_mut().upsert_order(stored);
    let write = amend(&mut e, 2, "123", Some(38500.0), None, 6.0);
    answer_write(&mut e, &write, 200, &ord_ack("123"), 6.5);
    answer(&mut e, census, ORDER, 7.0);
    assert_eq!(row(&e, "123").price, 38500.0);
}
