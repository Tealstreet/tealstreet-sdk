//! Stop and take-profit edits BloFin makes in place: only the edited field is
//! sent, a refusal leaves the order as it was, and an accepted edit must read
//! back exactly as asked.
mod support;
use safe_cex_engine::model::{OrderType, StopTriggerType};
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

const BRACKET_FRAME: &str = r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"500","side":"sell","size":"4","marginMode":"cross","positionSide":"net","tpTriggerPrice":"65000","tpOrderPrice":"-1","tpTriggerPriceType":"last","slTriggerPrice":"55000","slOrderPrice":"-1","slTriggerPriceType":"last","state":"live"}]}"#;

/// Native tpsl 500 attached to entry 12 with both legs, and the same row with its stop
/// cleared: BloFin's rows state every leg, a cleared one as null.
const LINKED_BOTH: &str = r#"{"instId":"BTC-USDT","orderId":"12","tpslId":"500","side":"buy","size":"4","tpTriggerPrice":"65000","slTriggerPrice":"55000","slTriggerPriceType":"mark","state":"live"}"#;
const LINKED_CLEARED: &str = r#"{"instId":"BTC-USDT","orderId":"12","tpslId":"500","side":"buy","size":"4","tpTriggerPrice":"65000","slTriggerPrice":null,"state":"live"}"#;

/// A two-leg tpsl order; its stop loss is edited.
fn bracket(h: &mut Harness) {
    h.open_private();
    h.seed();
    h.ws(BRACKET_FRAME);
}

fn stop_reference(h: &Harness) -> Option<StopTriggerType> {
    h.e.store()
        .order("500__stop_loss")?
        .extra
        .as_ref()?
        .sl_trigger_type
}

#[test]
fn a_refreshed_last_stop_preserves_its_source_through_an_edit() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(&BRACKET_FRAME.replace(
        r#""slTriggerPriceType":"last""#,
        r#""slTriggerPriceType":"mark""#,
    ));
    assert_eq!(stop_reference(&h), Some(StopTriggerType::MarkPrice));
    h.handle(10_000.0, Event::TimerFired { timer: h.tick });
    h.collect();
    h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
    h.reply("orders-tpsl-pending", r#"{"code":"0","data":[{"instId":"BTC-USDT","tpslId":"500","side":"sell","size":"4","marginMode":"cross","positionSide":"net","tpTriggerPrice":null,"slTriggerPrice":"55000","slOrderPrice":"-1","slTriggerPriceType":"last","state":"live"}]}"#);
    h.reply(
        "orders-tpsl-pending?limit=100&after=500",
        r#"{"code":"0","data":[]}"#,
    );
    h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
    assert_eq!(stop_reference(&h), Some(StopTriggerType::LastPrice));

    amend(&mut h, OrderType::StopLoss, Some(56000.0), None);
    let request = h.take("amend-tpsl");
    assert_eq!(
        body(&request),
        serde_json::json!({"instId":"BTC-USDT","tpslId":"500","newSlTriggerPrice":"56000"})
    );
    h.respond(
        request,
        r#"{"code":"0","data":{"tpslId":"500","code":"0"}}"#,
    );
    h.reply("orders-tpsl-pending", r#"{"code":"0","data":[{"instId":"BTC-USDT","tpslId":"500","side":"sell","size":"4","slTriggerPrice":"56000","slOrderPrice":"-1","slTriggerPriceType":"last","state":"live"}]}"#);
    assert!(done(&h));
    assert_eq!(stop_reference(&h), Some(StopTriggerType::LastPrice));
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
    attached_with_sources(h, filled, state, "");
}

fn attached_with_sources(h: &mut Harness, filled: &str, state: &str, sources: &str) {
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
    h.reply("orders-pending", &format!(r#"{{"code":"0","data":[{{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"{filled}","price":"60000","state":"{state}","tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"55000","slOrderPrice":"-1"{sources}}}]}}"#));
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

/// A row listing its legs under `attachAlgoOrders` sends top-level nulls beside them, as
/// BloFin's documented trigger push does: those nulls are no clear, so the legs read from
/// the attachment.
#[test]
fn an_attached_entry_move_reads_attachment_legs_beside_top_level_nulls() {
    let mut h = Harness::new();
    attached(&mut h, "0", "live");
    attached_move_reads(
        &mut h,
        r#"{"code":"0","data":{"orderId":"12","price":"61000","size":"10","state":"live","tpTriggerPrice":null,"tpOrderPrice":null,"slTriggerPrice":null,"slOrderPrice":null,"attachAlgoOrders":[{"tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"55000","slOrderPrice":"-1"}]}}"#,
    );
    assert!(done(&h), "{:?}", failure(&h).map(|e| e.message));
    assert_eq!(stored(&h, "12").price, 61000.0);
    assert!(legs_rest(&h));
}

/// A leg's own non-zero value outranks its attachment, on both legs, in the read-back
/// and on the stream.
#[test]
fn own_leg_values_outrank_a_stale_attachment_on_both_legs() {
    let stale = r#""attachAlgoOrders":[{"tpTriggerPrice":"64000","tpOrderPrice":"63900","slTriggerPrice":"54000","slOrderPrice":"53900"}]"#;
    let mut h = Harness::new();
    attached(&mut h, "0", "live");
    attached_move_reads(
        &mut h,
        &format!(
            r#"{{"code":"0","data":{{"orderId":"12","price":"61000","size":"10","state":"live","tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"55000","slOrderPrice":"-1",{stale}}}}}"#
        ),
    );
    assert!(done(&h), "{:?}", failure(&h).map(|e| e.message));

    // The stream keeps the row's own legs, so the next read-back expects them.
    let mut h = Harness::new();
    attached(&mut h, "0", "live");
    h.ws(&format!(
        r#"{{"arg":{{"channel":"orders"}},"data":[{{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"0","price":"60000","state":"live","tpTriggerPrice":"66000","tpOrderPrice":"-1","slTriggerPrice":"56000","slOrderPrice":"-1",{stale}}}]}}"#
    ));
    attached_move_reads(
        &mut h,
        r#"{"code":"0","data":{"orderId":"12","price":"61000","size":"10","state":"live","tpTriggerPrice":"66000","tpOrderPrice":"-1","slTriggerPrice":"56000","slOrderPrice":"-1"}}"#,
    );
    assert!(done(&h), "{:?}", failure(&h).map(|e| e.message));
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
fn a_superseded_edit_does_not_shadow_a_new_caller_generation() {
    let mut h = Harness::new();
    plain(&mut h, "0", "live", "limit");
    h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderId":"12","clientOrderId":"callerA","state":"live"}]}"#);
    prove_limit_amend(&mut h, "61000");
    h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderId":"12","orderCategory":"normal","orderType":"limit","side":"buy","size":"10","price":"60000","filledSize":"2","averagePrice":"60000","clientOrderId":"callerB","state":"live"}]}"#);
    let order = stored(&h, "12");
    assert_eq!(order.client_order_id.as_deref(), Some("callerB"));
    assert_eq!(order.price, 60000.0);
    assert!(order.filled > 0.0);
}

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
    h.reply("order-detail", r#"{"code":"0","data":{"orderId":"12","price":"60000","size":"10","tpTriggerPrice":"65000","slTriggerPrice":"56000","slTriggerPriceType":"last","state":"live"}}"#);
    assert!(done(&h), "{:?}", failure(&h).map(|e| e.message));
    h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"0","price":"60000","state":"live","tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"55000","slOrderPrice":"-1","slTriggerPriceType":"last"}]}"#);
    // Once the entry part-fills, a take-profit edit goes through the guarded
    // replacement, which re-attaches the stop from the stored leg.
    h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"4","price":"60000","state":"partially_filled","tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"55000","slOrderPrice":"-1","slTriggerPriceType":"last"}]}"#);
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
    let legs = &body(&replacement)[0]["attachAlgoOrders"][0];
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
    assert!(done(&h), "{:?}", failure(&h));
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
    assert!(done(&h), "{:?}", failure(&h));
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
    assert!(done(&h), "{:?}", failure(&h));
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
    assert!(done(&h), "{:?}", failure(&h));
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
    h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"4","price":"60000","state":"partially_filled","tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"55000","slOrderPrice":"-1","slTriggerPriceType":"last"}]}"#);
    h.respond(
        r,
        r#"{"code":"0","msg":"Order modified","data":{"orderId":"12","code":"0","msg":"Order modified"}}"#,
    );
    h.reply("order-detail", r#"{"code":"0","data":{"orderId":"12","price":"60000","size":"12","filledSize":"4","tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"55000","slOrderPrice":"-1","slTriggerPriceType":"last","state":"partially_filled"}}"#);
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
    tpsl_edit_history_read(h)
}

fn tpsl_edit_history_read(h: &mut Harness) -> safe_cex_engine::HttpRequest {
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
    h.ws(&limit_frame("60000", "10", "filled"));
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
    // As on master, the proof never rewrites a row a frame already ended.
    let terminal = stored(&h, "12");
    assert_eq!(terminal.price, 60000.0);
    assert_eq!(terminal.status, safe_cex_engine::model::OrderStatus::Closed);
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

#[test]
fn protective_edit_publishes_and_caches_a_source_missing_from_the_original_order() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(&BRACKET_FRAME.replace(r#","slTriggerPriceType":"last""#, ""));
    assert_eq!(stop_reference(&h), None);
    amend(&mut h, OrderType::StopLoss, Some(56000.0), None);
    h.reply(
        "amend-tpsl",
        r#"{"code":"0","data":{"tpslId":"500","code":"0"}}"#,
    );
    h.reply("orders-tpsl-pending", r#"{"code":"0","data":[{"tpslId":"500","tpTriggerPrice":"65000","slTriggerPrice":"56000","slTriggerPriceType":"mark","state":"live"}]}"#);
    assert!(done(&h));
    assert_eq!(stop_reference(&h), Some(StopTriggerType::MarkPrice));

    h.actions.clear();
    amend(&mut h, OrderType::StopLoss, Some(56500.0), None);
    h.reply(
        "amend-tpsl",
        r#"{"code":"0","data":{"tpslId":"500","code":"0"}}"#,
    );
    every_read(
        &mut h,
        "orders-tpsl-pending",
        200,
        r#"{"code":"0","data":[{"tpslId":"500","tpTriggerPrice":"65000","slTriggerPrice":"56500","slTriggerPriceType":"last","state":"live"}]}"#,
    );
    assert!(!done(&h));
    let error = failure(&h).expect("a changed trigger source leaves the edit unverified");
    assert!(error.message.contains("slTriggerPriceType"), "{error:?}");
    assert_eq!(stop_reference(&h), Some(StopTriggerType::MarkPrice));
}

fn refresh_native_stop(h: &mut Harness, fields: &str) {
    fire_census(h);
    h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
    h.reply("orders-tpsl-pending", &format!(r#"{{"code":"0","data":[{{"instId":"BTC-USDT","tpslId":"500","side":"sell","size":"4","marginMode":"cross","positionSide":"net","state":"live"{fields}}}]}}"#));
    h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
    h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
}

#[test]
fn parent_census_and_stream_refuse_cross_instrument_ids() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    let limit = r#"{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","size":"10","price":"60000","state":"live"}"#;
    let conditional = r#"{"instId":"BTC-USDT","algoId":"78","orderType":"trigger","side":"buy","size":"3","triggerPrice":"61000","state":"live"}"#;
    for (channel, row) in [("orders", limit), ("orders-algo", conditional)] {
        h.ws(&format!(
            r#"{{"arg":{{"channel":"{channel}"}},"data":[{row}]}}"#
        ));
        let foreign = row
            .replace("BTC-USDT", "UNKNOWN-USDT")
            .replace("live", "canceled");
        h.ws(&format!(
            r#"{{"arg":{{"channel":"{channel}"}},"data":[{foreign}]}}"#
        ));
    }
    fire_census(&mut h);
    let foreign = |row: &str| {
        row.replace("BTC-USDT", "UNKNOWN-USDT")
            .replace("live", "canceled")
    };
    h.reply(
        "orders-pending",
        &format!(r#"{{"code":"0","data":[{}]}}"#, foreign(limit)),
    );
    h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
    h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
    h.reply(
        "orders-algo-pending",
        &format!(r#"{{"code":"0","data":[{}]}}"#, foreign(conditional)),
    );
    h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
    for id in ["12", "78"] {
        assert_eq!(
            stored(&h, id).status,
            safe_cex_engine::model::OrderStatus::Open
        );
    }
}

#[test]
fn native_protection_id_cannot_move_to_another_instrument() {
    let mut instruments: serde_json::Value = serde_json::from_str(INSTRUMENT).unwrap();
    let mut eth = instruments["data"][0].clone();
    eth["instId"] = serde_json::json!("ETH-USDT");
    eth["baseCurrency"] = serde_json::json!("ETH");
    instruments["data"].as_array_mut().unwrap().push(eth);
    let mut h = Harness::with_instruments(&instruments.to_string());
    h.open_private();
    h.seed();
    h.ws(BRACKET_FRAME);
    h.ws(&BRACKET_FRAME
        .replace("BTC-USDT", "ETH-USDT")
        .replace("55000", "54000"));
    assert_eq!(stored(&h, "500__stop_loss").symbol, "BTCUSDT");
    for (instrument, state) in [
        ("ETH-USDT", "live"),
        ("ETH-USDT", "canceled"),
        ("UNKNOWN-USDT", "live"),
    ] {
        h.ws(BRACKET_FRAME);
        fire_census(&mut h);
        h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
        h.reply("orders-tpsl-pending", &r#"{"code":"0","data":[{"instId":"INSTRUMENT","tpslId":"500","side":"sell","size":"4","slTriggerPrice":"54000","state":"STATE"}]}"#.replace("INSTRUMENT", instrument).replace("STATE", state));
        h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
        h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
        assert_eq!(stored(&h, "500__stop_loss").symbol, "BTCUSDT");
        assert_eq!(stored(&h, "500__stop_loss").price, 55000.0);
    }
}

#[test]
fn sparse_native_census_preserves_size_and_side() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(BRACKET_FRAME);
    fire_census(&mut h);
    h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
    h.reply(
        "orders-tpsl-pending",
        r#"{"code":"0","data":[{"instId":"BTC-USDT","tpslId":"500","state":"live"}]}"#,
    );
    h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
    h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
    let stop = stored(&h, "500__stop_loss");
    assert_eq!(stop.amount, 0.004);
    assert_eq!(stop.side, safe_cex_engine::model::OrderSide::Sell);
}

#[test]
fn linked_native_clear_does_not_restore_a_synthetic_stop() {
    for sibling in ["", r#","tpTriggerPrice":"65000""#] {
        let mut h = Harness::new();
        attached(&mut h, "0", "live");
        h.ws(&r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","orderId":"12","tpslId":"500","side":"buy","size":"4","slTriggerPrice":"55000","state":"live"SIBLING}]}"#.replace("SIBLING", sibling));
        assert!(h.e.store().order("500__stop_loss").is_some());
        // The stop clears; a tpsl left with no leg is no longer listed.
        let cleared = r#"{"instId":"BTC-USDT","orderId":"12","tpslId":"500","side":"buy","size":"4","slTriggerPrice":null,"state":"live"SIBLING}"#.replace("SIBLING", sibling);
        h.ws(&format!(
            r#"{{"arg":{{"channel":"orders-algo"}},"data":[{cleared}]}}"#
        ));
        fire_census(&mut h);
        h.reply("orders-pending", r#"{"code":"0","data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","size":"10","price":"60000","state":"live"}]}"#);
        h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
        if !sibling.is_empty() {
            h.reply(
                "orders-tpsl-pending",
                &format!(r#"{{"code":"0","data":[{cleared}]}}"#),
            );
        }
        h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
        h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
        assert!(h.e.store().order("500__stop_loss").is_none());
        assert!(h.e.store().order("12__stop_loss").is_none());
        assert_eq!(
            h.e.store().order("500__take_profit").is_some(),
            !sibling.is_empty()
        );
    }
}

#[test]
fn private_native_clear_survives_sparse_parent_census() {
    for native_stop in [r#""slTriggerPrice":"55000""#, r#""slTriggerPrice":null"#] {
        let mut h = Harness::new();
        attached(&mut h, "0", "live");
        h.ws(&BRACKET_FRAME
            .replace(r#""tpslId":"500""#, r#""tpslId":"500","orderId":"12""#)
            .replace(r#""slTriggerPrice":"55000""#, native_stop));
        let cleared = BRACKET_FRAME
            .replace(r#""tpslId":"500""#, r#""tpslId":"500","orderId":"12""#)
            .replace(r#""slTriggerPrice":"55000""#, r#""slTriggerPrice":null"#);
        h.ws(&cleared);
        // As on master, the stream removes nothing; the census does.
        assert_eq!(
            h.e.store().order("500__stop_loss").is_some(),
            native_stop.contains("55000")
        );
        assert!(h.e.store().order("500__take_profit").is_some());
        fire_census(&mut h);
        h.reply("orders-pending", r#"{"code":"0","data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","size":"10","price":"60000","state":"live"}]}"#);
        h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
        let row = &cleared[cleared.find(r#"[{"#).unwrap() + 1..cleared.rfind("}]").unwrap() + 1];
        h.reply(
            "orders-tpsl-pending",
            &format!(r#"{{"code":"0","data":[{row}]}}"#),
        );
        h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
        h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
        assert!(h.e.store().order("12__stop_loss").is_none());
        assert!(h.e.store().order("500__stop_loss").is_none());
        assert!(h.e.store().order("500__take_profit").is_some());
    }
}

#[test]
fn mixed_family_terminal_frame_leaves_conditional_alias_open() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","algoId":"78","orderType":"trigger","side":"buy","size":"3","triggerPrice":"61000","state":"live"}]}"#);
    h.ws(&BRACKET_FRAME.replace(r#""tpslId":"500""#, r#""tpslId":"500","algoId":"78""#));
    h.ws(&BRACKET_FRAME
        .replace(
            r#""tpslId":"500""#,
            r#""tpslId":"500","algoId":"78","orderType":"trigger","triggerPrice":"61000""#,
        )
        .replace(r#""state":"live""#, r#""state":"effective""#));
    assert_eq!(
        stored(&h, "78").status,
        safe_cex_engine::model::OrderStatus::Open
    );
    assert_eq!(
        stored(&h, "500__stop_loss").status,
        safe_cex_engine::model::OrderStatus::Closed
    );
}

#[test]
fn verified_native_tp_removal_survives_a_sparse_parent_census() {
    for (parent, duplicate) in [
        ("", ""),
        (r#","orderId":"foreign""#, ""),
        (
            "",
            r#",{"instId":"BTC-USDT","tpslId":"500","orderId":"foreign","size":"4","tpTriggerPrice":null,"slTriggerPrice":"55000","state":"live"}"#,
        ),
    ] {
        let mut h = Harness::new();
        attached(&mut h, "0", "live");
        h.ws(&BRACKET_FRAME.replace(
            r#""tpslId":"500","side":"sell""#,
            r#""tpslId":"500","orderId":"12","side":"buy""#,
        ));
        h.handle(
            1.0,
            Event::Command(Command::CancelOrders {
                command: 7,
                ids: vec!["500__take_profit".into()],
            }),
        );
        h.collect();
        h.reply(
            "amend-tpsl",
            r#"{"code":"0","data":{"tpslId":"500","code":"0"}}"#,
        );
        h.reply("orders-tpsl-pending", &r#"{"code":"0","data":[{"instId":"BTC-USDT","tpslId":"500","size":"4","tpTriggerPrice":null,"slTriggerPrice":"55000","slOrderPrice":"-1","slTriggerPriceType":"last","state":"live"PARENT}DUPLICATE]}"#.replace("PARENT", parent).replace("DUPLICATE", duplicate));
        assert!(done(&h), "{:?}", failure(&h));
        fire_census(&mut h);
        h.reply("orders-pending", r#"{"code":"0","data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","size":"10","price":"60000","state":"live"}]}"#);
        h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
        h.reply(
            "orders-tpsl-pending",
            r#"{"code":"0","data":[{"instId":"BTC-USDT","tpslId":"500","state":"live"}]}"#,
        );
        h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
        h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
        assert!(h.e.store().order("12__take_profit").is_none());
        assert!(h.e.store().order("500__stop_loss").is_some());
    }
}

#[test]
fn linked_clear_preserves_an_unrelated_native_leg_at_the_synthetic_id() {
    let mut h = Harness::new();
    attached(&mut h, "0", "live");
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"12","side":"sell","size":"2","tpTriggerPrice":"67000","state":"live"}]}"#);
    h.ws(&BRACKET_FRAME.replace(
        r#""tpslId":"500","side":"sell""#,
        r#""tpslId":"500","orderId":"12","side":"buy""#,
    ));
    h.handle(
        1.0,
        Event::Command(Command::CancelOrders {
            command: 7,
            ids: vec!["500__take_profit".into()],
        }),
    );
    h.collect();
    h.reply(
        "amend-tpsl",
        r#"{"code":"0","data":{"tpslId":"500","code":"0"}}"#,
    );
    h.reply("orders-tpsl-pending", r#"{"code":"0","data":[{"instId":"BTC-USDT","tpslId":"500","size":"4","tpTriggerPrice":null,"slTriggerPrice":"55000","slOrderPrice":"-1","slTriggerPriceType":"last","state":"live"}]}"#);
    assert!(done(&h), "{:?}", failure(&h));
    assert_eq!(stored(&h, "12__take_profit").price, 67000.0);
    assert_eq!(
        stored(&h, "12__take_profit").status,
        safe_cex_engine::model::OrderStatus::Open
    );
}

#[test]
fn ordinary_null_size_on_the_stream_preserves_known_quantity() {
    let mut h = Harness::new();
    plain(&mut h, "0", "live", "limit");
    let prior = stored(&h, "12").amount;
    assert!(prior > 0.0);
    h.ws(
        r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderId":"12","size":null}]}"#,
    );
    assert_eq!(stored(&h, "12").amount, prior);
}

#[test]
fn ordinary_malformed_size_on_the_stream_is_rejected() {
    // As on master, an unreadable size fails the row with master's diagnostic.
    for size in ["[\"bad\"]", "true", "{}"] {
        let mut h = Harness::new();
        plain(&mut h, "0", "live", "limit");
        let prior = stored(&h, "12");
        h.actions.clear();
        h.ws(&format!(r#"{{"arg":{{"channel":"orders"}},"data":[{{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","price":"61000","size":{size},"state":"live"}}]}}"#));
        assert_eq!(stored(&h, "12").price, prior.price, "{size}");
        assert_eq!(stored(&h, "12").amount, prior.amount);
        assert!(
            h.actions.iter().any(|a| matches!(a,
                Action::Notice(Notice::Event(event))
                    if event.code == safe_cex_engine::log::code::ROW_SKIPPED
                        && event.message == "Malformed BloFin order row; retaining known order"
            )),
            "{size}"
        );
    }
}

#[test]
fn conditional_amend_never_uses_a_native_tpsl_alias_as_proof() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","algoId":"78","orderType":"trigger","side":"buy","size":"3","triggerPrice":"61000","orderPrice":"60900","triggerPriceType":"mark","marginMode":"isolated","positionSide":"long","state":"live"}]}"#);
    h.ws(&BRACKET_FRAME.replace(r#""tpslId":"500""#, r#""tpslId":"500","algoId":"78""#));
    amend(&mut h, OrderType::Conditional, Some(61500.0), None);
    h.reply(
        "amend-algo",
        r#"{"code":"0","data":{"algoId":"78","code":"0"}}"#,
    );
    every_read(
        &mut h,
        "orders-algo-pending",
        200,
        r#"{"code":"0","data":[{"instId":"BTC-USDT","algoId":"78","tpslId":"500","triggerPrice":"61500","orderPrice":"60900","size":"3","state":"effective"}]}"#,
    );
    assert!(!done(&h));
    assert!(failure(&h).unwrap().message.contains("is not listed"));
    assert!(h.e.store().order("500__stop_loss").is_some());
}

#[test]
fn native_census_row_with_no_legs_keeps_its_stored_stop() {
    // As on master, a working native row that maps to no leg keeps its stored copies.
    for clear in ["null", "0"] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        h.ws(&BRACKET_FRAME.replace(r#""tpTriggerPrice":"65000""#, r#""tpTriggerPrice":null"#));
        assert!(h.e.store().order("500__stop_loss").is_some());
        refresh_native_stop(&mut h, &format!(r#","slTriggerPrice":{clear}"#));
        assert!(h.e.store().order("500__stop_loss").is_some());
    }
    // CX-F10: a rejected linked row clears nothing on its entry, which keeps its own stop.
    let mut h = Harness::new();
    attached_with_sources(&mut h, "0", "live", r#","slTriggerPriceType":"mark""#);
    h.ws(&format!(
        r#"{{"arg":{{"channel":"orders-algo"}},"data":[{LINKED_BOTH}]}}"#
    ));
    fire_census(&mut h);
    h.reply("orders-pending", r#"{"code":"0","data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"0","price":"60000","state":"live","tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"55000","slOrderPrice":"-1","slTriggerPriceType":"mark"}]}"#);
    h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
    h.reply(
        "orders-tpsl-pending",
        &format!(
            r#"{{"code":"0","data":[{}]}}"#,
            LINKED_BOTH.replace(
                r#""tpTriggerPrice":"65000","slTriggerPrice":"55000""#,
                r#""tpTriggerPrice":null,"slTriggerPrice":null"#
            )
        ),
    );
    h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
    h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
    assert_eq!(stored(&h, "500__stop_loss").price, 55000.0);
    assert_eq!(
        stored(&h, "12").extra.unwrap().sl_trigger_type,
        Some(StopTriggerType::MarkPrice)
    );
}

#[test]
fn native_census_retains_alias_and_rejects_conflicting_identity() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(&BRACKET_FRAME.replace(r#""tpslId":"500""#, r#""tpslId":"500","algoId":"A1""#));
    refresh_native_stop(&mut h, r#","tpTriggerPrice":null,"slTriggerPrice":"55200""#);
    assert_eq!(stored(&h, "500__stop_loss").price, 55200.0);
    h.ws(&BRACKET_FRAME
        .replace(r#""tpTriggerPrice":"65000""#, r#""tpTriggerPrice":null"#)
        .replace(r#""slTriggerPrice":"55000""#, r#""slTriggerPrice":"55200""#));
    refresh_native_stop(
        &mut h,
        r#","algoId":"wrong","tpTriggerPrice":null,"slTriggerPrice":"55400""#,
    );
    assert_eq!(stored(&h, "500__stop_loss").price, 55200.0);
    amend(&mut h, OrderType::StopLoss, Some(56000.0), None);
    h.reply("amend-tpsl", LIVE_RACE_ACK);
    let detail = r#"{"code":"0","data":[{"instId":"BTC-USDT","tpslId":"500","algoId":"wrong","slTriggerPrice":"56000","slOrderPrice":"-1","slTriggerPriceType":"last","size":"4","state":"live"}]}"#;
    for _ in 0..3 {
        h.reply("orders-tpsl-pending", detail);
        fire_next_timer(&mut h);
    }
    h.reply("orders-tpsl-history", detail);
    assert!(!done(&h));
    assert!(failure(&h).is_some());
}

#[test]
fn attached_stop_census_reads_each_stop_price_as_master_does() {
    // Omitted, null, malformed text and zero all read 0 and end the stop.
    for (field, expected) in [
        ("", None),
        (r#","slTriggerPrice":"invalid""#, None),
        (
            r#","slTriggerPrice":" 56000 ","slOrderPrice":"invalid""#,
            Some(56000.0),
        ),
        (r#","slTriggerPrice":null"#, None),
        (r#","slTriggerPrice":" 0 ""#, None),
    ] {
        let mut h = Harness::new();
        attached(&mut h, "0", "live");
        h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderId":"12"}]}"#);
        fire_census(&mut h);
        h.reply("orders-pending", &format!(r#"{{"code":"0","data":[{{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"0","price":"60000","state":"live","attachAlgoOrders":[{{"tpTriggerPrice":"65000"{field}}}]}}]}}"#));
        h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
        h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
        h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
        assert_eq!(
            h.e.store().order("12__stop_loss").map(|order| order.price),
            expected,
            "{field}"
        );
        if expected == Some(56000.0) {
            amend(&mut h, OrderType::Limit, Some(61000.0), None);
            h.reply("amend-order", LIVE_RACE_ACK);
            every_read(
                &mut h,
                "order-detail",
                200,
                r#"{"code":"0","data":{"orderId":"12","price":"61000","tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"56000","slOrderPrice":"55500","state":"live"}}"#,
            );
            // Malformed execution text read 0, which the read-back leaves unchecked.
            assert!(done(&h), "{:?}", failure(&h));
        }
    }
}

#[test]
fn malformed_conditional_census_stop_reads_zero_and_ends_the_stop() {
    // Malformed stop text reads 0, as on master: the replacement keeps only the take profit.
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    let frame = |price: &str| {
        format!(
            r#"{{"instId":"BTC-USDT","algoId":"78","orderType":"trigger","side":"buy","size":"3","triggerPrice":"61000","orderPrice":"60900","triggerPriceType":"mark","marginMode":"isolated","positionSide":"long","state":"live","attachAlgoOrders":[{{"tpTriggerPrice":"65000","tpOrderPrice":"-1","tpTriggerPriceType":"last","slTriggerPrice":"{price}","slOrderPrice":"-1"}}]}}"#
        )
    };
    h.ws(&format!(
        r#"{{"arg":{{"channel":"orders-algo"}},"data":[{}]}}"#,
        frame("55000")
    ));
    fire_census(&mut h);
    h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
    h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
    h.reply(
        "orders-algo-pending",
        &format!(r#"{{"code":"0","data":[{}]}}"#, frame("invalid")),
    );
    h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
    let legs = replaced_legs(&mut h);
    assert_eq!(legs["tpTriggerPrice"], "65000", "{legs}");
    assert!(legs.get("slTriggerPrice").is_none(), "{legs}");
}

/// BloFin's documented REST trigger row lists its attached legs whole: a removed leg reads
/// null or blank, or is left out. Each reads 0, as on master, so the census clears it and
/// the next replacement leaves it off.
#[test]
fn rest_trigger_census_clears_a_leg_listed_as_null_or_omitted() {
    let take_profit =
        r#""tpTriggerPrice":"65000","tpOrderPrice":"-1","tpTriggerPriceType":"last","#;
    for removed in [
        r#""tpTriggerPrice":null,"tpOrderPrice":null,"tpTriggerPriceType":null,"#,
        r#""tpTriggerPrice":"","tpOrderPrice":"","tpTriggerPriceType":"","#,
        "",
    ] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        let row = |tp: &str| {
            format!(
                r#"{{"algoId":"78","clientOrderId":"","instId":"BTC-USDT","marginMode":"cross","positionSide":"net","side":"buy","orderType":"trigger","size":"3","leverage":"3","state":"live","triggerPrice":"61000","triggerPriceType":"last","orderPrice":"-1","brokerId":"","attachAlgoOrders":[{{{tp}"slTriggerPrice":"55000","slOrderPrice":"-1","slTriggerPriceType":"mark"}}]}}"#
            )
        };
        h.ws(&format!(
            r#"{{"arg":{{"channel":"orders-algo"}},"data":[{}]}}"#,
            row(take_profit)
        ));
        fire_census(&mut h);
        h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
        h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
        h.reply(
            "orders-algo-pending",
            &format!(r#"{{"code":"0","data":[{}]}}"#, row(removed)),
        );
        h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
        amend(&mut h, OrderType::Conditional, Some(61500.0), None);
        h.reply(
            "cancel-algo",
            r#"{"code":"0","data":[{"algoId":"78","code":"0"}]}"#,
        );
        fire_next_timer(&mut h);
        let replacement = h.take("order-algo");
        let legs = &body(&replacement)["attachAlgoOrders"][0];
        assert!(legs.get("tpTriggerPrice").is_none(), "{removed:?}: {legs}");
        assert_eq!(legs["slTriggerPrice"], "55000");
    }
}

/// A REST trigger row whose attachment list is empty or null has no attached legs, so the
/// census clears both and the next move edits the trigger in place.
#[test]
fn rest_trigger_census_with_an_empty_or_null_attachment_list_clears_both_legs() {
    for list in ["[]", "null"] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        let row = |attachments: &str| {
            format!(
                r#"{{"algoId":"78","clientOrderId":"","instId":"BTC-USDT","marginMode":"cross","positionSide":"net","side":"buy","orderType":"trigger","size":"3","leverage":"3","state":"live","triggerPrice":"61000","triggerPriceType":"last","orderPrice":"-1","brokerId":"","attachAlgoOrders":{attachments}}}"#
            )
        };
        h.ws(&format!(
            r#"{{"arg":{{"channel":"orders-algo"}},"data":[{}]}}"#,
            row(r#"[{"tpTriggerPrice":"65000","tpOrderPrice":"-1","tpTriggerPriceType":"last","slTriggerPrice":"55000","slOrderPrice":"-1","slTriggerPriceType":"mark"}]"#)
        ));
        fire_census(&mut h);
        h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
        h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
        h.reply(
            "orders-algo-pending",
            &format!(r#"{{"code":"0","data":[{}]}}"#, row(list)),
        );
        h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
        amend(&mut h, OrderType::Conditional, Some(61500.0), None);
        assert!(
            h.pending.iter().any(|r| r.url.contains("amend-algo")),
            "{list}: {:?}",
            h.pending.iter().map(|r| &r.url).collect::<Vec<_>>()
        );
        assert!(!destructive(&h), "{list}");
    }
}

#[test]
fn a_census_publishes_the_sources_on_synthetic_attached_legs() {
    let mut h = Harness::new();
    attached_with_sources(
        &mut h,
        "0",
        "live",
        r#","tpTriggerPriceType":"mark","slTriggerPriceType":"last""#,
    );
    let tp = stored(&h, "12__take_profit");
    let sl = stored(&h, "12__stop_loss");
    assert_eq!(
        tp.extra.as_ref().unwrap().tp_trigger_type,
        Some(StopTriggerType::MarkPrice)
    );
    assert_eq!(
        sl.extra.as_ref().unwrap().sl_trigger_type,
        Some(StopTriggerType::LastPrice)
    );
}

#[test]
fn a_newer_parent_source_fences_delayed_readback_for_its_synthetic_leg() {
    let mut h = Harness::new();
    attached(&mut h, "0", "live");
    amend(&mut h, OrderType::StopLoss, Some(56000.0), None);
    h.reply(
        "amend-order",
        r#"{"code":"0","data":{"orderId":"12","code":"0"}}"#,
    );
    let read = h.take("order-detail");
    let parent = r#"{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"0","price":"60000","state":"live","tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"56000","slOrderPrice":"-1","slTriggerPriceType":"last"}"#;
    h.ws(&format!(
        r#"{{"arg":{{"channel":"orders"}},"data":[{parent}]}}"#
    ));
    h.respond(read, r#"{"code":"0","data":{"orderId":"12","price":"60000","size":"10","tpTriggerPrice":"65000","slTriggerPrice":"56000","slTriggerPriceType":"mark","state":"live"}}"#);
    assert!(done(&h), "{:?}", failure(&h));
    let reference = |h: &Harness, id| stored(h, id).extra.as_ref().unwrap().sl_trigger_type;
    assert_eq!(reference(&h, "12"), Some(StopTriggerType::LastPrice));
    assert_eq!(
        reference(&h, "12__stop_loss"),
        Some(StopTriggerType::LastPrice)
    );
    assert_eq!(stored(&h, "12__stop_loss").price, 55000.0);
    let parent = parent.replace(r#","slTriggerPriceType":"last""#, "");
    fire_census(&mut h);
    h.reply(
        "orders-pending",
        &format!(r#"{{"code":"0","data":[{parent}]}}"#),
    );
    h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
    h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
    h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
    assert_eq!(
        reference(&h, "12__stop_loss"),
        Some(StopTriggerType::LastPrice)
    );
    assert_eq!(stored(&h, "12__stop_loss").price, 56000.0);
}

#[test]
fn a_price_update_without_a_reference_keeps_the_reported_stop_source() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    let mark = BRACKET_FRAME.replace(
        r#""slTriggerPriceType":"last""#,
        r#""slTriggerPriceType":"mark""#,
    );
    h.ws(&mark);
    amend(&mut h, OrderType::StopLoss, Some(56000.0), None);
    h.reply(
        "amend-tpsl",
        r#"{"code":"0","data":{"tpslId":"500","code":"0"}}"#,
    );
    let read = h.take("orders-tpsl-pending");
    let update = mark
        .replace(r#","slTriggerPriceType":"mark""#, "")
        .replace("55000", "56000");
    h.ws(&update);
    assert_eq!(stop_reference(&h), Some(StopTriggerType::MarkPrice));
    h.respond(read, r#"{"code":"0","data":[{"tpslId":"500","tpTriggerPrice":"65000","slTriggerPrice":"56000","slTriggerPriceType":"mark","state":"live"}]}"#);
    assert!(done(&h));
    assert_eq!(stop_reference(&h), Some(StopTriggerType::MarkPrice));
}

#[test]
fn a_readback_with_no_source_cannot_verify_an_edit_after_a_known_source_changes() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    let mark = BRACKET_FRAME.replace(
        r#""slTriggerPriceType":"last""#,
        r#""slTriggerPriceType":"mark""#,
    );
    h.ws(&mark);
    amend(&mut h, OrderType::StopLoss, Some(56000.0), None);
    h.reply(
        "amend-tpsl",
        r#"{"code":"0","data":{"tpslId":"500","code":"0"}}"#,
    );
    let read = h.take("orders-tpsl-pending");
    h.ws(&BRACKET_FRAME.replace("55000", "56000"));
    h.respond(read, r#"{"code":"0","data":[{"tpslId":"500","tpTriggerPrice":"65000","slTriggerPrice":"56000","state":"live"}]}"#);
    assert!(done(&h), "{:?}", failure(&h));
    assert_eq!(stop_reference(&h), Some(StopTriggerType::LastPrice));
    assert_eq!(stored(&h, "500__stop_loss").price, 56000.0);
}

#[test]
fn both_synthetic_legs_plan_their_next_edit_from_updated_parent_sources() {
    let mut h = Harness::new();
    attached_with_sources(
        &mut h,
        "0",
        "live",
        r#","tpTriggerPriceType":"last","slTriggerPriceType":"mark""#,
    );
    h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"0","price":"60000","state":"live","tpTriggerPrice":"65000","tpTriggerPriceType":"mark","slTriggerPrice":"55000","slTriggerPriceType":"last"}]}"#);
    assert_eq!(
        stored(&h, "12__take_profit")
            .extra
            .as_ref()
            .unwrap()
            .tp_trigger_type,
        Some(StopTriggerType::MarkPrice)
    );
    assert_eq!(
        stored(&h, "12__stop_loss")
            .extra
            .as_ref()
            .unwrap()
            .sl_trigger_type,
        Some(StopTriggerType::LastPrice)
    );

    amend(&mut h, OrderType::TakeProfit, Some(66000.0), None);
    h.reply(
        "amend-order",
        r#"{"code":"0","data":{"orderId":"12","code":"0"}}"#,
    );
    h.reply("order-detail", r#"{"code":"0","data":{"orderId":"12","price":"60000","size":"10","tpTriggerPrice":"66000","tpTriggerPriceType":"mark","slTriggerPrice":"55000","slTriggerPriceType":"last","state":"live"}}"#);
    assert!(done(&h));

    h.actions.clear();
    amend(&mut h, OrderType::StopLoss, Some(56000.0), None);
    h.reply(
        "amend-order",
        r#"{"code":"0","data":{"orderId":"12","code":"0"}}"#,
    );
    h.reply("order-detail", r#"{"code":"0","data":{"orderId":"12","price":"60000","size":"10","tpTriggerPrice":"66000","tpTriggerPriceType":"mark","slTriggerPrice":"56000","slTriggerPriceType":"last","state":"live"}}"#);
    assert!(done(&h));
}

#[test]
fn a_source_only_parent_update_blocks_an_older_stop_edit_readback() {
    let mut h = Harness::new();
    attached(&mut h, "0", "live");
    amend(&mut h, OrderType::StopLoss, Some(56000.0), None);
    h.reply(
        "amend-order",
        r#"{"code":"0","data":{"orderId":"12","code":"0"}}"#,
    );
    let read = h.take("order-detail");
    h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"0","price":"60000","state":"live","tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"55000","slOrderPrice":"-1","slTriggerPriceType":"last"}]}"#);
    h.respond(read, r#"{"code":"0","data":{"orderId":"12","price":"60000","size":"10","tpTriggerPrice":"65000","slTriggerPrice":"56000","slTriggerPriceType":"mark","state":"live"}}"#);
    assert!(done(&h), "{:?}", failure(&h));
    let stop = stored(&h, "12__stop_loss");
    assert_eq!(stop.price, 55000.0);
    assert_eq!(
        stop.extra.as_ref().unwrap().sl_trigger_type,
        Some(StopTriggerType::LastPrice)
    );
}

#[test]
fn a_native_source_change_keeps_the_sibling_leg_for_its_next_edit() {
    let mut h = Harness::new();
    bracket(&mut h);
    h.ws(&BRACKET_FRAME.replace(
        r#""tpTriggerPriceType":"last""#,
        r#""tpTriggerPriceType":"mark""#,
    ));
    let sl = stored(&h, "500__stop_loss");
    assert_eq!(sl.price, 55000.0);
    assert_eq!(sl.amount, 0.004);
    assert_eq!(sl.side, safe_cex_engine::model::OrderSide::Sell);
    let tp = stored(&h, "500__take_profit");
    assert_eq!(
        tp.extra.as_ref().unwrap().tp_trigger_type,
        Some(StopTriggerType::MarkPrice)
    );
    amend(&mut h, OrderType::TakeProfit, Some(66000.0), None);
    h.reply(
        "amend-tpsl",
        r#"{"code":"0","data":{"tpslId":"500","code":"0"}}"#,
    );
    h.reply("orders-tpsl-pending", r#"{"code":"0","data":[{"tpslId":"500","tpTriggerPrice":"66000","tpTriggerPriceType":"mark","slTriggerPrice":"55000","slTriggerPriceType":"last","state":"live"}]}"#);
    assert!(done(&h), "{:?}", failure(&h));
}

#[test]
fn a_parent_edit_does_not_use_the_source_of_a_separate_native_tpsl_order() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"X","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"1","price":"60000","state":"live","attachAlgoOrders":[{"tpTriggerPrice":"65000","tpOrderPrice":"-1","tpTriggerPriceType":"mark"}]}]}"#);
    amend(&mut h, OrderType::Limit, Some(60100.0), None);
    h.reply(
        "amend-order",
        r#"{"code":"0","data":{"orderId":"X","code":"0"}}"#,
    );
    let read = h.take("order-detail");
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"T1","orderId":"X","side":"buy","size":"1","tpTriggerPrice":"65000","tpTriggerPriceType":"last","state":"live"}]}"#);
    h.respond(read, r#"{"code":"0","data":[{"instId":"ETH-USDT","orderId":"X","price":"1"},{"instId":"BTC-USDT","orderId":"X","tpslId":"T1","price":"2"},{"instId":"BTC-USDT","orderId":"X","price":"60100","tpTriggerPrice":"65000","tpOrderPrice":"-1","tpTriggerPriceType":"mark","state":"live"}]}"#);
    assert!(done(&h), "{:?}", failure(&h));
    assert_eq!(stored(&h, "X").price, 60100.0);
    assert_eq!(
        stored(&h, "T1__take_profit")
            .extra
            .as_ref()
            .unwrap()
            .tp_trigger_type,
        Some(StopTriggerType::LastPrice)
    );
}

#[test]
fn terminal_private_updates_leave_a_delayed_readback_to_decide() {
    for reference in [r#","slTriggerPriceType":"mark""#, ""] {
        let mut h = Harness::new();
        bracket(&mut h);
        amend(&mut h, OrderType::StopLoss, Some(56000.0), None);
        h.reply(
            "amend-tpsl",
            r#"{"code":"0","data":{"tpslId":"500","code":"0"}}"#,
        );
        let read = h.take("orders-tpsl-pending");
        h.ws(&BRACKET_FRAME.replace("55000", "56000").replace(
            r#""slTriggerPriceType":"last""#,
            r#""slTriggerPriceType":"mark""#,
        ));
        h.ws(&BRACKET_FRAME
            .replace("55000", "56000")
            .replace(r#""state":"live""#, r#""state":"canceled""#));
        let body = format!(
            r#"{{"code":"0","data":[{{"tpslId":"500","tpTriggerPrice":"65000","slTriggerPrice":"56000","state":"live"{reference}}}]}}"#
        );
        h.respond(read, &body);
        if !done(&h) && failure(&h).is_none() {
            fire_next_timer(&mut h);
            every_read(&mut h, "orders-tpsl-pending", 200, &body);
        }
        // As on master, the read decides, never the stream's terminal row: a read whose
        // source differs from the planned one is the only failure.
        if reference.is_empty() {
            assert!(done(&h), "{:?}", failure(&h));
        } else {
            assert!(
                failure(&h)
                    .unwrap()
                    .message
                    .contains("slTriggerPriceType reads \"mark\", expected \"last\"")
            );
        }
    }
}

#[test]
fn an_open_tpsl_read_back_after_a_terminal_private_row_is_done() {
    let mut h = Harness::new();
    let read = tpsl_edit_leaves_pending(&mut h);
    h.ws(&BRACKET_FRAME.replace(r#""state":"live""#, r#""state":"canceled""#));
    h.respond(read, r#"{"code":"0","data":[{"tpslId":"500","instId":"BTC-USDT","tpTriggerPrice":"65000","slTriggerPrice":"56000","size":"4","state":"live"}]}"#);
    // As on master, the read decides: the stream's terminal row fails no accepted edit.
    assert!(done(&h), "{:?}", failure(&h));
    assert!(
        h.e.store()
            .order("500__stop_loss")
            .is_none_or(|stop| { stop.status == safe_cex_engine::model::OrderStatus::Canceled })
    );
}

#[test]
fn a_readback_cannot_mutate_a_replaced_projected_row() {
    let mut h = Harness::new();
    plain(&mut h, "0", "live", "limit");
    amend(&mut h, OrderType::Limit, Some(61000.0), None);
    h.reply("amend-order", LIVE_RACE_ACK);
    h.e.store_mut().update_order("12", |order| {
        order.symbol = "ETHUSDT".into();
    });
    h.reply("order-detail", r#"{"code":"0","data":{"instId":"BTC-USDT","orderId":"12","price":"61000","state":"live"}}"#);
    assert!(done(&h), "{:?}", failure(&h));
    assert_eq!(stored(&h, "12").price, 60000.0);
}

#[test]
fn a_newer_sibling_and_parent_geometry_blocks_old_proof_and_the_census_guides_the_next_edit() {
    let mut h = Harness::new();
    attached(&mut h, "0", "live");
    amend(&mut h, OrderType::StopLoss, Some(56000.0), None);
    h.reply("amend-order", LIVE_RACE_ACK);
    let read = h.take("order-detail");
    h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"0","price":"61000","state":"live","tpTriggerPrice":"67000","slTriggerPrice":"56000"}]}"#);
    h.respond(read, r#"{"code":"0","data":{"orderId":"12","price":"60000","size":"10","tpTriggerPrice":"65000","slTriggerPrice":"56000","state":"live"}}"#);
    assert!(done(&h), "{:?}", failure(&h));
    assert_eq!(stored(&h, "12__stop_loss").price, 55000.0);

    // As on master, the attached legs take the entry's new geometry from the census.
    fire_census(&mut h);
    h.reply("orders-pending", r#"{"code":"0","data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"0","price":"61000","state":"live","tpTriggerPrice":"67000","tpOrderPrice":"-1","slTriggerPrice":"56000","slOrderPrice":"-1"}]}"#);
    h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
    h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
    h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
    h.actions.clear();
    amend(&mut h, OrderType::StopLoss, Some(56500.0), None);
    h.reply("amend-order", LIVE_RACE_ACK);
    h.reply("order-detail", r#"{"code":"0","data":{"orderId":"12","price":"61000","size":"10","tpTriggerPrice":"67000","slTriggerPrice":"56500","state":"live"}}"#);
    assert!(done(&h), "{:?}", failure(&h));
}

#[test]
fn a_source_only_frame_survives_a_known_partial_fill() {
    let mut h = Harness::new();
    plain(&mut h, "2", "partially_filled", "limit");
    // A complete frame without its fill quantity keeps the known fill.
    h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","price":"60000","state":"partially_filled","slTriggerPriceType":"mark"}]}"#);
    let order = stored(&h, "12");
    assert_eq!(order.filled, 0.002);
    assert_eq!(
        order.extra.as_ref().unwrap().sl_trigger_type,
        Some(StopTriggerType::MarkPrice)
    );
}

#[test]
fn a_partially_canceled_readback_at_the_edited_terms_proves_the_edit() {
    let mut h = Harness::new();
    let read = tpsl_edit_leaves_pending(&mut h);
    h.respond(read, r#"{"code":"0","data":[{"tpslId":"500","instId":"BTC-USDT","tpTriggerPrice":"65000","slTriggerPrice":"56000","size":"4","state":"partially_canceled"}]}"#);
    // As on master, only `canceled` and `order_failed` end the edit.
    assert!(done(&h), "{:?}", failure(&h));
}

#[test]
fn a_terminal_frame_keeps_conflicting_source_evidence_for_effective_history() {
    let mut h = Harness::new();
    let read = tpsl_edit_leaves_pending(&mut h);
    h.ws(&BRACKET_FRAME.replace(
        r#""slTriggerPriceType":"last""#,
        r#""slTriggerPriceType":"mark""#,
    ));
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"500","state":"effective"}]}"#);
    h.respond(read, r#"{"code":"0","data":[{"tpslId":"500","instId":"BTC-USDT","tpTriggerPrice":"65000","slTriggerPrice":"56000","size":"4","state":"effective"}]}"#);
    assert!(done(&h), "{:?}", failure(&h));
}

#[test]
fn sparse_private_updates_leave_the_known_order() {
    // A private row without its size maps to nothing; a complete row replaces the flags.
    use safe_cex_engine::model::TimeInForce;
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderId":"12","orderCategory":"normal","orderType":"post_only","side":"sell","size":"10","price":"60000","reduceOnly":true,"state":"live"}]}"#);
    h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderId":"12","orderCategory":"normal","slTriggerPriceType":"mark"}]}"#);
    h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderId":"12","orderCategory":"normal","orderType":"limit","reduceOnly":false}]}"#);
    let order = stored(&h, "12");
    assert!(order.reduce_only);
    assert_eq!(order.time_in_force, Some(TimeInForce::PostOnly));
    h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderId":"12","orderCategory":"normal","orderType":"limit","side":"sell","size":"10","price":"60000","reduceOnly":false,"state":"live"}]}"#);
    let order = stored(&h, "12");
    assert!(!order.reduce_only);
    assert_eq!(order.time_in_force, Some(TimeInForce::GoodTillCancel));
}

#[test]
fn a_second_terminal_source_observation_fences_effective_history() {
    let mut h = Harness::new();
    let read = tpsl_edit_leaves_pending(&mut h);
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"500","slTriggerPriceType":"last","state":"effective"}]}"#);
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"500","slTriggerPriceType":"mark","state":"effective"}]}"#);
    h.respond(read, r#"{"code":"0","data":[{"tpslId":"500","instId":"BTC-USDT","tpTriggerPrice":"65000","slTriggerPrice":"56000","slTriggerPriceType":"last","size":"4","state":"effective"}]}"#);
    assert!(done(&h), "{:?}", failure(&h));
}

#[test]
fn terminal_detail_proves_a_limit_edit_and_refreshes_without_a_private_frame() {
    let mut h = Harness::new();
    plain(&mut h, "0", "live", "limit");
    amend(&mut h, OrderType::Limit, Some(61000.0), None);
    h.reply("amend-order", LIVE_RACE_ACK);
    h.reply(
        "order-detail",
        &FILLED_AT_60000.replace("60000.0", "61000.0"),
    );
    assert!(done(&h), "{:?}", failure(&h));
    assert!(
        h.pending
            .iter()
            .any(|r| r.url.contains("/api/v1/trade/orders-pending"))
    );
    h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
    h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
    h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
    assert!(h.e.store().order("12").is_none());
}

#[test]
fn native_tpsl_first_alias_can_explicitly_remove_a_leg() {
    // The clear waits for the census, as on master; a conflicting alias clears nothing.
    for prior_alias in ["", "different"] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        h.ws(&BRACKET_FRAME.replace(
            r#""tpslId":"500""#,
            &format!(r#""tpslId":"500","algoId":"{prior_alias}""#),
        ));
        assert!(h.e.store().order("500__take_profit").is_some());
        h.ws(&BRACKET_FRAME
            .replace(r#""tpslId":"500""#, r#""tpslId":"500","algoId":"A1""#)
            .replace(r#""tpTriggerPrice":"65000""#, r#""tpTriggerPrice":null"#));
        assert!(h.e.store().order("500__take_profit").is_some());
        refresh_native_stop(
            &mut h,
            r#","algoId":"A1","tpTriggerPrice":null,"slTriggerPrice":"55000","slTriggerPriceType":"last""#,
        );
        assert_eq!(
            h.e.store().order("500__take_profit").is_none(),
            prior_alias.is_empty()
        );
        assert!(h.e.store().order("500__stop_loss").is_some());
    }
}

#[test]
fn malformed_native_trigger_reads_as_master_does() {
    // As on master: malformed text reads 0 and the census then ends the leg; a bool, array
    // or object fails the row on the stream and in the census, so the leg stays.
    for (invalid, removed) in [
        (r#""invalid""#, true),
        ("true", false),
        ("[]", false),
        ("{}", false),
    ] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        h.ws(BRACKET_FRAME);
        h.ws(&BRACKET_FRAME.replace(
            r#""tpTriggerPrice":"65000""#,
            &format!(r#""tpTriggerPrice":{invalid}"#),
        ));
        assert!(h.e.store().order("500__take_profit").is_some(), "{invalid}");
        refresh_native_stop(
            &mut h,
            &format!(
                r#","tpTriggerPrice":{invalid},"slTriggerPrice":"55000","slTriggerPriceType":"last""#
            ),
        );
        assert_eq!(
            h.e.store().order("500__take_profit").is_none(),
            removed,
            "{invalid}"
        );
        assert_eq!(stored(&h, "500__stop_loss").price, 55000.0);
    }
}

#[test]
fn malformed_attached_trigger_reads_as_master_does() {
    // As on master: malformed text reads 0 and the census then ends the leg; a bool, array
    // or object fails the row on the stream and in the census, so the leg stays.
    for (invalid, removed) in [
        (r#""invalid""#, true),
        ("true", false),
        ("[]", false),
        ("{}", false),
    ] {
        let mut h = Harness::new();
        attached(&mut h, "0", "live");
        let row = format!(
            r#"{{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"0","price":"60000","state":"live","attachAlgoOrders":[{{"tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":{invalid},"slOrderPrice":"-1"}}]}}"#
        );
        h.ws(&format!(
            r#"{{"arg":{{"channel":"orders"}},"data":[{row}]}}"#
        ));
        assert!(h.e.store().order("12__stop_loss").is_some(), "{invalid}");
        fire_census(&mut h);
        h.reply(
            "orders-pending",
            &format!(r#"{{"code":"0","data":[{row}]}}"#),
        );
        h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
        h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
        h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
        assert_eq!(
            h.e.store().order("12__stop_loss").is_none(),
            removed,
            "{invalid}"
        );
        assert_eq!(stored(&h, "12__take_profit").price, 65000.0);
    }
}

#[test]
fn sparse_conditional_updates_leave_the_known_order() {
    // As on master: an unreadable size fails the row, and a frame without its order type
    // maps to nothing, on the stream and in the census.
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","algoId":"78","orderType":"trigger","side":"sell","size":"3","triggerPrice":"61000","orderPrice":"60900","reduceOnly":true,"state":"live"}]}"#);
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","algoId":"78","orderType":"trigger","triggerPrice":"62000","size":["bad"]}]}"#);
    assert_eq!(stored(&h, "78").price, 61000.0);
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","algoId":"78","triggerPrice":"62000"}]}"#);
    assert_eq!(stored(&h, "78").price, 61000.0);
    assert!(stored(&h, "78").reduce_only);
    fire_census(&mut h);
    h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
    h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
    h.reply("orders-algo-pending", r#"{"code":"0","data":[{"instId":"BTC-USDT","algoId":"78","orderType":"trigger","triggerPrice":"63000","size":["bad"]}]}"#);
    h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
    assert_eq!(stored(&h, "78").price, 61000.0);
    assert!(stored(&h, "78").reduce_only);
}

#[test]
fn linked_clear_does_not_clear_a_replacement_parent_generation() {
    for rest in [false, true] {
        let mut h = Harness::new();
        attached(&mut h, "0", "live");
        h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderId":"12","clientOrderId":"callerA","orderCategory":"pre_tp_sl","orderType":"limit","side":"buy","size":"10","price":"60000","slTriggerPrice":"55000","slTriggerPriceType":"mark","state":"live"}]}"#);
        h.ws(&format!(
            r#"{{"arg":{{"channel":"orders-algo"}},"data":[{LINKED_BOTH}]}}"#
        ));
        let replacement = r#"{"instId":"BTC-USDT","orderId":"12","clientOrderId":"callerB","orderCategory":"pre_tp_sl","orderType":"limit","side":"buy","size":"10","price":"60000","slTriggerPrice":"56000","slTriggerPriceType":"mark","state":"live"}"#;
        h.ws(&format!(
            r#"{{"arg":{{"channel":"orders"}},"data":[{replacement}]}}"#
        ));
        let clear = LINKED_CLEARED;
        // As on master, the private clear waits for the census.
        h.ws(&format!(
            r#"{{"arg":{{"channel":"orders-algo"}},"data":[{clear}]}}"#
        ));
        if rest {
            fire_census(&mut h);
            h.reply(
                "orders-pending",
                &format!(r#"{{"code":"0","data":[{replacement}]}}"#),
            );
            h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
            h.reply(
                "orders-tpsl-pending",
                &format!(r#"{{"code":"0","data":[{clear}]}}"#),
            );
            h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
            h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
        }
        assert_eq!(stored(&h, "12").client_order_id.as_deref(), Some("callerB"));
        assert_eq!(
            stored(&h, "12").extra.as_ref().unwrap().sl_trigger_type,
            Some(safe_cex_engine::model::StopTriggerType::MarkPrice)
        );
        assert!(h.e.store().order("12__stop_loss").is_some(), "rest={rest}");
    }
}

#[test]
fn a_linked_native_clear_leaves_a_tagged_entrys_stop() {
    for rest in [false, true] {
        let mut h = Harness::new();
        attached(&mut h, "0", "live");
        h.ws(&format!(
            r#"{{"arg":{{"channel":"orders-algo"}},"data":[{LINKED_BOTH}]}}"#
        ));
        let tagged = r#"{"instId":"BTC-USDT","orderId":"12","clientOrderId":"callerA","orderCategory":"pre_tp_sl","orderType":"limit","side":"buy","size":"10","price":"60000","slTriggerPrice":"56000","slTriggerPriceType":"mark","state":"live"}"#;
        h.ws(&format!(
            r#"{{"arg":{{"channel":"orders"}},"data":[{tagged}]}}"#
        ));
        assert!(h.e.store().order("12__stop_loss").is_some());
        let clear = LINKED_CLEARED;
        // As on master, the private clear waits for the census.
        h.ws(&format!(
            r#"{{"arg":{{"channel":"orders-algo"}},"data":[{clear}]}}"#
        ));
        if rest {
            fire_census(&mut h);
            h.reply(
                "orders-pending",
                &format!(r#"{{"code":"0","data":[{tagged}]}}"#),
            );
            h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
            h.reply(
                "orders-tpsl-pending",
                &format!(r#"{{"code":"0","data":[{clear}]}}"#),
            );
            h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
            h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
        }
        assert_eq!(stored(&h, "12").client_order_id.as_deref(), Some("callerA"));
        // As on master, ending the linked native stop leaves the entry's own stop, which
        // takes the entry's newer price from the census.
        let stop = if rest { 56000.0 } else { 55000.0 };
        assert_eq!(stored(&h, "12__stop_loss").price, stop, "rest={rest}");
    }
}

#[test]
fn linked_native_clear_leaves_the_entry_to_its_own_row() {
    // As on master, the entry follows its own census row: a row without its stop drops
    // the stop and its reference; the linked native clear changes nothing on it.
    use safe_cex_engine::model::StopTriggerType;
    for rest in [false, true] {
        let mut h = Harness::new();
        let sources = r#","slTriggerPriceType":"mark","tpTriggerPriceType":"last""#;
        attached_with_sources(&mut h, "0", "live", sources);
        h.ws(&format!(
            r#"{{"arg":{{"channel":"orders-algo"}},"data":[{LINKED_BOTH}]}}"#
        ));
        let clear = LINKED_CLEARED;
        // As on master, the private clear waits for the census.
        h.ws(&format!(
            r#"{{"arg":{{"channel":"orders-algo"}},"data":[{clear}]}}"#
        ));
        if rest {
            fire_census(&mut h);
            h.reply("orders-pending", r#"{"code":"0","data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"0","price":"60000","state":"live","tpTriggerPrice":"65000","tpOrderPrice":"-1","tpTriggerPriceType":"last"}]}"#);
            h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
            h.reply(
                "orders-tpsl-pending",
                &format!(r#"{{"code":"0","data":[{clear}]}}"#),
            );
            h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
            h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
        }
        let extra = stored(&h, "12").extra.unwrap();
        let stop = (!rest).then_some(StopTriggerType::MarkPrice);
        assert_eq!(extra.sl_trigger_type, stop, "rest={rest}");
        assert_eq!(extra.tp_trigger_type, Some(StopTriggerType::LastPrice));
        assert_eq!(h.e.store().order("12__stop_loss").is_none(), rest);
    }
}

#[test]
fn a_conditional_frame_without_its_stop_ends_it() {
    // Each row states its legs whole, as on master: a later frame without the stop ends it.
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","algoId":"78","orderType":"trigger","side":"buy","size":"3","triggerPrice":"61000","orderPrice":"60900","triggerPriceType":"mark","marginMode":"isolated","positionSide":"long","state":"live","slTriggerPrice":"55000","slOrderPrice":"-1"}]}"#);
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","algoId":"78","orderType":"trigger","side":"buy","size":"3","triggerPrice":"61000","orderPrice":"60900","triggerPriceType":"mark","marginMode":"isolated","positionSide":"long","state":"live","tpTriggerPrice":"65000"}]}"#);
    let legs = replaced_legs(&mut h);
    assert_eq!(legs["tpTriggerPrice"], "65000", "{legs}");
    assert!(legs.get("slTriggerPrice").is_none(), "{legs}");
}

#[test]
fn a_conditional_with_unknown_attached_stop_source_is_not_canceled_for_an_edit() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","algoId":"78","orderType":"trigger","side":"buy","size":"3","triggerPrice":"61000","orderPrice":"60900","triggerPriceType":"mark","marginMode":"isolated","positionSide":"long","state":"live","slTriggerPrice":"55000","slOrderPrice":"-1"}]}"#);
    amend(&mut h, OrderType::Conditional, Some(61500.0), None);
    assert!(
        failure(&h)
            .unwrap()
            .message
            .contains("stop-loss trigger source")
    );
    assert!(!destructive(&h));
}

#[test]
fn tpsl_readback_accepts_an_omitted_alias_and_rejects_a_conflicting_alias() {
    for alias in ["", r#","algoId":"foreign""#] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        h.ws(&BRACKET_FRAME.replace(r#""tpslId":"500""#, r#""tpslId":"500","algoId":"A1""#));
        amend(&mut h, OrderType::StopLoss, Some(56000.0), None);
        h.reply(
            "amend-tpsl",
            r#"{"code":"0","data":{"tpslId":"500","code":"0"}}"#,
        );
        let detail = format!(
            r#"{{"code":"0","data":[{{"tpslId":"500","tpTriggerPrice":"65000","slTriggerPrice":"56000","slTriggerPriceType":"last","state":"live"{alias}}}]}}"#
        );
        if alias.is_empty() {
            h.reply("orders-tpsl-pending", &detail);
            assert!(done(&h));
        } else {
            for _ in 0..3 {
                h.reply("orders-tpsl-pending", &detail);
                fire_next_timer(&mut h);
            }
            h.reply("orders-tpsl-history", &detail);
            assert!(!done(&h));
            assert!(failure(&h).unwrap().message.contains("is not listed"));
        }
    }
}

#[test]
fn a_foreign_terminal_alias_cannot_override_the_known_stop_source() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(&BRACKET_FRAME.replace(r#""tpslId":"500""#, r#""tpslId":"500","algoId":"A1""#));
    let read = tpsl_edit_history_read(&mut h);
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"500","slTriggerPriceType":"last","state":"effective"}]}"#);
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"500","algoId":"foreign","slTriggerPriceType":"mark","state":"effective"}]}"#);
    h.respond(read, r#"{"code":"0","data":[{"tpslId":"500","instId":"BTC-USDT","tpTriggerPrice":"65000","slTriggerPrice":"56000","slTriggerPriceType":"last","state":"effective"}]}"#);
    assert!(done(&h), "{:?}", failure(&h));
}

#[test]
fn a_late_native_alias_fences_conflicting_rest_readback() {
    let mut h = Harness::new();
    bracket(&mut h);
    amend(&mut h, OrderType::StopLoss, Some(56000.0), None);
    h.reply(
        "amend-tpsl",
        r#"{"code":"0","data":{"tpslId":"500","code":"0"}}"#,
    );
    h.ws(&BRACKET_FRAME.replace(r#""tpslId":"500""#, r#""tpslId":"500","algoId":"A1""#));
    let foreign = r#"{"code":"0","data":[{"tpslId":"500","algoId":"foreign","tpTriggerPrice":"65000","slTriggerPrice":"56000","slTriggerPriceType":"last","state":"live"}]}"#;
    for _ in 0..3 {
        h.reply("orders-tpsl-pending", foreign);
        assert!(!done(&h));
        fire_next_timer(&mut h);
    }
    h.reply("orders-tpsl-history", foreign);
    assert!(!done(&h));
    assert!(failure(&h).unwrap().message.contains("is not listed"));
    assert_eq!(stored(&h, "500__stop_loss").price, 55000.0);
}

#[test]
fn terminal_amend_readback_cannot_close_a_replacement_caller() {
    for replaced in [false, true] {
        let mut h = Harness::new();
        plain(&mut h, "0", "live", "limit");
        h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderId":"12","orderCategory":"normal","orderType":"limit","side":"buy","size":"10","price":"60000","clientOrderId":"callerA","state":"live"}]}"#);
        amend(&mut h, OrderType::Limit, Some(61000.0), None);
        h.reply("amend-order", LIVE_RACE_ACK);
        if replaced {
            h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderId":"12","orderCategory":"normal","orderType":"limit","side":"buy","size":"10","price":"60000","clientOrderId":"callerB","state":"live"}]}"#);
        }
        let caller = if replaced { "callerA" } else { "foreign" };
        every_read(
            &mut h,
            "order-detail",
            200,
            &format!(
                r#"{{"code":"0","data":{{"orderId":"12","clientOrderId":"{caller}","price":"61000","size":"10","state":"filled"}}}}"#
            ),
        );
        // The read is done but proves nothing for the order the store now holds.
        assert!(done(&h), "replaced={replaced}: {:?}", failure(&h));
        assert_eq!(stored(&h, "12").price, 60000.0);
        assert_eq!(limit_status(&h), safe_cex_engine::model::OrderStatus::Open);
    }
}

#[test]
fn filled_resize_readback_applies_the_verified_quantity() {
    let mut h = Harness::new();
    plain(&mut h, "0", "live", "limit");
    amend(&mut h, OrderType::Limit, None, Some(12.0));
    h.reply("amend-order", LIVE_RACE_ACK);
    h.reply(
        "order-detail",
        r#"{"code":"0","data":{"orderId":"12","price":"60000","size":"12","state":"filled"}}"#,
    );
    assert!(done(&h), "{:?}", failure(&h));
    // As on master, the read applies the proven size; the census closes the order.
    assert_eq!(limit_status(&h), safe_cex_engine::model::OrderStatus::Open);
    assert_eq!(stored(&h, "12").amount, 0.012);
}

/// BloFin's documented `orders-algo` push: a trigger order names its algoId as its
/// `tpslId`, and its attached legs ride `attachAlgoOrders` beside top-level nulls.
const DOCUMENTED_TRIGGER: &str = r#"{"instType":"SWAP","instId":"BTC-USDT","tpslId":"11779984","algoId":"11779984","clientOrderId":"","size":"100","orderType":"trigger","side":"buy","positionSide":"long","marginMode":"cross","leverage":"10","state":"live","tpTriggerPrice":null,"tpOrderPrice":null,"slTriggerPrice":null,"slOrderPrice":null,"triggerPrice":"73000.000000000000000000","triggerPriceType":"last","orderPrice":"-1","actualSize":"","actualSide":null,"reduceOnly":"false","cancelType":"not_canceled","createTime":"1731057086771","updateTime":"1731057086771","brokerId":"","attachAlgoOrders":[{"tpTriggerPrice":"75000","tpTriggerPriceType":"market","tpOrderPrice":"-1","slTriggerPriceType":null,"slTriggerPrice":null,"slOrderPrice":null}]}"#;

fn documented_trigger(h: &mut Harness, state: &str) {
    h.ws(&format!(
        r#"{{"action":"snapshot","arg":{{"channel":"orders-algo"}},"data":[{}]}}"#,
        DOCUMENTED_TRIGGER.replace(r#""state":"live""#, &format!(r#""state":"{state}""#))
    ));
}

#[test]
fn documented_trigger_push_is_a_conditional_through_its_terminal_states() {
    use safe_cex_engine::model::OrderStatus;
    for (state, status) in [
        ("canceled", OrderStatus::Canceled),
        ("effective", OrderStatus::Closed),
    ] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        documented_trigger(&mut h, "live");
        let live = stored(&h, "11779984");
        assert_eq!(live.kind, OrderType::Conditional);
        assert_eq!(live.status, OrderStatus::Open);
        assert_eq!(live.price, 73000.0);
        documented_trigger(&mut h, state);
        assert_eq!(stored(&h, "11779984").status, status, "{state}");
    }
}

#[test]
fn documented_trigger_reads_its_attached_leg_beside_top_level_nulls() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    documented_trigger(&mut h, "live");
    amend(&mut h, OrderType::Conditional, Some(73500.0), None);
    // An attached leg means the move cannot ride amend-algo alone.
    assert!(
        !h.pending.iter().any(|r| r.url.contains("amend-algo")),
        "{:?}",
        h.pending.iter().map(|r| &r.url).collect::<Vec<_>>()
    );
}

/// A live trigger order 78 with the given attachment, from its `orders-algo` push.
fn conditional_with(h: &mut Harness, attachment: &str) {
    h.open_private();
    h.seed();
    h.ws(&format!(
        r#"{{"arg":{{"channel":"orders-algo"}},"data":[{}]}}"#,
        conditional_row(&format!(r#","attachAlgoOrders":{attachment}"#))
    ));
}

fn conditional_row(rest: &str) -> String {
    format!(
        r#"{{"algoId":"78","clientOrderId":"","instId":"BTC-USDT","marginMode":"cross","positionSide":"net","side":"buy","orderType":"trigger","size":"3","state":"live","triggerPrice":"61000","triggerPriceType":"last","orderPrice":"-1"{rest}}}"#
    )
}

fn census_algo_rows(h: &mut Harness, row: &str) {
    fire_census(h);
    h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
    h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
    h.reply(
        "orders-algo-pending",
        &format!(r#"{{"code":"0","data":[{row}]}}"#),
    );
    h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
}

/// Moves trigger 78 and returns the attached legs its replacement re-places.
fn replaced_legs(h: &mut Harness) -> serde_json::Value {
    amend(h, OrderType::Conditional, Some(61500.0), None);
    h.reply(
        "cancel-algo",
        r#"{"code":"0","data":[{"algoId":"78","code":"0"}]}"#,
    );
    fire_next_timer(h);
    body(&h.take("order-algo"))["attachAlgoOrders"][0].clone()
}

const BOTH_LEGS: &str = r#"[{"tpTriggerPrice":"65000","tpOrderPrice":"-1","tpTriggerPriceType":"last","slTriggerPrice":"55000","slOrderPrice":"54900","slTriggerPriceType":"mark"}]"#;

/// CX-F4: an unreadable (bool, array, object) attached price fails its row, as on
/// master: the known legs stay, and the next move re-places both.
#[test]
fn malformed_attachment_value_rejects_its_row_and_keeps_the_known_legs() {
    for malformed in ["true", "[1]", "{}"] {
        let mut h = Harness::new();
        conditional_with(&mut h, BOTH_LEGS);
        h.ws(&format!(
            r#"{{"arg":{{"channel":"orders-algo"}},"data":[{}]}}"#,
            conditional_row(&format!(
                r#","tpTriggerPrice":null,"slTriggerPrice":null,"attachAlgoOrders":[{{"tpTriggerPrice":"66000","tpOrderPrice":"-1","tpTriggerPriceType":"last","slTriggerPrice":{malformed}}}]"#
            ))
        ));
        let legs = replaced_legs(&mut h);
        assert_eq!(legs["slTriggerPrice"], "55000", "{malformed}: {legs}");
        assert_eq!(legs["tpTriggerPrice"], "65000", "{malformed}: {legs}");
    }
}

/// CX-F5: each row states its legs whole, as on master, so a leg that arrives without an
/// execution price is re-placed at market, after a changed trigger or a clear and re-add.
#[test]
fn a_leg_without_an_execution_price_is_replaced_at_market() {
    for via_census in [true, false] {
        let mut h = Harness::new();
        conditional_with(&mut h, BOTH_LEGS);
        if via_census {
            census_algo_rows(
                &mut h,
                &conditional_row(
                    r#","attachAlgoOrders":[{"slTriggerPrice":"53000","slTriggerPriceType":"mark"}]"#,
                ),
            );
        } else {
            for stop in [
                r#""slTriggerPrice":null"#,
                r#""slTriggerPrice":"53000","slTriggerPriceType":"mark""#,
            ] {
                h.ws(&format!(
                    r#"{{"arg":{{"channel":"orders-algo"}},"data":[{}]}}"#,
                    conditional_row(&format!(r#","attachAlgoOrders":[{{{stop}}}]"#))
                ));
            }
        }
        let legs = replaced_legs(&mut h);
        assert_eq!(
            legs["slTriggerPrice"], "53000",
            "census={via_census}: {legs}"
        );
        assert_eq!(legs["slOrderPrice"], "-1", "census={via_census}: {legs}");
    }
}

/// CX-F6: a blank top-level stop reads 0, as on master, on the census and the stream.
#[test]
fn a_blank_top_level_stop_clears_an_ordinary_entrys_stop() {
    let row = r#"{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"0","price":"60000","state":"live","tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"","slOrderPrice":""}"#;
    let mut h = Harness::new();
    attached(&mut h, "0", "live");
    assert!(h.e.store().order("12__stop_loss").is_some());
    h.handle(10_000.0, Event::TimerFired { timer: h.tick });
    h.collect();
    h.reply(
        "orders-pending",
        &format!(r#"{{"code":"0","data":[{row}]}}"#),
    );
    h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
    h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
    h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
    assert!(h.e.store().order("12__stop_loss").is_none());
    assert!(h.e.store().order("12__take_profit").is_some());

    let mut h = Harness::new();
    attached(&mut h, "0", "live");
    h.ws(&format!(
        r#"{{"arg":{{"channel":"orders"}},"data":[{row}]}}"#
    ));
    attached_move_reads(
        &mut h,
        r#"{"code":"0","data":{"orderId":"12","price":"61000","size":"10","tpTriggerPrice":"65000","tpOrderPrice":"-1","state":"live"}}"#,
    );
    assert!(done(&h), "{:?}", failure(&h).map(|e| e.message));
}

/// CX-F7: a complete row with no top-level legs and an empty, null or absent attachment
/// list has no legs, as on master: an ordinary entry's census clears both, and a trigger
/// order's push leaves it to move in place.
#[test]
fn a_complete_row_without_legs_clears_both() {
    for list in [
        r#","attachAlgoOrders":[]"#,
        r#","attachAlgoOrders":null"#,
        "",
    ] {
        let mut h = Harness::new();
        attached(&mut h, "0", "live");
        h.handle(10_000.0, Event::TimerFired { timer: h.tick });
        h.collect();
        h.reply("orders-pending", &format!(r#"{{"code":"0","data":[{{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"0","price":"60000","state":"live"{list}}}]}}"#));
        h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
        h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
        h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
        assert!(h.e.store().order("12__stop_loss").is_none(), "{list}");
        assert!(h.e.store().order("12__take_profit").is_none(), "{list}");

        let mut h = Harness::new();
        conditional_with(&mut h, BOTH_LEGS);
        h.ws(&format!(
            r#"{{"arg":{{"channel":"orders-algo"}},"data":[{}]}}"#,
            conditional_row(list)
        ));
        amend(&mut h, OrderType::Conditional, Some(61500.0), None);
        assert!(
            h.pending.iter().any(|r| r.url.contains("amend-algo")),
            "{list}: {:?}",
            h.pending.iter().map(|r| &r.url).collect::<Vec<_>>()
        );
        assert!(!destructive(&h), "{list}");
    }
}

/// CX-F8: as on master, a push that leaves a native leg out removes nothing; the census
/// does. Cancelling the take profit before it still keeps the stop, in place.
#[test]
fn a_push_without_the_stop_leaves_it_to_the_census() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(&BRACKET_FRAME.replace(
        r#""slTriggerPriceType":"last""#,
        r#""slTriggerPriceType":"mark""#,
    ));
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"500","tpTriggerPrice":"66000","state":"live"}]}"#);
    assert_eq!(stored(&h, "500__stop_loss").price, 55000.0);
    assert_eq!(stop_reference(&h), Some(StopTriggerType::MarkPrice));
    h.handle(
        1.0,
        Event::Command(Command::CancelOrders {
            command: 7,
            ids: vec!["500__take_profit".into()],
        }),
    );
    h.collect();
    assert!(!destructive(&h), "{:?}", failure(&h));
    assert_eq!(body(&h.take("amend-tpsl"))["newTpTriggerPrice"], "0");
}

/// As on master, an entry's fill frame without leg keys leaves both attached legs, with
/// their trigger types, to the census.
#[test]
fn an_entry_fill_frame_without_legs_leaves_them_to_the_census() {
    let mut h = Harness::new();
    let sources = r#","slTriggerPriceType":"mark","tpTriggerPriceType":"last""#;
    attached_with_sources(&mut h, "0", "live", sources);
    h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"2","averagePrice":"60000","price":"60000","state":"partially_filled"}]}"#);
    assert_eq!(stored(&h, "12").filled, 0.002);
    let stop = stored(&h, "12__stop_loss");
    assert_eq!(stop.price, 55000.0);
    assert_eq!(
        stop.extra.unwrap().sl_trigger_type,
        Some(StopTriggerType::MarkPrice)
    );
    let take_profit = stored(&h, "12__take_profit");
    assert_eq!(take_profit.price, 65000.0);
    assert_eq!(
        take_profit.extra.unwrap().tp_trigger_type,
        Some(StopTriggerType::LastPrice)
    );
    // CX-F15: a live frame without leg keys keeps both sources, so the next stop edit
    // still reads back the take profit it left alone, and a read-back without it fails.
    for (take_profit, verified) in [(r#""tpTriggerPrice":"65000","#, true), ("", false)] {
        let mut h = Harness::new();
        attached_with_sources(&mut h, "0", "live", sources);
        h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"0","price":"60000","state":"live"}]}"#);
        amend(&mut h, OrderType::StopLoss, Some(56000.0), None);
        h.reply(
            "amend-order",
            r#"{"code":"0","data":{"orderId":"12","code":"0"}}"#,
        );
        let read = h.take("order-detail");
        h.respond(read, &format!(r#"{{"code":"0","data":{{"orderId":"12","price":"60000","size":"10",{take_profit}"tpTriggerPriceType":"last","slTriggerPrice":"56000","slTriggerPriceType":"mark","state":"live"}}}}"#));
        assert_eq!(
            done(&h),
            verified,
            "{take_profit}: {:?}",
            failure(&h).map(|e| e.message)
        );
    }
}

/// CX-F9: as on master, a conditional update without its order type and trigger maps to
/// nothing: the known stop stays, and its unknown source still refuses the replacement.
#[test]
fn an_incomplete_conditional_update_keeps_the_known_stop() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","algoId":"78","orderType":"trigger","side":"buy","size":"3","triggerPrice":"61000","orderPrice":"60900","triggerPriceType":"mark","marginMode":"isolated","positionSide":"long","state":"live","slTriggerPrice":"55000","slOrderPrice":"-1"}]}"#);
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","algoId":"78","tpTriggerPrice":"65000"}]}"#);
    amend(&mut h, OrderType::Conditional, Some(61500.0), None);
    assert!(
        failure(&h).is_some_and(|error| error.message.contains("stop-loss trigger source")),
        "{:?}",
        failure(&h)
    );
    assert!(!destructive(&h));
}

/// CX-F11: as on master, a size that is a bool, array or object fails its row on the
/// stream and in the census: the known legs stay as they were.
#[test]
fn a_structurally_invalid_size_rejects_its_row() {
    for size in ["[]", "true", "{}"] {
        let mut h = Harness::new();
        bracket(&mut h);
        h.ws(&BRACKET_FRAME
            .replace(r#""size":"4""#, &format!(r#""size":{size}"#))
            .replace(r#""tpTriggerPrice":"65000""#, r#""tpTriggerPrice":"66000""#));
        assert_eq!(stored(&h, "500__take_profit").price, 65000.0, "{size}");
        fire_census(&mut h);
        h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
        h.reply("orders-tpsl-pending", &format!(r#"{{"code":"0","data":[{{"instId":"BTC-USDT","tpslId":"500","side":"sell","size":{size},"marginMode":"cross","positionSide":"net","state":"live","tpTriggerPrice":"65000","slTriggerPrice":null}}]}}"#));
        h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
        h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
        assert_eq!(stored(&h, "500__stop_loss").price, 55000.0, "{size}");
    }
}

/// As on master, a native push that maps no leg changes nothing; the census decides.
#[test]
fn native_tpsl_pushes_without_legs_change_nothing() {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    h.ws(&BRACKET_FRAME.replace(r#""tpslId":"500""#, r#""tpslId":"500","algoId":"A1""#));
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"500","slTriggerPriceType":"mark"}]}"#);
    assert_eq!(stop_reference(&h), Some(StopTriggerType::LastPrice));
    h.ws(r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"500","algoId":"A1","size":null,"tpTriggerPrice":null}]}"#);
    assert_eq!(stored(&h, "500__stop_loss").amount, 0.004);
    assert_eq!(stored(&h, "500__take_profit").price, 65000.0);
}

/// CX-F12: as on master, an update without its margin mode or position side records
/// them as missing, so the next replacement is refused before anything is sent.
#[test]
fn an_update_without_margin_mode_or_position_side_refuses_the_replacement() {
    for missing in [r#""marginMode":"cross","#, r#""positionSide":"net","#] {
        let mut h = Harness::new();
        conditional_with(&mut h, BOTH_LEGS);
        h.ws(&format!(
            r#"{{"arg":{{"channel":"orders-algo"}},"data":[{}]}}"#,
            conditional_row(&format!(r#","attachAlgoOrders":{BOTH_LEGS}"#)).replace(missing, "")
        ));
        amend(&mut h, OrderType::Conditional, Some(61500.0), None);
        assert!(failure(&h).is_some(), "{missing}");
        assert!(
            h.pending
                .iter()
                .all(|r| r.method == safe_cex_engine::Method::Get),
            "{missing}: {:?}",
            h.pending.iter().map(|r| &r.url).collect::<Vec<_>>()
        );
    }
}

/// CX-F13: as on master, a census that ends a linked native stop leaves the entry alone,
/// even after the entry gained a caller and was replaced by another.
#[test]
fn a_linked_native_clear_never_touches_a_replaced_entry() {
    let mut h = Harness::new();
    attached(&mut h, "0", "live");
    h.ws(&format!(
        r#"{{"arg":{{"channel":"orders-algo"}},"data":[{LINKED_BOTH}]}}"#
    ));
    let entry = |caller: &str, stop: &str| {
        format!(
            r#"{{"instId":"BTC-USDT","orderId":"12","clientOrderId":"{caller}","orderCategory":"pre_tp_sl","orderType":"limit","side":"buy","size":"10","price":"60000","slTriggerPrice":"{stop}","slTriggerPriceType":"mark","state":"live"}}"#
        )
    };
    h.ws(&format!(
        r#"{{"arg":{{"channel":"orders"}},"data":[{}]}}"#,
        entry("callerA", "55000")
    ));
    let replacement = entry("callerB", "56000");
    h.ws(&format!(
        r#"{{"arg":{{"channel":"orders"}},"data":[{replacement}]}}"#
    ));
    fire_census(&mut h);
    h.reply(
        "orders-pending",
        &format!(r#"{{"code":"0","data":[{replacement}]}}"#),
    );
    h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
    h.reply(
        "orders-tpsl-pending",
        &format!(r#"{{"code":"0","data":[{LINKED_CLEARED}]}}"#),
    );
    h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
    h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
    assert!(h.e.store().order("500__stop_loss").is_none());
    assert_eq!(stored(&h, "12").client_order_id.as_deref(), Some("callerB"));
    assert_eq!(
        stored(&h, "12").extra.unwrap().sl_trigger_type,
        Some(StopTriggerType::MarkPrice)
    );
    assert_eq!(stored(&h, "12__stop_loss").price, 56000.0);
}

/// CX-F16: as on master, a census row on another instrument type maps nothing and
/// changes nothing on the entry its id names.
#[test]
fn a_foreign_native_census_row_leaves_the_entry_alone() {
    let mut h = Harness::new();
    attached_with_sources(&mut h, "0", "live", r#","slTriggerPriceType":"mark""#);
    h.ws(&format!(
        r#"{{"arg":{{"channel":"orders-algo"}},"data":[{LINKED_BOTH}]}}"#
    ));
    fire_census(&mut h);
    h.reply("orders-pending", r#"{"code":"0","data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"0","price":"60000","state":"live","tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"55000","slOrderPrice":"-1","slTriggerPriceType":"mark"}]}"#);
    h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
    h.reply(
        "orders-tpsl-pending",
        &format!(
            r#"{{"code":"0","data":[{}]}}"#,
            LINKED_CLEARED.replace(r#"{"instId""#, r#"{"instType":"SPOT","instId""#)
        ),
    );
    h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
    h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
    assert_eq!(
        stored(&h, "12").extra.unwrap().sl_trigger_type,
        Some(StopTriggerType::MarkPrice)
    );
}

/// CX-F14: as on master, the census alone ends the linked take profit, whether or not a
/// stop-only push came first; the entry's own legs then follow the entry's row alone.
#[test]
fn a_stop_only_census_follows_master_with_or_without_a_push() {
    for (push, entry_take_profit) in [(true, true), (true, false), (false, true), (false, false)] {
        let mut h = Harness::new();
        attached(&mut h, "0", "live");
        h.ws(&format!(
            r#"{{"arg":{{"channel":"orders-algo"}},"data":[{LINKED_BOTH}]}}"#
        ));
        let stop_only = LINKED_BOTH.replace(r#""tpTriggerPrice":"65000","#, "");
        if push {
            h.ws(&format!(
                r#"{{"arg":{{"channel":"orders-algo"}},"data":[{stop_only}]}}"#
            ));
            assert_eq!(stored(&h, "500__take_profit").price, 65000.0);
        }
        fire_census(&mut h);
        let take_profit = if entry_take_profit {
            r#""tpTriggerPrice":"65000","tpOrderPrice":"-1","#
        } else {
            ""
        };
        h.reply("orders-pending", &format!(r#"{{"code":"0","data":[{{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"0","price":"60000","state":"live",{take_profit}"slTriggerPrice":"55000","slOrderPrice":"-1"}}]}}"#));
        h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
        h.reply(
            "orders-tpsl-pending",
            &format!(r#"{{"code":"0","data":[{stop_only}]}}"#),
        );
        h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
        h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
        assert!(h.e.store().order("500__take_profit").is_none());
        assert_eq!(stored(&h, "500__stop_loss").price, 55000.0);
        assert_eq!(
            h.e.store().order("12__take_profit").is_some(),
            entry_take_profit,
            "push={push}"
        );
    }
}

/// As on master, a native census row that maps nothing keeps only the copies its own ids
/// name: an entry it no longer names follows the entry's own row.
#[test]
fn a_rejected_native_row_keeps_only_its_own_copies() {
    let mut h = Harness::new();
    attached(&mut h, "0", "live");
    h.ws(&BRACKET_FRAME.replace(
        r#""tpslId":"500","side":"sell""#,
        r#""tpslId":"500","orderId":"12","side":"buy""#,
    ));
    fire_census(&mut h);
    h.reply("orders-pending", r#"{"code":"0","data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","size":"10","price":"60000","state":"live"}]}"#);
    h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
    h.reply(
        "orders-tpsl-pending",
        r#"{"code":"0","data":[{"instId":"BTC-USDT","tpslId":"500","state":"live"}]}"#,
    );
    h.reply("orders-tpsl-pending", r#"{"code":"0","data":[]}"#);
    h.reply("orders-algo-pending", r#"{"code":"0","data":[]}"#);
    assert!(h.e.store().order("500__stop_loss").is_some());
    assert!(h.e.store().order("500__take_profit").is_some());
    assert!(h.e.store().order("12__take_profit").is_none());
    assert!(h.e.store().order("12__stop_loss").is_none());
}

fn cancel_take_profit_of_500(h: &mut Harness) {
    h.handle(
        1.0,
        Event::Command(Command::CancelOrders {
            command: 7,
            ids: vec!["500__take_profit".into()],
        }),
    );
    h.collect();
    h.reply(
        "amend-tpsl",
        r#"{"code":"0","data":{"tpslId":"500","code":"0"}}"#,
    );
}

/// As on master, a TP removal is proven by its kept stop alone and closes nothing: the
/// removed leg waits for the census, whatever the read shows for it.
#[test]
fn a_verified_tp_removal_leaves_the_leg_to_the_census() {
    for removed in ["null", r#""""#, r#""malformed""#, r#""65000""#] {
        let mut h = Harness::new();
        bracket(&mut h);
        cancel_take_profit_of_500(&mut h);
        h.reply("orders-tpsl-pending", &format!(r#"{{"code":"0","data":[{{"instId":"BTC-USDT","tpslId":"500","side":"sell","size":"4","tpTriggerPrice":{removed},"slTriggerPrice":"55000","slTriggerPriceType":"last","state":"live"}}]}}"#));
        assert!(done(&h), "{removed}: {:?}", failure(&h));
        assert_eq!(
            stored(&h, "500__take_profit").status,
            safe_cex_engine::model::OrderStatus::Open,
            "{removed}"
        );
        assert!(!destructive(&h), "{removed}");
    }
}

/// As on master, an accepted edit that a newer frame contradicts is reported done and
/// left to the census; the store keeps the newer frame's state.
#[test]
fn a_contradicted_edit_is_done_and_left_to_the_census() {
    let mut h = Harness::new();
    attached(&mut h, "0", "live");
    amend(&mut h, OrderType::StopLoss, Some(56000.0), None);
    h.reply("amend-order", LIVE_RACE_ACK);
    let read = h.take("order-detail");
    h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"0","price":"61000","state":"live","tpTriggerPrice":"67000","slTriggerPrice":"56000"}]}"#);
    h.respond(read, r#"{"code":"0","data":{"orderId":"12","price":"60000","size":"10","tpTriggerPrice":"65000","slTriggerPrice":"56000","state":"live"}}"#);
    assert!(done(&h), "{:?}", failure(&h));
    assert_eq!(stored(&h, "12__stop_loss").price, 55000.0);
}

/// As on master, an attached-leg edit checks its sibling only when one is known.
#[test]
fn an_attached_edit_checks_its_sibling_only_when_known() {
    let mut h = Harness::new();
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
    h.reply("orders-pending", r#"{"code":"0","data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"0","price":"60000","state":"live","slTriggerPrice":"55000","slOrderPrice":"-1"}]}"#);
    h.reply("orders-pending", r#"{"code":"0","data":[]}"#);
    for path in ["orders-tpsl-pending", "orders-algo-pending"] {
        h.reply(path, r#"{"code":"0","data":[]}"#);
    }
    amend(&mut h, OrderType::StopLoss, Some(56000.0), None);
    h.reply("amend-order", LIVE_RACE_ACK);
    every_read(
        &mut h,
        "order-detail",
        200,
        r#"{"code":"0","data":{"orderId":"12","price":"60000","size":"10","tpTriggerPrice":"65000","slTriggerPrice":"56000","state":"live"}}"#,
    );
    assert!(done(&h), "{:?}", failure(&h));
}

/// CodeRabbit 4972704664: as on master, a read showing the entry filled as edited applies
/// the proven price and closes nothing; its attached legs wait for frames or the census.
#[test]
fn a_fill_proof_never_closes_the_attached_legs() {
    use safe_cex_engine::model::OrderStatus;
    let mut h = Harness::new();
    attached(&mut h, "0", "live");
    amend(&mut h, OrderType::Limit, Some(61000.0), None);
    h.reply("amend-order", LIVE_RACE_ACK);
    h.reply("order-detail", r#"{"code":"0","data":{"orderId":"12","price":"61000","size":"10","filledSize":"10","tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"55000","slOrderPrice":"-1","state":"filled"}}"#);
    assert!(done(&h), "{:?}", failure(&h));
    assert_eq!(stored(&h, "12__take_profit").status, OrderStatus::Open);
    assert_eq!(stored(&h, "12__stop_loss").status, OrderStatus::Open);
}

/// CodeRabbit 4972704645: a complete untagged terminal stop stays closed against an
/// untagged replay, and never hides a different tagged generation.
#[test]
fn an_untagged_terminal_stop_hides_only_an_untagged_replay() {
    use safe_cex_engine::model::OrderStatus;
    for (replay_caller, open) in [("", false), (r#","clientOrderId":"callerB""#, true)] {
        let mut h = Harness::new();
        h.open_private();
        h.seed();
        let row = |caller: &str, state: &str| {
            format!(
                r#"{{"arg":{{"channel":"orders-algo"}},"data":[{{"instId":"BTC-USDT","tpslId":"91"{caller},"side":"sell","size":"4","slTriggerPrice":"55000","state":"{state}"}}]}}"#
            )
        };
        h.ws(&row("", "effective"));
        h.ws(&row(replay_caller, "live"));
        assert_eq!(
            h.e.store()
                .order("91__stop_loss")
                .is_some_and(|stop| stop.status == OrderStatus::Open),
            open,
            "{replay_caller}"
        );
    }
}

fn limit_amend_read(h: &mut Harness) -> safe_cex_engine::HttpRequest {
    plain(h, "0", "live", "limit");
    amend(h, OrderType::Limit, Some(61000.0), None);
    h.reply("amend-order", LIVE_RACE_ACK);
    h.take("order-detail")
}

/// As on master, a stream frame that ends the order does not fail an accepted edit whose
/// read-back shows it: the edit is done, and the stream's state stands.
#[test]
fn an_edit_read_back_after_the_stream_ended_the_order_is_done() {
    let mut h = Harness::new();
    let read = limit_amend_read(&mut h);
    h.ws(&limit_frame("60000", "0", "canceled"));
    h.respond(
        read,
        r#"{"code":"0","data":{"orderId":"12","price":"61000","size":"10","state":"live"}}"#,
    );
    assert!(done(&h), "{:?}", failure(&h).map(|e| e.message));
    assert_eq!(
        stored(&h, "12").status,
        safe_cex_engine::model::OrderStatus::Canceled
    );
}

/// As on master, a caller learned after dispatch does not fail an accepted edit.
#[test]
fn an_edit_read_back_after_the_order_gained_a_caller_is_done() {
    let mut h = Harness::new();
    let read = limit_amend_read(&mut h);
    h.ws(r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","clientOrderId":"callerA","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","filledSize":"0","price":"60000","state":"live"}]}"#);
    h.respond(
        read,
        r#"{"code":"0","data":{"orderId":"12","price":"61000","size":"10","state":"live"}}"#,
    );
    assert!(done(&h), "{:?}", failure(&h).map(|e| e.message));
    // The proof is kept off the newly attributed order; the census reconciles it.
    assert_eq!(stored(&h, "12").price, 60000.0);
    assert!(h.pending.iter().any(|r| r.url.contains("orders-pending")));
}

/// As on master, only a read-back of `canceled` or `order_failed` ends the edit as no
/// longer open; one of `partially_canceled` at the edited terms proves it.
#[test]
fn only_canceled_or_failed_read_backs_end_an_edit() {
    for (state, proven) in [
        ("canceled", false),
        ("order_failed", false),
        ("partially_canceled", true),
    ] {
        let mut h = Harness::new();
        let read = limit_amend_read(&mut h);
        h.respond(read, &format!(r#"{{"code":"0","data":{{"orderId":"12","price":"61000","size":"10","state":"{state}"}}}}"#));
        assert_eq!(done(&h), proven, "{state}");
        if !proven {
            assert!(
                failure(&h).unwrap().message.contains("no longer open"),
                "{state}"
            );
        }
    }
}

/// A read-back whose only row for the id names another explicit caller is never taken as
/// this order nor applied; the accepted edit is still done, and the census reconciles.
#[test]
fn a_read_back_of_another_callers_order_is_done_unapplied() {
    let mut h = Harness::new();
    let read = limit_amend_read(&mut h);
    h.respond(read, r#"{"code":"0","data":{"orderId":"12","clientOrderId":"callerB","price":"61000","size":"10","state":"live"}}"#);
    assert!(done(&h), "{:?}", failure(&h).map(|e| e.message));
    assert_eq!(stored(&h, "12").price, 60000.0);
    assert!(
        h.pending
            .iter()
            .all(|r| r.method == safe_cex_engine::Method::Get),
        "{:?}",
        h.pending.iter().map(|r| &r.url).collect::<Vec<_>>()
    );
    assert!(h.pending.iter().any(|r| r.url.contains("orders-pending")));
}
