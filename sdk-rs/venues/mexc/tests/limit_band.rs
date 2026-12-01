//! TEAL-29: a limit amend cancels first, so a replacement outside MEXC's published
//! `bidLimitPriceRate`/`askLimitPriceRate` band would lose the order. The band is checked
//! before the cancel. The docs do not name the reference price (the ticker's maxBidPrice
//! suggests index), so only a price outside the band for every fresh reference (last 60000,
//! fair 60001, index 59999) is refused.
mod support;
use safe_cex_engine::{Action, Command, Event, Notice, Outcome};
use support::*;

const BUY: &str = r#"{"channel":"push.personal.order","data":{"orderId":"buy","symbol":"BTC_USDT","side":1,"orderType":1,"vol":60,"dealVol":0,"price":59000,"state":2}}"#;
const SELL: &str = r#"{"channel":"push.personal.order","data":{"orderId":"sell","symbol":"BTC_USDT","side":3,"orderType":1,"vol":60,"dealVol":0,"price":61000,"state":2}}"#;

fn banded(rate: &str) -> String {
    MARKETS.replace(
        "\"takerFeeRate\":0.0002",
        &format!("\"takerFeeRate\":0.0002,{rate}"),
    )
}

fn engine(markets: &str, order: &str) -> TestEngine {
    let (mut e, socket, reads, _) = private_started_with_markets(markets);
    for r in reads {
        response(&mut e, &r, r#"{"success":true,"code":0,"data":[]}"#);
    }
    ws(&mut e, socket, order);
    e.drain_actions().for_each(drop);
    e
}

fn amend(e: &mut TestEngine, id: &str, price: Option<f64>, amount: Option<f64>) -> Vec<Action> {
    amend_at(e, 300.0, id, price, amount)
}

fn amend_at(
    e: &mut TestEngine,
    now: f64,
    id: &str,
    price: Option<f64>,
    amount: Option<f64>,
) -> Vec<Action> {
    e.handle(
        now,
        Event::Command(Command::AmendOrder {
            command: 1,
            id: id.into(),
            price,
            amount,
        }),
    );
    e.drain_actions().collect()
}

fn refusal(actions: &[Action]) -> Option<&safe_cex_engine::VenueError> {
    actions.iter().find_map(|a| match a {
        Action::Notice(Notice::CommandFailed { error, .. }) => Some(error),
        _ => None,
    })
}

fn sent(actions: &[Action]) -> Vec<&safe_cex_engine::HttpRequest> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Http(r) => Some(r),
            _ => None,
        })
        .collect()
}

const RATES: &str = r#""bidLimitPriceRate":0.1,"askLimitPriceRate":0.1"#;

#[test]
fn a_buy_above_the_band_for_every_reference_is_refused_before_the_cancel() {
    let mut e = engine(&banded(RATES), BUY);
    let actions = amend(&mut e, "buy", Some(66100.0), None);
    assert!(sent(&actions).is_empty(), "{actions:?}");
    let error = refusal(&actions).expect("refused");
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert_eq!(
        error.message,
        "Your BTCUSDT order was not changed: a buy limit above 66001.1 is outside MEXC's 10% price band"
    );
    assert_eq!(e.store().order("buy").unwrap().price, 59000.0);
}

#[test]
fn a_buy_inside_the_band_for_one_reference_still_cancels_and_replaces() {
    // 66000 is above index × 1.1 (65998.9) but inside fair × 1.1 (66001.1).
    let mut e = engine(&banded(RATES), BUY);
    let actions = amend(&mut e, "buy", Some(66000.0), None);
    assert!(refusal(&actions).is_none(), "{actions:?}");
    let requests = sent(&actions);
    assert!(requests[0].url.ends_with("/order/cancel"), "{requests:?}");
}

#[test]
fn a_sell_below_the_band_for_every_reference_is_refused_before_the_cancel() {
    let mut e = engine(&banded(RATES), SELL);
    let actions = amend(&mut e, "sell", Some(53900.0), None);
    assert!(sent(&actions).is_empty(), "{actions:?}");
    let error = refusal(&actions).expect("refused");
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert_eq!(
        error.message,
        "Your BTCUSDT order was not changed: a sell limit below 53999.1 is outside MEXC's 10% price band"
    );
}

#[test]
fn a_resize_of_an_order_resting_outside_the_band_is_refused_before_the_cancel() {
    // A resize is checked at the order's own price.
    let mut e = engine(
        &banded(RATES),
        &SELL.replace("\"price\":61000", "\"price\":50000"),
    );
    let actions = amend(&mut e, "sell", None, Some(40.0));
    assert!(sent(&actions).is_empty(), "{actions:?}");
    assert_eq!(
        refusal(&actions).expect("refused").outcome,
        Some(Outcome::NotSent)
    );
}

#[test]
fn each_side_uses_its_own_rate() {
    let rates = r#""bidLimitPriceRate":0.2,"askLimitPriceRate":0.05"#;
    let mut e = engine(&banded(rates), BUY);
    let actions = amend(&mut e, "buy", Some(70000.0), None);
    assert!(refusal(&actions).is_none(), "{actions:?}");
    let mut e = engine(&banded(rates), SELL);
    let actions = amend(&mut e, "sell", Some(56000.0), None);
    assert!(sent(&actions).is_empty(), "{actions:?}");
    assert!(refusal(&actions).is_some());
}

#[test]
fn without_a_published_band_nothing_is_guessed() {
    let mut e = engine(MARKETS, BUY);
    let actions = amend(&mut e, "buy", Some(90000.0), None);
    assert!(refusal(&actions).is_none(), "{actions:?}");
    assert!(sent(&actions)[0].url.ends_with("/order/cancel"));
}

#[test]
fn a_bracketed_limit_outside_the_band_is_refused_before_its_inspection_read() {
    let bracketed = BUY.replace(
        "\"state\":2",
        "\"state\":2,\"stopLossPrice\":55000,\"takeProfitPrice\":65000,\"lossTrend\":3,\"profitTrend\":2",
    );
    let mut e = engine(&banded(RATES), &bracketed);
    assert_eq!(e.store().order("buy").unwrap().stop_loss, Some(55000.0));
    let actions = amend(&mut e, "buy", Some(66100.0), None);
    assert!(sent(&actions).is_empty(), "{actions:?}");
    assert_eq!(
        refusal(&actions).expect("refused").outcome,
        Some(Outcome::NotSent)
    );
}

#[test]
fn the_tick_rounded_price_is_the_one_checked() {
    // Ceiling 66001.1 at a 0.1 tick: 66001.14 is sent as 66001.1, 66001.16 as 66001.2.
    let mut e = engine(&banded(RATES), BUY);
    let actions = amend(&mut e, "buy", Some(66001.14), None);
    assert!(refusal(&actions).is_none(), "{actions:?}");
    let mut e = engine(&banded(RATES), BUY);
    let actions = amend(&mut e, "buy", Some(66001.16), None);
    assert!(sent(&actions).is_empty(), "{actions:?}");
    assert!(refusal(&actions).is_some());
}

#[test]
fn stale_quotes_never_refuse() {
    // The startup quotes are more than five seconds old: the market may have moved.
    let mut e = engine(&banded(RATES), BUY);
    let actions = amend_at(&mut e, 10_000.0, "buy", Some(70000.0), None);
    assert!(refusal(&actions).is_none(), "{actions:?}");
    assert!(sent(&actions)[0].url.ends_with("/order/cancel"));
}

#[test]
fn a_price_exactly_on_the_band_edge_is_not_refused() {
    // 1.13 × 1.1 is 1.2429999999999999 in f64; the tick-rounded 1.243 is on the edge.
    let markets = banded(RATES).replace("\"priceUnit\":0.1", "\"priceUnit\":0.001");
    let (mut e, socket, reads, _, _, public) = private_started_with_public(&markets);
    for r in reads {
        response(&mut e, &r, r#"{"success":true,"code":0,"data":[]}"#);
    }
    ws(&mut e, socket, BUY);
    let public = public.expect("public socket");
    e.handle(9_000.0, Event::WsOpened { socket: public });
    e.handle(
        9_000.0,
        Event::WsMessage {
            socket: public,
            text: r#"{"channel":"push.tickers","data":[{"symbol":"BTC_USDT","lastPrice":1.13,"fairPrice":1.13,"indexPrice":1.13}]}"#,
        },
    );
    e.drain_actions().for_each(drop);
    let actions = amend_at(&mut e, 9_100.0, "buy", Some(1.243), None);
    assert!(refusal(&actions).is_none(), "{actions:?}");
    let actions_sell = {
        let mut e = engine(&banded(RATES), SELL);
        // 59999 × 0.9 = 53999.1: a sell on the floor is not refused either.
        amend(&mut e, "sell", Some(53999.1), None)
    };
    assert!(refusal(&actions_sell).is_none(), "{actions_sell:?}");
}

#[test]
fn without_a_fresh_index_nothing_is_refused() {
    // Only `last` is fresh (50000): its band would refuse 60000, but the band is on the index.
    let (mut e, socket, reads, _, _, public) = private_started_with_public(&banded(RATES));
    for r in reads {
        response(&mut e, &r, r#"{"success":true,"code":0,"data":[]}"#);
    }
    ws(&mut e, socket, BUY);
    let public = public.expect("public socket");
    e.handle(9_000.0, Event::WsOpened { socket: public });
    e.handle(
        9_000.0,
        Event::WsMessage {
            socket: public,
            text: r#"{"channel":"push.tickers","data":[{"symbol":"BTC_USDT","lastPrice":50000}]}"#,
        },
    );
    e.drain_actions().for_each(drop);
    let actions = amend_at(&mut e, 9_100.0, "buy", Some(60000.0), None);
    assert!(refusal(&actions).is_none(), "{actions:?}");
    assert!(sent(&actions)[0].url.ends_with("/order/cancel"));
}

#[test]
fn a_resize_through_a_bracket_leg_alias_is_checked_at_the_parents_price() {
    // A leg resize cancels the parent and re-places it at its own price, here past the band.
    let bracketed = BUY.replace("\"price\":59000", "\"price\":67000").replace(
        "\"state\":2",
        "\"state\":2,\"stopLossPrice\":55000,\"takeProfitPrice\":70000,\"lossTrend\":3,\"profitTrend\":2",
    );
    let mut e = engine(&banded(RATES), &bracketed);
    let actions = amend(&mut e, "buy__sl", None, Some(40.0));
    assert!(sent(&actions).is_empty(), "{actions:?}");
    assert_eq!(
        refusal(&actions).expect("refused").outcome,
        Some(Outcome::NotSent)
    );
    // A price-only leg edit is MEXC's native modify and is not checked.
    let mut e = engine(&banded(RATES), &bracketed);
    let actions = amend(&mut e, "buy__sl", Some(56000.0), None);
    assert!(refusal(&actions).is_none(), "{actions:?}");
}
