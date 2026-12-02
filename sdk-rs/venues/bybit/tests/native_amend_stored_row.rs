//! TEAL-219: a mainnet `/v5/order/amend` that Bybit acknowledges moves the stored
//! order row at once, without waiting for a private frame, a poll or a reconnect.
//! https://bybit-exchange.github.io/docs/v5/order/amend-order
mod support;
use safe_cex_engine::model::OrderStatus;
use safe_cex_engine::{Command, Event, HttpRequest};
use safe_cex_venue_bybit::Variant;
use support::{Harness, Options};

const EMPTY: &str = r#"{"retCode":0,"retMsg":"OK","result":{"list":[],"nextPageCursor":""}}"#;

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
    h.message(
        "/v5/private",
        r#"{"success":true,"ret_msg":"","op":"auth","conn_id":"c"}"#,
    );
    h
}

fn row(price: &str, qty: &str, filled: &str, extra: &str) -> String {
    let leaves = qty.parse::<f64>().unwrap() - filled.parse::<f64>().unwrap();
    format!(
        r#"{{"topic":"order","data":[{{"category":"linear","symbol":"BTCUSDT","orderId":"o1","orderStatus":"New","orderType":"Limit","side":"Buy","price":"{price}","qty":"{qty}","cumExecQty":"{filled}","leavesQty":"{leaves}"{extra}}}]}}"#
    )
}

fn stop_row(trigger: &str) -> String {
    format!(
        r#"{{"topic":"order","data":[{{"category":"linear","symbol":"BTCUSDT","orderId":"stop","orderStatus":"Untriggered","orderType":"Market","stopOrderType":"Stop","triggerPrice":"{trigger}","triggerBy":"MarkPrice","side":"Buy","price":"0","qty":"1","leavesQty":"1","triggerDirection":1}}]}}"#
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
fn a_proven_price_and_size_amend_moves_the_row_with_the_private_socket_down() {
    let mut h = ready(Variant::Linear);
    h.message("/v5/private", &row("100", "1", "0.5", ""));
    close_private(&mut h);
    let request = amend(&mut h, "o1", Some(101.0), Some(2.0));
    ack(&mut h, &request, "o1");
    assert!(h.result(7).unwrap().is_ok(), "{:?}", h.result(7));
    assert_eq!(shape(&h, "o1"), (101.0, 2.0, 0.5, 1.5));
}

#[test]
fn a_socket_closing_between_send_and_ack_does_not_drop_the_proof() {
    let mut h = ready(Variant::Linear);
    h.message("/v5/private", &row("100", "1", "0", ""));
    let request = amend(&mut h, "o1", Some(101.0), None);
    close_private(&mut h);
    ack(&mut h, &request, "o1");
    assert_eq!(shape(&h, "o1"), (101.0, 1.0, 0.0, 1.0));
}

#[test]
fn a_proven_trigger_amend_moves_a_conditional_row() {
    let mut h = ready(Variant::Linear);
    h.message("/v5/private", &stop_row("60000"));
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
    assert_eq!(h.engine.store().order("stop").unwrap().price, 61000.0);
}

#[test]
fn a_proven_attached_leg_amend_moves_the_leg_and_leaves_its_parent() {
    let mut h = ready(Variant::Linear);
    h.message(
        "/v5/private",
        &row(
            "100",
            "1",
            "0",
            r#","stopLoss":"90","slTriggerBy":"MarkPrice""#,
        ),
    );
    close_private(&mut h);
    let request = amend(&mut h, "o1__stop_loss", Some(85.0), None);
    ack(&mut h, &request, "o1");
    assert_eq!(h.engine.store().order("o1__stop_loss").unwrap().price, 85.0);
    assert_eq!(shape(&h, "o1"), (100.0, 1.0, 0.0, 1.0));
}

#[test]
fn a_size_amend_resizes_the_attached_legs_with_their_parent() {
    let mut h = ready(Variant::Linear);
    h.message(
        "/v5/private",
        &row(
            "100",
            "1",
            "0",
            r#","takeProfit":"120","tpTriggerBy":"MarkPrice""#,
        ),
    );
    let request = amend(&mut h, "o1", None, Some(3.0));
    ack(&mut h, &request, "o1");
    assert_eq!(shape(&h, "o1"), (100.0, 3.0, 0.0, 3.0));
    let leg = h.engine.store().order("o1__take_profit").unwrap();
    assert_eq!((leg.price, leg.amount, leg.remaining), (120.0, 3.0, 3.0));
}

#[test]
fn an_inverse_amend_keeps_native_and_coin_units() {
    let mut h = ready(Variant::Inverse);
    h.message("/v5/private", r#"{"topic":"order.inverse","data":[{"category":"inverse","symbol":"BTCUSD","orderId":"inv","orderStatus":"PartiallyFilled","orderType":"Limit","side":"Buy","price":"50000","qty":"1000","cumExecQty":"250","leavesQty":"750"}]}"#);
    close_private(&mut h);
    // A price-only edit re-expresses the same native remainder in coin.
    let request = amend(&mut h, "inv", Some(40000.0), None);
    ack(&mut h, &request, "inv");
    let row = h.engine.store().order("inv").unwrap();
    assert_eq!(
        (row.price, row.amount, row.remaining),
        (40000.0, 1000.0, 0.01875)
    );
    assert_eq!(row.extra.as_ref().unwrap().remaining_native, Some(750.0));
}

#[test]
fn a_refused_or_unproven_amend_leaves_the_row() {
    for answer in [
        r#"{"retCode":110001,"retMsg":"order not exists or too late to replace","result":{},"retExtInfo":{}}"#,
        r#"{"retCode":10001,"retMsg":"order not modified","result":{},"retExtInfo":{}}"#,
        r#"{"retCode":0,"retMsg":"OK","result":{"orderId":"someone-else","orderLinkId":""}}"#,
        r#"{"retCode":0,"retMsg":"OK","result":{}}"#,
    ] {
        let mut h = ready(Variant::Linear);
        h.message("/v5/private", &row("100", "1", "0", ""));
        close_private(&mut h);
        let request = amend(&mut h, "o1", Some(101.0), Some(2.0));
        h.reply(request.id, 200, answer);
        assert_eq!(shape(&h, "o1"), (100.0, 1.0, 0.0, 1.0), "{answer}");
    }
}

#[test]
fn a_frame_showing_another_edit_before_the_ack_is_newer_than_the_proof() {
    let mut h = ready(Variant::Linear);
    h.message("/v5/private", &row("100", "1", "0", ""));
    let request = amend(&mut h, "o1", Some(101.0), None);
    h.message("/v5/private", &row("105", "1", "0", ""));
    ack(&mut h, &request, "o1");
    assert_eq!(shape(&h, "o1"), (105.0, 1.0, 0.0, 1.0));
}

#[test]
fn a_terminal_frame_before_the_ack_keeps_the_order_ended() {
    let mut h = ready(Variant::Linear);
    h.message("/v5/private", &row("100", "1", "0", ""));
    let request = amend(&mut h, "o1", Some(101.0), None);
    h.message(
        "/v5/private",
        &row("100", "1", "1", "").replace("\"New\"", "\"Filled\""),
    );
    ack(&mut h, &request, "o1");
    let o = h.engine.store().order("o1").unwrap();
    assert_eq!((o.status, o.price), (OrderStatus::Closed, 100.0));
}

#[test]
fn a_stale_pre_edit_frame_after_the_proof_only_advances_fill_progress() {
    let mut h = ready(Variant::Linear);
    h.message("/v5/private", &row("100", "1", "0", ""));
    let request = amend(&mut h, "o1", Some(101.0), Some(2.0));
    ack(&mut h, &request, "o1");
    // Sent before the edit: its price and size are old, its fill is real.
    h.message("/v5/private", &row("100", "1", "0.4", ""));
    assert_eq!(shape(&h, "o1"), (101.0, 2.0, 0.4, 1.6));
    // The edit's own frame lands, and a later genuine edit back lands too.
    h.message("/v5/private", &row("101", "2", "0.4", ""));
    assert_eq!(shape(&h, "o1"), (101.0, 2.0, 0.4, 1.6));
    h.message("/v5/private", &row("100", "1", "0.4", ""));
    assert_eq!(shape(&h, "o1"), (100.0, 1.0, 0.4, 0.6));
}

#[test]
fn a_frame_showing_an_edit_made_elsewhere_after_the_proof_lands() {
    let mut h = ready(Variant::Linear);
    h.message("/v5/private", &row("100", "1", "0", ""));
    let request = amend(&mut h, "o1", Some(101.0), None);
    ack(&mut h, &request, "o1");
    h.message("/v5/private", &row("103", "1", "0", ""));
    assert_eq!(shape(&h, "o1"), (103.0, 1.0, 0.0, 1.0));
    // That frame cleared the fence: the old pair is no longer stale.
    h.message("/v5/private", &row("100", "1", "0", ""));
    assert_eq!(shape(&h, "o1"), (100.0, 1.0, 0.0, 1.0));
}

#[test]
fn a_stale_pre_edit_frame_cannot_move_an_attached_leg_back() {
    let mut h = ready(Variant::Linear);
    let legged = |level: &str| {
        row(
            "100",
            "1",
            "0",
            &format!(r#","stopLoss":"{level}","slTriggerBy":"MarkPrice""#),
        )
    };
    h.message("/v5/private", &legged("90"));
    let request = amend(&mut h, "o1__stop_loss", Some(85.0), None);
    ack(&mut h, &request, "o1");
    h.message("/v5/private", &legged("90"));
    assert_eq!(h.engine.store().order("o1__stop_loss").unwrap().price, 85.0);
    h.message("/v5/private", &legged("85"));
    h.message("/v5/private", &legged("80"));
    assert_eq!(h.engine.store().order("o1__stop_loss").unwrap().price, 80.0);
}

#[test]
fn a_terminal_frame_after_the_proof_lands_and_ends_the_fence() {
    let mut h = ready(Variant::Linear);
    h.message("/v5/private", &row("100", "1", "0", ""));
    let request = amend(&mut h, "o1", Some(101.0), None);
    ack(&mut h, &request, "o1");
    h.message(
        "/v5/private",
        &row("100", "1", "0", "").replace("\"New\"", "\"Cancelled\""),
    );
    let o = h.engine.store().order("o1").unwrap();
    assert_eq!(o.status, OrderStatus::Canceled);
}

fn page(rows: &str) -> String {
    format!(r#"{{"retCode":0,"retMsg":"OK","result":{{"list":[{rows}],"nextPageCursor":""}}}}"#)
}

fn answer_order_reads(h: &mut Harness, usdt: &str) {
    while h.has_request("settleCoin=USDT&limit=50") {
        h.respond("settleCoin=USDT&limit=50", 200, &page(usdt));
    }
    while h.has_request("settleCoin=USDC&limit=50") {
        h.respond("settleCoin=USDC&limit=50", 200, &page(""));
    }
}

/// The data element of a `row` frame, as an order read lists it.
fn listed(price: &str, qty: &str) -> String {
    let frame = row(price, qty, "0", "");
    frame[frame.find("[{").unwrap() + 1..frame.rfind("}]").unwrap() + 1].to_owned()
}

#[test]
fn an_order_census_issued_before_the_proof_cannot_move_the_row_back() {
    let mut h = ready_keep(Variant::Linear);
    settle_startup_reads(&mut h, &listed("100", "1"));
    // The reconnect's census goes out before the amend is sent.
    reconnect(&mut h);
    while h.has_request("limit=200") {
        h.respond("limit=200", 200, EMPTY);
    }
    h.now += 1.0;
    let request = amend(&mut h, "o1", Some(101.0), None);
    ack(&mut h, &request, "o1");
    answer_order_reads(&mut h, &listed("100", "1"));
    assert_eq!(shape(&h, "o1"), (101.0, 1.0, 0.0, 1.0));
    h.message("/v5/private", &row("100", "1", "0", ""));
    assert_eq!(shape(&h, "o1"), (101.0, 1.0, 0.0, 1.0));
}

const WALLET: &str = r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"accountType":"UNIFIED","totalEquity":"1000","totalWalletBalance":"1000","totalMarginBalance":"1000","totalAvailableBalance":"1000","totalInitialMargin":"0","totalMaintenanceMargin":"0","totalPerpUPL":"0","coin":[{"coin":"USDT","walletBalance":"1000","usdValue":"1000","equity":"1000","totalPositionIM":"0","totalOrderIM":"0","locked":"0"}]}]}}"#;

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
fn an_order_census_issued_after_the_proof_is_authoritative() {
    let mut h = ready_keep(Variant::Linear);
    settle_startup_reads(&mut h, &listed("100", "1"));
    let request = amend(&mut h, "o1", Some(101.0), None);
    ack(&mut h, &request, "o1");
    // A census that reads the edit keeps the fence; a pre-edit frame stays stale.
    reconnect(&mut h);
    answer_order_reads(&mut h, &listed("101", "1"));
    h.message("/v5/private", &row("100", "1", "0", ""));
    assert_eq!(shape(&h, "o1"), (101.0, 1.0, 0.0, 1.0));
    // One that no longer does replaces the row and ends the fence.
    reconnect(&mut h);
    answer_order_reads(&mut h, &listed("102", "1"));
    assert_eq!(shape(&h, "o1"), (102.0, 1.0, 0.0, 1.0));
    h.message("/v5/private", &row("100", "1", "0", ""));
    assert_eq!(shape(&h, "o1"), (100.0, 1.0, 0.0, 1.0));
}
