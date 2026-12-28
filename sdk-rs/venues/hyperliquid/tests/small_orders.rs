//! Hyperliquid refuses a new order worth under $10, so the SDK refuses it first.
mod support;

use safe_cex_engine::error::ErrorKind;
use safe_cex_engine::model::PositionSide;
use safe_cex_engine::{Action, Command, Engine, Event, Notice, Outcome, VenueError};
use safe_cex_venue_hyperliquid::Hyperliquid;
use serde_json::{Value, json};
use support::{kind, message, prepared_now, ready, reply};

/// ETH-PERP trades at 200 in steps of 0.0001, with no position. BTC-PERP holds a long.
fn account() -> Engine<Hyperliquid> {
    let (engine, _) = ready("disabled");
    assert!(engine.store().positions_complete());
    engine
}

fn eth(kind: &str, side: &str, amount: f64, price: Option<f64>) -> Value {
    json!({"symbol":"ETH-PERP","type":kind,"side":side,"amount":amount,"price":price})
}

/// `None` when the command was sent.
fn outcome(actions: &[Action]) -> Option<VenueError> {
    let refusal = actions.iter().find_map(|action| match action {
        Action::Notice(Notice::CommandFailed { command: 77, error }) => Some(error.clone()),
        _ => None,
    });
    let is_sent = actions
        .iter()
        .any(|action| matches!(action, Action::Http(r) if r.url.ends_with("/exchange")));
    assert_eq!(is_sent, refusal.is_none(), "sent or refused: {refusal:?}");
    refusal
}

fn place(engine: &mut Engine<Hyperliquid>, orders: Value) -> Option<VenueError> {
    let command = Command::PlaceOrders {
        command: 77,
        orders: serde_json::from_value(orders).expect("fixture orders"),
    };
    engine.handle(2000., Event::Command(command));
    outcome(&prepared_now(engine))
}

#[test]
fn an_entry_worth_under_ten_dollars_is_refused_before_it_is_sent() {
    for (order, words, smallest) in [
        (
            eth("market", "buy", 0.049, None),
            "order is worth $9.80",
            "0.05",
        ),
        (
            eth("market", "sell", 0.049, None),
            "order is worth $9.80",
            "0.05",
        ),
        (
            eth("limit", "buy", 0.05, Some(150.)),
            "order is worth $7.50",
            "0.0667",
        ),
        (
            eth("limit", "sell", 0.0333, Some(300.)),
            "order is worth $9.99",
            "0.0334",
        ),
        (
            eth("stop_market", "buy", 0.03, Some(300.)),
            "stop entry is worth $9.00 at its trigger price",
            "0.0334",
        ),
        (
            eth("take_profit_market", "buy", 0.05, Some(150.)),
            "take profit entry is worth $7.50 at its trigger price",
            "0.0667",
        ),
    ] {
        let mut engine = account();
        let refusal = place(&mut engine, json!([order])).expect(words);
        assert_eq!(
            refusal.message,
            format!(
                "This {words}, and Hyperliquid's minimum is $10. The smallest size that works here is {smallest} ETH."
            )
        );
        // What ends a chase with this sentence as its reason.
        assert_eq!(refusal.kind, Some(ErrorKind::InvalidInput));
        assert_eq!(refusal.outcome, Some(Outcome::NotSent));

        let mut order = order;
        order["amount"] = json!(smallest.parse::<f64>().unwrap());
        assert!(
            place(&mut account(), json!([order])).is_none(),
            "{smallest} works"
        );
    }
}

#[test]
fn an_order_through_the_market_counts_at_the_market_price() {
    // Worth $9.69 at its limit and $10.20 at the market.
    let crossing = eth("limit", "sell", 0.051, Some(190.));
    assert!(place(&mut account(), json!([crossing])).is_none());
    // Worth $9.69 at the 5% cap it is sent with.
    let market = eth("market", "sell", 0.051, None);
    assert!(place(&mut account(), json!([market])).is_none());
    let small = eth("limit", "sell", 0.049, Some(190.));
    assert!(place(&mut account(), json!([small])).is_some());
}

#[test]
fn the_highest_of_the_four_market_prices_decides() {
    // 0.049 is worth $9.31 at 190 and $10.29 at 210.
    for highest in 0..4 {
        for order in [
            eth("market", "buy", 0.049, None),
            eth("limit", "sell", 0.049, Some(180.)),
        ] {
            let mut engine = account();
            let price = |index| if index == highest { 210. } else { 190. };
            engine.store_mut().update_ticker("ETH-PERP", |ticker| {
                (ticker.mark, ticker.last) = (price(0), price(1));
                (ticker.mid_price, ticker.index) = (Some(price(2)), price(3));
            });
            assert!(place(&mut engine, json!([order])).is_none(), "{highest}");
        }
    }
    let mut engine = account();
    engine.store_mut().update_ticker("ETH-PERP", |ticker| {
        (ticker.mark, ticker.last) = (202., 201.);
        (ticker.mid_price, ticker.index) = (Some(204.), 203.);
    });
    let order = eth("market", "buy", 0.049, None);
    let refusal = place(&mut engine, json!([order])).expect("under $10 at all four");
    assert!(
        refusal.message.contains("worth $9.99"),
        "at 204: {refusal:?}"
    );
    assert!(
        refusal.message.contains("0.0498 ETH"),
        "enough at 201: {refusal:?}"
    );
}

#[test]
fn an_order_that_could_close_a_position_is_left_to_hyperliquid() {
    for reducing in [json!({"reduceOnly":true}), json!({"close":true})] {
        let mut order = eth("market", "sell", 0.01, None);
        let extra = reducing.as_object().unwrap().clone();
        order.as_object_mut().unwrap().extend(extra);
        assert!(
            place(&mut account(), json!([order])).is_none(),
            "{reducing}"
        );
    }
    for kind in ["market", "limit", "stop_market"] {
        for (side, is_left) in [("sell", true), ("buy", false)] {
            let mut engine = account();
            let mut position = engine.store().positions()[0].clone();
            position.symbol = "ETH-PERP".into();
            position.side = PositionSide::Long;
            position.contracts = 0.04;
            engine.store_mut().set_positions(vec![position]);
            engine.store_mut().reconcile_positions(true);
            let price = (kind != "market").then_some(200.);
            let refusal = place(&mut engine, json!([eth(kind, side, 0.04, price)]));
            assert_eq!(refusal.is_none(), is_left, "{kind} {side}");
        }
    }
}

#[test]
fn an_out_of_date_position_list_refuses_nothing() {
    let order = json!([eth("market", "buy", 0.01, None)]);
    let mut engine = account();
    engine.store_mut().invalidate_positions();
    assert!(!engine.store().positions_complete());
    assert!(place(&mut engine, order.clone()).is_none(), "incomplete");

    let (mut engine, socket) = ready("disabled");
    engine.handle(1500., Event::WsClosed { socket, code: 1006 });
    prepared_now(&mut engine);
    assert!(engine.store().loaded().positions_stale);
    assert!(place(&mut engine, order).is_none(), "stale");
}

#[test]
fn a_spot_order_is_left_to_hyperliquid() {
    let mut engine = account();
    let mut markets = engine.store().markets().to_vec();
    for market in &mut markets {
        market.is_spot = Some(market.symbol == "ETH-PERP");
    }
    engine.store_mut().set_markets(markets);
    let order = eth("limit", "buy", 0.01, Some(150.));
    assert!(place(&mut engine, json!([order])).is_none());
}

#[test]
fn a_batch_is_refused_only_when_every_order_is_too_small() {
    let small = eth("limit", "buy", 0.05, Some(150.));
    let smaller = eth("limit", "buy", 0.01, Some(140.));
    let refusal = place(&mut account(), json!([small, smaller])).expect("all too small");
    assert_eq!(
        refusal.message,
        "This order is worth $7.50, and Hyperliquid's minimum is $10. The smallest size that works here is 0.0667 ETH. All 2 orders are too small, so none were sent."
    );
    let enough = eth("limit", "buy", 1., Some(150.));
    for batch in [json!([small, enough]), json!([enough, small])] {
        assert!(place(&mut account(), batch).is_none());
    }
}

#[test]
fn a_stop_entry_is_held_to_the_same_minimum_when_edited() {
    // It buys 0.05 ETH once the price reaches 250.
    let row = json!({"coin":"ETH","oid":9,"side":"B","limitPx":"262.5","triggerPx":"250","origSz":"0.05",
        "sz":"0.05","reduceOnly":false,"orderType":"Stop Market","children":[],"isTrigger":true,
        "isPositionTpsl":false,"cloid":"0x11111111111111111111111111111111"});
    for (amount, holds_short, is_refused) in [
        (0.035, false, true),
        (0.045, false, false),
        (0.035, true, false),
    ] {
        let (mut engine, socket) = ready("disabled");
        let rows = json!({"channel":"orderUpdates","data":[{"order":row,"status":"open"}]});
        message(&mut engine, socket, 1500., &rows.to_string());
        if holds_short {
            let mut position = engine.store().positions()[0].clone();
            position.symbol = "ETH-PERP".into();
            position.side = PositionSide::Short;
            engine.store_mut().set_positions(vec![position]);
            engine.store_mut().reconcile_positions(true);
        }
        prepared_now(&mut engine);
        let command = Command::AmendOrder {
            command: 77,
            id: "9".into(),
            price: None,
            amount: Some(amount),
        };
        engine.handle(2000., Event::Command(command));
        let read = prepared_now(&mut engine)
            .into_iter()
            .find_map(|action| match action {
                Action::Http(r) if kind(&r) == "orderStatus" => Some(r),
                _ => None,
            })
            .expect("sizing read");
        let status = json!({"status":"order","order":{"order":row,"status":"open"}});
        reply(&mut engine, &read, 200, &status.to_string());
        let refusal = outcome(&prepared_now(&mut engine));
        assert_eq!(
            refusal.is_some(),
            is_refused,
            "{amount} {holds_short}: {refusal:?}"
        );
        if let Some(refusal) = refusal {
            assert_eq!(refusal.outcome, Some(Outcome::NotSent));
            assert!(refusal.message.contains("the order was not changed"));
        }
    }
}
