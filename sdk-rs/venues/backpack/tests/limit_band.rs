//! TEAL-239: published limit-price bounds must be checked before cancelling.
mod support;
use safe_cex_engine::model::{OrderSide, OrderStatus};
use safe_cex_engine::{Action, Command, Event, Method, Notice, Outcome};
use support::managed::*;

fn engine(filters: &str, side: OrderSide, price: f64) -> Driver {
    let markets = format!(
        r#"[{{"symbol":"SOL_USDC_PERP","marketType":"PERP","filters":{{"price":{filters},"quantity":{{"minQuantity":"0.01","stepSize":"0.01"}}}}}}]"#
    );
    let (mut e, _, _) = ready_catalogue(&markets, &format!("[{ORDER}]"));
    e.store_mut().update_order("123", |o| {
        o.side = side;
        o.price = price;
    });
    e.store_mut().update_ticker(SYMBOL, |t| {
        t.bid = 99.;
        t.ask = 101.;
        t.last = 100.;
        t.mark = 500.;
        t.index = 500.;
    });
    e.drain_actions().for_each(drop);
    e
}
const BOUNDS: &str = r#"{"minPrice":"0.01","maxPrice":"1000","tickSize":"0.01","minMultiplier":"0.25","maxMultiplier":"2"}"#;
fn amend(e: &mut Driver, price: Option<f64>, amount: Option<f64>) -> Vec<Action> {
    e.handle(
        2000.,
        Event::Command(Command::AmendOrder {
            command: 1,
            id: "123".into(),
            price,
            amount,
        }),
    );
    actions(e)
}
fn unchanged(e: &Driver, out: &[Action]) {
    assert!(!out.iter().any(|a| matches!(a, Action::Http(_))), "{out:?}");
    let error = out
        .iter()
        .find_map(|a| match a {
            Action::Notice(Notice::CommandFailed { error, .. }) => Some(error),
            _ => None,
        })
        .expect("amend refused");
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert!(
        error.message.contains("was not changed"),
        "{}",
        error.message
    );
    assert_eq!(e.store().order("123").unwrap().status, OrderStatus::Open);
}
fn cancelled_then_placed(e: &mut Driver, out: &[Action], price: &str) {
    let cancel = out
        .iter()
        .find_map(|a| match a {
            Action::Http(r) => Some(r),
            _ => None,
        })
        .expect("cancel");
    assert_eq!(cancel.method, Method::Delete);
    reply(
        e,
        cancel,
        200,
        r#"{"id":"123","status":"Cancelled","executedQuantity":"0"}"#,
    );
    let place = requests(e).pop().expect("replacement");
    assert_eq!(place.method, Method::Post);
    let body: serde_json::Value = serde_json::from_str(place.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["price"], price);
}
#[test]
fn published_band_refuses_both_sides_before_cancel() {
    for side in [OrderSide::Buy, OrderSide::Sell] {
        for price in [24.99, 200.01] {
            let mut e = engine(BOUNDS, side, 100.);
            let out = amend(&mut e, Some(price), None);
            unchanged(&e, &out);
        }
    }
}
#[test]
fn band_edges_are_inclusive_and_the_wire_price_is_checked() {
    for (price, wire) in [(25., "25.00"), (200., "200.00"), (200.004, "200.00")] {
        let mut e = engine(BOUNDS, OrderSide::Buy, 100.);
        let out = amend(&mut e, Some(price), None);
        cancelled_then_placed(&mut e, &out, wire);
    }
}
#[test]
fn decimal_band_edges_remain_inclusive_without_accepting_the_next_tick() {
    for (active, min, max, edge, wire, outside) in [
        (3.1, "0.2", "2", 0.62, "0.6200", 0.6199),
        (0.1, "0.25", "0.7", 0.07, "0.0700", 0.0701),
    ] {
        let filters =
            format!(r#"{{"tickSize":"0.0001","minMultiplier":"{min}","maxMultiplier":"{max}"}}"#);
        let mut e = engine(&filters, OrderSide::Buy, active);
        e.store_mut().update_ticker(SYMBOL, |t| {
            t.bid = active;
            t.ask = active;
            t.last = active;
        });
        let out = amend(&mut e, Some(outside), None);
        unchanged(&e, &out);
        let out = amend(&mut e, Some(edge), None);
        cancelled_then_placed(&mut e, &out, wire);
    }
}
#[test]
fn a_band_edge_between_ticks_is_not_rounded_into_an_allowed_price() {
    let mut e = engine(
        r#"{"tickSize":"0.0001","minMultiplier":"0.20001"}"#,
        OrderSide::Buy,
        3.1,
    );
    e.store_mut().update_ticker(SYMBOL, |t| {
        t.bid = 3.1;
        t.ask = 3.1;
        t.last = 3.1;
    });
    let out = amend(&mut e, Some(0.62), None);
    unchanged(&e, &out);
    let out = amend(&mut e, Some(0.6201), None);
    cancelled_then_placed(&mut e, &out, "0.6201");
}
#[test]
fn active_price_is_the_median_of_bid_ask_and_last_not_mark_or_index() {
    for (bid, ask, last) in [(90., 100., 110.), (110., 90., 100.), (100., 110., 90.)] {
        let mut e = engine(BOUNDS, OrderSide::Buy, 100.);
        e.store_mut().update_ticker(SYMBOL, |t| {
            t.bid = bid;
            t.ask = ask;
            t.last = last;
        });
        let out = amend(&mut e, Some(200.01), None);
        unchanged(&e, &out);
    }
}
#[test]
fn resize_checks_the_original_price_against_the_current_band() {
    let mut e = engine(BOUNDS, OrderSide::Sell, 24.99);
    let out = amend(&mut e, None, Some(4.));
    unchanged(&e, &out);
}
#[test]
fn absolute_bounds_apply_without_an_active_price() {
    for price in [0.5, 1000.01] {
        let mut e = engine(
            r#"{"minPrice":"1","maxPrice":"1000","tickSize":"0.01"}"#,
            OrderSide::Buy,
            100.,
        );
        e.store_mut().update_ticker(SYMBOL, |t| {
            t.bid = 0.;
            t.ask = 0.;
            t.last = 0.;
        });
        let out = amend(&mut e, Some(price), None);
        unchanged(&e, &out);
    }
}
#[test]
fn no_dynamic_band_is_guessed_without_published_multipliers() {
    let mut e = engine(r#"{"tickSize":"0.01"}"#, OrderSide::Buy, 100.);
    let out = amend(&mut e, Some(250.), None);
    cancelled_then_placed(&mut e, &out, "250.00");
}
#[test]
fn published_multipliers_require_a_complete_active_price_before_cancel() {
    for missing in ["bid", "ask", "last", "ticker"] {
        let mut e = engine(BOUNDS, OrderSide::Buy, 100.);
        if missing == "ticker" {
            e.store_mut().set_tickers(vec![]);
        } else {
            e.store_mut().update_ticker(SYMBOL, |t| match missing {
                "bid" => t.bid = 0.,
                "ask" => t.ask = f64::NAN,
                "last" => t.last = f64::INFINITY,
                _ => unreachable!(),
            });
        }
        let out = amend(&mut e, Some(250.), None);
        unchanged(&e, &out);
    }
}
#[test]
fn an_unrepresentable_published_band_keeps_the_order_open() {
    let mut e = engine(
        r#"{"tickSize":"0.01","maxMultiplier":"1e308"}"#,
        OrderSide::Buy,
        100.,
    );
    let out = amend(&mut e, Some(101.), None);
    unchanged(&e, &out);
}
#[test]
fn conditional_triggers_are_not_checked_as_limit_prices() {
    let mut e = engine(BOUNDS, OrderSide::Sell, 100.);
    e.store_mut().update_order("123", |o| {
        o.kind = safe_cex_engine::model::OrderType::StopLoss
    });
    e.store_mut().update_ticker(SYMBOL, |t| {
        t.mark = 100.;
        t.index = 100.;
    });
    let out = amend(&mut e, Some(24.), None);
    assert!(
        out.iter()
            .any(|a| matches!(a, Action::Http(r) if r.method == Method::Delete)),
        "{out:?}"
    );
}
