//! A cancel of an order whose row a snapshot dropped while it was open still reaches
//! OKX, by the row's kept copy and the copy's own route: an ordinary order through
//! cancel-batch-orders, an algo through cancel-algos (AGT-394, TEAL-289). A rowless id
//! with no copy is refused unsent and never guessed onto a symbol (TEAL-23).
use super::*;
use safe_cex_engine::model::{CancelOrderRef, Order, OrderType};
use safe_cex_engine::{Method, Outcome, VenueError};

const NOT_FOUND: &str = r#"{"code":"1","msg":"All operations failed","data":[{"ordId":"1","clOrdId":"","sCode":"51400","sMsg":"Order does not exist"}]}"#;

fn limit(id: &str) -> Order {
    let mut order = stored(id, OrderType::Limit);
    order.reduce_only = false;
    order.trigger_type = None;
    // A non-link client id: no bracket read-back follows the cancel.
    order.client_order_id = Some("Caller123".into());
    order
}

fn listed(rows: Vec<Order>) -> Engine<Okx> {
    let mut e = trading_engine();
    assert!(e.store().loaded().orders);
    e.store_mut().set_orders(rows);
    e.drain_actions().for_each(drop);
    e
}

/// The rows listed, then a snapshot without them: each survives only as a kept copy.
fn dropped(rows: Vec<Order>) -> Engine<Okx> {
    let ids: Vec<String> = rows.iter().map(|o| o.id.clone()).collect();
    let mut e = listed(rows);
    e.store_mut().set_orders(vec![]);
    for id in &ids {
        assert!(e.store().order(id).is_none());
        assert!(e.store().lost_order(id).is_some(), "{id} kept");
    }
    e.drain_actions().for_each(drop);
    e
}

fn cancel(e: &mut Engine<Okx>, command: u32, ids: &[&str], now: f64) -> Vec<Action> {
    e.handle(
        now,
        Event::Command(Command::CancelOrders {
            command,
            ids: ids.iter().map(|id| (*id).into()).collect(),
        }),
    );
    prepared(e, now)
}

fn writes(out: &[Action]) -> Vec<&Action> {
    out.iter()
        .filter(|a| matches!(a, Action::Http(r) if r.method != Method::Get))
        .collect()
}

fn url(action: &Action) -> &str {
    let Action::Http(r) = action else {
        panic!("HTTP action")
    };
    &r.url
}

fn only_write<'a>(out: &'a [Action], path: &str) -> &'a Action {
    let sent = writes(out);
    assert_eq!(sent.len(), 1, "one write: {sent:?}");
    assert!(url(sent[0]).ends_with(path), "{sent:?}");
    sent[0]
}

fn refusal(out: &[Action], command: u32) -> VenueError {
    assert!(writes(out).is_empty(), "refused unsent: {out:?}");
    let results = terminals(out, command);
    let [Err(error)] = results.as_slice() else {
        panic!("one failed terminal: {results:?}")
    };
    assert_eq!(error.outcome, Some(Outcome::NotSent), "{error:?}");
    error.clone()
}

fn frame_fed_page() -> Engine<Okx> {
    let mut engine = support::engine(FixtureOptions {
        key: Some("test-key".into()),
        secret: Some("test-secret".into()),
        passphrase: Some("test-passphrase".into()),
        ..FixtureOptions::default()
    });
    engine.set_frame_fed().unwrap();
    engine.set_source_clock_offset(Some(0.0));
    engine.start(0.0);
    let start = prepared(&mut engine, 0.0);
    reply(&mut engine, http(&start), &envelope(MARKET), 1.0);
    let _ = prepared(&mut engine, 1.0);
    engine
}

fn page(frames: &[&[u8]]) -> Engine<Okx> {
    let mut page = frame_fed_page();
    for frame in frames {
        page.apply_frame(2.0, frame, true).unwrap();
    }
    let _ = prepared(&mut page, 2.0);
    page
}

#[test]
fn a_dropped_open_limit_is_cancelled_on_its_own_instrument() {
    let mut e = dropped(vec![limit("1")]);
    let out = cancel(&mut e, 7, &["1"], 5.0);
    let request = only_write(&out, "/api/v5/trade/cancel-batch-orders");
    assert!(
        body(request).contains(r#""instId":"BTC-USDT-SWAP""#)
            && body(request).contains(r#""ordId":"1""#),
        "{}",
        body(request)
    );
    let out = ack(&mut e, request, false);
    assert_eq!(terminals(&out, 7), [Ok("[]".to_owned())]);
    assert!(
        e.store().lost_order("1").is_none(),
        "an accepted cancel ends the copy"
    );
}

/// The algo route comes from the copy's own kind: a stop and an entire-position
/// stop (size 0) go to cancel-algos by their algoId, never to cancel-batch-orders.
#[test]
fn a_dropped_algo_is_cancelled_by_its_algo_route() {
    for amount in [2.0, 0.0] {
        let mut stop = stored("91_sl", OrderType::StopLoss);
        stop.amount = amount;
        stop.remaining = amount;
        let mut e = dropped(vec![stop]);
        let out = cancel(&mut e, 7, &["91_sl"], 5.0);
        let request = only_write(&out, "/api/v5/trade/cancel-algos");
        assert!(
            body(request).contains(r#""instId":"BTC-USDT-SWAP""#)
                && body(request).contains(r#""algoId":"91""#)
                && !body(request).contains("ordId"),
            "size {amount}: {}",
            body(request)
        );
        let out = ack(&mut e, request, true);
        assert_eq!(terminals(&out, 7), [Ok("[]".to_owned())], "size {amount}");
        assert!(e.store().lost_order("91_sl").is_none(), "size {amount}");
    }
}

/// Cancel-algos would take a two-leg algo's other leg too: a lone kept leg whose
/// sibling is also kept must never go to cancel-algos.
#[test]
fn a_dropped_leg_of_a_two_leg_algo_never_cancels_its_sibling() {
    let mut e = dropped(vec![
        stored("93_sl", OrderType::StopLoss),
        stored("93_tp", OrderType::TakeProfit),
    ]);
    refusal(&cancel(&mut e, 7, &["93_sl"], 5.0), 7);
    assert!(e.store().lost_order("93_sl").is_some());
}

#[test]
fn a_dropped_leg_cannot_cancel_a_sibling_evicted_from_the_lost_cache() {
    for (evicted, kept) in [("93_sl", "93_tp"), ("93_tp", "93_sl")] {
        let kind = |id: &str| {
            if id.ends_with("_sl") {
                OrderType::StopLoss
            } else {
                OrderType::TakeProfit
            }
        };
        let mut rows = vec![stored(evicted, kind(evicted)), stored(kept, kind(kept))];
        rows.extend((0..63).map(|i| limit(&format!("plain-{i}"))));
        let mut e = listed(rows);
        e.store_mut().set_orders(vec![]);
        assert!(e.store().lost_order(evicted).is_none());
        assert!(e.store().lost_order(kept).is_some());
        refusal(&cancel(&mut e, 7, &[kept], 5.0), 7);
    }
}

#[test]
fn cache_eviction_keeps_ordinary_and_explicit_pair_cancels_available() {
    let mut rows: Vec<_> = (0..63).map(|i| limit(&format!("plain-{i}"))).collect();
    rows.extend([
        stored("93_sl", OrderType::StopLoss),
        stored("93_tp", OrderType::TakeProfit),
    ]);
    let mut e = listed(rows);
    e.store_mut().set_orders(vec![]);
    assert!(e.store().lost_order_copies_evicted());
    let out = cancel(&mut e, 7, &["plain-1"], 5.0);
    let request = only_write(&out, "/api/v5/trade/cancel-batch-orders");
    ack(&mut e, request, false);
    let out = cancel(&mut e, 8, &["93_sl", "93_tp"], 7.0);
    only_write(&out, "/api/v5/trade/cancel-algos");
}

#[test]
fn cache_eviction_still_allows_deleting_a_lost_leg_with_a_live_sibling() {
    let mut rows: Vec<_> = (0..64).map(|i| limit(&format!("plain-{i}"))).collect();
    rows.push(stored("93_sl", OrderType::StopLoss));
    let mut e = listed(rows);
    e.store_mut()
        .set_orders(vec![stored("93_tp", OrderType::TakeProfit)]);
    assert!(e.store().lost_order_copies_evicted());
    let out = cancel(&mut e, 7, &["93_sl"], 5.0);
    only_write(&out, "/api/v5/trade/amend-algos");
}

#[test]
fn a_page_engine_refuses_a_leg_after_its_sibling_copy_was_evicted() {
    let mut rows = vec![
        stored("93_sl", OrderType::StopLoss),
        stored("93_tp", OrderType::TakeProfit),
    ];
    rows.extend((0..63).map(|i| limit(&format!("plain-{i}"))));
    let mut source = listed(rows);
    let with = source.snapshot_frame(2.0).to_vec();
    source.store_mut().set_orders(vec![]);
    let without = source.snapshot_frame(2.0).to_vec();
    let mut page = page(&[&with, &without]);
    assert!(page.store().lost_order("93_sl").is_none());
    assert!(page.store().lost_order("93_tp").is_some());
    refusal(&cancel(&mut page, 7, &["93_tp"], 5.0), 7);
}

/// OKX's 51400 for a kept copy answers as it does for a listed row, and the copy ends.
#[test]
fn a_dropped_row_the_venue_no_longer_has_ends_its_copy() {
    let mut control = listed(vec![limit("1")]);
    let out = cancel(&mut control, 7, &["1"], 5.0);
    reply(
        &mut control,
        only_write(&out, "/api/v5/trade/cancel-batch-orders"),
        NOT_FOUND,
        6.0,
    );
    let out = prepared(&mut control, 6.0);
    let expected = terminals(&support::gone_reads(&mut control, out, 6.0, "canceled"), 7);
    assert_eq!(expected, [Ok("[]".to_owned())]);

    let mut e = dropped(vec![limit("1")]);
    let out = cancel(&mut e, 7, &["1"], 5.0);
    reply(
        &mut e,
        only_write(&out, "/api/v5/trade/cancel-batch-orders"),
        NOT_FOUND,
        6.0,
    );
    let out = prepared(&mut e, 6.0);
    let out = support::gone_reads(&mut e, out, 6.0, "canceled");
    assert_eq!(terminals(&out, 7), expected);
    assert!(e.store().lost_order("1").is_none());
    assert!(e.store().order("1").is_none());
}

/// An unknown cancel of a kept copy is never resent: the copy stays, unmarked, for the
/// census. A copy is never marked Canceling, so no restore can end a size-0 stop's.
#[test]
fn an_unknown_cancel_of_a_dropped_row_is_not_resent() {
    let mut whole_position = stored("92_sl", OrderType::StopLoss);
    whole_position.amount = 0.0;
    whole_position.remaining = 0.0;
    for (row, path) in [
        (limit("1"), "/api/v5/trade/cancel-batch-orders"),
        (whole_position, "/api/v5/trade/cancel-algos"),
    ] {
        let id = row.id.clone();
        let mut e = dropped(vec![row]);
        let out = cancel(&mut e, 7, &[id.as_str()], 5.0);
        let Action::Http(request) = only_write(&out, path) else {
            unreachable!()
        };
        e.handle(
            6.0,
            Event::HttpFailed {
                request: request.id,
                error: "connection reset",
            },
        );
        let mut after = prepared(&mut e, 6.0);
        let results = terminals(&after, 7);
        let [Err(error)] = results.as_slice() else {
            panic!("{id}: one failed terminal: {results:?}")
        };
        assert_eq!(error.outcome, Some(Outcome::Unknown), "{id}");
        after.extend(fire_armed(&mut e, &after.clone(), 30_000.0));
        assert!(writes(&after).is_empty(), "{id} never resent: {after:?}");
        assert_eq!(
            e.store().lost_order(&id).map(|o| o.status),
            Some(safe_cex_engine::model::OrderStatus::Open),
            "{id}"
        );
    }
}

#[test]
fn a_rowless_id_with_no_copy_is_refused_unsent_and_says_so_plainly() {
    let mut e = listed(vec![]);
    let error = refusal(&cancel(&mut e, 9, &["77"], 5.0), 9);
    assert_eq!(
        error.message,
        "Order 77 isn’t among your open orders, so it wasn’t cancelled. Check Open Orders."
    );
}

fn named_cancel(e: &mut Engine<Okx>, command: u32, id: &str, symbol: &str) -> Vec<Action> {
    e.handle(
        5.0,
        Event::Command(Command::CancelOrdersWithSymbols {
            command,
            orders: vec![CancelOrderRef {
                id: id.into(),
                symbol: symbol.into(),
            }],
            own_orders: false,
        }),
    );
    prepared(e, 5.0)
}

/// OKX plans no named cancel (#3850): one for a dropped row, or for an id with no
/// row or copy, is refused unsent and nothing goes out on any symbol (TEAL-23).
#[test]
fn a_named_cancel_of_a_dropped_or_unknown_id_is_refused_unsent() {
    let mut e = dropped(vec![limit("1")]);
    refusal(&named_cancel(&mut e, 11, "1", "ETHUSDT"), 11);
    assert!(e.store().lost_order("1").is_some());
    let mut e = listed(vec![]);
    refusal(&named_cancel(&mut e, 12, "77", "BTCUSDT"), 12);
}

/// The page engine drops a row when a later source snapshot omits it; the user's
/// cancel of the row it still shows reaches OKX.
#[test]
fn a_page_engine_cancels_a_row_a_later_snapshot_dropped() {
    let mut source = listed(vec![limit("1")]);
    let with = source.snapshot_frame(2.0).to_vec();
    source.store_mut().set_orders(vec![]);
    let without = source.snapshot_frame(2.0).to_vec();
    let mut page = page(&[&with, &without]);
    assert!(page.store().order("1").is_none());
    let out = cancel(&mut page, 7, &["1"], 5.0);
    let request = only_write(&out, "/api/v5/trade/cancel-batch-orders");
    assert!(
        body(request).contains(r#""ordId":"1""#) && body(request).contains("BTC-USDT-SWAP"),
        "{}",
        body(request)
    );
}

/// A source snapshot without its orders leaves the page engine with none loaded, and
/// OKX's account readiness then refuses every write unsent: a rowless id and a
/// dropped row's kept copy alike, until the source's orders arrive.
#[test]
fn a_page_engine_without_its_sources_orders_refuses_every_cancel_unsent() {
    let mut source = listed(vec![limit("1")]);
    let with = source.snapshot_frame(2.0).to_vec();
    source.store_mut().reset_account();
    let unloaded = source.snapshot_frame(2.0).to_vec();
    let mut page = page(&[&with, &unloaded]);
    assert!(!page.store().loaded().orders);
    assert!(page.store().lost_order("1").is_some());
    refusal(&cancel(&mut page, 9, &["77"], 5.0), 9);
    refusal(&cancel(&mut page, 10, &["1"], 6.0), 10);
    assert!(page.store().lost_order("1").is_some());
}
