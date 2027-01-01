//! TEAL-29: a limit amend cancels first, so a replacement past MEXC's limit-price band
//! would lose the order. The band MEXC enforces is read live from its ticker
//! (`maxBidPrice`/`minAskPrice`) just before the cancel, and a price past it is refused.
mod support;
use safe_cex_engine::{Action, Command, Event, HttpRequest, Notice, Outcome, Response};
use support::*;

const BUY: &str = r#"{"channel":"push.personal.order","data":{"orderId":"buy","symbol":"BTC_USDT","side":1,"orderType":1,"vol":60,"dealVol":0,"price":59000,"stopLossPrice":0,"takeProfitPrice":0,"state":2}}"#;
const SELL: &str = r#"{"channel":"push.personal.order","data":{"orderId":"sell","symbol":"BTC_USDT","side":3,"orderType":1,"vol":60,"dealVol":0,"price":61000,"stopLossPrice":0,"takeProfitPrice":0,"state":2}}"#;
const RATES: &str = r#""bidLimitPriceRate":0.1,"askLimitPriceRate":0.1"#;
/// MEXC's live ticker reply, trimmed: index 59999 at a 0.1 rate.
const BAND: &str = r#"{"success":true,"code":0,"data":{"symbol":"BTC_USDT","lastPrice":60000,"fairPrice":60001,"indexPrice":59999,"maxBidPrice":65998.9,"minAskPrice":53999.1}}"#;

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
    e.handle(
        300.0,
        Event::Command(Command::AmendOrder {
            command: 1,
            id: id.into(),
            price,
            amount,
        }),
    );
    e.drain_actions().collect()
}

fn reply(e: &mut TestEngine, request: &HttpRequest, status: u16, body: &str) -> Vec<Action> {
    e.handle(
        400.0,
        Event::HttpResponse {
            request: request.id,
            response: Response {
                status,
                headers: "",
                body,
            },
        },
    );
    e.drain_actions().collect()
}

fn refusal(actions: &[Action]) -> Option<&safe_cex_engine::VenueError> {
    actions.iter().find_map(|a| match a {
        Action::Notice(Notice::CommandFailed { error, .. }) => Some(error),
        _ => None,
    })
}

fn sent(actions: &[Action]) -> Vec<&HttpRequest> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Http(r) => Some(r),
            _ => None,
        })
        .collect()
}

/// The amend's first request: the band read, for BTC_USDT.
fn band_read(actions: &[Action]) -> HttpRequest {
    let requests = sent(actions);
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert!(
        requests[0].url.contains("/api/v1/contract/ticker")
            && requests[0].url.contains("symbol=BTC_USDT"),
        "{}",
        requests[0].url
    );
    requests[0].clone()
}

#[test]
fn a_buy_past_the_live_maximum_is_refused_before_the_cancel() {
    let mut e = engine(&banded(RATES), BUY);
    let read = band_read(&amend(&mut e, "buy", Some(66000.0), None));
    let actions = reply(&mut e, &read, 200, BAND);
    assert!(sent(&actions).is_empty(), "{actions:?}");
    let error = refusal(&actions).expect("refused");
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert_eq!(
        error.message,
        "Your BTCUSDT order was not changed: a buy limit at 66000 is past MEXC's maximum buying price of 65998.9"
    );
    assert_eq!(e.store().order("buy").unwrap().price, 59000.0);
}

#[test]
fn a_buy_on_the_live_maximum_is_cancelled_and_replaced() {
    let mut e = engine(&banded(RATES), BUY);
    let read = band_read(&amend(&mut e, "buy", Some(65998.9), None));
    let actions = reply(&mut e, &read, 200, BAND);
    assert!(refusal(&actions).is_none(), "{actions:?}");
    assert!(sent(&actions)[0].url.ends_with("/order/cancel"));
}

#[test]
fn a_sell_past_the_live_minimum_is_refused_before_the_cancel() {
    let mut e = engine(&banded(RATES), SELL);
    let read = band_read(&amend(&mut e, "sell", Some(53999.0), None));
    let actions = reply(&mut e, &read, 200, BAND);
    assert!(sent(&actions).is_empty(), "{actions:?}");
    let error = refusal(&actions).expect("refused");
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert_eq!(
        error.message,
        "Your BTCUSDT order was not changed: a sell limit at 53999 is past MEXC's minimum selling price of 53999.1"
    );
}

#[test]
fn the_tick_rounded_price_is_the_one_checked() {
    // A 0.1 tick: 65998.94 is sent as 65998.9, 65998.96 as 65999.
    let mut e = engine(&banded(RATES), BUY);
    let read = band_read(&amend(&mut e, "buy", Some(65998.94), None));
    assert!(refusal(&reply(&mut e, &read, 200, BAND)).is_none());
    let mut e = engine(&banded(RATES), BUY);
    let read = band_read(&amend(&mut e, "buy", Some(65998.96), None));
    assert!(refusal(&reply(&mut e, &read, 200, BAND)).is_some());
}

#[test]
fn a_resize_is_checked_at_the_orders_own_price() {
    let mut e = engine(&banded(RATES), BUY);
    let read = band_read(&amend(&mut e, "buy", None, Some(40.0)));
    let past = BAND.replace("65998.9", "58000");
    let actions = reply(&mut e, &read, 200, &past);
    assert!(sent(&actions).is_empty(), "{actions:?}");
    assert!(refusal(&actions).is_some());
}

#[test]
fn an_unreadable_band_refuses_without_cancelling() {
    for (status, body) in [
        (
            200,
            r#"{"success":false,"code":1001,"message":"Contract does not exist"}"#,
        ),
        (
            200,
            r#"{"success":true,"code":0,"data":{"symbol":"BTC_USDT"}}"#,
        ),
        (503, ""),
    ] {
        let mut e = engine(&banded(RATES), BUY);
        let read = band_read(&amend(&mut e, "buy", Some(60000.0), None));
        let actions = reply(&mut e, &read, status, body);
        assert!(sent(&actions).is_empty(), "{body}: {actions:?}");
        let error = refusal(&actions).expect("refused");
        assert_eq!(error.outcome, Some(Outcome::NotSent), "{body}");
        assert_eq!(
            error.message,
            "Your BTCUSDT order was not changed: MEXC's price limits couldn't be read. Try again."
        );
    }
}

#[test]
fn a_band_read_lost_in_transit_sends_no_cancel() {
    let mut e = engine(&banded(RATES), BUY);
    let read = band_read(&amend(&mut e, "buy", Some(60000.0), None));
    e.handle(
        400.0,
        Event::HttpFailed {
            request: read.id,
            error: "network down",
        },
    );
    let actions: Vec<_> = e.drain_actions().collect();
    assert!(sent(&actions).is_empty(), "{actions:?}");
    let error = refusal(&actions).expect("refused");
    assert_eq!(error.outcome, Some(Outcome::NotSent));
    assert_eq!(
        error.message,
        "Your BTCUSDT order was not changed: MEXC's price limits couldn't be read. Try again."
    );
}

#[test]
fn each_side_reads_its_own_edge() {
    let mut e = engine(&banded(RATES), SELL);
    let read = band_read(&amend(&mut e, "sell", Some(56000.0), None));
    let raised = BAND.replace("53999.1", "57000");
    assert!(refusal(&reply(&mut e, &read, 200, &raised)).is_some());
}

#[test]
fn without_a_published_rate_no_band_is_read() {
    let mut e = engine(MARKETS, BUY);
    let actions = amend(&mut e, "buy", Some(90000.0), None);
    assert!(sent(&actions)[0].url.ends_with("/order/cancel"));
}

fn bracketed(order: &str) -> String {
    order.replace(
        "\"stopLossPrice\":0,\"takeProfitPrice\":0,\"state\":2",
        "\"state\":2,\"stopLossPrice\":55000,\"takeProfitPrice\":70000,\"lossTrend\":3,\"profitTrend\":2",
    )
}

/// A bracketed limit's inspection read, answered with the order still resting.
fn inspect(e: &mut TestEngine, actions: &[Action]) -> Vec<Action> {
    let requests = sent(actions);
    assert!(requests[0].url.ends_with("/order/get/buy"), "{requests:?}");
    reply(
        e,
        requests[0],
        200,
        r#"{"success":true,"code":0,"data":{"orderId":"buy","symbol":"BTC_USDT","side":1,"orderType":1,"vol":60,"dealVol":0,"price":59000,"state":2,"stopLossPrice":55000,"takeProfitPrice":70000,"lossTrend":3,"profitTrend":2}}"#,
    )
}

#[test]
fn a_bracketed_limit_reads_the_band_before_its_cancel() {
    let mut e = engine(&banded(RATES), &bracketed(BUY));
    let actions = amend(&mut e, "buy", Some(66000.0), None);
    let read = band_read(&inspect(&mut e, &actions));
    let actions = reply(&mut e, &read, 200, BAND);
    assert!(sent(&actions).is_empty(), "{actions:?}");
    assert_eq!(
        refusal(&actions).expect("refused").outcome,
        Some(Outcome::NotSent)
    );
}

#[test]
fn a_resize_through_a_bracket_leg_alias_reads_the_band_at_the_parents_price() {
    let mut e = engine(&banded(RATES), &bracketed(BUY));
    let actions = amend(&mut e, "buy__sl", None, Some(40.0));
    let read = band_read(&inspect(&mut e, &actions));
    let past = BAND.replace("65998.9", "58000");
    let actions = reply(&mut e, &read, 200, &past);
    assert!(sent(&actions).is_empty(), "{actions:?}");
    assert!(refusal(&actions).is_some());
}

#[test]
fn a_price_only_leg_edit_is_the_native_modify_and_reads_no_band() {
    let mut e = engine(&banded(RATES), &bracketed(BUY));
    let actions = amend(&mut e, "buy__sl", Some(56000.0), None);
    let next = inspect(&mut e, &actions);
    assert!(
        sent(&next)
            .iter()
            .all(|r| !r.url.contains("contract/ticker")),
        "{next:?}"
    );
}

#[test]
fn one_tick_past_the_edge_is_refused_on_a_fine_tick() {
    // A 1e-8 tick on a 100 edge: a relative allowance would let 100.00000001 through.
    let markets = banded(RATES).replace("\"priceUnit\":0.1", "\"priceUnit\":0.00000001");
    let fine = BUY.replace("\"price\":59000", "\"price\":90");
    let edge = r#"{"success":true,"code":0,"data":{"maxBidPrice":100,"minAskPrice":80}}"#;
    let mut e = engine(&markets, &fine);
    let read = band_read(&amend(&mut e, "buy", Some(100.00000001), None));
    assert!(refusal(&reply(&mut e, &read, 200, edge)).is_some());
    let mut e = engine(&markets, &fine);
    let read = band_read(&amend(&mut e, "buy", Some(100.0), None));
    assert!(refusal(&reply(&mut e, &read, 200, edge)).is_none());
    let fine = SELL.replace("\"price\":61000", "\"price\":90");
    let mut e = engine(&markets, &fine);
    let read = band_read(&amend(&mut e, "sell", Some(79.99999999), None));
    assert!(refusal(&reply(&mut e, &read, 200, edge)).is_some());
    let mut e = engine(&markets, &fine);
    let read = band_read(&amend(&mut e, "sell", Some(80.0), None));
    assert!(refusal(&reply(&mut e, &read, 200, edge)).is_none());
}
