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

/// Answers the status read of the order a cancel found gone (TEAL-1262).
fn answer_gone(h: &mut Harness, status: &str, filled: &str) {
    let read = h.take(&format!("orderId={ORDER_ID}"));
    assert!(read.url.contains("symbol=ETHUSDT"), "{}", read.url);
    h.reply(
        read.id,
        200,
        &format!(
            r#"{{"retCode":0,"result":{{"list":[{{"category":"linear","symbol":"ETHUSDT","orderId":"{ORDER_ID}","orderStatus":"{status}","orderType":"Limit","side":"Buy","price":"100","qty":"1","cumExecQty":"{filled}","leavesQty":"0"}}]}}}}"#
        ),
    );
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
    answer_gone(&mut h, "Cancelled", "0");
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

#[test]
fn named_cancels_use_loading_aware_refusals_without_sending() {
    for loaded in [false, true] {
        let mut source = ready();
        if !loaded {
            source.engine.store_mut().reset_account();
        }
        let frame = source.engine.snapshot_frame(source.now).to_vec();
        let mut h = page(&[&frame]);
        h.command(Command::CancelOrdersWithSymbols {
            command: 12,
            orders: vec![CancelOrderRef {
                id: "77".into(),
                symbol: "ETHUSDT".into(),
            }],
            own_orders: false,
        });
        let error = failure(&h, 12);
        assert_eq!(error.outcome, Some(Outcome::NotSent));
        let wording = if loaded {
            "isn’t among your open orders"
        } else {
            "Open orders are still loading"
        };
        assert!(error.message.contains(wording), "{error:?}");
        assert_eq!(cancels(&h), 0, "{:?}", h.paths());
    }
}

/// A parseable absence row is not proof of absence when the HTTP result failed.
#[test]
fn a_server_error_batch_keeps_copies_and_never_resends() {
    for status in [200, 500, 503] {
        for code in [110001, 170213] {
            let mut h = ready();
            let first = h.engine.store().order(ORDER_ID).unwrap().clone();
            let mut second = first.clone();
            second.id = "second-order".into();
            h.engine.store_mut().set_orders(vec![first, second]);
            h.engine.store_mut().set_orders(vec![]);
            h.command(Command::CancelOrders {
                command: 13,
                ids: vec![ORDER_ID.into(), "second-order".into()],
            });
            let request = h.take("/v5/order/cancel-batch");
            h.reply(
                request.id,
                status,
                &format!(
                    r#"{{"retCode":0,"retMsg":"OK","result":{{"list":[{{"category":"linear","symbol":"ETHUSDT","orderId":"{ORDER_ID}","orderLinkId":""}},{{"category":"linear","symbol":"ETHUSDT","orderId":"second-order","orderLinkId":""}}]}},"retExtInfo":{{"list":[{{"code":{code},"msg":"Order does not exist"}},{{"code":0,"msg":"OK"}}]}},"time":1}}"#
                ),
            );
            let unproven = status >= 500;
            if unproven {
                assert_eq!(failure(&h, 13).outcome, Some(Outcome::Unknown));
                assert!(h.result(13).unwrap().is_err());
            }
            for id in [ORDER_ID, "second-order", STOP_LOSS, TAKE_PROFIT] {
                assert_eq!(
                    h.engine.store().lost_order(id).is_some(),
                    unproven,
                    "status={status}, code={code}, id={id}"
                );
            }
            h.advance(10_000.0);
            assert_eq!(cancels(&h), 0, "never resent: {:?}", h.paths());
            if unproven {
                // A later explicit user cancel can still route from the retained copy.
                cancel(&mut h, 14, ORDER_ID);
                let next = h.take("/v5/order/cancel");
                assert!(body(&next).contains(ORDER_ID));
                assert!(body(&next).contains("ETHUSDT"));
            }
        }
    }
}

const STOP_LOSS: &str = "fd4300ae-7847-404e-b947-b46980a4d140__stop_loss";
const TAKE_PROFIT: &str = "fd4300ae-7847-404e-b947-b46980a4d140__take_profit";
const TREE: [&str; 3] = [ORDER_ID, STOP_LOSS, TAKE_PROFIT];
const BATCH_ACCEPTED: &str = r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"category":"linear","symbol":"ETHUSDT","orderId":"fd4300ae-7847-404e-b947-b46980a4d140","orderLinkId":""}]},"retExtInfo":{"list":[{"code":0,"msg":"OK"}]},"time":1}"#;
const BATCH_GONE: &str = r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"category":"linear","symbol":"ETHUSDT","orderId":"","orderLinkId":""}]},"retExtInfo":{"list":[{"code":110001,"msg":"order not exists or too late to cancel"}]},"time":1}"#;
const SINGLE_ACCEPTED: &str = r#"{"retCode":0,"retMsg":"OK","result":{"orderId":"fd4300ae-7847-404e-b947-b46980a4d140","orderLinkId":""},"retExtInfo":{},"time":1}"#;
const SINGLE_GONE: &str = r#"{"retCode":110001,"retMsg":"order not exists or too late to cancel","result":{},"retExtInfo":{},"time":1}"#;

fn assert_kept(h: &Harness, ids: &[&str], kept: bool, context: &str) {
    for id in ids {
        assert_eq!(
            h.engine.store().lost_order(id).is_some(),
            kept,
            "{context}: {id}"
        );
    }
}

/// The one cancel sent for the entry: its attached legs end with it, never by a
/// second cancel or a leg-clearing amend.
fn take_entry_cancel(h: &mut Harness, path: &str) -> safe_cex_engine::RequestId {
    let request = h.take(path);
    assert_eq!(
        body(&request).matches(ORDER_ID).count(),
        1,
        "{}",
        body(&request)
    );
    assert!(!body(&request).contains("__"), "{}", body(&request));
    assert!(
        !h.requests
            .iter()
            .any(|r| r.url.contains("/v5/order/cancel") || r.url.contains("/v5/order/amend")),
        "{:?}",
        h.paths()
    );
    request.id
}

/// HyroTrader cancels one order per request (`/v5/order/cancel`), unlike linear's batch.
fn hyro_dropped() -> Harness {
    let mut h = Harness::started(Options {
        variant: safe_cex_venue_bybit::Variant::Hyrotrader,
        key: Some("key".into()),
        secret: Some("secret".into()),
        endpoints: Some(safe_cex_venue_bybit::Endpoints {
            rest: "https://hyro.example".into(),
            public_ws: "wss://hyro.example/v5/public/linear".into(),
            private_ws: "wss://hyro.example/v5/private".into(),
        }),
        ..Options::default()
    });
    for (path, reply) in [
        ("/v5/account/info", support::ACCOUNT_INFO),
        ("/v5/account/fee-rate", EMPTY_LIST),
        ("status=PreLaunch", EMPTY_LIST),
    ] {
        if h.has_request(path) {
            h.respond(path, 200, reply);
        }
    }
    h.respond("/v5/market/instruments-info", 200, support::INSTRUMENTS);
    h.respond("/v5/market/tickers", 200, support::TICKERS);
    let public: Vec<_> = h
        .sockets
        .iter()
        .filter(|(_, url)| url.contains("/v5/public"))
        .map(|(socket, _)| *socket)
        .collect();
    for socket in public {
        h.event(Event::WsOpened { socket });
    }
    let socket = h.socket("/v5/private").unwrap();
    h.event(Event::WsOpened { socket });
    for op in ["auth", "subscribe"] {
        let frame = h
            .sent_on("/v5/private")
            .into_iter()
            .rev()
            .find(|m| m.contains(&format!("\"op\":\"{op}\"")))
            .unwrap();
        let req_id = serde_json::from_str::<serde_json::Value>(&frame).unwrap()["req_id"]
            .as_str()
            .unwrap()
            .to_owned();
        h.message(
            "/v5/private",
            &format!(r#"{{"op":"{op}","success":true,"req_id":"{req_id}"}}"#),
        );
    }
    let listing = OPEN_ORDERS.replace(
        "page_args%3Dfd4300ae-7847-404e-b947-b46980a4d140%26symbol%3D6%26",
        "",
    );
    while h.has_request("/v5/order/realtime") {
        h.respond("/v5/order/realtime", 200, &listing);
    }
    h.respond("/v5/position/list", 200, EMPTY_LIST);
    h.respond("/v5/account/wallet-balance", 200, WALLET);
    assert_eq!(
        h.engine.store().order(STOP_LOSS).map(|o| o.status),
        Some(OrderStatus::Open)
    );
    h.engine.store_mut().set_orders(vec![]);
    assert_kept(&h, &TREE, true, "dropped");
    h.requests.clear();
    h
}

/// TEAL-289 audit: Bybit cancels an entry's attached TP/SL with it. An accepted or
/// already-gone (`110001`) cancel of a dropped entry ends its kept leg copies too.
#[test]
fn an_accepted_batch_cancel_of_a_dropped_entry_ends_its_kept_legs() {
    let mut h = dropped();
    assert_kept(&h, &TREE, true, "dropped");
    cancel(&mut h, 7, ORDER_ID);
    let request = take_entry_cancel(&mut h, "/v5/order/cancel-batch");
    h.reply(request, 200, BATCH_ACCEPTED);
    assert_eq!(h.result(7), Some(&Ok("[]".to_owned())));
    assert_kept(&h, &TREE, false, "accepted");
}

#[test]
fn an_already_gone_batch_cancel_of_a_dropped_entry_ends_its_kept_legs() {
    let mut h = dropped();
    cancel(&mut h, 7, ORDER_ID);
    let request = take_entry_cancel(&mut h, "/v5/order/cancel-batch");
    h.reply(request, 200, BATCH_GONE);
    answer_gone(&mut h, "Cancelled", "0");
    assert_eq!(h.result(7), Some(&Ok("[]".to_owned())));
    assert_kept(&h, &TREE, false, "110001");
}

#[test]
fn an_accepted_single_cancel_of_a_dropped_entry_ends_its_kept_legs() {
    let mut h = hyro_dropped();
    cancel(&mut h, 7, ORDER_ID);
    let request = take_entry_cancel(&mut h, "/v5/order/cancel");
    h.reply(request, 200, SINGLE_ACCEPTED);
    assert!(h.result(7).is_some_and(Result::is_ok), "{:?}", h.result(7));
    assert_kept(&h, &TREE, false, "accepted");
}

#[test]
fn an_already_gone_single_cancel_of_a_dropped_entry_ends_its_kept_legs() {
    let mut h = hyro_dropped();
    cancel(&mut h, 7, ORDER_ID);
    let request = take_entry_cancel(&mut h, "/v5/order/cancel");
    h.reply(request, 200, SINGLE_GONE);
    answer_gone(&mut h, "Cancelled", "0");
    assert!(h.result(7).is_some_and(Result::is_ok), "{:?}", h.result(7));
    assert_kept(&h, &TREE, false, "110001");
}

/// Naming the entry with its legs still sends one cancel: the legs end with it.
#[test]
fn a_dropped_entry_named_with_its_legs_is_cancelled_once() {
    for reply in [BATCH_ACCEPTED, BATCH_GONE] {
        let mut h = dropped();
        h.command(Command::CancelOrders {
            command: 7,
            ids: TREE.iter().map(|id| (*id).into()).collect(),
        });
        let request = take_entry_cancel(&mut h, "/v5/order/cancel-batch");
        h.reply(request, 200, reply);
        if reply == BATCH_GONE {
            // Each leg it named ends by the entry's own fill (TEAL-1354).
            for _ in TREE {
                answer_gone(&mut h, "Cancelled", "0");
            }
        }
        assert_eq!(h.result(7), Some(&Ok("[]".to_owned())), "{reply}");
        assert_kept(&h, &TREE, false, reply);
    }
}

/// An Unknown cancel of a dropped entry proves nothing: its legs keep their copies.
#[test]
fn an_unknown_cancel_of_a_dropped_entry_keeps_its_legs() {
    let mut h = dropped();
    cancel(&mut h, 7, ORDER_ID);
    let request = take_entry_cancel(&mut h, "/v5/order/cancel-batch");
    h.event(Event::HttpFailed {
        request,
        error: "connection reset",
    });
    assert_eq!(failure(&h, 7).outcome, Some(Outcome::Unknown));
    h.advance(10_000.0);
    assert_eq!(cancels(&h), 0, "never resent: {:?}", h.paths());
    assert_kept(&h, &TREE, true, "unknown");
}

/// Control: an accepted cancel of a listed entry ends its listed legs; `110001`
/// claims no cancellation (it may be a fill), so every listed row awaits the read.
#[test]
fn a_listed_entrys_cancel_keeps_its_listed_behaviour() {
    for (reply, status) in [
        (BATCH_ACCEPTED, OrderStatus::Canceled),
        (BATCH_GONE, OrderStatus::Open),
    ] {
        let mut h = ready();
        cancel(&mut h, 7, ORDER_ID);
        let request = take_entry_cancel(&mut h, "/v5/order/cancel-batch");
        h.reply(request, 200, reply);
        if reply == BATCH_GONE {
            answer_gone(&mut h, "Cancelled", "0");
        }
        assert_eq!(h.result(7), Some(&Ok("[]".to_owned())), "{reply}");
        for id in TREE {
            assert_eq!(
                h.engine.store().order(id).map(|o| o.status),
                Some(status),
                "{reply}: {id}"
            );
        }
    }
}

/// TEAL-1262: Bybit's absent-order code covers a fill too, so its own status decides.
#[test]
fn a_cancel_that_found_its_order_gone_says_what_the_status_proves() {
    for (status, filled, outcome, said) in [
        ("Filled", "1", Outcome::Rejected, "already filled (1 of 1)"),
        ("Triggered", "0", Outcome::Unknown, "already triggered"),
    ] {
        for (mut h, path, reply) in [
            (ready(), "/v5/order/cancel-batch", BATCH_GONE),
            (hyro_dropped(), "/v5/order/cancel", SINGLE_GONE),
        ] {
            cancel(&mut h, 7, ORDER_ID);
            let request = take_entry_cancel(&mut h, path);
            h.reply(request, 200, reply);
            assert!(h.result(7).is_none(), "held until the status");
            answer_gone(&mut h, status, filled);
            let error = failure(&h, 7);
            assert_eq!(error.outcome, Some(outcome), "{status}");
            assert!(error.message.contains(said), "{}", error.message);
            assert_eq!(
                error.cause_code == Some(safe_cex_engine::error::ErrorCause::OrderGone),
                status == "Filled"
            );
        }
    }
}

/// A partly filled order cancelled earlier still reads cancelled, as any cancel does.
#[test]
fn a_part_filled_order_already_cancelled_resolves_quietly() {
    let mut h = ready();
    cancel(&mut h, 7, ORDER_ID);
    let request = take_entry_cancel(&mut h, "/v5/order/cancel-batch");
    h.reply(request, 200, BATCH_GONE);
    answer_gone(&mut h, "PartiallyFilledCanceled", "0.4");
    assert_eq!(h.result(7), Some(&Ok("[]".to_owned())));
}

/// An open or missing row, or a failed read, proves nothing: unknown at the bound.
#[test]
fn an_unread_status_is_unknown_and_says_to_check_fills() {
    let mut h = ready();
    cancel(&mut h, 7, ORDER_ID);
    let request = take_entry_cancel(&mut h, "/v5/order/cancel-batch");
    h.reply(request, 200, BATCH_GONE);
    answer_gone(&mut h, "New", "0");
    h.advance(450.0);
    let read = h.take(&format!("orderId={ORDER_ID}"));
    h.reply(read.id, 200, r#"{"retCode":0,"result":{"list":[]}}"#);
    assert!(h.result(7).is_none());
    h.advance(5_000.0);
    let error = failure(&h, 7);
    assert_eq!(error.outcome, Some(Outcome::Unknown));
    assert_eq!(error.cause_code, None);
    assert!(
        error.message.contains("Check your fills"),
        "{}",
        error.message
    );
    assert_eq!(cancels(&h), 0, "never resent: {:?}", h.paths());
}
