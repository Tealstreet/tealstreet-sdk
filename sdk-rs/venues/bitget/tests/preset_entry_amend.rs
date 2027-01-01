mod support;

use safe_cex_engine::{Command, Method, model::*};
use serde_json::{Value, json};
use support::*;

fn entry() -> Harness {
    let mut h = Harness::classic();
    h.private_message(
        &json!({"arg":{"channel":"orders"},"data":[{
            "orderId":"1","symbol":"BTCUSDT","size":"2","baseVolume":"0",
            "price":"90","side":"buy","orderType":"limit","status":"live",
            "presetStopLossPrice":"80","presetStopSurplusPrice":"120",
            "presetStopLossTriggerType":"fill_price","presetStopSurplusTriggerType":"mark_price"
        }]})
        .to_string(),
    );
    h.requests.clear();
    h
}

fn amend(h: &mut Harness) {
    h.command(Command::AmendOrder {
        command: 707,
        id: "1".into(),
        price: Some(95.0),
        amount: Some(3.0),
    });
}

/// The read after the edit: Bitget lists the new order with both.
fn still_listed(h: &mut Harness) {
    let order = h.engine.store().order("2").unwrap();
    let row = json!({
        "orderId":"2","symbol":"BTCUSDT","size":order.amount.to_string(),
        "baseVolume":order.filled.to_string(),"price":"95","side":"buy","orderType":"limit",
        "status":"live","presetStopLossPrice":"80","presetStopSurplusPrice":"120"
    });
    let body = json!({"code":"00000","data":{"entrustedList":[row]}}).to_string();
    h.respond(
        "/orders-pending?symbol=BTCUSDT&productType=usdt-futures&orderId=2",
        200,
        &body,
    );
}

fn assert_modify(h: &mut Harness) {
    assert!(h.failures.is_empty(), "{:?}", h.failures);
    let request = h.take("/modify-order");
    let p: Value = serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
    assert_eq!(p["newPrice"], "95");
    assert_eq!(p["newSize"], "3");
    assert!(p.get("newPresetStopLossPrice").is_none());
    assert!(p.get("newPresetStopSurplusPrice").is_none());
    assert!(p.get("triggerType").is_none());
    assert!(p.get("tpTriggerBy").is_none());
    assert!(p.get("slTriggerBy").is_none());
    h.reply(
        request.id,
        200,
        r#"{"code":"00000","data":{"orderId":"2"}}"#,
    );
    still_listed(h);
    assert!(
        h.done
            .iter()
            .any(|(id, result)| *id == 707 && result.is_ok())
    );
    for (suffix, expected) in [
        ("stop_loss", StopTriggerType::LastPrice),
        ("take_profit", StopTriggerType::MarkPrice),
    ] {
        let child = h.engine.store().order(&format!("2__{suffix}")).unwrap();
        assert_eq!(child.parent_id.as_deref(), Some("2"));
        assert_eq!(child.status, OrderStatus::Open);
        assert_eq!(child.amount, 3.0);
        assert_eq!(child.remaining, 3.0);
        let extra = child.extra.as_ref().unwrap();
        assert_eq!(
            if suffix == "stop_loss" {
                extra.sl_trigger_type
            } else {
                extra.tp_trigger_type
            },
            Some(expected)
        );
        assert_eq!(
            h.engine
                .store()
                .order(&format!("1__{suffix}"))
                .unwrap()
                .status,
            OrderStatus::Canceled
        );
    }
    assert!(!h.requests.iter().any(|r| r.method == Method::Post));
}

#[test]
fn native_preset_entry_refusals_and_unknowns_never_cancel_or_replace() {
    for (status, code, expected) in [
        (200, "40922", safe_cex_engine::Outcome::Rejected),
        (200, "40017", safe_cex_engine::Outcome::Rejected),
        (200, "25000", safe_cex_engine::Outcome::Unknown),
        (429, "429", safe_cex_engine::Outcome::Unknown),
    ] {
        let mut h = entry();
        h.engine.store_mut().update_order("1", |order| {
            order.filled = 1.0;
            order.remaining = 1.0;
        });
        amend(&mut h);
        let request = h.take("/modify-order");
        h.reply(
            request.id,
            status,
            &json!({"code":code,"msg":"refused","data":null}).to_string(),
        );
        assert_eq!(h.failures.last().unwrap().outcome, Some(expected));
        assert!(!h.requests.iter().any(|r| r.method == Method::Post));
        assert_eq!(
            h.engine.store().order("1").unwrap().status,
            OrderStatus::Open
        );
        assert_eq!(
            h.engine.store().order("1__stop_loss").unwrap().status,
            OrderStatus::Open
        );
    }
}

#[test]
fn native_preset_entry_async_identity_read_keeps_children() {
    let mut h = entry();
    amend(&mut h);
    let request = h.take("/modify-order");
    h.reply(
        request.id,
        200,
        r#"{"code":"00000","data":{"orderId":"1"}}"#,
    );
    let read = h.take("/detail?");
    assert!(read.url.contains("clientOid="));
    h.reply(
        read.id,
        200,
        r#"{"code":"00000","data":{"orderId":"2","status":"partially_filled","baseVolume":"1"}}"#,
    );
    still_listed(&mut h);
    assert!(
        h.done
            .iter()
            .any(|(id, result)| *id == 707 && result.is_ok())
    );
    assert_eq!(
        h.engine
            .store()
            .order("2__take_profit")
            .unwrap()
            .extra
            .as_ref()
            .unwrap()
            .tp_trigger_type,
        Some(StopTriggerType::MarkPrice)
    );
    for id in ["2", "2__stop_loss", "2__take_profit"] {
        let row = h.engine.store().order(id).unwrap();
        assert_eq!(row.filled, 1.0, "{id}");
        assert_eq!(row.remaining, 2.0, "{id}");
    }
    assert!(!h.requests.iter().any(|r| r.method == Method::Post));
}

fn replacement_push(h: &mut Harness, filled: &str, explicit_references: bool) {
    let mut row = json!({
        "orderId":"2","symbol":"BTCUSDT","size":"3","baseVolume":filled,
        "price":"95","side":"buy","orderType":"limit","status":"live",
        "presetStopLossPrice":"80","presetStopSurplusPrice":"120"
    });
    if explicit_references {
        row["presetStopLossTriggerType"] = "mark_price".into();
        row["presetStopSurplusTriggerType"] = "fill_price".into();
    }
    h.private_message(&json!({"arg":{"channel":"orders"},"data":[row]}).to_string());
}

#[test]
fn native_preset_entry_existing_children_reconcile_detail_fill() {
    for newer_stream in [false, true] {
        let mut h = entry();
        amend(&mut h);
        let request = h.take("/modify-order");
        replacement_push(&mut h, "0", false);
        h.reply(
            request.id,
            200,
            r#"{"code":"00000","data":{"orderId":"1"}}"#,
        );
        let read = h.take("/detail?");
        if newer_stream {
            replacement_push(&mut h, "2", true);
        }
        h.reply(read.id, 200, r#"{"code":"00000","data":{"orderId":"2","status":"partially_filled","baseVolume":"1"}}"#);
        let filled = if newer_stream { 2.0 } else { 1.0 };
        for id in ["2", "2__stop_loss", "2__take_profit"] {
            let row = h.engine.store().order(id).unwrap();
            assert_eq!(row.amount, 3.0, "{id}");
            assert_eq!(row.filled, filled, "{id}, newer_stream={newer_stream}");
            assert_eq!(row.remaining, 3.0 - filled, "{id}");
        }
        still_listed(&mut h);
        assert!(
            h.done
                .iter()
                .any(|(id, result)| *id == 707 && result.is_ok())
        );
        assert!(!h.requests.iter().any(|r| r.method == Method::Post));
    }
}

#[test]
fn native_preset_entry_existing_children_keep_observed_references() {
    for async_identity in [false, true] {
        for observation in ["missing", "explicit", "terminal", "changed_price"] {
            let mut h = entry();
            amend(&mut h);
            let request = h.take("/modify-order");
            replacement_push(&mut h, "0", observation == "explicit");
            for id in ["2__stop_loss", "2__take_profit"] {
                h.engine
                    .store_mut()
                    .update_order(id, |row| match observation {
                        "terminal" => row.status = OrderStatus::Canceled,
                        "changed_price" => row.price += 1.0,
                        _ => {}
                    });
            }
            h.reply(
                request.id,
                200,
                &json!({"code":"00000","data":{"orderId":if async_identity {"1"} else {"2"}}})
                    .to_string(),
            );
            if async_identity {
                let read = h.take("/detail?");
                h.reply(
                    read.id,
                    200,
                    r#"{"code":"00000","data":{"orderId":"2","status":"live","baseVolume":"0"}}"#,
                );
            }
            for (suffix, original, observed) in [
                (
                    "stop_loss",
                    StopTriggerType::LastPrice,
                    StopTriggerType::MarkPrice,
                ),
                (
                    "take_profit",
                    StopTriggerType::MarkPrice,
                    StopTriggerType::LastPrice,
                ),
            ] {
                let child = h.engine.store().order(&format!("2__{suffix}")).unwrap();
                let extra = child.extra.as_ref().unwrap();
                let reference = if suffix == "stop_loss" {
                    extra.sl_trigger_type
                } else {
                    extra.tp_trigger_type
                };
                assert_eq!(
                    reference,
                    match observation {
                        "missing" => Some(original),
                        "explicit" => Some(observed),
                        _ => None,
                    },
                    "{suffix}, {observation}, async={async_identity}"
                );
                assert_eq!(
                    child.status,
                    if observation == "terminal" {
                        OrderStatus::Canceled
                    } else {
                        OrderStatus::Open
                    }
                );
            }
            still_listed(&mut h);
            assert!(
                h.done
                    .iter()
                    .any(|(id, result)| *id == 707 && result.is_ok())
            );
            assert!(!h.requests.iter().any(|r| r.method == Method::Post));
        }
    }
}

#[test]
fn missing_preset_child_refuses_before_native_edit() {
    let mut h = entry();
    h.engine
        .store_mut()
        .set_order_status("1__stop_loss", OrderStatus::Canceled);
    amend(&mut h);
    assert!(!h.requests.iter().any(|r| r.method == Method::Post));
    assert!(
        h.failures
            .last()
            .unwrap()
            .message
            .contains("TP/SL isn’t confirmed")
    );
}

#[test]
fn classic_entry_amend_keeps_observed_preset_references_without_selecting_them() {
    let mut h = entry();
    amend(&mut h);
    assert_modify(&mut h);
}

#[test]
fn unresolved_entry_amend_waits_for_detection_then_keeps_presets() {
    let source = entry();
    let mut h = Harness::private_started();
    for order in source.engine.store().orders() {
        h.engine.store_mut().upsert_order(order.clone());
    }
    amend(&mut h);
    assert!(h.failures.is_empty());
    assert!(!h.requests.iter().any(|r| r.method == Method::Post));
    h.respond("/account/settings", 200, r#"{"code":"40084","data":null}"#);
    h.respond("/all-position", 200, POSITION);
    h.respond("/account/accounts", 200, ACCOUNT);
    h.orders(&OPEN_ORDER.replace("\"clientOid\":\"caller\"", "\"clientOid\":\"caller\",\"presetStopLossPrice\":\"80\",\"presetStopSurplusPrice\":\"120\",\"presetStopLossTriggerType\":\"fill_price\",\"presetStopSurplusTriggerType\":\"mark_price\""));
    h.respond("/account/account?", 200, r#"{"code":"00000","data":{"marginMode":"crossed","posMode":"one_way_mode","crossedMarginLeverage":"20"}}"#);
    assert_modify(&mut h);
}
