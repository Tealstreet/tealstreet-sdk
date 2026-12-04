//! A cancel of an order whose row a snapshot dropped while it was open still reaches
//! Bitget, by the row's kept copy (AGT-394, Sentry TEALSTREET-NEXT-DZG). A rowless id
//! with no copy is refused unsent and never guessed onto a symbol.
mod support;
use safe_cex_engine::model::OrderStatus;
use safe_cex_engine::{Command, Outcome};
use support::*;

const PLAN: &str = r#"{"arg":{"channel":"orders-algo"},"data":[{"orderId":"target","symbol":"BTCUSDT","size":"0","triggerPrice":"120","side":"buy","holdSide":"short","planType":"pos_loss","status":"live"}]}"#;

fn cancel(h: &mut Harness, command: u32, id: &str) {
    h.command(Command::CancelOrders {
        command,
        ids: vec![id.into()],
    });
}

fn failure(h: &Harness) -> &safe_cex_engine::VenueError {
    h.failures.last().expect("the cancel failed")
}

fn page(frame: Option<&[u8]>) -> Harness {
    let mut page = Harness::started_configure(
        FixtureOptions {
            key: Some("key".into()),
            secret: Some("secret".into()),
            passphrase: Some("pass".into()),
            ..FixtureOptions::default()
        },
        false,
        |e| {
            e.set_frame_fed().unwrap();
            e.set_log_level(safe_cex_engine::Level::Error);
        },
    );
    page.respond("/contracts", 200, CONTRACTS);
    if let Some(frame) = frame {
        page.engine.apply_frame(page.now, frame, true).unwrap();
    }
    page.collect();
    page.requests.clear();
    page
}

#[test]
fn a_dropped_open_limit_is_cancelled_on_its_own_symbol() {
    let mut h = Harness::classic();
    h.engine.store_mut().set_orders(vec![]);
    assert!(h.engine.store().lost_order("1").is_some());
    h.requests.clear();
    cancel(&mut h, 7, "1");
    let request = h.take("/batch-cancel-orders");
    let body = request.body.as_deref().unwrap();
    assert!(
        body.contains(r#""symbol":"BTCUSDT""#) && body.contains(r#""orderId":"1""#),
        "{body}"
    );
    h.reply(
        request.id,
        200,
        r#"{"code":"00000","data":{"successList":[{"orderId":"1"}],"failureList":[]}}"#,
    );
    assert!(
        h.done.iter().any(|(id, r)| *id == 7 && r.is_ok()),
        "{:?}",
        h.done
    );
    assert!(h.engine.store().lost_order("1").is_none());
}

/// Bitget's "does not exist" proves the order already ended: the kept copy goes, and
/// the cancel answers as done, as it does for a listed row (`25204`).
#[test]
fn a_dropped_row_the_venue_no_longer_has_ends_quietly() {
    {
        let reply = r#"{"code":"25204","msg":"Order does not exist"}"#;
        let mut h = Harness::classic();
        h.engine.store_mut().set_orders(vec![]);
        h.requests.clear();
        cancel(&mut h, 7, "1");
        let request = h.take("/batch-cancel-orders");
        h.reply(request.id, 200, reply);
        assert!(
            h.done.iter().any(|(id, r)| *id == 7 && r.is_ok()),
            "{reply}: {:?}",
            h.done
        );
        assert!(h.engine.store().lost_order("1").is_none(), "{reply}");
        assert!(h.engine.store().order("1").is_none(), "{reply}");
    }
}

#[test]
fn a_dropped_plan_is_cancelled_with_its_plan_type() {
    let mut h = Harness::classic();
    h.private_message(PLAN);
    assert_eq!(
        h.engine.store().order("target").unwrap().status,
        OrderStatus::Open
    );
    h.engine.store_mut().set_orders(vec![]);
    h.requests.clear();
    cancel(&mut h, 8, "target");
    let request = h.take("/cancel-plan-order");
    let body = request.body.as_deref().unwrap();
    assert!(
        body.contains("pos_loss") && body.contains("BTCUSDT") && body.contains("target"),
        "{body}"
    );
}

/// An unknown cancel of a kept copy is never resent: the copy stays for the census.
#[test]
fn an_unknown_cancel_of_a_dropped_row_is_not_resent() {
    let mut h = Harness::classic();
    h.engine.store_mut().set_orders(vec![]);
    h.requests.clear();
    cancel(&mut h, 7, "1");
    let request = h.take("/batch-cancel-orders");
    h.reply(request.id, 503, "unavailable");
    assert_eq!(failure(&h).outcome, Some(Outcome::Unknown));
    assert!(
        !h.requests.iter().any(|r| r.url.contains("cancel")),
        "{:?}",
        h.requests
    );
}

#[test]
fn a_rowless_id_with_no_copy_is_refused_unsent_and_says_so_plainly() {
    let mut h = Harness::classic();
    h.requests.clear();
    cancel(&mut h, 9, "77");
    assert!(!h.requests.iter().any(|r| r.url.contains("cancel")));
    let error = failure(&h);
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert!(
        error.message.contains("isn’t among your open orders"),
        "{}",
        error.message
    );
}

/// A source snapshot without its orders (its own reconcile still reading) leaves the
/// page engine with none loaded: a rowless id is "still loading", not "not found".
/// A row it dropped on the way still reaches Bitget from its kept copy.
#[test]
fn a_page_engine_without_its_sources_orders_says_they_are_still_loading() {
    let mut source = Harness::classic();
    let listed = source.engine.snapshot_frame(source.now).to_vec();
    source.engine.store_mut().reset_account();
    let unloaded = source.engine.snapshot_frame(source.now).to_vec();
    let mut page = page(Some(&listed));
    page.engine.apply_frame(page.now, &unloaded, true).unwrap();
    page.collect();
    assert!(!page.engine.store().loaded().orders);
    cancel(&mut page, 9, "77");
    assert!(page.requests.is_empty(), "{:?}", page.requests);
    let error = failure(&page);
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert!(error.message.contains("still loading"), "{}", error.message);
    cancel(&mut page, 10, "1");
    page.take("/batch-cancel-orders");
}

/// The page engine drops a row when a later source snapshot omits it; the user's
/// cancel of the row it still shows reaches Bitget.
#[test]
fn a_page_engine_cancels_a_row_a_later_snapshot_dropped() {
    let mut source = Harness::classic();
    let listed = source.engine.snapshot_frame(source.now).to_vec();
    source.engine.store_mut().set_orders(vec![]);
    let dropped = source.engine.snapshot_frame(source.now).to_vec();
    let mut page = page(Some(&listed));
    assert!(page.engine.store().order("1").is_some());
    page.engine.apply_frame(page.now, &dropped, true).unwrap();
    page.collect();
    assert!(page.engine.store().order("1").is_none());
    cancel(&mut page, 7, "1");
    let request = page.take("/batch-cancel-orders");
    assert!(
        request
            .body
            .as_deref()
            .unwrap()
            .contains(r#""orderId":"1""#)
    );
}

/// A named cancel of a dropped row goes by the kept copy's own symbol, never the
/// name's (TEAL-23).
#[test]
fn a_named_cancel_of_a_dropped_row_goes_by_its_kept_copy() {
    let mut h = Harness::classic();
    h.engine.store_mut().set_orders(vec![]);
    h.requests.clear();
    h.command(Command::CancelOrdersWithSymbols {
        command: 11,
        orders: vec![safe_cex_engine::model::CancelOrderRef {
            id: "1".into(),
            symbol: "ETHUSDT".into(),
        }],
        own_orders: false,
    });
    let body = h.take("/batch-cancel-orders").body.unwrap();
    assert!(
        body.contains("BTCUSDT") && !body.contains("ETHUSDT"),
        "{body}"
    );
}

/// Codex review: an Unknown or refused cancel of a dropped whole-position stop
/// (size 0) keeps its kept copy, so the user can still cancel it.
#[test]
fn an_unknown_or_refused_cancel_keeps_a_dropped_whole_position_stop() {
    for (status, reply) in [
        (503, "unavailable"),
        (
            400,
            r#"{"code":"40034","msg":"Parameter verification exception"}"#,
        ),
    ] {
        let mut h = Harness::classic();
        h.private_message(PLAN);
        h.engine.store_mut().set_orders(vec![]);
        h.requests.clear();
        cancel(&mut h, 8, "target");
        let request = h.take("/cancel-plan-order");
        h.reply(request.id, status, reply);
        assert!(
            !h.requests
                .iter()
                .any(|r| r.url.contains("cancel-plan-order")),
            "{status}: never resent"
        );
        assert!(
            h.engine.store().lost_order("target").is_some(),
            "{status}: the copy stays"
        );
    }
}

/// Codex review: a page engine's later source snapshot that no longer carries a
/// dropped plan's routing metadata cannot route its cancel, so it is refused
/// unsent rather than guessed onto a plan type or endpoint.
#[test]
fn a_dropped_plan_without_its_routing_metadata_is_refused_unsent() {
    let mut source = Harness::classic();
    source.private_message(PLAN);
    let listed = source.engine.snapshot_frame(source.now).to_vec();
    let mut fresh = Harness::classic();
    let without = fresh.engine.snapshot_frame(fresh.now).to_vec();
    let mut page = page(Some(&listed));
    assert!(page.engine.store().order("target").is_some());
    page.engine.apply_frame(page.now, &without, true).unwrap();
    page.collect();
    assert!(page.engine.store().lost_order("target").is_some());
    cancel(&mut page, 8, "target");
    assert!(page.requests.is_empty(), "{:?}", page.requests);
    assert_eq!(failure(&page).outcome, Some(Outcome::NotSent));
}

/// Claude re-review: an empty acknowledgement whose check read fails, or still lists
/// the stop, leaves the cancel Unknown and must keep a dropped size-0 stop's copy.
#[test]
fn an_unproven_empty_ack_keeps_a_dropped_whole_position_stop() {
    const LISTED: &str = r#"{"code":"00000","data":{"entrustedList":[{"orderId":"target","symbol":"BTCUSDT","size":"0","triggerPrice":"120","side":"buy","holdSide":"short","planType":"pos_loss","status":"live"}]}}"#;
    for (status, read) in [(503, "unavailable"), (200, LISTED)] {
        let mut h = Harness::classic();
        h.private_message(PLAN);
        h.engine.store_mut().set_orders(vec![]);
        h.requests.clear();
        cancel(&mut h, 8, "target");
        let request = h.take("/cancel-plan-order");
        h.reply(
            request.id,
            200,
            r#"{"code":"00000","data":{"successList":[],"failureList":[]}}"#,
        );
        let check = h.take("orderId=target");
        h.reply(check.id, status, read);
        assert_eq!(failure(&h).outcome, Some(Outcome::Unknown), "{status}");
        assert!(
            !h.requests
                .iter()
                .any(|r| r.url.contains("cancel-plan-order")),
            "{status}: never resent"
        );
        assert!(
            h.engine.store().lost_order("target").is_some(),
            "{status}: the copy stays"
        );
    }
}

const PRESET_ENTRY: &str = r#"{"arg":{"channel":"orders"},"action":"snapshot","data":[{"orderId":"1","symbol":"BTCUSDT","size":"2","baseVolume":"0","price":"90","side":"buy","orderType":"limit","status":"live","presetStopLossPrice":"80","presetStopSurplusPrice":"120"}]}"#;
const PRESET_TREE: [&str; 3] = ["1", "1__stop_loss", "1__take_profit"];
const ACCEPTED: &str =
    r#"{"code":"00000","data":{"successList":[{"orderId":"1"}],"failureList":[]}}"#;
const GONE: &str = r#"{"code":"25204","msg":"Order does not exist"}"#;

/// Entry `1` with its preset stop-loss and take-profit, listed or dropped by a snapshot.
fn preset_entry(dropped: bool) -> Harness {
    let mut h = Harness::classic();
    h.private_message(PRESET_ENTRY);
    for id in PRESET_TREE {
        assert_eq!(
            h.engine.store().order(id).unwrap().status,
            OrderStatus::Open
        );
    }
    if dropped {
        h.engine.store_mut().set_orders(vec![]);
        for id in PRESET_TREE {
            assert!(h.engine.store().lost_order(id).is_some(), "{id}");
        }
    }
    h.requests.clear();
    h
}

fn cancel_ids(h: &mut Harness, command: u32, ids: &[&str]) {
    h.command(Command::CancelOrders {
        command,
        ids: ids.iter().map(|id| (*id).into()).collect(),
    });
}

/// The one batch cancel sent for the entry's native id; no leg gets a second.
fn take_entry_cancel(h: &mut Harness) -> safe_cex_engine::RequestId {
    let request = h.take("/batch-cancel-orders");
    let body = request.body.as_deref().unwrap();
    assert!(
        body.contains(r#""orderIdList":[{"orderId":"1"}]"#),
        "{body}"
    );
    assert!(
        !h.requests.iter().any(|r| r.url.contains("cancel")),
        "{:?}",
        h.requests
    );
    request.id
}

/// TEAL-289 audit: Bitget cancels an entry's presets with it, so an accepted or
/// already-gone (25204) cancel of a dropped entry ends its kept leg copies too.
fn assert_dropped_entry_cancel_ends_its_kept_legs(reply: &str) {
    let mut h = preset_entry(true);
    cancel(&mut h, 7, "1");
    let request = take_entry_cancel(&mut h);
    h.reply(request, 200, reply);
    assert!(
        h.done.iter().any(|(id, r)| *id == 7 && r.is_ok()),
        "{reply}: {:?}",
        h.done
    );
    for id in PRESET_TREE {
        assert!(h.engine.store().lost_order(id).is_none(), "{reply}: {id}");
        assert!(h.engine.store().order(id).is_none(), "{reply}: {id}");
    }
}

#[test]
fn an_accepted_cancel_of_a_dropped_entry_ends_its_kept_preset_legs() {
    assert_dropped_entry_cancel_ends_its_kept_legs(ACCEPTED);
}

#[test]
fn an_already_gone_dropped_entry_ends_its_kept_preset_legs() {
    assert_dropped_entry_cancel_ends_its_kept_legs(GONE);
}

/// Naming the entry and its legs still sends one cancel for the shared native id.
#[test]
fn a_dropped_entry_named_with_its_legs_is_cancelled_once() {
    for reply in [ACCEPTED, GONE] {
        let mut h = preset_entry(true);
        cancel_ids(&mut h, 7, &PRESET_TREE);
        let request = take_entry_cancel(&mut h);
        h.reply(request, 200, reply);
        assert!(
            h.done.iter().any(|(id, r)| *id == 7 && r.is_ok()),
            "{reply}"
        );
        for id in PRESET_TREE {
            assert!(h.engine.store().lost_order(id).is_none(), "{reply}: {id}");
        }
    }
}

/// An Unknown cancel of a dropped entry proves nothing: the entry and both legs
/// keep their copies, and nothing is resent.
#[test]
fn an_unknown_cancel_of_a_dropped_entry_keeps_its_legs() {
    let mut h = preset_entry(true);
    cancel(&mut h, 7, "1");
    let request = take_entry_cancel(&mut h);
    h.reply(request, 503, "unavailable");
    assert_eq!(failure(&h).outcome, Some(Outcome::Unknown));
    assert!(
        !h.requests
            .iter()
            .any(|r| r.url.contains("batch-cancel-orders")),
        "never resent: {:?}",
        h.requests
    );
    for id in PRESET_TREE {
        assert!(h.engine.store().lost_order(id).is_some(), "{id}");
    }
}

/// Control: a listed entry's accepted or already-gone cancel ends its listed legs.
#[test]
fn a_listed_entrys_cancel_ends_its_listed_preset_legs() {
    for reply in [ACCEPTED, GONE] {
        let mut h = preset_entry(false);
        cancel(&mut h, 7, "1");
        let request = take_entry_cancel(&mut h);
        h.reply(request, 200, reply);
        assert!(
            h.done.iter().any(|(id, r)| *id == 7 && r.is_ok()),
            "{reply}"
        );
        for id in PRESET_TREE {
            assert_eq!(
                h.engine.store().order(id).map(|o| o.status),
                Some(OrderStatus::Canceled),
                "{reply}: {id}"
            );
        }
    }
}

/// Control: another entry's kept legs are not this cancel's to end.
#[test]
fn a_dropped_entrys_cancel_leaves_another_entrys_kept_legs() {
    let mut h = Harness::classic();
    h.private_message(&PRESET_ENTRY.replace(r#""orderId":"1""#, r#""orderId":"2""#));
    h.engine.store_mut().set_orders(vec![]);
    h.requests.clear();
    cancel(&mut h, 7, "1");
    let request = h.take("/batch-cancel-orders");
    h.reply(request.id, 200, ACCEPTED);
    for id in ["2", "2__stop_loss", "2__take_profit"] {
        assert!(h.engine.store().lost_order(id).is_some(), "{id}");
    }
}
