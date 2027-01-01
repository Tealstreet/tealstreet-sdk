//! TEAL-1189: a full stop on a unified account is Bitget's whole-position TP/SL. All replies and
//! rows follow the live XRPUSDT checks of 2026-12-24: rows never say `tpslMode` and show the
//! position's current size, and one side keeps a single whole-position order for both legs.
mod support;

use safe_cex_engine::{Command, RequestId, model::*};
use serde_json::{Value, json};
use support::*;

const MARK: &str = "tsfullpos608e4c9d6e5b47dda2c3e5a";
const AUTO_SL: &str = "tsaslOyf5ZhzsOZVnDm8PJ89fS3cA5Hk";

fn uta() -> Harness {
    let mut contracts: Value = serde_json::from_str(CONTRACTS).unwrap();
    let mut eth = contracts["data"][0].clone();
    eth["symbol"] = json!("ETHUSDT");
    eth["baseCoin"] = json!("ETH");
    contracts["data"].as_array_mut().unwrap().push(eth);
    let mut h = Harness::private_started_with(&contracts.to_string());
    h.respond(
        "/account/settings",
        200,
        r#"{"code":"00000","data":{"holdMode":"hedge_mode"}}"#,
    );
    let position: Value = serde_json::from_str(POSITION).unwrap();
    let long = &position["data"][0];
    let (mut short, mut eth) = (long.clone(), long.clone());
    short["holdSide"] = json!("short");
    eth["symbol"] = json!("ETHUSDT");
    h.respond(
        "/current-position",
        200,
        &json!({"code":"00000","data":{"list":[long, short, eth]}}).to_string(),
    );
    h.respond(
        "/account/assets",
        200,
        r#"{"code":"00000","data":{"accountEquity":"1000","effEquity":"900","unrealisedPnl":"0"}}"#,
    );
    h.respond(
        "/unfilled-orders",
        200,
        r#"{"code":"00000","data":{"list":[]}}"#,
    );
    while h
        .requests
        .iter()
        .any(|r| r.url.contains("/unfilled-strategy-orders"))
    {
        h.respond(
            "/unfilled-strategy-orders",
            200,
            r#"{"code":"00000","data":[]}"#,
        );
    }
    h.login();
    h
}

fn held(h: &Harness) -> f64 {
    h.engine
        .store()
        .positions()
        .iter()
        .find(|p| p.symbol == "BTCUSDT" && p.side == PositionSide::Long)
        .expect("a long to protect")
        .contracts
}

fn row(h: &mut Harness, id: &str, client: &str, qty: f64, sl: &str, tp: &str) {
    row_at(h, id, client, qty, (sl, "mark", tp), 0);
}

/// `at` is Bitget's `updatedTime`; the trigger source is the stop loss's.
fn row_at(
    h: &mut Harness,
    id: &str,
    client: &str,
    qty: f64,
    (sl, trigger, tp): (&str, &str, &str),
    at: u64,
) {
    h.private_message(
        &json!({"arg":{"topic":"strategy-order"},"data":[{
            "category":"USDT-FUTURES","orderId":id,"clientOid":client,"symbol":"BTCUSDT",
            "qty":qty.to_string(),"side":"sell","posSide":"long","stopLoss":sl,"slTriggerBy":trigger,
            "slOrderType":"market","takeProfit":tp,"tpTriggerBy":"mark","tpOrderType":"market",
            "status":"pending","updatedTime":at.to_string()
        }]})
        .to_string(),
    );
}

fn unmarked(kind: &str, price: f64) -> Value {
    json!({"symbol":"BTCUSDT","type":kind,"side":"sell","amount":0,"price":price})
}

/// An ID as the web mints it, one per order.
fn marked(price: f64) -> String {
    format!("{}{price:04}", &MARK[..28])
}

fn order(kind: &str, price: f64) -> Value {
    let mut order = unmarked(kind, price);
    order["clientOrderId"] = json!(marked(price));
    order
}

fn place(h: &mut Harness, orders: Vec<Value>) {
    h.command(Command::PlaceOrders {
        command: 900,
        orders: orders
            .into_iter()
            .map(|o| serde_json::from_value(o).unwrap())
            .collect(),
    });
}

fn sent(h: &mut Harness, path: &str) -> (RequestId, Value) {
    let r = h.take(path);
    (
        r.id,
        serde_json::from_str(r.body.as_deref().unwrap()).unwrap(),
    )
}

fn accept(h: &mut Harness, request: RequestId, id: &str) {
    h.reply(
        request,
        200,
        &json!({"code":"00000","data":{"orderId":id}}).to_string(),
    );
}

fn accept_at(h: &mut Harness, request: RequestId, id: &str, at: u64) {
    h.reply(
        request,
        200,
        &json!({"code":"00000","requestTime":at,"data":{"orderId":id}}).to_string(),
    );
}

fn legs(h: &Harness) -> Vec<(OrderType, f64, f64)> {
    let mut legs: Vec<_> = h
        .engine
        .store()
        .orders()
        .iter()
        .filter(|o| o.kind != OrderType::Limit && o.status == OrderStatus::Open)
        .map(|o| (o.kind, o.price, o.amount))
        .collect();
    legs.sort_by(|a, b| a.1.total_cmp(&b.1));
    legs
}

#[test]
fn a_full_stop_is_sent_as_whole_position_and_reads_back_as_one() {
    for (kind, price, field) in [
        ("stop_market", 80.0, "stopLoss"),
        ("take_profit_market", 120.0, "takeProfit"),
    ] {
        let mut h = uta();
        place(&mut h, vec![order(kind, price)]);
        let (request, body) = sent(&mut h, "/place-strategy-order");
        assert_eq!(body["tpslMode"], "full", "{body}");
        assert!(body.get("qty").is_none(), "{body}");
        assert_eq!(body[field], price.to_string());
        assert!(body.get("copiedFrom").is_none());
        let client = body["clientOid"].as_str().unwrap().to_owned();
        assert_eq!(client, marked(price), "the web mint goes out verbatim");
        accept(&mut h, request, "whole");
        assert!(h.failures.is_empty(), "{:?}", h.failures);
        let (sl, tp) = if kind == "stop_market" {
            ("80", "")
        } else {
            ("", "120")
        };
        // Bitget reports the position's size on it, and a new one as the position changes.
        for qty in [held(&h), held(&h) * 2.0] {
            row(&mut h, "whole", &client, qty, sl, tp);
            assert_eq!(
                legs(&h).iter().map(|l| (l.1, l.2)).collect::<Vec<_>>(),
                [(price, 0.0)]
            );
        }
    }
}

/// Only the mark means whole-position. Auto SL's stop, tagged or not, and a full stop without an
/// ID go out at the size held now, so none can replace or join a trader's resting full order.
#[test]
fn a_full_stop_without_the_mark_stays_a_separate_sized_order() {
    for client in [Some(AUTO_SL), None] {
        for beside in [false, true] {
            let mut h = uta();
            let size = held(&h);
            if beside {
                row(&mut h, "whole", MARK, size, "", "120");
            }
            let mut stop = unmarked("stop_market", 80.0);
            if let Some(client) = client {
                stop["clientOrderId"] = json!(client);
            }
            place(&mut h, vec![stop]);
            let (request, body) = sent(&mut h, "/place-strategy-order");
            assert_eq!(
                (&body["tpslMode"], &body["qty"]),
                (&json!("partial"), &json!(size.to_string()))
            );
            assert!(body.get("takeProfit").is_none(), "{body}");
            let used = body["clientOid"].as_str().unwrap().to_owned();
            match client {
                Some(client) => assert_eq!(used, client),
                None => assert!(!used.starts_with("tsfullpos"), "{used}"),
            }
            accept(&mut h, request, "auto");
            row(&mut h, "auto", &used, size, "80", "");
            let stored = h.engine.store().order("auto").unwrap();
            assert_eq!(
                (stored.amount, stored.client_order_id.as_deref()),
                (size, Some(used.as_str()))
            );
            let whole = beside.then_some((OrderType::TakeProfit, 120.0, 0.0));
            assert_eq!(
                legs(&h),
                std::iter::once((OrderType::StopLoss, 80.0, size))
                    .chain(whole)
                    .collect::<Vec<_>>()
            );
            h.command(Command::AmendOrder {
                command: 901,
                id: "auto".into(),
                price: Some(85.0),
                amount: None,
            });
            let (_, body) = sent(&mut h, "/modify-strategy-order");
            assert_eq!(
                (&body["orderId"], &body["qty"], &body["stopLoss"]),
                (&json!("auto"), &json!(size.to_string()), &json!("85"))
            );
        }
    }
}

/// Giving a full stop a size replaces it. When Bitget refuses that, the full one goes back marked.
#[test]
fn a_refused_size_edit_puts_the_marked_full_stop_back() {
    let mut h = uta();
    let size = held(&h);
    h.private_message(
        &json!({"arg":{"topic":"strategy-order"},"data":[{
            "category":"USDT-FUTURES","orderId":"whole","clientOid":MARK,"symbol":"BTCUSDT",
            "qty":size.to_string(),"side":"sell","posSide":"long","stopLoss":"80",
            "slTriggerBy":"market","slOrderType":"market","status":"pending"
        }]})
        .to_string(),
    );
    h.command(Command::AmendOrder {
        command: 904,
        id: "whole".into(),
        price: Some(85.0),
        amount: Some(size / 2.0),
    });
    h.respond(
        "/cancel-strategy-order",
        200,
        r#"{"code":"00000","data":null}"#,
    );
    let (request, body) = sent(&mut h, "/place-strategy-order");
    assert_eq!(body["qty"], (size / 2.0).to_string());
    assert!(!body["clientOid"].as_str().unwrap().starts_with("tsfullpos"));
    h.reply(
        request,
        200,
        r#"{"code":"40762","msg":"refused","data":null}"#,
    );
    let (_, body) = sent(&mut h, "/place-strategy-order");
    let client = body["clientOid"].as_str().unwrap();
    assert_eq!(
        (&body["tpslMode"], &body["stopLoss"]),
        (&json!("full"), &json!("80"))
    );
    assert!(
        client.starts_with("tsfullpos") && client != MARK && client.len() <= 32,
        "{client}"
    );
}

/// A row Bitget named itself keeps the size Bitget shows, even at the position's own size.
#[test]
fn a_row_bitget_named_keeps_its_size() {
    let mut h = uta();
    let size = held(&h);
    row(&mut h, "1520", "1520", size, "80", "");
    assert_eq!(legs(&h), [(OrderType::StopLoss, 80.0, size)]);
}

/// Bitget drops the leg a new whole-position order leaves out, and answers success.
#[test]
fn a_full_leg_is_sent_with_the_other_one_already_resting() {
    let mut h = uta();
    let size = held(&h);
    row(&mut h, "whole", MARK, size, "80", "");
    place(&mut h, vec![order("take_profit_market", 120.0)]);
    let (request, body) = sent(&mut h, "/place-strategy-order");
    assert_eq!(
        (&body["takeProfit"], &body["stopLoss"]),
        (&json!("120"), &json!("80"))
    );
    assert_eq!(body["slTriggerBy"], "mark");
    accept(&mut h, request, "whole");
    row(&mut h, "whole", MARK, size, "80", "120");
    assert_eq!(
        legs(&h),
        [
            (OrderType::StopLoss, 80.0, 0.0),
            (OrderType::TakeProfit, 120.0, 0.0)
        ],
        "the row the stop had alone is gone"
    );
}

#[test]
fn a_leg_placed_moments_ago_is_kept_before_its_row_arrives() {
    let mut h = uta();
    place(&mut h, vec![order("stop_market", 80.0)]);
    let (request, _) = sent(&mut h, "/place-strategy-order");
    accept(&mut h, request, "whole");
    place(&mut h, vec![order("take_profit_market", 120.0)]);
    let (_, body) = sent(&mut h, "/place-strategy-order");
    assert_eq!(
        (&body["takeProfit"], &body["stopLoss"]),
        (&json!("120"), &json!("80"))
    );
}

/// TEAL-1372: what closes passes an unanswered write, but never the other leg of the one order.
#[test]
fn the_second_leg_waits_for_the_answer_to_the_first() {
    let mut h = uta();
    place(&mut h, vec![order("stop_market", 80.0)]);
    let (request, _) = sent(&mut h, "/place-strategy-order");
    h.command(Command::PlaceOrders {
        command: 901,
        orders: vec![serde_json::from_value(order("take_profit_market", 120.0)).unwrap()],
    });
    assert!(
        !(h.requests.iter()).any(|r| r.url.contains("/place-strategy-order")),
        "the second leg would not know of the first"
    );
    accept(&mut h, request, "whole");
    let (_, body) = sent(&mut h, "/place-strategy-order");
    assert_eq!(
        (&body["takeProfit"], &body["stopLoss"]),
        (&json!("120"), &json!("80"))
    );
}

#[test]
fn both_legs_of_one_command_are_kept() {
    let mut h = uta();
    place(
        &mut h,
        vec![
            order("stop_market", 80.0),
            order("take_profit_market", 120.0),
        ],
    );
    let (request, _) = sent(&mut h, "/place-strategy-order");
    accept(&mut h, request, "whole");
    let (_, body) = sent(&mut h, "/place-strategy-order");
    assert_eq!(
        (&body["takeProfit"], &body["stopLoss"]),
        (&json!("120"), &json!("80"))
    );
}

/// An order Bitget named itself may or may not be whole-position. Its leg goes along, and is
/// taken off again when the answer shows the new order is a separate one.
#[test]
fn an_unmarked_leg_is_never_lost_or_left_twice() {
    for whole in [true, false] {
        let mut h = uta();
        let size = held(&h);
        row(&mut h, "1520", "1520", size, "", "120");
        place(&mut h, vec![order("stop_market", 80.0)]);
        let (request, body) = sent(&mut h, "/place-strategy-order");
        assert_eq!(
            (&body["stopLoss"], &body["takeProfit"]),
            (&json!("80"), &json!("120"))
        );
        accept(&mut h, request, if whole { "1520" } else { "new" });
        if whole {
            assert!(
                !h.requests
                    .iter()
                    .any(|r| r.url.contains("modify-strategy-order"))
            );
        } else {
            let (request, body) = sent(&mut h, "/modify-strategy-order");
            assert_eq!(
                (&body["orderId"], &body["stopLoss"], &body["takeProfit"]),
                (&json!("new"), &json!("80"), &json!("0"))
            );
            accept(&mut h, request, "new");
        }
        assert!(h.failures.is_empty(), "{:?}", h.failures);
        assert!(h.done.iter().any(|(id, done)| *id == 900 && done.is_ok()));
    }
}

/// Two candidates cannot be told apart, so neither is risked: the stop keeps the size held now,
/// and reads back as that sized stop whatever ID the caller gave.
#[test]
fn several_unmarked_legs_keep_the_sized_stop() {
    for stop in [unmarked("stop_market", 80.0), order("stop_market", 80.0)] {
        let mut h = uta();
        let size = held(&h);
        row(&mut h, "1520", "1520", size, "", "120");
        row(&mut h, "1521", "1521", size, "", "130");
        place(&mut h, vec![stop]);
        let (request, body) = sent(&mut h, "/place-strategy-order");
        assert_eq!(
            (&body["tpslMode"], &body["qty"]),
            (&json!("partial"), &json!(size.to_string()))
        );
        let client = body["clientOid"].as_str().unwrap().to_owned();
        assert!(!client.starts_with("tsfullpos"), "{client}");
        accept(&mut h, request, "sized");
        row(&mut h, "sized", &client, size, "80", "");
        let stored = h.engine.store().order("sized").unwrap();
        assert_eq!((stored.amount, stored.remaining), (size, size));
        // A later full take profit must not copy it into a second stop loss.
        place(&mut h, vec![order("take_profit_market", 140.0)]);
        let (_, body) = sent(&mut h, "/place-strategy-order");
        assert_eq!(
            (&body["tpslMode"], &body["takeProfit"]),
            (&json!("full"), &json!("140"))
        );
        assert!(body.get("stopLoss").is_none(), "{body}");
    }
}

/// The mark means whole-position, so a stop given a size never goes out under it.
#[test]
fn a_sized_stop_never_carries_the_mark() {
    let mut h = uta();
    let mut stop = order("stop_market", 80.0);
    stop["amount"] = json!(held(&h));
    place(&mut h, vec![stop]);
    let (_, body) = sent(&mut h, "/place-strategy-order");
    assert_eq!(body["tpslMode"], "partial");
    assert!(!body["clientOid"].as_str().unwrap().starts_with("tsfullpos"));
}

/// A full stop elsewhere, accepted before this one's row streams, does not displace it.
#[test]
fn a_leg_placed_moments_ago_survives_a_full_stop_on_another_symbol_or_side() {
    for (symbol, side) in [("ETHUSDT", "sell"), ("BTCUSDT", "buy")] {
        let mut h = uta();
        place(&mut h, vec![order("stop_market", 80.0)]);
        let (request, _) = sent(&mut h, "/place-strategy-order");
        accept(&mut h, request, "whole");
        let mut other = order("stop_market", 150.0);
        other["symbol"] = json!(symbol);
        other["side"] = json!(side);
        place(&mut h, vec![other]);
        let (request, body) = sent(&mut h, "/place-strategy-order");
        assert_eq!(body["tpslMode"], "full", "{body}");
        assert!(body.get("takeProfit").is_none(), "{body}");
        accept(&mut h, request, "other");
        place(&mut h, vec![order("take_profit_market", 120.0)]);
        let (_, body) = sent(&mut h, "/place-strategy-order");
        assert_eq!(
            (&body["takeProfit"], &body["stopLoss"]),
            (&json!("120"), &json!("80")),
            "{symbol} {side}"
        );
    }
}

/// Rows arrive in order: from the placement's own on, a move or cancel made elsewhere counts.
#[test]
fn a_leg_changed_elsewhere_moments_ago_is_not_put_back() {
    for row_first in [true, false] {
        for moved in ["85", ""] {
            let mut h = uta();
            let size = held(&h);
            place(
                &mut h,
                vec![
                    order("stop_market", 80.0),
                    order("take_profit_market", 120.0),
                ],
            );
            let (request, _) = sent(&mut h, "/place-strategy-order");
            accept(&mut h, request, "whole");
            let (request, _) = sent(&mut h, "/place-strategy-order");
            if row_first {
                row(&mut h, "whole", MARK, size, "80", "120");
                accept(&mut h, request, "whole");
            } else {
                accept(&mut h, request, "whole");
                // The first placement's own row, late: it says nothing about the take profit.
                row(&mut h, "whole", MARK, size, "80", "");
                row(&mut h, "whole", MARK, size, "80", "120");
            }
            row(&mut h, "whole", MARK, size, moved, "120");
            place(&mut h, vec![order("take_profit_market", 130.0)]);
            let (_, body) = sent(&mut h, "/place-strategy-order");
            assert_eq!(body["takeProfit"], "130");
            assert_eq!(
                body.get("stopLoss").and_then(Value::as_str).unwrap_or(""),
                moved,
                "row first: {row_first}"
            );
        }
    }
}

#[test]
fn a_late_row_from_before_a_placement_does_not_drop_its_leg() {
    let mut h = uta();
    let size = held(&h);
    row(&mut h, "whole", MARK, size, "80", "");
    place(&mut h, vec![order("take_profit_market", 120.0)]);
    let (request, _) = sent(&mut h, "/place-strategy-order");
    accept(&mut h, request, "whole");
    row(&mut h, "whole", MARK, size, "80", "");
    place(&mut h, vec![order("stop_market", 85.0)]);
    let (_, body) = sent(&mut h, "/place-strategy-order");
    assert_eq!(
        (&body["stopLoss"], &body["takeProfit"]),
        (&json!("85"), &json!("120"))
    );
}

/// The stream can end a stop before the answer to its placement arrives, or just after.
#[test]
fn a_stop_already_cancelled_is_not_sent_again() {
    for before_answer in [true, false] {
        let mut h = uta();
        let size = held(&h);
        place(&mut h, vec![order("stop_market", 80.0)]);
        let (request, _) = sent(&mut h, "/place-strategy-order");
        h.now += 50.0;
        if !before_answer {
            accept(&mut h, request, "whole");
        }
        h.private_message(
            &json!({"arg":{"topic":"strategy-order"},"data":[{
                "category":"USDT-FUTURES","orderId":"whole","clientOid":marked(80.0),
                "symbol":"BTCUSDT","qty":size.to_string(),"side":"sell","posSide":"long",
                "stopLoss":"80","slTriggerBy":"mark","slOrderType":"market","status":"cancelled"
            }]})
            .to_string(),
        );
        h.now += 50.0;
        if before_answer {
            accept(&mut h, request, "whole");
        }
        place(&mut h, vec![order("take_profit_market", 120.0)]);
        let (_, body) = sent(&mut h, "/place-strategy-order");
        assert_eq!(body["takeProfit"], "120");
        assert!(body.get("stopLoss").is_none(), "{body}");
    }
}

/// Once the answer shows the unmarked order is a separate one, a later order of the same command
/// does not copy its leg again.
#[test]
fn a_leg_found_to_be_separate_is_not_copied_again_in_the_same_command() {
    let mut h = uta();
    let size = held(&h);
    row(&mut h, "1520", "1520", size, "", "120");
    place(
        &mut h,
        vec![order("stop_market", 80.0), order("stop_market", 85.0)],
    );
    let (request, body) = sent(&mut h, "/place-strategy-order");
    assert_eq!(body["takeProfit"], "120");
    accept(&mut h, request, "new");
    let (request, body) = sent(&mut h, "/modify-strategy-order");
    assert_eq!(
        (&body["orderId"], &body["stopLoss"], &body["takeProfit"]),
        (&json!("new"), &json!("80"), &json!("0"))
    );
    accept(&mut h, request, "new");
    let (request, body) = sent(&mut h, "/place-strategy-order");
    assert_eq!(body["stopLoss"], "85");
    assert!(body.get("takeProfit").is_none(), "{body}");
    accept(&mut h, request, "new");
    assert!(h.failures.is_empty(), "{:?}", h.failures);
}

/// The other leg is read when the order is sent, not when its command was planned.
#[test]
fn a_leg_changed_while_its_order_waits_its_turn_is_not_put_back() {
    for moved in ["85", ""] {
        let mut h = uta();
        let size = held(&h);
        row(&mut h, "whole", MARK, size, "80", "120");
        let mut first = order("stop_market", 70.0);
        first["symbol"] = json!("ETHUSDT");
        place(&mut h, vec![first, order("take_profit_market", 130.0)]);
        let (request, body) = sent(&mut h, "/place-strategy-order");
        assert_eq!(body["symbol"], "ETHUSDT");
        row(&mut h, "whole", MARK, size, moved, "120");
        accept(&mut h, request, "other");
        let (_, body) = sent(&mut h, "/place-strategy-order");
        assert_eq!(body["takeProfit"], "130");
        assert_eq!(
            body.get("stopLoss").and_then(Value::as_str).unwrap_or(""),
            moved
        );
    }
}

#[test]
fn cancelling_another_symbol_does_not_forget_a_stop_placed_moments_ago() {
    let mut h = uta();
    place(&mut h, vec![order("stop_market", 80.0)]);
    let (request, _) = sent(&mut h, "/place-strategy-order");
    accept(&mut h, request, "whole");
    h.command(Command::CancelSymbolOrders {
        command: 905,
        symbol: "ETHUSDT".into(),
    });
    h.respond(
        "/cancel-symbol-order",
        200,
        r#"{"code":"00000","data":{"list":[]}}"#,
    );
    place(&mut h, vec![order("take_profit_market", 120.0)]);
    let (_, body) = sent(&mut h, "/place-strategy-order");
    assert_eq!(
        (&body["takeProfit"], &body["stopLoss"]),
        (&json!("120"), &json!("80"))
    );
}

/// Only the leg given a size stops following the position, also when Bitget refuses that size.
#[test]
fn sizing_one_full_leg_leaves_the_other_whole() {
    for refused in [false, true] {
        let mut h = uta();
        let size = held(&h);
        h.private_message(
            &json!({"arg":{"topic":"strategy-order"},"data":[{
                "category":"USDT-FUTURES","orderId":"whole","clientOid":MARK,"symbol":"BTCUSDT",
                "qty":size.to_string(),"side":"sell","posSide":"long","stopLoss":"80",
                "slTriggerBy":"market","slOrderType":"market","takeProfit":"120",
                "tpTriggerBy":"market","tpOrderType":"market","status":"pending"
            }]})
            .to_string(),
        );
        h.command(Command::AmendOrder {
            command: 906,
            id: "whole__stop_loss".into(),
            price: Some(85.0),
            amount: Some(size / 2.0),
        });
        assert!(!h.requests.iter().any(|r| r.url.contains("cancel")));
        let (request, body) = sent(&mut h, "/modify-strategy-order");
        assert_eq!(
            (&body["orderId"], &body["stopLoss"], &body["takeProfit"]),
            (&json!("whole"), &json!("0"), &json!("120"))
        );
        assert!(body.get("qty").is_none(), "{body}");
        accept(&mut h, request, "whole");
        assert_eq!(legs(&h), [(OrderType::TakeProfit, 120.0, 0.0)]);
        let (request, body) = sent(&mut h, "/place-strategy-order");
        assert_eq!(
            (&body["tpslMode"], &body["qty"], &body["stopLoss"]),
            (
                &json!("partial"),
                &json!((size / 2.0).to_string()),
                &json!("85")
            )
        );
        assert!(body.get("takeProfit").is_none(), "{body}");
        if !refused {
            accept(&mut h, request, "sized");
            assert!(h.failures.is_empty(), "{:?}", h.failures);
            continue;
        }
        h.reply(
            request,
            200,
            r#"{"code":"40762","msg":"refused","data":null}"#,
        );
        let (request, body) = sent(&mut h, "/place-strategy-order");
        assert_eq!(
            (&body["tpslMode"], &body["stopLoss"], &body["takeProfit"]),
            (&json!("full"), &json!("80"), &json!("120"))
        );
        // It joins the leg that stayed, so Bitget answers with that order's own IDs.
        h.reply(
            request,
            200,
            &json!({"code":"00000","data":{"orderId":"whole","clientOid":MARK}}).to_string(),
        );
        let error = h.failures.last().expect("the refused size");
        assert_eq!(
            error.protection,
            Some(safe_cex_engine::error::Protection::Restored)
        );
    }
}

#[test]
fn cancelling_one_full_leg_keeps_the_other() {
    let mut h = uta();
    let size = held(&h);
    row(&mut h, "whole", MARK, size, "80", "120");
    h.command(Command::CancelOrders {
        command: 902,
        ids: vec!["whole__take_profit".into()],
    });
    assert!(!h.requests.iter().any(|r| r.url.contains("cancel")));
    let (request, body) = sent(&mut h, "/modify-strategy-order");
    assert_eq!(
        (&body["stopLoss"], &body["takeProfit"]),
        (&json!("80"), &json!("0"))
    );
    accept(&mut h, request, "whole");
    assert!(h.failures.is_empty(), "{:?}", h.failures);
    assert_eq!(legs(&h), [(OrderType::StopLoss, 80.0, 0.0)]);
    row(&mut h, "whole", MARK, size, "80", "");
    assert_eq!(legs(&h), [(OrderType::StopLoss, 80.0, 0.0)]);
    // The same leg can come straight back.
    place(&mut h, vec![order("take_profit_market", 130.0)]);
    let (request, body) = sent(&mut h, "/place-strategy-order");
    assert_eq!(body["stopLoss"], "80");
    accept(&mut h, request, "whole");
    row(&mut h, "whole", MARK, size, "80", "130");
    assert_eq!(legs(&h).len(), 2);
}

#[test]
fn cancelling_both_full_legs_cancels_the_order() {
    let mut h = uta();
    let size = held(&h);
    row(&mut h, "whole", MARK, size, "80", "120");
    h.command(Command::CancelOrders {
        command: 903,
        ids: vec!["whole__take_profit".into(), "whole__stop_loss".into()],
    });
    let (_, body) = sent(&mut h, "/cancel-strategy-order");
    assert_eq!(body["orderId"], "whole");
    assert!(
        !h.requests
            .iter()
            .any(|r| r.method == safe_cex_engine::Method::Post)
    );
}

fn cancel(h: &mut Harness, command: u32, ids: &[&str]) {
    h.command(Command::CancelOrders {
        command,
        ids: ids.iter().map(|id| (*id).into()).collect(),
    });
}

fn asks(h: &Harness, path: &str) -> usize {
    h.requests.iter().filter(|r| r.url.contains(path)).count()
}

/// TEAL-1540: the pair one entry brings has that entry's size, and is one order on Bitget too.
#[test]
fn cancelling_one_leg_of_a_sized_pair_keeps_the_other() {
    for (target, price, sl, tp, left) in [
        ("pair__take_profit", 80.0, "80", "0", OrderType::StopLoss),
        ("pair__stop_loss", 120.0, "0", "120", OrderType::TakeProfit),
    ] {
        let mut h = uta();
        let size = held(&h);
        row(&mut h, "pair", "pair", size, "80", "120");
        cancel(&mut h, 910, &[target]);
        assert_eq!(asks(&h, "/cancel-strategy-order"), 0);
        let (request, body) = sent(&mut h, "/modify-strategy-order");
        assert_eq!(
            (&body["orderId"], &body["stopLoss"], &body["takeProfit"]),
            (&json!("pair"), &json!(sl), &json!(tp))
        );
        assert!(body.get("qty").is_none(), "{body}");
        accept(&mut h, request, "pair");
        assert!(h.failures.is_empty(), "{:?}", h.failures);
        assert_eq!(legs(&h), [(left, price, size)]);
        // A row from before the change does not bring the cancelled leg back.
        row(&mut h, "pair", "pair", size, "80", "120");
        assert_eq!(legs(&h), [(left, price, size)]);
        let only = |value: &str| if value == "0" { "" } else { value }.to_owned();
        row(&mut h, "pair", "pair", size, &only(sl), &only(tp));
        assert_eq!(legs(&h), [(left, price, size)]);
    }
}

const LARGER: &str = r#"{"code":"25157","msg":"quantity exceeds the position","data":null}"#;
const HELD: &str = "/current-position?category=USDT-FUTURES&symbol=BTCUSDT";

fn holds(h: &mut Harness, long: f64) {
    let request = h.take(HELD).id;
    let row =
        |side: &str, size: f64| json!({"symbol":"BTCUSDT","posSide":side,"total":size.to_string()});
    let list = json!({"code":"00000","data":{"list":[row("short", 900.0), row("long", long)]}});
    h.reply(request, 200, &list.to_string());
}

/// Bitget takes no change to a pair larger than the position, unless the position's size comes with it.
#[test]
fn a_sized_pair_larger_than_the_position_takes_its_size_with_the_change() {
    for listed_before_the_answer in [false, true] {
        let mut h = uta();
        let size = held(&h);
        row(&mut h, "pair", "pair", size * 4.0, "80", "120");
        cancel(&mut h, 911, &["pair__take_profit"]);
        let (request, body) = sent(&mut h, "/modify-strategy-order");
        assert!(body.get("qty").is_none(), "{body}");
        h.reply(request, 400, LARGER);
        assert!(h.failures.is_empty(), "{:?}", h.failures);
        // The size Bitget holds now, not the smaller one the store still shows.
        holds(&mut h, size * 2.0);
        let (request, body) = sent(&mut h, "/modify-strategy-order");
        assert_eq!(
            (&body["stopLoss"], &body["takeProfit"], &body["qty"]),
            (&json!("80"), &json!("0"), &json!((size * 2.0).to_string()))
        );
        if listed_before_the_answer {
            row(&mut h, "pair", "pair", size * 2.0, "80", "");
        }
        accept(&mut h, request, "pair");
        assert!(h.failures.is_empty(), "{:?}", h.failures);
        assert_eq!(legs(&h), [(OrderType::StopLoss, 80.0, size * 2.0)]);
    }
}

/// The trader added and the store does not show it yet: the stop that stays keeps its size.
#[test]
fn a_position_the_store_shows_too_small_never_makes_the_stop_that_stays_smaller() {
    let mut h = uta();
    let size = held(&h);
    row(&mut h, "pair", "pair", size * 2.0, "80", "120");
    cancel(&mut h, 921, &["pair__take_profit"]);
    let (request, body) = sent(&mut h, "/modify-strategy-order");
    assert!(body.get("qty").is_none(), "{body}");
    accept(&mut h, request, "pair");
    assert_eq!(asks(&h, "/modify-strategy-order"), 0);
    assert_eq!(legs(&h), [(OrderType::StopLoss, 80.0, size * 2.0)]);
}

/// Nothing is sent for a half that is gone already, so its stop is not sent again either.
#[test]
fn a_second_cancel_of_the_same_half_sends_nothing() {
    let mut h = uta();
    let size = held(&h);
    row(&mut h, "pair", "pair", size, "80", "120");
    cancel(&mut h, 922, &["pair__take_profit"]);
    cancel(&mut h, 923, &["pair__take_profit"]);
    let (request, _) = sent(&mut h, "/modify-strategy-order");
    accept(&mut h, request, "pair");
    assert_eq!(asks(&h, "/modify-strategy-order"), 0);
    assert_eq!(asks(&h, "/cancel-strategy-order"), 0);
    assert!(h.failures.is_empty(), "{:?}", h.failures);
    assert_eq!(legs(&h), [(OrderType::StopLoss, 80.0, size)]);
}

#[test]
fn cancelling_both_legs_of_a_sized_pair_leaves_nothing() {
    // In one command, and as "cancel all" for the symbol.
    for all in [false, true] {
        let mut h = uta();
        let size = held(&h);
        row(&mut h, "pair", "pair", size, "80", "120");
        if all {
            h.command(Command::CancelSymbolOrders {
                command: 912,
                symbol: "BTCUSDT".into(),
            });
        } else {
            cancel(&mut h, 912, &["pair__stop_loss", "pair__take_profit"]);
        }
        let (request, body) = sent(&mut h, "/cancel-strategy-order");
        assert_eq!(body["clientOid"], "pair");
        assert_eq!(asks(&h, "/modify-strategy-order"), 0);
        accept(&mut h, request, "pair");
        assert!(h.failures.is_empty(), "{:?}", h.failures);
        assert_eq!(legs(&h), []);
    }
    // Two quick clicks: the second is sent once the first is answered, and ends the order.
    let mut h = uta();
    let size = held(&h);
    row(&mut h, "pair", "pair", size, "80", "120");
    cancel(&mut h, 913, &["pair__take_profit"]);
    cancel(&mut h, 914, &["pair__stop_loss"]);
    assert_eq!(asks(&h, "/cancel-strategy-order"), 0);
    let (request, _) = sent(&mut h, "/modify-strategy-order");
    accept(&mut h, request, "pair");
    let (request, body) = sent(&mut h, "/cancel-strategy-order");
    assert_eq!(body["clientOid"], "pair");
    assert_eq!(asks(&h, "/modify-strategy-order"), 0);
    accept(&mut h, request, "pair");
    assert!(h.failures.is_empty(), "{:?}", h.failures);
    assert_eq!(legs(&h), []);
    // Rows from before either cancel bring nothing back.
    row(&mut h, "pair", "pair", size, "80", "");
    assert_eq!(legs(&h), []);
    row(&mut h, "pair", "pair", size, "80", "120");
    assert_eq!(legs(&h), []);
}

/// Bitget lists the half that stayed under the order's own id, and a second click can name it as it was.
#[test]
fn the_other_half_is_cancelled_by_the_id_it_had_in_the_pair() {
    for named in [false, true] {
        let mut h = uta();
        let size = held(&h);
        row(&mut h, "pair", "pair", size, "80", "120");
        cancel(&mut h, 916, &["pair__take_profit"]);
        let (request, _) = sent(&mut h, "/modify-strategy-order");
        accept(&mut h, request, "pair");
        row(&mut h, "pair", "pair", size, "80", "");
        assert_eq!(legs(&h), [(OrderType::StopLoss, 80.0, size)]);
        if named {
            // The half that is gone already never stands for the one that stayed.
            cancel(&mut h, 917, &["pair__take_profit"]);
            assert_eq!(h.failures.len(), 1, "{:?}", h.failures);
            assert_eq!(asks(&h, "/cancel-strategy-order"), 0);
            assert_eq!(legs(&h), [(OrderType::StopLoss, 80.0, size)]);
            continue;
        }
        cancel(&mut h, 917, &["pair__stop_loss"]);
        let (request, body) = sent(&mut h, "/cancel-strategy-order");
        assert_eq!(body["clientOid"], "pair");
        accept(&mut h, request, "pair");
        assert!(h.failures.is_empty(), "{:?}", h.failures);
        assert_eq!(legs(&h), []);
    }
}

#[test]
fn the_other_half_is_edited_by_the_id_it_had_in_the_pair() {
    let mut h = uta();
    let size = held(&h);
    row(&mut h, "pair", "pair", size, "80", "");
    h.command(Command::AmendOrder {
        command: 920,
        id: "pair__stop_loss".into(),
        price: Some(85.0),
        amount: None,
    });
    let (request, body) = sent(&mut h, "/modify-strategy-order");
    assert_eq!(
        (&body["orderId"], &body["stopLoss"]),
        (&json!("pair"), &json!("85"))
    );
    accept(&mut h, request, "pair");
    assert!(h.failures.is_empty(), "{:?}", h.failures);
    assert_eq!(legs(&h), [(OrderType::StopLoss, 85.0, size)]);
}

/// The first cancel may have gone through, so sending its half again could put it back.
#[test]
fn cancelling_the_other_half_after_an_unanswered_cancel_ends_the_order() {
    let mut h = uta();
    let size = held(&h);
    row(&mut h, "pair", "pair", size, "80", "120");
    cancel(&mut h, 918, &["pair__take_profit"]);
    cancel(&mut h, 919, &["pair__stop_loss"]);
    let (request, _) = sent(&mut h, "/modify-strategy-order");
    h.reply(request, 502, "");
    assert_eq!(h.failures.len(), 1, "{:?}", h.failures);
    assert_eq!(asks(&h, "/modify-strategy-order"), 0);
    let (request, body) = sent(&mut h, "/cancel-strategy-order");
    assert_eq!(body["clientOid"], "pair");
    accept(&mut h, request, "pair");
    assert_eq!(h.failures.len(), 1, "{:?}", h.failures);
    assert_eq!(legs(&h), []);
}

#[test]
fn a_refused_leg_cancel_never_cancels_the_pair() {
    use safe_cex_engine::error::Outcome;
    const REFUSED: &str = r#"{"code":"40762","msg":"refused","data":null}"#;
    // The position read after 25157 can fail, show none, or show one the pair is not larger than.
    for (status, reply, position, outcome) in [
        (200, REFUSED, None, Outcome::Rejected),
        (400, LARGER, Some((500, 0.0)), Outcome::Rejected),
        (400, LARGER, Some((200, 0.0)), Outcome::Rejected),
        (400, LARGER, Some((200, 1000.0)), Outcome::Rejected),
        (502, "", None, Outcome::Unknown),
    ] {
        let mut h = uta();
        let size = held(&h);
        row(&mut h, "pair", "pair", size, "80", "120");
        cancel(&mut h, 915, &["pair__take_profit"]);
        let (request, _) = sent(&mut h, "/modify-strategy-order");
        h.reply(request, status, reply);
        match position {
            Some((200, held)) => holds(&mut h, held),
            Some((status, _)) => {
                let request = h.take(HELD).id;
                h.reply(request, status, "");
            }
            None => assert_eq!(asks(&h, HELD), 0),
        }
        let error = h.failures.last().expect("the cancel did not go through");
        assert_eq!(error.outcome, Some(outcome), "{error:?}");
        assert_eq!(asks(&h, "/cancel-strategy-order"), 0);
        assert_eq!(asks(&h, "/modify-strategy-order"), 0);
        assert_eq!(
            legs(&h),
            [
                (OrderType::StopLoss, 80.0, size),
                (OrderType::TakeProfit, 120.0, size)
            ]
        );
    }
}

/// The leg that stayed can change while the other one is being sized. A put-back keeps that change.
#[test]
fn a_refused_size_puts_its_leg_back_beside_the_other_as_it_is_now() {
    for (sl, tp, target, field, other) in [
        ("80", "130", "whole__stop_loss", "stopLoss", "takeProfit"),
        ("80", "", "whole__stop_loss", "stopLoss", "takeProfit"),
        ("85", "120", "whole__take_profit", "takeProfit", "stopLoss"),
    ] {
        let mut h = uta();
        let size = held(&h);
        let row = |sl: &str, tp: &str, status: &str| {
            json!({"arg":{"topic":"strategy-order"},"data":[{
                "category":"USDT-FUTURES","orderId":"whole","clientOid":MARK,"symbol":"BTCUSDT",
                "qty":size.to_string(),"side":"sell","posSide":"long","stopLoss":sl,
                "slTriggerBy":"market","slOrderType":"market","takeProfit":tp,
                "tpTriggerBy":"market","tpOrderType":"market","status":status
            }]})
            .to_string()
        };
        h.private_message(&row("80", "120", "pending"));
        h.command(Command::AmendOrder {
            command: 907,
            id: target.into(),
            price: None,
            amount: Some(size / 2.0),
        });
        let (request, _) = sent(&mut h, "/modify-strategy-order");
        accept(&mut h, request, "whole");
        let (request, _) = sent(&mut h, "/place-strategy-order");
        h.now += 50.0;
        let (kept_sl, kept_tp) = if field == "stopLoss" {
            ("", tp)
        } else {
            (sl, "")
        };
        if tp.is_empty() {
            h.private_message(&row("", "120", "cancelled"));
        } else {
            h.private_message(&row(kept_sl, kept_tp, "pending"));
        }
        h.reply(
            request,
            200,
            r#"{"code":"40762","msg":"refused","data":null}"#,
        );
        let (_, body) = sent(&mut h, "/place-strategy-order");
        assert_eq!(body["tpslMode"], "full");
        assert_eq!(
            body[field],
            if field == "stopLoss" { "80" } else { "120" },
            "{body}"
        );
        let now = if field == "stopLoss" {
            kept_tp
        } else {
            kept_sl
        };
        assert_eq!(body.get(other).and_then(Value::as_str).unwrap_or(""), now);
        assert!(
            body["clientOid"]
                .as_str()
                .is_some_and(|client| client.starts_with("tsfullpos") && client != MARK)
        );
    }
}

/// Bitget's clock tells a newer row from an older one, though the placement's own never streamed.
#[test]
fn bitget_time_orders_rows_against_the_answer() {
    for row_first in [true, false] {
        for (at, stop) in [(2_000, "85"), (500, "80")] {
            let mut h = uta();
            let size = held(&h);
            place(&mut h, vec![order("stop_market", 80.0)]);
            let (request, _) = sent(&mut h, "/place-strategy-order");
            if !row_first {
                accept_at(&mut h, request, "whole", 1_000);
            }
            row_at(&mut h, "whole", MARK, size, ("85", "mark", ""), at);
            if row_first {
                accept_at(&mut h, request, "whole", 1_000);
            }
            place(&mut h, vec![order("take_profit_market", 120.0)]);
            let (_, body) = sent(&mut h, "/place-strategy-order");
            assert_eq!(body["stopLoss"], stop, "row first: {row_first}");
        }
    }
}

/// A late row at the same price is still an older one when it triggers on another price.
#[test]
fn an_older_row_at_the_same_price_does_not_speak_for_the_placement() {
    let mut h = uta();
    let size = held(&h);
    row_at(&mut h, "whole", MARK, size, ("80", "market", ""), 400);
    place(&mut h, vec![order("stop_market", 80.0)]);
    let (request, _) = sent(&mut h, "/place-strategy-order");
    accept_at(&mut h, request, "whole", 1_000);
    row_at(&mut h, "whole", MARK, size, ("80", "market", ""), 500);
    place(&mut h, vec![order("take_profit_market", 120.0)]);
    let (_, body) = sent(&mut h, "/place-strategy-order");
    assert_eq!(
        (&body["stopLoss"], &body["slTriggerBy"]),
        (&json!("80"), &json!("mark"))
    );
}

/// Late rows of an ended order are ignored for 10 s; the answer can take longer than that.
#[test]
fn a_stop_cancelled_long_before_its_answer_is_not_sent_again() {
    let mut h = uta();
    let size = held(&h);
    place(&mut h, vec![order("stop_market", 80.0)]);
    let (request, _) = sent(&mut h, "/place-strategy-order");
    h.private_message(
        &json!({"arg":{"topic":"strategy-order"},"data":[{
            "category":"USDT-FUTURES","orderId":"whole","clientOid":marked(80.0),
            "symbol":"BTCUSDT","qty":size.to_string(),"side":"sell","posSide":"long",
            "stopLoss":"80","slTriggerBy":"mark","slOrderType":"market","status":"cancelled"
        }]})
        .to_string(),
    );
    h.now += 12_000.0;
    let due: Vec<_> = h.timers.iter().map(|(timer, _)| *timer).collect();
    h.timers.clear();
    for timer in due {
        h.event(safe_cex_engine::Event::TimerFired { timer });
    }
    accept(&mut h, request, "whole");
    place(&mut h, vec![order("take_profit_market", 120.0)]);
    let (_, body) = sent(&mut h, "/place-strategy-order");
    assert_eq!(body["takeProfit"], "120");
    assert!(body.get("stopLoss").is_none(), "{body}");
}

/// With two orders that may be whole-position, a put-back is sized too, and says so.
#[test]
fn a_put_back_that_must_be_sized_says_so() {
    let mut h = uta();
    let size = held(&h);
    row_at(&mut h, "whole", MARK, size, ("80", "market", ""), 0);
    h.command(Command::AmendOrder {
        command: 908,
        id: "whole".into(),
        price: None,
        amount: Some(size / 2.0),
    });
    h.respond(
        "/cancel-strategy-order",
        200,
        r#"{"code":"00000","data":null}"#,
    );
    let (request, _) = sent(&mut h, "/place-strategy-order");
    row(&mut h, "1520", "1520", size, "", "120");
    row(&mut h, "1521", "1521", size, "", "130");
    h.reply(
        request,
        200,
        r#"{"code":"40762","msg":"refused","data":null}"#,
    );
    let (request, body) = sent(&mut h, "/place-strategy-order");
    assert_eq!(
        (&body["tpslMode"], &body["qty"], &body["stopLoss"]),
        (&json!("partial"), &json!(size.to_string()), &json!("80"))
    );
    accept(&mut h, request, "sized");
    let error = h.failures.last().expect("the refused size");
    let text = error.legacy_text();
    assert!(text.contains("no longer follows the position"), "{text}");
    assert!(!text.contains("original protection restored"), "{text}");
}
