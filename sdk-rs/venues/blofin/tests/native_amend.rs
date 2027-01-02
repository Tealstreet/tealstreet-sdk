//! Stop and take-profit edits BloFin makes in place: only the edited field is
//! sent, a refusal leaves the order as it was, and an accepted edit must read
//! back exactly as asked.
mod support;
use safe_cex_engine::model::OrderType;
use safe_cex_engine::{Action, Command, Event, Notice};
use support::*;

fn failure(h: &Harness) -> Option<safe_cex_engine::VenueError> {
    h.actions.iter().find_map(|a| match a {
        Action::Notice(Notice::CommandFailed { error, .. }) => Some(error.clone()),
        _ => None,
    })
}
fn done(h: &Harness) -> bool {
    h.actions
        .iter()
        .any(|a| matches!(a, Action::Notice(Notice::CommandDone { command: 7, .. })))
}
fn body(r: &safe_cex_engine::HttpRequest) -> serde_json::Value {
    serde_json::from_str(r.body.as_deref().unwrap()).unwrap()
}
fn amend(h: &mut Harness, kind: OrderType, price: Option<f64>, amount: Option<f64>) {
    let id =
        h.e.store()
            .orders()
            .iter()
            .find(|o| o.kind == kind)
            .unwrap()
            .id
            .clone();
    h.handle(
        1.0,
        Event::Command(Command::AmendOrder {
            command: 7,
            id,
            price,
            amount,
        }),
    );
    h.collect();
}
fn destructive(h: &Harness) -> bool {
    h.pending.iter().any(|r| {
        r.url.contains("cancel") || r.url.contains("order-tpsl") || r.url.contains("batch-orders")
    })
}

/// A two-leg tpsl order; its stop loss is edited.
fn bracket(h: &mut Harness) {
    h.open_private();
    h.seed();
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"500","side":"sell","size":"4","marginMode":"cross","positionSide":"net","tpTriggerPrice":"65000","tpOrderPrice":"-1","tpTriggerPriceType":"last","slTriggerPrice":"55000","slOrderPrice":"-1","slTriggerPriceType":"last","state":"live"}]}"#);
}

#[test]
fn a_tpsl_stop_edit_sends_only_its_trigger_and_must_read_back_both_legs() {
    let mut h = Harness::new();
    bracket(&mut h);
    amend(&mut h, OrderType::StopLoss, Some(56000.0), None);
    let r = h.take("amend-tpsl");
    assert_eq!(
        body(&r),
        serde_json::json!({"instId":"BTC-USDT","tpslId":"500","newSlTriggerPrice":"56000"})
    );
    assert!(!destructive(&h));
    h.respond(
        r,
        r#"{"code":"0","msg":"success","data":{"tpslId":"500","code":"0","msg":null}}"#,
    );
    let read = h.take("orders-tpsl-pending");
    assert!(
        read.url.ends_with("instId=BTC-USDT&tpslId=500"),
        "{}",
        read.url
    );
    h.respond(read, r#"{"code":"0","data":[{"tpslId":"500","tpTriggerPrice":"65000","slTriggerPrice":"56000","size":"4","state":"live"}]}"#);
    assert!(done(&h), "{:?}", failure(&h).map(|e| e.message));
}

#[test]
fn an_accepted_tpsl_edit_that_drops_the_other_leg_is_a_typed_error() {
    let mut h = Harness::new();
    bracket(&mut h);
    amend(&mut h, OrderType::StopLoss, Some(56000.0), None);
    h.reply(
        "amend-tpsl",
        r#"{"code":"0","msg":"success","data":{"tpslId":"500","code":"0","msg":null}}"#,
    );
    every_read(
        &mut h,
        "orders-tpsl-pending",
        200,
        r#"{"code":"0","data":[{"tpslId":"500","tpTriggerPrice":null,"slTriggerPrice":"56000","size":"4","state":"live"}]}"#,
    );
    let error = failure(&h).expect("the read-back disagrees");
    assert!(
        error.message.contains("does not read as edited")
            && error.message.contains("tpTriggerPrice"),
        "{}",
        error.message
    );
    assert!(
        !destructive(&h),
        "no cancel or re-place follows a disagreeing read"
    );
    // The edit took effect (its accepted write leaves no NotSent or Rejected
    // outcome); what it left does not read as asked.
    assert_eq!(error.kind, Some(safe_cex_engine::ErrorKind::Internal));
    assert_eq!(error.outcome, None);
    let outcomes = error.elements.as_ref().expect("applied edit outcome");
    assert_eq!(outcomes.len(), 1);
    assert!(
        matches!(&outcomes[0].result, safe_cex_engine::write_plan::ElementResult::Applied {
        effect: safe_cex_engine::write_plan::AppliedEffect::Amend, target_order_id: Some(id), ..
    } if id == "500")
    );
    assert!(
        error
            .partial
            .as_ref()
            .is_none_or(|partial| partial.order_ids.is_empty())
    );
}

#[test]
fn a_failed_read_back_is_typed_apart_from_a_mismatch() {
    let mut h = Harness::new();
    bracket(&mut h);
    amend(&mut h, OrderType::StopLoss, Some(56000.0), None);
    h.reply(
        "amend-tpsl",
        r#"{"code":"0","msg":"success","data":{"tpslId":"500","code":"0","msg":null}}"#,
    );
    every_read(&mut h, "orders-tpsl-pending", 503, "");
    let error = failure(&h).expect("unconfirmed");
    assert!(
        error.message.contains("could not be read back"),
        "{}",
        error.message
    );
    assert_eq!(
        error.kind,
        Some(safe_cex_engine::ErrorKind::VenueUnavailable)
    );
    assert_eq!(error.outcome, None, "the accepted edit still took effect");
}

#[test]
fn a_tpsl_size_edit_sends_only_the_new_size() {
    let mut h = Harness::new();
    bracket(&mut h);
    amend(&mut h, OrderType::StopLoss, None, Some(3.0));
    let r = h.take("amend-tpsl");
    let sent = body(&r);
    assert_eq!(sent["tpslId"], "500");
    assert!(sent.get("newSize").is_some());
    assert!(sent.get("newSlTriggerPrice").is_none() && sent.get("newTpTriggerPrice").is_none());
}

/// A limit entry carrying both attached legs, from the open-orders census.
fn attached(h: &mut Harness, filled: &str, state: &str) {
    attached_level(h, filled, state, "level-1");
}
/// The same entry, whose one attached level BloFin names `level`.
fn attached_level(h: &mut Harness, filled: &str, state: &str, level: &str) {
    attached_levels(
        h,
        filled,
        state,
        &format!(
            r#"[{{"attachTpslId":"{level}","clientTpslId":null,"size":null,"tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"55000","slOrderPrice":"-1"}}]"#
        ),
    );
}
/// The same entry listing `levels` as its `attachAlgoOrders`, its own leg fields empty.
fn attached_levels(h: &mut Harness, filled: &str, state: &str, levels: &str) {
    h.open_private();
    h.modes();
    h.reply(
        "account/positions",
        &format!("{{\"code\":\"0\",\"data\":[{POSITION}]}}"),
    );
    h.reply(
        "balances",
        r#"{"code":"0","data":[{"currency":"USDT","balance":"1010","available":"1000","frozen":"10"}]}"#,
    );
    h.reply("orders-pending", &format!(r#"{{"code":"0","data":[{{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"{filled}","price":"60000","state":"{state}","attachAlgoOrders":{levels}}}]}}"#));
    // The census pages on until an empty page.
    h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
    for path in ["orders-tpsl-pending", "orders-algo-pending"] {
        h.reply(path, r#"{"code":"0","data":[]}"#);
    }
}

#[test]
fn an_attached_stop_on_an_open_limit_is_edited_in_place_and_read_back() {
    let mut h = Harness::new();
    attached(&mut h, "0", "live");
    amend(&mut h, OrderType::StopLoss, Some(56000.0), None);
    let r = h.take("amend-order");
    assert_eq!(
        body(&r),
        serde_json::json!({"instId":"BTC-USDT","orderId":"12","attachAlgoOrders":[{"attachTpslId":"level-1","newSlTriggerPrice":"56000"}]})
    );
    assert!(!destructive(&h), "the entry is never cancelled");
    h.respond(
        r,
        r#"{"code":"0","msg":"success","data":{"orderId":"12","code":"0","msg":null}}"#,
    );
    let read = h.take("order-detail");
    assert!(
        read.url.ends_with("instId=BTC-USDT&orderId=12"),
        "{}",
        read.url
    );
    h.respond(read, r#"{"code":"0","data":{"orderId":"12","price":"60000","size":"10","tpTriggerPrice":"65000","slTriggerPrice":"56000","state":"live"}}"#);
    assert!(done(&h), "{:?}", failure(&h).map(|e| e.message));
}

/// TEAL-1252: a page fed by a hosted server holds no level ids, so the order is read first.
#[test]
fn an_attached_stop_whose_level_is_unknown_is_read_and_then_edited() {
    let mut h = Harness::new();
    attached_level(&mut h, "0", "live", "");
    amend(&mut h, OrderType::StopLoss, Some(56000.0), None);
    assert!(!h.pending.iter().any(|r| r.url.contains("amend-order")));
    let read = h.take("order-detail");
    assert!(
        read.url.ends_with("instId=BTC-USDT&orderId=12"),
        "{}",
        read.url
    );
    h.respond(read, r#"{"code":"0","data":{"orderId":"12","price":"60000","size":"10","tpTriggerPrice":"65000","slTriggerPrice":"55000","state":"live","attachAlgoOrders":[{"attachTpslId":"tp-9","clientTpslId":null,"size":"10","tpTriggerPrice":"65000","slTriggerPrice":""},{"attachTpslId":"sl-9","clientTpslId":null,"size":"10","tpTriggerPrice":"","slTriggerPrice":"55000"}]}}"#);
    let r = h.take("amend-order");
    assert_eq!(
        body(&r),
        serde_json::json!({"instId":"BTC-USDT","orderId":"12","attachAlgoOrders":[{"attachTpslId":"sl-9","newSlTriggerPrice":"56000"}]})
    );
    h.respond(
        r,
        r#"{"code":"0","msg":"Order modified","data":{"orderId":"12","code":"0","msg":"Order modified"}}"#,
    );
    h.reply("order-detail", r#"{"code":"0","data":{"orderId":"12","price":"60000","size":"10","tpTriggerPrice":"65000","slTriggerPrice":"56000","state":"live"}}"#);
    assert!(done(&h), "{:?}", failure(&h).map(|e| e.message));
}

#[test]
fn an_attached_stop_whose_level_cannot_be_named_is_not_edited() {
    for (detail, why) in [
        (
            r#"{"code":"0","data":{"orderId":"12","state":"filled","attachAlgoOrders":[{"attachTpslId":"a","slTriggerPrice":"55000"}]}}"#,
            "no longer waiting",
        ),
        (
            r#"{"code":"0","data":{"orderId":"12","state":"live","attachAlgoOrders":[]}}"#,
            "no single",
        ),
        (
            r#"{"code":"0","data":{"orderId":"99","state":"live"}}"#,
            "does not list",
        ),
        (
            r#"{"code":"500","msg":"busy","data":null}"#,
            "could not be read",
        ),
    ] {
        let mut h = Harness::new();
        attached_level(&mut h, "0", "live", "");
        amend(&mut h, OrderType::StopLoss, Some(56000.0), None);
        h.reply("order-detail", detail);
        let error = failure(&h).expect(why);
        assert!(error.message.contains(why), "{}", error.message);
        assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::NotSent));
        assert!(!h.pending.iter().any(|r| r.url.contains("amend-order")));
        assert!(!destructive(&h));
    }
}

/// Both replies are live (TEAL-1252), and the stop read back unmoved after each.
#[test]
fn a_refused_attached_stop_edit_says_the_stop_is_unchanged() {
    for (code, message, said) in [
        (
            "102136",
            "Please update the app to the latest version.",
            "is unchanged",
        ),
        (
            "102067",
            "Order modification failed as the order has been filled, triggered, canceled or does not exist.",
            "already filled, triggered or canceled",
        ),
    ] {
        let mut h = Harness::new();
        attached(&mut h, "0", "live");
        amend(&mut h, OrderType::StopLoss, Some(56000.0), None);
        h.reply(
            "amend-order",
            &format!(r#"{{"code":"{code}","msg":"{message}"}}"#),
        );
        let error = failure(&h).expect("refused");
        assert_eq!(
            error.outcome,
            Some(safe_cex_engine::Outcome::Rejected),
            "{code}"
        );
        assert!(error.message.contains(said), "{}", error.message);
        assert!(!destructive(&h), "{code}");
    }
}

/// BloFin may list an entry's TP and SL as separate levels: each leg, its type included, is read
/// from its own level, and the level edit must read back each leg's type unchanged.
const SPLIT_MARK_LEVELS: &str = r#"[{"attachTpslId":"tp-9","size":"10","tpTriggerPrice":"65000","tpOrderPrice":"-1","tpTriggerPriceType":"index","slTriggerPrice":null},{"attachTpslId":"sl-9","size":"10","tpTriggerPrice":null,"slTriggerPrice":"55000","slOrderPrice":"-1","slTriggerPriceType":"mark"}]"#;

#[test]
fn an_attached_stop_on_its_own_level_is_edited_there_and_keeps_its_type() {
    let mut h = Harness::new();
    attached_levels(&mut h, "0", "live", SPLIT_MARK_LEVELS);
    let stop =
        h.e.store()
            .orders()
            .iter()
            .find(|o| o.kind == OrderType::StopLoss)
            .cloned();
    assert_eq!(
        stop.and_then(|o| o.extra).and_then(|e| e.sl_trigger_type),
        Some(safe_cex_engine::model::StopTriggerType::MarkPrice),
        "the stop's type is read from the level holding it"
    );
    amend(&mut h, OrderType::StopLoss, Some(56000.0), None);
    let r = h.take("amend-order");
    assert_eq!(
        body(&r),
        serde_json::json!({"instId":"BTC-USDT","orderId":"12","attachAlgoOrders":[{"attachTpslId":"sl-9","newSlTriggerPrice":"56000"}]})
    );
    h.respond(r, MOVE_ACK);
    let moved = SPLIT_MARK_LEVELS.replace(r#""55000""#, r#""56000""#);
    h.reply(
        "order-detail",
        &format!(r#"{{"code":"0","data":{{"orderId":"12","price":"60000","size":"10","state":"live","attachAlgoOrders":{moved}}}}}"#),
    );
    assert!(done(&h), "{:?}", failure(&h).map(|e| e.message));
}

#[test]
fn an_attached_stop_edit_that_reads_back_on_another_trigger_type_is_unconfirmed() {
    let mut h = Harness::new();
    attached_levels(&mut h, "0", "live", SPLIT_MARK_LEVELS);
    amend(&mut h, OrderType::StopLoss, Some(56000.0), None);
    h.reply("amend-order", MOVE_ACK);
    let last = SPLIT_MARK_LEVELS
        .replace(r#""55000""#, r#""56000""#)
        .replace(
            r#""slTriggerPriceType":"mark""#,
            r#""slTriggerPriceType":"last""#,
        );
    every_read(
        &mut h,
        "order-detail",
        200,
        &format!(
            r#"{{"code":"0","data":{{"orderId":"12","price":"60000","size":"10","state":"live","attachAlgoOrders":{last}}}}}"#
        ),
    );
    let error = failure(&h).expect("the stop follows another price");
    assert!(
        error.message.contains("slTriggerPriceType"),
        "{}",
        error.message
    );
    assert_eq!(
        h.requests
            .iter()
            .filter(|(_, url)| url.contains("amend-order"))
            .count(),
        1
    );
}

/// A level read that never answers ends the edit with no edit sent.
#[test]
fn a_level_read_that_times_out_sends_no_edit() {
    let mut h = Harness::new();
    attached_level(&mut h, "0", "live", "");
    amend(&mut h, OrderType::StopLoss, Some(56000.0), None);
    let read = h.take("order-detail");
    h.handle(
        h.now,
        Event::HttpFailed {
            request: read.id,
            error: "timed out",
        },
    );
    h.collect();
    let error = failure(&h).expect("the edit ends");
    assert_ne!(
        error.outcome,
        Some(safe_cex_engine::Outcome::Unknown),
        "{error:?}"
    );
    assert!(
        !h.requests
            .iter()
            .any(|(_, url)| url.contains("amend-order")),
        "{:?}",
        h.requests
    );
    assert!(!destructive(&h));
}

/// A level edit whose answer is lost may have moved the stop: Unknown, and never sent again.
#[test]
fn a_level_edit_that_times_out_is_unknown_and_never_resent() {
    let mut h = Harness::new();
    attached(&mut h, "0", "live");
    amend(&mut h, OrderType::StopLoss, Some(56000.0), None);
    let r = h.take("amend-order");
    h.handle(
        h.now,
        Event::HttpFailed {
            request: r.id,
            error: "timed out",
        },
    );
    h.collect();
    let error = failure(&h).expect("the edit ends");
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
    for _ in 0..3 {
        let timers: Vec<_> = h
            .actions
            .iter()
            .filter_map(|a| match a {
                Action::SetTimer { timer, at_ms } => Some((*timer, *at_ms)),
                _ => None,
            })
            .collect();
        h.actions.clear();
        for (timer, at) in timers {
            h.handle(at.max(h.now), Event::TimerFired { timer });
            h.collect();
        }
    }
    assert_eq!(
        h.requests
            .iter()
            .filter(|(_, url)| url.contains("amend-order"))
            .count(),
        1,
        "{:?}",
        h.requests
    );
    assert!(!destructive(&h));
}

/// 102067 is a refusal for an attached-level edit only; any other edit's 102067 proves nothing.
#[test]
fn a_limit_move_answered_102067_is_unknown() {
    let mut h = Harness::new();
    plain(&mut h, "0", "live", "limit");
    amend(&mut h, OrderType::Limit, Some(61000.0), None);
    h.reply(
        "amend-order",
        r#"{"code":"102067","msg":"Order modification failed as the order has been filled, triggered, canceled or does not exist."}"#,
    );
    let error = failure(&h).expect("ended");
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Unknown));
    assert_eq!(
        h.requests
            .iter()
            .filter(|(_, url)| url.contains("amend-order"))
            .count(),
        1
    );
}

/// BloFin puts every leg whose trigger type an `amend-tpsl` omits on `last`, and refuses a type
/// for a leg the order lacks (live, TEAL-1252).
#[test]
fn a_tpsl_edit_restates_the_trigger_type_of_each_leg_it_has() {
    let tpsl = |tp: &str| {
        format!(
            r#"{{"arg":{{"channel":"orders-algo"}},"data":[{{"instId":"BTC-USDT","tpslId":"500","side":"sell","size":"4","marginMode":"cross","positionSide":"net",{tp},"slTriggerPrice":"55000","slOrderPrice":"-1","slTriggerPriceType":"mark","state":"live"}}]}}"#
        )
    };
    let both = r#""tpTriggerPrice":"65000","tpOrderPrice":"-1","tpTriggerPriceType":"mark""#;
    let lone = r#""tpTriggerPrice":null,"tpOrderPrice":null,"tpTriggerPriceType":null"#;
    for (legs, price, amount, sent) in [
        (
            both,
            Some(56000.0),
            None,
            serde_json::json!({"instId":"BTC-USDT","tpslId":"500","newSlTriggerPrice":"56000","newTpTriggerPriceType":"mark","newSlTriggerPriceType":"mark"}),
        ),
        (
            both,
            None,
            Some(3.0),
            serde_json::json!({"instId":"BTC-USDT","tpslId":"500","newSize":"3","newTpTriggerPriceType":"mark","newSlTriggerPriceType":"mark"}),
        ),
        (
            lone,
            Some(56000.0),
            None,
            serde_json::json!({"instId":"BTC-USDT","tpslId":"500","newSlTriggerPrice":"56000","newSlTriggerPriceType":"mark"}),
        ),
    ] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        h.ws(&tpsl(legs));
        amend(&mut h, OrderType::StopLoss, price, amount);
        assert_eq!(body(&h.take("amend-tpsl")), sent);
    }
}

#[test]
fn a_tpsl_edit_that_reads_back_on_another_trigger_type_is_unconfirmed() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"500","side":"sell","size":"4","marginMode":"cross","positionSide":"net","slTriggerPrice":"55000","slOrderPrice":"-1","slTriggerPriceType":"mark","state":"live"}]}"#);
    amend(&mut h, OrderType::StopLoss, Some(56000.0), None);
    h.reply(
        "amend-tpsl",
        r#"{"code":"0","msg":"success","data":{"tpslId":"500","code":"0","msg":null}}"#,
    );
    every_read(
        &mut h,
        "orders-tpsl-pending",
        200,
        r#"{"code":"0","data":[{"tpslId":"500","slTriggerPrice":"56000","slTriggerPriceType":"last","size":"4","state":"live"}]}"#,
    );
    let error = failure(&h).expect("the stop follows another price");
    assert!(
        error.message.contains("slTriggerPriceType"),
        "{}",
        error.message
    );
}

#[test]
fn dropping_one_leg_restates_the_kept_legs_trigger_type() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"500","side":"sell","size":"4","marginMode":"cross","positionSide":"net","tpTriggerPrice":"65000","tpOrderPrice":"-1","tpTriggerPriceType":"mark","slTriggerPrice":"55000","slOrderPrice":"-1","slTriggerPriceType":"mark","state":"live"}]}"#);
    h.handle(
        1.0,
        Event::Command(Command::CancelOrders {
            command: 7,
            ids: vec!["500__take_profit".into()],
        }),
    );
    h.collect();
    assert_eq!(
        body(&h.take("amend-tpsl")),
        serde_json::json!({"instId":"BTC-USDT","tpslId":"500","newTpTriggerPrice":"0","newSlTriggerPriceType":"mark"})
    );
}

#[test]
fn an_attached_edit_that_moved_the_entry_is_a_typed_error() {
    let mut h = Harness::new();
    attached(&mut h, "0", "live");
    amend(&mut h, OrderType::TakeProfit, Some(66000.0), None);
    let r = h.take("amend-order");
    assert_eq!(
        body(&r),
        serde_json::json!({"instId":"BTC-USDT","orderId":"12","attachAlgoOrders":[{"attachTpslId":"level-1","newTpTriggerPrice":"66000"}]})
    );
    h.respond(
        r,
        r#"{"code":"0","msg":"success","data":{"orderId":"12","code":"0","msg":null}}"#,
    );
    every_read(
        &mut h,
        "order-detail",
        200,
        r#"{"code":"0","data":{"orderId":"12","price":"59000","size":"10","tpTriggerPrice":"66000","slTriggerPrice":"55000","state":"live"}}"#,
    );
    let error = failure(&h).expect("the entry moved");
    assert!(
        error.message.contains("price reads 59000"),
        "{}",
        error.message
    );
}

#[test]
fn an_attached_stop_on_a_partly_filled_entry_is_not_edited_in_place() {
    let mut h = Harness::new();
    attached(&mut h, "2", "partially_filled");
    amend(&mut h, OrderType::StopLoss, Some(56000.0), None);
    assert!(
        !h.pending.iter().any(|r| r.url.contains("amend-order")),
        "a partly filled entry keeps the replacement path"
    );
}

#[test]
fn a_trigger_order_without_legs_amends_its_trigger_in_place() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","algoId":"78","orderType":"trigger","side":"buy","size":"3","triggerPrice":"61000","orderPrice":"60900","triggerPriceType":"mark","marginMode":"isolated","positionSide":"long","state":"live"}]}"#);
    amend(&mut h, OrderType::Conditional, Some(61500.0), None);
    let r = h.take("amend-algo");
    assert_eq!(
        body(&r),
        serde_json::json!({"instId":"BTC-USDT","algoId":"78","newTriggerPrice":"61500"})
    );
    h.respond(
        r,
        r#"{"code":"0","msg":"success","data":{"algoId":"78","code":"0","msg":null}}"#,
    );
    let read = h.take("orders-algo-pending");
    assert!(
        read.url.ends_with("instId=BTC-USDT&algoId=78"),
        "{}",
        read.url
    );
    h.respond(read, r#"{"code":"0","data":[{"algoId":"78","triggerPrice":"61500","orderPrice":"60900","size":"3","state":"live"}]}"#);
    assert!(done(&h), "{:?}", failure(&h).map(|e| e.message));
}

/// A plain resting limit (no attached legs), from the open-orders census.
fn plain(h: &mut Harness, filled: &str, state: &str, kind: &str) {
    h.open_private();
    h.modes();
    h.reply(
        "account/positions",
        &format!("{{\"code\":\"0\",\"data\":[{POSITION}]}}"),
    );
    h.reply(
        "balances",
        r#"{"code":"0","data":[{"currency":"USDT","balance":"1010","available":"1000","frozen":"10"}]}"#,
    );
    h.reply("orders-pending", &format!(r#"{{"code":"0","data":[{{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"{kind}","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"{filled}","price":"60000","state":"{state}"}}]}}"#));
    h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
    for path in ["orders-tpsl-pending", "orders-algo-pending"] {
        h.reply(path, r#"{"code":"0","data":[]}"#);
    }
}

fn limit_status(h: &Harness) -> safe_cex_engine::model::OrderStatus {
    h.e.store().order("12").expect("the limit").status
}

#[test]
fn a_plain_limit_price_move_is_amended_in_place_and_read_back() {
    let mut h = Harness::new();
    plain(&mut h, "0", "live", "limit");
    amend(&mut h, OrderType::Limit, Some(61000.0), None);
    let r = h.take("amend-order");
    assert_eq!(
        body(&r),
        serde_json::json!({"instId":"BTC-USDT","orderId":"12","newPrice":"61000"})
    );
    assert!(!destructive(&h), "the limit is never cancelled");
    h.respond(
        r,
        r#"{"code":"0","msg":"Order modified","data":{"orderId":"12","code":"0","msg":"Order modified"}}"#,
    );
    let read = h.take("order-detail");
    assert!(
        read.url.ends_with("instId=BTC-USDT&orderId=12"),
        "{}",
        read.url
    );
    h.respond(read, r#"{"code":"0","data":{"orderId":"12","price":"61000.000000000000000000","size":"10.000000000000000000","state":"live"}}"#);
    assert!(done(&h), "{:?}", failure(&h).map(|e| e.message));
    assert!(!destructive(&h));
}

/// Live 2026-12-01 (DOGE-USDT): a move past the band answers 102123 and the
/// order keeps resting at its old price with the same orderId.
#[test]
fn a_plain_limit_move_past_the_price_band_is_refused_and_the_order_stays() {
    let mut h = Harness::new();
    plain(&mut h, "0", "live", "limit");
    amend(&mut h, OrderType::Limit, Some(90000.0), None);
    let r = h.take("amend-order");
    assert!(!destructive(&h));
    h.respond(
        r,
        r#"{"code":"102123","msg":"Order maximum buy price is 66000 USDT"}"#,
    );
    let error = failure(&h).expect("the band refusal");
    assert!(
        error.message.contains("unchanged")
            && error
                .message
                .contains("Order maximum buy price is 66000 USDT"),
        "{}",
        error.message
    );
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Rejected));
    assert!(!destructive(&h), "no cancel or re-place follows a refusal");
    assert_eq!(limit_status(&h), safe_cex_engine::model::OrderStatus::Open);
}

/// Live 2026-12-01: a post-only move that would match answers 102060 and the order stays.
#[test]
fn a_post_only_move_that_would_match_is_refused_in_place() {
    let mut h = Harness::new();
    plain(&mut h, "0", "live", "post_only");
    amend(&mut h, OrderType::Limit, Some(70000.0), None);
    let r = h.take("amend-order");
    assert_eq!(
        body(&r),
        serde_json::json!({"instId":"BTC-USDT","orderId":"12","newPrice":"70000"})
    );
    h.respond(
        r,
        r#"{"code":"102060","msg":"Post-only amend rejected, order would immediately match."}"#,
    );
    let error = failure(&h).expect("the post-only refusal");
    assert!(error.message.contains("unchanged"), "{}", error.message);
    assert!(!destructive(&h));
}

/// The 102060 refusal keeps BloFin's text, trailing stop trimmed, and ends with the engine's post-only reason.
#[test]
fn a_post_only_move_refusal_ends_with_the_engine_reason() {
    use safe_cex_engine::error::POST_ONLY_REFUSED;
    let mut h = Harness::new();
    plain(&mut h, "0", "live", "post_only");
    amend(&mut h, OrderType::Limit, Some(70000.0), None);
    let r = h.take("amend-order");
    h.respond(
        r,
        r#"{"code":"102060","msg":"Post-only amend rejected, order would immediately match."}"#,
    );
    let error = failure(&h).expect("the post-only refusal");
    assert!(
        error.message.ends_with(POST_ONLY_REFUSED),
        "{}",
        error.message
    );
    assert!(
        error.message.contains(
            "is unchanged: BloFin refused the edit (102060: Post-only amend rejected, order would immediately match)"
        ),
        "{}",
        error.message
    );
    assert_eq!(
        (error.kind, error.outcome),
        (
            Some(safe_cex_engine::ErrorKind::Rejected),
            Some(safe_cex_engine::Outcome::Rejected)
        )
    );
    assert_eq!(error.venue_code.as_deref(), Some("102060"));
}

/// BloFin's amend-order takes `newSize` as the order's new total ("for partially
/// filled orders, must not be less than the filled size"): a resize is edited in
/// place and read back, never cancelled first (Sentry ECJ: a cancel-then-place
/// resize lost the order when its post-cancel check failed).
#[test]
fn a_plain_limit_resize_is_amended_in_place_and_read_back() {
    let mut h = Harness::new();
    plain(&mut h, "0", "live", "limit");
    amend(&mut h, OrderType::Limit, Some(61000.0), Some(12.0));
    let r = h.take("amend-order");
    assert_eq!(
        body(&r),
        serde_json::json!({"instId":"BTC-USDT","orderId":"12","newPrice":"61000","newSize":"12"})
    );
    assert!(!destructive(&h), "a resize never cancels the limit");
    h.respond(
        r,
        r#"{"code":"0","msg":"Order modified","data":{"orderId":"12","code":"0","msg":"Order modified"}}"#,
    );
    h.reply("order-detail", r#"{"code":"0","data":{"orderId":"12","price":"61000","size":"12","filledSize":"0","state":"live"}}"#);
    assert!(done(&h), "{:?}", failure(&h).map(|e| e.message));
    let row = stored(&h, "12");
    assert_eq!((row.price, row.amount), (61000.0, 0.012));
    assert!(!destructive(&h));
}

/// An accepted resize whose order reads back at its old size is unconfirmed, not lost.
#[test]
fn a_resize_that_reads_back_at_the_old_size_is_unconfirmed() {
    let mut h = Harness::new();
    plain(&mut h, "0", "live", "limit");
    amend(&mut h, OrderType::Limit, None, Some(12.0));
    h.reply(
        "amend-order",
        r#"{"code":"0","msg":"Order modified","data":{"orderId":"12","code":"0","msg":"Order modified"}}"#,
    );
    every_read(
        &mut h,
        "order-detail",
        200,
        r#"{"code":"0","data":{"orderId":"12","price":"60000","size":"10","state":"live"}}"#,
    );
    let error = failure(&h).expect("the size did not move");
    assert!(error.message.contains("size reads 10"), "{}", error.message);
    assert!(!destructive(&h));
}

/// A refused resize leaves the limit resting as it was.
#[test]
fn a_refused_resize_leaves_the_limit_resting() {
    let mut h = Harness::new();
    plain(&mut h, "0", "live", "limit");
    amend(&mut h, OrderType::Limit, None, Some(12.0));
    h.reply(
        "amend-order",
        r#"{"code":"102123","msg":"Order maximum buy price is 66000 USDT"}"#,
    );
    let error = failure(&h).expect("the refusal");
    assert!(error.message.contains("unchanged"), "{}", error.message);
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Rejected));
    assert!(!destructive(&h), "no cancel or re-place follows a refusal");
    assert_eq!(limit_status(&h), safe_cex_engine::model::OrderStatus::Open);
}

/// The caller restating the current total is a price move, filled or not.
#[test]
fn a_price_move_restating_the_total_is_amended_in_place() {
    for (filled, state) in [("0", "live"), ("2", "partially_filled")] {
        let mut h = Harness::new();
        plain(&mut h, filled, state, "limit");
        amend(&mut h, OrderType::Limit, Some(61000.0), Some(10.0));
        let r = h.take("amend-order");
        assert_eq!(
            body(&r),
            serde_json::json!({"instId":"BTC-USDT","orderId":"12","newPrice":"61000"}),
            "{state}"
        );
        assert!(!destructive(&h));
    }
}

#[test]
fn a_partly_filled_plain_limit_moves_its_price_in_place() {
    let mut h = Harness::new();
    plain(&mut h, "2", "partially_filled", "limit");
    amend(&mut h, OrderType::Limit, Some(61000.0), None);
    let r = h.take("amend-order");
    assert_eq!(
        body(&r),
        serde_json::json!({"instId":"BTC-USDT","orderId":"12","newPrice":"61000"})
    );
    assert!(!destructive(&h));
}

/// A partly filled limit's resize sends the new total, which counts its fills.
#[test]
fn a_partly_filled_plain_limit_resize_sends_the_new_total_in_place() {
    let mut h = Harness::new();
    plain(&mut h, "2", "partially_filled", "limit");
    amend(&mut h, OrderType::Limit, None, Some(12.0));
    let r = h.take("amend-order");
    assert_eq!(
        body(&r),
        serde_json::json!({"instId":"BTC-USDT","orderId":"12","newSize":"12"})
    );
    assert!(!destructive(&h));
    h.respond(
        r,
        r#"{"code":"0","msg":"Order modified","data":{"orderId":"12","code":"0","msg":"Order modified"}}"#,
    );
    h.reply("order-detail", r#"{"code":"0","data":{"orderId":"12","price":"60000","size":"12","filledSize":"2","state":"partially_filled"}}"#);
    assert!(done(&h), "{:?}", failure(&h).map(|e| e.message));
    let row = stored(&h, "12");
    assert_eq!(row.amount, 0.012);
    assert!((row.remaining - 0.01).abs() < 1e-12, "{}", row.remaining);
}

/// A total at or below what has filled is refused before anything is sent.
#[test]
fn a_resize_to_no_more_than_the_filled_size_is_not_sent() {
    let mut h = Harness::new();
    plain(&mut h, "2", "partially_filled", "limit");
    amend(&mut h, OrderType::Limit, None, Some(2.0));
    let error = failure(&h).expect("the refusal");
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::NotSent));
    assert!(
        error.message.contains("already filled"),
        "{}",
        error.message
    );
    assert!(
        !h.pending.iter().any(|r| r.url.contains("amend-order")) && !destructive(&h),
        "nothing is sent"
    );
    assert_eq!(limit_status(&h), safe_cex_engine::model::OrderStatus::Open);
}

fn legs_rest(h: &Harness) -> bool {
    [OrderType::TakeProfit, OrderType::StopLoss]
        .iter()
        .all(|kind| {
            h.e.store()
                .orders()
                .iter()
                .any(|o| o.kind == *kind && o.status == safe_cex_engine::model::OrderStatus::Open)
        })
}

/// TEAL-247: amend-order moves the price of "a single limit order" and leaves its
/// attached TP/SL as they are (live 2026-12-03, DOGE-USDT): the entry is never
/// cancelled, and the read-back must still show both legs.
#[test]
fn an_entry_with_attached_legs_moves_its_price_in_place_and_reads_back_its_legs() {
    let mut h = Harness::new();
    attached(&mut h, "0", "live");
    amend(&mut h, OrderType::Limit, Some(61000.0), None);
    let r = h.take("amend-order");
    assert_eq!(
        body(&r),
        serde_json::json!({"instId":"BTC-USDT","orderId":"12","newPrice":"61000"})
    );
    assert!(!destructive(&h), "the entry is never cancelled");
    h.respond(
        r,
        r#"{"code":"0","msg":"Order modified","data":{"orderId":"12","code":"0","msg":"Order modified"}}"#,
    );
    let read = h.take("order-detail");
    assert!(
        read.url.ends_with("instId=BTC-USDT&orderId=12"),
        "{}",
        read.url
    );
    h.respond(read, r#"{"code":"0","data":{"orderId":"12","price":"61000.000000000000000000","size":"10.000000000000000000","tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"55000","slOrderPrice":"-1","state":"live"}}"#);
    assert!(done(&h), "{:?}", failure(&h).map(|e| e.message));
    assert!(!destructive(&h));
    assert_eq!(stored(&h, "12").price, 61000.0);
    assert!(legs_rest(&h));
}

/// Live 2026-12-03 (DOGE-USDT, entry with TP 0.07 and SL 0.045): a move past the
/// band answered 102123 and the entry kept its price and both legs.
#[test]
fn an_attached_entry_move_past_the_price_band_is_refused_and_everything_stays() {
    let mut h = Harness::new();
    attached(&mut h, "0", "live");
    amend(&mut h, OrderType::Limit, Some(90000.0), None);
    let r = h.take("amend-order");
    h.respond(
        r,
        r#"{"code":"102123","msg":"Order maximum buy price is 66000 USDT"}"#,
    );
    let error = failure(&h).expect("the band refusal");
    assert!(
        error.message.contains("BTCUSDT limit order is unchanged")
            && error
                .message
                .contains("Order maximum buy price is 66000 USDT"),
        "{}",
        error.message
    );
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Rejected));
    assert!(!destructive(&h), "no cancel or re-place follows a refusal");
    assert_eq!(limit_status(&h), safe_cex_engine::model::OrderStatus::Open);
    assert!(legs_rest(&h));
}

/// Live 2026-12-03: an in-band move past the attached stop answered 102051 ("stop
/// loss trigger price should be lower than the order price") and nothing changed.
/// Cancelled first, the same refusal of the replacement lost the entry.
#[test]
fn an_attached_entry_move_past_its_stop_is_refused_in_place() {
    let mut h = Harness::new();
    attached(&mut h, "0", "live");
    amend(&mut h, OrderType::Limit, Some(54000.0), None);
    let r = h.take("amend-order");
    h.respond(
        r,
        r#"{"code":"102051","msg":"stop loss trigger price should be lower than the order price"}"#,
    );
    let error = failure(&h).expect("the leg refusal");
    assert!(error.message.contains("unchanged"), "{}", error.message);
    assert_eq!(error.outcome, Some(safe_cex_engine::Outcome::Rejected));
    assert!(!destructive(&h));
    assert!(legs_rest(&h));
}

/// Live 2026-12-03: an entry holding only its take profit reads back its absent
/// stop as `""`, which matches no stop.
#[test]
fn an_entry_with_one_attached_leg_reads_back_the_absent_leg_as_none() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"0","price":"60000","state":"live","tpTriggerPrice":"65000","tpOrderPrice":"-1"}]}"#);
    amend(&mut h, OrderType::Limit, Some(61000.0), None);
    h.reply(
        "amend-order",
        r#"{"code":"0","msg":"Order modified","data":{"orderId":"12","code":"0","msg":"Order modified"}}"#,
    );
    h.reply("order-detail", r#"{"code":"0","data":{"orderId":"12","price":"61000.000000000000000000","size":"10.000000000000000000","tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"","slOrderPrice":"","state":"live"}}"#);
    assert!(done(&h), "{:?}", failure(&h).map(|e| e.message));
    assert!(!destructive(&h));
}

/// An accepted move whose read-back lost a leg is unconfirmed: never re-sent or replaced.
#[test]
fn an_attached_entry_move_that_reads_back_without_a_leg_is_unknown() {
    let mut h = Harness::new();
    attached(&mut h, "0", "live");
    amend(&mut h, OrderType::Limit, Some(61000.0), None);
    let r = h.take("amend-order");
    h.respond(
        r,
        r#"{"code":"0","msg":"Order modified","data":{"orderId":"12","code":"0","msg":"Order modified"}}"#,
    );
    every_read(
        &mut h,
        "order-detail",
        200,
        r#"{"code":"0","data":{"orderId":"12","price":"61000","size":"10","tpTriggerPrice":"65000","slTriggerPrice":"","state":"live"}}"#,
    );
    let error = failure(&h).expect("the lost leg");
    assert!(
        error.message.contains("does not read as edited")
            && error.message.contains("slTriggerPrice reads 0"),
        "{}",
        error.message
    );
    // The accepted edit leaves no NotSent or Rejected outcome.
    assert_eq!(error.kind, Some(safe_cex_engine::ErrorKind::Internal));
    assert_eq!(error.outcome, None);
    assert!(!h.pending.iter().any(|r| r.url.contains("amend-order")));
    assert!(!destructive(&h));
}

/// Sends the attached entry's move, acknowledges it and answers its read with `detail`.
fn attached_move_reads(h: &mut Harness, detail: &str) {
    amend(h, OrderType::Limit, Some(61000.0), None);
    let r = h.take("amend-order");
    h.respond(
        r,
        r#"{"code":"0","msg":"Order modified","data":{"orderId":"12","code":"0","msg":"Order modified"}}"#,
    );
    every_read(h, "order-detail", 200, detail);
}

fn unconfirmed(h: &Harness, reason: &str) {
    let error = failure(h).expect("an unconfirmed edit");
    assert!(
        error.message.contains("does not read as edited") && error.message.contains(reason),
        "{}",
        error.message
    );
    assert_eq!(error.kind, Some(safe_cex_engine::ErrorKind::Internal));
    assert_eq!(error.outcome, None);
    assert!(!h.pending.iter().any(|r| r.url.contains("amend-order")));
    assert!(!destructive(h));
}

/// A leg that reads back with another execution price no longer protects as stored.
#[test]
fn an_attached_entry_move_whose_leg_reads_another_execution_price_is_unknown() {
    let mut h = Harness::new();
    attached(&mut h, "0", "live");
    attached_move_reads(
        &mut h,
        r#"{"code":"0","data":{"orderId":"12","price":"61000","size":"10","tpTriggerPrice":"65000","tpOrderPrice":"64900","slTriggerPrice":"55000","slOrderPrice":"-1","state":"live"}}"#,
    );
    unconfirmed(&h, "tpOrderPrice reads 64900");
}

/// A stored trigger reference must read back unchanged.
#[test]
fn an_attached_entry_move_whose_leg_reads_another_trigger_type_is_unknown() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"0","price":"60000","state":"live","tpTriggerPrice":"65000","tpOrderPrice":"-1","tpTriggerPriceType":"last","slTriggerPrice":"55000","slOrderPrice":"-1","slTriggerPriceType":"last"}]}"#);
    attached_move_reads(
        &mut h,
        r#"{"code":"0","data":{"orderId":"12","price":"61000","size":"10","tpTriggerPrice":"65000","tpOrderPrice":"-1","tpTriggerPriceType":"last","slTriggerPrice":"55000","slOrderPrice":"-1","slTriggerPriceType":"mark","state":"live"}}"#,
    );
    unconfirmed(&h, "slTriggerPriceType reads \"mark\"");
}

/// A leg source carried over a row that omitted it (TEAL-755) is not proof material: a
/// read that omits it too confirms the edit, as master did once the row dropped it.
#[test]
fn an_attached_entry_move_confirms_when_the_read_omits_a_carried_source() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    let row = |sources: &str| {
        format!(
            r#"{{"arg":{{"channel":"orders"}},"data":[{{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"0","price":"60000","state":"live","tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"55000","slOrderPrice":"-1"{sources}}}]}}"#
        )
    };
    h.ws(&row(
        r#","tpTriggerPriceType":"last","slTriggerPriceType":"mark""#,
    ));
    h.ws(&row(""));
    attached_move_reads(
        &mut h,
        r#"{"code":"0","data":{"orderId":"12","price":"61000","size":"10","tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"55000","slOrderPrice":"-1","state":"live"}}"#,
    );
    assert!(done(&h), "{:?}", failure(&h).map(|e| e.message));
}

/// A read that lists the legs under `attachAlgoOrders`, as a census row can, confirms too.
#[test]
fn an_attached_entry_move_reads_legs_listed_as_attachments() {
    let mut h = Harness::new();
    attached(&mut h, "0", "live");
    attached_move_reads(
        &mut h,
        r#"{"code":"0","data":{"orderId":"12","price":"61000","size":"10","state":"live","attachAlgoOrders":[{"tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"55000","slOrderPrice":"-1"}]}}"#,
    );
    assert!(done(&h), "{:?}", failure(&h).map(|e| e.message));
    assert_eq!(stored(&h, "12").price, 61000.0);
    assert!(legs_rest(&h));
}

/// A partly filled entry's price move is in place too: only `newPrice` is sent.
#[test]
fn a_partly_filled_attached_entry_moves_its_price_in_place() {
    let mut h = Harness::new();
    attached(&mut h, "2", "partially_filled");
    amend(&mut h, OrderType::Limit, Some(61000.0), Some(10.0));
    let r = h.take("amend-order");
    assert_eq!(
        body(&r),
        serde_json::json!({"instId":"BTC-USDT","orderId":"12","newPrice":"61000"})
    );
    assert!(!destructive(&h));
}

/// A resize of an entry with legs is edited in place, and its legs must read back as stored.
#[test]
fn an_attached_entry_resize_is_amended_in_place_and_reads_back_its_legs() {
    let mut h = Harness::new();
    attached(&mut h, "0", "live");
    amend(&mut h, OrderType::Limit, None, Some(12.0));
    let r = h.take("amend-order");
    assert_eq!(
        body(&r),
        serde_json::json!({"instId":"BTC-USDT","orderId":"12","newSize":"12"})
    );
    assert!(!destructive(&h), "the entry is never cancelled");
    h.respond(
        r,
        r#"{"code":"0","msg":"Order modified","data":{"orderId":"12","code":"0","msg":"Order modified"}}"#,
    );
    h.reply("order-detail", r#"{"code":"0","data":{"orderId":"12","price":"60000","size":"12","tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"55000","slOrderPrice":"-1","state":"live"}}"#);
    assert!(done(&h), "{:?}", failure(&h).map(|e| e.message));
    assert_eq!(stored(&h, "12").amount, 0.012);
    assert!(legs_rest(&h));
}

fn result(h: &Harness) -> Option<String> {
    h.actions.iter().find_map(|a| match a {
        Action::Notice(Notice::CommandDone { command: 7, result }) => Some(result.clone()),
        _ => None,
    })
}

/// TEAL-215: a proven in-place edit reports the order it kept. The hosted DELEGATED
/// receipt settles an ID-less ordinary amend as Unknown ("couldn't confirm").
#[test]
fn a_proven_limit_amend_reports_the_order_it_kept() {
    let mut h = Harness::new();
    plain(&mut h, "0", "live", "limit");
    amend(&mut h, OrderType::Limit, Some(61000.0), None);
    h.reply(
        "amend-order",
        r#"{"code":"0","msg":"Order modified","data":{"orderId":"12","code":"0","msg":"Order modified"}}"#,
    );
    h.reply("order-detail", r#"{"code":"0","data":{"orderId":"12","price":"61000.000000000000000000","size":"10.000000000000000000","state":"live"}}"#);
    assert_eq!(
        result(&h).as_deref(),
        Some(r#"["12"]"#),
        "{:?}",
        failure(&h).map(|e| e.message)
    );
}

#[test]
fn a_proven_attached_stop_edit_reports_the_leg_it_kept() {
    let mut h = Harness::new();
    attached(&mut h, "0", "live");
    let leg =
        h.e.store()
            .orders()
            .iter()
            .find(|o| o.kind == OrderType::StopLoss)
            .unwrap()
            .id
            .clone();
    amend(&mut h, OrderType::StopLoss, Some(56000.0), None);
    h.reply(
        "amend-order",
        r#"{"code":"0","msg":"success","data":{"orderId":"12","code":"0","msg":null}}"#,
    );
    h.reply("order-detail", r#"{"code":"0","data":{"orderId":"12","price":"60000","size":"10","tpTriggerPrice":"65000","slTriggerPrice":"56000","state":"live"}}"#);
    assert_eq!(
        result(&h),
        Some(serde_json::to_string(&[leg]).unwrap()),
        "{:?}",
        failure(&h).map(|e| e.message)
    );
}

#[test]
fn a_proven_tpsl_edit_reports_the_leg_it_kept() {
    let mut h = Harness::new();
    bracket(&mut h);
    let leg =
        h.e.store()
            .orders()
            .iter()
            .find(|o| o.kind == OrderType::StopLoss)
            .unwrap()
            .id
            .clone();
    amend(&mut h, OrderType::StopLoss, Some(56000.0), None);
    h.reply(
        "amend-tpsl",
        r#"{"code":"0","msg":"success","data":{"tpslId":"500","code":"0","msg":null}}"#,
    );
    h.reply("orders-tpsl-pending", r#"{"code":"0","data":[{"tpslId":"500","tpTriggerPrice":"65000","slTriggerPrice":"56000","size":"4","state":"live"}]}"#);
    assert_eq!(
        result(&h),
        Some(serde_json::to_string(&[leg]).unwrap()),
        "{:?}",
        failure(&h).map(|e| e.message)
    );
}

/// An accepted edit that does not read back reports no id: the outcome stays unconfirmed.
#[test]
fn an_unverified_limit_amend_reports_no_order() {
    let mut h = Harness::new();
    plain(&mut h, "0", "live", "limit");
    amend(&mut h, OrderType::Limit, Some(61000.0), None);
    h.reply(
        "amend-order",
        r#"{"code":"0","msg":"Order modified","data":{"orderId":"12","code":"0","msg":"Order modified"}}"#,
    );
    every_read(
        &mut h,
        "order-detail",
        200,
        r#"{"code":"0","data":{"orderId":"12","price":"60000","size":"10","state":"live"}}"#,
    );
    let error = failure(&h).expect("the edit did not read back");
    assert!(
        error
            .partial
            .as_ref()
            .is_none_or(|p| p.order_ids.is_empty()),
        "{:?}",
        error.partial
    );
}

/// The private socket drops: no order frame will follow the edit.
fn socket_down(h: &mut Harness) {
    let socket = h.private;
    h.handle(h.now, Event::WsClosed { socket, code: 1006 });
    h.collect();
}
fn stored(h: &Harness, id: &str) -> safe_cex_engine::model::Order {
    h.e.store().order(id).expect("the stored row").clone()
}

/// TEAL-216: an edit proven by its ack and read-back moves the stored row at once,
/// so a down private socket does not leave the old price on screen.
#[test]
fn a_proven_limit_amend_moves_the_stored_row_with_the_socket_down() {
    let mut h = Harness::new();
    plain(&mut h, "0", "live", "limit");
    socket_down(&mut h);
    amend(&mut h, OrderType::Limit, Some(61000.0), None);
    h.reply(
        "amend-order",
        r#"{"code":"0","msg":"Order modified","data":{"orderId":"12","code":"0","msg":"Order modified"}}"#,
    );
    h.reply(
        "order-detail",
        r#"{"code":"0","data":{"orderId":"12","price":"61000","size":"10","state":"live"}}"#,
    );
    assert!(done(&h), "{:?}", failure(&h).map(|e| e.message));
    let row = stored(&h, "12");
    assert_eq!(row.price, 61000.0);
    assert!((row.amount - 0.01).abs() < 1e-12, "{}", row.amount);
}

/// An edit that does not read back leaves the stored row as it was.
#[test]
fn an_unproven_limit_amend_leaves_the_stored_row() {
    let mut h = Harness::new();
    plain(&mut h, "0", "live", "limit");
    socket_down(&mut h);
    amend(&mut h, OrderType::Limit, Some(61000.0), None);
    h.reply(
        "amend-order",
        r#"{"code":"0","msg":"Order modified","data":{"orderId":"12","code":"0","msg":"Order modified"}}"#,
    );
    every_read(
        &mut h,
        "order-detail",
        200,
        r#"{"code":"0","data":{"orderId":"12","price":"60000","size":"10","state":"live"}}"#,
    );
    assert!(failure(&h).is_some());
    assert_eq!(stored(&h, "12").price, 60000.0);
}

/// A frame the socket sent before the edit cannot move the row back; a frame
/// showing the edit reconciles it, and a later edit made elsewhere still lands.
#[test]
fn a_stale_frame_never_moves_a_proven_amend_back() {
    let mut h = Harness::new();
    plain(&mut h, "0", "live", "limit");
    amend(&mut h, OrderType::Limit, Some(61000.0), None);
    h.reply(
        "amend-order",
        r#"{"code":"0","msg":"Order modified","data":{"orderId":"12","code":"0","msg":"Order modified"}}"#,
    );
    h.reply(
        "order-detail",
        r#"{"code":"0","data":{"orderId":"12","price":"61000","size":"10","state":"live"}}"#,
    );
    assert!(done(&h), "{:?}", failure(&h).map(|e| e.message));
    let frame = |price: &str, filled: &str, state: &str| {
        format!(
            r#"{{"arg":{{"channel":"orders"}},"data":[{{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"{filled}","price":"{price}","state":"{state}"}}]}}"#
        )
    };
    h.ws(&frame("60000", "0", "live"));
    assert_eq!(stored(&h, "12").price, 61000.0, "a pre-edit frame is stale");
    h.ws(&frame("61000", "2", "partially_filled"));
    let row = stored(&h, "12");
    assert_eq!(row.price, 61000.0);
    assert!((row.filled - 0.002).abs() < 1e-12, "{}", row.filled);
    h.ws(&frame("61000", "2", "partially_filled"));
    assert_eq!(
        stored(&h, "12").price,
        61000.0,
        "a repeated frame is idempotent"
    );
    h.ws(&frame("60000", "2", "partially_filled"));
    assert_eq!(
        stored(&h, "12").price,
        60000.0,
        "once the socket showed the edit, a later price is a newer edit"
    );
}

#[test]
fn a_proven_tpsl_edit_moves_its_legs_and_the_next_edit_reads_back_against_it() {
    let mut h = Harness::new();
    bracket(&mut h);
    socket_down(&mut h);
    let leg = |h: &Harness, kind: OrderType| {
        h.e.store()
            .orders()
            .iter()
            .find(|o| o.kind == kind)
            .unwrap()
            .clone()
    };
    amend(&mut h, OrderType::StopLoss, Some(56000.0), None);
    h.reply(
        "amend-tpsl",
        r#"{"code":"0","msg":"success","data":{"tpslId":"500","code":"0","msg":null}}"#,
    );
    h.reply("orders-tpsl-pending", r#"{"code":"0","data":[{"tpslId":"500","tpTriggerPrice":"65000","slTriggerPrice":"56000","size":"4","state":"live"}]}"#);
    assert!(done(&h), "{:?}", failure(&h).map(|e| e.message));
    assert_eq!(leg(&h, OrderType::StopLoss).price, 56000.0);
    assert_eq!(leg(&h, OrderType::TakeProfit).price, 65000.0);
    h.actions.clear();
    // The take-profit edit must expect the stop it now reads, not the one it replaced.
    amend(&mut h, OrderType::TakeProfit, None, Some(3.0));
    h.reply(
        "amend-tpsl",
        r#"{"code":"0","msg":"success","data":{"tpslId":"500","code":"0","msg":null}}"#,
    );
    h.reply("orders-tpsl-pending", r#"{"code":"0","data":[{"tpslId":"500","tpTriggerPrice":"65000","slTriggerPrice":"56000","size":"3","state":"live"}]}"#);
    assert!(done(&h), "{:?}", failure(&h).map(|e| e.message));
    for kind in [OrderType::StopLoss, OrderType::TakeProfit] {
        let row = leg(&h, kind);
        assert!(
            (row.amount - 0.003).abs() < 1e-12,
            "{kind:?} {}",
            row.amount
        );
        assert!(
            (row.remaining - 0.003).abs() < 1e-12,
            "{kind:?} {}",
            row.remaining
        );
    }
}

#[test]
fn a_proven_attached_stop_edit_moves_its_leg() {
    let mut h = Harness::new();
    attached(&mut h, "0", "live");
    socket_down(&mut h);
    let id = |h: &Harness, kind: OrderType| {
        h.e.store()
            .orders()
            .iter()
            .find(|o| o.kind == kind)
            .unwrap()
            .id
            .clone()
    };
    let (sl, tp) = (id(&h, OrderType::StopLoss), id(&h, OrderType::TakeProfit));
    amend(&mut h, OrderType::StopLoss, Some(56000.0), None);
    h.reply(
        "amend-order",
        r#"{"code":"0","msg":"success","data":{"orderId":"12","code":"0","msg":null}}"#,
    );
    h.reply("order-detail", r#"{"code":"0","data":{"orderId":"12","price":"60000","size":"10","tpTriggerPrice":"65000","slTriggerPrice":"56000","state":"live"}}"#);
    assert!(done(&h), "{:?}", failure(&h).map(|e| e.message));
    assert_eq!(stored(&h, &sl).price, 56000.0);
    h.actions.clear();
    amend(&mut h, OrderType::TakeProfit, Some(66000.0), None);
    h.reply(
        "amend-order",
        r#"{"code":"0","msg":"success","data":{"orderId":"12","code":"0","msg":null}}"#,
    );
    h.reply("order-detail", r#"{"code":"0","data":{"orderId":"12","price":"60000","size":"10","tpTriggerPrice":"66000","slTriggerPrice":"56000","state":"live"}}"#);
    assert!(done(&h), "{:?}", failure(&h).map(|e| e.message));
    assert_eq!(stored(&h, &tp).price, 66000.0);
    assert_eq!(stored(&h, &sl).price, 56000.0);
}

#[test]
fn a_proven_trigger_edit_moves_its_trigger_and_size() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","algoId":"78","orderType":"trigger","side":"buy","size":"3","triggerPrice":"61000","orderPrice":"60900","triggerPriceType":"mark","marginMode":"isolated","positionSide":"long","state":"live"}]}"#);
    socket_down(&mut h);
    amend(&mut h, OrderType::Conditional, Some(61500.0), Some(2.0));
    h.reply(
        "amend-algo",
        r#"{"code":"0","msg":"success","data":{"algoId":"78","code":"0","msg":null}}"#,
    );
    h.reply("orders-algo-pending", r#"{"code":"0","data":[{"algoId":"78","triggerPrice":"61500","orderPrice":"60900","size":"2","state":"live"}]}"#);
    assert!(done(&h), "{:?}", failure(&h).map(|e| e.message));
    let row = stored(&h, "78");
    assert_eq!(row.price, 61500.0);
    assert!((row.amount - 0.002).abs() < 1e-12, "{}", row.amount);
}

#[test]
fn a_stale_tpsl_frame_keeps_a_proven_stop() {
    let mut h = Harness::new();
    bracket(&mut h);
    amend(&mut h, OrderType::StopLoss, Some(56000.0), None);
    h.reply(
        "amend-tpsl",
        r#"{"code":"0","msg":"success","data":{"tpslId":"500","code":"0","msg":null}}"#,
    );
    h.reply("orders-tpsl-pending", r#"{"code":"0","data":[{"tpslId":"500","tpTriggerPrice":"65000","slTriggerPrice":"56000","size":"4","state":"live"}]}"#);
    assert!(done(&h), "{:?}", failure(&h).map(|e| e.message));
    let frame = |sl: &str| {
        format!(
            r#"{{"arg":{{"channel":"orders-algo"}},"data":[{{"instId":"BTC-USDT","tpslId":"500","side":"sell","size":"4","marginMode":"cross","positionSide":"net","tpTriggerPrice":"65000","tpOrderPrice":"-1","tpTriggerPriceType":"last","slTriggerPrice":"{sl}","slOrderPrice":"-1","slTriggerPriceType":"last","state":"live"}}]}}"#
        )
    };
    h.ws(&frame("55000"));
    assert_eq!(stored(&h, "500__stop_loss").price, 56000.0);
    h.ws(&frame("56000"));
    assert_eq!(stored(&h, "500__stop_loss").price, 56000.0);
    h.ws(&frame("57000"));
    assert_eq!(
        stored(&h, "500__stop_loss").price,
        57000.0,
        "after the socket showed the edit, a new stop is a newer edit"
    );
}

fn limit_frame(price: &str, filled: &str, state: &str) -> String {
    format!(
        r#"{{"arg":{{"channel":"orders"}},"data":[{{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"{filled}","price":"{price}","state":"{state}"}}]}}"#
    )
}
fn prove_limit_amend(h: &mut Harness, price: &str) {
    h.actions.clear();
    amend(h, OrderType::Limit, Some(price.parse().unwrap()), None);
    h.reply(
        "amend-order",
        r#"{"code":"0","msg":"Order modified","data":{"orderId":"12","code":"0","msg":"Order modified"}}"#,
    );
    h.reply(
        "order-detail",
        &format!(r#"{{"code":"0","data":{{"orderId":"12","price":"{price}","size":"10","state":"live"}}}}"#),
    );
    assert!(done(h), "{:?}", failure(h).map(|e| e.message));
}

/// Two proven edits before any frame: frames from before either one are stale.
#[test]
fn frames_older_than_any_unreconciled_amend_are_stale() {
    let mut h = Harness::new();
    plain(&mut h, "0", "live", "limit");
    prove_limit_amend(&mut h, "61000");
    prove_limit_amend(&mut h, "62000");
    for old in ["60000", "61000"] {
        h.ws(&limit_frame(old, "0", "live"));
        assert_eq!(stored(&h, "12").price, 62000.0, "the {old} frame is stale");
    }
    h.ws(&limit_frame("62000", "0", "live"));
    h.ws(&limit_frame("60000", "0", "live"));
    assert_eq!(
        stored(&h, "12").price,
        60000.0,
        "after the edit shows, it is newer"
    );
}

/// A stale frame keeps the proven price but still carries its fill progress.
#[test]
fn a_stale_partial_fill_frame_keeps_the_price_and_takes_the_fill() {
    let mut h = Harness::new();
    plain(&mut h, "0", "live", "limit");
    prove_limit_amend(&mut h, "61000");
    h.ws(&limit_frame("60000", "2", "partially_filled"));
    let row = stored(&h, "12");
    assert_eq!(row.price, 61000.0);
    assert!((row.filled - 0.002).abs() < 1e-12, "{}", row.filled);
    assert!((row.remaining - 0.008).abs() < 1e-12, "{}", row.remaining);
    let extra = row.extra.expect("native sizes");
    assert_eq!(extra.filled_in_placement_units, Some(2.0));
    assert_eq!(extra.remaining_native, Some(8.0));
}

/// The entry's own frame carries its attached triggers, which a later replacement
/// re-attaches: one sent before the stop edit must not put the old stop back.
#[test]
fn a_stale_entry_frame_keeps_the_proven_stop_for_a_later_replacement() {
    let mut h = Harness::new();
    attached(&mut h, "0", "live");
    amend(&mut h, OrderType::StopLoss, Some(56000.0), None);
    h.reply(
        "amend-order",
        r#"{"code":"0","msg":"success","data":{"orderId":"12","code":"0","msg":null}}"#,
    );
    h.reply("order-detail", r#"{"code":"0","data":{"orderId":"12","price":"60000","size":"10","tpTriggerPrice":"65000","slTriggerPrice":"56000","state":"live"}}"#);
    assert!(done(&h), "{:?}", failure(&h).map(|e| e.message));
    h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"0","price":"60000","state":"live","tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"55000","slOrderPrice":"-1"}]}"#);
    // Once the entry part-fills, a take-profit edit goes through the guarded
    // replacement, which re-attaches the stop from the stored leg.
    h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"4","price":"60000","state":"partially_filled","tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"55000","slOrderPrice":"-1"}]}"#);
    h.e.store_mut().update_ticker("BTCUSDT", |t| {
        t.mark = 60010.0;
        t.last = 60005.0;
        t.index = 60000.0;
    });
    h.actions.clear();
    amend(&mut h, OrderType::TakeProfit, Some(66000.0), None);
    h.reply(
        "cancel-batch-orders",
        r#"{"code":"0","data":[{"orderId":"12","code":"0","msg":null}]}"#,
    );
    let timer = h
        .actions
        .iter()
        .rev()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms == h.now + 350.0 => Some(*timer),
            _ => None,
        })
        .expect("the post-cancel pause");
    let at = h.now + 350.0;
    h.handle(at, Event::TimerFired { timer });
    h.collect();
    h.reply("order-detail", r#"{"code":"0","data":{"instId":"BTC-USDT","orderId":"12","state":"partially_canceled","filledSize":"4"}}"#);
    let replacement = h.take("batch-orders");
    let legs = &body(&replacement)[0];
    assert!(legs.get("attachAlgoOrders").is_none(), "{legs}");
    assert_eq!(
        (&legs["slTriggerPrice"], &legs["tpTriggerPrice"]),
        (&serde_json::json!("56000"), &serde_json::json!("66000"))
    );
}

/// An order the venue ended keeps the row it ended with, whatever the fence holds.
#[test]
fn a_terminal_frame_applies_while_an_amend_is_fenced() {
    let mut h = Harness::new();
    plain(&mut h, "0", "live", "limit");
    prove_limit_amend(&mut h, "61000");
    h.ws(&limit_frame("60000", "10", "filled"));
    assert_eq!(
        limit_status(&h),
        safe_cex_engine::model::OrderStatus::Closed
    );
}

/// A size-only edit fences the amount alone.
#[test]
fn a_stale_frame_never_moves_a_proven_size_back() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    let frame = |size: &str| {
        format!(
            r#"{{"arg":{{"channel":"orders-algo"}},"data":[{{"instId":"BTC-USDT","algoId":"78","orderType":"trigger","side":"buy","size":"{size}","triggerPrice":"61000","orderPrice":"60900","triggerPriceType":"mark","marginMode":"isolated","positionSide":"long","state":"live"}}]}}"#
        )
    };
    h.ws(&frame("3"));
    amend(&mut h, OrderType::Conditional, None, Some(2.0));
    h.reply(
        "amend-algo",
        r#"{"code":"0","msg":"success","data":{"algoId":"78","code":"0","msg":null}}"#,
    );
    h.reply("orders-algo-pending", r#"{"code":"0","data":[{"algoId":"78","triggerPrice":"61000","orderPrice":"60900","size":"2","state":"live"}]}"#);
    assert!(done(&h), "{:?}", failure(&h).map(|e| e.message));
    let amount = |h: &Harness| stored(h, "78").amount;
    h.ws(&frame("3"));
    assert!((amount(&h) - 0.002).abs() < 1e-12, "stale: {}", amount(&h));
    h.ws(&frame("2"));
    h.ws(&frame("4"));
    assert!((amount(&h) - 0.004).abs() < 1e-12, "newer: {}", amount(&h));
}

/// Fires the 2 s census a private frame schedules.
fn fire_census(h: &mut Harness) {
    let due = h.now + 2_000.0;
    let timer = h
        .actions
        .iter()
        .rev()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms == due => Some(*timer),
            _ => None,
        })
        .expect("the frame's census timer");
    h.now = due;
    h.handle(due, Event::TimerFired { timer });
    h.collect();
}
fn answer_census(h: &mut Harness, price: &str) {
    h.reply("orders-pending", &format!(r#"{{"code":"0","data":[{{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"0","price":"{price}","state":"live"}}]}}"#));
    h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
    for path in ["orders-tpsl-pending", "orders-algo-pending"] {
        h.reply(path, r#"{"code":"0","data":[]}"#);
    }
}

/// A census read before the edit cannot commit its old price; one read after it
/// that shows the edit keeps the fence, so a stale frame still cannot move it back.
#[test]
fn a_census_from_before_the_amend_cannot_move_it_back() {
    let mut h = Harness::new();
    plain(&mut h, "0", "live", "limit");
    h.actions.clear();
    h.ws(&limit_frame("60000", "0", "live"));
    fire_census(&mut h);
    prove_limit_amend(&mut h, "61000");
    answer_census(&mut h, "60000");
    assert_eq!(stored(&h, "12").price, 61000.0, "the pre-edit census");
    h.actions.clear();
    h.ws(&limit_frame("60000", "0", "live"));
    assert_eq!(stored(&h, "12").price, 61000.0, "a stale frame");
    fire_census(&mut h);
    answer_census(&mut h, "61000");
    assert_eq!(stored(&h, "12").price, 61000.0);
    h.ws(&limit_frame("60000", "0", "live"));
    assert_eq!(
        stored(&h, "12").price,
        61000.0,
        "a census showing the edit keeps the fence"
    );
    // Control: a census read after the edit commits what it reads.
    h.actions.clear();
    h.ws(&limit_frame("61000", "0", "live"));
    fire_census(&mut h);
    answer_census(&mut h, "63000");
    assert_eq!(stored(&h, "12").price, 63000.0, "a later census commits");
}

/// An edit made elsewhere reaches the socket after the read-back was taken but
/// before its answer is handled: the venue's newer row wins over the proof.
#[test]
fn a_frame_newer_than_the_read_back_is_not_overwritten() {
    let mut h = Harness::new();
    plain(&mut h, "0", "live", "limit");
    amend(&mut h, OrderType::Limit, Some(61000.0), None);
    h.reply(
        "amend-order",
        r#"{"code":"0","msg":"Order modified","data":{"orderId":"12","code":"0","msg":"Order modified"}}"#,
    );
    let read = h.take("order-detail");
    h.ws(&limit_frame("62000", "0", "live"));
    h.respond(
        read,
        r#"{"code":"0","data":{"orderId":"12","price":"61000","size":"10","state":"live"}}"#,
    );
    assert!(done(&h), "{:?}", failure(&h).map(|e| e.message));
    assert_eq!(stored(&h, "12").price, 62000.0, "the newer frame stands");
    h.ws(&limit_frame("62000", "0", "live"));
    assert_eq!(stored(&h, "12").price, 62000.0, "its repeat is not stale");
}

/// The same for a leg's trigger on the sources the next edit reads back against.
#[test]
fn a_tpsl_frame_newer_than_the_read_back_keeps_its_stop() {
    let mut h = Harness::new();
    bracket(&mut h);
    amend(&mut h, OrderType::StopLoss, Some(56000.0), None);
    h.reply(
        "amend-tpsl",
        r#"{"code":"0","msg":"success","data":{"tpslId":"500","code":"0","msg":null}}"#,
    );
    let read = h.take("orders-tpsl-pending");
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"500","side":"sell","size":"4","marginMode":"cross","positionSide":"net","tpTriggerPrice":"65000","tpOrderPrice":"-1","tpTriggerPriceType":"last","slTriggerPrice":"57000","slOrderPrice":"-1","slTriggerPriceType":"last","state":"live"}]}"#);
    h.respond(read, r#"{"code":"0","data":[{"tpslId":"500","tpTriggerPrice":"65000","slTriggerPrice":"56000","size":"4","state":"live"}]}"#);
    assert!(done(&h), "{:?}", failure(&h).map(|e| e.message));
    assert_eq!(stored(&h, "500__stop_loss").price, 57000.0);
    // The take-profit edit must expect the stop the venue last showed.
    h.actions.clear();
    amend(&mut h, OrderType::TakeProfit, Some(66000.0), None);
    h.reply(
        "amend-tpsl",
        r#"{"code":"0","msg":"success","data":{"tpslId":"500","code":"0","msg":null}}"#,
    );
    h.reply("orders-tpsl-pending", r#"{"code":"0","data":[{"tpslId":"500","tpTriggerPrice":"66000","slTriggerPrice":"57000","size":"4","state":"live"}]}"#);
    assert!(done(&h), "{:?}", failure(&h).map(|e| e.message));
}

/// CodeRabbit on #4024: an attached leg row sees no frame of its own, so an
/// external edit its entry's frame shows after the edit was planned must keep the
/// proof off the leg; nothing else would move it back (TEAL-216).
#[test]
fn a_parent_frame_showing_a_newer_attached_stop_keeps_the_proof_off_the_leg() {
    let mut h = Harness::new();
    attached(&mut h, "0", "live");
    let sl =
        h.e.store()
            .orders()
            .iter()
            .find(|o| o.kind == OrderType::StopLoss)
            .unwrap()
            .id
            .clone();
    amend(&mut h, OrderType::StopLoss, Some(56000.0), None);
    h.reply(
        "amend-order",
        r#"{"code":"0","msg":"success","data":{"orderId":"12","code":"0","msg":null}}"#,
    );
    let read = h.take("order-detail");
    // An edit made elsewhere to 57000 lands after the read-back saw this edit.
    h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"0","price":"60000","state":"live","tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"57000","slOrderPrice":"-1"}]}"#);
    h.respond(read, r#"{"code":"0","data":{"orderId":"12","price":"60000","size":"10","tpTriggerPrice":"65000","slTriggerPrice":"56000","state":"live"}}"#);
    assert!(done(&h), "{:?}", failure(&h).map(|e| e.message));
    // The venue is at 57000; the leg keeps what it read until the census re-derives it.
    assert_eq!(
        stored(&h, &sl).price,
        55000.0,
        "the proof stays off the leg"
    );
}

/// Codex review on #4024 at f76e75d: an entry frame already showing this edit's
/// own trigger is no newer edit, so the proof still moves the leg row.
#[test]
fn a_parent_frame_showing_this_edit_still_lets_the_proof_move_the_leg() {
    let mut h = Harness::new();
    attached(&mut h, "0", "live");
    let sl =
        h.e.store()
            .orders()
            .iter()
            .find(|o| o.kind == OrderType::StopLoss)
            .unwrap()
            .id
            .clone();
    amend(&mut h, OrderType::StopLoss, Some(56000.0), None);
    h.reply(
        "amend-order",
        r#"{"code":"0","msg":"success","data":{"orderId":"12","code":"0","msg":null}}"#,
    );
    let read = h.take("order-detail");
    h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"0","price":"60000","state":"live","tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"56000","slOrderPrice":"-1"}]}"#);
    h.respond(read, r#"{"code":"0","data":{"orderId":"12","price":"60000","size":"10","tpTriggerPrice":"65000","slTriggerPrice":"56000","state":"live"}}"#);
    assert!(done(&h), "{:?}", failure(&h).map(|e| e.message));
    assert_eq!(stored(&h, &sl).price, 56000.0);
}

/// Codex review on #4024 at cf173e6: an entry frame showing this edit, then a newer
/// external edit back to the planned trigger, leaves the source at the planned value;
/// a source written since planning that reads other than this edit is newer.
#[test]
fn a_newer_edit_back_to_the_planned_stop_keeps_the_proof_off_the_leg() {
    let mut h = Harness::new();
    attached(&mut h, "0", "live");
    let sl =
        h.e.store()
            .orders()
            .iter()
            .find(|o| o.kind == OrderType::StopLoss)
            .unwrap()
            .id
            .clone();
    amend(&mut h, OrderType::StopLoss, Some(56000.0), None);
    h.reply(
        "amend-order",
        r#"{"code":"0","msg":"success","data":{"orderId":"12","code":"0","msg":null}}"#,
    );
    let read = h.take("order-detail");
    let entry = |sl: &str| {
        format!(
            r#"{{"arg":{{"channel":"orders"}},"data":[{{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"0","price":"60000","state":"live","tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"{sl}","slOrderPrice":"-1"}}]}}"#
        )
    };
    h.ws(&entry("56000"));
    h.ws(&entry("55000"));
    h.respond(read, r#"{"code":"0","data":{"orderId":"12","price":"60000","size":"10","tpTriggerPrice":"65000","slTriggerPrice":"56000","state":"live"}}"#);
    assert!(done(&h), "{:?}", failure(&h).map(|e| e.message));
    assert_eq!(stored(&h, &sl).price, 55000.0, "the venue is back at 55000");
}

/// A fill that lands while a resize is in flight counts against the new total: the
/// stored remainder is the proven total less the fills seen when the proof lands,
/// and a later stop edit re-places only that remainder (PR #4065 review).
#[test]
fn a_fill_during_a_resize_leaves_the_new_total_less_every_fill() {
    let mut h = Harness::new();
    attached(&mut h, "2", "partially_filled");
    amend(&mut h, OrderType::Limit, None, Some(12.0));
    let r = h.take("amend-order");
    h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"4","price":"60000","state":"partially_filled","tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"55000","slOrderPrice":"-1"}]}"#);
    h.respond(
        r,
        r#"{"code":"0","msg":"Order modified","data":{"orderId":"12","code":"0","msg":"Order modified"}}"#,
    );
    h.reply("order-detail", r#"{"code":"0","data":{"orderId":"12","price":"60000","size":"12","filledSize":"4","tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"55000","slOrderPrice":"-1","state":"partially_filled"}}"#);
    assert!(done(&h), "{:?}", failure(&h).map(|e| e.message));
    let row = stored(&h, "12");
    assert_eq!(row.amount, 0.012);
    assert!((row.remaining - 0.008).abs() < 1e-12, "{}", row.remaining);
    assert_eq!(
        row.extra.as_ref().and_then(|e| e.remaining_native),
        Some(8.0)
    );

    h.e.store_mut().update_ticker("BTCUSDT", |t| {
        t.mark = 60010.0;
        t.last = 60005.0;
        t.index = 60000.0;
    });
    h.actions.clear();
    amend(&mut h, OrderType::StopLoss, Some(56000.0), None);
    h.reply(
        "cancel-batch-orders",
        r#"{"code":"0","data":[{"orderId":"12","code":"0","msg":null}]}"#,
    );
    let timer = h
        .actions
        .iter()
        .rev()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms == h.now + 350.0 => Some(*timer),
            _ => None,
        })
        .expect("the post-cancel pause");
    let at = h.now + 350.0;
    h.handle(at, Event::TimerFired { timer });
    h.collect();
    h.reply("order-detail", r#"{"code":"0","data":{"instId":"BTC-USDT","orderId":"12","state":"partially_canceled","filledSize":"4"}}"#);
    let replacement = h.take("batch-orders");
    assert_eq!(body(&replacement)[0]["size"], "8", "12 total less 4 filled");
}

/// Fires the pause BloFin's read-back waits before reading an accepted edit again.
fn fire_next_timer(h: &mut Harness) {
    let (timer, at) = h
        .actions
        .iter()
        .rev()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms > h.now => Some((*timer, *at_ms)),
            _ => None,
        })
        .expect("a pause before the next read");
    h.handle(at, Event::TimerFired { timer });
    h.collect();
}

/// Answers each bounded read-back of an accepted edit with the same reply until the edit ends.
fn every_read(h: &mut Harness, path: &str, status: u16, body: &str) {
    for _ in 0..10 {
        let read = h.take(path);
        h.respond_status(read, status, body);
        if done(h) || failure(h).is_some() {
            return;
        }
        fire_next_timer(h);
    }
    panic!("the read-back never settled");
}

const MOVE_ACK: &str = r#"{"code":"0","msg":"Order modified","data":{"orderId":"12","code":"0","msg":"Order modified"}}"#;
const STILL_AT_60000: &str =
    r#"{"code":"0","data":{"orderId":"12","price":"60000","size":"10","state":"live"}}"#;
const MOVED_TO_61000: &str =
    r#"{"code":"0","data":{"orderId":"12","price":"61000","size":"10","state":"live"}}"#;

/// Sentry ETG: BloFin reports an amend's result on the orders channel (`amendResult`),
/// so an `order-detail` read right after the ack can still show the old price. It is
/// read again before the edit is called unconfirmed.
#[test]
fn a_read_back_still_showing_the_old_price_is_read_again() {
    let mut h = Harness::new();
    plain(&mut h, "0", "live", "limit");
    amend(&mut h, OrderType::Limit, Some(61000.0), None);
    h.reply("amend-order", MOVE_ACK);
    h.reply("order-detail", STILL_AT_60000);
    assert!(
        failure(&h).is_none(),
        "{:?}",
        failure(&h).map(|e| e.message)
    );
    assert!(!done(&h));
    fire_next_timer(&mut h);
    h.reply("order-detail", MOVED_TO_61000);
    assert_eq!(
        result(&h).as_deref(),
        Some(r#"["12"]"#),
        "{:?}",
        failure(&h).map(|e| e.message)
    );
    let row = h.e.store().order("12").expect("the limit").clone();
    assert_eq!(row.price, 61000.0);
    assert!(!h.pending.iter().any(|r| r.url.contains("amend-order")));
    assert!(!destructive(&h));
}

#[test]
fn an_unreadable_read_back_is_read_again() {
    let mut h = Harness::new();
    plain(&mut h, "0", "live", "limit");
    amend(&mut h, OrderType::Limit, Some(61000.0), None);
    h.reply("amend-order", MOVE_ACK);
    let read = h.take("order-detail");
    h.respond_status(read, 503, "");
    assert!(
        failure(&h).is_none(),
        "{:?}",
        failure(&h).map(|e| e.message)
    );
    fire_next_timer(&mut h);
    h.reply("order-detail", MOVED_TO_61000);
    assert!(done(&h), "{:?}", failure(&h).map(|e| e.message));
}

/// The re-reads are bounded: an edit that never shows is reported once they run
/// out, with no second amend, cancel or re-place.
#[test]
fn a_read_back_that_never_shows_the_edit_is_unconfirmed_after_bounded_reads() {
    let mut h = Harness::new();
    plain(&mut h, "0", "live", "limit");
    amend(&mut h, OrderType::Limit, Some(61000.0), None);
    let start = h.now;
    h.reply("amend-order", MOVE_ACK);
    for _ in 0..2 {
        h.reply("order-detail", STILL_AT_60000);
        assert!(failure(&h).is_none());
        fire_next_timer(&mut h);
    }
    h.reply("order-detail", STILL_AT_60000);
    unconfirmed(&h, "price reads 60000, expected 61000");
    assert!(
        h.now - start <= 1_000.0,
        "bounded wait: {} ms",
        h.now - start
    );
    assert!(!h.pending.iter().any(|r| r.url.contains("order-detail")));
    assert_eq!(limit_status(&h), safe_cex_engine::model::OrderStatus::Open);
    assert_eq!(h.e.store().order("12").unwrap().price, 60000.0);
}

/// Sentry F97: an accepted stop edit whose tpsl order left `orders-tpsl-pending` (it
/// triggered, or was cancelled) is read once from `orders-tpsl-history` before the
/// edit is called unconfirmed.
fn tpsl_edit_leaves_pending(h: &mut Harness) -> safe_cex_engine::HttpRequest {
    bracket(h);
    amend(h, OrderType::StopLoss, Some(56000.0), None);
    h.reply(
        "amend-tpsl",
        r#"{"code":"0","msg":"success","data":{"tpslId":"500","code":"0","msg":null}}"#,
    );
    for _ in 0..3 {
        h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
        if h.pending
            .iter()
            .any(|r| r.url.contains("orders-tpsl-history"))
        {
            break;
        }
        assert!(failure(h).is_none(), "{:?}", failure(h).map(|e| e.message));
        fire_next_timer(h);
    }
    let read = h.take("orders-tpsl-history");
    assert!(
        read.url.ends_with("instId=BTC-USDT&tpslId=500"),
        "{}",
        read.url
    );
    read
}

#[test]
fn a_tpsl_edit_that_then_triggered_reads_as_edited_from_history() {
    let mut h = Harness::new();
    let read = tpsl_edit_leaves_pending(&mut h);
    h.pending.clear();
    h.respond(read, r#"{"code":"0","data":[{"tpslId":"500","instId":"BTC-USDT","tpTriggerPrice":"65000","slTriggerPrice":"56000","size":"4","state":"effective"}]}"#);
    assert!(done(&h), "{:?}", failure(&h).map(|e| e.message));
    assert!(!destructive(&h));
    assert!(
        h.pending
            .iter()
            .any(|r| r.url.contains("/api/v1/trade/orders-pending")),
        "the order list is refreshed: {:?}",
        h.pending.iter().map(|r| &r.url).collect::<Vec<_>>()
    );
}

#[test]
fn a_tpsl_edit_whose_order_was_then_cancelled_says_it_is_no_longer_open() {
    let mut h = Harness::new();
    let read = tpsl_edit_leaves_pending(&mut h);
    h.respond(read, r#"{"code":"0","data":[{"tpslId":"500","instId":"BTC-USDT","tpTriggerPrice":"65000","slTriggerPrice":"56000","size":"4","state":"canceled"}]}"#);
    let error = failure(&h).expect("the order ended");
    assert!(
        error.message.contains("no longer open") && error.message.contains("canceled"),
        "{}",
        error.message
    );
    assert_eq!(error.kind, Some(safe_cex_engine::ErrorKind::Internal));
    assert_eq!(error.outcome, None, "the accepted edit still took effect");
    assert!(!destructive(&h));
}

#[test]
fn a_tpsl_edit_missing_from_pending_and_history_keeps_the_warning() {
    let mut h = Harness::new();
    let read = tpsl_edit_leaves_pending(&mut h);
    h.respond(read, r#"{"code":"0","data":[]}"#);
    let error = failure(&h).expect("genuinely missing");
    assert!(
        error.message.contains("does not read as edited")
            && error.message.contains("tpslId 500 is not listed"),
        "{}",
        error.message
    );
    assert!(!destructive(&h));
}

/// Sentry ETG, captured live 2026-12-16 on BTC-USDT: a buy resting at the bid filled as its
/// move was sent. BloFin answered the amend "Order modified" (code 0), then failed it on the
/// orders channel (`amendResult` -1); order-detail reads the order filled at its old price.
const FILLED_AT_60000: &str = r#"{"code":"0","msg":"success","data":{"orderId":"12","clientOrderId":"","instId":"BTC-USDT","marginMode":"cross","positionSide":"net","side":"buy","orderType":"limit","price":"60000.000000000000000000","size":"10.000000000000000000","reduceOnly":"false","state":"filled","filledSize":"10.000000000000000000","averagePrice":"60000.000000000000000000"}}"#;
const LIVE_RACE_ACK: &str = r#"{"code":"0","msg":"Order modified","data":{"orderId":"12","clientOrderId":"","requestId":"","msg":"Order modified","code":"0","ts":"1797439460610"}}"#;

/// A fill that beat the edit is final: it is not read again, and it is said plainly, not
/// as an unconfirmed edit to check.
#[test]
fn a_move_that_lost_to_a_fill_says_the_order_filled() {
    let mut h = Harness::new();
    plain(&mut h, "0", "live", "limit");
    amend(&mut h, OrderType::Limit, Some(61000.0), None);
    h.reply("amend-order", LIVE_RACE_ACK);
    h.reply("order-detail", FILLED_AT_60000);
    let error = failure(&h).expect("the fill ends the edit at once");
    assert!(
        error
            .message
            .contains("BTCUSDT limit order filled before BloFin applied the edit")
            && error.message.contains("nothing was edited"),
        "{}",
        error.message
    );
    assert!(
        !error.message.contains("Check Open Orders"),
        "{}",
        error.message
    );
    assert_eq!(error.kind, Some(safe_cex_engine::ErrorKind::Rejected));
    assert_eq!(error.outcome, None, "the accepted edit is never NotSent");
    // The accepted amend keeps its journal element.
    let outcomes = error.elements.as_ref().expect("applied edit outcome");
    assert!(matches!(
        &outcomes[0].result,
        safe_cex_engine::write_plan::ElementResult::Applied { .. }
    ));
    assert!(!h.pending.iter().any(|r| r.url.contains("order-detail")));
    assert!(!h.pending.iter().any(|r| r.url.contains("amend-order")));
    assert!(!destructive(&h));
    assert_eq!(h.e.store().order("12").unwrap().price, 60000.0);
    // The census picks the fill up.
    assert!(h.pending.iter().any(|r| r.url.contains("orders-pending")));
}

/// A move that filled at its new price is the edit, proven.
#[test]
fn a_move_that_filled_at_its_new_price_is_proven() {
    let mut h = Harness::new();
    plain(&mut h, "0", "live", "limit");
    amend(&mut h, OrderType::Limit, Some(61000.0), None);
    h.reply("amend-order", LIVE_RACE_ACK);
    h.reply(
        "order-detail",
        &FILLED_AT_60000.replace("60000.0", "61000.0"),
    );
    assert_eq!(
        result(&h).as_deref(),
        Some(r#"["12"]"#),
        "{:?}",
        failure(&h).map(|e| e.message)
    );
}

/// A partial fill at the old price leaves the rest open: it is never called filled, and
/// stays an unconfirmed edit to check after the bounded reads.
#[test]
fn a_move_after_a_partial_fill_at_the_old_price_is_not_called_filled() {
    let mut h = Harness::new();
    plain(&mut h, "0", "live", "limit");
    amend(&mut h, OrderType::Limit, Some(61000.0), None);
    h.reply("amend-order", LIVE_RACE_ACK);
    every_read(
        &mut h,
        "order-detail",
        200,
        &FILLED_AT_60000
            .replace(r#""state":"filled""#, r#""state":"partially_filled""#)
            .replace(r#""filledSize":"10.0"#, r#""filledSize":"4.0"#),
    );
    unconfirmed(&h, "price reads 60000, expected 61000");
    assert!(!failure(&h).unwrap().message.contains("filled before"));
}

/// An attached stop is edited through its entry and read back from it: the entry filling
/// is not the stop filling. The stop may still protect the position, so it stays an
/// unconfirmed edit to check (review of #4371).
#[test]
fn an_attached_stop_edit_whose_entry_filled_is_not_called_filled() {
    let mut h = Harness::new();
    attached(&mut h, "0", "live");
    amend(&mut h, OrderType::StopLoss, Some(56000.0), None);
    h.reply("amend-order", LIVE_RACE_ACK);
    every_read(
        &mut h,
        "order-detail",
        200,
        r#"{"code":"0","data":{"orderId":"12","price":"60000","size":"10","filledSize":"10","state":"filled","tpTriggerPrice":"65000","slTriggerPrice":"55000"}}"#,
    );
    unconfirmed(&h, "slTriggerPrice reads 55000, expected 56000");
    assert!(!failure(&h).unwrap().message.contains("filled before"));
    assert!(failure(&h).unwrap().message.contains("Check Open Orders"));
}

/// An entry with attached legs that filled before its move applied, legs as stored, says so.
#[test]
fn an_attached_entry_move_that_lost_to_a_fill_says_the_entry_filled() {
    let mut h = Harness::new();
    attached(&mut h, "0", "live");
    amend(&mut h, OrderType::Limit, Some(61000.0), None);
    h.reply("amend-order", LIVE_RACE_ACK);
    h.reply("order-detail", r#"{"code":"0","data":{"orderId":"12","price":"60000","size":"10","filledSize":"10","state":"filled","tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"55000","slOrderPrice":"-1"}}"#);
    let error = failure(&h).expect("the fill ends the edit at once");
    assert!(
        error
            .message
            .contains("BTCUSDT limit order filled before BloFin applied the edit"),
        "{}",
        error.message
    );
}

/// A filled entry whose protection does not read as stored keeps the warning to check, at
/// the old price or the new one (review of #4371): its stop may be missing or altered.
#[test]
fn a_filled_entry_whose_protection_reads_otherwise_stays_unconfirmed() {
    for (price, sl) in [
        ("61000", ""),
        ("60000", ""),
        ("61000", "54000"),
        ("60000", "54000"),
    ] {
        let mut h = Harness::new();
        attached(&mut h, "0", "live");
        amend(&mut h, OrderType::Limit, Some(61000.0), None);
        h.reply("amend-order", LIVE_RACE_ACK);
        every_read(
            &mut h,
            "order-detail",
            200,
            &format!(
                r#"{{"code":"0","data":{{"orderId":"12","price":"{price}","size":"10","filledSize":"10","state":"filled","tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"{sl}","slOrderPrice":"-1"}}}}"#
            ),
        );
        let error = failure(&h).expect("an unconfirmed edit");
        assert!(
            error.message.contains("does not read as edited")
                && error.message.contains("slTriggerPrice reads")
                && error.message.contains("Check Open Orders"),
            "{price}/{sl}: {}",
            error.message
        );
        assert_eq!(error.kind, Some(safe_cex_engine::ErrorKind::Internal));
    }
}

/// A filled entry's stop names its entry but is an order of its own (TEAL-1252): its edit keeps
/// the guard against a price that would trigger at once or belongs to another symbol.
#[test]
fn a_filled_entrys_stop_edit_keeps_the_price_guard() {
    let stop = |h: &mut Harness| {
        h.open_private();
        h.seed();
        h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"93","sourceOrderId":"12","side":"sell","size":"4","marginMode":"cross","positionSide":"net","slTriggerPrice":"55000","slOrderPrice":"-1","slTriggerPriceType":"mark","state":"live"}]}"#);
        let stop = h.e.store().order("93__stop_loss").expect("listed");
        assert_eq!(stop.parent_id.as_deref(), Some("12"));
        h.pending.clear();
    };
    for price in [61_000.0, 60_000.0, 5_000.0] {
        let mut h = Harness::new();
        stop(&mut h);
        amend(&mut h, OrderType::StopLoss, Some(price), None);
        let error = failure(&h).expect("refused");
        assert_eq!(
            (error.cause_code, error.outcome),
            (
                Some(safe_cex_engine::ErrorCause::ProtectiveAmendRefused),
                Some(safe_cex_engine::Outcome::NotSent)
            ),
            "{price}"
        );
        assert!(h.pending.is_empty(), "{price}: nothing is sent");
    }
    let mut h = Harness::new();
    stop(&mut h);
    amend(&mut h, OrderType::StopLoss, Some(56_000.0), None);
    assert!(failure(&h).is_none());
    assert_eq!(
        body(&h.take("amend-tpsl")),
        serde_json::json!({"instId":"BTC-USDT","tpslId":"93","newSlTriggerPrice":"56000","newSlTriggerPriceType":"mark"})
    );
}
