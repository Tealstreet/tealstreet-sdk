//! TEAL-1311: what a chase does when its cancelled orders' fills are late, cut off or unread.
use super::*;
use safe_cex_engine::engine::Query;

fn fill(order_id: &str, id: &str, amount: f64) -> Change {
    Change {
        fills: vec![Fill {
            id: Some(id.into()),
            order_id: order_id.into(),
            symbol: "BTCUSDT".into(),
            side: OrderSide::Buy,
            price: 100.0,
            amount,
        }],
        ..Change::default()
    }
}

/// The order ids each fills read asked for, in order.
fn fills_asked(port: &FakePort) -> Vec<String> {
    port.commands
        .borrow()
        .iter()
        .filter_map(|command| match command {
            Command::Query {
                query: Query::Fills { order_id, .. },
                ..
            } => Some(order_id.clone().unwrap_or_default()),
            _ => None,
        })
        .collect()
}

#[tokio::test(start_paused = true)]
async fn fill_updates_that_prove_the_whole_order_end_the_chase_as_filled() {
    local(async {
        let port = FakePort::new("hyperliquid");
        fills_fail(&port, ErrorKind::Timeout, u32::MAX);
        let _chase = start(&port, BUY_ONE);
        settle(1100).await;
        port.set_ticker(101.0, 101.5);
        settle(3_000).await;
        assert!(port.completes().is_empty(), "the read is still being tried");
        port.publish(fill("o1", "f1", 1.0));
        settle(40_000).await;
        assert_eq!(port.placements().len(), 1);
        assert_eq!(
            port.completes()[0]["stopReason"],
            "Fully filled via fill events",
            "the failed read must not replace what the updates proved"
        );
        assert_eq!(port.completes()[0]["filled"], 1.0);
        assert!(port.errors().is_empty(), "{:?}", port.errors());
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_partial_fill_update_is_not_filled_and_the_order_is_named() {
    local(async {
        let port = FakePort::new("hyperliquid");
        fills_fail(&port, ErrorKind::Timeout, u32::MAX);
        let (factory, _cx) = start(&port, BUY_ONE);
        settle(1100).await;
        let id = factory.book().active_chasers()[0].id.clone();
        port.set_ticker(101.0, 101.5);
        settle(3_000).await;
        port.publish(fill("o1", "f1", 0.4));
        settle(60_000).await;
        assert_eq!(port.placements().len(), 1, "nothing is sent on an unknown");
        let done = &port.completes()[0];
        assert_eq!(
            done["stopReason"],
            "Failed to reconcile fills after cancellation"
        );
        assert_eq!(done["filled"], 0.4);
        let errors = port.errors();
        assert_eq!(errors.len(), 1, "told once: {errors:?}");
        assert!(
            errors[0].contains("could not be read for order o1 (at least 0.4 filled)"),
            "{errors:?}"
        );
        // A TWAP must not buy the remainder of an order whose fill is unknown.
        let progress = factory.book().progress(&id).unwrap();
        assert!(progress.ended && progress.order_may_be_open);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_position_that_grew_does_not_prove_an_unread_order_filled() {
    local(async {
        let port = FakePort::new("hyperliquid");
        fills_fail(&port, ErrorKind::Rejected, u32::MAX);
        let (factory, cx) = start(&port, BUY_ONE);
        settle(1100).await;
        port.store.borrow_mut().positions.push(long(1.0));
        stop(&factory, &cx);
        settle(1_000).await;
        assert_eq!(port.completes()[0]["filled"], 0.0);
        let errors = port.errors();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("for order o1:"), "{errors:?}");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_fill_reported_before_its_placement_answers_is_counted() {
    local(async {
        let port = FakePort::new("hyperliquid");
        accept_with_fills(&port, Ok("[]"));
        let _chase = start(&port, BUY_ONE);
        settle(1100).await;
        port.place_answer_ms.set(500);
        port.set_ticker(101.0, 101.5);
        settle(100).await;
        assert_eq!(port.placements().len(), 2);
        port.publish(fill("someone-elses", "f0", 1.0));
        port.publish(fill("o2", "f1", 0.4));
        settle(100).await;
        assert!(port.completes().is_empty(), "o2 is not known yet");
        settle(1_000).await;
        port.publish(fill("o2", "f2", 0.6));
        settle(2_000).await;
        assert_eq!(
            port.completes()[0]["stopReason"],
            "Fully filled via fill events"
        );
        assert_eq!(port.placements().len(), 2);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn thirty_orders_are_settled_with_one_read() {
    local(async {
        let port = FakePort::new("hyperliquid");
        accept_with_fills(&port, Ok(r#"[{"orderId":"o3","qty":0.25}]"#));
        let (factory, cx) = start(
            &port,
            r#"{"symbol":"BTCUSDT","size":1,"side":"buy","maxAttempts":100,"delay":0}"#,
        );
        settle(1100).await;
        for n in 1..30 {
            port.set_ticker(100.0 + f64::from(n), 100.5 + f64::from(n));
            settle(1_200).await;
        }
        assert_eq!(port.placements().len(), 30);
        let before = fills_asked(&port).len();
        stop(&factory, &cx);
        settle(1_000).await;
        let asked = fills_asked(&port);
        assert_eq!(asked.len(), before + 1, "one read for every order");
        assert_eq!(asked.last().unwrap().split(',').count(), 30);
        assert_eq!(port.completes()[0]["filled"], 0.25);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn an_order_its_fills_already_cover_is_not_looked_up() {
    local(async {
        let port = FakePort::new("hyperliquid");
        fills_fail(&port, ErrorKind::Rejected, u32::MAX);
        let _chase = start(&port, BUY_ONE);
        settle(1100).await;
        port.publish(fill("o1", "f1", 1.0));
        settle(1_000).await;
        assert!(fills_asked(&port).is_empty());
        assert_eq!(port.completes()[0]["filled"], 1.0);
    })
    .await;
}
