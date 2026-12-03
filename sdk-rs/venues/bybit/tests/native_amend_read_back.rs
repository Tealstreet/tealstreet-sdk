//! TEAL-226: Bybit documents a `/v5/order/amend` ack as accepted, not applied
//! ("confirm the order status on the websocket"), so the ack alone never moves the
//! stored row. Once acknowledged, the order is read back by id, and the row moves
//! only if that read shows the requested price and quantity.
//! https://bybit-exchange.github.io/docs/v5/order/amend-order
//! https://bybit-exchange.github.io/docs/v5/order/open-order
mod support;
use safe_cex_engine::model::OrderStatus;
use safe_cex_engine::{Command, Event, HttpRequest};
use safe_cex_venue_bybit::{Endpoints, Variant};
use support::{Harness, Options};

const EMPTY: &str = r#"{"retCode":0,"retMsg":"OK","result":{"list":[],"nextPageCursor":""}}"#;
const WALLET: &str = r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"accountType":"UNIFIED","totalEquity":"1000","totalWalletBalance":"1000","totalMarginBalance":"1000","totalAvailableBalance":"1000","totalInitialMargin":"0","totalMaintenanceMargin":"0","totalPerpUPL":"0","coin":[{"coin":"USDT","walletBalance":"1000","usdValue":"1000","equity":"1000","totalPositionIM":"0","totalOrderIM":"0","locked":"0"}]}]}}"#;
/// The read-back's query names the order; the startup census names a settle coin.
const READ_BACK: &str = "/v5/order/realtime?category=linear&symbol=BTCUSDT&orderId=";

fn ready(variant: Variant) -> Harness {
    let mut h = ready_keep(variant);
    h.requests.clear();
    h
}

fn ready_keep(variant: Variant) -> Harness {
    let mut h = Harness::started(Options {
        variant,
        key: Some("key".into()),
        secret: Some("secret".into()),
        endpoints: variant.is_hyro().then(|| Endpoints {
            rest: "https://hyro.example".into(),
            public_ws: "wss://hyro.example/v5/public/linear".into(),
            private_ws: "wss://hyro.example/v5/private".into(),
        }),
        ..Options::default()
    });
    if h.has_request("/v5/account/info") {
        h.respond("/v5/account/info", 200, support::ACCOUNT_INFO);
    }
    if h.has_request("/v5/account/fee-rate") {
        h.respond("/v5/account/fee-rate", 200, EMPTY);
    }
    if h.has_request("status=PreLaunch") {
        h.respond("status=PreLaunch", 200, EMPTY);
    }
    let (mut instruments, mut tickers) =
        (support::INSTRUMENTS.to_owned(), support::TICKERS.to_owned());
    if variant.is_inverse() {
        instruments = instruments
            .replace("BTCUSDT", "BTCUSD")
            .replace("ETHUSDT", "ETHUSD")
            .replace("LinearPerpetual", "InversePerpetual")
            .replace("\"USDT\"", "\"USD\"")
            .replace("1190.000", "10")
            .replace("0.001", "1");
        tickers = tickers
            .replace("BTCUSDT", "BTCUSD")
            .replace("ETHUSDT", "ETHUSD");
    }
    h.respond("/v5/market/instruments-info", 200, &instruments);
    h.respond("/v5/market/tickers", 200, &tickers);
    let public: Vec<_> = h
        .sockets
        .iter()
        .filter(|(_, url)| url.contains("/v5/public"))
        .map(|(socket, _)| *socket)
        .collect();
    for socket in public {
        h.event(Event::WsOpened { socket });
    }
    let socket = h.socket("/v5/private").unwrap();
    h.event(Event::WsOpened { socket });
    if variant.is_hyro() {
        for op in ["auth", "subscribe"] {
            let frame = h
                .sent_on("/v5/private")
                .into_iter()
                .rev()
                .find(|m| m.contains(&format!("\"op\":\"{op}\"")))
                .unwrap();
            #[derive(serde::Deserialize)]
            struct Sent {
                req_id: String,
            }
            let frame: Sent = serde_json::from_str(&frame).unwrap();
            h.message(
                "/v5/private",
                &format!(
                    r#"{{"op":"{op}","success":true,"req_id":"{}"}}"#,
                    frame.req_id
                ),
            );
        }
        h.respond("/v5/order/realtime", 200, EMPTY);
        h.respond("/v5/position/list", 200, EMPTY);
        h.respond("/v5/account/wallet-balance", 200, WALLET);
    } else {
        h.message(
            "/v5/private",
            r#"{"success":true,"ret_msg":"","op":"auth","conn_id":"c"}"#,
        );
    }
    if variant == Variant::Demo {
        while h.has_request("/v5/order/realtime") {
            h.respond("/v5/order/realtime", 200, EMPTY);
        }
        while h.has_request("/v5/position/list") {
            h.respond("/v5/position/list", 200, EMPTY);
        }
        h.respond("/v5/account/wallet-balance", 200, WALLET);
    }
    h
}

/// One `o1` order row at venue time `updated`, as a frame or a read lists it.
fn listed(price: &str, qty: &str, filled: &str, updated: u64, extra: &str) -> String {
    let leaves = qty.parse::<f64>().unwrap() - filled.parse::<f64>().unwrap();
    format!(
        r#"{{"category":"linear","symbol":"BTCUSDT","orderId":"o1","orderStatus":"New","orderType":"Limit","side":"Buy","price":"{price}","qty":"{qty}","cumExecQty":"{filled}","leavesQty":"{leaves}","updatedTime":"{updated}"{extra}}}"#
    )
}

fn row(price: &str, qty: &str, filled: &str, updated: u64, extra: &str) -> String {
    frame(&listed(price, qty, filled, updated, extra))
}

fn frame(listed: &str) -> String {
    format!(r#"{{"topic":"order","data":[{listed}]}}"#)
}

fn page(rows: &str) -> String {
    format!(
        r#"{{"retCode":0,"retMsg":"OK","result":{{"category":"linear","list":[{rows}],"nextPageCursor":""}}}}"#
    )
}

fn amend(h: &mut Harness, id: &str, price: Option<f64>, amount: Option<f64>) -> HttpRequest {
    h.command(Command::AmendOrder {
        command: 7,
        id: id.into(),
        price,
        amount,
    });
    if h.has_request("/v5/position/list") {
        let symbol = h.engine.store().order(id).unwrap().symbol.clone();
        h.respond(
            "/v5/position/list",
            200,
            &format!(
                r#"{{"retCode":0,"result":{{"list":[{{"symbol":"{symbol}","positionIdx":0}}]}}}}"#
            ),
        );
    }
    h.take("/v5/order/amend")
}

fn ack(h: &mut Harness, request: &HttpRequest, id: &str) {
    h.reply(
        request.id,
        200,
        &format!(r#"{{"retCode":0,"retMsg":"OK","result":{{"orderId":"{id}","orderLinkId":""}}}}"#),
    );
}

/// The read-back the acknowledged amend sends, answered with `rows`.
fn read_back(h: &mut Harness, id: &str, rows: &str) {
    h.respond(&format!("{READ_BACK}{id}"), 200, &page(rows));
}

fn close_private(h: &mut Harness) {
    let socket = h.socket("/v5/private").unwrap();
    h.event(Event::WsClosed { socket, code: 1006 });
}

/// (price, amount, filled, remaining)
fn shape(h: &Harness, id: &str) -> (f64, f64, f64, f64) {
    let o = h.engine.store().order(id).unwrap();
    (o.price, o.amount, o.filled, o.remaining)
}

#[test]
fn the_ack_alone_moves_nothing_and_a_confirming_read_back_moves_the_row() {
    let mut h = ready(Variant::Linear);
    h.message("/v5/private", &row("100", "1", "0.5", 1_000, ""));
    close_private(&mut h);
    let request = amend(&mut h, "o1", Some(101.0), Some(2.0));
    ack(&mut h, &request, "o1");
    assert!(h.result(7).unwrap().is_ok(), "{:?}", h.result(7));
    assert_eq!(shape(&h, "o1"), (100.0, 1.0, 0.5, 0.5));
    read_back(&mut h, "o1", &listed("101", "2", "0.5", 2_000, ""));
    assert_eq!(shape(&h, "o1"), (101.0, 2.0, 0.5, 1.5));
}

#[test]
fn a_read_back_still_showing_the_old_price_leaves_the_row() {
    let mut h = ready(Variant::Linear);
    h.message("/v5/private", &row("100", "1", "0", 1_000, ""));
    close_private(&mut h);
    let request = amend(&mut h, "o1", Some(101.0), None);
    ack(&mut h, &request, "o1");
    read_back(&mut h, "o1", &listed("100", "1", "0", 1_000, ""));
    assert_eq!(shape(&h, "o1"), (100.0, 1.0, 0.0, 1.0));
}

#[test]
fn a_read_back_showing_only_part_of_the_edit_leaves_the_row() {
    let mut h = ready(Variant::Linear);
    h.message("/v5/private", &row("100", "1", "0", 1_000, ""));
    close_private(&mut h);
    let request = amend(&mut h, "o1", Some(101.0), Some(2.0));
    ack(&mut h, &request, "o1");
    read_back(&mut h, "o1", &listed("101", "1", "0", 2_000, ""));
    assert_eq!(shape(&h, "o1"), (100.0, 1.0, 0.0, 1.0));
}

#[test]
fn a_failed_or_empty_read_back_leaves_the_row_untouched() {
    for (status, body) in [
        (500, "upstream error".to_owned()),
        (200, r#"{"retCode":10002,"retMsg":"timestamp"}"#.to_owned()),
        (200, page("")),
        (200, "not json".to_owned()),
    ] {
        let mut h = ready(Variant::Linear);
        h.message("/v5/private", &row("100", "1", "0", 1_000, ""));
        close_private(&mut h);
        let request = amend(&mut h, "o1", Some(101.0), None);
        ack(&mut h, &request, "o1");
        let before = h.engine.store().order("o1").unwrap().clone();
        h.respond(&format!("{READ_BACK}o1"), status, &body);
        assert_eq!(h.engine.store().order("o1"), Some(&before), "{body}");
        // The command answered at the ack; a failed read makes no second claim.
        assert!(h.result(7).unwrap().is_ok(), "{body}");
        assert_eq!(h.done.iter().filter(|(c, _)| *c == 7).count(), 1, "{body}");
    }
}

#[test]
fn a_read_back_of_an_ended_order_moves_nothing_but_its_fill() {
    let mut h = ready(Variant::Linear);
    h.message("/v5/private", &row("100", "1", "0", 1_000, ""));
    close_private(&mut h);
    let request = amend(&mut h, "o1", Some(101.0), None);
    ack(&mut h, &request, "o1");
    read_back(
        &mut h,
        "o1",
        &listed("101", "1", "1", 2_000, "").replace("\"New\"", "\"Filled\""),
    );
    // It moves no price or size, but the fill the venue sent is kept (Codex on #4026).
    assert_eq!(shape(&h, "o1"), (100.0, 1.0, 1.0, 0.0));
}

#[test]
fn a_refused_or_unproven_amend_sends_no_read_back() {
    for answer in [
        r#"{"retCode":110001,"retMsg":"order not exists or too late to replace","result":{},"retExtInfo":{}}"#,
        r#"{"retCode":0,"retMsg":"OK","result":{"orderId":"someone-else","orderLinkId":""}}"#,
        r#"{"retCode":0,"retMsg":"OK","result":{}}"#,
    ] {
        let mut h = ready(Variant::Linear);
        h.message("/v5/private", &row("100", "1", "0", 1_000, ""));
        close_private(&mut h);
        let request = amend(&mut h, "o1", Some(101.0), Some(2.0));
        h.reply(request.id, 200, answer);
        assert!(!h.has_request(READ_BACK), "{answer}");
        assert_eq!(shape(&h, "o1"), (100.0, 1.0, 0.0, 1.0), "{answer}");
    }
}

#[test]
fn a_socket_closing_between_send_and_read_back_does_not_drop_the_proof() {
    let mut h = ready(Variant::Linear);
    h.message("/v5/private", &row("100", "1", "0", 1_000, ""));
    let request = amend(&mut h, "o1", Some(101.0), None);
    close_private(&mut h);
    ack(&mut h, &request, "o1");
    read_back(&mut h, "o1", &listed("101", "1", "0", 2_000, ""));
    assert_eq!(shape(&h, "o1"), (101.0, 1.0, 0.0, 1.0));
}

#[test]
fn a_frame_showing_another_edit_before_the_read_back_is_not_overwritten() {
    let mut h = ready(Variant::Linear);
    h.message("/v5/private", &row("100", "1", "0", 1_000, ""));
    let request = amend(&mut h, "o1", Some(101.0), None);
    ack(&mut h, &request, "o1");
    h.message("/v5/private", &row("105", "1", "0", 3_000, ""));
    read_back(&mut h, "o1", &listed("101", "1", "0", 2_000, ""));
    assert_eq!(shape(&h, "o1"), (105.0, 1.0, 0.0, 1.0));
}

#[test]
fn a_newer_frame_back_at_the_planned_value_is_not_overwritten() {
    let mut h = ready(Variant::Linear);
    h.message("/v5/private", &row("100", "1", "0", 1_000, ""));
    let request = amend(&mut h, "o1", Some(101.0), None);
    ack(&mut h, &request, "o1");
    // An edit made elsewhere after ours put the order back at 100.
    h.message("/v5/private", &row("100", "1", "0", 3_000, ""));
    read_back(&mut h, "o1", &listed("101", "1", "0", 2_000, ""));
    assert_eq!(shape(&h, "o1"), (100.0, 1.0, 0.0, 1.0));
}

#[test]
fn a_terminal_frame_before_the_read_back_keeps_the_order_ended() {
    let mut h = ready(Variant::Linear);
    h.message("/v5/private", &row("100", "1", "0", 1_000, ""));
    let request = amend(&mut h, "o1", Some(101.0), None);
    ack(&mut h, &request, "o1");
    h.message(
        "/v5/private",
        &row("100", "1", "1", 1_500, "").replace("\"New\"", "\"Filled\""),
    );
    read_back(&mut h, "o1", &listed("101", "1", "0", 2_000, ""));
    let o = h.engine.store().order("o1").unwrap();
    assert_eq!((o.status, o.price), (OrderStatus::Closed, 100.0));
}

#[test]
fn a_frame_older_than_the_read_back_cannot_move_the_row_back() {
    let mut h = ready(Variant::Linear);
    h.message("/v5/private", &row("100", "1", "0", 1_000, ""));
    let request = amend(&mut h, "o1", Some(101.0), Some(2.0));
    ack(&mut h, &request, "o1");
    // The read at 2000 already carries the fill made at 1500.
    read_back(&mut h, "o1", &listed("101", "2", "0.4", 2_000, ""));
    assert_eq!(shape(&h, "o1"), (101.0, 2.0, 0.4, 1.6));
    // That fill's own frame, stamped before the edit, arrives late.
    h.message("/v5/private", &row("100", "1", "0.4", 1_500, ""));
    assert_eq!(shape(&h, "o1"), (101.0, 2.0, 0.4, 1.6));
    // A frame stamped at or after the read-back applies.
    h.message("/v5/private", &row("101", "2", "0.4", 2_000, ""));
    h.message("/v5/private", &row("100", "1", "0.4", 2_500, ""));
    assert_eq!(shape(&h, "o1"), (100.0, 1.0, 0.4, 0.6));
}

#[test]
fn an_untimed_frame_after_the_proof_is_never_dropped() {
    let mut h = ready(Variant::Linear);
    h.message("/v5/private", &row("100", "1", "0", 1_000, ""));
    let request = amend(&mut h, "o1", Some(101.0), None);
    ack(&mut h, &request, "o1");
    read_back(&mut h, "o1", &listed("101", "1", "0", 2_000, ""));
    h.message(
        "/v5/private",
        &row("103", "1", "0", 0, "").replace(r#","updatedTime":"0""#, ""),
    );
    assert_eq!(shape(&h, "o1"), (103.0, 1.0, 0.0, 1.0));
}

#[test]
fn a_terminal_frame_after_the_proof_always_lands() {
    let mut h = ready(Variant::Linear);
    h.message("/v5/private", &row("100", "1", "0", 1_000, ""));
    let request = amend(&mut h, "o1", Some(101.0), None);
    ack(&mut h, &request, "o1");
    read_back(&mut h, "o1", &listed("101", "1", "0", 2_000, ""));
    h.message(
        "/v5/private",
        &row("100", "1", "0", 1_500, "").replace("\"New\"", "\"Cancelled\""),
    );
    assert_eq!(
        h.engine.store().order("o1").unwrap().status,
        OrderStatus::Canceled
    );
}

#[test]
fn a_proven_trigger_amend_moves_a_conditional_row() {
    let stop = |trigger: &str, updated: u64| {
        format!(
            r#"{{"category":"linear","symbol":"BTCUSDT","orderId":"stop","orderStatus":"Untriggered","orderType":"Market","stopOrderType":"Stop","triggerPrice":"{trigger}","triggerBy":"MarkPrice","side":"Buy","price":"0","qty":"1","leavesQty":"1","triggerDirection":1,"updatedTime":"{updated}"}}"#
        )
    };
    let mut h = ready(Variant::Linear);
    h.message("/v5/private", &frame(&stop("60000", 1_000)));
    close_private(&mut h);
    let request = amend(&mut h, "stop", Some(61000.0), None);
    assert!(
        request
            .body
            .as_deref()
            .unwrap()
            .contains(r#""triggerPrice":"61000""#)
    );
    ack(&mut h, &request, "stop");
    assert_eq!(h.engine.store().order("stop").unwrap().price, 60000.0);
    read_back(&mut h, "stop", &stop("61000", 2_000));
    assert_eq!(h.engine.store().order("stop").unwrap().price, 61000.0);
}

#[test]
fn a_proven_attached_leg_amend_moves_the_leg_only_once_read_back() {
    let legged = |level: &str, updated: u64| {
        listed(
            "100",
            "1",
            "0",
            updated,
            &format!(r#","stopLoss":"{level}","slTriggerBy":"MarkPrice""#),
        )
    };
    let mut h = ready(Variant::Linear);
    h.message("/v5/private", &frame(&legged("90", 1_000)));
    close_private(&mut h);
    let request = amend(&mut h, "o1__stop_loss", Some(85.0), None);
    ack(&mut h, &request, "o1");
    assert_eq!(h.engine.store().order("o1__stop_loss").unwrap().price, 90.0);
    read_back(&mut h, "o1", &legged("90", 1_000));
    assert_eq!(h.engine.store().order("o1__stop_loss").unwrap().price, 90.0);

    let request = amend(&mut h, "o1__stop_loss", Some(85.0), None);
    ack(&mut h, &request, "o1");
    read_back(&mut h, "o1", &legged("85", 2_000));
    assert_eq!(h.engine.store().order("o1__stop_loss").unwrap().price, 85.0);
    assert_eq!(shape(&h, "o1"), (100.0, 1.0, 0.0, 1.0));
}

#[test]
fn a_proven_size_amend_resizes_the_attached_legs_with_their_parent() {
    let mut h = ready(Variant::Linear);
    let tp = r#","takeProfit":"120","tpTriggerBy":"MarkPrice""#;
    h.message("/v5/private", &row("100", "1", "0", 1_000, tp));
    let request = amend(&mut h, "o1", None, Some(3.0));
    ack(&mut h, &request, "o1");
    read_back(&mut h, "o1", &listed("100", "3", "0", 2_000, tp));
    assert_eq!(shape(&h, "o1"), (100.0, 3.0, 0.0, 3.0));
    let leg = h.engine.store().order("o1__take_profit").unwrap();
    assert_eq!((leg.price, leg.amount, leg.remaining), (120.0, 3.0, 3.0));
}

#[test]
fn a_proven_inverse_amend_keeps_native_and_coin_units() {
    let inverse = |price: &str, updated: u64| {
        format!(
            r#"{{"category":"inverse","symbol":"BTCUSD","orderId":"inv","orderStatus":"PartiallyFilled","orderType":"Limit","side":"Buy","price":"{price}","qty":"1000","cumExecQty":"250","leavesQty":"750","updatedTime":"{updated}"}}"#
        )
    };
    let mut h = ready(Variant::Inverse);
    h.message(
        "/v5/private",
        &format!(
            r#"{{"topic":"order.inverse","data":[{}]}}"#,
            inverse("50000", 1_000)
        ),
    );
    close_private(&mut h);
    let request = amend(&mut h, "inv", Some(40000.0), None);
    ack(&mut h, &request, "inv");
    h.respond(
        "/v5/order/realtime?category=inverse&symbol=BTCUSD&orderId=inv",
        200,
        &page(&inverse("40000", 2_000)),
    );
    let row = h.engine.store().order("inv").unwrap();
    assert_eq!(
        (row.price, row.amount, row.remaining),
        (40000.0, 1000.0, 0.01875)
    );
    assert_eq!(row.extra.as_ref().unwrap().remaining_native, Some(750.0));
}

#[test]
fn an_order_census_issued_before_the_proof_cannot_move_the_row_back() {
    let mut h = ready_keep(Variant::Linear);
    settle_startup_reads(&mut h, &listed("100", "1", "0", 1_000, ""));
    // The reconnect's census goes out before the amend is sent.
    reconnect(&mut h);
    while h.has_request("limit=200") {
        h.respond("limit=200", 200, EMPTY);
    }
    h.now += 1.0;
    let request = amend(&mut h, "o1", Some(101.0), None);
    ack(&mut h, &request, "o1");
    read_back(&mut h, "o1", &listed("101", "1", "0", 2_000, ""));
    answer_order_reads(&mut h, &listed("100", "1", "0", 1_000, ""));
    assert_eq!(shape(&h, "o1"), (101.0, 1.0, 0.0, 1.0));
}

#[test]
fn demo_and_hyro_move_an_amended_row_only_once_read_back() {
    for variant in [Variant::Demo, Variant::Hyrotrader] {
        let mut h = ready(variant);
        h.message("/v5/private", &row("100", "1", "0", 1_000, ""));
        let request = amend(&mut h, "o1", Some(101.0), Some(2.0));
        ack(&mut h, &request, "o1");
        assert!(h.result(7).unwrap().is_ok(), "{variant:?}");
        assert_eq!(shape(&h, "o1"), (100.0, 1.0, 0.0, 1.0), "{variant:?}");
        read_back(&mut h, "o1", &listed("100", "1", "0", 1_000, ""));
        assert_eq!(shape(&h, "o1"), (100.0, 1.0, 0.0, 1.0), "{variant:?}");

        let request = amend(&mut h, "o1", Some(101.0), Some(2.0));
        ack(&mut h, &request, "o1");
        read_back(&mut h, "o1", &listed("101", "2", "0", 2_000, ""));
        assert_eq!(shape(&h, "o1"), (101.0, 2.0, 0.0, 2.0), "{variant:?}");
    }
}

fn answer_order_reads(h: &mut Harness, usdt: &str) {
    while h.has_request("settleCoin=USDT&limit=50") {
        h.respond("settleCoin=USDT&limit=50", 200, &page(usdt));
    }
    while h.has_request("settleCoin=USDC&limit=50") {
        h.respond("settleCoin=USDC&limit=50", 200, &page(""));
    }
}

fn settle_startup_reads(h: &mut Harness, usdt: &str) {
    answer_order_reads(h, usdt);
    while h.has_request("/v5/position/list") {
        h.respond("/v5/position/list", 200, EMPTY);
    }
    while h.has_request("/v5/account/wallet-balance") {
        h.respond("/v5/account/wallet-balance", 200, WALLET);
    }
}

/// A private reconnect: the new session's order census is issued now.
fn reconnect(h: &mut Harness) {
    let old = h.socket("/v5/private").unwrap();
    h.event(Event::WsClosed {
        socket: old,
        code: 1006,
    });
    for _ in 0..50 {
        if h.socket("/v5/private") != Some(old) {
            break;
        }
        h.advance(200.0);
    }
    let socket = h.socket("/v5/private").unwrap();
    assert_ne!(socket, old);
    h.event(Event::WsOpened { socket });
    h.message(
        "/v5/private",
        r#"{"success":true,"ret_msg":"","op":"auth","conn_id":"c"}"#,
    );
    h.message("/v5/private", r#"{"op":"subscribe","success":true}"#);
}

#[test]
fn a_delayed_older_frame_cannot_hide_a_newer_one_from_the_read_back() {
    for newer in [
        row("100", "1", "0", 3_000, ""),
        row("100", "1", "0", 0, "").replace(r#","updatedTime":"0""#, ""),
    ] {
        let mut h = ready(Variant::Linear);
        h.message("/v5/private", &row("100", "1", "0", 1_000, ""));
        let request = amend(&mut h, "o1", Some(101.0), None);
        ack(&mut h, &request, "o1");
        // An edit made elsewhere after ours put the order back at 100; an older
        // frame arrives behind it.
        h.message("/v5/private", &newer);
        h.message("/v5/private", &row("100", "1", "0", 1_500, ""));
        read_back(&mut h, "o1", &listed("101", "1", "0", 2_000, ""));
        assert_eq!(shape(&h, "o1"), (100.0, 1.0, 0.0, 1.0), "{newer}");
    }
}

#[test]
fn a_frame_older_than_the_read_back_still_advances_the_fill() {
    let mut h = ready(Variant::Linear);
    h.message("/v5/private", &row("100", "1", "0", 1_000, ""));
    let request = amend(&mut h, "o1", Some(101.0), Some(2.0));
    ack(&mut h, &request, "o1");
    read_back(&mut h, "o1", &listed("101", "2", "0", 2_000, ""));
    // Stamped before the read: its price and size are old, its fill only grows.
    h.message("/v5/private", &row("100", "1", "0.4", 1_500, ""));
    assert_eq!(shape(&h, "o1"), (101.0, 2.0, 0.4, 1.6));
    h.message("/v5/private", &row("100", "1", "0.2", 1_600, ""));
    assert_eq!(shape(&h, "o1"), (101.0, 2.0, 0.4, 1.6));
}

#[test]
fn a_frame_older_than_the_read_back_advances_an_inverse_fill_in_both_units() {
    let inverse = |price: &str, filled: &str, updated: u64| {
        let leaves = 1000.0 - filled.parse::<f64>().unwrap();
        format!(
            r#"{{"category":"inverse","symbol":"BTCUSD","orderId":"inv","orderStatus":"PartiallyFilled","orderType":"Limit","side":"Buy","price":"{price}","qty":"1000","cumExecQty":"{filled}","leavesQty":"{leaves}","updatedTime":"{updated}"}}"#
        )
    };
    let mut h = ready(Variant::Inverse);
    let push = |h: &mut Harness, row: String| {
        h.message(
            "/v5/private",
            &format!(r#"{{"topic":"order.inverse","data":[{row}]}}"#),
        );
    };
    push(&mut h, inverse("50000", "250", 1_000));
    let request = amend(&mut h, "inv", Some(40000.0), None);
    ack(&mut h, &request, "inv");
    h.respond(
        "/v5/order/realtime?category=inverse&symbol=BTCUSD&orderId=inv",
        200,
        &page(&inverse("40000", "250", 2_000)),
    );
    push(&mut h, inverse("50000", "500", 1_500));
    let row = h.engine.store().order("inv").unwrap();
    assert_eq!(
        (row.price, row.amount, row.filled),
        (40000.0, 1000.0, 500.0)
    );
    assert_eq!(row.extra.as_ref().unwrap().remaining_native, Some(500.0));
    assert_eq!(row.remaining, 0.0125);
}

#[test]
fn a_read_back_older_than_an_earlier_proof_neither_moves_the_row_nor_lowers_its_fence() {
    let mut h = ready(Variant::Linear);
    h.message("/v5/private", &row("100", "1", "0", 1_000, ""));
    let request = amend(&mut h, "o1", Some(101.0), None);
    ack(&mut h, &request, "o1");
    read_back(&mut h, "o1", &listed("101", "1", "0", 3_000, ""));
    assert_eq!(shape(&h, "o1"), (101.0, 1.0, 0.0, 1.0));
    let request = amend(&mut h, "o1", Some(100.0), None);
    ack(&mut h, &request, "o1");
    read_back(&mut h, "o1", &listed("100", "1", "0", 1_000, ""));
    assert_eq!(shape(&h, "o1"), (101.0, 1.0, 0.0, 1.0));
    h.message("/v5/private", &row("100", "1", "0", 2_000, ""));
    assert_eq!(shape(&h, "o1"), (101.0, 1.0, 0.0, 1.0));
}

/// Sends amend `command` and returns its write, already acknowledged.
fn acked_amend(h: &mut Harness, command: u32, price: f64) {
    h.command(Command::AmendOrder {
        command,
        id: "o1".into(),
        price: Some(price),
        amount: None,
    });
    if h.has_request("/v5/position/list") {
        h.respond(
            "/v5/position/list",
            200,
            r#"{"retCode":0,"result":{"list":[{"symbol":"BTCUSDT","positionIdx":0}]}}"#,
        );
    }
    let request = h.take("/v5/order/amend");
    ack(h, &request, "o1");
}

/// Both edits go out before either read-back answers, then the first proof moves
/// the row to 101; returns the second read's request id.
fn two_amends_in_flight(h: &mut Harness) -> safe_cex_engine::RequestId {
    settle_startup_reads(h, &listed("100", "1", "0", 1_000, ""));
    h.requests.clear();
    h.message("/v5/private", &row("100", "1", "0", 1_000, ""));
    acked_amend(h, 7, 101.0);
    acked_amend(h, 8, 102.0);
    let reads: Vec<_> = h
        .requests
        .iter()
        .filter(|r| r.url.contains(&format!("{READ_BACK}o1")))
        .map(|r| r.id)
        .collect();
    assert_eq!(reads.len(), 2, "{:?}", h.paths());
    h.reply(reads[0], 200, &page(&listed("101", "1", "0", 2_000, "")));
    assert_eq!(shape(h, "o1"), (101.0, 1.0, 0.0, 1.0));
    h.requests.retain(|r| r.id != reads[0]);
    h.now += 1_000.0;
    reads[1]
}

/// CodeRabbit on #4026: a census asked for here could answer from a replica still
/// at 101 and leave the row behind. A timed read ordered after every write the
/// order took is the newest state there is, so it applies at once.
#[test]
fn a_timed_read_newer_than_every_write_applies_though_its_row_moved_since_the_send() {
    for variant in [Variant::Linear, Variant::Demo] {
        let mut h = ready_keep(variant);
        let second = two_amends_in_flight(&mut h);
        h.reply(second, 200, &page(&listed("102", "1", "0", 3_000, "")));
        assert_eq!(shape(&h, "o1"), (102.0, 1.0, 0.0, 1.0), "{variant:?}");
        // A lagging census still at 101 cannot undo it.
        h.requests.retain(|r| r.id != second);
        h.now += 1.0;
        reconnect(&mut h);
        settle_startup_reads(&mut h, &listed("101", "1", "0", 2_000, ""));
        assert_eq!(shape(&h, "o1"), (102.0, 1.0, 0.0, 1.0), "{variant:?}");
    }
}

#[test]
fn an_untimed_read_that_loses_its_compare_asks_for_the_orders_again() {
    let mut h = ready_keep(Variant::Linear);
    let second = two_amends_in_flight(&mut h);
    let untimed = listed("102", "1", "0", 0, "").replace(r#","updatedTime":"0""#, "");
    h.reply(second, 200, &page(&untimed));
    assert_eq!(shape(&h, "o1"), (101.0, 1.0, 0.0, 1.0));
    assert!(
        h.has_request("/v5/order/realtime?category=linear&settleCoin=USDT"),
        "{:?}",
        h.paths()
    );
}

#[test]
fn a_read_the_stream_already_showed_still_takes_its_larger_fill() {
    let mut h = ready(Variant::Linear);
    h.message("/v5/private", &row("100", "1", "0", 1_000, ""));
    let request = amend(&mut h, "o1", Some(101.0), None);
    ack(&mut h, &request, "o1");
    h.message("/v5/private", &row("101", "1", "0", 1_800, ""));
    read_back(&mut h, "o1", &listed("101", "1", "0.4", 2_000, ""));
    assert_eq!(shape(&h, "o1"), (101.0, 1.0, 0.4, 0.6));
}

#[test]
fn a_cleared_attached_leg_goes_only_once_read_back() {
    let legged = |updated: u64| {
        listed(
            "100",
            "1",
            "0",
            updated,
            r#","stopLoss":"90","slTriggerBy":"MarkPrice""#,
        )
    };
    for variant in [Variant::Linear, Variant::Demo] {
        let mut h = ready(variant);
        h.message("/v5/private", &frame(&legged(1_000)));
        let clear = |h: &mut Harness, command: u32| {
            h.command(Command::CancelOrders {
                command,
                ids: vec!["o1__stop_loss".into()],
            });
            let request = h.take("/v5/order/amend");
            assert!(
                request
                    .body
                    .as_deref()
                    .unwrap()
                    .contains(r#""stopLoss":"0""#)
            );
            ack(h, &request, "o1");
            assert!(h.result(command).unwrap().is_ok(), "{variant:?}");
        };
        clear(&mut h, 7);
        assert!(
            h.engine.store().order("o1__stop_loss").is_some(),
            "{variant:?}"
        );
        // A read still showing the stop keeps the leg.
        read_back(&mut h, "o1", &legged(1_000));
        assert!(
            h.engine.store().order("o1__stop_loss").is_some(),
            "{variant:?}"
        );

        h.requests.clear();
        clear(&mut h, 9);
        read_back(
            &mut h,
            "o1",
            &listed("100", "1", "0", 2_000, r#","stopLoss":"""#),
        );
        assert!(
            h.engine.store().order("o1__stop_loss").is_none(),
            "{variant:?}"
        );
        assert_eq!(shape(&h, "o1"), (100.0, 1.0, 0.0, 1.0), "{variant:?}");
    }
}

#[test]
fn an_older_frame_never_overwrites_a_newer_stored_row() {
    let mut h = ready(Variant::Linear);
    h.message("/v5/private", &row("100", "1", "0", 1_000, ""));
    let request = amend(&mut h, "o1", Some(101.0), None);
    ack(&mut h, &request, "o1");
    h.message("/v5/private", &row("105", "1", "0", 3_000, ""));
    h.message("/v5/private", &row("100", "1", "0", 1_500, ""));
    assert_eq!(shape(&h, "o1"), (105.0, 1.0, 0.0, 1.0));
    read_back(&mut h, "o1", &listed("101", "1", "0", 2_000, ""));
    assert_eq!(shape(&h, "o1"), (105.0, 1.0, 0.0, 1.0));
}

#[test]
fn a_read_back_the_stream_already_showed_still_fences_older_frames() {
    let mut h = ready(Variant::Linear);
    h.message("/v5/private", &row("100", "1", "0", 1_000, ""));
    let request = amend(&mut h, "o1", Some(101.0), None);
    ack(&mut h, &request, "o1");
    h.message("/v5/private", &row("101", "1", "0", 2_000, ""));
    read_back(&mut h, "o1", &listed("101", "1", "0", 2_000, ""));
    h.message("/v5/private", &row("100", "1", "0", 1_500, ""));
    assert_eq!(shape(&h, "o1"), (101.0, 1.0, 0.0, 1.0));
}

#[test]
fn a_read_back_keeps_a_larger_fill_the_store_already_holds() {
    let mut h = ready(Variant::Linear);
    h.message("/v5/private", &row("100", "1", "0", 1_000, ""));
    let request = amend(&mut h, "o1", Some(101.0), None);
    ack(&mut h, &request, "o1");
    h.message("/v5/private", &row("100", "1", "0.4", 1_500, ""));
    read_back(&mut h, "o1", &listed("101", "1", "0", 2_000, ""));
    assert_eq!(shape(&h, "o1"), (101.0, 1.0, 0.4, 0.6));
}

#[test]
fn a_lagging_census_cannot_undo_a_proof() {
    let mut h = ready_keep(Variant::Linear);
    settle_startup_reads(&mut h, &listed("100", "1", "0", 1_000, ""));
    h.requests.clear();
    h.now += 1.0;
    let request = amend(&mut h, "o1", Some(101.0), None);
    ack(&mut h, &request, "o1");
    read_back(&mut h, "o1", &listed("101", "1", "0", 2_000, ""));
    // A census issued after the proof answers from before it.
    h.now += 1.0;
    reconnect(&mut h);
    settle_startup_reads(&mut h, &listed("100", "1", "0", 1_500, ""));
    assert_eq!(shape(&h, "o1"), (101.0, 1.0, 0.0, 1.0));
}

/// Claude on #4026: stamping the row fresh let it outrank a newer census.
#[test]
fn a_stale_frames_fill_leaves_the_row_no_fresher() {
    let mut h = ready(Variant::Linear);
    h.message("/v5/private", &row("100", "1", "0", 1_000, ""));
    let request = amend(&mut h, "o1", Some(101.0), None);
    ack(&mut h, &request, "o1");
    read_back(&mut h, "o1", &listed("101", "1", "0", 2_000, ""));
    let proven = h.engine.store().order("o1").unwrap().last_update;
    h.now += 1_000.0;
    h.message("/v5/private", &row("100", "1", "0.4", 1_500, ""));
    let row = h.engine.store().order("o1").unwrap();
    assert_eq!(
        (row.price, row.filled, row.last_update),
        (101.0, 0.4, proven)
    );
}

#[test]
fn an_untimed_write_that_blocks_a_proof_asks_for_the_orders_again() {
    let mut h = ready_keep(Variant::Linear);
    settle_startup_reads(&mut h, &listed("100", "1", "0", 1_000, ""));
    h.requests.clear();
    let request = amend(&mut h, "o1", Some(101.0), None);
    ack(&mut h, &request, "o1");
    h.message(
        "/v5/private",
        &row("100", "1", "0", 0, "").replace(r#","updatedTime":"0""#, ""),
    );
    read_back(&mut h, "o1", &listed("101", "1", "0", 2_000, ""));
    assert_eq!(shape(&h, "o1"), (100.0, 1.0, 0.0, 1.0));
    assert!(
        h.has_request("/v5/order/realtime?category=linear&settleCoin=USDT"),
        "{:?}",
        h.paths()
    );
}

#[test]
fn a_hyro_snapshot_newer_than_a_read_back_is_not_overwritten() {
    let mut h = ready(Variant::Hyrotrader);
    h.message("/v5/private", &row("100", "1", "0", 1_000, ""));
    let request = amend(&mut h, "o1", Some(101.0), None);
    ack(&mut h, &request, "o1");
    // A reconciliation snapshot lands before the read-back answers, showing an
    // edit made elsewhere after ours, back at 100.
    h.advance(5_000.0);
    h.respond(
        "settleCoin=USDT",
        200,
        &page(&listed("100", "1", "0", 3_000, "")),
    );
    h.respond("/v5/position/list", 200, EMPTY);
    h.respond("/v5/account/wallet-balance", 200, WALLET);
    read_back(&mut h, "o1", &listed("101", "1", "0", 2_000, ""));
    assert_eq!(shape(&h, "o1"), (100.0, 1.0, 0.0, 1.0));
}

#[test]
fn a_stale_census_row_keeps_the_proven_row_but_advances_its_fill() {
    let mut h = ready_keep(Variant::Linear);
    settle_startup_reads(&mut h, &listed("100", "1", "0", 1_000, ""));
    h.requests.clear();
    h.now += 1.0;
    let request = amend(&mut h, "o1", Some(101.0), None);
    ack(&mut h, &request, "o1");
    read_back(&mut h, "o1", &listed("101", "1", "0", 2_000, ""));
    h.now += 1.0;
    reconnect(&mut h);
    settle_startup_reads(&mut h, &listed("100", "1", "0.4", 1_500, ""));
    assert_eq!(shape(&h, "o1"), (101.0, 1.0, 0.4, 0.6));
}

#[test]
fn a_conflicting_frame_at_the_reads_own_time_keeps_the_row_and_re_reads() {
    let mut h = ready_keep(Variant::Linear);
    settle_startup_reads(&mut h, &listed("100", "1", "0", 1_000, ""));
    h.requests.clear();
    let request = amend(&mut h, "o1", Some(101.0), None);
    ack(&mut h, &request, "o1");
    read_back(&mut h, "o1", &listed("101", "1", "0", 2_000, ""));
    // A delayed pre-edit frame stamped in the same millisecond.
    h.message("/v5/private", &row("100", "1", "0", 2_000, ""));
    assert_eq!(shape(&h, "o1"), (101.0, 1.0, 0.0, 1.0));
    assert!(
        h.has_request("/v5/order/realtime?category=linear&settleCoin=USDT"),
        "{:?}",
        h.paths()
    );
    // The same state at the same time is no conflict.
    let mut h = ready(Variant::Linear);
    h.message("/v5/private", &row("100", "1", "0", 1_000, ""));
    h.message("/v5/private", &row("100", "1", "0.2", 1_000, ""));
    assert_eq!(shape(&h, "o1"), (100.0, 1.0, 0.2, 0.8));
}

#[test]
fn a_venue_time_far_ahead_of_the_clock_never_freezes_the_row() {
    let mut h = ready(Variant::Linear);
    let ahead = h.now as u64 + 24 * 3_600_000;
    h.message("/v5/private", &row("100", "1", "0", ahead, ""));
    h.message("/v5/private", &row("102", "1", "0", 1_000, ""));
    assert_eq!(shape(&h, "o1"), (102.0, 1.0, 0.0, 1.0));
}

#[test]
fn a_read_at_the_stored_time_lacking_a_stored_leg_keeps_it_and_re_reads() {
    let legged = |updated: u64| {
        listed(
            "100",
            "1",
            "0",
            updated,
            r#","stopLoss":"90","slTriggerBy":"MarkPrice""#,
        )
    };
    let mut h = ready_keep(Variant::Linear);
    settle_startup_reads(&mut h, &legged(1_000));
    h.requests.clear();
    h.command(Command::CancelOrders {
        command: 7,
        ids: vec!["o1__stop_loss".into()],
    });
    let request = h.take("/v5/order/amend");
    ack(&mut h, &request, "o1");
    // Cleared in the stored row's own millisecond: nothing orders the two.
    read_back(
        &mut h,
        "o1",
        &listed("100", "1", "0", 1_000, r#","stopLoss":"""#),
    );
    assert!(h.engine.store().order("o1__stop_loss").is_some());
    assert!(
        h.has_request("/v5/order/realtime?category=linear&settleCoin=USDT"),
        "{:?}",
        h.paths()
    );
}

#[test]
fn a_frame_at_the_stored_time_lacking_a_stored_leg_keeps_it_and_re_reads() {
    let mut h = ready_keep(Variant::Linear);
    settle_startup_reads(&mut h, &listed("100", "1", "0", 1_000, ""));
    h.message(
        "/v5/private",
        &row(
            "100",
            "1",
            "0",
            2_000,
            r#","stopLoss":"90","slTriggerBy":"MarkPrice""#,
        ),
    );
    assert!(h.engine.store().order("o1__stop_loss").is_some());
    h.requests.clear();
    h.message("/v5/private", &row("100", "1", "0", 2_000, ""));
    assert!(h.engine.store().order("o1__stop_loss").is_some());
    assert!(
        h.has_request("/v5/order/realtime?category=linear&settleCoin=USDT"),
        "{:?}",
        h.paths()
    );
}

#[test]
fn a_confirming_read_applies_an_independent_leg_change_it_fences() {
    let stop = |level: &str| format!(r#","stopLoss":"{level}","slTriggerBy":"MarkPrice""#);
    let mut h = ready_keep(Variant::Linear);
    settle_startup_reads(&mut h, &listed("100", "1", "0", 1_000, &stop("90")));
    h.requests.clear();
    let request = amend(&mut h, "o1", Some(101.0), None);
    ack(&mut h, &request, "o1");
    // The stop moved elsewhere meanwhile; the read shows both.
    read_back(&mut h, "o1", &listed("101", "1", "0", 2_000, &stop("95")));
    assert_eq!(shape(&h, "o1").0, 101.0);
    assert_eq!(h.engine.store().order("o1__stop_loss").unwrap().price, 95.0);
    // The same state's frame at the fenced time is no conflict.
    h.requests.clear();
    h.message("/v5/private", &row("101", "1", "0", 2_000, &stop("95")));
    assert_eq!(h.engine.store().order("o1__stop_loss").unwrap().price, 95.0);
    assert!(
        !h.has_request("/v5/order/realtime?category=linear&settleCoin=USDT"),
        "{:?}",
        h.paths()
    );
}

#[test]
fn a_confirming_leg_read_applies_an_independent_parent_change_it_fences() {
    let stop = |level: &str| format!(r#","stopLoss":"{level}","slTriggerBy":"MarkPrice""#);
    let mut h = ready_keep(Variant::Linear);
    settle_startup_reads(&mut h, &listed("100", "1", "0", 1_000, &stop("90")));
    h.requests.clear();
    let request = amend(&mut h, "o1__stop_loss", Some(92.0), None);
    ack(&mut h, &request, "o1");
    read_back(&mut h, "o1", &listed("102", "1", "0", 2_000, &stop("92")));
    assert_eq!(h.engine.store().order("o1__stop_loss").unwrap().price, 92.0);
    assert_eq!(shape(&h, "o1").0, 102.0);
}

#[test]
fn an_equal_time_frame_never_lowers_the_fill() {
    let mut h = ready(Variant::Linear);
    h.message("/v5/private", &row("100", "1", "0.4", 1_000, ""));
    h.message("/v5/private", &row("100", "1", "0.2", 1_000, ""));
    assert_eq!(shape(&h, "o1"), (100.0, 1.0, 0.4, 0.6));
}

#[test]
fn an_equal_time_census_row_never_lowers_the_fill() {
    let mut h = ready_keep(Variant::Linear);
    settle_startup_reads(&mut h, &listed("100", "1", "0", 1_000, ""));
    h.message("/v5/private", &row("100", "1", "0.4", 2_000, ""));
    h.requests.clear();
    reconnect(&mut h);
    answer_order_reads(&mut h, &listed("100", "1", "0.2", 2_000, ""));
    assert_eq!(shape(&h, "o1"), (100.0, 1.0, 0.4, 0.6));
}

#[test]
fn a_census_after_an_untimed_frame_restores_the_venue_state() {
    let mut h = ready_keep(Variant::Linear);
    settle_startup_reads(&mut h, &listed("100", "1", "0", 1_000, ""));
    h.requests.clear();
    h.now += 1.0;
    let request = amend(&mut h, "o1", Some(101.0), None);
    ack(&mut h, &request, "o1");
    read_back(&mut h, "o1", &listed("101", "1", "0", 2_000, ""));
    // A delayed untimed frame from before the edit lands, being unordered.
    h.message(
        "/v5/private",
        &row("100", "1", "0", 0, "").replace(r#","updatedTime":"0""#, ""),
    );
    assert_eq!(shape(&h, "o1").0, 100.0);
    h.now += 1.0;
    reconnect(&mut h);
    settle_startup_reads(&mut h, &listed("101", "1", "0", 2_000, ""));
    assert_eq!(shape(&h, "o1"), (101.0, 1.0, 0.0, 1.0));
}

#[test]
fn a_stale_census_rows_fill_survives_a_fresher_frame() {
    let mut h = ready_keep(Variant::Linear);
    settle_startup_reads(&mut h, &listed("100", "1", "0", 1_000, ""));
    h.requests.clear();
    h.now += 1.0;
    reconnect(&mut h);
    // A frame lands after the census went out; the census answers from before it.
    h.now += 1.0;
    h.message("/v5/private", &row("100", "1", "0", 2_000, ""));
    settle_startup_reads(&mut h, &listed("100", "1", "0.4", 1_500, ""));
    assert_eq!(shape(&h, "o1"), (100.0, 1.0, 0.4, 0.6));
}

#[test]
fn a_read_back_older_than_the_stored_row_still_takes_its_fill() {
    let mut h = ready(Variant::Linear);
    h.message("/v5/private", &row("100", "1", "0", 1_000, ""));
    let request = amend(&mut h, "o1", Some(101.0), None);
    ack(&mut h, &request, "o1");
    h.message("/v5/private", &row("101", "1", "0", 3_000, ""));
    read_back(&mut h, "o1", &listed("101", "1", "0.4", 2_000, ""));
    assert_eq!(shape(&h, "o1"), (101.0, 1.0, 0.4, 0.6));
}

#[test]
fn a_cleared_leg_goes_with_the_frame_before_its_read_back_without_a_re_read_loop() {
    let stop = r#","stopLoss":"90","slTriggerBy":"MarkPrice""#;
    let mut h = ready_keep(Variant::Linear);
    settle_startup_reads(&mut h, &listed("100", "1", "0", 1_000, stop));
    h.requests.clear();
    h.command(Command::CancelOrders {
        command: 7,
        ids: vec!["o1__stop_loss".into()],
    });
    let request = h.take("/v5/order/amend");
    ack(&mut h, &request, "o1");
    // The venue's frame and the read-back both carry the clear's time.
    h.message(
        "/v5/private",
        &row("100", "1", "0", 2_000, r#","stopLoss":"""#),
    );
    assert!(h.engine.store().order("o1__stop_loss").is_none());
    read_back(
        &mut h,
        "o1",
        &listed("100", "1", "0", 2_000, r#","stopLoss":"""#),
    );
    assert!(h.engine.store().order("o1__stop_loss").is_none());
    assert!(
        !h.has_request("/v5/order/realtime?category=linear&settleCoin=USDT"),
        "{:?}",
        h.paths()
    );
}

#[test]
fn a_read_back_older_than_a_frame_that_cleared_the_leg_leaves_it_gone() {
    let stop = r#","stopLoss":"90","slTriggerBy":"MarkPrice""#;
    let mut h = ready(Variant::Linear);
    h.message("/v5/private", &row("100", "1", "0", 1_000, stop));
    h.command(Command::CancelOrders {
        command: 7,
        ids: vec!["o1__stop_loss".into()],
    });
    let request = h.take("/v5/order/amend");
    ack(&mut h, &request, "o1");
    h.message(
        "/v5/private",
        &row("100", "1", "0", 3_000, r#","stopLoss":"""#),
    );
    read_back(
        &mut h,
        "o1",
        &listed("100", "1", "0", 2_000, r#","stopLoss":"""#),
    );
    assert!(h.engine.store().order("o1__stop_loss").is_none());
}

#[test]
fn a_census_settles_an_update_in_the_same_venue_millisecond() {
    let mut h = ready_keep(Variant::Linear);
    settle_startup_reads(&mut h, &listed("100", "1", "0", 1_000, ""));
    h.message("/v5/private", &row("100", "1", "0", 2_000, ""));
    h.requests.clear();
    // A later venue update in the same millisecond cannot be ordered: it re-reads.
    h.message("/v5/private", &row("101", "1", "0", 2_000, ""));
    assert_eq!(shape(&h, "o1").0, 100.0);
    assert!(h.has_request("/v5/order/realtime?category=linear&settleCoin=USDT"));
    answer_order_reads(&mut h, &listed("101", "1", "0", 2_000, ""));
    assert_eq!(shape(&h, "o1").0, 101.0);
    assert!(
        !h.has_request("/v5/order/realtime?category=linear&settleCoin=USDT"),
        "{:?}",
        h.paths()
    );
}

#[test]
fn an_overtaken_hyro_snapshot_at_the_proofs_time_keeps_the_newer_write() {
    let mut h = ready(Variant::Hyrotrader);
    h.message("/v5/private", &row("100", "1", "0", 1_000, ""));
    let request = amend(&mut h, "o1", Some(101.0), None);
    ack(&mut h, &request, "o1");
    // Each snapshot is overtaken by a write to the order while it is out, and reads
    // the pre-edit row in the proof's own millisecond; the guard admits the last.
    h.advance(5_000.0);
    read_back(&mut h, "o1", &listed("101", "1", "0", 2_000, ""));
    for _ in 0..3 {
        assert!(h.has_request("settleCoin=USDT"), "{:?}", h.paths());
        h.message("/v5/private", &row("101", "1", "0", 2_000, ""));
        h.respond(
            "settleCoin=USDT",
            200,
            &page(&listed("100", "1", "0", 2_000, "")),
        );
        h.respond("/v5/position/list", 200, EMPTY);
        h.respond("/v5/account/wallet-balance", 200, WALLET);
        assert_eq!(shape(&h, "o1").0, 101.0);
        if !h.has_request("settleCoin=USDT") {
            break;
        }
    }
}

#[test]
fn an_older_frame_after_an_untimed_one_cannot_undo_a_proof() {
    let mut h = ready(Variant::Linear);
    h.message("/v5/private", &row("100", "1", "0", 1_000, ""));
    let request = amend(&mut h, "o1", Some(101.0), None);
    ack(&mut h, &request, "o1");
    read_back(&mut h, "o1", &listed("101", "1", "0", 2_000, ""));
    h.message(
        "/v5/private",
        &row("101", "1", "0", 0, "").replace(r#","updatedTime":"0""#, ""),
    );
    h.message("/v5/private", &row("100", "1", "0", 1_500, ""));
    assert_eq!(shape(&h, "o1").0, 101.0);
}

#[test]
fn a_census_a_frame_overtook_with_an_older_venue_time_reads_again() {
    let mut h = ready_keep(Variant::Linear);
    settle_startup_reads(&mut h, &listed("100", "1", "0", 1_000, ""));
    h.requests.clear();
    h.now += 1.0;
    reconnect(&mut h);
    // A frame at 1500 lands while the census is out; the census reads 2000.
    h.now += 1.0;
    h.message("/v5/private", &row("101", "1", "0", 1_500, ""));
    settle_startup_reads(&mut h, &listed("102", "1", "0", 2_000, ""));
    assert!(h.has_request("settleCoin=USDT&limit=50"), "{:?}", h.paths());
    answer_order_reads(&mut h, &listed("102", "1", "0", 2_000, ""));
    assert_eq!(shape(&h, "o1").0, 102.0);
}

#[test]
fn a_read_back_with_a_negative_remainder_confirms_nothing() {
    let mut h = ready_keep(Variant::Linear);
    settle_startup_reads(&mut h, &listed("100", "1", "0", 1_000, ""));
    h.requests.clear();
    let request = amend(&mut h, "o1", Some(101.0), None);
    ack(&mut h, &request, "o1");
    read_back(
        &mut h,
        "o1",
        &listed("101", "1", "0", 2_000, "").replace(r#""leavesQty":"1""#, r#""leavesQty":"-1""#),
    );
    assert_eq!(shape(&h, "o1").0, 100.0);
    assert!(h.has_request("/v5/order/realtime?category=linear&settleCoin=USDT"));
}

#[test]
fn a_timed_read_adds_a_leg_the_store_lacks_to_its_resting_parent() {
    let mut h = ready(Variant::Linear);
    h.message("/v5/private", &row("100", "1", "0", 1_000, ""));
    let request = amend(&mut h, "o1", Some(101.0), None);
    ack(&mut h, &request, "o1");
    read_back(
        &mut h,
        "o1",
        &listed(
            "101",
            "1",
            "0",
            2_000,
            r#","stopLoss":"90","slTriggerBy":"MarkPrice""#,
        ),
    );
    assert_eq!(shape(&h, "o1").0, 101.0);
    assert_eq!(h.engine.store().order("o1__stop_loss").unwrap().price, 90.0);
}

#[test]
fn an_overtaken_hyro_snapshot_keeps_an_order_written_after_it_went_out() {
    let mut h = ready(Variant::Hyrotrader);
    h.message("/v5/private", &row("100", "1", "0", 1_000, ""));
    h.advance(5_000.0);
    let placed = row("200", "1", "0", 2_000, "").replace(r#""orderId":"o1""#, r#""orderId":"o2""#);
    for _ in 0..3 {
        assert!(h.has_request("settleCoin=USDT"), "{:?}", h.paths());
        // An order placed while the snapshot is out, which its orders read missed.
        h.message("/v5/private", &placed);
        h.respond(
            "settleCoin=USDT",
            200,
            &page(&listed("100", "1", "0", 1_000, "")),
        );
        h.respond("/v5/position/list", 200, EMPTY);
        h.respond("/v5/account/wallet-balance", 200, WALLET);
        assert!(h.engine.store().order("o2").is_some());
        if !h.has_request("settleCoin=USDT") {
            break;
        }
    }
}

#[test]
fn an_unconfirming_read_back_still_takes_its_fill() {
    let mut h = ready(Variant::Linear);
    h.message("/v5/private", &row("100", "1", "0", 1_000, ""));
    let request = amend(&mut h, "o1", Some(101.0), None);
    ack(&mut h, &request, "o1");
    read_back(&mut h, "o1", &listed("100", "1", "0.4", 2_000, ""));
    assert_eq!(shape(&h, "o1"), (100.0, 1.0, 0.4, 0.6));
}

#[test]
fn a_census_refused_for_a_moved_revision_still_takes_its_fills() {
    let mut h = ready_keep(Variant::Linear);
    settle_startup_reads(&mut h, &listed("100", "1", "0", 1_000, ""));
    h.requests.clear();
    h.now += 1.0;
    let request = amend(&mut h, "o1", Some(101.0), None);
    ack(&mut h, &request, "o1");
    reconnect(&mut h);
    // The proof lands while the census is out, moving the revision.
    read_back(&mut h, "o1", &listed("101", "1", "0", 2_000, ""));
    answer_order_reads(&mut h, &listed("100", "1", "0.4", 1_500, ""));
    assert_eq!(shape(&h, "o1"), (101.0, 1.0, 0.4, 0.6));
}

#[test]
fn an_overtaken_hyro_snapshot_with_an_untimed_row_keeps_the_newer_write() {
    let mut h = ready(Variant::Hyrotrader);
    h.message("/v5/private", &row("100", "1", "0", 1_000, ""));
    let request = amend(&mut h, "o1", Some(101.0), None);
    ack(&mut h, &request, "o1");
    h.advance(5_000.0);
    read_back(&mut h, "o1", &listed("101", "1", "0", 2_000, ""));
    for _ in 0..3 {
        assert!(h.has_request("settleCoin=USDT"), "{:?}", h.paths());
        h.message("/v5/private", &row("101", "1", "0", 2_000, ""));
        h.respond(
            "settleCoin=USDT",
            200,
            &page(&listed("100", "1", "0", 0, "").replace(r#","updatedTime":"0""#, "")),
        );
        h.respond("/v5/position/list", 200, EMPTY);
        h.respond("/v5/account/wallet-balance", 200, WALLET);
        assert_eq!(shape(&h, "o1").0, 101.0);
        if !h.has_request("settleCoin=USDT") {
            break;
        }
    }
}

#[test]
fn an_untimed_frame_displacing_a_proof_asks_for_a_census_that_settles_it() {
    let mut h = ready_keep(Variant::Linear);
    settle_startup_reads(&mut h, &listed("100", "1", "0", 1_000, ""));
    h.requests.clear();
    let request = amend(&mut h, "o1", Some(101.0), None);
    ack(&mut h, &request, "o1");
    read_back(&mut h, "o1", &listed("101", "1", "0", 2_000, ""));
    h.requests.clear();
    h.message(
        "/v5/private",
        &row("100", "1", "0", 0, "").replace(r#","updatedTime":"0""#, ""),
    );
    assert!(h.has_request("settleCoin=USDT&limit=50"), "{:?}", h.paths());
    settle_startup_reads(&mut h, &listed("101", "1", "0", 2_000, ""));
    assert_eq!(shape(&h, "o1").0, 101.0);
}

#[test]
fn a_read_back_with_a_malformed_leg_level_keeps_the_leg() {
    let stop = r#","stopLoss":"90","slTriggerBy":"MarkPrice""#;
    let mut h = ready_keep(Variant::Linear);
    settle_startup_reads(&mut h, &listed("100", "1", "0", 1_000, stop));
    h.requests.clear();
    h.command(Command::CancelOrders {
        command: 7,
        ids: vec!["o1__stop_loss".into()],
    });
    let request = h.take("/v5/order/amend");
    ack(&mut h, &request, "o1");
    read_back(
        &mut h,
        "o1",
        &listed("100", "1", "0", 2_000, r#","stopLoss":"broken""#),
    );
    assert!(h.engine.store().order("o1__stop_loss").is_some());
    assert!(h.has_request("settleCoin=USDT&limit=50"), "{:?}", h.paths());
}
