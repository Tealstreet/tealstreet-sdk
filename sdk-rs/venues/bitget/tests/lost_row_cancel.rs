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

/// Bitget's "does not exist" proves only that the order ended: the kept copy goes, and
/// the cancel answers as its status says, as it does for a listed row (`25204`).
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
            !h.done.iter().any(|(id, _)| *id == 7),
            "held for the status"
        );
        h.answer_gone("1", "canceled", "0");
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

#[test]
fn a_stale_page_nuke_also_cancels_a_row_only_its_ui_saw() {
    let mut source = Harness::classic();
    let visible = source.engine.store().order("1").unwrap().clone();
    source.engine.store_mut().set_orders(vec![]);
    let snapshot = source.engine.snapshot_frame(source.now).to_vec();
    let mut h = page(Some(&snapshot));
    assert!(h.engine.apply_frame(h.now, &[0], false).is_err());
    assert!(h.engine.store().order("1").is_none());
    assert!(h.engine.store().lost_order("1").is_none());
    h.command(Command::CancelSymbolOrders {
        command: 80,
        symbol: "BTCUSDT".into(),
    });
    assert!(h.requests.is_empty());
    assert!(
        h.done
            .iter()
            .any(|(id, result)| *id == 80 && result.is_ok()),
        "done={:?}, failures={:?}",
        h.done,
        h.failures
    );
    let input = serde_json::json!({"op": "cancelVisibleOrder", "command": 81, "order": visible});
    h.command(safe_cex_engine::command::decode_command(&input.to_string()).unwrap());
    let request = h.take("/batch-cancel-orders");
    let body = request.body.as_deref().unwrap();
    assert!(
        body.contains(r#""orderId":"1""#) && body.contains("BTCUSDT"),
        "{body}"
    );
    assert!(
        h.engine.store().order("1").is_none(),
        "cancel copy is not a live row"
    );
}

#[test]
fn visible_cancels_cannot_override_native_identity_or_terminal_evidence() {
    for terminal in [false, true] {
        let mut source = Harness::classic();
        let mut visible = source.engine.store().order("1").unwrap().clone();
        if terminal {
            visible.status = OrderStatus::Canceled;
            source.engine.store_mut().set_orders(vec![visible.clone()]);
            visible.status = OrderStatus::Open;
        } else {
            visible.symbol = "ETHUSDT".into();
        }
        let snapshot = source.engine.snapshot_frame(source.now).to_vec();
        let mut h = page(Some(&snapshot));
        let input =
            serde_json::json!({"op": "cancelVisibleOrder", "command": 82, "order": visible});
        h.command(safe_cex_engine::command::decode_command(&input.to_string()).unwrap());
        assert!(h.requests.is_empty());
        assert_eq!(failure(&h).outcome, Some(Outcome::NotSent));
        assert!(h.engine.store().lost_order("1").is_none());
    }
}

#[test]
fn a_non_page_engine_cannot_import_a_visible_cancel_row() {
    let mut h = Harness::classic();
    let mut visible = h.engine.store().order("1").unwrap().clone();
    visible.id = "other".into();
    h.requests.clear();
    let input = serde_json::json!({"op": "cancelVisibleOrder", "command": 83, "order": visible});
    h.command(safe_cex_engine::command::decode_command(&input.to_string()).unwrap());
    assert!(h.requests.is_empty());
    assert_eq!(failure(&h).outcome, Some(Outcome::NotSent));
    assert!(h.engine.store().lost_order("other").is_none());
}

fn visible_cancel(h: &mut Harness, command: u32, order: &safe_cex_engine::model::Order) {
    let input = serde_json::json!({"op": "cancelVisibleOrder", "command": command, "order": order});
    h.command(safe_cex_engine::command::decode_command(&input.to_string()).unwrap());
}

#[test]
fn another_nuke_preempts_an_unanswered_extra_cancel() {
    let mut source = Harness::classic();
    let visible = source.engine.store().order("1").unwrap().clone();
    source.engine.store_mut().set_orders(vec![]);
    let snapshot = source.engine.snapshot_frame(source.now).to_vec();
    let mut h = page(Some(&snapshot));
    visible_cancel(&mut h, 90, &visible);
    // Two more go out beside it, and the last place under way is kept for a close.
    for (command, id) in [(92, "second"), (93, "third"), (94, "queued")] {
        let mut another = visible.clone();
        another.id = id.into();
        another.client_order_id = Some(id.into());
        visible_cancel(&mut h, command, &another);
    }
    let extra = h.take("/batch-cancel-orders");
    for id in ["second", "third"] {
        let sent = h.take("/batch-cancel-orders");
        assert!(sent.body.unwrap().contains(id));
    }
    assert!(!(h.requests.iter()).any(|r| r.url.contains("/batch-cancel-orders")));
    let mut current = visible.clone();
    current.id = "2".into();
    current.client_order_id = Some("2".into());
    h.engine.store_mut().set_orders(vec![current]);
    h.command(Command::CancelSymbolOrders {
        command: 91,
        symbol: "BTCUSDT".into(),
    });
    let main = h.take("/batch-cancel-orders");
    assert!(main.body.unwrap().contains(r#""orderId":"2""#));
    assert_eq!(
        h.failures
            .iter()
            .map(|error| error.outcome)
            .collect::<Vec<_>>(),
        [
            Some(Outcome::Unknown),
            Some(Outcome::Unknown),
            Some(Outcome::Unknown),
            Some(Outcome::NotSent)
        ]
    );
    assert!(
        h.done
            .iter()
            .any(|(id, result)| *id == 90 && result.is_err())
    );
    h.reply(
        extra.id,
        200,
        r#"{"code":"00000","data":{"successList":[{"orderId":"1"}],"failureList":[]}}"#,
    );
    assert!(
        !h.done.iter().any(|(id, _)| *id == 91),
        "late extra response cannot settle the new nuke"
    );
}

#[test]
fn queued_visible_rows_do_not_evict_each_other_or_real_lost_copies() {
    let mut source = Harness::classic();
    let template = source.engine.store().order("1").unwrap().clone();
    let snapshot = source.engine.snapshot_frame(source.now).to_vec();
    let mut h = page(Some(&snapshot));
    let real = (0..64)
        .map(|i| {
            let mut row = template.clone();
            row.id = format!("real-{i}");
            row
        })
        .collect();
    h.engine.store_mut().set_orders(real);
    h.engine.store_mut().set_orders(vec![]);
    for i in 0..60 {
        let mut order = template.clone();
        order.id = format!("ui-{i}");
        visible_cancel(&mut h, 100 + i, &order);
    }
    assert!(
        h.engine.store().lost_order("real-0").is_some(),
        "real lost copy survives"
    );
    for i in 0..60 {
        assert!(
            h.engine.store().lost_order(&format!("ui-{i}")).is_some(),
            "queued copy {i} survives"
        );
    }
    for i in 0..60 {
        let request = h.take("/batch-cancel-orders");
        let id = format!("ui-{i}");
        assert!(request.body.as_deref().unwrap().contains(&id));
        let reply = serde_json::json!({"code":"00000","data":{"successList":[{"orderId": id}],"failureList":[]}});
        h.reply(request.id, 200, &reply.to_string());
        assert!(
            h.engine.store().lost_order(&id).is_none(),
            "settled copy is freed"
        );
    }
    assert!(h.engine.store().lost_order("real-0").is_some());
}

#[test]
fn a_ui_only_trigger_uses_proven_plan_metadata_and_refuses_to_guess() {
    let mut source = Harness::classic();
    source.private_message(PLAN);
    let visible = source.engine.store().order("target").unwrap().clone();
    source.engine.store_mut().set_orders(vec![]);
    let routed = source.engine.snapshot_frame(source.now).to_vec();
    let mut fresh = Harness::classic();
    fresh.engine.store_mut().set_orders(vec![]);
    let unrouted = fresh.engine.snapshot_frame(fresh.now).to_vec();
    for (frame, has_route) in [(&routed, true), (&unrouted, false)] {
        let mut h = page(Some(frame));
        assert!(h.engine.apply_frame(h.now, &[0], false).is_err());
        h.command(Command::CancelSymbolOrders {
            command: 200,
            symbol: "BTCUSDT".into(),
        });
        assert!(h.requests.is_empty());
        visible_cancel(&mut h, 201, &visible);
        if has_route {
            let request = h.take("/cancel-plan-order");
            let body = request.body.unwrap();
            assert!(
                body.contains("target") && body.contains("pos_loss") && body.contains("BTCUSDT"),
                "{body}"
            );
        } else {
            assert!(
                h.requests.is_empty(),
                "an unproven route must never send a cancel"
            );
            assert_eq!(failure(&h).outcome, Some(Outcome::NotSent));
            assert!(
                h.done
                    .iter()
                    .any(|(id, result)| *id == 200 && result.is_ok()),
                "extra refusal must not fail the nuke"
            );
        }
    }
}

#[test]
fn an_extra_still_cancels_when_a_snapshot_catches_up_after_the_main_nuke() {
    let mut source = Harness::classic();
    let visible = source.engine.store().order("1").unwrap().clone();
    let caught_up = source.engine.snapshot_frame(source.now).to_vec();
    source.engine.store_mut().set_orders(vec![]);
    let before = source.engine.snapshot_frame(source.now).to_vec();
    let mut h = page(Some(&before));
    h.command(Command::CancelSymbolOrders {
        command: 210,
        symbol: "BTCUSDT".into(),
    });
    assert!(h.requests.is_empty());
    h.engine.apply_frame(h.now, &caught_up, true).unwrap();
    assert!(h.engine.store().order("1").is_some());
    visible_cancel(&mut h, 211, &visible);
    let request = h.take("/batch-cancel-orders");
    assert!(
        request
            .body
            .as_deref()
            .unwrap()
            .contains(r#""orderId":"1""#)
    );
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
    if reply == GONE {
        h.answer_gone("1", "canceled", "0");
    }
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

/// TEAL-1262: 25204 covers a fill too, so the order's own status decides.
#[test]
fn a_cancel_that_found_its_order_gone_says_what_the_status_proves() {
    let mut h = Harness::classic();
    h.requests.clear();
    cancel(&mut h, 7, "1");
    let request = take_entry_cancel(&mut h);
    h.reply(request, 200, GONE);
    h.answer_gone("1", "filled", "1");
    let error = failure(&h);
    assert_eq!(error.outcome, Some(Outcome::Rejected));
    assert_eq!(
        error.cause_code,
        Some(safe_cex_engine::error::ErrorCause::OrderGone)
    );
    assert!(
        error.message.contains("already filled (1 of 1)"),
        "{}",
        error.message
    );
    assert!(!h.requests.iter().any(|r| r.url.contains("cancel")));
}

/// A Cancel All that swept in a kept copy cannot say it cancelled one that filled.
#[test]
fn a_symbol_cancel_whose_dropped_row_had_filled_is_unknown() {
    let mut h = listed_beside_dropped();
    h.command(Command::CancelSymbolOrders {
        command: 82,
        symbol: "BTCUSDT".into(),
    });
    let request = h.take("/batch-cancel-orders");
    h.reply(
        request.id,
        200,
        r#"{"code":"00000","data":{"successList":[{"orderId":"1"}],"failureList":[{"orderId":"2","errorCode":"40768","errorMsg":"Order does not exist"}]}}"#,
    );
    h.answer_gone("2", "filled", "1");
    let error = failure(&h);
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert!(
        error.message.contains("already filled"),
        "{}",
        error.message
    );
}

/// Any fill of the entry arms its preset legs, so a named one goes with the entry only on an
/// explicit zero fill. Legs nobody named do not cloud what the entry's own row proves.
#[test]
fn a_named_preset_leg_is_cancelled_only_when_its_entry_never_filled() {
    let named: &[&str] = &["1", "1__stop_loss"];
    for (ids, state, filled, answered) in [
        (named, "canceled", "0", Some(true)),
        (named, "canceled", "0.4", None),
        (named, "canceled", "", None),
        (named, "filled", "2", None),
        (&["1"], "canceled", "0.4", Some(true)),
        (&["1"], "filled", "2", Some(false)),
    ] {
        let case = format!("{ids:?} {state} {filled:?}");
        let mut h = preset_entry(false);
        cancel_ids(&mut h, 7, ids);
        let request = take_entry_cancel(&mut h);
        h.reply(request, 200, GONE);
        h.answer_gone("1", state, filled);
        let done = h.done.iter().find(|(id, _)| *id == 7);
        assert_eq!(done.map(|(_, result)| result.is_ok()), answered, "{case}");
        if answered == Some(false) {
            let cause = failure(&h).cause_code;
            assert_eq!(
                cause,
                Some(safe_cex_engine::error::ErrorCause::OrderGone),
                "{case}"
            );
        }
        if answered.is_none() {
            // Still asking for the leg, until the bound leaves it unknown.
            h.answer_gone("1", state, filled);
            while let Some((timer, at)) = (h.timers.iter().copied())
                .filter(|_| !h.done.iter().any(|(id, _)| *id == 7))
                .min_by(|a, b| a.1.total_cmp(&b.1))
            {
                h.timers.retain(|(held, _)| *held != timer);
                h.now = h.now.max(at);
                h.event(safe_cex_engine::Event::TimerFired { timer });
            }
            assert_eq!(failure(&h).outcome, Some(Outcome::Unknown), "{case}");
        }
    }
}

/// An open row or a failed read proves nothing: unknown at the bound.
#[test]
fn an_unread_status_is_unknown_and_says_to_check_fills() {
    let mut h = Harness::classic();
    h.requests.clear();
    cancel(&mut h, 7, "1");
    let request = take_entry_cancel(&mut h);
    h.reply(request, 200, GONE);
    h.answer_gone("1", "live", "0");
    let until = h.now + 5_000.0;
    while !h.done.iter().any(|(id, _)| *id == 7) {
        if h.requests.iter().any(|r| r.url.contains("/order/detail?")) {
            h.respond("/order/detail?", 503, "unavailable");
            continue;
        }
        let (timer, at) = h
            .timers
            .iter()
            .copied()
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .expect("a bounded wait");
        assert!(at <= until, "the wait is bounded");
        h.timers.retain(|(held, _)| *held != timer);
        h.now = h.now.max(at);
        h.event(safe_cex_engine::Event::TimerFired { timer });
    }
    let error = failure(&h);
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert_eq!(error.cause_code, None);
    assert!(
        error.message.contains("Check your fills"),
        "{}",
        error.message
    );
}

/// Naming the entry and its legs still sends one cancel for the shared native id.
#[test]
fn a_dropped_entry_named_with_its_legs_is_cancelled_once() {
    for reply in [ACCEPTED, GONE] {
        let mut h = preset_entry(true);
        cancel_ids(&mut h, 7, &PRESET_TREE);
        let request = take_entry_cancel(&mut h);
        h.reply(request, 200, reply);
        if reply == GONE {
            // The entry's one row settles both legs.
            h.answer_gone("1", "canceled", "0");
        }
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
        if reply == GONE {
            h.answer_gone("1", "canceled", "0");
        }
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

/// A pin is UI evidence: a later native row of the order supersedes it for good, so
/// a terminal snapshot followed by one that omits the order never revives the pin.
#[test]
fn a_native_terminal_row_retires_a_visible_cancel_pin() {
    let mut source = Harness::classic();
    let visible = source.engine.store().order("1").unwrap().clone();
    source.engine.store_mut().set_orders(vec![]);
    let snapshot = source.engine.snapshot_frame(source.now).to_vec();
    let mut h = page(Some(&snapshot));
    visible_cancel(&mut h, 93, &visible);
    h.take("/batch-cancel-orders");
    assert!(h.engine.store().lost_order("1").is_some(), "pinned");
    let mut canceled = visible.clone();
    canceled.status = OrderStatus::Canceled;
    source.engine.store_mut().set_orders(vec![canceled]);
    let terminal = source.engine.snapshot_frame(source.now).to_vec();
    h.engine.apply_frame(h.now, &terminal, true).unwrap();
    assert!(h.engine.store().lost_order("1").is_none());
    source.engine.store_mut().set_orders(vec![]);
    let empty = source.engine.snapshot_frame(source.now).to_vec();
    h.engine.apply_frame(h.now, &empty, true).unwrap();
    assert!(
        h.engine.store().lost_order("1").is_none(),
        "native terminal evidence wins permanently"
    );
}

#[test]
fn symbol_cancel_includes_routable_dropped_rows_only_for_that_symbol() {
    let mut h = Harness::classic();
    h.private_message(PLAN);
    h.engine.store_mut().set_orders(vec![]);
    h.requests.clear();
    h.command(Command::CancelSymbolOrders {
        command: 71,
        symbol: "ETHUSDT".into(),
    });
    assert!(!h.requests.iter().any(|r| r.url.contains("cancel")));
    h.command(Command::CancelSymbolOrders {
        command: 72,
        symbol: "BTCUSDT".into(),
    });
    let normal = h.take("/batch-cancel-orders");
    assert!(normal.body.unwrap().contains(r#""orderId":"1""#));
    h.reply(normal.id, 200, ACCEPTED);
    let plan = h.take("/cancel-plan-order");
    assert!(plan.body.unwrap().contains("pos_loss"));
}

fn uta() -> Harness {
    let mut h = Harness::private_started();
    h.respond(
        "/account/settings",
        200,
        r#"{"code":"00000","data":{"holdMode":"hedge_mode"}}"#,
    );
    h.respond(
        "/current-position",
        200,
        r#"{"code":"00000","data":{"list":[]}}"#,
    );
    h.respond(
        "/account/assets",
        200,
        r#"{"code":"00000","data":{"accountEquity":"1000","effEquity":"900","unrealisedPnl":"0"}}"#,
    );
    h.respond(
        "/unfilled-orders",
        200,
        r#"{"code":"00000","data":{"list":[]}}"#,
    );
    while h
        .requests
        .iter()
        .any(|r| r.url.contains("/unfilled-strategy-orders"))
    {
        h.respond(
            "/unfilled-strategy-orders",
            200,
            r#"{"code":"00000","data":[]}"#,
        );
    }
    h.login();
    h
}

#[test]
fn uta_dropped_presets_named_with_their_entry_use_one_regular_cancel() {
    let mut h = uta();
    h.private_message(r#"{"arg":{"topic":"order"},"data":[{"category":"usdt-futures","orderId":"1","symbol":"BTCUSDT","qty":"2","price":"90","side":"buy","orderType":"limit","status":"live","stopLoss":"80","takeProfit":"120"}]}"#);
    assert!(h.engine.store().order("1__stop_loss").is_some());
    h.engine.store_mut().set_orders(vec![]);
    h.requests.clear();
    cancel_ids(&mut h, 73, &PRESET_TREE);
    let request = h.take("/api/v3/trade/cancel-order");
    assert!(request.body.unwrap().contains(r#""orderId":"1""#));
    assert!(!h.requests.iter().any(|r| r.url.contains("cancel")));
    h.reply(
        request.id,
        200,
        r#"{"code":"00000","data":{"orderId":"1"}}"#,
    );
    assert!(
        h.done
            .iter()
            .any(|(id, result)| *id == 73 && result.is_ok())
    );
    for id in PRESET_TREE {
        assert!(h.engine.store().lost_order(id).is_none(), "{id}");
    }
}

#[test]
fn uta_dropped_presets_need_their_regular_parent_and_never_cancel_it_alone() {
    for keep_parent in [false, true] {
        let mut h = uta();
        h.private_message(r#"{"arg":{"topic":"order"},"data":[{"category":"usdt-futures","orderId":"1","symbol":"BTCUSDT","qty":"2","price":"90","side":"buy","orderType":"limit","status":"live","stopLoss":"80","takeProfit":"120"}]}"#);
        let parent = h.engine.store().order("1").unwrap().clone();
        h.engine
            .store_mut()
            .set_orders(if keep_parent { vec![parent] } else { vec![] });
        h.requests.clear();
        cancel(&mut h, 74, "1__stop_loss");
        assert!(h.requests.is_empty(), "a leg alone must not end its entry");
        assert_eq!(failure(&h).outcome, Some(Outcome::NotSent));
        if keep_parent {
            cancel_ids(&mut h, 75, &PRESET_TREE);
            h.take("/api/v3/trade/cancel-order");
            assert!(!h.requests.iter().any(|r| r.url.contains("cancel")));
        } else {
            h.engine.store_mut().forget_lost_orders(&["1"]);
            cancel_ids(&mut h, 76, &PRESET_TREE);
            assert!(h.requests.is_empty());
            assert_eq!(failure(&h).outcome, Some(Outcome::NotSent));
        }
    }
}

const ABSENT: &str = r#"{"code":"00000","data":{"successList":[],"failureList":[{"orderId":"ack-only","errorCode":"24056","errorMsg":"not existed"}]}}"#;

/// Classic, with `ack-only` placed and acknowledged; `observed` then lists its live row.
fn acknowledged_placement(observed: bool) -> Harness {
    let mut h = Harness::classic();
    // Isolate the placement from the harness's initial open order.
    h.engine.store_mut().set_orders(vec![]);
    h.engine.store_mut().forget_lost_orders(&["1"]);
    h.command(Command::PlaceOrders {
        command: 1,
        orders: vec![
            serde_json::from_str(
                r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":0.0021,"price":90.04}"#,
            )
            .unwrap(),
        ],
    });
    let placed = h.take("/batch-place-order");
    h.reply(
        placed.id,
        200,
        r#"{"code":"00000","data":{"successList":[{"orderId":"ack-only"}],"failureList":[]}}"#,
    );
    if observed {
        h.private_message(r#"{"arg":{"channel":"orders"},"action":"snapshot","data":[{"orderId":"ack-only","symbol":"BTCUSDT","size":"0.0021","baseVolume":"0","price":"90.04","side":"buy","orderType":"limit","status":"live"}]}"#);
        assert!(h.engine.store().order("ack-only").is_some());
    }
    h.requests.clear();
    h
}

/// TEAL-292 review: a placement the stream listed and a snapshot then dropped is both
/// a kept copy and an acknowledged placement. Its symbol cancel is sent once, and the
/// confirmed cancel completes rather than waiting on a duplicate Bitget calls gone.
#[test]
fn an_observed_then_dropped_placement_is_cancelled_once() {
    let mut h = acknowledged_placement(true);
    h.engine.store_mut().set_orders(vec![]);
    assert!(h.engine.store().lost_order("ack-only").is_some());
    h.command(Command::CancelSymbolOrders {
        command: 2,
        symbol: "BTCUSDT".into(),
    });
    let request = h.take("/batch-cancel-orders");
    assert!(
        request
            .body
            .as_deref()
            .unwrap()
            .contains(r#""orderIdList":[{"orderId":"ack-only"}]"#)
    );
    h.reply(
        request.id,
        200,
        r#"{"code":"00000","data":{"successList":[{"orderId":"ack-only"}],"failureList":[]}}"#,
    );
    assert!(
        !h.requests.iter().any(|r| r.url.contains("cancel")),
        "{:?}",
        h.requests
    );
    assert!(
        h.done.iter().any(|(id, r)| *id == 2 && r.is_ok()),
        "{:?}",
        h.done
    );
    assert!(h.engine.store().lost_order("ack-only").is_none());
    h.command(Command::CancelSymbolOrders {
        command: 3,
        symbol: "BTCUSDT".into(),
    });
    assert!(!h.requests.iter().any(|r| r.url.contains("cancel")));
}

/// Control: a placement the stream never listed has no kept copy, so its symbol
/// cancel's "not existed" is a refusal, as before.
#[test]
fn an_unobserved_placements_not_existed_still_fails_its_symbol_cancel() {
    let mut h = acknowledged_placement(false);
    assert!(h.engine.store().lost_order("ack-only").is_none());
    h.command(Command::CancelSymbolOrders {
        command: 2,
        symbol: "BTCUSDT".into(),
    });
    let request = h.take("/batch-cancel-orders");
    h.reply(request.id, 200, ABSENT);
    assert!(
        h.done.iter().any(|(id, r)| *id == 2 && r.is_err()),
        "{:?}",
        h.done
    );
    assert_eq!(failure(&h).outcome, Some(Outcome::Rejected));
}

/// A kept copy is not proof the order is open: a plan that triggered or was cancelled
/// while the stream was down answers `notExistend`. The symbol cancel the user did
/// not name it in completes, and the copy ends rather than failing every later one.
#[test]
fn a_stale_dropped_plan_ends_quietly_in_a_symbol_cancel() {
    let mut h = Harness::classic();
    h.private_message(PLAN);
    h.engine.store_mut().set_orders(vec![]);
    h.engine.store_mut().forget_lost_orders(&["1"]);
    h.requests.clear();
    h.command(Command::CancelSymbolOrders {
        command: 80,
        symbol: "BTCUSDT".into(),
    });
    let request = h.take("/cancel-plan-order");
    h.reply(
        request.id,
        200,
        r#"{"code":"00000","data":{"successList":[],"failureList":[{"orderId":"target","errorMsg":"notExistend"}]}}"#,
    );
    let read = h.take("/api/v2/mix/order/orders-plan-history?");
    assert!(
        read.url.contains("planType=profit_loss") && read.url.ends_with("orderId=target"),
        "{}",
        read.url
    );
    h.reply(
        read.id,
        200,
        r#"{"code":"00000","data":{"entrustedList":[{"orderId":"target","planType":"pos_loss","planStatus":"cancelled"}],"endId":"target"}}"#,
    );
    assert!(
        h.done.iter().any(|(id, r)| *id == 80 && r.is_ok()),
        "{:?}",
        h.done
    );
    assert!(h.engine.store().lost_order("target").is_none());
    h.command(Command::CancelSymbolOrders {
        command: 81,
        symbol: "BTCUSDT".into(),
    });
    assert!(!h.requests.iter().any(|r| r.url.contains("cancel")));
}

/// Listed `1` with kept copy `2`, which shares its batch cancel.
fn listed_beside_dropped() -> Harness {
    let mut h = Harness::classic();
    let listed = h.engine.store().order("1").unwrap().clone();
    let mut dropped = listed.clone();
    dropped.id = "2".into();
    h.engine
        .store_mut()
        .set_orders(vec![listed.clone(), dropped]);
    h.engine.store_mut().set_orders(vec![listed]);
    assert!(h.engine.store().lost_order("2").is_some());
    h.requests.clear();
    h
}

/// The regular variant: a kept copy's per-order "does not exist" in the listed rows'
/// batch ends that copy, and the accepted listed row completes the symbol cancel.
#[test]
fn a_stale_dropped_row_in_a_listed_batch_ends_quietly() {
    for (code, message) in [
        ("40768", "Order does not exist"),
        ("25204", "Order does not exist"),
        ("24056", "not existed"),
    ] {
        let mut h = listed_beside_dropped();
        h.command(Command::CancelSymbolOrders {
            command: 82,
            symbol: "BTCUSDT".into(),
        });
        let request = h.take("/batch-cancel-orders");
        assert!(
            request
                .body
                .as_deref()
                .unwrap()
                .contains(r#""orderIdList":[{"orderId":"1"},{"orderId":"2"}]"#),
            "{code}"
        );
        let reply = serde_json::json!({"code":"00000","data":{"successList":[{"orderId":"1"}],"failureList":[{"orderId":"2","errorCode":code,"errorMsg":message}]}});
        h.reply(request.id, 200, &reply.to_string());
        h.answer_gone("2", "canceled", "0");
        assert!(
            h.done.iter().any(|(id, r)| *id == 82 && r.is_ok()),
            "{code}: {:?}",
            h.done
        );
        assert!(h.engine.store().lost_order("2").is_none(), "{code}");
        assert_eq!(
            h.engine.store().order("1").map(|o| o.status),
            Some(OrderStatus::Canceled),
            "{code}"
        );
    }
}

/// Control: a listed row's "does not exist" still fails the symbol cancel, and the
/// kept copy beside it is only ended by its own answer.
#[test]
fn a_listed_rows_does_not_exist_still_fails_the_symbol_cancel() {
    let mut h = listed_beside_dropped();
    h.command(Command::CancelSymbolOrders {
        command: 83,
        symbol: "BTCUSDT".into(),
    });
    let request = h.take("/batch-cancel-orders");
    h.reply(
        request.id,
        200,
        r#"{"code":"00000","data":{"successList":[{"orderId":"2"}],"failureList":[{"orderId":"1","errorCode":"40768","errorMsg":"Order does not exist"}]}}"#,
    );
    assert!(
        h.done.iter().any(|(id, r)| *id == 83 && r.is_err()),
        "{:?}",
        h.done
    );
    assert!(h.engine.store().lost_order("2").is_none());
    assert_eq!(
        h.engine.store().order("1").map(|o| o.status),
        Some(OrderStatus::Open)
    );
}

const TRIGGER_LEGS: [&str; 2] = ["trig__stop_loss", "trig__take_profit"];

/// A Classic `normal_plan` trigger with both TP and SL is kept as two legs naming the
/// plan id. No cancel-plan type proves their route, and the regular batch's "does not
/// exist" for a plan id proves nothing: the legs stay unsent and kept, named or swept.
#[test]
fn a_dropped_normal_plan_triggers_legs_stay_unsent_and_kept() {
    let mut h = Harness::classic();
    h.private_message(r#"{"arg":{"channel":"orders-algo"},"data":[{"orderId":"trig","symbol":"BTCUSDT","size":"1","price":"100","triggerPrice":"105","side":"buy","orderType":"limit","planType":"normal_plan","presetStopSurplusPrice":"120","presetStopLossPrice":"80","status":"live"}]}"#);
    let listed = h.engine.store().order("1").unwrap().clone();
    h.engine.store_mut().set_orders(vec![listed]);
    for leg in TRIGGER_LEGS {
        let kept = h.engine.store().lost_order(leg).expect(leg);
        assert_eq!(kept.parent_id.as_deref(), Some("trig"), "{leg}");
    }
    h.requests.clear();
    h.command(Command::CancelSymbolOrders {
        command: 91,
        symbol: "BTCUSDT".into(),
    });
    let request = h.take("/batch-cancel-orders");
    let body = request.body.as_deref().unwrap();
    assert!(
        body.contains(r#""orderIdList":[{"orderId":"1"}]"#),
        "{body}"
    );
    assert!(!h.requests.iter().any(|r| r.url.contains("cancel")));
    h.reply(
        request.id,
        200,
        r#"{"code":"00000","data":{"successList":[{"orderId":"1"}],"failureList":[]}}"#,
    );
    assert!(
        h.done.iter().any(|(id, r)| *id == 91 && r.is_ok()),
        "{:?}",
        h.done
    );
    for leg in TRIGGER_LEGS {
        assert!(h.engine.store().lost_order(leg).is_some(), "{leg}");
    }
    cancel(&mut h, 92, "trig__stop_loss");
    assert!(!h.requests.iter().any(|r| r.url.contains("cancel")));
    assert_eq!(failure(&h).outcome, Some(Outcome::NotSent));
    assert!(h.engine.store().lost_order("trig__stop_loss").is_some());
}

/// UTA: a kept TP/SL leg reaches the strategy endpoint under `uta_tpsl`; one whose plan
/// entry names another type would go to the regular cancel, whose 25204 proves nothing.
#[test]
fn uta_dropped_trigger_legs_need_the_strategy_route() {
    let mut h = uta();
    h.private_message(r#"{"arg":{"topic":"strategy-order"},"data":[{"category":"usdt-futures","orderId":"strat","symbol":"BTCUSDT","qty":"1","side":"sell","posSide":"long","stopLoss":"80","takeProfit":"120","slTriggerBy":"market","tpTriggerBy":"market","slOrderType":"market","tpOrderType":"market","status":"pending"}]}"#);
    h.private_message(r#"{"arg":{"topic":"order"},"data":[{"category":"usdt-futures","orderId":"trig","symbol":"BTCUSDT","qty":"1","price":"100","triggerPrice":"105","side":"buy","orderType":"limit","planType":"normal_plan","stopLoss":"80","takeProfit":"120","status":"live"}]}"#);
    h.engine.store_mut().set_orders(vec![]);
    for leg in ["strat__stop_loss", "strat__take_profit"]
        .into_iter()
        .chain(TRIGGER_LEGS)
    {
        assert!(h.engine.store().lost_order(leg).is_some(), "{leg}");
    }
    h.requests.clear();
    h.command(Command::CancelSymbolOrders {
        command: 93,
        symbol: "BTCUSDT".into(),
    });
    let strategy = h.take("/api/v3/trade/cancel-strategy-order");
    assert!(strategy.body.unwrap().contains(r#""orderId":"strat""#));
    assert!(
        !h.requests
            .iter()
            .any(|r| r.url.contains("/api/v3/trade/cancel-order")),
        "{:?}",
        h.requests
    );
    h.reply(strategy.id, 200, r#"{"code":"00000","data":null}"#);
    let symbol = h.take("/api/v3/trade/cancel-symbol-order");
    h.reply(symbol.id, 200, r#"{"code":"00000","data":{"list":[]}}"#);
    assert!(
        h.done.iter().any(|(id, r)| *id == 93 && r.is_ok()),
        "{:?}",
        h.done
    );
    for leg in TRIGGER_LEGS {
        assert!(h.engine.store().lost_order(leg).is_some(), "{leg}");
    }
}

/// UTA sweeps an unnamed kept regular copy by its own cancel; any top-level "does not
/// exist" ends it, as the symbol cancel alone would have passed. Named, it still fails.
#[test]
fn uta_a_stale_dropped_row_ends_quietly_in_a_symbol_cancel() {
    const ABSENT: &str = r#"{"code":"40768","msg":"Order does not exist"}"#;
    for named in [false, true] {
        let mut h = uta();
        h.private_message(r#"{"arg":{"topic":"order"},"data":[{"category":"usdt-futures","orderId":"2","symbol":"BTCUSDT","qty":"1","price":"90","side":"buy","orderType":"limit","status":"live"}]}"#);
        h.engine.store_mut().set_orders(vec![]);
        h.requests.clear();
        if named {
            cancel(&mut h, 95, "2");
        } else {
            h.command(Command::CancelSymbolOrders {
                command: 95,
                symbol: "BTCUSDT".into(),
            });
        }
        let request = h.take("/api/v3/trade/cancel-order");
        assert!(request.body.unwrap().contains(r#""orderId":"2""#));
        h.reply(request.id, 200, ABSENT);
        if named {
            assert!(
                h.done.iter().any(|(id, r)| *id == 95 && r.is_err()),
                "{:?}",
                h.done
            );
            assert!(h.engine.store().lost_order("2").is_some());
            continue;
        }
        let symbol = h.take("/api/v3/trade/cancel-symbol-order");
        h.reply(symbol.id, 200, r#"{"code":"00000","data":{"list":[]}}"#);
        h.respond(
            "/api/v3/trade/order-info?orderId=2",
            200,
            r#"{"code":"00000","data":{"orderId":"2","qty":"1","cumExecQty":"0","orderStatus":"cancelled"}}"#,
        );
        assert!(
            h.done.iter().any(|(id, r)| *id == 95 && r.is_ok()),
            "{:?}",
            h.done
        );
        assert!(h.engine.store().lost_order("2").is_none());
    }
}
