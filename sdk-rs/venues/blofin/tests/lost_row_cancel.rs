//! A cancel of an order whose row a snapshot dropped while it was open still reaches
//! BloFin, by the row's kept copy and the native route the copy itself proves
//! (AGT-394, TEAL-289). A rowless id with no routable copy is refused unsent and never
//! guessed onto a symbol or route (TEAL-23).
mod support;
use safe_cex_engine::model::CancelOrderRef;
use safe_cex_engine::{Action, Command, Event, Method, Notice, Outcome, VenueError};
use support::*;

const EMPTY: &str = r#"{"code":"0","data":[]}"#;
const LIMIT: &str = r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"12","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","price":"60000","state":"live"}]}"#;
const TRIGGER: &str = r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","algoId":"81","orderType":"trigger","side":"buy","size":"3","triggerPrice":"61000","orderPrice":"60900","triggerPriceType":"mark","marginMode":"cross","positionSide":"net","state":"live"}]}"#;
const TAKE_PROFIT: &str = r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"92","side":"sell","size":"-1","marginMode":"cross","positionSide":"net","tpTriggerPrice":"65000","tpOrderPrice":"-1","state":"live"}]}"#;
const BOTH_LEGS: &str = r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"-1","marginMode":"cross","positionSide":"net","tpTriggerPrice":"65000","tpOrderPrice":"-1","slTriggerPrice":"55000","slOrderPrice":"-1","state":"live"}]}"#;
const FILLED_ENTRY_STOP: &str = r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"93","sourceOrderId":"12","side":"sell","size":"10","marginMode":"cross","positionSide":"net","slTriggerPrice":"55000","slOrderPrice":"-1","state":"live"}]}"#;
const ATTACHED: &str = r#"{"code":"0","data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"13","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","price":"59000","state":"live","tpTriggerPrice":"65000"}]}"#;
const NOT_EXISTS: &str = r#"{"code":"1","data":[{"orderId":"12","code":"1000","msg":"Cancel failed as the order has been filled, triggered, canceled or does not exist"}]}"#;

const ORDER_12_CANCELED: &str = r#"{"code":"0","data":{"instId":"BTC-USDT","orderId":"12","state":"canceled","size":"10","filledSize":"0"}}"#;
const ORDER_13_CANCELED: &str = r#"{"code":"0","data":{"instId":"BTC-USDT","orderId":"13","state":"canceled","size":"10","filledSize":"0"}}"#;

fn cancel(h: &mut Harness, command: u32, ids: &[&str]) {
    h.handle(
        h.now.max(1.0) + 1.0,
        Event::Command(Command::CancelOrders {
            command,
            ids: ids.iter().map(|id| (*id).to_owned()).collect(),
        }),
    );
    h.collect();
}

fn failure(h: &Harness, command: u32) -> &VenueError {
    h.actions
        .iter()
        .rev()
        .find_map(|action| match action {
            Action::Notice(Notice::CommandFailed { command: id, error }) if *id == command => {
                Some(error)
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("command {command} failed: {:?}", h.actions))
}

/// The command's own answer: `Ok(result)` when done, `Err(message)` when failed.
fn answer(h: &Harness, command: u32) -> Result<String, String> {
    h.actions
        .iter()
        .rev()
        .find_map(|action| match action {
            Action::Notice(Notice::CommandDone {
                command: id,
                result,
            }) if *id == command => Some(Ok(result.to_string())),
            Action::Notice(Notice::CommandFailed { command: id, error }) if *id == command => {
                Some(Err(error.message.clone()))
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("command {command} unanswered: {:?}", h.actions))
}

fn cancels(h: &Harness) -> usize {
    h.requests
        .iter()
        .filter(|(method, url)| *method == Method::Post && url.contains("/trade/cancel-"))
        .count()
}

fn body(request: &safe_cex_engine::HttpRequest) -> serde_json::Value {
    serde_json::from_str(request.body.as_deref().unwrap()).unwrap()
}

/// A loaded account showing `rows` from the private stream.
fn listed(rows: &[&str]) -> Harness {
    let mut h = Harness::new();
    h.open_private();
    h.seed();
    for row in rows {
        h.ws(row);
    }
    h
}

/// A census whose every family answers empty drops the listed rows and their sources.
fn census_without_them(h: &mut Harness) {
    h.handle(h.now + 10_000.0, Event::TimerFired { timer: h.tick });
    h.collect();
    for path in [
        "orders-pending",
        "orders-tpsl-pending",
        "orders-algo-pending",
    ] {
        h.reply(path, EMPTY);
    }
}

/// `rows` listed, then dropped by a census while they still rest.
fn dropped(rows: &[&str], ids: &[&str]) -> Harness {
    drop_listed(listed(rows), ids)
}

fn drop_listed(mut h: Harness, ids: &[&str]) -> Harness {
    for id in ids {
        assert!(h.e.store().order(id).is_some(), "{id} listed");
    }
    census_without_them(&mut h);
    for id in ids {
        assert!(h.e.store().order(id).is_none(), "{id} dropped");
        assert!(h.e.store().lost_order(id).is_some(), "{id} kept");
    }
    h.pending.clear();
    h.requests.clear();
    h.actions.clear();
    h
}

#[test]
fn a_dropped_open_limit_is_cancelled_on_its_own_symbol() {
    let mut h = dropped(&[LIMIT], &["12"]);
    cancel(&mut h, 7, &["12"]);
    let request = h.take("cancel-batch-orders");
    let payload = body(&request);
    assert_eq!(payload[0]["orderId"], "12", "{payload}");
    assert_eq!(payload[0]["instId"], "BTC-USDT", "{payload}");
    h.respond(
        request,
        r#"{"code":"0","data":[{"orderId":"12","code":"0"}]}"#,
    );
    assert!(answer(&h, 7).is_ok(), "{:?}", answer(&h, 7));
    assert!(h.e.store().lost_order("12").is_none());
}

/// A trigger's copy is a Conditional whose id is its algoId: it goes to cancel-algo.
#[test]
fn a_dropped_trigger_is_cancelled_by_its_algo_route() {
    let mut h = dropped(&[TRIGGER], &["81"]);
    cancel(&mut h, 7, &["81"]);
    let request = h.take("cancel-algo");
    let payload = body(&request);
    assert_eq!(payload["algoId"], "81", "{payload}");
    assert_eq!(payload["instId"], "BTC-USDT", "{payload}");
    h.respond(
        request,
        r#"{"code":"0","data":[{"algoId":"81","code":"0"}]}"#,
    );
    assert!(answer(&h, 7).is_ok(), "{:?}", answer(&h, 7));
    assert!(h.e.store().lost_order("81").is_none());
}

/// A standalone tpsl order's leg copy goes to cancel-tpsl by its own tpslId.
#[test]
fn a_dropped_take_profit_is_cancelled_by_its_tpsl_route() {
    let mut h = dropped(&[TAKE_PROFIT], &["92__take_profit"]);
    cancel(&mut h, 7, &["92__take_profit"]);
    let request = h.take("cancel-tpsl");
    let payload = body(&request);
    assert_eq!(payload[0]["tpslId"], "92", "{payload}");
    assert_eq!(payload[0]["instId"], "BTC-USDT", "{payload}");
    h.respond(
        request,
        r#"{"code":"0","data":[{"tpslId":"92","code":"0"}]}"#,
    );
    assert!(answer(&h, 7).is_ok(), "{:?}", answer(&h, 7));
    assert!(h.e.store().lost_order("92__take_profit").is_none());
}

/// A filled entry's stop names that entry (TEAL-1252) but is its own tpsl order, so its copy
/// still goes to cancel-tpsl by its own id, unlike a leg still attached inline.
#[test]
fn a_dropped_stop_of_a_filled_entry_is_cancelled_by_its_tpsl_route() {
    let mut h = dropped(&[FILLED_ENTRY_STOP], &["93__stop_loss"]);
    cancel(&mut h, 7, &["93__stop_loss"]);
    let request = h.take("cancel-tpsl");
    let payload = body(&request);
    assert_eq!(payload[0]["tpslId"], "93", "{payload}");
    h.respond(
        request,
        r#"{"code":"0","data":[{"tpslId":"93","code":"0"}]}"#,
    );
    assert!(answer(&h, 7).is_ok(), "{:?}", answer(&h, 7));
    assert!(h.e.store().lost_order("93__stop_loss").is_none());
}

/// Cancelling an order never takes along the stop of the position it opened.
#[test]
fn a_cancel_of_an_entry_leaves_the_stop_that_names_it() {
    let mut h = listed(&[LIMIT, FILLED_ENTRY_STOP]);
    cancel(&mut h, 7, &["12"]);
    assert_eq!(cancels(&h), 1, "{:?}", h.requests);
    h.reply(
        "cancel-batch-orders",
        r#"{"code":"0","data":[{"orderId":"12","code":"0"}]}"#,
    );
    let stop = h.e.store().order("93__stop_loss").expect("still listed");
    assert_eq!(stop.status, safe_cex_engine::model::OrderStatus::Open);
}

/// One tpsl id carries both legs: cancelling it for one leg's copy would also end
/// the other, so both copies are cancelled together or neither is sent.
#[test]
fn one_leg_of_a_dropped_two_leg_tpsl_is_not_cancelled_alone() {
    let mut h = dropped(&[BOTH_LEGS], &["91__take_profit", "91__stop_loss"]);
    cancel(&mut h, 7, &["91__take_profit"]);
    assert_eq!(cancels(&h), 0, "{:?}", h.requests);
    assert!(h.pending.iter().all(|r| r.method == Method::Get));
    assert_eq!(failure(&h, 7).outcome, Some(Outcome::NotSent));
    assert!(h.e.store().lost_order("91__stop_loss").is_some());

    cancel(&mut h, 8, &["91__take_profit", "91__stop_loss"]);
    let request = h.take("cancel-tpsl");
    let payload = body(&request);
    assert_eq!(payload[0]["tpslId"], "91", "{payload}");
    assert_eq!(payload.as_array().map(Vec::len), Some(1), "{payload}");
}

/// A leg attached inline to its entry has no native target of its own: its cancel
/// is the entry's, which the copy cannot prove still carries it.
#[test]
fn a_dropped_inline_leg_is_refused_unsent() {
    let mut h = attached_dropped();
    cancel(&mut h, 7, &["13__take_profit"]);
    assert_eq!(cancels(&h), 0, "{:?}", h.requests);
    let error = failure(&h, 7);
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert!(
        error.message.contains("isn’t among your open orders"),
        "{}",
        error.message
    );
    assert!(h.e.store().lost_order("13").is_some());
}

/// Entry 13 with its inline take-profit, listed by a census.
fn attached_listed() -> Harness {
    // Only a census reads an entry's attached legs into rows of their own.
    let mut h = Harness::new();
    h.open_private();
    h.modes();
    h.reply("account/positions", EMPTY);
    h.reply("balances", r#"{"code":"0","data":[]}"#);
    h.reply("orders-pending", ATTACHED);
    for path in [
        "orders-pending",
        "orders-tpsl-pending",
        "orders-algo-pending",
    ] {
        h.reply(path, EMPTY);
    }
    h
}

/// Entry 13 and its inline take-profit, dropped by a census while they still rest.
fn attached_dropped() -> Harness {
    drop_listed(attached_listed(), &["13", "13__take_profit"])
}

/// BloFin's "does not exist" proves only that the order ended: the copy goes and the
/// cancel answers from the order's own status, exactly as a listed row's does.
#[test]
fn a_dropped_row_the_venue_no_longer_has_ends_its_copy() {
    let mut row = listed(&[LIMIT]);
    row.actions.clear();
    cancel(&mut row, 7, &["12"]);
    row.reply("cancel-batch-orders", NOT_EXISTS);
    row.reply("order-detail", ORDER_12_CANCELED);
    let listed_answer = answer(&row, 7);

    let mut h = dropped(&[LIMIT], &["12"]);
    cancel(&mut h, 7, &["12"]);
    h.reply("cancel-batch-orders", NOT_EXISTS);
    h.reply("order-detail", ORDER_12_CANCELED);
    assert_eq!(answer(&h, 7), listed_answer);
    assert!(h.e.store().lost_order("12").is_none());
    assert!(h.e.store().order("12").is_none());
}

/// TEAL-1262: BloFin's one text covers a fill too, so the order's own status decides.
#[test]
fn a_cancel_that_found_its_order_gone_says_what_the_status_proves() {
    let mut h = listed(&[LIMIT]);
    cancel(&mut h, 7, &["12"]);
    h.reply("cancel-batch-orders", NOT_EXISTS);
    h.reply("order-detail", r#"{"code":"0","data":{"instId":"BTC-USDT","orderId":"12","state":"filled","size":"10","filledSize":"10"}}"#);
    let error = failure(&h, 7);
    assert_eq!(error.outcome, Some(Outcome::Rejected));
    assert_eq!(
        error.cause_code,
        Some(safe_cex_engine::error::ErrorCause::OrderGone)
    );
    assert!(
        error.message.contains("already filled"),
        "{}",
        error.message
    );
    assert_eq!(cancels(&h), 1, "never resent: {:?}", h.requests);
}

/// An open row, a failed read or silence proves nothing: unknown at the bound.
#[test]
fn an_unread_status_is_unknown_and_says_to_check_fills() {
    let mut h = listed(&[LIMIT]);
    cancel(&mut h, 7, &["12"]);
    h.reply("cancel-batch-orders", NOT_EXISTS);
    h.reply("order-detail", r#"{"code":"0","data":{"instId":"BTC-USDT","orderId":"12","state":"live","size":"10","filledSize":"0"}}"#);
    let until = h.now + 5_000.0;
    let timers: Vec<_> = h
        .actions
        .iter()
        .filter_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms <= until => Some((*timer, *at_ms)),
            _ => None,
        })
        .collect();
    for (timer, at) in timers {
        h.handle(at.max(h.now), Event::TimerFired { timer });
        h.collect();
    }
    let error = failure(&h, 7);
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert_eq!(error.cause_code, None);
    assert!(
        error.message.contains("Check your fills"),
        "{}",
        error.message
    );
}

/// An unknown cancel of a kept copy is never resent: the copy stays for the census.
#[test]
fn an_unknown_cancel_of_a_dropped_row_is_not_resent() {
    let mut h = dropped(&[LIMIT], &["12"]);
    cancel(&mut h, 7, &["12"]);
    let request = h.take("cancel-batch-orders");
    h.handle(
        h.now,
        Event::HttpFailed {
            request: request.id,
            error: "connection reset",
        },
    );
    h.collect();
    assert_eq!(failure(&h, 7).outcome, Some(Outcome::Unknown));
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
    assert_eq!(cancels(&h), 1, "never resent: {:?}", h.requests);
    assert!(h.e.store().lost_order("12").is_some());
}

#[test]
fn a_rowless_id_with_no_copy_is_refused_unsent_and_says_so_plainly() {
    let mut h = listed(&[]);
    cancel(&mut h, 9, &["77"]);
    assert_eq!(cancels(&h), 0, "{:?}", h.requests);
    let error = failure(&h, 9);
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert_eq!(
        error.message,
        "Order 77 isn’t among your open orders, so it wasn’t cancelled. Check Open Orders."
    );
}

/// BloFin does not answer symbol-routed cancels: a named cancel of a dropped row is
/// refused unsent, never sent on the name's symbol (TEAL-23).
#[test]
fn a_named_cancel_of_a_dropped_row_is_never_sent_on_the_names_symbol() {
    let mut h = dropped(&[LIMIT], &["12"]);
    h.handle(
        2.0,
        Event::Command(Command::CancelOrdersWithSymbols {
            command: 11,
            orders: vec![CancelOrderRef {
                id: "12".into(),
                symbol: "ETHUSDT".into(),
            }],
            own_orders: false,
        }),
    );
    h.collect();
    assert_eq!(cancels(&h), 0, "{:?}", h.requests);
    assert_eq!(failure(&h, 11).outcome, Some(Outcome::NotSent));
}

fn page(frames: &[&[u8]]) -> Harness {
    let mut page = Harness::frame_fed();
    for frame in frames {
        page.e.apply_frame(page.now, frame, true).unwrap();
    }
    page.collect();
    page.requests.clear();
    page.actions.clear();
    page
}

/// The page engine drops a row when a later source snapshot omits it; the user's
/// cancel of the row it still shows reaches BloFin.
#[test]
fn a_page_engine_cancels_a_row_a_later_snapshot_dropped() {
    let mut source = listed(&[LIMIT, TRIGGER]);
    let listed = source.e.snapshot_frame(source.now).to_vec();
    census_without_them(&mut source);
    let without = source.e.snapshot_frame(source.now).to_vec();
    let mut page = page(&[&listed, &without]);
    assert!(page.e.store().order("12").is_none());
    cancel(&mut page, 7, &["12"]);
    let request = page.take("cancel-batch-orders");
    let payload = body(&request);
    assert_eq!(payload[0]["orderId"], "12", "{payload}");
    assert_eq!(payload[0]["instId"], "BTC-USDT", "{payload}");
    // Trading commands run one at a time: the trigger's cancel follows this answer.
    page.respond(
        request,
        r#"{"code":"0","data":[{"orderId":"12","code":"0"}]}"#,
    );
    cancel(&mut page, 8, &["81"]);
    let payload = body(&page.take("cancel-algo"));
    assert_eq!(payload["algoId"], "81", "{payload}");
}

/// A source snapshot without its orders leaves the page engine with none loaded: a
/// rowless id is "still loading", not "not found". A row it dropped on the way still
/// reaches BloFin from its kept copy.
#[test]
fn a_page_engine_without_its_sources_orders_says_they_are_still_loading() {
    let mut source = listed(&[LIMIT]);
    let listed = source.e.snapshot_frame(source.now).to_vec();
    source.e.store_mut().reset_account();
    let unloaded = source.e.snapshot_frame(source.now).to_vec();
    let mut page = page(&[&listed, &unloaded]);
    assert!(!page.e.store().loaded().orders);
    cancel(&mut page, 9, &["77"]);
    assert_eq!(cancels(&page), 0, "{:?}", page.requests);
    let error = failure(&page, 9);
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert_eq!(
        error.message,
        "Open orders are still loading, so order 77 wasn’t cancelled. Try again in a moment."
    );
    cancel(&mut page, 10, &["12"]);
    page.take("cancel-batch-orders");
}

/// A placement still creating has no native id yet: its copy is never cancelled.
#[test]
fn a_dropped_placement_still_creating_is_refused_unsent() {
    let mut h = listed(&[LIMIT]);
    let mut creating = h.e.store().order("12").unwrap().clone();
    creating.id = "creating:Pending1".into();
    creating.status = safe_cex_engine::model::OrderStatus::Creating;
    h.e.store_mut().upsert_order(creating);
    h.e.store_mut().set_orders(vec![]);
    assert!(h.e.store().lost_order("creating:Pending1").is_some());
    h.requests.clear();
    cancel(&mut h, 7, &["creating:Pending1"]);
    assert_eq!(cancels(&h), 0, "{:?}", h.requests);
    let error = failure(&h, 7);
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert!(
        error.message.contains("isn’t among your open orders"),
        "{}",
        error.message
    );
}

const ONLY_TAKE_PROFIT_91: &str = r#"{"arg":{"channel":"orders-algo"},"data":[{"instId":"BTC-USDT","tpslId":"91","side":"sell","size":"-1","marginMode":"cross","positionSide":"net","tpTriggerPrice":"65000","tpOrderPrice":"-1","state":"live"}]}"#;
const TPSL_91_CANCELLED: &str = r#"{"code":"0","data":[{"tpslId":"91","code":"0"}]}"#;
const ENTRY_13_CANCELLED: &str = r#"{"code":"0","data":[{"orderId":"13","code":"0"}]}"#;
const ENTRY_13_TERMINAL: &str = r#"{"arg":{"channel":"orders"},"data":[{"instId":"BTC-USDT","orderCategory":"normal","orderId":"13","orderType":"limit","side":"buy","marginMode":"cross","positionSide":"net","size":"10","price":"59000","state":"canceled","tpTriggerPrice":"65000"}]}"#;

/// Both legs of tpsl 91 dropped, then a frame lists its take-profit again: one leg
/// listed, the other only a kept copy.
fn mixed_legs() -> Harness {
    let mut h = dropped(&[BOTH_LEGS], &["91__take_profit", "91__stop_loss"]);
    h.ws(ONLY_TAKE_PROFIT_91);
    h.collect();
    assert!(h.e.store().order("91__take_profit").is_some());
    assert!(h.e.store().lost_order("91__stop_loss").is_some());
    h.requests.clear();
    h.actions.clear();
    h
}

fn assert_ended(h: &Harness, id: &str) {
    assert!(h.e.store().lost_order(id).is_none(), "{id} copy kept");
    assert!(
        h.e.store()
            .order(id)
            .is_none_or(|o| o.status == safe_cex_engine::model::OrderStatus::Canceled),
        "{id} still listed open: {:?}",
        h.e.store().order(id)
    );
}

/// One native cancel-tpsl ends both legs, so its answer ends the listed leg and the
/// kept one alike, whichever the request names first.
fn cancel_mixed_pair(ids: [&str; 2]) {
    let mut h = mixed_legs();
    cancel(&mut h, 7, &ids);
    let request = h.take("cancel-tpsl");
    let payload = body(&request);
    assert_eq!(payload.as_array().map(Vec::len), Some(1), "{payload}");
    assert_eq!(payload[0]["tpslId"], "91", "{payload}");
    h.respond(request, TPSL_91_CANCELLED);
    assert!(answer(&h, 7).is_ok(), "{ids:?}: {:?}", answer(&h, 7));
    assert_ended(&h, "91__take_profit");
    assert_ended(&h, "91__stop_loss");
}

#[test]
fn a_mixed_tpsl_pair_named_listed_leg_first_ends_both_legs() {
    cancel_mixed_pair(["91__take_profit", "91__stop_loss"]);
}

#[test]
fn a_mixed_tpsl_pair_named_kept_leg_first_ends_both_legs() {
    cancel_mixed_pair(["91__stop_loss", "91__take_profit"]);
}

/// An Unknown answer for the mixed pair keeps both: the listed leg is not marked
/// cancelled and the kept leg's copy stays for the census.
#[test]
fn an_unknown_cancel_of_a_mixed_tpsl_pair_keeps_both_legs() {
    for ids in [
        ["91__take_profit", "91__stop_loss"],
        ["91__stop_loss", "91__take_profit"],
    ] {
        let mut h = mixed_legs();
        cancel(&mut h, 7, &ids);
        let request = h.take("cancel-tpsl");
        h.handle(
            h.now,
            Event::HttpFailed {
                request: request.id,
                error: "connection reset",
            },
        );
        h.collect();
        assert_eq!(failure(&h, 7).outcome, Some(Outcome::Unknown), "{ids:?}");
        assert!(
            h.e.store()
                .order("91__take_profit")
                .is_some_and(|o| o.status != safe_cex_engine::model::OrderStatus::Canceled),
            "{ids:?}: {:?}",
            h.e.store().order("91__take_profit")
        );
        assert!(h.e.store().lost_order("91__stop_loss").is_some(), "{ids:?}");
    }
}

/// Both legs kept: one cancel-tpsl ends both copies (reviewer control).
#[test]
fn a_kept_tpsl_pair_ends_both_copies() {
    let mut h = dropped(&[BOTH_LEGS], &["91__take_profit", "91__stop_loss"]);
    cancel(&mut h, 7, &["91__take_profit", "91__stop_loss"]);
    h.reply("cancel-tpsl", TPSL_91_CANCELLED);
    assert!(answer(&h, 7).is_ok(), "{:?}", answer(&h, 7));
    assert_ended(&h, "91__take_profit");
    assert_ended(&h, "91__stop_loss");
}

/// Cancelling a dropped entry also cancels the leg attached to it inline: the entry's
/// answer ends both kept copies, and its later terminal frame brings neither back.
#[test]
fn a_dropped_entry_cancel_ends_its_attached_kept_leg() {
    let mut h = attached_dropped();
    cancel(&mut h, 7, &["13"]);
    let request = h.take("cancel-batch-orders");
    let payload = body(&request);
    assert_eq!(payload.as_array().map(Vec::len), Some(1), "{payload}");
    assert_eq!(payload[0]["orderId"], "13", "{payload}");
    h.respond(request, ENTRY_13_CANCELLED);
    assert!(answer(&h, 7).is_ok(), "{:?}", answer(&h, 7));
    assert_ended(&h, "13");
    assert_ended(&h, "13__take_profit");

    h.ws(ENTRY_13_TERMINAL);
    h.collect();
    assert_ended(&h, "13");
    assert_ended(&h, "13__take_profit");
}

/// The entry and its attached leg, both kept and both requested: the leg rides the
/// entry's one cancel instead of being refused.
#[test]
fn a_dropped_entry_and_its_requested_attached_leg_share_one_cancel() {
    for ids in [["13__take_profit", "13"], ["13", "13__take_profit"]] {
        let mut h = attached_dropped();
        cancel(&mut h, 7, &ids);
        let request = h.take("cancel-batch-orders");
        let payload = body(&request);
        assert_eq!(payload.as_array().map(Vec::len), Some(1), "{payload}");
        assert_eq!(payload[0]["orderId"], "13", "{payload}");
        h.respond(request, ENTRY_13_CANCELLED);
        assert!(answer(&h, 7).is_ok(), "{ids:?}: {:?}", answer(&h, 7));
        assert_ended(&h, "13");
        assert_ended(&h, "13__take_profit");
    }
}

/// An Unknown answer for a dropped entry keeps its copy and its attached leg's.
#[test]
fn an_unknown_cancel_of_a_dropped_entry_keeps_its_attached_leg() {
    let mut h = attached_dropped();
    cancel(&mut h, 7, &["13"]);
    let request = h.take("cancel-batch-orders");
    h.handle(
        h.now,
        Event::HttpFailed {
            request: request.id,
            error: "connection reset",
        },
    );
    h.collect();
    assert_eq!(failure(&h, 7).outcome, Some(Outcome::Unknown));
    assert!(h.e.store().lost_order("13").is_some());
    assert!(h.e.store().lost_order("13__take_profit").is_some());
}

/// A listed entry's cancel ends its listed attached leg (reviewer control).
#[test]
fn a_listed_entry_cancel_ends_its_attached_leg() {
    let mut h = attached_listed();
    assert!(h.e.store().order("13__take_profit").is_some());
    h.requests.clear();
    h.actions.clear();
    cancel(&mut h, 7, &["13"]);
    h.reply("cancel-batch-orders", ENTRY_13_CANCELLED);
    assert!(answer(&h, 7).is_ok(), "{:?}", answer(&h, 7));
    assert_ended(&h, "13");
    assert_ended(&h, "13__take_profit");
}

const ENTRY_13_ACCEPTED: &str = r#"{"code":"0","data":[{"orderId":"13","code":"0"}]}"#;
const ENTRY_13_GONE: &str = r#"{"code":"1","data":[{"orderId":"13","code":"1000","msg":"Cancel failed as the order has been filled, triggered, canceled or does not exist"}]}"#;

/// Entry 13 placed and acknowledged, listed with its inline take-profit by one census
/// and dropped by the next. No trading command runs between them, so the
/// acknowledgement survives into the cancel.
fn acknowledged_listed_dropped() -> Harness {
    let mut h = listed(&[]);
    let orders: Vec<safe_cex_engine::model::PlaceOrderOpts> = serde_json::from_str(
        r#"[{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":1,"price":59000,"takeProfit":65000}]"#,
    )
    .unwrap();
    h.handle(
        h.now.max(1.0) + 1.0,
        Event::Command(Command::PlaceOrders { command: 3, orders }),
    );
    h.collect();
    h.reply_batch(ENTRY_13_ACCEPTED);
    assert!(answer(&h, 3).is_ok(), "{:?}", answer(&h, 3));
    assert!(
        h.e.store().order("13").is_none(),
        "placement still unlisted"
    );
    let census = h.now + 10_000.0;
    h.handle(census, Event::TimerFired { timer: h.tick });
    h.collect();
    // The tick re-arms under a new timer, which the dropping census fires.
    h.tick = h
        .actions
        .iter()
        .rev()
        .find_map(|a| match a {
            Action::SetTimer { timer, at_ms } if *at_ms == census + 10_000.0 => Some(*timer),
            _ => None,
        })
        .expect("re-armed tick");
    h.reply("account/positions", EMPTY);
    h.reply("orders-pending", ATTACHED);
    for path in [
        "orders-pending",
        "orders-tpsl-pending",
        "orders-algo-pending",
    ] {
        h.reply(path, EMPTY);
    }
    drop_listed(h, &["13", "13__take_profit"])
}

/// Fires every timer the engine arms, three rounds deep.
fn run_timers(h: &mut Harness) {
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
}

/// An answer that proves the acknowledged entry ended also ends its attached leg's
/// copy, whichever the request names first; its later terminal frame brings neither back.
fn acknowledged_pair_ends_both(reply: &str, ids: [&str; 2]) {
    let mut h = acknowledged_listed_dropped();
    cancel(&mut h, 7, &ids);
    let request = h.take("cancel-batch-orders");
    let payload = body(&request);
    assert_eq!(payload.as_array().map(Vec::len), Some(1), "{payload}");
    assert_eq!(payload[0]["orderId"], "13", "{payload}");
    h.respond(request, reply);
    if reply == ENTRY_13_GONE {
        for _ in ids {
            h.reply("order-detail", ORDER_13_CANCELED);
        }
    }
    assert!(answer(&h, 7).is_ok(), "{ids:?}: {:?}", answer(&h, 7));
    assert_eq!(cancels(&h), 1, "{ids:?}: {:?}", h.requests);
    assert_ended(&h, "13");
    assert_ended(&h, "13__take_profit");

    h.ws(ENTRY_13_TERMINAL);
    h.collect();
    assert_ended(&h, "13");
    assert_ended(&h, "13__take_profit");
}

#[test]
fn an_accepted_cancel_of_an_acknowledged_entry_named_first_ends_its_attached_leg() {
    acknowledged_pair_ends_both(ENTRY_13_ACCEPTED, ["13", "13__take_profit"]);
}

#[test]
fn an_accepted_cancel_of_an_acknowledged_entry_named_last_ends_its_attached_leg() {
    acknowledged_pair_ends_both(ENTRY_13_ACCEPTED, ["13__take_profit", "13"]);
}

/// Any fill of the entry arms its attached leg, so a named one goes with the entry only on
/// an explicit zero fill; an answer that just says "canceled" shows no fill.
#[test]
fn a_named_attached_leg_is_cancelled_only_when_its_entry_never_filled() {
    const CANCELED: &str =
        r#"{"code":"1","data":[{"orderId":"13","code":"1000","msg":"Order already canceled"}]}"#;
    for (reply, reads) in [(ENTRY_13_GONE, 2), (CANCELED, 1)] {
        for (state, filled, gone) in [
            ("canceled", r#""0""#, true),
            ("partially_canceled", r#""4""#, false),
            ("canceled", "null", false),
            ("filled", r#""10""#, false),
        ] {
            let case = format!("{state} {filled}");
            let mut h = attached_dropped();
            cancel(&mut h, 7, &["13", "13__take_profit"]);
            h.reply("cancel-batch-orders", reply);
            let row = format!(
                r#"{{"code":"0","data":{{"instId":"BTC-USDT","orderId":"13","state":"{state}","size":"10","filledSize":{filled}}}}}"#
            );
            for _ in 0..reads {
                h.reply("order-detail", &row);
            }
            if gone {
                assert!(answer(&h, 7).is_ok(), "{case}: {:?}", answer(&h, 7));
                continue;
            }
            let bound = (h.actions.iter())
                .filter_map(|a| match a {
                    Action::SetTimer { timer, at_ms } if *at_ms <= h.now + 5_000.0 => {
                        Some((*timer, *at_ms))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            for (timer, at) in bound {
                h.handle(at.max(h.now), Event::TimerFired { timer });
                h.collect();
            }
            assert_eq!(failure(&h, 7).outcome, Some(Outcome::Unknown), "{case}");
        }
    }
}

#[test]
fn an_acknowledged_entry_already_gone_named_first_ends_its_attached_leg() {
    acknowledged_pair_ends_both(ENTRY_13_GONE, ["13", "13__take_profit"]);
}

#[test]
fn an_acknowledged_entry_already_gone_named_last_ends_its_attached_leg() {
    acknowledged_pair_ends_both(ENTRY_13_GONE, ["13__take_profit", "13"]);
}

/// An Unknown answer keeps both copies and nothing else is sent.
#[test]
fn an_unknown_cancel_of_an_acknowledged_entry_keeps_its_attached_leg() {
    for ids in [["13", "13__take_profit"], ["13__take_profit", "13"]] {
        let mut h = acknowledged_listed_dropped();
        cancel(&mut h, 7, &ids);
        let request = h.take("cancel-batch-orders");
        h.handle(
            h.now,
            Event::HttpFailed {
                request: request.id,
                error: "connection reset",
            },
        );
        h.collect();
        assert_eq!(failure(&h, 7).outcome, Some(Outcome::Unknown), "{ids:?}");
        run_timers(&mut h);
        assert_eq!(cancels(&h), 1, "never resent {ids:?}: {:?}", h.requests);
        assert!(h.e.store().lost_order("13").is_some(), "{ids:?}");
        assert!(
            h.e.store().lost_order("13__take_profit").is_some(),
            "{ids:?}"
        );
    }
}

/// A symbol cancel names only the acknowledgement: its accepted answer still ends the
/// entry's copy and its attached leg's.
#[test]
fn a_symbol_cancel_of_an_acknowledged_entry_ends_its_kept_copies() {
    let mut h = acknowledged_listed_dropped();
    h.handle(
        h.now + 1.0,
        Event::Command(Command::CancelSymbolOrders {
            command: 8,
            symbol: "BTCUSDT".into(),
        }),
    );
    h.collect();
    let request = h.take("cancel-batch-orders");
    assert_eq!(body(&request)[0]["orderId"], "13");
    h.respond(request, ENTRY_13_ACCEPTED);
    assert!(answer(&h, 8).is_ok(), "{:?}", answer(&h, 8));
    assert_ended(&h, "13");
    assert_ended(&h, "13__take_profit");
}

/// One cancel-tpsl ends both legs: cancelling the listed leg alone also ends the
/// other leg's kept copy.
#[test]
fn a_listed_tpsl_leg_cancel_ends_its_kept_sibling() {
    let mut h = mixed_legs();
    cancel(&mut h, 7, &["91__take_profit"]);
    let request = h.take("cancel-tpsl");
    assert_eq!(body(&request)[0]["tpslId"], "91");
    h.respond(request, TPSL_91_CANCELLED);
    assert!(answer(&h, 7).is_ok(), "{:?}", answer(&h, 7));
    assert_ended(&h, "91__take_profit");
    assert_ended(&h, "91__stop_loss");
}

/// A standalone take-profit placed and acknowledged as tpsl 92, listed by one census
/// and dropped by the next: a symbol cancel of its acknowledgement ends its kept leg.
#[test]
fn a_symbol_cancel_of_an_acknowledged_tpsl_ends_its_kept_leg() {
    let mut h = listed(&[]);
    let orders: Vec<safe_cex_engine::model::PlaceOrderOpts> = serde_json::from_str(
        r#"[{"symbol":"BTCUSDT","type":"take_profit_market","side":"sell","amount":1,"price":65000}]"#,
    )
    .unwrap();
    h.handle(
        h.now.max(1.0) + 1.0,
        Event::Command(Command::PlaceOrders { command: 3, orders }),
    );
    h.collect();
    let request = h.take("order-tpsl");
    h.accept_tpsl(request, "92");
    assert!(answer(&h, 3).is_ok(), "{:?}", answer(&h, 3));
    h.ws(TAKE_PROFIT);
    let mut h = drop_listed(h, &["92__take_profit"]);
    h.handle(
        h.now + 1.0,
        Event::Command(Command::CancelSymbolOrders {
            command: 8,
            symbol: "BTCUSDT".into(),
        }),
    );
    h.collect();
    let request = h.take("cancel-tpsl");
    assert_eq!(body(&request)[0]["tpslId"], "92");
    h.respond(
        request,
        r#"{"code":"0","data":[{"tpslId":"92","code":"0"}]}"#,
    );
    assert!(answer(&h, 8).is_ok(), "{:?}", answer(&h, 8));
    assert_ended(&h, "92__take_profit");
}

/// TEAL-303: a UI cancel pin is not native evidence, so without its loaded source a
/// trigger's route is refused unsent and the pin ends with the command.
#[test]
fn a_ui_only_trigger_without_its_source_is_refused_unsent() {
    let visible = listed(&[TRIGGER]).e.store().order("81").unwrap().clone();
    let mut source = listed(&[]);
    let unrouted = source.e.snapshot_frame(source.now).to_vec();
    let mut page = page(&[&unrouted]);
    assert!(page.e.store().lost_order("81").is_none());
    page.handle(
        page.now + 1.0,
        Event::Command(Command::CancelVisibleOrder {
            command: 30,
            order: Box::new(visible),
        }),
    );
    page.collect();
    assert_eq!(cancels(&page), 0, "{:?}", page.requests);
    assert_eq!(failure(&page, 30).outcome, Some(Outcome::NotSent));
    assert!(page.e.store().lost_order("81").is_none());
}
