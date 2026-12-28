//! Legacy TypeScript permits native lot refusals after earlier placements.
mod support;
use safe_cex_engine::{Command, Event, Method};
use safe_cex_venue_binance::Variant;
use support::{Harness, Options};

fn ready(variant: Variant) -> Harness {
    let mut h = Harness::started(Options {
        variant,
        key: Some("fixture-key".into()),
        secret: Some("fixture-seed".into()),
        ..Options::default()
    });
    let prefix = if variant == Variant::Spot {
        "/api/v3"
    } else {
        "/fapi/v1"
    };
    h.respond(&format!("{prefix}/exchangeInfo"), 200, r#"{"symbols":[{"symbol":"BTCUSDT","status":"TRADING","baseAsset":"BTC","quoteAsset":"USDT","marginAsset":"USDT","contractType":"PERPETUAL","filters":[{"filterType":"PRICE_FILTER","tickSize":"0.1"},{"filterType":"LOT_SIZE","stepSize":"1","minQty":"3","maxQty":"5"},{"filterType":"MARKET_LOT_SIZE","stepSize":"1","minQty":"3","maxQty":"5"}]}]}"#);
    h.respond(&format!("{prefix}/ticker/24hr"), 200, support::DAILY);
    if variant != Variant::Spot {
        h.respond(
            &format!("{prefix}/ticker/bookTicker"),
            200,
            support::BOOK_TICKERS,
        );
        h.respond(&format!("{prefix}/premiumIndex"), 200, support::PREMIUM);
    }
    h.requests.clear();
    h
}

#[test]
// KNOWN-ISSUE: see ~/agent-reports/known-issues-for-sam.txt row: binance | batch-chunking/audit trading.rs:1468
// TS: packages/safe-cex/src/__tests__/reference/binance/binancespot.exchange.ts:467-470,576-594.
// The first order lands before the below-minimum second order is sent and refused.
fn spot_native_minimum_is_not_a_new_whole_plan_gate() {
    let mut h = ready(Variant::Spot);
    h.event(Event::Command(Command::PlaceOrders {
        command: 77,
        orders: serde_json::from_str(r#"[{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":5,"price":100},{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":2,"price":100}]"#).unwrap(),
    }));
    let first = h.take("/api/v3/order");
    assert_eq!(first.method, Method::Post);
    assert!(first.url.contains("quantity=5&"));
    h.reply(first.id, 200, "", r#"{"orderId":1}"#);
    let last = h.take("/api/v3/order");
    assert!(last.url.contains("quantity=2&"));
    h.reply(
        last.id,
        400,
        "",
        r#"{"code":-1013,"msg":"Filter failure: LOT_SIZE"}"#,
    );
    assert!(h.result(77).unwrap().is_err());
    assert!(
        h.requests
            .iter()
            .all(|request| request.method == Method::Get)
    );
}

#[test]
// KNOWN-ISSUE: see ~/agent-reports/known-issues-for-sam.txt row: binance | separate-TP-SL-children/audit trading.rs:2452
// TS: packages/safe-cex/src/__tests__/reference/binance/binance.exchange.ts:1783-1816,1851-1905.
// Both regular lots are dispatched before the single whole-quantity algo child.
fn attached_algo_keeps_legacy_whole_quantity_after_split_parent() {
    let mut h = ready(Variant::UsdM);
    h.event(Event::Command(Command::PlaceOrders {
        command: 77,
        orders: serde_json::from_str(r#"[{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":10,"price":100,"stopLoss":90}]"#).unwrap(),
    }));
    let parent = h.take("/fapi/v1/batchOrders");
    let parent_sizes = support::quantities(&parent);
    assert_eq!(parent_sizes, [5.0, 5.0]);
    assert_eq!(parent_sizes.iter().sum::<f64>(), 10.0);
    h.reply(parent.id, 200, "", r#"[{"orderId":1},{"orderId":2}]"#);
    let child = h.take("/fapi/v1/algoOrder");
    assert!(child.url.contains("quantity=10&"));
    let child_sizes = support::quantities(&child);
    assert_eq!(child_sizes, [10.0]);
    assert_eq!(child_sizes.iter().sum::<f64>(), 10.0);
    h.reply(child.id, 200, "", r#"{"algoId":3}"#);
    assert!(h.result(77).unwrap().is_ok());
    assert!(
        h.requests
            .iter()
            .all(|request| request.method == Method::Get)
    );
}

#[test]
// KNOWN-ISSUE: see ~/agent-reports/known-issues-for-sam.txt row: binance | max-qty-splitting/audit trading.rs:2831
// TS: packages/safe-cex/src/__tests__/reference/binance/binancespot.exchange.ts:535-547,576-594.
// A 10-unit intent with max=5 emits two 5-unit writes; a later refusal keeps the prefix.
fn spot_split_lots_keep_the_legacy_partial_write_sequence() {
    let mut h = ready(Variant::Spot);
    h.event(Event::Command(Command::PlaceOrders {
        command: 77,
        orders: serde_json::from_str(
            r#"[{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":10,"price":100}]"#,
        )
        .unwrap(),
    }));
    let first = h.take("/api/v3/order");
    assert_eq!(first.method, Method::Post);
    assert!(first.url.contains("quantity=5&"));
    assert!(h.requests.is_empty());
    h.reply(first.id, 200, "", r#"{"orderId":1}"#);
    let last = h.take("/api/v3/order");
    assert_eq!(last.method, Method::Post);
    assert!(last.url.contains("quantity=5&"));
    let sizes: Vec<_> = support::quantities(&first)
        .into_iter()
        .chain(support::quantities(&last))
        .collect();
    assert_eq!(sizes, [5.0, 5.0]);
    assert_eq!(sizes.iter().sum::<f64>(), 10.0);
    assert!(h.requests.is_empty());
    h.reply(
        last.id,
        400,
        "",
        r#"{"code":-1013,"msg":"Filter failure: MIN_NOTIONAL"}"#,
    );
    assert!(
        h.requests
            .iter()
            .all(|request| request.method == Method::Get)
    );
    let failure = &h.failures.iter().find(|(id, _)| *id == 77).unwrap().1;
    assert_eq!(failure.partial.as_ref().unwrap().order_ids.len(), 1);
    let rows = failure.elements.as_ref().unwrap();
    assert!(matches!(
        &rows[0].result,
        safe_cex_engine::write_plan::ElementResult::Placed { .. }
    ));
    assert!(matches!(
        &rows[1].result,
        safe_cex_engine::write_plan::ElementResult::NotSent { error: Some(_) }
    ));
}

#[test]
// AGT-214: an entry with a stop-loss and a take-profit whose take-profit is refused.
// Each logical row names its leg, so the app can say which one was not sent.
fn a_split_bracket_names_each_leg_when_its_take_profit_is_refused() {
    use safe_cex_engine::write_plan::{ElementResult, LegRole};
    for (variant, kind, entry, leg) in [
        (
            Variant::UsdM,
            "limit",
            "/fapi/v1/order",
            "/fapi/v1/algoOrder",
        ),
        (Variant::Spot, "market", "/api/v3/order", "/api/v3/order"),
    ] {
        let mut h = ready(variant);
        h.event(Event::Command(Command::PlaceOrders {
            command: 77,
            orders: serde_json::from_str(&format!(r#"[{{"symbol":"BTCUSDT","type":"{kind}","side":"buy","amount":5,"price":100,"stopLoss":90,"takeProfit":110}}]"#)).unwrap(),
        }));
        let first = h.take(entry);
        h.reply(first.id, 200, "", r#"{"orderId":1}"#);
        let sl = h.take(leg);
        h.reply(sl.id, 200, "", r#"{"algoId":2,"orderId":2}"#);
        let tp = h.take(leg);
        h.reply(
            tp.id,
            400,
            "",
            r#"{"code":-2021,"msg":"Order would immediately trigger."}"#,
        );
        let failures: Vec<_> = h.failures.iter().filter(|(id, _)| *id == 77).collect();
        let [(_, error)] = failures.as_slice() else {
            panic!("{variant:?}: one partial failure")
        };
        let rows = error.elements.as_ref().expect("each leg's result");
        let roles: Vec<_> = rows.iter().map(|row| row.element.role).collect();
        assert_eq!(
            roles,
            [
                Some(LegRole::Entry),
                Some(LegRole::StopLoss),
                Some(LegRole::TakeProfit)
            ],
            "{variant:?}"
        );
        assert!(
            matches!(rows[0].result, ElementResult::Placed { .. }),
            "{variant:?}"
        );
        assert!(
            matches!(rows[1].result, ElementResult::Placed { .. }),
            "{variant:?}"
        );
        assert!(
            matches!(&rows[2].result, ElementResult::NotSent { error: Some(e) } if e.venue_code.as_deref() == Some("-2021")),
            "{variant:?}: {:?}",
            rows[2].result
        );
    }
}

#[test]
// AGT-214 review: a reduce-only order batched beside a bracket is not one of its legs,
// so only the bracketed order's own entry and legs are named.
fn only_the_bracketed_orders_rows_are_named_in_a_mixed_batch() {
    use safe_cex_engine::write_plan::LegRole;
    let mut h = ready(Variant::UsdM);
    h.event(Event::Command(Command::PlaceOrders {
        command: 77,
        orders: serde_json::from_str(r#"[{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":5,"price":100,"stopLoss":90,"takeProfit":110},{"symbol":"BTCUSDT","type":"limit","side":"sell","amount":5,"price":120,"reduceOnly":true}]"#).unwrap(),
    }));
    let batch = h.take("/fapi/v1/batchOrders");
    h.reply(batch.id, 200, "", r#"[{"orderId":1},{"orderId":2}]"#);
    let sl = h.take("/fapi/v1/algoOrder");
    h.reply(sl.id, 200, "", r#"{"algoId":3}"#);
    let tp = h.take("/fapi/v1/algoOrder");
    h.reply(
        tp.id,
        400,
        "",
        r#"{"code":-2021,"msg":"Order would immediately trigger."}"#,
    );
    let failures: Vec<_> = h.failures.iter().filter(|(id, _)| *id == 77).collect();
    let [(_, error)] = failures.as_slice() else {
        panic!("one partial failure")
    };
    let roles: Vec<_> = error
        .elements
        .as_ref()
        .expect("each row's result")
        .iter()
        .map(|row| row.element.role)
        .collect();
    assert_eq!(
        roles,
        [
            Some(LegRole::Entry),
            None,
            Some(LegRole::StopLoss),
            Some(LegRole::TakeProfit)
        ]
    );
}

/// Asserts the engine's one reduce-only refusal, keeping Binance's code and words.
fn assert_reduce_only_refused(error: &safe_cex_engine::VenueError) {
    use safe_cex_engine::error::REDUCE_ONLY_REFUSED;
    use safe_cex_engine::{ErrorKind, Outcome};
    assert_eq!(error.message, REDUCE_ONLY_REFUSED);
    assert_eq!(error.kind, Some(ErrorKind::Rejected));
    assert_eq!(error.outcome, Some(Outcome::Rejected));
    assert_eq!(error.venue_code.as_deref(), Some("-2022"));
    assert_eq!(
        error.venue_message.as_deref(),
        Some("ReduceOnly Order is rejected.")
    );
}

#[test]
// -2022 REDUCE_ONLY_REJECT reads as the engine's one reduce-only refusal on every venue.
fn a_refused_reduce_only_order_says_there_is_no_position_to_reduce() {
    let mut h = ready(Variant::UsdM);
    h.event(Event::Command(Command::PlaceOrders {
        command: 77,
        orders: serde_json::from_str(r#"[{"symbol":"BTCUSDT","type":"limit","side":"sell","amount":5,"price":120,"reduceOnly":true}]"#).unwrap(),
    }));
    let order = h.take("/fapi/v1/order");
    h.reply(
        order.id,
        400,
        "",
        r#"{"code":-2022,"msg":"ReduceOnly Order is rejected."}"#,
    );
    let failure = &h.failures.iter().find(|(id, _)| *id == 77).unwrap().1;
    assert_reduce_only_refused(failure);
}

#[test]
// The batch item's own error is what the app prints for that row.
fn a_reduce_only_item_refused_in_a_batch_names_the_reason_on_its_row() {
    use safe_cex_engine::write_plan::ElementResult;
    let mut h = ready(Variant::UsdM);
    h.event(Event::Command(Command::PlaceOrders {
        command: 77,
        orders: serde_json::from_str(r#"[{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":5,"price":100},{"symbol":"BTCUSDT","type":"limit","side":"sell","amount":5,"price":120,"reduceOnly":true}]"#).unwrap(),
    }));
    let batch = h.take("/fapi/v1/batchOrders");
    h.reply(
        batch.id,
        200,
        "",
        r#"[{"orderId":1},{"code":-2022,"msg":"ReduceOnly Order is rejected."}]"#,
    );
    let failure = &h.failures.iter().find(|(id, _)| *id == 77).unwrap().1;
    // The command failed part-way, so only its words follow the refused row.
    assert_eq!(failure.message, safe_cex_engine::error::REDUCE_ONLY_REFUSED);
    let rows = failure.elements.as_ref().expect("each row's result");
    assert!(matches!(rows[0].result, ElementResult::Placed { .. }));
    let ElementResult::NotSent { error: Some(error) } = &rows[1].result else {
        panic!("{:?}", rows[1].result)
    };
    assert_reduce_only_refused(error);
}

#[test]
// -5022 GTX_ORDER_REJECT keeps Binance's words and ends with the engine's post-only reason.
fn a_post_only_item_refused_in_a_batch_ends_with_the_post_only_reason() {
    use safe_cex_engine::error::POST_ONLY_REFUSED;
    use safe_cex_engine::write_plan::ElementResult;
    use safe_cex_engine::{ErrorKind, Outcome};
    const WORDS: &str =
        "Due to the order could not be executed as maker, the Post Only order will be rejected.";
    let mut h = ready(Variant::UsdM);
    h.event(Event::Command(Command::PlaceOrders {
        command: 77,
        orders: serde_json::from_str(r#"[{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":5,"price":100},{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":5,"price":120,"timeInForce":"PostOnly"}]"#).unwrap(),
    }));
    let batch = h.take("/fapi/v1/batchOrders");
    h.reply(
        batch.id,
        200,
        "",
        &format!(r#"[{{"orderId":1}},{{"code":-5022,"msg":"{WORDS}"}}]"#),
    );
    let expected = format!(
        "Due to the order could not be executed as maker, the Post Only order will be rejected: \
         {POST_ONLY_REFUSED}"
    );
    let failure = &h.failures.iter().find(|(id, _)| *id == 77).unwrap().1;
    assert_eq!(failure.message, expected);
    let rows = failure.elements.as_ref().expect("each row's result");
    assert!(matches!(rows[0].result, ElementResult::Placed { .. }));
    let ElementResult::NotSent { error: Some(error) } = &rows[1].result else {
        panic!("{:?}", rows[1].result)
    };
    assert_eq!(error.message, expected);
    assert_eq!(error.kind, Some(ErrorKind::Rejected));
    assert_eq!(error.outcome, Some(Outcome::Rejected));
    assert_eq!(error.venue_code.as_deref(), Some("-5022"));
    assert_eq!(error.venue_message.as_deref(), Some(WORDS));
}
