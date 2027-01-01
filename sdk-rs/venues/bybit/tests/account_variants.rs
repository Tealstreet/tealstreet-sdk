// Rule 5 (#3726): display pins follow the new copy; outcome and no-send guards remain.
//! Variant contracts from documented Bybit V5 payloads and Hyro's readiness contract.
mod support;
use safe_cex_engine::{Command, Event};
use safe_cex_venue_bybit::{Endpoints, Variant};
use support::Harness;
use support::Options;

const EMPTY: &str = r#"{"retCode":0,"retMsg":"OK","result":{"list":[],"nextPageCursor":""}}"#;
const WALLET: &str = r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"accountType":"UNIFIED","totalEquity":"1100","totalWalletBalance":"1000","totalInitialMargin":"10","totalMaintenanceMargin":"1","totalAvailableBalance":"900","coin":[]}]}}"#;
const POSITIONS: &str = r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"symbol":"BTCUSDT","positionIdx":0,"side":"Buy","size":"1","avgPrice":"50000","markPrice":"51000","positionValue":"51000","leverage":"10","unrealisedPnl":"100","curRealisedPnl":"0","positionIM":"10"}],"nextPageCursor":""}}"#;
const INVERSE: &str = r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"symbol":"BTCUSD","positionIdx":0,"side":"Buy","size":"1000","avgPrice":"49000","markPrice":"50000","positionValue":"0.02","leverage":"10","unrealisedPnl":"0.002","curRealisedPnl":"0.001","positionIM":"0.002"}],"nextPageCursor":""}}"#;
const ORDER: &str = r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"symbol":"BTCUSD","orderId":"inverse-order","side":"Buy","orderType":"Limit","orderStatus":"New","price":"50000","qty":"1000","leavesQty":"750","cumExecQty":"250","stopLoss":"40000","takeProfit":"60000"}],"nextPageCursor":""}}"#;

fn options(variant: Variant) -> Options {
    Options {
        variant,
        key: Some("key".into()),
        secret: Some("secret".into()),
        endpoints: variant.is_hyro().then(|| Endpoints {
            rest: "https://hyro.example".into(),
            public_ws: "wss://hyro.example/v5/public/linear".into(),
            private_ws: "wss://hyro.example/v5/private".into(),
        }),
        ..Options::default()
    }
}

fn startup(variant: Variant) -> Harness {
    startup_as(variant, support::ACCOUNT_INFO)
}

fn startup_as(variant: Variant, account_info: &str) -> Harness {
    let mut h = Harness::started(options(variant));
    if h.has_request("/v5/account/fee-rate") {
        h.respond("/v5/account/fee-rate", 200, support::FEE_RATES);
    }
    if h.has_request("/v5/account/info") {
        h.respond("/v5/account/info", 200, account_info);
    }
    if h.has_request("status=PreLaunch") {
        h.respond("status=PreLaunch", 200, EMPTY);
    }
    let instruments = if variant.is_inverse() {
        support::INSTRUMENTS
            .replace("USDT", "USD")
            .replace("LinearPerpetual", "InversePerpetual")
    } else {
        support::INSTRUMENTS.to_owned()
    };
    h.respond("/v5/market/instruments-info", 200, &instruments);
    let tickers = if variant.is_inverse() {
        support::TICKERS
            .replace("USDT", "USD")
            .replace("66666.60", "50000")
    } else {
        support::TICKERS.to_owned()
    };
    h.respond("/v5/market/tickers", 200, &tickers);
    h
}

fn ack(h: &mut Harness, op: &str) {
    let message = h
        .sent_on("/v5/private")
        .into_iter()
        .rev()
        .find(|text| text.contains(&format!("\"op\":\"{op}\"")))
        .unwrap();
    #[derive(serde::Deserialize)]
    struct Sent {
        req_id: String,
    }
    let message: Sent = serde_json::from_str(&message).unwrap();
    h.message(
        "/v5/private",
        &format!(
            r#"{{"op":"{op}","req_id":"{}","success":true}}"#,
            message.req_id
        ),
    );
}

fn handshake(h: &mut Harness) {
    let socket = h.socket("/v5/private").unwrap();
    h.event(Event::WsOpened { socket });
    ack(h, "auth");
    ack(h, "subscribe");
}

/// Opens the private socket and completes Bybit's own auth ACK: managed sockets
/// deliver nothing on an unopened socket, and Bybit's session starts at that ACK.
fn authenticate(h: &mut Harness) {
    let socket = h.socket("/v5/private").unwrap();
    h.event(Event::WsOpened { socket });
    h.message(
        "/v5/private",
        r#"{"success":true,"ret_msg":"","op":"auth","conn_id":"cejreaspqfh3sjdnldmg-p"}"#,
    );
}

fn hyro_snapshot(h: &mut Harness) {
    h.respond("/v5/order/realtime", 200, EMPTY);
    h.respond("/v5/position/list", 200, POSITIONS);
    h.respond("/v5/account/wallet-balance", 200, WALLET);
}

#[test]
fn inverse_native_quantity_and_coin_position_units() {
    let mut h = startup(Variant::Inverse);
    assert!(h.paths().iter().all(|path| !path.contains("settleCoin")));
    h.respond("/v5/order/realtime", 200, ORDER);
    h.respond("/v5/position/list", 200, INVERSE);
    h.respond("/v5/account/wallet-balance", 200, WALLET);
    let orders = h.engine.store().orders();
    let parent = orders.iter().find(|o| o.id == "inverse-order").unwrap();
    assert_eq!(parent.amount, 1000.0);
    assert_eq!(parent.filled, 250.0);
    assert_eq!(parent.remaining, 0.015);
    assert_eq!(parent.extra.as_ref().unwrap().remaining_native, Some(750.0));
    assert_eq!(
        orders
            .iter()
            .find(|o| o.id.ends_with("__stop_loss"))
            .unwrap()
            .remaining,
        0.01875
    );
    let position = &h.engine.store().positions()[0];
    assert_eq!(position.contracts, 0.02);
    assert_eq!(position.notional, 1000.0);
    assert_eq!(position.unrealized_pnl, 0.002);
    // AGT-391: published PnL is the same quote value the balance sums; the coin stays native.
    assert_eq!(h.engine.store().public_unrealized_pnl(0), Some(100.0));
    assert_eq!(
        h.engine.store().position_output_extras(0).unwrap()[1],
        Some(0.002)
    );
    assert_eq!(h.engine.store().balance().upnl, 100.0);
    assert_eq!(h.engine.store().balance().total, 1000.0);
}

#[test]
fn inverse_public_pnl_follows_mark_without_changing_native_pnl() {
    let mut h = startup(Variant::Inverse);
    h.respond("/v5/order/realtime", 200, ORDER);
    h.respond("/v5/position/list", 200, INVERSE);
    h.respond("/v5/account/wallet-balance", 200, WALLET);
    let mut tickers = h.engine.store().tickers().to_vec();
    let ticker = tickers.iter_mut().find(|t| t.symbol == "BTCUSD").unwrap();
    ticker.mark = 60_000.0;
    ticker.last = 90_000.0;
    h.engine.store_mut().set_tickers(tickers);
    for (native, quote) in [(0.002, 120.0), (-0.002, -120.0), (0.0, 0.0)] {
        h.engine
            .store_mut()
            .update_positions(|p| p.unrealized_pnl = native);
        let store = h.engine.store();
        assert_eq!(store.public_unrealized_pnl(0), Some(quote));
        assert_eq!(store.public_positions()[0].unrealized_pnl, quote);
        assert_eq!(store.positions()[0].unrealized_pnl, native);
        assert_eq!(store.position_output_extras(0).unwrap()[1], Some(native));
    }
}

#[test]
fn spot_has_no_position_reads_or_derivative_private_rows() {
    let mut h = startup(Variant::Spot);
    assert!(!h.has_request("/v5/position/list"));
    assert!(h.paths().iter().all(|path| !path.contains("settleCoin")));
    h.respond("/v5/order/realtime", 200, EMPTY);
    h.respond("/v5/account/wallet-balance", 200, WALLET);
    assert!(h.engine.store().loaded().positions);
    assert_eq!(h.engine.store().balance().upnl, 0.0);
    assert_eq!(h.engine.store().balance().total, 1100.0);
    let socket = h.socket("/v5/private").unwrap();
    h.event(Event::WsOpened { socket });
    h.message("/v5/private", r#"{"op":"auth","success":true}"#);
    assert!(
        h.sent_on("/v5/private")
            .iter()
            .any(|text| text.contains("order.spot") && !text.contains("position"))
    );
    h.message("/v5/private",r#"{"topic":"order","data":[{"category":"linear","symbol":"BTCUSDT","orderId":"foreign","side":"Buy","orderType":"Limit","orderStatus":"New","price":"50000","qty":"1"}]}"#);
    assert!(h.engine.store().orders().is_empty());
}

#[test]
fn hyro_requires_correlated_acks_then_atomic_reconciliation() {
    let mut h = startup(Variant::Hyrotrader);
    assert!(!h.has_request("/v5/account/info"));
    assert!(!h.has_request("/v5/account/fee-rate"));
    assert!(!h.has_request("/v5/order/realtime"));
    let socket = h.socket("/v5/private").unwrap();
    h.event(Event::WsOpened { socket });
    h.message(
        "/v5/private",
        r#"{"op":"auth","success":true,"req_id":"old-session"}"#,
    );
    assert!(!h.has_request("/v5/order/realtime"));
    ack(&mut h, "auth");
    assert!(!h.has_request("/v5/order/realtime"));
    ack(&mut h, "subscribe");
    h.respond("/v5/order/realtime", 200, EMPTY);
    h.respond("/v5/position/list", 200, POSITIONS);
    assert!(!h.engine.store().loaded().positions);
    assert!(!h.engine.store().loaded().orders);
    h.respond("/v5/account/wallet-balance", 200, WALLET);
    assert!(h.engine.store().loaded().positions);
    assert!(h.engine.store().loaded().orders);
    assert_eq!(h.engine.store().balance().total, 1000.0);
}

#[test]
fn hyro_stream_during_snapshot_requires_fresh_snapshot() {
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    h.message("/v5/private", r#"{"topic":"position","data":[]}"#);
    hyro_snapshot(&mut h);
    assert!(!h.engine.store().loaded().positions);
    assert!(h.has_request("/v5/position/list"));
    hyro_snapshot(&mut h);
    assert!(h.engine.store().loaded().positions);
}

/// Captured live on 2026-12-23 (TEAL-972), ids, symbol, amounts and times replaced: HyroTrader lists a
/// position's own stop with `tpslMode`, and pushes every change of it without.
#[test]
fn hyro_live_push_keeps_a_whole_position_stop_whole() {
    const LISTED: &str = r#"{"retCode":0,"retMsg":"OK","result":{"category":"linear","list":[{"activePrice":"","avgPrice":"","createType":"CreateByStopLoss","createdTime":"1700000071566","cumExecFee":"0","cumExecQty":"0","feeRateBps":0,"leavesQty":"2","liquidityType":"None","ocoGroupId":"","orderId":"whole","orderLinkId":"","orderStatus":"Untriggered","orderType":"Market","positionIdx":0,"price":"","qty":"2","reduceOnly":true,"rejectReason":"EC_NoError","side":"Sell","statusReason":"","stopLoss":"","stopOrderType":"StopLoss","symbol":"BTCUSDT","takeProfit":"","timeInForce":"GTC","tpslMode":"Full","trailingActive":false,"trailingPeakPrice":"","trailingStop":"","triggerBy":"MarkPrice","triggerPrice":"60000","updatedTime":"1700000071566"}],"nextPageCursor":""}}"#;
    // After a partial close: the same stop at the position's new size.
    const PUSHED: &str = r#"{"topic":"order","data":[{"activePrice":"","avgPrice":"","createdTime":"1700000071566","cumExecFee":"0","cumExecQty":"0","feeRateBps":0,"leavesQty":"1.5","liquidityType":"None","ocoGroupId":"","orderId":"whole","orderLinkId":"","orderStatus":"Untriggered","orderType":"Market","positionIdx":0,"price":"","qty":"1.5","reduceOnly":true,"rejectReason":"EC_NoError","side":"Sell","statusReason":"","stopOrderType":"StopLoss","symbol":"BTCUSDT","timeInForce":"GTC","trailingActive":false,"trailingPeakPrice":"","trailingStop":"","triggerBy":"MarkPrice","triggerPrice":"60000","updatedTime":"1700000076759"}]}"#;
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    h.respond("/v5/order/realtime", 200, LISTED);
    h.respond("/v5/position/list", 200, POSITIONS);
    h.respond("/v5/account/wallet-balance", 200, WALLET);
    let amount = |h: &Harness, id: &str| h.engine.store().order(id).unwrap().amount;
    assert_eq!(amount(&h, "whole"), 0.0, "listed");
    h.message("/v5/private", PUSHED);
    assert_eq!(amount(&h, "whole"), 0.0, "pushed");
    // First seen live: a new whole stop, and a sized one beside it.
    h.message("/v5/private", &PUSHED.replace("\"whole\"", "\"new\""));
    assert_eq!(amount(&h, "new"), 0.0);
    let sized = PUSHED
        .replace("\"whole\"", "\"sized\"")
        .replace("\"StopLoss\"", "\"PartialStopLoss\"");
    h.message("/v5/private", &sized);
    assert_eq!(amount(&h, "sized"), 1.5);
}

#[test]
fn hyro_malformed_snapshot_never_becomes_empty_authority() {
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    hyro_snapshot(&mut h);
    h.advance(5000.0);
    h.respond(
        "/v5/order/realtime",
        200,
        r#"{"retCode":0,"retMsg":"OK","result":{}}"#,
    );
    assert_eq!(h.engine.store().positions().len(), 1);
    assert_eq!(h.engine.store().balance().total, 1000.0);
    assert!(!h.closed.is_empty());
}

#[test]
fn hyro_handshake_timeout_reconnects_and_refuses_hedging() {
    let mut h = startup(Variant::Hyrotrader);
    let socket = h.socket("/v5/private").unwrap();
    h.event(Event::WsOpened { socket });
    h.advance(10000.0);
    assert!(h.closed.contains(&socket));
    h.command(Command::SetPositionMode {
        command: 99,
        hedged: true,
        symbol: None,
    });
    assert!(h.result(99).unwrap().is_err());
}

#[test]
fn hyro_stale_session_replies_cannot_commit_after_reconnect() {
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    let old_orders = h.take("/v5/order/realtime");
    let old_positions = h.take("/v5/position/list");
    let old_wallet = h.take("/v5/account/wallet-balance");
    let socket = h.socket("/v5/private").unwrap();
    h.event(Event::WsClosed { socket, code: 1006 });
    h.advance(501.0);
    handshake(&mut h);
    h.reply(old_orders.id, 200, EMPTY);
    h.reply(old_positions.id, 200, POSITIONS);
    h.reply(old_wallet.id, 200, WALLET);
    assert!(!h.engine.store().loaded().positions);
    assert!(!h.engine.store().loaded().balance);
    hyro_snapshot(&mut h);
    assert!(h.engine.store().loaded().balance);
}

#[test]
fn hyro_missing_index_is_oneway_and_bad_numbers_preserve_last_good_snapshot() {
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    h.respond("/v5/order/realtime", 200, EMPTY);
    h.respond(
        "/v5/position/list",
        200,
        &POSITIONS.replace("\"positionIdx\":0,", ""),
    );
    h.respond("/v5/account/wallet-balance", 200, WALLET);
    assert_eq!(h.engine.store().positions()[0].id, "BTCUSDT");
    h.advance(5000.0);
    h.respond("/v5/order/realtime", 200, EMPTY);
    h.respond(
        "/v5/position/list",
        200,
        &POSITIONS.replace("\"leverage\":\"10\"", "\"leverage\":\"NaN\""),
    );
    assert_eq!(h.engine.store().positions()[0].leverage, 10.0);
    assert!(!h.closed.is_empty());
}

#[test]
fn hyro_bad_order_quantity_does_not_replace_last_good_orders() {
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    let good = ORDER.replace("BTCUSD", "BTCUSDT");
    h.respond("/v5/order/realtime", 200, &good);
    h.respond("/v5/position/list", 200, POSITIONS);
    h.respond("/v5/account/wallet-balance", 200, WALLET);
    assert!(h.engine.store().order("inverse-order").is_some());
    h.advance(5000.0);
    h.respond(
        "/v5/order/realtime",
        200,
        &good.replace("\"qty\":\"1000\"", "\"qty\":\"oops\""),
    );
    assert_eq!(
        h.engine.store().order("inverse-order").unwrap().amount,
        1000.0
    );
    assert!(!h.closed.is_empty());
}

#[test]
fn hyro_bad_order_event_preserves_orders_and_reconnects() {
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    hyro_snapshot(&mut h);
    h.message("/v5/private",r#"{"topic":"order","data":[{"symbol":"BTCUSDT","orderId":"bad","side":"Buy","orderType":"Limit","orderStatus":"New","price":"50000","qty":"NaN"}]}"#);
    assert!(h.engine.store().orders().is_empty());
    assert!(!h.closed.is_empty());
}

#[test]
fn inverse_remaining_uses_eight_decimals_and_retains_native_without_price() {
    let mut h = startup(Variant::Inverse);
    let orders = ORDER
        .replace("\"qty\":\"1000\"", "\"qty\":\"200\"")
        .replace("\"leavesQty\":\"750\"", "\"leavesQty\":\"200\"")
        .replace("\"price\":\"50000\"", "\"price\":\"90500\"");
    h.respond("/v5/order/realtime", 200, &orders);
    assert_eq!(
        h.engine.store().order("inverse-order").unwrap().remaining,
        0.00220994
    );
    let socket = h.socket("/v5/private").unwrap();
    h.event(Event::WsOpened { socket });
    h.message("/v5/private", r#"{"topic":"order.inverse","data":[{"category":"inverse","symbol":"BTCUSD","orderId":"no-price","side":"Buy","orderType":"Market","orderStatus":"New","price":"0","qty":"200","leavesQty":"200"}]}"#);
    assert_eq!(h.engine.store().order("no-price").unwrap().remaining, 200.0);
}

#[test]
fn spot_documented_tpsl_order_uses_direction_for_protective_kind() {
    let mut h = startup(Variant::Spot);
    let socket = h.socket("/v5/private").unwrap();
    h.event(Event::WsOpened { socket });
    h.message("/v5/private",r#"{"topic":"order.spot","data":[{"category":"spot","symbol":"BTCUSDT","orderId":"spot-sl","side":"Sell","orderType":"Market","stopOrderType":"tpslOrder","orderStatus":"Untriggered","price":"0","triggerPrice":"70000","triggerDirection":2,"qty":"1","leavesQty":"1"},{"category":"spot","symbol":"BTCUSDT","orderId":"spot-terminal","side":"Buy","orderType":"Limit","orderStatus":"PartiallyFilledCanceled","price":"50000","qty":"1","cumExecQty":"0.5","leavesQty":"0.5"}]}"#);
    assert_eq!(
        h.engine.store().order("spot-sl").unwrap().kind,
        safe_cex_engine::model::OrderType::StopLoss
    );
    assert_eq!(
        h.engine.store().order("spot-terminal").unwrap().status,
        safe_cex_engine::model::OrderStatus::Canceled
    );
}

fn emitted_fills(h: &mut Harness) -> Vec<(f64, f64)> {
    let Some(frame) = h.engine.take_frame(h.now) else {
        return Vec::new();
    };
    let Some((_, payload)) = safe_cex_engine::wire::sections(frame).find(|(kind, _)| *kind == 11)
    else {
        return Vec::new();
    };
    let count = u32::from_le_bytes(payload[..4].try_into().unwrap()) as usize;
    let offset = (4 + count * 12 + 7) & !7;
    (0..count)
        .map(|index| {
            let at = offset + index * 16;
            (
                f64::from_le_bytes(payload[at..at + 8].try_into().unwrap()),
                f64::from_le_bytes(payload[at + 8..at + 16].try_into().unwrap()),
            )
        })
        .collect()
}

fn hyro_fill_frame(status: &str, quantity: &str, value: &str) -> String {
    format!(
        r#"{{"topic":"order","data":[{{"category":"linear","symbol":"BTCUSDT","orderId":"delta-fill","side":"Buy","orderType":"Limit","orderStatus":"{status}","price":"120","qty":"1","cumExecQty":"{quantity}","cumExecValue":"{value}","avgPrice":"106","leavesQty":"0"}}]}}"#
    )
}

#[test]
fn hyro_order_fill_deltas_use_executed_value_and_ignore_duplicates() {
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    hyro_snapshot(&mut h);
    emitted_fills(&mut h);
    let partial = hyro_fill_frame("PartiallyFilled", "0.4", "40");
    h.message("/v5/private", &partial);
    assert_eq!(emitted_fills(&mut h), vec![(100.0, 0.4)]);
    h.message("/v5/private", &partial);
    assert!(emitted_fills(&mut h).is_empty());
    h.message("/v5/private", &hyro_fill_frame("Filled", "1", "106"));
    assert_eq!(emitted_fills(&mut h), vec![(110.0, 0.6)]);
    h.message("/v5/private", &partial);
    assert!(emitted_fills(&mut h).is_empty());
    assert_eq!(
        h.engine.store().order("delta-fill").unwrap().status,
        safe_cex_engine::model::OrderStatus::Closed
    );
    h.message("/v5/private",r#"{"topic":"execution","data":[{"category":"linear","symbol":"BTCUSDT","orderId":"delta-fill","side":"Buy","execQty":"1","execPrice":"106","execType":"Trade"}]}"#);
    assert!(emitted_fills(&mut h).is_empty());
}

#[test]
fn a_hyro_report_without_a_value_does_not_misprice_the_next_fill() {
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    hyro_snapshot(&mut h);
    emitted_fills(&mut h);
    // The frame's average is 106 throughout.
    h.message(
        "/v5/private",
        &hyro_fill_frame("PartiallyFilled", "0.4", "0"),
    );
    assert_eq!(emitted_fills(&mut h), vec![(106.0, 0.4)]);
    h.message("/v5/private", &hyro_fill_frame("Filled", "1", "106"));
    assert_eq!(emitted_fills(&mut h), vec![(0.0, 0.6)], "not the average");
}

#[test]
fn a_hyro_average_prices_only_an_orders_first_fill() {
    let without_value = |quantity: &str, average: &str| {
        hyro_fill_frame("PartiallyFilled", quantity, "0")
            .replace("\"cumExecValue\":\"0\",", "")
            .replace(
                "\"avgPrice\":\"106\"",
                &format!("\"avgPrice\":\"{average}\""),
            )
    };
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    hyro_snapshot(&mut h);
    emitted_fills(&mut h);
    for (quantity, average, fills) in [
        ("0.4", "100", vec![(100.0, 0.4)]),
        ("0.4", "100", vec![]),
        ("0.6", "101", vec![(0.0, 0.6 - 0.4)]),
        ("0.4", "100", vec![]),
    ] {
        h.message("/v5/private", &without_value(quantity, average));
        let emitted = emitted_fills(&mut h);
        assert_eq!(emitted.len(), fills.len(), "{quantity}");
        for (fill, expected) in emitted.iter().zip(&fills) {
            assert_eq!(fill.0, expected.0, "{quantity}");
            assert!((fill.1 - expected.1).abs() < 1e-12, "{quantity}");
        }
    }
}

#[test]
fn only_a_hyro_price_taken_from_the_average_is_held_to_the_limit() {
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    hyro_snapshot(&mut h);
    emitted_fills(&mut h);
    h.message(
        "/v5/private",
        &hyro_fill_frame("PartiallyFilled", "0.5", "50"),
    );
    assert_eq!(emitted_fills(&mut h), vec![(100.0, 0.5)]);
    // It bought at 130 before its limit was lowered to 120, and is reported after that.
    h.message("/v5/private", &hyro_fill_frame("Filled", "1", "115"));
    assert_eq!(emitted_fills(&mut h), vec![(130.0, 0.5)]);

    for (average, price) in [("120", 120.0), ("120.1", 120.0), ("121", 0.0)] {
        let mut h = startup(Variant::Hyrotrader);
        handshake(&mut h);
        hyro_snapshot(&mut h);
        emitted_fills(&mut h);
        let row = hyro_fill_frame("PartiallyFilled", "0.5", "0").replace(
            "\"avgPrice\":\"106\"",
            &format!("\"avgPrice\":\"{average}\""),
        );
        h.message("/v5/private", &row);
        assert_eq!(emitted_fills(&mut h), vec![(price, 0.5)], "{average}");
    }
}

#[test]
fn a_hyro_value_stated_later_makes_the_next_fill_exact() {
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    hyro_snapshot(&mut h);
    emitted_fills(&mut h);
    for (value, fills) in [("0", vec![(106.0, 0.4)]), ("40", vec![])] {
        let frame = hyro_fill_frame("PartiallyFilled", "0.4", value);
        h.message("/v5/private", &frame);
        assert_eq!(emitted_fills(&mut h), fills);
    }
    h.message("/v5/private", &hyro_fill_frame("Filled", "1", "106"));
    assert_eq!(emitted_fills(&mut h), vec![(110.0, 0.6)]);
}

#[test]
fn a_hyro_fill_priced_from_executed_value_has_no_binary_noise() {
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    hyro_snapshot(&mut h);
    emitted_fills(&mut h);
    // 361.9302 / 0.006 is 60321.700000000004 in binary.
    let frame = hyro_fill_frame("PartiallyFilled", "0.006", "361.9302");
    h.message("/v5/private", &frame);
    assert_eq!(emitted_fills(&mut h), vec![(60321.7, 0.006)]);
}

#[test]
fn a_hyro_fill_without_a_price_is_not_known_and_its_value_prices_the_next() {
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    hyro_snapshot(&mut h);
    emitted_fills(&mut h);
    let unpriced = hyro_fill_frame("PartiallyFilled", "0.4", "0")
        .replace("\"avgPrice\":\"106\"", "\"avgPrice\":\"0\"");
    h.message("/v5/private", &unpriced);
    // Not 120, which is only what the order asked for.
    assert_eq!(emitted_fills(&mut h), vec![(0.0, 0.4)]);
    let corrected = hyro_fill_frame("PartiallyFilled", "0.4", "40");
    h.message("/v5/private", &corrected);
    assert!(emitted_fills(&mut h).is_empty(), "announced once");
    h.message("/v5/private", &corrected);
    assert!(emitted_fills(&mut h).is_empty());
    h.message("/v5/private", &hyro_fill_frame("Filled", "1", "106"));
    assert_eq!(emitted_fills(&mut h), vec![(110.0, 0.6)]);
}

#[test]
fn hyro_reconnect_snapshot_seeds_prior_fills_without_reemitting() {
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    hyro_snapshot(&mut h);
    emitted_fills(&mut h);
    let socket = h.socket("/v5/private").unwrap();
    h.event(Event::WsClosed { socket, code: 1006 });
    h.advance(501.0);
    handshake(&mut h);
    h.respond("/v5/order/realtime",200,r#"{"retCode":0,"result":{"list":[{"symbol":"BTCUSDT","orderId":"delta-fill","side":"Buy","orderType":"Limit","orderStatus":"PartiallyFilled","price":"120","qty":"1","cumExecQty":"0.4","cumExecValue":"40","avgPrice":"100","leavesQty":"0.6"}],"nextPageCursor":""}}"#);
    h.respond("/v5/position/list", 200, POSITIONS);
    h.respond("/v5/account/wallet-balance", 200, WALLET);
    assert!(emitted_fills(&mut h).is_empty());
    h.message(
        "/v5/private",
        &hyro_fill_frame("PartiallyFilled", "0.4", "40"),
    );
    assert!(emitted_fills(&mut h).is_empty());
    h.message("/v5/private", &hyro_fill_frame("Filled", "1", "106"));
    assert_eq!(emitted_fills(&mut h), vec![(110.0, 0.6)]);
}

#[test]
fn hyro_regressing_fill_value_does_not_invent_a_fill() {
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    hyro_snapshot(&mut h);
    emitted_fills(&mut h);
    h.message(
        "/v5/private",
        &hyro_fill_frame("PartiallyFilled", "0.4", "40"),
    );
    emitted_fills(&mut h);
    h.message(
        "/v5/private",
        &hyro_fill_frame("PartiallyFilled", "0.5", "20"),
    );
    assert!(emitted_fills(&mut h).is_empty());
    assert!(!h.closed.is_empty());
    assert_eq!(h.engine.store().order("delta-fill").unwrap().filled, 0.4);
}

#[test]
fn cumulative_seed_hyro_negative_quote_retains_existing_regression_recovery() {
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    hyro_snapshot(&mut h);
    emitted_fills(&mut h);
    h.message(
        "/v5/private",
        &hyro_fill_frame("PartiallyFilled", "0.4", "40"),
    );
    assert_eq!(emitted_fills(&mut h), vec![(100.0, 0.4)]);
    h.message(
        "/v5/private",
        &hyro_fill_frame("PartiallyFilled", "0.5", "-1"),
    );
    assert!(emitted_fills(&mut h).is_empty());
    assert!(!h.closed.is_empty());
    assert_eq!(h.engine.store().order("delta-fill").unwrap().filled, 0.4);
}

#[test]
fn cumulative_seed_hyro_unavailable_average_does_not_invent_zero_quote() {
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    h.respond("/v5/order/realtime", 200, r#"{"retCode":0,"result":{"list":[{"symbol":"BTCUSDT","orderId":"delta-fill","side":"Buy","orderType":"Limit","orderStatus":"PartiallyFilled","price":"120","qty":"1","cumExecQty":"0.4","avgPrice":"0","leavesQty":"0.6"}],"nextPageCursor":""}}"#);
    h.respond("/v5/position/list", 200, POSITIONS);
    h.respond("/v5/account/wallet-balance", 200, WALLET);
    assert!(emitted_fills(&mut h).is_empty());
    h.message("/v5/private", &hyro_fill_frame("Filled", "1", "106"));
    assert_eq!(emitted_fills(&mut h), vec![(0.0, 0.6)]);
}

#[test]
fn hyro_periodic_snapshot_does_not_consume_delayed_fill() {
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    hyro_snapshot(&mut h);
    emitted_fills(&mut h);
    h.message("/v5/private", &hyro_fill_frame("New", "0", "0"));
    emitted_fills(&mut h);
    h.advance(5000.0);
    h.respond("/v5/order/realtime",200,r#"{"retCode":0,"result":{"list":[{"symbol":"BTCUSDT","orderId":"delta-fill","side":"Buy","orderType":"Limit","orderStatus":"PartiallyFilled","price":"120","qty":"1","cumExecQty":"0.4","cumExecValue":"40","avgPrice":"100","leavesQty":"0.6"}],"nextPageCursor":""}}"#);
    h.respond("/v5/position/list", 200, POSITIONS);
    h.respond("/v5/account/wallet-balance", 200, WALLET);
    h.message(
        "/v5/private",
        &hyro_fill_frame("PartiallyFilled", "0.4", "40"),
    );
    assert_eq!(emitted_fills(&mut h), vec![(100.0, 0.4)]);
}

#[test]
fn hyro_recovery_terminal_snapshot_seeds_fill_cursor() {
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    h.respond("/v5/order/realtime",200,r#"{"retCode":0,"result":{"list":[{"symbol":"BTCUSDT","orderId":"delta-fill","side":"Buy","orderType":"Limit","orderStatus":"Filled","price":"120","qty":"1","cumExecQty":"1","cumExecValue":"106","avgPrice":"106","leavesQty":"0"}],"nextPageCursor":""}}"#);
    h.respond("/v5/position/list", 200, POSITIONS);
    h.respond("/v5/account/wallet-balance", 200, WALLET);
    emitted_fills(&mut h);
    h.message("/v5/private", &hyro_fill_frame("Filled", "1", "106"));
    assert!(emitted_fills(&mut h).is_empty());
}

#[test]
fn hyro_periodic_absent_order_keeps_partial_fill_cursor() {
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    hyro_snapshot(&mut h);
    emitted_fills(&mut h);
    h.message(
        "/v5/private",
        &hyro_fill_frame("PartiallyFilled", "0.4", "40"),
    );
    assert_eq!(emitted_fills(&mut h), vec![(100.0, 0.4)]);
    h.advance(5000.0);
    hyro_snapshot(&mut h);
    emitted_fills(&mut h);
    h.message("/v5/private", &hyro_fill_frame("Filled", "1", "106"));
    assert_eq!(emitted_fills(&mut h), vec![(110.0, 0.6)]);
}

#[test]
fn request_parity_spot_reads_account_metadata_before_private_snapshots() {
    let mut h = Harness::started(options(Variant::Spot));
    let metadata = h.take("/v5/account/info");
    assert!(!metadata.url.contains("category="));
    assert!(!h.has_request("/v5/position/list"));
    assert!(!h.has_request("/v5/order/realtime"));
    h.reply(metadata.id, 200, support::ACCOUNT_INFO);
    h.respond("/v5/market/instruments-info", 200, support::INSTRUMENTS);
    h.respond("/v5/market/tickers", 200, support::TICKERS);
    assert!(h.has_request("/v5/order/realtime?category=spot"));
    assert!(h.has_request("/v5/account/wallet-balance?accountType=UNIFIED"));
    assert!(!h.has_request("/v5/position/list"));
}

#[test]
fn request_parity_hyro_position_pages_use_its_fifty_row_limit() {
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    let first = h.take("/v5/position/list");
    assert!(
        first
            .url
            .contains("category=linear&settleCoin=USDT&limit=50&cursor=")
    );
    h.reply(
        first.id,
        200,
        &POSITIONS.replace("\"nextPageCursor\":\"\"", "\"nextPageCursor\":\"next\""),
    );
    let next = h.take("/v5/position/list");
    assert!(next.url.contains("limit=50&cursor=next"));
    assert!(!h.has_request("/v5/account/info"));
}

// https://bybit-exchange.github.io/docs/v5/websocket/private/execution
#[test]
fn execution_id_dedupes_batches_repeated_frames_and_reconnects() {
    for variant in [
        Variant::Linear,
        Variant::Demo,
        Variant::Inverse,
        Variant::Spot,
    ] {
        let mut h = startup(variant);
        authenticate(&mut h);
        emitted_fills(&mut h);
        let category = if variant.is_inverse() {
            "inverse"
        } else if variant.is_spot() {
            "spot"
        } else {
            "linear"
        };
        let symbol = if variant.is_inverse() {
            "BTCUSD"
        } else {
            "BTCUSDT"
        };
        let row = |id: &str| {
            format!(
                r#"{{"category":"{category}","symbol":"{symbol}","orderId":"execution-order","execId":"{id}","side":"Buy","execQty":"2","execPrice":"50000","execType":"Trade"}}"#
            )
        };
        let packet = format!(
            r#"{{"topic":"execution","data":[{},{},{}]}}"#,
            row("exec-a"),
            row("exec-a"),
            row("exec-b")
        );
        h.message("/v5/private", &packet);
        assert_eq!(
            emitted_fills(&mut h),
            vec![(50000.0, 2.0), (50000.0, 2.0)],
            "{variant:?}: exec ID, not same price/qty/order, identifies fills"
        );
        h.message("/v5/private", &packet);
        assert!(
            emitted_fills(&mut h).is_empty(),
            "{variant:?}: replayed packet"
        );
        let old = h.socket("/v5/private").unwrap();
        h.event(Event::WsClosed {
            socket: old,
            code: 1006,
        });
        h.advance(2000.0);
        let new = h.socket("/v5/private").unwrap();
        assert_ne!(old, new);
        authenticate(&mut h);
        h.message("/v5/private", &packet);
        assert!(
            emitted_fills(&mut h).is_empty(),
            "{variant:?}: reconnect replay"
        );
        h.message(
            "/v5/private",
            &format!(r#"{{"topic":"execution","data":[{}]}}"#, row("exec-c")),
        );
        assert_eq!(emitted_fills(&mut h), vec![(50000.0, 2.0)]);
    }
}

#[test]
fn malformed_execution_does_not_consume_identity_and_missing_ids_stay_distinct() {
    let mut h = startup(Variant::Linear);
    authenticate(&mut h);
    emitted_fills(&mut h);
    let row = r#"{"topic":"execution","data":[{"category":"linear","symbol":"BTCUSDT","orderId":"execution-order","execId":"corrected","side":"Buy","execQty":"2","execPrice":"50000","execType":"Trade"}]}"#;
    for (from, to) in [
        ("50000", "0"),
        ("50000", "NaN"),
        ("50000", "inf"),
        (r#""execQty":"2""#, r#""execQty":"NaN""#),
        (r#""side":"Buy""#, r#""side":"unknown""#),
        (r#""execType":"Trade""#, r#""execType":"Funding""#),
    ] {
        h.message("/v5/private", &row.replace(from, to));
        assert!(emitted_fills(&mut h).is_empty());
    }
    h.message("/v5/private", row);
    assert_eq!(emitted_fills(&mut h), vec![(50000.0, 2.0)]);
    h.message("/v5/private", row);
    assert!(emitted_fills(&mut h).is_empty());
    let idless = row.replace(r#""execId":"corrected","#, "");
    h.message("/v5/private", &idless);
    h.message("/v5/private", &idless);
    assert_eq!(
        emitted_fills(&mut h),
        vec![(50000.0, 2.0), (50000.0, 2.0)],
        "missing execution IDs cannot safely use economic fields as identity"
    );
}

// AGT-83: equal partial executions of one order must stay distinguishable from a replay.
#[test]
fn execution_id_is_the_fill_identity_and_the_order_id_is_kept() {
    for variant in [
        Variant::Linear,
        Variant::Demo,
        Variant::Inverse,
        Variant::Spot,
    ] {
        let mut h = startup(variant);
        authenticate(&mut h);
        emitted_fills(&mut h);
        let (category, symbol) = if variant.is_inverse() {
            ("inverse", "BTCUSD")
        } else if variant.is_spot() {
            ("spot", "BTCUSDT")
        } else {
            ("linear", "BTCUSDT")
        };
        let row = |exec: &str| {
            format!(
                r#"{{"category":"{category}","symbol":"{symbol}","orderId":"order-1",{exec}"side":"Buy","execQty":"2","execPrice":"50000","execType":"Trade"}}"#
            )
        };
        let packet = format!(
            r#"{{"topic":"execution","data":[{},{},{}]}}"#,
            row(r#""execId":"exec-a","#),
            row(r#""execId":"exec-b","#),
            row(r#""execId":"","#)
        );
        h.message("/v5/private", &packet);
        let frame = h.engine.take_frame(h.now).unwrap();
        let fills = safe_cex_engine::wire::fills(frame).unwrap();
        let identities: Vec<_> = fills
            .iter()
            .map(|fill| (fill.id.as_deref(), fill.order_id.as_str(), fill.amount))
            .collect();
        // The frame writes the order id where `Fill.id` is None (`fill_output::event_id`).
        assert_eq!(
            identities,
            vec![
                (Some("exec-a"), "order-1", 2.0),
                (Some("exec-b"), "order-1", 2.0),
                (Some("order-1"), "order-1", 2.0),
            ],
            "{variant:?}"
        );
    }
}

#[test]
fn deduplicated_execution_retains_native_order_identity_in_fill_frame() {
    let mut h = startup(Variant::Inverse);
    authenticate(&mut h);
    emitted_fills(&mut h);
    let row = r#"{"topic":"execution.inverse","data":[{"category":"inverse","symbol":"BTCUSD","orderId":"native-order-id","orderLinkId":"client-link-id","execId":"execution-id","side":"Sell","execQty":"750","execPrice":"50000","execType":"Trade"}]}"#;
    h.message("/v5/private", row);
    h.message("/v5/private", row);
    let frame = h.engine.take_frame(h.now).unwrap();
    let fills = safe_cex_engine::wire::sections(frame)
        .find(|(kind, _)| *kind == 11)
        .unwrap()
        .1;
    let word = |payload: &[u8], at: usize| {
        u32::from_le_bytes(payload[at..at + 4].try_into().unwrap()) as usize
    };
    assert_eq!(word(fills, 0), 1);
    let id = word(fills, 4);
    let strings = safe_cex_engine::wire::sections(frame)
        .find(|(kind, _)| *kind == 1)
        .unwrap()
        .1;
    let base = 4 + (word(strings, 0) + 1) * 4;
    let start = base + word(strings, 4 + id * 4);
    let end = base + word(strings, 8 + id * 4);
    assert_eq!(&strings[start..end], b"native-order-id");
    let number = |at| f64::from_le_bytes(fills[at..at + 8].try_into().unwrap());
    assert_eq!(
        (number(16), number(24)),
        (50000.0, 750.0),
        "inverse fills stay in native contract units"
    );
}

#[test]
fn hyro_transient_periodic_read_failure_keeps_the_ready_stream_and_last_good_state() {
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    hyro_snapshot(&mut h);
    let socket = h.socket("/v5/private").unwrap();
    for failure in [
        "upstream timeout",
        r#"{"retCode":10016,"retMsg":"Server error"}"#,
    ] {
        h.advance(5000.0);
        h.respond("/v5/order/realtime", 502, failure);
        h.respond("/v5/position/list", 200, POSITIONS);
        h.respond("/v5/account/wallet-balance", 200, WALLET);
        assert!(
            !h.closed.contains(&socket),
            "a transient poll failure tore down the stream"
        );
        assert_eq!(h.socket("/v5/private"), Some(socket));
        assert_eq!(h.engine.store().positions().len(), 1);
        assert_eq!(h.engine.store().balance().total, 1000.0);
    }
    // The next tick repairs.
    h.advance(5000.0);
    hyro_snapshot(&mut h);
    assert!(!h.closed.contains(&socket));
    assert!(h.engine.store().loaded().orders);
}

#[test]
fn hyro_initial_snapshot_transport_failure_still_recovers_the_session() {
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    h.respond("/v5/order/realtime", 502, "upstream timeout");
    assert!(!h.closed.is_empty());
}

#[test]
fn hyro_reads_orphaned_by_a_transient_failure_cannot_fill_the_next_snapshot() {
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    let private = h.socket("/v5/private").unwrap();
    hyro_snapshot(&mut h);
    h.advance(5000.0);
    let old_orders = h.take("/v5/order/realtime");
    let old_positions = h.take("/v5/position/list");
    h.respond("/v5/account/wallet-balance", 502, "upstream timeout");
    h.message(
        "/v5/private",
        r#"{"topic":"position","data":[{"symbol":"BTCUSDT","positionIdx":0,"side":"Buy","size":"3","avgPrice":"50000","markPrice":"51000","positionValue":"153000","leverage":"10","unrealisedPnl":"300","curRealisedPnl":"0","positionIM":"30"}]}"#,
    );
    assert_eq!(h.engine.store().positions()[0].contracts, 3.0);
    h.advance(5000.0);
    h.reply(old_orders.id, 200, EMPTY);
    h.reply(old_positions.id, 200, POSITIONS);
    h.respond("/v5/account/wallet-balance", 200, WALLET);
    assert_eq!(
        h.engine.store().positions()[0].contracts,
        3.0,
        "a read issued before the stream event overwrote it"
    );
    assert!(!h.closed.contains(&private));
}

#[test]
fn hyro_streamed_venue_refusal_is_transient_but_repeated_failures_reconnect() {
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    let private = h.socket("/v5/private").unwrap();
    hyro_snapshot(&mut h);
    let refusal =
        r#"{"retCode":10006,"retMsg":"Too many visits!","result":{},"retExtInfo":{},"time":1}"#;
    for _ in 0..3 {
        h.advance(5000.0);
        // "Connect": the private pong keeps the healthy stream alive.
        h.message(
            "/v5/private",
            r#"{"req_id":"","op":"pong","args":["1675418560633"],"conn_id":"cfcb4ocsvfriu23r3er0-1b"}"#,
        );
        h.respond("/v5/order/realtime", 200, refusal);
        assert!(
            !h.closed.contains(&private),
            "a venue refusal tore down the stream"
        );
        h.requests.clear();
    }
    h.advance(5000.0);
    h.respond("/v5/order/realtime", 200, refusal);
    assert!(
        h.closed.contains(&private),
        "persistent failures must recover the session"
    );
}

/// Every closed socket is a public one the supervisor dropped for idling (code 4000):
/// the harness feeds no public traffic, so those closes are expected.
fn only_public_idle_closes(h: &Harness) {
    for closed in &h.closed {
        let url = &h.sockets.iter().find(|(s, _)| s == closed).unwrap().1;
        assert!(url.contains("/v5/public"), "unexpected close of {url}");
    }
    let closes = h
        .logs
        .iter()
        .filter(|m| m.contains("Bybit socket closed"))
        .count();
    let idle = h
        .logs
        .iter()
        .filter(|m| m.contains("Bybit socket closed (idle timeout)"))
        .count();
    assert_eq!(
        closes, idle,
        "a close other than the idle timeout: {:?}",
        h.logs
    );
}

#[test]
fn hyro_steady_stream_frames_never_turn_reconciliation_into_a_reconnect_loop() {
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    hyro_snapshot(&mut h);
    let socket = h.socket("/v5/private").unwrap();
    let richer = WALLET.replace("\"totalEquity\":\"1100\"", "\"totalEquity\":\"1600\"");
    // Every periodic read is overtaken by a live position frame.
    for _ in 0..6 {
        h.advance(5000.0);
        while h.has_request("/v5/order/realtime") {
            h.message("/v5/private", r#"{"topic":"position","data":[]}"#);
            h.respond("/v5/order/realtime", 200, EMPTY);
            h.respond("/v5/position/list", 200, POSITIONS);
            h.respond("/v5/account/wallet-balance", 200, &richer);
        }
    }
    // The harness feeds no public traffic, so only the private stream is in question.
    assert!(
        !h.closed.contains(&socket),
        "steady frames forced a reconnect"
    );
    only_public_idle_closes(&h);
    assert_eq!(h.socket("/v5/private"), Some(socket));
    assert!(
        h.engine.store().balance().total > 1000.0,
        "the unfenced wallet still refreshed"
    );
}

#[test]
fn hyro_steady_frames_during_initial_recovery_still_become_ready_without_reconnecting() {
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    // Three reads in a row are overtaken; the third is admitted.
    for _ in 0..3 {
        h.message("/v5/private", r#"{"topic":"position","data":[]}"#);
        hyro_snapshot(&mut h);
    }
    assert!(
        h.closed.is_empty(),
        "steady frames during recovery forced a reconnect"
    );
    assert!(h.engine.store().loaded().positions && h.engine.store().loaded().orders);
    assert!(
        h.logs
            .iter()
            .any(|m| m.contains("kept moving during reconciliation"))
    );
}

#[test]
fn hyro_overtaken_but_successful_reads_reset_the_transient_streak() {
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    hyro_snapshot(&mut h);
    let private = h.socket("/v5/private").unwrap();
    let refusal =
        r#"{"retCode":10006,"retMsg":"Too many visits!","result":{},"retExtInfo":{},"time":1}"#;
    for _ in 0..5 {
        h.advance(5000.0);
        h.respond("/v5/order/realtime", 200, refusal);
        h.requests.clear();
        // Successful reads overtaken by frames are admitted and clear the streak.
        h.advance(5000.0);
        for _ in 0..3 {
            h.message("/v5/private", r#"{"topic":"position","data":[]}"#);
            hyro_snapshot(&mut h);
        }
        h.requests.clear();
    }
    assert!(
        !h.closed.contains(&private),
        "spaced-out transient blips accumulated into a reconnect"
    );
    only_public_idle_closes(&h);
}

#[test]
fn capability_profile_spot_does_not_advertise_income() {
    assert_no_income_capability(Variant::Spot);
}

#[test]
fn capability_profile_hyro_does_not_advertise_income() {
    assert_no_income_capability(Variant::Hyrotrader);
}

fn assert_no_income_capability(variant: Variant) {
    let mut h = Harness::started(options(variant));
    assert!(!h.engine.capabilities().income_history, "{variant:?}");
    h.requests.clear();
    h.command(Command::Query {
        command: 971,
        query: safe_cex_engine::Query::Income {
            symbol: None,
            kind: None,
            from_ms: None,
            to_ms: None,
            limit: Some(1),
        },
    });
    assert!(h.requests.is_empty(), "refusing variant issued no HTTP");
    assert_eq!(
        h.result(971).unwrap().as_ref().unwrap_err(),
        "This Bybit variant does not support income history"
    );
}

#[test]
fn capability_profile_linear_inverse_demo_keep_income_advertised() {
    for variant in [Variant::Linear, Variant::Inverse, Variant::Demo] {
        let h = Harness::started(options(variant));
        assert!(h.engine.capabilities().income_history, "{variant:?}");
    }
}

/// fe7lgm (#1971): a read the engine refused to admit never reached Hyro, so
/// local owner-cap pressure cannot spend the transient streak and tear down
/// a healthy private session; only venue and transport transients count.
#[test]
fn hyro_local_admission_refusals_never_spend_the_transient_streak() {
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    let private = h.socket("/v5/private").unwrap();
    hyro_snapshot(&mut h);
    h.advance(1.0);
    // Park caller candle reads (20 s windows) until admission refuses.
    for command in 2_000..2_300 {
        h.command(Command::FetchCandles {
            command,
            symbol: "BTCUSDT".into(),
            interval: safe_cex_engine::model::Interval::M1,
            limit: Some(2),
            from_ms: None,
            to_ms: None,
        });
    }
    h.requests.clear();
    for tick in 0..4 {
        h.advance(5000.0);
        h.message(
            "/v5/private",
            r#"{"req_id":"","op":"pong","args":["1675418560633"],"conn_id":"cfcb4ocsvfriu23r3er0-1b"}"#,
        );
        assert!(
            !h.has_request("/v5/order/realtime"),
            "tick {tick}: the snapshot read was refused locally"
        );
        assert!(
            !h.closed.contains(&private),
            "tick {tick}: a local refusal tore down the stream"
        );
    }
}

/// Candle reads refused for owner capacity after parking 300 more.
fn capacity_refusals(h: &mut Harness) -> usize {
    for command in 3_000..3_300 {
        h.command(Command::FetchCandles {
            command,
            symbol: "BTCUSDT".into(),
            interval: safe_cex_engine::model::Interval::M1,
            limit: Some(2),
            from_ms: None,
            to_ms: None,
        });
    }
    h.done
        .iter()
        .filter(|(command, result)| {
            (3_000..3_300).contains(command)
                && result
                    .as_ref()
                    .is_err_and(|error| error.contains("request queue is full"))
        })
        .count()
}

/// dazzy3 on #1971: dropping a snapshot finishes its roots, and must retire
/// their in-flight page legs too. A lingering leg holds an owner-capacity slot
/// until its own window expires.
#[test]
fn a_dropped_snapshot_releases_its_in_flight_page_legs() {
    let dropped_mid_page = {
        let mut h = startup(Variant::Hyrotrader);
        handshake(&mut h);
        hyro_snapshot(&mut h);
        h.advance(5000.0);
        // The orders read fails in transport; the positions page is still out.
        h.respond("/v5/order/realtime", 502, "upstream timeout");
        assert!(
            h.has_request("/v5/position/list"),
            "a positions page is in flight"
        );
        capacity_refusals(&mut h)
    };
    let dropped_after_page = {
        let mut h = startup(Variant::Hyrotrader);
        handshake(&mut h);
        hyro_snapshot(&mut h);
        h.advance(5000.0);
        h.respond("/v5/position/list", 200, POSITIONS);
        h.respond("/v5/order/realtime", 502, "upstream timeout");
        capacity_refusals(&mut h)
    };
    assert!(dropped_after_page > 0, "the probe reaches owner capacity");
    assert_eq!(
        dropped_mid_page, dropped_after_page,
        "the dropped positions page leg must not hold capacity"
    );
}

// https://bybit-exchange.github.io/docs/v5/order/open-order
/// A fresh engine against a spot account that already rests a limit, a
/// conditional and a TP/SL order shows all three across pages, and keeps them
/// through the private feed and the reconcile polls.
#[test]
fn spot_restart_shows_resting_orders_across_pages_and_polls() {
    let mut h = startup(Variant::Spot);
    let first = h.take("/v5/order/realtime");
    assert!(
        first.url.contains("category=spot&limit=50&cursor="),
        "{}",
        first.url
    );
    let (limit, rest) = SPOT_OPEN_ORDERS.split_once("},{").unwrap();
    let paged = format!(r#"{limit}}}],"nextPageCursor":"page-2"}}}}"#);
    h.reply(first.id, 200, &paged);
    let second = h.take("/v5/order/realtime");
    assert!(second.url.contains("cursor=page-2"), "{}", second.url);
    h.reply(
        second.id,
        200,
        &format!(r#"{{"retCode":0,"retMsg":"OK","result":{{"category":"spot","list":[{{{rest}"#),
    );
    h.respond("/v5/account/wallet-balance", 200, WALLET);
    authenticate(&mut h);
    for _ in 0..10 {
        let ids: Vec<_> = h
            .engine
            .store()
            .orders()
            .iter()
            .map(|o| o.id.clone())
            .collect();
        assert_eq!(
            ids,
            ["spot-limit", "spot-stop", "spot-tpsl"],
            "{:?}",
            h.paths()
        );
        h.advance(30_000.0);
        while h.has_request("/v5/order/realtime") {
            h.respond("/v5/order/realtime", 200, SPOT_OPEN_ORDERS);
        }
        while h.has_request("/v5/account/wallet-balance") {
            h.respond("/v5/account/wallet-balance", 200, WALLET);
        }
    }
    let store = h.engine.store();
    assert!(store.loaded().orders);
    assert_eq!(
        store.order("spot-limit").unwrap().kind,
        safe_cex_engine::model::OrderType::Limit
    );
    assert_eq!(
        store.order("spot-stop").unwrap().kind,
        safe_cex_engine::model::OrderType::Conditional
    );
    assert_eq!(
        store.order("spot-tpsl").unwrap().kind,
        safe_cex_engine::model::OrderType::StopLoss
    );
}

/// A reloaded page's frame-fed spot engine shows the worker's resting orders
/// from the worker's snapshot frame.
#[test]
fn spot_page_mirror_shows_the_sources_resting_orders() {
    let mut source = startup(Variant::Spot);
    source.respond("/v5/order/realtime", 200, SPOT_OPEN_ORDERS);
    source.respond("/v5/account/wallet-balance", 200, WALLET);
    let frame = source.engine.snapshot_frame(source.now).to_vec();
    let mut engine = support::engine(options(Variant::Spot));
    engine.set_frame_fed().unwrap();
    let mut page = Harness::started_engine(engine);
    if page.has_request("status=PreLaunch") {
        page.respond("status=PreLaunch", 200, EMPTY);
    }
    page.respond("/v5/market/instruments-info", 200, support::INSTRUMENTS);
    page.engine.apply_frame(page.now, &frame, true).unwrap();
    page.collect();
    let ids: Vec<_> = page
        .engine
        .store()
        .orders()
        .iter()
        .map(|o| o.id.clone())
        .collect();
    assert_eq!(ids, ["spot-limit", "spot-stop", "spot-tpsl"]);
    assert!(page.engine.store().loaded().orders);
}

const SPOT_OPEN_ORDERS: &str = r#"{"retCode":0,"retMsg":"OK","result":{"category":"spot","list":[{"orderId":"spot-limit","orderLinkId":"tealstreet-1","blockTradeId":"","symbol":"BTCUSDT","price":"60000","qty":"0.001","side":"Buy","isLeverage":"0","positionIdx":0,"orderStatus":"New","createType":"","cancelType":"UNKNOWN","rejectReason":"EC_NoError","avgPrice":"","leavesQty":"0.001","leavesValue":"60","cumExecQty":"0","cumExecValue":"0","cumExecFee":"0","timeInForce":"GTC","orderType":"Limit","stopOrderType":"","orderIv":"","marketUnit":"","triggerPrice":"0.00","takeProfit":"0.00","stopLoss":"0.00","tpslMode":"","ocoTriggerBy":"","tpLimitPrice":"","slLimitPrice":"","tpTriggerBy":"","slTriggerBy":"","triggerDirection":0,"triggerBy":"","lastPriceOnCreated":"","reduceOnly":false,"closeOnTrigger":false,"placeType":"","smpType":"None","smpGroup":0,"smpOrderId":"","createdTime":"1760880000000","updatedTime":"1760880000000"},{"orderId":"spot-stop","orderLinkId":"","blockTradeId":"","symbol":"BTCUSDT","price":"0","qty":"0.001","side":"Buy","isLeverage":"0","positionIdx":0,"orderStatus":"Untriggered","createType":"","cancelType":"UNKNOWN","rejectReason":"EC_NoError","avgPrice":"","leavesQty":"0.001","leavesValue":"0","cumExecQty":"0","cumExecValue":"0","cumExecFee":"0","timeInForce":"IOC","orderType":"Market","stopOrderType":"StopOrder","orderIv":"","marketUnit":"baseCoin","triggerPrice":"70000","takeProfit":"0.00","stopLoss":"0.00","tpslMode":"","ocoTriggerBy":"","tpLimitPrice":"","slLimitPrice":"","tpTriggerBy":"","slTriggerBy":"","triggerDirection":1,"triggerBy":"LastPrice","lastPriceOnCreated":"66666.6","reduceOnly":false,"closeOnTrigger":false,"placeType":"","smpType":"None","smpGroup":0,"smpOrderId":"","createdTime":"1760880000000","updatedTime":"1760880000000"},{"orderId":"spot-tpsl","orderLinkId":"","blockTradeId":"","symbol":"BTCUSDT","price":"0","qty":"0.001","side":"Sell","isLeverage":"0","positionIdx":0,"orderStatus":"Untriggered","createType":"","cancelType":"UNKNOWN","rejectReason":"EC_NoError","avgPrice":"","leavesQty":"0.001","leavesValue":"0","cumExecQty":"0","cumExecValue":"0","cumExecFee":"0","timeInForce":"IOC","orderType":"Market","stopOrderType":"tpslOrder","orderIv":"","marketUnit":"baseCoin","triggerPrice":"60000","takeProfit":"0.00","stopLoss":"0.00","tpslMode":"","ocoTriggerBy":"","tpLimitPrice":"","slLimitPrice":"","tpTriggerBy":"","slTriggerBy":"","triggerDirection":2,"triggerBy":"LastPrice","lastPriceOnCreated":"66666.6","reduceOnly":false,"closeOnTrigger":false,"placeType":"","smpType":"None","smpGroup":0,"smpOrderId":"","createdTime":"1760880000000","updatedTime":"1760880000000"}],"nextPageCursor":""}}"#;

#[test]
fn hyro_v1_flat_clear_without_side_or_leverage_removes_the_open_position() {
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    hyro_snapshot(&mut h);
    assert_eq!(h.engine.store().positions().len(), 1);
    h.message(
        "/v5/private",
        r#"{"topic":"position","data":[{"symbol":"BTCUSDT","size":"0"}]}"#,
    );
    assert!(
        h.engine
            .store()
            .positions()
            .iter()
            .all(|p| p.contracts == 0.)
    );
    assert!(!h.deactivated);
}

#[test]
fn hyro_v1_entry_price_alias_is_admitted_on_rest_and_private_ws() {
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    h.respond("/v5/order/realtime", 200, EMPTY);
    h.respond(
        "/v5/position/list",
        200,
        &POSITIONS.replace("avgPrice", "entryPrice"),
    );
    h.respond("/v5/account/wallet-balance", 200, WALLET);
    assert!(h.engine.store().loaded().positions);
    assert_eq!(h.engine.store().positions()[0].entry_price, 50000.);
    h.message("/v5/private", r#"{"topic":"position","data":[{"symbol":"BTCUSDT","side":"Buy","size":"2","entryPrice":"52000","markPrice":"53000","leverage":"10","unrealisedPnl":"2000"}]}"#);
    assert_eq!(h.engine.store().positions()[0].entry_price, 52000.);
    assert_eq!(h.engine.store().positions()[0].contracts, 2.);
    assert!(!h.deactivated);
}

#[test]
fn hyro_v1_flat_rest_snapshot_without_side_or_leverage_completes_startup() {
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    h.respond("/v5/order/realtime", 200, EMPTY);
    h.respond(
        "/v5/position/list",
        200,
        r#"{"retCode":0,"result":{"list":[{"symbol":"BTCUSDT","size":"0"}],"nextPageCursor":""}}"#,
    );
    h.respond("/v5/account/wallet-balance", 200, WALLET);
    assert!(h.engine.store().loaded().positions);
    assert!(
        h.engine
            .store()
            .positions()
            .iter()
            .all(|p| p.contracts == 0.)
    );
    assert!(!h.deactivated);
}

fn hyro_flat_rest_snapshot(h: &mut Harness, leverage: Option<&str>) {
    let mut row = serde_json::json!({"symbol":"BTCUSDT","size":"0"});
    if let Some(leverage) = leverage {
        row["leverage"] = serde_json::json!(leverage);
    }
    h.respond("/v5/order/realtime", 200, EMPTY);
    h.respond(
        "/v5/position/list",
        200,
        &serde_json::json!({"retCode":0,"result":{"list":[row],"nextPageCursor":""}}).to_string(),
    );
    h.respond("/v5/account/wallet-balance", 200, WALLET);
}

fn assert_hyro_same_leverage_is_local(h: &mut Harness, leverage: f64) {
    h.command(Command::SetLeverage {
        command: 98,
        symbol: "BTCUSDT".into(),
        leverage,
        side: None,
    });
    assert_eq!(
        h.requests
            .iter()
            .filter(|request| request.url.contains("/v5/position/set-leverage"))
            .count(),
        0,
        "a flat snapshot must not cause a redundant set-leverage write"
    );
    assert!(h.result(98).expect("local success").is_ok());
    assert_eq!(
        h.engine.store().setting("BTCUSDT").unwrap().leverage,
        leverage
    );
    assert!(h.engine.store().positions().is_empty());
    assert!(!h.deactivated);
}

#[test]
fn hyro_flat_rest_preserves_known_leverage_without_redundant_writes() {
    // Legacy hyrotrader.exchange.ts:170-175; bybit.exchange.ts:3457-3480.
    for leverage in [None, Some(""), Some("0"), Some("-2")] {
        let mut h = startup(Variant::Hyrotrader);
        handshake(&mut h);
        hyro_snapshot(&mut h);
        h.advance(5000.);
        hyro_flat_rest_snapshot(&mut h, leverage);
        assert_hyro_same_leverage_is_local(&mut h, 10.);
        h.advance(5000.);
        hyro_flat_rest_snapshot(&mut h, leverage);
        assert_hyro_same_leverage_is_local(&mut h, 10.);
    }
}

#[test]
fn hyro_flat_rest_without_prior_leverage_defaults_to_one_without_a_write() {
    for leverage in [None, Some(""), Some("0"), Some("-2")] {
        let mut h = startup(Variant::Hyrotrader);
        handshake(&mut h);
        hyro_flat_rest_snapshot(&mut h, leverage);
        assert_hyro_same_leverage_is_local(&mut h, 1.);
    }
}

#[test]
fn hyro_flat_rest_keeps_positive_leverage_and_writes_only_for_a_change() {
    for leverage in ["10", "7"] {
        let mut h = startup(Variant::Hyrotrader);
        handshake(&mut h);
        hyro_snapshot(&mut h);
        h.advance(5000.);
        hyro_flat_rest_snapshot(&mut h, Some(leverage));
        let expected = leverage.parse::<f64>().unwrap();
        assert_hyro_same_leverage_is_local(&mut h, expected);
        h.command(Command::SetLeverage {
            command: 99,
            symbol: "BTCUSDT".into(),
            leverage: expected + 1.,
            side: None,
        });
        assert_eq!(
            h.requests
                .iter()
                .filter(|request| request.url.contains("/v5/position/set-leverage"))
                .count(),
            1,
            "a real leverage change still sends exactly one write"
        );
    }
}

#[test]
fn hyro_v1_optional_position_fields_still_reject_supplied_nonfinite_numbers() {
    for row in [
        r#"{"symbol":"BTCUSDT","size":"0","leverage":"NaN"}"#,
        r#"{"symbol":"BTCUSDT","side":"Buy","size":"2","avgPrice":"50000","entryPrice":"NaN","markPrice":"53000","leverage":"10","unrealisedPnl":"2000"}"#,
    ] {
        let mut h = startup(Variant::Hyrotrader);
        handshake(&mut h);
        hyro_snapshot(&mut h);
        assert!(h.closed.is_empty());
        h.message(
            "/v5/private",
            &format!(r#"{{"topic":"position","data":[{row}]}}"#),
        );
        assert!(!h.closed.is_empty());
        assert_eq!(h.engine.store().positions()[0].contracts, 1.);
    }
}

#[test]
// TEALSTREET-NEXT-EC3: a stream outage was a Sentry error and a "network" badge.
fn hyro_explicit_handshake_refusal_is_the_accounts_key_rejection() {
    use safe_cex_engine::{Notice, log::Value};
    // Live Hyro (2026-12-01) answers a refused key with no code at all, echoing req_id:
    // {"conn_id":"…","op":"auth","req_id":"<sent>","ret_msg":"invalid api key","success":false};
    // REST says 10003 for the same key.
    for (code, ret_msg) in [
        (Some(serde_json::json!(10003)), ""),
        (Some(serde_json::json!("10003")), ""),
        (None, "invalid api key"),
        (None, "Invalid API key"),
    ] {
        let op = "auth";
        let mut h = startup(Variant::Hyrotrader);
        let socket = h.socket("/v5/private").unwrap();
        h.event(Event::WsOpened { socket });
        let sent: serde_json::Value = serde_json::from_str(
            h.sent_on("/v5/private")
                .iter()
                .rev()
                .find(|text| text.contains(&format!("\"op\":\"{op}\"")))
                .unwrap(),
        )
        .unwrap();
        h.message(
            "/v5/private",
            &{
                let mut frame = serde_json::json!({
                    "op":op, "req_id":sent["req_id"], "success":false, "ret_msg":ret_msg
                });
                if let Some(code) = &code {
                    frame["ret_code"] = code.clone();
                }
                frame
            }
            .to_string(),
        );
        let errors: Vec<_> = h
            .notices
            .iter()
            .filter_map(|notice| match notice {
                Notice::Event(event) if event.code == "auth.rejected" => Some(event),
                _ => None,
            })
            .collect();
        assert_eq!(errors.len(), 1, "one original refusal event");
        assert!(
            !h.notices.iter().any(|notice| matches!(notice,
                Notice::Event(event) if event.code == "stream.unavailable")),
            "a key refusal is not a stream outage"
        );
        assert!(
            errors[0]
                .message
                .contains("HyroTrader rejected your API key"),
            "{errors:?}"
        );
        assert!(
            errors[0].fields.iter().any(|(name, value)| *name == "kind"
                && matches!(value, Value::Str(text) if text == "authInvalid")),
            "an explicit handshake refusal must settle the admission: {errors:?}"
        );
        // The code is reported only when the frame carried it; none is invented.
        assert_eq!(
            errors[0]
                .fields
                .iter()
                .any(|(name, value)| *name == "venueCode"
                    && matches!(value, Value::Str(text) if text == "10003")),
            code.is_some()
        );
        assert!(!h.deactivated, "a refusal does not diagnose the key or IP");
        assert!(h.closed.contains(&socket));
        assert!(!h.has_request("/v5/order/realtime"));
        assert!(!h.engine.store().loaded().balance);
        assert!(!h.engine.store().loaded().orders);
        assert!(!h.engine.store().loaded().positions);
    }
}

#[test]
fn hyro_other_uncoded_auth_denials_stay_stream_failures() {
    use safe_cex_engine::Notice;
    // The text counts only with no code at all: a malformed or conflicting code is uncertain.
    for (ret_msg, codes) in [
        ("", serde_json::json!({})),
        ("request expired", serde_json::json!({})),
        ("invalid api key, retry later", serde_json::json!({})),
        (
            "invalid api key",
            serde_json::json!({"ret_code":"10003junk"}),
        ),
        (
            "invalid api key",
            serde_json::json!({"ret_code":10003,"retCode":10006}),
        ),
        ("invalid api key", serde_json::json!({"ret_code":10006})),
        // Review 6134965397: a present null code is a code, not its absence.
        ("invalid api key", serde_json::json!({"ret_code":null})),
        ("invalid api key", serde_json::json!({"retCode":null})),
        ("", serde_json::json!({"ret_code":10003,"retCode":null})),
        ("", serde_json::json!({"ret_code":null,"retCode":10003})),
    ] {
        let mut h = startup(Variant::Hyrotrader);
        let socket = h.socket("/v5/private").unwrap();
        h.event(Event::WsOpened { socket });
        let sent: serde_json::Value = serde_json::from_str(
            h.sent_on("/v5/private")
                .iter()
                .rev()
                .find(|text| text.contains("\"op\":\"auth\""))
                .unwrap(),
        )
        .unwrap();
        h.message(
            "/v5/private",
            &{
                let mut frame = serde_json::json!({
                    "op":"auth", "req_id":sent["req_id"], "success":false, "ret_msg":ret_msg
                });
                for (key, value) in codes.as_object().unwrap() {
                    frame[key] = value.clone();
                }
                frame
            }
            .to_string(),
        );
        assert!(
            h.notices.iter().any(|notice| matches!(notice,
                Notice::Event(event) if event.code == "stream.unavailable")),
            "{ret_msg:?} {codes}"
        );
        assert!(!h.notices.iter().any(|notice| matches!(notice,
            Notice::Event(event) if event.code == "auth.rejected")));
        assert!(!h.deactivated);
    }
}

#[test]
fn hyro_uncertain_or_foreign_handshake_frames_never_claim_typed_rejection() {
    use safe_cex_engine::Notice;
    for (success, foreign, op, code) in [
        (None, false, "auth", serde_json::json!(10003)),
        (
            Some(serde_json::Value::Null),
            false,
            "auth",
            serde_json::json!(10003),
        ),
        (
            Some(serde_json::json!(false)),
            true,
            "auth",
            serde_json::json!(10003),
        ),
        (
            Some(serde_json::json!(false)),
            false,
            "auth",
            serde_json::json!(10006),
        ),
        (
            Some(serde_json::json!(false)),
            false,
            "auth",
            serde_json::json!(10016),
        ),
        (
            Some(serde_json::json!(false)),
            false,
            "auth",
            serde_json::json!("10003junk"),
        ),
        (
            Some(serde_json::json!(false)),
            false,
            "subscribe",
            serde_json::json!(10003),
        ),
    ] {
        let mut h = startup(Variant::Hyrotrader);
        let socket = h.socket("/v5/private").unwrap();
        h.event(Event::WsOpened { socket });
        if op == "subscribe" {
            ack(&mut h, "auth");
        }
        let sent: serde_json::Value = serde_json::from_str(
            h.sent_on("/v5/private")
                .iter()
                .rev()
                .find(|text| text.contains(&format!("\"op\":\"{op}\"")))
                .unwrap(),
        )
        .unwrap();
        let mut frame = serde_json::json!({
            "op":op, "req_id":if foreign {serde_json::json!("retired-session")} else {sent["req_id"].clone()},
            "ret_code":code
        });
        if let Some(success) = success {
            frame["success"] = success;
        }
        h.message("/v5/private", &frame.to_string());
        assert!(h.notices.iter().all(|notice| match notice {
            Notice::Event(event) if event.code == "stream.unavailable" =>
                event.fields.iter().all(|(name, _)| *name != "kind"),
            Notice::Event(event) => event.code != "auth.rejected",
            _ => true,
        }));
        assert!(!h.deactivated);
        assert!(!h.has_request("/v5/order/realtime"));
        if foreign {
            assert!(!h.closed.contains(&socket));
        }
    }
}

/// Hyro's `/v5/order/realtime` row for an untriggered market stop, as the live
/// simulator returned it on 2026-11-28 (TEAL-21): `price` and `avgPrice` are
/// empty strings, and `triggerDirection`, `closeOnTrigger` and `cumExecValue`
/// are absent. Bybit sends `"0"` for the price.
const HYRO_UNTRIGGERED_STOP: &str = r#"{"activePrice":"","avgPrice":"","createType":"CreateByStopOrder","createdTime":"1795837720889","cumExecFee":"0","cumExecQty":"0","feeRateBps":0,"leavesQty":"0.001","liquidityType":"None","ocoGroupId":"","orderId":"62bcbd3f-8ec5-4d14-8b0a-764f255b5b47","orderLinkId":"probe-stop-1795837720543","orderStatus":"Untriggered","orderType":"Market","positionIdx":0,"price":"","qty":"0.001","reduceOnly":false,"rejectReason":"EC_NoError","side":"Buy","statusReason":"","stopLoss":"","stopOrderType":"Stop","symbol":"BTCUSDT","takeProfit":"","timeInForce":"GTC","tpslMode":"","trailingActive":false,"trailingPeakPrice":"","trailingStop":"","triggerBy":"LastPrice","triggerPrice":"65920","updatedTime":"1795837720889"}"#;

/// The position stop-loss Hyro holds after a StopLoss on an open long; it too
/// reports `"price":""`.
fn hyro_partial_stop_loss() -> String {
    HYRO_UNTRIGGERED_STOP
        .replace("62bcbd3f-8ec5-4d14-8b0a-764f255b5b47", "hyro-partial-sl")
        .replace("CreateByStopOrder", "CreateByPartialStopLoss")
        .replace(r#""reduceOnly":false"#, r#""reduceOnly":true"#)
        .replace(r#""side":"Buy""#, r#""side":"Sell""#)
        .replace(
            r#""stopOrderType":"Stop""#,
            r#""stopOrderType":"PartialStopLoss""#,
        )
        .replace(r#""tpslMode":"""#, r#""tpslMode":"Partial""#)
        .replace(r#""triggerPrice":"65920""#, r#""triggerPrice":"45000""#)
}

fn hyro_orders(rows: &[&str]) -> String {
    format!(
        r#"{{"retCode":0,"retMsg":"OK","result":{{"category":"linear","list":[{}],"nextPageCursor":""}}}}"#,
        rows.join(",")
    )
}

/// Before TEAL-21 the empty price made the whole snapshot "malformed": the
/// account looped reconnecting and refused every write, the stop's own cancel
/// and the position's close included.
#[test]
fn hyro_untriggered_stop_with_empty_price_loads_as_a_conditional_order() {
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    h.respond(
        "/v5/order/realtime",
        200,
        &hyro_orders(&[HYRO_UNTRIGGERED_STOP]),
    );
    h.respond("/v5/position/list", 200, POSITIONS);
    h.respond("/v5/account/wallet-balance", 200, WALLET);
    assert!(h.engine.store().loaded().orders, "{:?}", h.logs);
    assert!(
        h.closed.is_empty(),
        "the private session stays up: {:?}",
        h.logs
    );
    let stop = h
        .engine
        .store()
        .order("62bcbd3f-8ec5-4d14-8b0a-764f255b5b47")
        .expect("the stop is in the store");
    assert_eq!(stop.kind, safe_cex_engine::model::OrderType::Conditional);
    assert_eq!(stop.price, 65920.0);
    assert_eq!(stop.remaining, 0.001);
}

#[test]
fn hyro_partial_stop_loss_with_empty_price_loads_as_a_protective_stop() {
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    let row = hyro_partial_stop_loss();
    h.respond("/v5/order/realtime", 200, &hyro_orders(&[&row]));
    h.respond("/v5/position/list", 200, POSITIONS);
    h.respond("/v5/account/wallet-balance", 200, WALLET);
    assert!(
        h.closed.is_empty(),
        "the private session stays up: {:?}",
        h.logs
    );
    let stop = h
        .engine
        .store()
        .order("hyro-partial-sl")
        .expect("the stop-loss is in the store");
    assert_eq!(stop.kind, safe_cex_engine::model::OrderType::StopLoss);
    assert_eq!(stop.price, 45000.0);
}

#[test]
fn hyro_stop_with_empty_price_on_the_order_stream_is_kept() {
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    hyro_snapshot(&mut h);
    h.message(
        "/v5/private",
        &format!(r#"{{"topic":"order","data":[{HYRO_UNTRIGGERED_STOP}]}}"#),
    );
    assert!(
        h.closed.is_empty(),
        "the private session stays up: {:?}",
        h.logs
    );
    assert!(
        h.engine
            .store()
            .order("62bcbd3f-8ec5-4d14-8b0a-764f255b5b47")
            .is_some()
    );
}

/// Only an empty price is admitted: one that is present but not a number still
/// refuses the snapshot rather than inventing a price.
#[test]
fn hyro_garbage_order_price_still_refuses_the_snapshot() {
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    let row = HYRO_UNTRIGGERED_STOP.replace(r#""price":"""#, r#""price":"abc""#);
    h.respond("/v5/order/realtime", 200, &hyro_orders(&[&row]));
    h.respond("/v5/position/list", 200, POSITIONS);
    h.respond("/v5/account/wallet-balance", 200, WALLET);
    assert!(h.engine.store().orders().is_empty());
    assert!(!h.closed.is_empty());
}

/// A live stop-limit executes at its own price, so an empty one is refused
/// even beside a positive trigger: the trigger would stand in for the limit
/// and an edit would drop it (CodeRabbit on #3838).
#[test]
fn hyro_live_stop_limit_with_empty_price_refuses_the_snapshot() {
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    let row = HYRO_UNTRIGGERED_STOP.replace(r#""orderType":"Market""#, r#""orderType":"Limit""#);
    h.respond("/v5/order/realtime", 200, &hyro_orders(&[&row]));
    h.respond("/v5/position/list", 200, POSITIONS);
    h.respond("/v5/account/wallet-balance", 200, WALLET);
    assert!(h.engine.store().orders().is_empty());
    assert!(!h.closed.is_empty());
}

/// An empty price is admitted only beside a positive trigger. A zero-priced
/// stop would be "restored" as `stopLoss:"0"` by a refused protective edit,
/// clearing the position's protection (TEAL-21 review).
#[test]
fn hyro_stop_with_empty_price_and_zero_trigger_refuses_the_snapshot() {
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    let row =
        hyro_partial_stop_loss().replace(r#""triggerPrice":"45000""#, r#""triggerPrice":"0""#);
    h.respond("/v5/order/realtime", 200, &hyro_orders(&[&row]));
    h.respond("/v5/position/list", 200, POSITIONS);
    h.respond("/v5/account/wallet-balance", 200, WALLET);
    assert!(h.engine.store().orders().is_empty());
    assert!(!h.closed.is_empty());
}

/// A zero trigger is refused even when the price is a literal "0".
#[test]
fn hyro_stop_priced_at_zero_refuses_the_snapshot() {
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    let row = hyro_partial_stop_loss()
        .replace(r#""price":"""#, r#""price":"0""#)
        .replace(r#""triggerPrice":"45000""#, r#""triggerPrice":"0""#);
    h.respond("/v5/order/realtime", 200, &hyro_orders(&[&row]));
    h.respond("/v5/position/list", 200, POSITIONS);
    h.respond("/v5/account/wallet-balance", 200, WALLET);
    assert!(h.engine.store().orders().is_empty());
    assert!(!h.closed.is_empty());
}

#[test]
fn hyro_stop_with_empty_price_and_zero_trigger_on_the_stream_is_refused() {
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    hyro_snapshot(&mut h);
    let row = HYRO_UNTRIGGERED_STOP.replace(r#""triggerPrice":"65920""#, r#""triggerPrice":"0""#);
    h.message(
        "/v5/private",
        &format!(r#"{{"topic":"order","data":[{row}]}}"#),
    );
    assert!(h.engine.store().orders().is_empty());
    assert!(!h.closed.is_empty());
}

/// A terminal row loads in the snapshot, and on the stream it ends the live
/// stop seeded first under the same id (review of #3838: a handler that drops
/// the row must fail here, so the stream leg never starts from an empty store).
fn assert_hyro_terminal_stop_applied(row: &str) -> f64 {
    const ID: &str = "62bcbd3f-8ec5-4d14-8b0a-764f255b5b47";
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    h.respond("/v5/order/realtime", 200, &hyro_orders(&[row]));
    h.respond("/v5/position/list", 200, POSITIONS);
    h.respond("/v5/account/wallet-balance", 200, WALLET);
    assert!(h.engine.store().loaded().orders, "{:?}", h.logs);
    assert!(
        h.closed.is_empty(),
        "the private session stays up: {:?}",
        h.logs
    );

    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    hyro_snapshot(&mut h);
    h.message(
        "/v5/private",
        &format!(r#"{{"topic":"order","data":[{HYRO_UNTRIGGERED_STOP}]}}"#),
    );
    let live = h.engine.store().order(ID).expect("the live stop is seeded");
    assert_eq!(live.status, safe_cex_engine::model::OrderStatus::Open);
    h.message(
        "/v5/private",
        &format!(r#"{{"topic":"order","data":[{row}]}}"#),
    );
    assert!(
        h.closed.is_empty(),
        "the private session stays up: {:?}",
        h.logs
    );
    let ended = h.engine.store().order(ID).expect("the stop is still known");
    assert_eq!(ended.status, safe_cex_engine::model::OrderStatus::Canceled);
    assert!(ended.price.is_finite(), "{}", ended.price);
    ended.price
}

fn hyro_deactivated_stop() -> String {
    HYRO_UNTRIGGERED_STOP.replace(
        r#""orderStatus":"Untriggered""#,
        r#""orderStatus":"Deactivated""#,
    )
}

/// Terminal stop rows keep master's admission: a Deactivated stop priced "0"
/// with no trigger is applied, not treated as malformed (review of #3838: the
/// zero-price guard covers live orders only, or it freezes the account again).
#[test]
fn hyro_terminal_zero_priced_stop_row_is_still_applied() {
    assert_hyro_terminal_stop_applied(
        &hyro_deactivated_stop()
            .replace(r#""price":"""#, r#""price":"0""#)
            .replace(r#""triggerPrice":"65920""#, r#""triggerPrice":"""#),
    );
}

/// A Hyro-shaped terminal stop (price "" and trigger "0") is applied, never
/// treated as malformed: only live rows need a positive trigger, and freezing
/// the account over a finished order is the bug TEAL-21 fixed (review of #3838).
#[test]
fn hyro_terminal_stop_with_empty_price_and_zero_trigger_is_applied() {
    // Trigger "0" is a present wire price, so the finished row maps at zero;
    // only an absent price keeps the stored one.
    let ended = assert_hyro_terminal_stop_applied(
        &hyro_deactivated_stop().replace(r#""triggerPrice":"65920""#, r#""triggerPrice":"0""#),
    );
    assert_eq!(ended, 0.0);
}

/// With price and trigger both empty there is no number to map, and the NaN
/// price used to refuse the mapped order: a finished row froze the account
/// again (CodeRabbit on #3838).
#[test]
fn hyro_terminal_stop_with_empty_price_and_empty_trigger_is_applied() {
    // The seeded live stop's price survives: nothing on the row replaces it
    // (CodeRabbit on #3838: a finite check alone accepts a lost price as 0).
    let ended = assert_hyro_terminal_stop_applied(
        &hyro_deactivated_stop().replace(r#""triggerPrice":"65920""#, r#""triggerPrice":"""#),
    );
    assert_eq!(ended, 65920.0);
}

/// Triggered and PendingCancel rows are not resting orders (the engine maps
/// them to Closed and Canceled), so an empty price and trigger there must not
/// map to NaN and close the session; the row handler leaves the stored stop,
/// and its price, as they were (delta review B on #3838).
#[test]
fn hyro_triggered_and_pending_cancel_stops_with_no_price_keep_the_session() {
    const ID: &str = "62bcbd3f-8ec5-4d14-8b0a-764f255b5b47";
    for status in ["Triggered", "PendingCancel"] {
        let row = HYRO_UNTRIGGERED_STOP
            .replace(
                r#""orderStatus":"Untriggered""#,
                &format!(r#""orderStatus":"{status}""#),
            )
            .replace(r#""triggerPrice":"65920""#, r#""triggerPrice":"""#);
        let mut h = startup(Variant::Hyrotrader);
        handshake(&mut h);
        h.respond("/v5/order/realtime", 200, &hyro_orders(&[&row]));
        h.respond("/v5/position/list", 200, POSITIONS);
        h.respond("/v5/account/wallet-balance", 200, WALLET);
        assert!(h.engine.store().loaded().orders, "{status}: {:?}", h.logs);
        assert!(h.closed.is_empty(), "{status}: {:?}", h.logs);

        let mut h = startup(Variant::Hyrotrader);
        handshake(&mut h);
        hyro_snapshot(&mut h);
        h.message(
            "/v5/private",
            &format!(r#"{{"topic":"order","data":[{HYRO_UNTRIGGERED_STOP}]}}"#),
        );
        h.message(
            "/v5/private",
            &format!(r#"{{"topic":"order","data":[{row}]}}"#),
        );
        assert!(h.closed.is_empty(), "{status}: {:?}", h.logs);
        let stop = h.engine.store().order(ID).expect("the stop is still known");
        assert_eq!(stop.price, 65920.0, "{status}");
    }
}

/// The no-price fallback is Hyro's alone: Bybit sends "0", so a Bybit row
/// with an empty price is rejected as before, finished or not (CodeRabbit on
/// #3838).
#[test]
fn bybit_finished_order_with_empty_price_is_still_rejected() {
    let row = r#"{"symbol":"BTCUSDT","orderId":"empty-price","side":"Buy","orderType":"Limit","orderStatus":"Filled","price":"","qty":"1","leavesQty":"0","cumExecQty":"1"}"#;
    let mut h = startup(Variant::Linear);
    authenticate(&mut h);
    h.respond("/v5/order/realtime", 200, &hyro_orders(&[row]));
    assert!(h.engine.store().order("empty-price").is_none());
    h.message(
        "/v5/private",
        &format!(r#"{{"topic":"order","data":[{row}]}}"#),
    );
    assert!(h.engine.store().order("empty-price").is_none());
}

/// A live stop priced "0" with trigger "0" passes the row gate (its price is
/// present) and must be refused by the stream's mapped-order guard: it would
/// be restored as `stopLoss:"0"` (review of #3838; pins `valid_hyro_mapped`
/// on the `order` topic).
#[test]
fn hyro_live_stop_priced_at_zero_on_the_stream_is_refused() {
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    hyro_snapshot(&mut h);
    let row = HYRO_UNTRIGGERED_STOP
        .replace(r#""price":"""#, r#""price":"0""#)
        .replace(r#""triggerPrice":"65920""#, r#""triggerPrice":"0""#);
    h.message(
        "/v5/private",
        &format!(r#"{{"topic":"order","data":[{row}]}}"#),
    );
    assert!(h.engine.store().orders().is_empty());
    assert!(!h.closed.is_empty());
}

/// Hyro's signed snapshot reads omit Bybit's broker `X-Referer`, which its
/// CORS allowlist refuses in a browser (TEAL-22); Bybit's keep it.
#[test]
fn hyro_signed_reads_carry_no_broker_referer() {
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    let orders = h.take("/v5/order/realtime");
    assert!(Harness::header(&orders, "X-BAPI-SIGN").is_some());
    assert_eq!(Harness::header(&orders, "X-Referer"), None);

    let mut h = startup(Variant::Linear);
    authenticate(&mut h);
    let orders = h.take("/v5/order/realtime");
    assert_eq!(
        Harness::header(&orders, "X-Referer").as_deref(),
        Some("Tealstreet")
    );
}

#[test]
fn hyro_balance_keeps_the_venue_pnl_across_marks() {
    // Hyro snapshots replace rows without mark anchors, so marks must not revalue them.
    let mut h = startup(Variant::Hyrotrader);
    handshake(&mut h);
    hyro_snapshot(&mut h);
    assert!(h.engine.store().loaded().positions);
    let row = r#"{"symbol":"BTCUSDT","positionIdx":0,"side":"Buy","size":"1","avgPrice":"50000","markPrice":"51000","positionValue":"51000","leverage":"10","unrealisedPnl":"100","curRealisedPnl":"0","positionIM":"10"}"#;
    h.message(
        "/v5/private",
        &format!(r#"{{"topic":"position","data":[{row}]}}"#),
    );
    h.advance(5_000.0);
    let read = POSITIONS
        .replace(r#""markPrice":"51000""#, r#""markPrice":"52000""#)
        .replace(r#""unrealisedPnl":"100""#, r#""unrealisedPnl":"200""#);
    h.respond("/v5/order/realtime", 200, EMPTY);
    h.respond("/v5/position/list", 200, &read);
    h.respond("/v5/account/wallet-balance", 200, WALLET);
    assert_eq!(h.engine.store().positions()[0].unrealized_pnl, 200.0);
    h.now += 100.0;
    let public = h.socket("/v5/public/linear").unwrap();
    h.event(Event::WsOpened { socket: public });
    h.message(
        "/v5/public/linear",
        r#"{"topic":"tickers.BTCUSDT","type":"snapshot","data":{"symbol":"BTCUSDT","markPrice":"52001"}}"#,
    );
    assert_eq!(
        h.engine.store().ticker("BTCUSDT").map(|t| t.mark),
        Some(52001.0)
    );
    let balance = h.engine.store().balance();
    assert_eq!((balance.upnl, balance.total), (200.0, 900.0));
}

#[test]
fn an_inverse_re_read_at_a_new_mark_leaves_the_wallet_total_alone() {
    let mut h = startup(Variant::Inverse);
    let wallet = WALLET.replace(r#""coin":[]"#, r#""totalPerpUPL":"100","coin":[]"#);
    h.respond("/v5/order/realtime", 200, EMPTY);
    h.respond("/v5/position/list", 200, INVERSE);
    h.respond("/v5/account/wallet-balance", 200, &wallet);
    assert_eq!(h.engine.store().balance().total, 1000.0);
    // Same 1000 native contracts; only the mark (and so the display quantity) moved.
    let public = h.socket("/v5/public/inverse").unwrap();
    h.event(Event::WsOpened { socket: public });
    h.message(
        "/v5/public/inverse",
        r#"{"topic":"tickers.BTCUSD","type":"snapshot","data":{"symbol":"BTCUSD","markPrice":"55000"}}"#,
    );
    assert_eq!(
        h.engine.store().ticker("BTCUSD").map(|t| t.mark),
        Some(55000.0)
    );
    h.advance(5_000.0);
    while h.has_request("/v5/position/list") {
        h.respond(
            "/v5/position/list",
            200,
            &INVERSE.replace(r#""markPrice":"50000""#, r#""markPrice":"55000""#),
        );
    }
    assert_eq!(h.engine.store().balance().total, 1000.0);
}

#[test]
fn spot_tokens_require_catalogue_membership_and_reject_foreign_order_rows() {
    use safe_cex_engine::wire::{section, sections};
    let refresh = |command, symbol: &str| Command::Venue {
        command,
        action: safe_cex_engine::VenueAction::RefreshOrdersWithToken {
            symbols: Some(vec![symbol.into()]),
            token: format!("01234567-89ab-4def-8123-456789abcdef-{command:012x}"),
        },
    };
    let valid = r#"{"retCode":0,"result":{"list":[{"symbol":"BTCUSDT","orderId":"known-spot","orderStatus":"New","orderType":"Limit","side":"Buy","price":"100","qty":"1"}]}}"#;
    for foreign in [
        ORDER.to_owned(),
        ORDER.replace(
            r#""symbol":"BTCUSD""#,
            r#""category":"spot","symbol":"BTCUSDT-27DEC26""#,
        ),
    ] {
        let mut h = startup(Variant::Spot);
        h.respond("/v5/order/realtime", 200, valid);
        assert!(h.engine.store().order("known-spot").is_some());

        h.command(refresh(90, "BTCUSD"));
        assert!(!h.has_request("/v5/order/realtime"));
        h.command(refresh(91, "BTCUSDT"));
        h.respond("/v5/order/realtime", 200, &foreign);
        assert!(h.engine.store().order("known-spot").is_some());
        assert!(
            !sections(h.engine.snapshot_frame(h.now))
                .any(|(kind, _)| kind == section::ORDERS_READ_TOKEN)
        );
    }

    let mut h = startup(Variant::Spot);
    h.respond("/v5/order/realtime", 200, valid);
    h.command(refresh(92, "BTCUSDT"));
    let escaped = valid.replace("BTCUSDT", r"BTC\u0055SDT");
    h.respond("/v5/order/realtime", 200, &escaped);
    assert!(
        sections(h.engine.snapshot_frame(h.now))
            .any(|(kind, _)| kind == section::ORDERS_READ_TOKEN)
    );
}

#[test]
fn unlisted_explicit_spot_row_withholds_proof_without_blocking_listed_orders() {
    use safe_cex_engine::wire::{section, sections};
    let mut h = startup(Variant::Spot);
    h.respond("/v5/order/realtime", 200, EMPTY);
    h.command(Command::Venue {
        command: 92,
        action: safe_cex_engine::VenueAction::RefreshOrdersWithToken {
            symbols: None,
            token: "01234567-89ab-4def-8123-456789abcdef-000000000092".into(),
        },
    });
    h.respond(
        "/v5/order/realtime",
        200,
        r#"{"retCode":0,"result":{"category":"spot","list":[
          {"symbol":"BTCUSDT","orderId":"known-spot","orderStatus":"New","orderType":"Limit","side":"Buy","price":"100","qty":"1"},
          {"category":"spot","symbol":"NEWUSDT","orderId":"new-spot","orderStatus":"New","orderType":"Limit","side":"Buy","price":"100","qty":"1"}
        ]}}"#,
    );
    assert!(h.engine.store().order("known-spot").is_some());
    assert!(
        !sections(h.engine.snapshot_frame(h.now))
            .any(|(kind, _)| kind == section::ORDERS_READ_TOKEN)
    );
}

fn spot_wallet(account: &str, coins: &str) -> String {
    format!(
        r#"{{"retCode":0,"retMsg":"OK","result":{{"list":[{{"accountType":"UNIFIED","totalEquity":"2000","totalWalletBalance":"2000",{account},"coin":[{coins}]}}]}}}}"#
    )
}
fn spot_push(account: &str, coins: &str) -> String {
    format!(
        r#"{{"topic":"wallet","creationTime":1,"data":[{{"accountType":"UNIFIED","totalEquity":"2000","totalWalletBalance":"2000",{account},"coin":[{coins}]}}]}}"#
    )
}
/// A published coin's (total, used, free).
fn spot_coin(h: &Harness, currency: &str) -> Option<(f64, f64, f64)> {
    let rows = h.engine.store().currency_balances()?;
    let row = rows.iter().find(|row| row.currency == currency)?;
    Some((row.balance.total, row.balance.used, row.balance.free))
}
const NO_MARGIN: &str = r#""totalInitialMargin":"0","totalAvailableBalance":"1900""#;
const MARGIN_USED: &str = r#""totalInitialMargin":"500","totalAvailableBalance":"300""#;
const USDT: &str = r#"{"coin":"USDT","equity":"1000","usdValue":"1000","walletBalance":"1000","totalPositionIM":"0","totalOrderIM":"0","locked":"200","bonus":"0"}"#;
const BTC: &str = r#"{"coin":"BTC","equity":"0.5","usdValue":"1000","walletBalance":"0.5","totalPositionIM":"0","totalOrderIM":"0","locked":"0.125","bonus":"0"}"#;

#[test]
fn spot_publishes_each_coin_less_what_resting_orders_lock() {
    let mut h = startup(Variant::Spot);
    authenticate(&mut h);
    assert_eq!(h.engine.store().currency_balances(), None, "not read yet");
    let coins = format!("{USDT},{BTC}");
    h.respond(
        "/v5/account/wallet-balance",
        200,
        &spot_wallet(NO_MARGIN, &coins),
    );
    assert_eq!(spot_coin(&h, "USDT"), Some((1000., 200., 800.)));
    assert_eq!(spot_coin(&h, "BTC"), Some((0.5, 0.125, 0.375)));
    // A resting buy locks more; the push names only the coin that changed.
    let locked = USDT.replace(r#""locked":"200""#, r#""locked":"700""#);
    h.message("/v5/private", &spot_push(NO_MARGIN, &locked));
    assert_eq!(spot_coin(&h, "USDT"), Some((1000., 700., 300.)));
    assert_eq!(spot_coin(&h, "BTC"), Some((0.5, 0.125, 0.375)));
    // A coin sold out is a known zero.
    let sold = BTC.replace(r#""walletBalance":"0.5""#, r#""walletBalance":"0""#);
    let sold = sold.replace(r#""locked":"0.125""#, r#""locked":"0""#);
    h.message("/v5/private", &spot_push(NO_MARGIN, &sold));
    assert_eq!(spot_coin(&h, "BTC"), Some((0., 0., 0.)));
}

#[test]
fn a_spot_push_before_the_first_wallet_read_publishes_no_partial_list() {
    let mut h = startup(Variant::Spot);
    authenticate(&mut h);
    let overtaken = h.take("/v5/account/wallet-balance");
    h.message("/v5/private", &spot_push(NO_MARGIN, USDT));
    assert_eq!(h.engine.store().currency_balances(), None);
    h.reply(overtaken.id, 200, &spot_wallet(NO_MARGIN, USDT));
    assert_eq!(h.engine.store().currency_balances(), None);
    // The read is asked for again at once, not at the next safety reconcile.
    let coins = format!("{USDT},{BTC}");
    h.respond(
        "/v5/account/wallet-balance",
        200,
        &spot_wallet(NO_MARGIN, &coins),
    );
    assert_eq!(spot_coin(&h, "BTC"), Some((0.5, 0.125, 0.375)));
}

#[test]
fn a_spot_figure_bybit_did_not_send_is_unknown_and_never_zero() {
    for (account, coin) in [
        (NO_MARGIN, USDT.replace(r#""locked":"200","#, "")),
        (
            NO_MARGIN,
            USDT.replace(r#""locked":"200""#, r#""locked":"""#),
        ),
        (NO_MARGIN, USDT.replace(r#""walletBalance":"1000","#, "")),
        // Margin is in use, or may be, and the account's available balance is not known.
        (r#""totalInitialMargin":"500""#, USDT.into()),
        (
            r#""totalInitialMargin":"","totalAvailableBalance":"""#,
            USDT.into(),
        ),
        (MARGIN_USED, USDT.replace(r#""usdValue":"1000","#, "")),
    ] {
        let mut h = startup(Variant::Spot);
        authenticate(&mut h);
        let coins = format!("{coin},{BTC}");
        h.respond(
            "/v5/account/wallet-balance",
            200,
            &spot_wallet(account, &coins),
        );
        let (_, used, free) = spot_coin(&h, "USDT").expect("a held coin stays listed");
        assert!(free.is_nan() && used.is_nan(), "{account} {coin}");
    }
}

#[test]
fn spot_free_is_held_to_the_margin_available_while_positions_use_it() {
    let mut h = startup(Variant::Spot);
    authenticate(&mut h);
    let other = BTC.replace(
        r#""bonus":"0""#,
        r#""bonus":"0","marginCollateral":true,"collateralSwitch":false"#,
    );
    let coins = format!("{USDT},{other}");
    h.respond(
        "/v5/account/wallet-balance",
        200,
        &spot_wallet(MARGIN_USED, &coins),
    );
    assert_eq!(spot_coin(&h, "USDT"), Some((1000., 700., 300.)));
    assert_eq!(
        spot_coin(&h, "BTC"),
        Some((0.5, 0.125, 0.375)),
        "backs no margin"
    );
    // A push for one coin moves the account's available balance for the rest too.
    h.message(
        "/v5/private",
        &spot_push(
            r#""totalInitialMargin":"600","totalAvailableBalance":"100""#,
            &other,
        ),
    );
    assert_eq!(spot_coin(&h, "USDT"), Some((1000., 900., 100.)));
}

#[test]
fn isolated_spot_free_leaves_out_margin_and_bonus() {
    let info = support::ACCOUNT_INFO.replace("REGULAR_MARGIN", "ISOLATED_MARGIN");
    let mut h = startup_as(Variant::Spot, &info);
    authenticate(&mut h);
    let coin = USDT
        .replace(r#""totalPositionIM":"0""#, r#""totalPositionIM":"100""#)
        .replace(r#""totalOrderIM":"0""#, r#""totalOrderIM":"50""#)
        .replace(r#""bonus":"0""#, r#""bonus":"10""#);
    let blank = r#""totalInitialMargin":"","totalAvailableBalance":"""#;
    while h.has_request("/v5/account/wallet-balance") {
        h.respond(
            "/v5/account/wallet-balance",
            200,
            &spot_wallet(blank, &coin),
        );
    }
    assert_eq!(spot_coin(&h, "USDT"), Some((1000., 360., 640.)));
}

#[test]
fn a_derivatives_engine_lists_no_spot_coins() {
    let mut h = startup(Variant::Inverse);
    authenticate(&mut h);
    h.respond(
        "/v5/account/wallet-balance",
        200,
        &spot_wallet(NO_MARGIN, USDT),
    );
    assert!(h.engine.store().loaded().balance);
    assert_eq!(h.engine.store().currency_balances(), None);
}

/// TEAL-566: a sale over a size cap counts only coins read since the stream's gap.
#[test]
fn currency_balances_are_current_again_once_read_after_a_reconnect() {
    let mut h = startup(Variant::Spot);
    h.respond("/v5/order/realtime", 200, SPOT_OPEN_ORDERS);
    h.respond("/v5/account/wallet-balance", 200, WALLET);
    authenticate(&mut h);
    let private = h.socket("/v5/private").unwrap();
    safe_cex_engine::test_support::balances_are_read_again_after_a_reconnect(
        &mut h.engine,
        h.now,
        private,
        |r| r.url.contains("/v5/account/wallet-balance"),
        |sent| {
            let sent: serde_json::Value = serde_json::from_str(sent).ok()?;
            let op = sent["op"].as_str().filter(|op| *op != "ping")?;
            Some(format!(r#"{{"success":true,"ret_msg":"","op":"{op}"}}"#))
        },
        |r| {
            let url = &r.url;
            let body = if url.contains("/v5/account/wallet-balance") {
                WALLET
            } else if url.contains("/v5/order/realtime") {
                SPOT_OPEN_ORDERS
            } else {
                return None;
            };
            Some(body.into())
        },
    );
}
