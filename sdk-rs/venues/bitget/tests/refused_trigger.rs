//! TEAL-1504: a trigger order Bitget refuses as it fires. The unified rows are the one recorded
//! 2027-01-01 (a closing `trigger` order without a position) and the live TP/SL row with the same
//! state, with made-up values. Classic rows come from Bitget's docs.
mod support;

use safe_cex_engine::LogEvent;
use safe_cex_engine::model::OrderSide;
use safe_cex_engine::refused_trigger::{RefusedTrigger, TriggerRefusal, Triggered};
use serde_json::{Value, json};
use support::Harness;

const STOP: Triggered = Triggered::StopLoss;
const TARGET: Triggered = Triggered::TakeProfit;
const PAIR: Triggered = Triggered::Pair;

fn uta(mode: &str) -> Harness {
    let mut h = Harness::private_started();
    let settings = json!({"code":"00000","data":{"holdMode":mode}}).to_string();
    for (path, body) in [
        ("/account/settings", settings.as_str()),
        (
            "/current-position",
            r#"{"code":"00000","data":{"list":[]}}"#,
        ),
        (
            "/account/assets",
            r#"{"code":"00000","data":{"accountEquity":"1000","effEquity":"900","unrealisedPnl":"0"}}"#,
        ),
        ("/unfilled-orders", r#"{"code":"00000","data":{"list":[]}}"#),
    ] {
        h.respond(path, 200, body);
    }
    h.login();
    h.events.clear();
    h
}

/// Sends `row` in each state and returns what the last one told.
fn told(h: &mut Harness, arg: &Value, row: &Value, states: &[&str]) -> Vec<LogEvent> {
    for state in states {
        h.events.clear();
        let mut row = row.clone();
        row["status"] = (*state).into();
        h.private_message(&json!({"action":"snapshot","arg":arg,"data":[row]}).to_string());
    }
    (h.events.iter())
        .filter(|event| event.code == "order.rejected")
        .cloned()
        .collect()
}

fn check(notices: &[LogEvent], expected: Option<Triggered>, what: &str) {
    let [notice] = notices else {
        panic!("{what}: {notices:?}")
    };
    assert!(notice.fields.contains(&("fired", true.into())), "{what}");
    assert!(notice.message.starts_with("Bitget refused your "));
    let marked = RefusedTrigger::read(notice);
    assert_eq!(marked.as_ref().map(|m| m.triggered), expected, "{what}");
    if let Some(marked) = marked {
        assert_eq!(marked.refusal, TriggerRefusal::Other);
        assert_eq!((&*marked.symbol, marked.side), ("BTCUSDT", OrderSide::Sell));
        assert!(marked.order_id.starts_with("901"));
        assert_eq!(marked.client_order_id.as_deref(), Some("mine"));
    }
}

fn unified(kind: &str, side: &str, position: &str, sl: &str, tp: &str) -> Value {
    json!({
        "orderId":"901","clientOid":"mine","symbol":"BTCUSDT","category":"usdt-futures","qty":"0.2",
        "posSide":position,"side":side,"tpTriggerBy":null,"slTriggerBy":null,"takeProfit":tp,
        "stopLoss":sl,"tpOrderType":null,"slOrderType":null,"tpLimitPrice":"","slLimitPrice":"",
        "createdTime":"1","marginMode":"crossed","type":kind,"triggerBy":"market",
        "triggerPrice":"90","triggerOrderType":"market","triggerOrderPrice":"","tpslMode":"",
        "trailingStopParams":null,
    })
}

#[test]
fn a_unified_trigger_that_fails_as_it_fires_is_marked_as_refused() {
    let arg = json!({"instType":"UTA","topic":"strategy-order"});
    for (mode, kind, side, position, sl, tp, expected) in [
        // The recorded case.
        ("hedge_mode", "trigger", "sell", "long", "", "", Some(PAIR)),
        ("hedge_mode", "trigger", "buy", "long", "", "", None),
        ("hedge_mode", "tpsl", "sell", "long", "80", "", Some(STOP)),
        (
            "hedge_mode",
            "tpsl",
            "sell",
            "long",
            "",
            "120",
            Some(TARGET),
        ),
        (
            "hedge_mode",
            "tpsl",
            "sell",
            "long",
            "80",
            "120",
            Some(PAIR),
        ),
        // One-way, a long's stop reads `posSide: short`.
        (
            "one_way_mode",
            "tpsl",
            "sell",
            "short",
            "80",
            "",
            Some(STOP),
        ),
    ] {
        let mut h = uta(mode);
        let row = unified(kind, side, position, sl, tp);
        let what = format!("{mode} {row}");
        assert!(told(&mut h, &arg, &row, &["pending", "submitting"]).is_empty());
        check(&told(&mut h, &arg, &row, &["failed"]), expected, &what);
        if kind == "tpsl" {
            assert!(
                told(&mut h, &arg, &row, &["failed"]).is_empty(),
                "once: {what}"
            );
        }
    }
}

#[test]
fn a_classic_plan_that_fails_as_it_fires_is_marked_as_refused() {
    let arg = json!({"instType":"USDT-FUTURES","channel":"orders-algo"});
    for (plan, side, trade, expected) in [
        ("pos_loss", "buy", "close", Some(STOP)),
        ("loss_plan", "buy", "close", Some(STOP)),
        ("profit_plan", "buy", "close", Some(TARGET)),
        ("normal_plan", "buy", "close", Some(PAIR)),
        ("normal_plan", "buy", "open", None),
        // With a stop and target of its own, it is still the entry that failed.
        ("normal_plan+legs", "buy", "open", None),
    ] {
        let mut h = Harness::classic();
        let mut row = json!({
            "orderId":"901","clientOid":"mine","instId":"BTCUSDT","symbol":"BTCUSDT","size":"1",
            "triggerPrice":"90","triggerType":"mark_price","orderType":"market","side":side,
            "posSide":"long","tradeSide":trade,"posMode":"hedge_mode",
            "planType":plan.trim_end_matches("+legs"),
        });
        if plan.ends_with("+legs") {
            row["stopLossTriggerPrice"] = "80".into();
            row["stopSurplusTriggerPrice"] = "120".into();
        }
        assert!(told(&mut h, &arg, &row, &["live"]).is_empty());
        let what = format!("{plan} {trade}");
        check(
            &told(&mut h, &arg, &row, &["fail_execute"]),
            expected,
            &what,
        );
        assert!(
            told(&mut h, &arg, &row, &["fail_execute"]).is_empty(),
            "once: {what}"
        );
    }
}

/// A cancel, or a state we have never seen mean this, must not look like a refused stop.
#[test]
fn any_other_end_is_not_marked_as_refused() {
    let arg = json!({"instType":"UTA","topic":"strategy-order"});
    for state in ["cancelled", "fail_trigger", "triggered"] {
        let row = unified("tpsl", "sell", "long", "80", "");
        let notices = told(&mut uta("hedge_mode"), &arg, &row, &["pending", state]);
        assert!(notices.is_empty(), "{state}");
    }
    let arg = json!({"instType":"USDT-FUTURES","channel":"orders-algo"});
    for state in ["cancelled", "fail_trigger", "failed", "executed"] {
        let row = json!({
            "orderId":"901","symbol":"BTCUSDT","size":"1","triggerPrice":"90","side":"sell",
            "holdSide":"long","planType":"loss_plan",
        });
        let notices = told(&mut Harness::classic(), &arg, &row, &["live", state]);
        assert!(notices.is_empty(), "{state}");
    }
}

#[test]
fn an_old_failure_replayed_by_the_feed_is_silent() {
    let arg = json!({"instType":"UTA","topic":"strategy-order"});
    let mut h = uta("hedge_mode");
    h.now += 120_000.;
    let mut row = unified("tpsl", "sell", "long", "80", "");
    row["updatedTime"] = "1".into();
    assert!(told(&mut h, &arg, &row, &["failed"]).is_empty());
}
