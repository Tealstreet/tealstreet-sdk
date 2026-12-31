//! A chase order the store holds no row for (AGT-392): a snapshot dropped it, or
//! it filled before its placement answer. Its cancel goes in a form the venue
//! plans, and only a row seen finishing counts as gone.
use super::*;
use safe_cex_chaser::ANSWER_BOUND_MS;

/// The venue's refusals for an id its store lacks: a by-id cancel is refused
/// whole before sending (Binance, Bybit, Hyperliquid, OKX), and the
/// symbol-routed form goes unanswered (OKX) or is refused (Paradex; elsewhere,
/// an id the engine cannot resolve).
fn venue_refuses_unlisted(port: &Rc<FakePort>, drops_symbol_route: bool) {
    let weak = Rc::downgrade(port);
    let mut inner = std::mem::replace(
        &mut *port.responder.borrow_mut(),
        Box::new(|_| Ok("[]".into())),
    );
    *port.responder.borrow_mut() = Box::new(move |command| {
        let port = weak.upgrade().unwrap();
        match command {
            Command::CancelOrders { ids, .. } => {
                let missing = ids
                    .iter()
                    .find(|id| port.store.borrow().order(id).is_none())
                    .cloned();
                match missing {
                    Some(id) => Err(VenueError::new(format!(
                        "Order {id} not found; cancellation requires its symbol"
                    ))
                    .kind(ErrorKind::InvalidInput)
                    .outcome(Outcome::NotSent)),
                    None => inner(command),
                }
            }
            Command::CancelOrdersWithSymbols { .. } => {
                Err(VenueError::new("Cancellation with symbols is unsupported")
                    .kind(ErrorKind::Unsupported)
                    .outcome(Outcome::NotSent))
            }
            other => inner(other),
        }
    });
    if drops_symbol_route {
        *port.unanswered.borrow_mut() = Some(Box::new(|command| {
            matches!(command, Command::CancelOrdersWithSymbols { .. })
        }));
    }
}

fn symbol_routed(port: &FakePort) -> bool {
    port.commands
        .borrow()
        .iter()
        .any(|command| matches!(command, Command::CancelOrdersWithSymbols { .. }))
}

fn by_id(port: &FakePort, id: &str) -> bool {
    port.commands.borrow().iter().any(
        |command| matches!(command, Command::CancelOrders { ids, .. } if ids == &[id.to_string()]),
    )
}

fn told_open(port: &FakePort, id: &str) -> bool {
    port.errors().iter().any(|error| {
        error.contains(&format!(
            "couldn’t confirm cancellation of BTCUSDT order {id}"
        )) && error.contains("Cancel it from your open orders.")
    })
}

#[tokio::test(start_paused = true)]
async fn a_lost_row_goes_by_id_where_the_venue_plans_no_symbol_route_and_its_refusal_is_told() {
    local(async {
        // Paradex refuses the symbol form; OKX never answers it.
        for (venue, drops_symbol_route) in [("okx", true), ("okxeu", true), ("paradex", false)] {
            let port = FakePort::new(venue);
            port.without_symbol_cancel();
            port.accept_placements();
            venue_refuses_unlisted(&port, drops_symbol_route);
            let (factory, cx) = start(&port, BUY_ONE);
            settle(1100).await;
            port.store.borrow_mut().orders.clear();
            stop(&factory, &cx);
            settle(100).await;
            assert!(
                !symbol_routed(&port),
                "{venue}: {:?}",
                port.commands.borrow()
            );
            assert!(by_id(&port, "o1"), "{venue}: {:?}", port.commands.borrow());
            assert!(told_open(&port, "o1"), "{venue}: {:?}", port.errors());
            assert_eq!(completions(&port), 1, "{venue}");
            assert_eq!(cancels_seen(&port), 1, "{venue}: nothing is resent");
            assert!(factory.book().active_chasers().is_empty(), "{venue}");
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_lost_row_goes_by_symbol_only_on_venues_that_plan_it() {
    local(async {
        for venue in [
            "bybit",
            "bybitdemo",
            "bybitinverse",
            "bybitspot",
            "hyrotrader",
            "hyperliquid",
            "hyperliquidspot",
            "bitget",
            "bitgetinverse",
            "bitgetusdc",
            "txflow",
            "krakenspot",
            "polymarket",
            "binance",
            "binanceinverse",
            "binanceoptions",
            "binancepm",
            "binancespot",
            "grvt",
            "phemex",
        ] {
            let port = FakePort::new(venue);
            port.without_symbol_cancel();
            port.accept_placements();
            let (factory, cx) = start(&port, BUY_ONE);
            settle(1100).await;
            port.store.borrow_mut().orders.clear();
            stop(&factory, &cx);
            settle(100).await;
            let commands = port.commands.borrow();
            assert!(
                commands.iter().any(|command| matches!(
                    command,
                    // `own_orders`: the chaser's own order proves its symbol (TEAL-23).
                    Command::CancelOrdersWithSymbols { orders, own_orders: true, .. }
                        if orders.len() == 1 && orders[0].id == "o1" && orders[0].symbol == "BTCUSDT"
                )),
                "{venue}: {commands:?}"
            );
            assert!(
                !commands
                    .iter()
                    .any(|command| matches!(command, Command::CancelOrders { .. })),
                "{venue}: {commands:?}"
            );
        }
    })
    .await;
}

/// The engine's own refusal of an id it holds no row for proves nothing about the order.
#[tokio::test(start_paused = true)]
async fn an_engine_refusal_of_a_lost_row_is_told_not_taken_as_gone() {
    local(async {
        for refusal in [
            "Order not found: o1",
            "Order not found",
            "Order not found; cancellation requires a reconciled order",
        ] {
            let port = FakePort::new("kucoin");
            port.without_symbol_cancel();
            port.accept_placements();
            cancels_fail_until(
                &port,
                VenueError::new(refusal)
                    .kind(ErrorKind::InvalidInput)
                    .outcome(Outcome::NotSent),
            );
            let (factory, cx) = start(&port, BUY_ONE);
            settle(1100).await;
            port.store.borrow_mut().orders.clear();
            stop(&factory, &cx);
            settle(100).await;
            assert!(told_open(&port, "o1"), "{refusal}: {:?}", port.errors());
            assert_eq!(completions(&port), 1);
        }
    })
    .await;
}

/// The order fills while the requote's cancel waits, then a snapshot drops its
/// row before the refusal arrives: it was seen finishing, so nothing is told.
#[tokio::test(start_paused = true)]
async fn an_order_seen_filling_while_its_cancel_waits_stays_quiet_once_its_row_is_dropped() {
    local(async {
        let port = FakePort::new("okx");
        port.without_symbol_cancel();
        accept_with_fills(&port, Ok(r#"[{"orderId":"o1","qty":1}]"#));
        let (factory, _cx) = start(&port, BUY_ONE);
        settle(1100).await;
        port.refuse_cancels();
        port.cancel_answer_ms.set(500);
        port.set_ticker(101.0, 101.5);
        settle(100).await;
        assert_eq!(port.cancels(), ["o1"]);
        port.update_order("o1", |order| {
            order.status = OrderStatus::Closed;
            order.filled = order.amount;
            order.remaining = 0.0;
        });
        settle(10).await;
        port.remove_orders();
        settle(2_000).await;
        assert!(port.errors().is_empty(), "{:?}", port.errors());
        assert_eq!(
            port.cancels(),
            ["o1"],
            "a finished order is not cancelled again"
        );
        assert_eq!(port.placements().len(), 1, "no replacement");
        assert_eq!(completions(&port), 1);
        assert!(factory.book().active_chasers().is_empty());
    })
    .await;
}

/// A requote's replacement fills before its placement answer: the fill frame
/// names an id the chase does not know yet, and a snapshot then drops the row.
#[tokio::test(start_paused = true)]
async fn a_replacement_closed_before_its_placement_answer_is_known_finished() {
    local(async {
        let port = FakePort::new("okx");
        port.without_symbol_cancel();
        accept_with_fills(&port, Ok(r#"[{"orderId":"o2","qty":1}]"#));
        venue_refuses_unlisted(&port, true);
        let (factory, _cx) = start(&port, BUY_ONE);
        settle(1100).await;
        port.place_answer_ms.set(500);
        port.set_ticker(101.0, 101.5);
        settle(100).await;
        assert_eq!(port.placements().len(), 2);
        port.update_order("o2", |order| {
            order.status = OrderStatus::Closed;
            order.filled = order.amount;
            order.remaining = 0.0;
        });
        settle(450).await;
        port.remove_orders();
        settle(10).await;
        // o2's whole fill, seen with its placement answer, completes the chase (#3866).
        assert!(factory.book().active_chasers().is_empty());
        settle(2_000).await;
        assert!(port.errors().is_empty(), "{:?}", port.errors());
        assert_eq!(port.cancels(), ["o1"], "o2 finished: no cancel");
        assert_eq!(completions(&port), 1);
    })
    .await;
}

/// Review A @6039a96d: a replacement cancelled part-filled before its placement
/// answer, its row then dropped, leaves the chase running: the stop must not cancel it.
#[tokio::test(start_paused = true)]
async fn review_a_a_replacement_cancelled_before_its_answer_is_not_cancelled_by_the_stop() {
    local(async {
        let port = FakePort::new("okx");
        port.without_symbol_cancel();
        accept_with_fills(&port, Ok(r#"[{"orderId":"o2","qty":0.4}]"#));
        venue_refuses_unlisted(&port, true);
        let (factory, cx) = start(&port, BUY_ONE);
        settle(1100).await;
        port.place_answer_ms.set(500);
        port.set_ticker(101.0, 101.5);
        settle(100).await;
        assert_eq!(port.placements().len(), 2);
        port.update_order("o2", |order| {
            order.status = OrderStatus::Canceled;
            order.filled = 0.4;
            order.remaining = 0.0;
        });
        settle(450).await;
        port.remove_orders();
        settle(10).await;
        assert_eq!(
            factory.book().active_chasers().len(),
            1,
            "0.6 left: still chasing"
        );
        stop(&factory, &cx);
        settle(2_000).await;
        assert!(port.errors().is_empty(), "{:?}", port.errors());
        assert!(
            !port.cancels().iter().any(|id| id == "o2"),
            "{:?}",
            port.cancels()
        );
        assert_eq!(completions(&port), 1);
    })
    .await;
}

/// Review B @6039a96d: a split part Canceled with a 0.2 fill at its placement answer,
/// then dropped, is known finished: the requote cancels only o1 and places 0.8.
#[tokio::test(start_paused = true)]
async fn review_b_partly_filled_part_closed_before_its_answer_is_left_alone() {
    local(async {
        let port = FakePort::new("okx");
        port.without_symbol_cancel();
        accept_with_fills(&port, Ok(r#"[{"orderId":"o2","qty":0.2}]"#));
        let weak = Rc::downgrade(&port);
        let mut inner = std::mem::replace(
            &mut *port.responder.borrow_mut(),
            Box::new(|_| Ok("[]".into())),
        );
        let placed = Cell::new(false);
        *port.responder.borrow_mut() = Box::new(move |command| match command {
            Command::PlaceOrders { orders, .. } if !placed.replace(true) => {
                let port = weak.upgrade().unwrap();
                let price = orders[0].price.unwrap();
                let mut store = port.store.borrow_mut();
                store
                    .orders
                    .push(order("o1", price, 0.5, 0.0, OrderStatus::Open));
                store
                    .orders
                    .push(order("o2", price, 0.5, 0.2, OrderStatus::Canceled));
                Ok(r#"["o1","o2"]"#.into())
            }
            other => inner(other),
        });
        venue_refuses_unlisted(&port, true);
        let (factory, _cx) = start(&port, BUY_ONE);
        settle(1100).await;
        {
            let mut store = port.store.borrow_mut();
            store.orders.retain(|order| order.id != "o2");
            store.update_ids.orders += 1;
        }
        port.publish(Change {
            orders: true,
            ..Change::default()
        });
        settle(10).await;
        port.set_ticker(101.0, 101.5);
        settle(2_000).await;
        assert!(port.errors().is_empty(), "{:?}", port.errors());
        assert_eq!(port.cancels(), ["o1"], "o2 finished: no cancel");
        let placed = port.placements();
        assert!(placed.len() >= 2, "{placed:?}");
        let total: f64 = placed[1..].iter().map(|(_, amount)| amount).sum();
        assert!((total - 0.8).abs() < 1e-9, "replacement {placed:?}");
        assert_eq!(factory.book().active_chasers().len(), 1);
    })
    .await;
}

/// Disposal and a nuke try each cancel once, within the answer bound.
#[tokio::test(start_paused = true)]
async fn shutdown_and_nuke_bound_a_cancel_that_never_answers_and_name_the_order() {
    local(async {
        for nuke in [true, false] {
            let port = FakePort::new("bybit");
            port.accept_placements();
            let (factory, _cx) = start(&port, BUY_ONE);
            settle(1100).await;
            *port.unanswered.borrow_mut() = Some(Box::new(is_cancel));
            let book = factory.book();
            let settled =
                tokio::time::timeout(Duration::from_millis(ANSWER_BOUND_MS + 1_000), async {
                    if nuke {
                        book.stop_for_nuke("nuked").await;
                    } else {
                        book.shutdown("disposed").await;
                    }
                })
                .await;
            assert!(settled.is_ok(), "nuke {nuke}: the cancel wait is bounded");
            assert!(told_open(&port, "o1"), "nuke {nuke}: {:?}", port.errors());
            assert_eq!(cancels_seen(&port), 1, "nuke {nuke}: nothing is resent");
            assert_eq!(completions(&port), 1, "nuke {nuke}");
        }
    })
    .await;
}

/// A stop's cancel is retried through an outage; meanwhile the order fills and a
/// snapshot drops its row before the next attempt. It is not cancelled again,
/// and its fills say how it ended.
#[tokio::test(start_paused = true)]
async fn an_order_that_fills_and_drops_its_row_between_cancel_retries_says_filled() {
    local(async {
        let port = FakePort::new("bybit");
        accept_with_fills(&port, Ok(r#"[{"orderId":"o1","qty":1}]"#));
        let (factory, cx) = start(&port, BUY_ONE);
        settle(1100).await;
        cancels_fail_until(&port, transport_down());
        stop(&factory, &cx);
        settle(100).await;
        assert_eq!(cancels_seen(&port), 1);
        port.update_order("o1", |order| {
            order.status = OrderStatus::Closed;
            order.filled = order.amount;
            order.remaining = 0.0;
        });
        settle(10).await;
        port.remove_orders();
        settle(2_000).await;
        assert_eq!(
            cancels_seen(&port),
            1,
            "a finished order is not cancelled again"
        );
        let warnings = warnings(&port);
        assert!(
            warnings
                .last()
                .is_some_and(|warning| warning.contains("o1 filled 1 before its cancel")),
            "{warnings:?}"
        );
        assert!(port.errors().is_empty(), "{:?}", port.errors());
        assert_eq!(completions(&port), 1);
    })
    .await;
}

/// One placement lands as two parts; a snapshot then drops the second part's row.
fn place_split(port: &Rc<FakePort>) {
    let weak = Rc::downgrade(port);
    let mut inner = std::mem::replace(
        &mut *port.responder.borrow_mut(),
        Box::new(|_| Ok("[]".into())),
    );
    let placed = Cell::new(false);
    *port.responder.borrow_mut() = Box::new(move |command| match command {
        Command::PlaceOrders { orders, .. } if !placed.replace(true) => {
            let port = weak.upgrade().unwrap();
            let price = orders[0].price.unwrap();
            let mut store = port.store.borrow_mut();
            store
                .orders
                .push(order("o1", price, 0.5, 0.0, OrderStatus::Open));
            store
                .orders
                .push(order("o2", price, 0.5, 0.0, OrderStatus::Open));
            Ok(r#"["o1","o2"]"#.into())
        }
        other => inner(other),
    });
}

#[tokio::test(start_paused = true)]
async fn a_phemex_split_refusal_is_kept_while_the_other_cancel_is_pending() {
    local(async {
        for shutdown in [false, true] {
            let port = FakePort::new("phemex");
            port.accept_placements();
            place_split(&port);
            let weak = Rc::downgrade(&port);
            let mut original = std::mem::replace(
                &mut *port.responder.borrow_mut(),
                Box::new(|_| Ok("[]".into())),
            );
            let mut attempted = std::collections::HashSet::new();
            *port.responder.borrow_mut() = Box::new(move |command| {
                let id = match command {
                    Command::CancelOrders { ids, .. } => &ids[0],
                    Command::CancelOrdersWithSymbols { orders, .. } => &orders[0].id,
                    _ => return original(command),
                };
                if !attempted.insert(id.clone()) {
                    return original(command);
                }
                // The listed leg answers immediately. The lost leg holds its reply.
                weak.upgrade().unwrap().cancel_answer_ms.set(5_000);
                Err(VenueError::new("Phemex trading is busy")
                    .kind(ErrorKind::RateLimited)
                    .outcome(Outcome::NotSent)
                    .cause_code(ErrorCause::PhemexTradingCapacity))
            });
            let (factory, cx) = start(&port, BUY_ONE);
            let id = factory.book().active_chasers()[0].id.clone();
            settle(1100).await;
            port.store
                .borrow_mut()
                .orders
                .retain(|order| order.id != "o2");
            port.set_ticker(101.0, 101.5);
            settle(100).await;
            assert_eq!(port.cancels(), ["o1", "o2"]);
            assert!(factory.book().progress(&id).unwrap().order_may_be_open);
            assert!(warnings(&port).iter().any(|warning| warning.contains("o1")
                && warning.contains("Cancel it from your open orders")));

            let teardown = if shutdown {
                let book = factory.book().clone();
                Some(tokio::task::spawn_local(async move {
                    book.shutdown("Account stopped").await
                }))
            } else {
                stop(&factory, &cx);
                None
            };
            settle(100).await;
            assert_eq!(port.cancels(), ["o1", "o2"], "shutdown={shutdown}");
            settle(10_000).await;
            if let Some(teardown) = teardown {
                teardown.await.unwrap();
            }
            assert_eq!(port.cancels(), ["o1", "o2"], "shutdown={shutdown}");
            assert_eq!(port.placements().len(), 1);
            assert_eq!(completions(&port), 1);
            assert!(factory.book().progress(&id).unwrap().order_may_be_open);
            for order in ["o1", "o2"] {
                assert!(warnings(&port).iter().any(|warning| warning.contains(order)
                    && warning.contains("Cancel it from your open orders")));
            }
        }
    })
    .await;
}

/// The requote cancels the lost part on its own, by id on OKX. Its refusal stops the
/// chase before any replacement, while the listed part's cancel stands.
#[tokio::test(start_paused = true)]
async fn a_requote_cancels_a_split_orders_lost_part_on_its_own_and_keeps_its_refusal() {
    local(async {
        let port = FakePort::new("okx");
        port.without_symbol_cancel();
        port.accept_placements();
        place_split(&port);
        venue_refuses_unlisted(&port, true);
        let (factory, _cx) = start(&port, BUY_ONE);
        settle(1100).await;
        port.store
            .borrow_mut()
            .orders
            .retain(|order| order.id != "o2");
        port.set_ticker(101.0, 101.5);
        settle(2_000).await;
        assert!(by_id(&port, "o1"), "{:?}", port.commands.borrow());
        assert!(by_id(&port, "o2"), "{:?}", port.commands.borrow());
        assert!(!symbol_routed(&port), "{:?}", port.commands.borrow());
        assert_eq!(
            port.placements().len(),
            1,
            "no replacement around a resting part"
        );
        assert!(told_open(&port, "o2"), "{:?}", port.errors());
        assert!(!told_open(&port, "o1"), "{:?}", port.errors());
        assert_eq!(completions(&port), 1);
        assert!(factory.book().active_chasers().is_empty());
    })
    .await;
}

fn live_subscriptions(port: &FakePort) -> usize {
    port.subscribers
        .borrow()
        .iter()
        .filter(|subscriber| !subscriber.is_closed())
        .count()
}

/// Its row closes and is dropped while the completion reads the venue's fills:
/// the refused cancel is not told, and every watch closes with the completion.
#[tokio::test(start_paused = true)]
async fn the_end_watch_covers_the_completion_and_closes_with_it() {
    local(async {
        let port = FakePort::new("bybit");
        accept_with_fills(&port, Ok("[]"));
        let (factory, cx) = start(&port, BUY_ONE);
        settle(1100).await;
        port.refuse_cancels();
        port.query_answer_ms.set(500);
        stop(&factory, &cx);
        settle(100).await;
        assert!(port.completes().is_empty(), "the fills read is still out");
        port.update_order("o1", |order| order.status = OrderStatus::Canceled);
        settle(10).await;
        port.remove_orders();
        settle(1_000).await;
        assert!(port.errors().is_empty(), "{:?}", port.errors());
        assert_eq!(completions(&port), 1);
        assert_eq!(live_subscriptions(&port), 0, "no watch outlives its chase");
    })
    .await;
}

fn cancelled(port: &FakePort, id: &str) -> bool {
    port.commands.borrow().iter().any(|command| match command {
        Command::CancelOrders { ids, .. } => ids.iter().any(|sent| sent == id),
        Command::CancelOrdersWithSymbols { orders, .. } => {
            orders.iter().any(|order| order.id == id)
        }
        _ => false,
    })
}

/// Review B @f58ea9a3: on a fill-tracked venue a split part whose row dropped while it
/// still rests is cancelled before any replacement (by symbol on Hyperliquid and Bybit
/// Demo); a GRVT refusal of it stops the chase with nothing placed around it.
#[tokio::test(start_paused = true)]
async fn a_fill_tracked_requote_cancels_a_resting_lost_part_before_replacing() {
    local(async {
        for venue in ["hyperliquid", "bybitdemo", "grvt"] {
            let port = FakePort::new(venue);
            port.without_symbol_cancel();
            accept_with_fills(&port, Ok("[]"));
            place_split(&port);
            if venue == "grvt" {
                venue_refuses_unlisted(&port, false);
            }
            let (_factory, _cx) = start(&port, BUY_ONE);
            settle(1100).await;
            port.store
                .borrow_mut()
                .orders
                .retain(|order| order.id != "o2");
            port.set_ticker(101.0, 101.5);
            settle(2_000).await;
            assert!(
                cancelled(&port, "o2"),
                "{venue}: {:?}",
                port.commands.borrow()
            );
            let commands = port.commands.borrow();
            let o2_cancel = commands.iter().position(|command| {
                matches!(command, Command::CancelOrdersWithSymbols { orders, .. } if orders[0].id == "o2")
                    || matches!(command, Command::CancelOrders { ids, .. } if ids == &["o2".to_string()])
            });
            let replacement = commands
                .iter()
                .enumerate()
                .filter(|(_, command)| matches!(command, Command::PlaceOrders { .. }))
                .nth(1)
                .map(|(index, _)| index);
            drop(commands);
            assert!(
                replacement.is_none_or(|replacement| o2_cancel.is_some_and(|o2| o2 < replacement)),
                "{venue}: replaced around o2"
            );
            if venue == "grvt" {
                assert_eq!(port.placements().len(), 1, "{venue}: no replacement");
                assert!(told_open(&port, "o2"), "{venue}: {:?}", port.errors());
            }
        }
    })
    .await;
}

/// A lost part most often filled: its refusal is not reported as a failed cancel
/// before the completion reads its fills and says it filled. That needs its size in
/// placement units; a lot venue's (OKX) is never proven, so it is told possibly open.
#[tokio::test(start_paused = true)]
async fn a_lost_part_that_filled_is_reported_filled_not_as_a_failed_cancel() {
    local(async {
        for (venue, size_known) in [("binance", true), ("okx", false)] {
            let port = FakePort::new(venue);
            port.without_symbol_cancel();
            accept_with_fills(&port, Ok(r#"[{"orderId":"o2","qty":0.5}]"#));
            place_split(&port);
            venue_refuses_unlisted(&port, venue == "okx");
            let (factory, _cx) = start(&port, BUY_ONE);
            settle(1100).await;
            port.store
                .borrow_mut()
                .orders
                .retain(|order| order.id != "o2");
            port.set_ticker(101.0, 101.5);
            settle(2_000).await;
            assert_eq!(port.placements().len(), 1, "{venue}: no replacement");
            assert!(
                !port
                    .errors()
                    .iter()
                    .any(|error| error.contains("orders couldn’t be cancelled")),
                "{venue}: {:?}",
                port.errors()
            );
            let warnings = warnings(&port);
            if size_known {
                assert!(port.errors().is_empty(), "{venue}: {:?}", port.errors());
                assert!(
                    warnings
                        .iter()
                        .any(|warning| warning.contains("o2 filled 0.5 before its cancel")),
                    "{venue}: {warnings:?}"
                );
            } else {
                assert!(told_open(&port, "o2"), "{venue}: {:?}", port.errors());
                assert!(
                    warnings
                        .iter()
                        .any(|warning| warning.contains("o2 filled 0.5; it may still be open")),
                    "{venue}: {warnings:?}"
                );
            }
            assert_eq!(completions(&port), 1, "{venue}");
            assert!(factory.book().active_chasers().is_empty(), "{venue}");
        }
    })
    .await;
}

/// Review B @b7ba38d2: a lost part that partly filled and still rests, whose cancel is
/// refused unsent, may still be open: it is named so, and the chase's progress says so.
#[tokio::test(start_paused = true)]
async fn review_b_a_partly_filled_lost_part_refused_unsent_is_told_possibly_open() {
    local(async {
        for venue in ["grvt", "okx"] {
            let port = FakePort::new(venue);
            port.without_symbol_cancel();
            accept_with_fills(&port, Ok(r#"[{"orderId":"o2","qty":0.2}]"#));
            place_split(&port);
            venue_refuses_unlisted(&port, venue == "okx");
            let (factory, _cx) = start(&port, BUY_ONE);
            settle(1100).await;
            let id = factory.book().active_chasers()[0].id.clone();
            port.store
                .borrow_mut()
                .orders
                .retain(|order| order.id != "o2");
            port.set_ticker(101.0, 101.5);
            settle(2_000).await;
            assert_eq!(port.placements().len(), 1, "{venue}: no replacement");
            let progress = factory.book().progress(&id).unwrap();
            assert!(progress.ended, "{venue}");
            assert!(
                progress.order_may_be_open,
                "{venue}: o2 can still rest; warnings {:?} errors {:?}",
                warnings(&port),
                port.errors()
            );
            assert!(told_open(&port, "o2"), "{venue}: {:?}", port.errors());
            assert!(
                warnings(&port)
                    .iter()
                    .any(|warning| warning.contains("o2 filled 0.2")
                        && warning.contains("may still be open")),
                "{venue}: {:?}",
                warnings(&port)
            );
        }
    })
    .await;
}

/// Review A @b7ba38d2 F1: GRVT drops a finished row outright. A split part whose fill
/// events cover it is done, so the requote sends it no cancel and the chase goes on.
#[tokio::test(start_paused = true)]
async fn review_a_a_grvt_lost_part_fully_filled_is_not_cancelled_and_the_chase_goes_on() {
    local(async {
        let port = FakePort::new("grvt");
        port.without_symbol_cancel();
        accept_with_fills(&port, Ok("[]"));
        place_split(&port);
        venue_refuses_unlisted(&port, false);
        let (factory, _cx) = start(&port, BUY_ONE);
        settle(1100).await;
        port.store
            .borrow_mut()
            .orders
            .retain(|order| order.id != "o2");
        port.publish(Change {
            orders: true,
            fills: vec![Fill {
                id: Some("fill-o2".into()),
                side: OrderSide::Buy,
                price: 100.0,
                symbol: "BTCUSDT".into(),
                order_id: "o2".into(),
                amount: 0.5,
            }],
            ..Change::default()
        });
        // Past the hold that follows a partial fill.
        settle(1_100).await;
        port.set_ticker(101.0, 101.5);
        settle(2_000).await;
        assert!(!cancelled(&port, "o2"), "{:?}", port.commands.borrow());
        assert_eq!(
            port.placements().len(),
            2,
            "the chase replaces o1 and goes on"
        );
        assert!(
            (port.placements()[1].1 - 0.5).abs() < 1e-9,
            "{:?}",
            port.placements()
        );
        assert!(port.errors().is_empty(), "{:?}", port.errors());
        assert!(port.completes().is_empty(), "{:?}", port.completes());
        assert_eq!(factory.book().active_chasers().len(), 1);
    })
    .await;
}

/// Review B @f7e231d1 F1: a partly filled order still listed open, whose stop cancel
/// the venue refused for an unrelated reason, may still be open.
#[tokio::test(start_paused = true)]
async fn review_b3_a_partly_filled_listed_order_refused_by_the_venue_is_told_possibly_open() {
    local(async {
        let port = FakePort::new("bybit");
        accept_with_fills(&port, Ok(r#"[{"orderId":"o1","qty":0.2}]"#));
        let (factory, cx) = start(&port, BUY_ONE);
        settle(1100).await;
        port.update_order("o1", |order| {
            order.filled = 0.2;
            order.remaining = 0.8;
        });
        settle(10).await;
        cancels_fail_until(
            &port,
            VenueError::new("API key has no permission to cancel")
                .kind(ErrorKind::AuthPermission)
                .outcome(Outcome::Rejected),
        );
        let id = stop(&factory, &cx);
        settle(2_000).await;
        let progress = factory.book().progress(&id).unwrap();
        assert!(progress.ended);
        assert!(
            progress.order_may_be_open,
            "o1 still rests; warnings {:?} errors {:?}",
            warnings(&port),
            port.errors()
        );
        assert!(told_open(&port, "o1"), "{:?}", port.errors());
    })
    .await;
}

/// Review B @f7e231d1 F2: one GRVT execution delivered twice counts once, so a
/// half-filled lost part is not taken as full and left resting unwatched.
#[tokio::test(start_paused = true)]
async fn review_b3_a_fill_delivered_twice_counts_once() {
    local(async {
        let port = FakePort::new("grvt");
        port.without_symbol_cancel();
        accept_with_fills(&port, Ok("[]"));
        place_split(&port);
        venue_refuses_unlisted(&port, false);
        let (_factory, _cx) = start(&port, BUY_ONE);
        settle(1100).await;
        port.store
            .borrow_mut()
            .orders
            .retain(|order| order.id != "o2");
        let fill = Fill {
            id: Some("fill-o2".into()),
            side: OrderSide::Buy,
            price: 100.0,
            symbol: "BTCUSDT".into(),
            order_id: "o2".into(),
            amount: 0.25,
        };
        for _ in 0..2 {
            port.publish(Change {
                orders: true,
                fills: vec![fill.clone()],
                ..Change::default()
            });
            settle(10).await;
        }
        settle(1_100).await;
        port.set_ticker(101.0, 101.5);
        settle(2_000).await;
        assert!(
            cancelled(&port, "o2") || told_open(&port, "o2"),
            "{:?}",
            port.commands.borrow()
        );
    })
    .await;
}

/// One placement lands as two 0.5-lot parts whose first rows show base units and,
/// unless `marked`, no `filled_in_placement_units`, as MEXC's optimistic row does.
fn place_split_in_lots(port: &Rc<FakePort>, marked: bool) {
    let weak = Rc::downgrade(port);
    let mut inner = std::mem::replace(
        &mut *port.responder.borrow_mut(),
        Box::new(|_| Ok("[]".into())),
    );
    let placed = Cell::new(false);
    *port.responder.borrow_mut() = Box::new(move |command| match command {
        Command::PlaceOrders { orders, .. } if !placed.replace(true) => {
            let port = weak.upgrade().unwrap();
            let price = orders[0].price.unwrap();
            let mut store = port.store.borrow_mut();
            for id in ["o1", "o2"] {
                let mut row = order(id, price, 0.0005, 0.0, OrderStatus::Open);
                if marked {
                    row.extra = Some(safe_cex_engine::model::OrderExtra {
                        filled_in_placement_units: Some(0.0),
                        ..Default::default()
                    });
                }
                store.orders.push(row);
            }
            Ok(r#"["o1","o2"]"#.into())
        }
        other => inner(other),
    });
}

/// Review A @f7e231d1 A-F3: on MEXC (and BloFin, the same shape) a part's first row
/// is in base units while its fills count in lots. A part that filled 0.2 lot of 0.5
/// is not taken as covered: its lost row is cancelled before any replacement. The
/// control marks the first rows in placement units from the start.
#[tokio::test(start_paused = true)]
async fn review_a_a_lot_venue_part_is_never_sized_from_a_base_unit_row() {
    local(async {
        for (venue, marked) in [("mexc", false), ("blofin", false), ("mexc", true)] {
            let port = FakePort::new(venue);
            port.capabilities.set(safe_cex_engine::Capabilities {
                quantity_units: safe_cex_engine::QuantityUnits::NativePlacement,
                ..safe_cex_engine::Capabilities::BASE
            });
            port.store
                .borrow_mut()
                .markets
                .get_mut("BTCUSDT")
                .unwrap()
                .contract_size = Some(0.001);
            accept_with_fills(&port, Ok("[]"));
            place_split_in_lots(&port, marked);
            let (_factory, _cx) = start(&port, BUY_ONE);
            settle(1100).await;
            for (id, filled) in [("o1", 0.0), ("o2", 0.2)] {
                port.update_order(id, |order| {
                    order.filled = filled * 0.001;
                    order.remaining = order.amount - order.filled;
                    order.extra = Some(safe_cex_engine::model::OrderExtra {
                        filled_in_placement_units: Some(filled),
                        ..Default::default()
                    });
                });
                settle(10).await;
            }
            settle(1_100).await;
            port.store
                .borrow_mut()
                .orders
                .retain(|order| order.id != "o2");
            port.set_ticker(101.0, 101.5);
            settle(2_000).await;
            assert!(
                cancelled(&port, "o2"),
                "{venue} marked {marked}: o2 rests 0.3 lot: {:?}",
                port.commands.borrow()
            );
        }
    })
    .await;
}
