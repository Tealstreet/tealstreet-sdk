mod support;

use safe_cex_engine::model::{OrderSide, OrderType};
use safe_cex_engine::{Command, Event, Method};
use support::*;

fn ready(hedged: bool, algos: &str) -> Harness {
    let mut h = Harness::new();
    h.open_private();
    h.reply(
        "margin-mode",
        r#"{"code":"0","data":{"marginMode":"cross"}}"#,
    );
    let mode = if hedged {
        "long_short_mode"
    } else {
        "net_mode"
    };
    h.reply(
        "position-mode",
        &format!(r#"{{"code":"0","data":{{"positionMode":"{mode}"}}}}"#),
    );
    let positions = if hedged {
        format!(
            "{},{}",
            POSITION.replace("\"net\"", "\"long\""),
            POSITION
                .replace("\"net\"", "\"short\"")
                .replace("395624", "395625")
        )
    } else {
        POSITION.into()
    };
    h.reply(
        "account/positions",
        &format!(r#"{{"code":"0","data":[{positions}]}}"#),
    );
    h.reply("balances", r#"{"code":"0","data":[{"currency":"USDT","balance":"1010","available":"1000","frozen":"10"}]}"#);
    h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
    h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
    h.reply("orders-algo-pending", algos);
    if h.pending
        .iter()
        .any(|r| r.url.contains("orders-algo-pending"))
    {
        let terminal = h.take("orders-algo-pending");
        assert!(terminal.url.contains("after=501"));
        h.respond(terminal, r#"{"code":"0","data":[]}"#);
    }
    assert_eq!(h.e.store().hedged(), hedged);
    h
}

fn trigger(id: &str, size: &str, side: &str, position_side: &str) -> String {
    format!(
        r#"{{"instId":"BTC-USDT","algoId":"{id}","orderType":"trigger","side":"{side}","size":"{size}","triggerPrice":"55000","orderPrice":"-1","triggerPriceType":"last","marginMode":"cross","positionSide":"{position_side}","reduceOnly":"true","state":"live"}}"#
    )
}

fn assert_whole_position(h: &Harness) {
    let order = h.e.store().order("501").expect("venue trigger is listed");
    assert_eq!(order.kind, OrderType::Conditional);
    assert_eq!(order.side, OrderSide::Sell);
    assert!(order.reduce_only);
    assert_eq!(
        order.amount, 0.0,
        "whole-position sentinel is not a contract amount"
    );
    assert_eq!(order.remaining, 0.0);
    assert_eq!(order.filled, 0.0);
    assert_eq!(order.close, Some(true));
    assert_eq!(order.extra.as_ref().unwrap().remaining_native, Some(-1.0));
    assert!(h.requests.iter().all(|(method, _)| *method == Method::Get));
}

#[test]
fn agt46_whole_position_trigger_snapshot_has_unspecified_quantity() {
    let row = trigger("501", "-1", "sell", "net");
    let h = ready(false, &format!(r#"{{"code":"0","data":[{row}]}}"#));
    assert!(h.e.store().positions()[0].contracts > 0.0);
    assert_whole_position(&h);
}

#[test]
fn agt46_whole_position_trigger_updates_do_not_copy_the_current_position_size() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    let row = trigger("501", "-1", "sell", "net");
    h.ws(&format!(
        r#"{{"arg":{{"channel":"orders-algo"}},"data":[{row}]}}"#
    ));
    assert_whole_position(&h);
    let resized = POSITION.replace("\"positions\":\"4\"", "\"positions\":\"9\"");
    h.ws(&format!(
        r#"{{"arg":{{"channel":"positions"}},"data":[{resized}]}}"#
    ));
    assert_eq!(h.e.store().positions()[0].contracts, 0.009);
    h.ws(&format!(
        r#"{{"arg":{{"channel":"orders-algo"}},"data":[{row}]}}"#
    ));
    assert_whole_position(&h);
}

#[test]
fn agt46_sized_trigger_keeps_its_positive_contract_quantity() {
    let row = trigger("501", "3", "sell", "net");
    let h = ready(false, &format!(r#"{{"code":"0","data":[{row}]}}"#));
    let order = h.e.store().order("501").unwrap();
    assert_eq!(order.kind, OrderType::Conditional);
    assert!(order.reduce_only);
    assert_eq!(order.amount, 0.003);
    assert_eq!(order.remaining, 0.003);
    assert_eq!(order.filled, 0.0);
    assert_eq!(order.close, None);
    assert_eq!(order.extra.as_ref().unwrap().remaining_native, Some(3.0));
}

#[test]
fn agt46_reduce_only_hedge_triggers_target_the_closing_position_side() {
    for (side, position_side, trigger_price) in [("sell", "long", 55000), ("buy", "short", 61000)] {
        for limit in [false, true] {
            let mut h = ready(true, r#"{"code":"0","data":[]}"#);
            assert_eq!(h.e.store().positions().len(), 2);
            let mut order = serde_json::json!({"symbol":"BTCUSDT","type":"conditional","side":side,"amount":1,"triggerPrice":trigger_price,"reduceOnly":true});
            if limit {
                order["price"] = serde_json::json!(trigger_price - 100);
            }
            h.handle(
                1.0,
                Event::Command(Command::PlaceOrders {
                    command: 7,
                    orders: serde_json::from_value(serde_json::json!([order])).unwrap(),
                }),
            );
            h.collect();
            assert!(h.failures.is_empty(), "{side}/{limit}: {:?}", h.failures);
            let request = h.take("order-algo");
            let body: serde_json::Value =
                serde_json::from_str(request.body.as_ref().unwrap()).unwrap();
            assert_eq!(body["side"], side);
            assert_eq!(body["positionSide"], position_side);
            assert_eq!(body["orderType"], "trigger");
            assert_eq!(body["reduceOnly"], "true");
            assert_eq!(body["triggerPrice"], trigger_price.to_string());
            assert_eq!(
                body["orderPrice"],
                if limit {
                    (trigger_price - 100).to_string()
                } else {
                    "-1".into()
                }
            );
            assert_eq!(body["size"], "1");
            h.respond(
                request,
                r#"{"code":"0","data":{"algoId":"601","code":"0"}}"#,
            );
            let mut row = body;
            row["algoId"] = serde_json::json!("601");
            row["state"] = serde_json::json!("live");
            h.ws(&serde_json::json!({"arg":{"channel":"orders-algo"},"data":[row]}).to_string());
            let stored =
                h.e.store()
                    .order("601")
                    .expect("accepted closing trigger is listed");
            assert_eq!(stored.kind, OrderType::Conditional);
            assert_eq!(stored.price, f64::from(trigger_price));
            assert_eq!(stored.amount, 0.001);
            assert_eq!(stored.close, None);
            assert!(stored.reduce_only);
            assert_eq!(
                stored.side,
                if side == "sell" {
                    OrderSide::Sell
                } else {
                    OrderSide::Buy
                }
            );
            assert!(h.failures.is_empty());
        }
    }
}

#[test]
fn conditional_attachment_sources_are_published_from_rest_and_websocket() {
    use safe_cex_engine::model::StopTriggerType::{LastPrice, MarkPrice};

    let with_sources = |tp: &str, sl: &str| {
        trigger("501", "3", "sell", "net").replace(
            r#""state":"live""#,
            &format!(
                r#""state":"live","attachAlgoOrders":[{{"tpTriggerPrice":"53000","tpTriggerPriceType":"{tp}","slTriggerPrice":"57000","slTriggerPriceType":"{sl}"}}]"#
            ),
        )
    };
    let row = with_sources("last", "mark");
    let mut h = ready(false, &format!(r#"{{"code":"0","data":[{row}]}}"#));
    let sources = |h: &Harness| {
        let extra = h.e.store().order("501").unwrap().extra.as_ref().unwrap();
        (extra.tp_trigger_type, extra.sl_trigger_type)
    };
    assert_eq!(sources(&h), (Some(LastPrice), Some(MarkPrice)));
    let row = with_sources("mark", "last");
    h.ws(&format!(
        r#"{{"arg":{{"channel":"orders-algo"}},"data":[{row}]}}"#
    ));
    assert_eq!(sources(&h), (Some(MarkPrice), Some(LastPrice)));
}

#[test]
fn snapshot_attached_legs_publish_their_reported_sources() {
    use safe_cex_engine::model::StopTriggerType::{LastPrice, MarkPrice};

    let mut h = Harness::new();
    h.modes();
    h.reply("account/positions", r#"{"code":"0","data":[]}"#);
    h.reply(
        "balances",
        r#"{"code":"0","data":[{"balance":"1000","available":"1000","frozen":"0"}]}"#,
    );
    h.reply("orders-pending", r#"{"code":"0","data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"0","price":"60000","state":"live","tpTriggerPrice":"65000","tpTriggerPriceType":"last","slTriggerPrice":"55000","slTriggerPriceType":"mark"}]}"#);
    h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
    h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
    h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
    let extra = |id: &str| h.e.store().order(id).and_then(|o| o.extra.clone()).unwrap();
    assert_eq!(extra("12__stop_loss").sl_trigger_type, Some(MarkPrice));
    assert_eq!(extra("12__take_profit").tp_trigger_type, Some(LastPrice));
}

#[test]
fn native_tpsl_legs_and_entries_publish_their_reported_sources() {
    use safe_cex_engine::model::StopTriggerType::{IndexPrice, LastPrice, MarkPrice};

    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"-1","marginMode":"cross","positionSide":"net","tpTriggerPrice":"65000","tpOrderPrice":"-1","tpTriggerPriceType":"index","slTriggerPrice":"55000","slOrderPrice":"-1","slTriggerPriceType":"mark","state":"live"}]}"#);
    h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"0","price":"60000","state":"live","tpTriggerPrice":"65000","tpOrderPrice":"-1","tpTriggerPriceType":"last","slTriggerPrice":"55000","slOrderPrice":"-1","slTriggerPriceType":"mark"}]}"#);
    let extra = |id: &str| h.e.store().order(id).and_then(|o| o.extra.clone()).unwrap();
    assert_eq!(extra("91__take_profit").tp_trigger_type, Some(IndexPrice));
    assert_eq!(extra("91__stop_loss").sl_trigger_type, Some(MarkPrice));
    // Each leg publishes only its own source.
    assert_eq!(extra("91__take_profit").sl_trigger_type, None);
    assert_eq!(extra("91__stop_loss").tp_trigger_type, None);
    let entry = extra("12");
    assert_eq!(
        (entry.tp_trigger_type, entry.sl_trigger_type),
        (Some(LastPrice), Some(MarkPrice))
    );
}

/// BloFin's documented standalone TP/SL `orders-algo` row names its source once, in
/// `triggerPriceType`, with no per-leg field: that is the leg's source.
#[test]
fn a_standalone_tpsl_row_reads_its_single_trigger_price_type() {
    use safe_cex_engine::model::StopTriggerType::MarkPrice;

    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instType":"SWAP","instId":"BTC-USDT","tpslId":"92","algoId":"92","orderType":"conditional","side":"sell","size":"-1","marginMode":"cross","positionSide":"net","slTriggerPrice":"55000","slOrderPrice":"-1","triggerPriceType":"mark","state":"live"}]}"#);
    let extra =
        h.e.store()
            .order("92__stop_loss")
            .and_then(|o| o.extra.clone())
            .unwrap();
    assert_eq!(extra.sl_trigger_type, Some(MarkPrice));
}

/// A snapshot read maps native TP/SL rows without the stream's carried sources, so each leg's
/// source is the one its row reports: per leg, or once in a standalone row's `triggerPriceType`.
#[test]
fn snapshot_tpsl_rows_publish_their_reported_sources() {
    use safe_cex_engine::model::StopTriggerType::{IndexPrice, MarkPrice};

    let mut h = Harness::new();
    h.modes();
    h.reply("account/positions", r#"{"code":"0","data":[]}"#);
    h.reply(
        "balances",
        r#"{"code":"0","data":[{"balance":"1000","available":"1000","frozen":"0"}]}"#,
    );
    h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
    h.reply("orders-tpsl-pending", r#"{"code":"0","data":[{"instType":"SWAP","instId":"BTC-USDT","tpslId":"93","side":"sell","size":"-1","marginMode":"cross","positionSide":"net","tpTriggerPrice":"65000","tpOrderPrice":"-1","tpTriggerPriceType":"index","slTriggerPrice":"55000","slOrderPrice":"-1","slTriggerPriceType":"mark","state":"live"},{"instType":"SWAP","instId":"BTC-USDT","tpslId":"94","orderType":"conditional","side":"sell","size":"-1","marginMode":"cross","positionSide":"net","slTriggerPrice":"54000","slOrderPrice":"-1","triggerPriceType":"mark","state":"live"}]}"#);
    h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
    h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
    let extra = |id: &str| h.e.store().order(id).and_then(|o| o.extra.clone()).unwrap();
    assert_eq!(extra("93__take_profit").tp_trigger_type, Some(IndexPrice));
    assert_eq!(extra("93__stop_loss").sl_trigger_type, Some(MarkPrice));
    assert_eq!(extra("94__stop_loss").sl_trigger_type, Some(MarkPrice));
}

/// Each leg of a row that omits its source resolves against its own latest stored row:
/// a stop changed by a single-leg update never takes back the mark its sibling still caches.
#[test]
fn an_omitted_source_resolves_against_its_own_legs_latest_row() {
    use safe_cex_engine::model::StopTriggerType::LastPrice;

    let mut h = Harness::new();
    h.open_private();
    h.seed();
    let row = |legs: &str| {
        format!(
            r#"{{"arg":{{"channel":"orders-algo"}},"data":[{{"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"-1","marginMode":"cross","positionSide":"net",{legs},"state":"live"}}]}}"#
        )
    };
    let paired = r#""tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"55000","slOrderPrice":"-1""#;
    h.ws(&row(&format!(
        r#"{paired},"tpTriggerPriceType":"last","slTriggerPriceType":"mark""#
    )));
    h.ws(&row(
        r#""slTriggerPrice":"54000","slOrderPrice":"-1","slTriggerPriceType":"last""#,
    ));
    h.ws(&row(paired));
    let extra = |id: &str| h.e.store().order(id).and_then(|o| o.extra.clone()).unwrap();
    assert_eq!(extra("91__take_profit").tp_trigger_type, Some(LastPrice));
    // The changed stop's untyped row is BloFin's last; no stored source reaches it.
    assert_eq!(extra("91__stop_loss").sl_trigger_type, None);
}
