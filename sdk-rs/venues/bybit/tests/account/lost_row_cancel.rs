//! A cancel of an order whose row a snapshot dropped while it was open still reaches
//! Bybit, by the row's kept copy (AGT-394, TEAL-289; Sentry "requires its symbol" on
//! Bybit Demo). A rowless id with no copy is refused unsent and never guessed onto a
//! symbol (TEAL-23).
use super::*;
use safe_cex_engine::model::CancelOrderRef;
use safe_cex_engine::{Notice, Outcome, VenueError};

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

fn cancels(h: &Harness) -> usize {
    h.requests
        .iter()
        .filter(|r| r.url.contains("/v5/order/cancel"))
        .count()
}

/// `ready()` lists the ETHUSDT limit; a snapshot without it drops the row.
fn dropped() -> Harness {
    let mut h = ready();
    h.engine.store_mut().set_orders(vec![]);
    assert!(h.engine.store().lost_order(ORDER_ID).is_some());
    h.requests.clear();
    h
}

fn page(frames: &[&[u8]]) -> Harness {
    let mut engine = support::engine(credentials());
    engine.set_frame_fed().unwrap();
    let mut page = Harness::started_engine(engine);
    page.respond("status=PreLaunch", 200, support::PRELAUNCH);
    page.respond("/v5/market/instruments-info", 200, support::INSTRUMENTS);
    for frame in frames {
        page.engine.apply_frame(page.now, frame, true).unwrap();
    }
    page.collect();
    page.requests.clear();
    page
}

#[test]
fn a_dropped_open_limit_is_cancelled_on_its_own_symbol() {
    let mut h = dropped();
    cancel(&mut h, 7, ORDER_ID);
    let request = h.take("/v5/order/cancel");
    assert!(
        body(&request).contains(r#""symbol":"ETHUSDT""#) && body(&request).contains(ORDER_ID),
        "{}",
        body(&request)
    );
    h.reply(
        request.id,
        200,
        &format!(
            r#"{{"retCode":0,"retMsg":"OK","result":{{"list":[{{"category":"linear","symbol":"ETHUSDT","orderId":"{ORDER_ID}","orderLinkId":""}}]}},"retExtInfo":{{"list":[{{"code":0,"msg":"OK"}}]}},"time":1}}"#
        ),
    );
    assert_eq!(h.result(7), Some(&Ok("[]".to_owned())));
    assert!(h.engine.store().lost_order(ORDER_ID).is_none());
}

/// Bybit's "order not exists" proves it already ended: the copy goes and the cancel
/// answers as a listed row's does.
#[test]
fn a_dropped_row_the_venue_no_longer_has_ends_its_copy() {
    let mut h = dropped();
    cancel(&mut h, 7, ORDER_ID);
    let request = h.take("/v5/order/cancel");
    h.reply(
        request.id,
        200,
        r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"category":"linear","symbol":"ETHUSDT","orderId":"","orderLinkId":""}]},"retExtInfo":{"list":[{"code":110001,"msg":"order not exists or too late to cancel"}]},"time":1}"#,
    );
    assert_eq!(h.result(7), Some(&Ok("[]".to_owned())));
    assert!(h.engine.store().lost_order(ORDER_ID).is_none());
    assert!(h.engine.store().order(ORDER_ID).is_none());
}

/// An unknown cancel of a kept copy is never resent: the copy stays for the census.
#[test]
fn an_unknown_cancel_of_a_dropped_row_is_not_resent() {
    let mut h = dropped();
    cancel(&mut h, 7, ORDER_ID);
    let request = h.take("/v5/order/cancel");
    h.event(Event::HttpFailed {
        request: request.id,
        error: "connection reset",
    });
    assert_eq!(failure(&h, 7).outcome, Some(Outcome::Unknown));
    h.advance(10_000.0);
    assert_eq!(cancels(&h), 0, "never resent: {:?}", h.paths());
    assert!(h.engine.store().lost_order(ORDER_ID).is_some());
}

#[test]
fn a_rowless_id_with_no_copy_is_refused_unsent_and_says_so_plainly() {
    let mut h = ready();
    cancel(&mut h, 9, "77");
    assert_eq!(cancels(&h), 0, "{:?}", h.paths());
    let error = failure(&h, 9);
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert!(
        error.message.contains("isn’t among your open orders"),
        "{}",
        error.message
    );
}

/// A named cancel of a dropped row goes by the kept copy's own symbol, never the
/// name's (TEAL-23).
#[test]
fn a_named_cancel_of_a_dropped_row_goes_by_its_kept_copy() {
    let mut h = dropped();
    h.command(Command::CancelOrdersWithSymbols {
        command: 11,
        orders: vec![CancelOrderRef {
            id: ORDER_ID.into(),
            symbol: "BTCUSDT".into(),
        }],
        own_orders: false,
    });
    let request = h.take("/v5/order/cancel");
    assert!(
        body(&request).contains("ETHUSDT") && !body(&request).contains("BTCUSDT"),
        "{}",
        body(&request)
    );
}

/// The page engine drops a row when a later source snapshot omits it; the user's
/// cancel of the row it still shows reaches Bybit.
#[test]
fn a_page_engine_cancels_a_row_a_later_snapshot_dropped() {
    let mut source = ready();
    let listed = source.engine.snapshot_frame(source.now).to_vec();
    source.engine.store_mut().set_orders(vec![]);
    let without = source.engine.snapshot_frame(source.now).to_vec();
    let mut page = page(&[&listed, &without]);
    assert!(page.engine.store().order(ORDER_ID).is_none());
    cancel(&mut page, 7, ORDER_ID);
    let request = page.take("/v5/order/cancel");
    assert!(
        body(&request).contains(ORDER_ID) && body(&request).contains("ETHUSDT"),
        "{}",
        body(&request)
    );
}

/// A source snapshot without its orders leaves the page engine with none loaded: a
/// rowless id is "still loading", not "not found". A row it dropped on the way still
/// reaches Bybit from its kept copy.
#[test]
fn a_page_engine_without_its_sources_orders_says_they_are_still_loading() {
    let mut source = ready();
    let listed = source.engine.snapshot_frame(source.now).to_vec();
    source.engine.store_mut().reset_account();
    let unloaded = source.engine.snapshot_frame(source.now).to_vec();
    let mut page = page(&[&listed, &unloaded]);
    assert!(!page.engine.store().loaded().orders);
    cancel(&mut page, 9, "77");
    assert_eq!(cancels(&page), 0, "{:?}", page.paths());
    let error = failure(&page, 9);
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert!(error.message.contains("still loading"), "{}", error.message);
    cancel(&mut page, 10, ORDER_ID);
    page.take("/v5/order/cancel");
}
