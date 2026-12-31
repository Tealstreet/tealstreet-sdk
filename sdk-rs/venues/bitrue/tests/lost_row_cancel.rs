//! A cancel of an order whose row a snapshot dropped while it was open still reaches
//! Bitrue, by the row's kept copy (AGT-394, TEAL-289). A rowless id with no copy is
//! refused unsent and never guessed onto a contract (TEAL-23). Bitrue answers no
//! `CancelOrdersWithSymbols`: the engine refuses it before the venue sees it.
mod support;
use safe_cex_engine::model::*;
use safe_cex_engine::{Command, Event, Method, Notice, Outcome, VenueError};
use support::trading::*;

const ID: &str = "2334151155877155281";
const ACCEPTED: &str = r#"{"code":"0","data":{"orderId":2334151155877155281}}"#;
// Bitrue's futures error list: -2013 "Order does not exist", which no table proves.
const NOT_FOUND: &str = r#"{"code":"-2013","msg":"Order does not exist."}"#;

fn cancel(h: &mut Harness, command: u32, id: &str) {
    h.command(Command::CancelOrders {
        command,
        ids: vec![id.into()],
    });
}

fn failure(h: &Harness, command: u32) -> &VenueError {
    h.notices
        .iter()
        .rev()
        .find_map(|notice| match notice {
            Notice::CommandFailed { command: id, error } if *id == command => Some(error),
            _ => None,
        })
        .expect("the cancel failed")
}

fn done(h: &Harness, command: u32) -> Option<&str> {
    h.notices.iter().find_map(|notice| match notice {
        Notice::CommandDone {
            command: id,
            result,
        } if *id == command => Some(result.as_str()),
        _ => None,
    })
}

/// A harness listing the open limit, or its stop loss when `stop`.
fn listed(stop: bool) -> Harness {
    let mut h = Harness::new();
    h.order(0.0);
    let mut row = h.e.store().order(ID).unwrap().clone();
    if stop {
        row.kind = OrderType::StopLoss;
    }
    h.e.store_mut().set_orders(vec![row]);
    h
}

/// A snapshot without it drops the listed row; the store keeps its copy.
fn dropped(stop: bool) -> Harness {
    let mut h = listed(stop);
    h.e.store_mut().set_orders(vec![]);
    assert!(h.e.store().order(ID).is_none());
    assert!(h.e.store().lost_order(ID).is_some());
    h.requests.clear();
    h
}

fn page(frames: &[&[u8]]) -> Harness {
    let mut engine = support::engine(support::Options {
        key: Some("replay-key".into()),
        secret: Some("replay-secret".into()),
        ..support::Options::default()
    });
    engine.set_frame_fed().unwrap();
    let mut page = Harness::from_engine(engine);
    for frame in frames {
        page.e.apply_frame(page.now, frame, true).unwrap();
    }
    page.collect();
    page.requests.clear();
    page
}

#[test]
fn a_dropped_open_limit_is_cancelled_on_its_own_contract() {
    let mut h = dropped(false);
    cancel(&mut h, 7, ID);
    let request = h.take(Method::Post, "/fapi/v2/cancel");
    assert_eq!(body(&request)["orderId"], ID);
    assert_eq!(body(&request)["contractName"], "E-BTC-USDT");
    assert_eq!(body(&request)["conditionOrder"], false);
    h.reply(request, ACCEPTED);
    assert_eq!(done(&h, 7), Some("[]"));
    assert!(h.e.store().lost_order(ID).is_none());
}

#[test]
fn a_dropped_stop_is_cancelled_by_its_conditional_route() {
    let mut h = dropped(true);
    cancel(&mut h, 7, ID);
    let request = h.take(Method::Post, "/fapi/v2/cancel");
    assert_eq!(body(&request)["orderId"], ID);
    assert_eq!(body(&request)["contractName"], "E-BTC-USDT");
    assert_eq!(body(&request)["conditionOrder"], true);
    h.reply(request, ACCEPTED);
    assert_eq!(done(&h, 7), Some("[]"));
    assert!(h.e.store().lost_order(ID).is_none());
}

/// Bitrue's "order does not exist" proves nothing under its tables: a dropped row's
/// cancel answers exactly as a listed row's does, and its copy stays for the census.
#[test]
fn a_dropped_row_the_venue_says_it_lacks_answers_as_a_listed_row() {
    let mut row = listed(false);
    cancel(&mut row, 7, ID);
    let request = row.take(Method::Post, "/fapi/v2/cancel");
    row.reply(request, NOT_FOUND);
    let mut copy = dropped(false);
    cancel(&mut copy, 7, ID);
    let request = copy.take(Method::Post, "/fapi/v2/cancel");
    copy.reply(request, NOT_FOUND);
    let (row, copy_error) = (failure(&row, 7), failure(&copy, 7));
    assert_eq!(copy_error.outcome, row.outcome);
    assert_eq!(copy_error.legacy_text(), row.legacy_text());
    copy.elapse();
    assert_eq!(copy.writes(), 0, "never resent: {:?}", copy.requests);
    assert!(copy.e.store().lost_order(ID).is_some());
}

/// An unknown cancel of a kept copy is never resent: the copy stays for the census.
#[test]
fn an_unknown_cancel_of_a_dropped_row_is_not_resent() {
    let mut h = dropped(false);
    cancel(&mut h, 7, ID);
    let request = h.take(Method::Post, "/fapi/v2/cancel");
    h.handle(
        h.now,
        Event::HttpFailed {
            request: request.id,
            error: "connection reset",
        },
    );
    h.collect();
    assert_eq!(failure(&h, 7).outcome, Some(Outcome::Unknown));
    h.elapse();
    assert_eq!(h.writes(), 0, "never resent: {:?}", h.requests);
    assert!(h.e.store().lost_order(ID).is_some());
}

#[test]
fn a_rowless_id_with_no_copy_is_refused_unsent_and_says_so_plainly() {
    let mut h = listed(false);
    cancel(&mut h, 9, "77");
    assert_eq!(h.writes(), 0, "{:?}", h.requests);
    let error = failure(&h, 9);
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert!(
        error.message.contains(
            "Order 77 isn’t among your open orders, so it wasn’t cancelled. Check Open Orders."
        ),
        "{}",
        error.message
    );
}

/// The page engine drops a row when a later source snapshot omits it; the user's
/// cancel of the row it still shows reaches Bitrue.
#[test]
fn a_page_engine_cancels_a_row_a_later_snapshot_dropped() {
    let mut source = listed(false);
    let with = source.e.snapshot_frame(source.now).to_vec();
    source.e.store_mut().set_orders(vec![]);
    let without = source.e.snapshot_frame(source.now).to_vec();
    let mut page = page(&[&with, &without]);
    assert!(page.e.store().order(ID).is_none());
    cancel(&mut page, 7, ID);
    let request = page.take(Method::Post, "/fapi/v2/cancel");
    assert_eq!(body(&request)["orderId"], ID);
    assert_eq!(body(&request)["contractName"], "E-BTC-USDT");
}

/// A source snapshot without its orders leaves the page engine with none loaded: a
/// rowless id is "still loading", not "not found". A row it dropped on the way still
/// reaches Bitrue from its kept copy.
#[test]
fn a_page_engine_without_its_sources_orders_says_they_are_still_loading() {
    let mut source = listed(false);
    let with = source.e.snapshot_frame(source.now).to_vec();
    source.e.store_mut().reset_account();
    let unloaded = source.e.snapshot_frame(source.now).to_vec();
    let mut page = page(&[&with, &unloaded]);
    assert!(!page.e.store().loaded().orders);
    cancel(&mut page, 9, "77");
    assert_eq!(page.writes(), 0, "{:?}", page.requests);
    let error = failure(&page, 9);
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert!(
        error.message.contains(
            "Open orders are still loading, so order 77 wasn’t cancelled. Try again in a moment."
        ),
        "{}",
        error.message
    );
    cancel(&mut page, 10, ID);
    page.take(Method::Post, "/fapi/v2/cancel");
}

const LEG: &str = "456";

/// Opens the private stream; its socket feeds order frames.
fn stream(h: &mut Harness) -> safe_cex_engine::SocketId {
    let listen = h.take(Method::Post, "/user_stream/api/v1/listenKey");
    h.reply(listen, r#"{"code":"0","data":{"listenKey":"replay-key"}}"#);
    let socket = h
        .sockets
        .iter()
        .find(|(_, url)| url.contains("fapiws.bitrue.com"))
        .unwrap()
        .0;
    h.handle(h.now, Event::WsOpened { socket });
    h.collect();
    socket
}

/// The limit's private NEW frame at `price`.
fn new_frame(h: &mut Harness, socket: safe_cex_engine::SocketId, price: u32) {
    let text = format!(
        r#"{{"e":"ORDER_TRADE_UPDATE","o":{{"s":"E_BTCUSDT","i":{ID},"S":"BUY","o":"LIMIT","x":"NEW","X":"NEW","q":"0.01","z":"0","p":"{price}"}}}}"#
    );
    h.handle(
        h.now,
        Event::WsMessage {
            socket,
            text: &text,
        },
    );
    h.collect();
}

/// The listed limit and its attached stop loss leg, as native `childOrders` map them.
fn tree() -> Harness {
    let mut h = listed(false);
    let mut leg = h.e.store().order(ID).unwrap().clone();
    leg.id = LEG.into();
    leg.parent_id = Some(ID.into());
    leg.kind = OrderType::StopLoss;
    leg.side = OrderSide::Sell;
    leg.reduce_only = true;
    leg.price = 1800.0;
    leg.filled = 0.0;
    leg.remaining = leg.amount;
    leg.client_order_id = None;
    let entry = h.e.store().order(ID).unwrap().clone();
    h.e.store_mut().set_orders(vec![entry, leg]);
    h.requests.retain(|r| r.url.contains("listenKey"));
    h
}

fn status(h: &Harness, id: &str) -> Option<OrderStatus> {
    h.e.store().order(id).map(|o| o.status)
}

/// The limit's NEW frame restores its dropped row while the cancel is in flight. A
/// later frame still applies while the order rests; the accepted cancel ends the row.
#[test]
fn an_accepted_cancel_ends_a_row_a_frame_restored_before_the_reply() {
    let mut h = listed(false);
    let socket = stream(&mut h);
    h.e.store_mut().set_orders(vec![]);
    assert!(h.e.store().lost_order(ID).is_some());
    cancel(&mut h, 7, ID);
    let request = h.take(Method::Post, "/fapi/v2/cancel");
    new_frame(&mut h, socket, 2000);
    assert_eq!(status(&h, ID), Some(OrderStatus::Open));
    new_frame(&mut h, socket, 1990);
    assert_eq!(
        h.e.store().order(ID).unwrap().price,
        1990.0,
        "a live order's frame applies"
    );
    h.reply(request, ACCEPTED);
    assert_eq!(done(&h, 7), Some("[]"));
    assert_eq!(status(&h, ID), Some(OrderStatus::Canceled));
    assert!(h.e.store().lost_order(ID).is_none());
}

/// Control: a listed row the same frames refresh ends the same way.
#[test]
fn an_accepted_cancel_ends_a_listed_row_a_frame_refreshed_before_the_reply() {
    let mut h = listed(false);
    let socket = stream(&mut h);
    cancel(&mut h, 7, ID);
    let request = h.take(Method::Post, "/fapi/v2/cancel");
    new_frame(&mut h, socket, 1990);
    h.reply(request, ACCEPTED);
    assert_eq!(done(&h, 7), Some("[]"));
    assert_eq!(status(&h, ID), Some(OrderStatus::Canceled));
}

/// Control: an Unknown cancel keeps a restored row Open, and its later frames apply.
#[test]
fn an_unknown_cancel_keeps_a_restored_row_open_and_live() {
    let mut h = listed(false);
    let socket = stream(&mut h);
    h.e.store_mut().set_orders(vec![]);
    cancel(&mut h, 7, ID);
    let request = h.take(Method::Post, "/fapi/v2/cancel");
    new_frame(&mut h, socket, 2000);
    h.handle(
        h.now,
        Event::HttpFailed {
            request: request.id,
            error: "connection reset",
        },
    );
    h.collect();
    assert_eq!(failure(&h, 7).outcome, Some(Outcome::Unknown));
    assert_eq!(status(&h, ID), Some(OrderStatus::Open));
    new_frame(&mut h, socket, 1990);
    assert_eq!(h.e.store().order(ID).unwrap().price, 1990.0);
    h.elapse();
    assert_eq!(h.writes(), 0, "never resent: {:?}", h.requests);
}

/// A snapshot dropped the entry and its attached stop: Bitrue's parent cancel ends both,
/// so the accepted cancel of the kept entry ends the kept leg too.
#[test]
fn an_accepted_cancel_of_a_kept_entry_ends_its_kept_attached_leg() {
    let mut h = tree();
    h.e.store_mut().set_orders(vec![]);
    assert!(h.e.store().lost_order(LEG).is_some());
    cancel(&mut h, 7, ID);
    let request = h.take(Method::Post, "/fapi/v2/cancel");
    assert_eq!(body(&request)["orderId"], ID);
    assert_eq!(body(&request)["conditionOrder"], false);
    assert_eq!(h.writes(), 0, "one native cancel: {:?}", h.requests);
    h.reply(request, ACCEPTED);
    assert_eq!(done(&h, 7), Some("[]"));
    assert!(h.e.store().lost_order(ID).is_none());
    assert!(h.e.store().lost_order(LEG).is_none());
}

/// Control: a listed entry's accepted cancel ends its listed leg.
#[test]
fn an_accepted_cancel_of_a_listed_entry_ends_its_listed_leg() {
    let mut h = tree();
    cancel(&mut h, 7, ID);
    let request = h.take(Method::Post, "/fapi/v2/cancel");
    h.reply(request, ACCEPTED);
    assert_eq!(done(&h, 7), Some("[]"));
    assert_eq!(status(&h, ID), Some(OrderStatus::Canceled));
    assert_eq!(status(&h, LEG), Some(OrderStatus::Canceled));
}

/// Control: a kept entry's accepted cancel ends its listed leg.
#[test]
fn an_accepted_cancel_of_a_kept_entry_ends_its_listed_leg() {
    let mut h = tree();
    let leg = h.e.store().order(LEG).unwrap().clone();
    h.e.store_mut().set_orders(vec![leg]);
    assert!(h.e.store().lost_order(ID).is_some());
    cancel(&mut h, 7, ID);
    let request = h.take(Method::Post, "/fapi/v2/cancel");
    h.reply(request, ACCEPTED);
    assert_eq!(done(&h, 7), Some("[]"));
    assert!(h.e.store().lost_order(ID).is_none());
    assert_eq!(status(&h, LEG), Some(OrderStatus::Canceled));
}

/// Control: an Unknown cancel of a kept entry keeps it and its kept leg.
#[test]
fn an_unknown_cancel_of_a_kept_entry_keeps_its_kept_leg() {
    let mut h = tree();
    h.e.store_mut().set_orders(vec![]);
    cancel(&mut h, 7, ID);
    let request = h.take(Method::Post, "/fapi/v2/cancel");
    h.handle(
        h.now,
        Event::HttpFailed {
            request: request.id,
            error: "connection reset",
        },
    );
    h.collect();
    assert_eq!(failure(&h, 7).outcome, Some(Outcome::Unknown));
    assert!(h.e.store().lost_order(ID).is_some());
    assert!(h.e.store().lost_order(LEG).is_some());
}

/// An unrelated kept order is not widened into the cancel: only proven legs end.
#[test]
fn an_accepted_cancel_keeps_an_unrelated_kept_order() {
    let mut h = tree();
    let mut other = h.e.store().order(LEG).unwrap().clone();
    other.id = "789".into();
    other.parent_id = Some("999".into());
    let mut rows = h.e.store().orders().to_vec();
    rows.push(other);
    h.e.store_mut().set_orders(rows);
    h.e.store_mut().set_orders(vec![]);
    cancel(&mut h, 7, ID);
    let request = h.take(Method::Post, "/fapi/v2/cancel");
    h.reply(request, ACCEPTED);
    assert!(h.e.store().lost_order(LEG).is_none());
    assert!(h.e.store().lost_order("789").is_some());
}

fn cancel_both(h: &mut Harness, ids: [&str; 2]) {
    h.command(Command::CancelOrders {
        command: 7,
        ids: ids.map(str::to_owned).to_vec(),
    });
}

/// Both dropped, entry first: the entry's accepted cancel ends the leg too, so the leg
/// is retired unsent rather than answered `-2013` and reported Unknown.
#[test]
fn a_kept_leg_its_kept_entrys_accepted_cancel_ended_is_not_sent() {
    let mut h = tree();
    h.e.store_mut().set_orders(vec![]);
    cancel_both(&mut h, [ID, LEG]);
    let request = h.take(Method::Post, "/fapi/v2/cancel");
    assert_eq!(body(&request)["orderId"], ID);
    h.reply(request, ACCEPTED);
    h.elapse();
    assert_eq!(
        h.writes(),
        0,
        "the leg is not cancelled again: {:?}",
        h.requests
    );
    assert!(done(&h, 7).is_some(), "{:?}", h.notices);
    assert!(h.e.store().lost_order(ID).is_none());
    assert!(h.e.store().lost_order(LEG).is_none());
}

/// Control: both listed, entry first, the leg is retired by its Canceled row.
#[test]
fn a_listed_leg_its_listed_entrys_accepted_cancel_ended_is_not_sent() {
    let mut h = tree();
    cancel_both(&mut h, [ID, LEG]);
    let request = h.take(Method::Post, "/fapi/v2/cancel");
    h.reply(request, ACCEPTED);
    h.elapse();
    assert_eq!(h.writes(), 0, "{:?}", h.requests);
    assert!(done(&h, 7).is_some(), "{:?}", h.notices);
    assert_eq!(status(&h, LEG), Some(OrderStatus::Canceled));
}

/// Both dropped, leg first: each is its own native cancel, both accepted.
#[test]
fn a_kept_leg_cancelled_before_its_kept_entry_is_sent_then_the_entry() {
    let mut h = tree();
    h.e.store_mut().set_orders(vec![]);
    cancel_both(&mut h, [LEG, ID]);
    let request = h.take(Method::Post, "/fapi/v2/cancel");
    assert_eq!(body(&request)["orderId"], LEG);
    assert_eq!(body(&request)["conditionOrder"], true);
    h.reply(request, r#"{"code":"0","data":{"orderId":456}}"#);
    let request = h.take(Method::Post, "/fapi/v2/cancel");
    assert_eq!(body(&request)["orderId"], ID);
    h.reply(request, ACCEPTED);
    assert!(done(&h, 7).is_some(), "{:?}", h.notices);
    assert!(h.e.store().lost_order(ID).is_none());
    assert!(h.e.store().lost_order(LEG).is_none());
}
