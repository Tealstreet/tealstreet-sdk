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
    h.reply("orders-tpsl-pending", r#"{"code":"0","data":[{"tpslId":"500","tpTriggerPrice":null,"slTriggerPrice":"56000","size":"4","state":"live"}]}"#);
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
    let read = h.take("orders-tpsl-pending");
    h.respond_status(read, 503, "");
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
    h.reply("orders-pending", &format!(r#"{{"code":"0","data":[{{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"{filled}","price":"60000","state":"{state}","tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"55000","slOrderPrice":"-1"}}]}}"#));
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
        serde_json::json!({"instId":"BTC-USDT","orderId":"12","newSlTriggerPrice":"56000"})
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

#[test]
fn an_attached_edit_that_moved_the_entry_is_a_typed_error() {
    let mut h = Harness::new();
    attached(&mut h, "0", "live");
    amend(&mut h, OrderType::TakeProfit, Some(66000.0), None);
    let r = h.take("amend-order");
    assert_eq!(
        body(&r),
        serde_json::json!({"instId":"BTC-USDT","orderId":"12","newTpTriggerPrice":"66000"})
    );
    h.respond(
        r,
        r#"{"code":"0","msg":"success","data":{"orderId":"12","code":"0","msg":null}}"#,
    );
    h.reply("order-detail", r#"{"code":"0","data":{"orderId":"12","price":"59000","size":"10","tpTriggerPrice":"66000","slTriggerPrice":"55000","state":"live"}}"#);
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

/// The 102060 refusal keeps its old text and ends with the engine's post-only reason.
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
            "is unchanged: BloFin refused the edit (102060: Post-only amend rejected, order would immediately match.)"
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

/// BloFin does not say whether `newSize` counts fills, and a row can omit
/// `filledSize`: any resize keeps the guarded replacement rather than guess.
#[test]
fn a_plain_limit_resize_keeps_the_replacement_path() {
    let mut h = Harness::new();
    plain(&mut h, "0", "live", "limit");
    amend(&mut h, OrderType::Limit, Some(61000.0), Some(12.0));
    assert!(
        !h.pending.iter().any(|r| r.url.contains("amend-order")),
        "a resize is not sent as a native edit"
    );
    assert!(destructive(&h), "the guarded replacement cancels first");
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

/// BloFin does not say whether `newSize` counts fills, so a partly filled
/// resize keeps the guarded replacement rather than guess.
#[test]
fn a_partly_filled_plain_limit_resize_keeps_the_replacement_path() {
    let mut h = Harness::new();
    plain(&mut h, "2", "partially_filled", "limit");
    amend(&mut h, OrderType::Limit, None, Some(12.0));
    assert!(
        !h.pending.iter().any(|r| r.url.contains("amend-order")),
        "a partly filled resize is not sent as a native edit"
    );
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
    h.reply(
        "order-detail",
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
