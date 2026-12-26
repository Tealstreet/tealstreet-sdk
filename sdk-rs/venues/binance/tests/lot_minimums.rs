//! Futures market limits merge LOT_SIZE and MARKET_LOT_SIZE minQty; MARKET_LOT_SIZE
//! binds market orders only, so the engine's minimum check holds other kinds to LOT_SIZE.
mod support;
use safe_cex_engine::{Command, Event, Method};
use safe_cex_venue_binance::Variant;
use support::{Harness, Options};

/// One perpetual row; `lot` and `market` are the LOT_SIZE / MARKET_LOT_SIZE minQty,
/// omitted when `None`.
fn row(symbol: &str, tick: &str, lot: Option<&str>, market: Option<&str>) -> String {
    let min = |qty: Option<&str>| qty.map_or_else(String::new, |q| format!(r#","minQty":"{q}""#));
    format!(
        r#"{{"symbol":"{symbol}","status":"TRADING","baseAsset":"BTC","quoteAsset":"USDT","marginAsset":"USDT","contractType":"PERPETUAL","filters":[{{"filterType":"PRICE_FILTER","tickSize":"{tick}"}},{{"filterType":"LOT_SIZE","stepSize":"1"{}, "maxQty":"50"}},{{"filterType":"MARKET_LOT_SIZE","stepSize":"1"{},"maxQty":"50"}}]}}"#,
        min(lot),
        min(market)
    )
}

/// A malformed row: discovery keeps the valid rows and retries the read.
const MALFORMED: &str = r#"{"symbol":7}"#;

fn ready_with(rows: &[String]) -> Harness {
    let mut h = Harness::started(Options {
        variant: Variant::UsdM,
        key: Some("fixture-key".into()),
        secret: Some("fixture-seed".into()),
        ..Options::default()
    });
    let info = format!(r#"{{"symbols":[{}]}}"#, rows.join(","));
    h.respond("/fapi/v1/exchangeInfo", 200, &info);
    h.respond("/fapi/v1/ticker/24hr", 200, support::DAILY);
    h.respond("/fapi/v1/ticker/bookTicker", 200, support::BOOK_TICKERS);
    h.respond("/fapi/v1/premiumIndex", 200, support::PREMIUM);
    h.requests.clear();
    h
}

fn ready() -> Harness {
    ready_with(&[row("BTCUSDT", "0.1", Some("1"), Some("3"))])
}

/// The discovery retry after a partial catalogue, answered with `rows`.
fn reread(h: &mut Harness, rows: &[String]) {
    h.advance(60_000.0);
    let info = format!(r#"{{"symbols":[{}]}}"#, rows.join(","));
    h.respond("/fapi/v1/exchangeInfo", 200, &info);
    h.requests.clear();
}

fn place(h: &mut Harness, order: &str) {
    h.event(Event::Command(Command::PlaceOrders {
        command: 77,
        orders: serde_json::from_str(&format!("[{order}]")).unwrap(),
    }));
}

fn refusal(h: &Harness) -> String {
    let error = h.result(77).expect("a terminal").clone().unwrap_err();
    assert!(
        h.requests
            .iter()
            .all(|request| request.method == Method::Get),
        "nothing sent: {:?}",
        h.requests
    );
    error
}

#[test]
fn a_limit_order_at_the_lot_size_minimum_is_sent_below_the_market_lot_minimum() {
    let mut h = ready();
    place(
        &mut h,
        r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":2,"price":100}"#,
    );
    let sent = h.take("/fapi/v1/order");
    assert_eq!(sent.method, Method::Post);
    assert!(sent.url.contains("quantity=2&"), "{}", sent.url);
}

#[test]
fn a_market_order_below_the_market_lot_minimum_is_refused_before_sending() {
    let mut h = ready();
    place(
        &mut h,
        r#"{"symbol":"BTCUSDT","type":"market","side":"buy","amount":2}"#,
    );
    let error = refusal(&h);
    assert!(
        error.contains("Order size 2 BTC is below Binance's minimum of 3 BTC."),
        "{error}"
    );
}

#[test]
fn a_limit_order_rounding_below_one_lot_is_still_refused() {
    let mut h = ready();
    place(
        &mut h,
        r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":0.4,"price":100}"#,
    );
    let error = refusal(&h);
    assert!(
        error.contains("Order size 0.4 BTC is below Binance's minimum of 1 BTC."),
        "{error}"
    );
}

fn limit_of_two_is_sent(h: &mut Harness) {
    place(
        h,
        r#"{"symbol":"BTCUSDT","type":"limit","side":"buy","amount":2,"price":100}"#,
    );
    let sent = h.take("/fapi/v1/order");
    assert!(sent.url.contains("quantity=2&"), "{}", sent.url);
}

#[test]
fn a_reread_without_a_lot_size_minimum_clears_the_cached_one() {
    let mut h = ready_with(&[
        row("BTCUSDT", "0.1", Some("3"), Some("3")),
        MALFORMED.into(),
    ]);
    reread(&mut h, &[row("BTCUSDT", "0.1", None, None)]);
    limit_of_two_is_sent(&mut h);
}

#[test]
fn a_rejected_reread_row_does_not_replace_the_lot_size_minimum() {
    let mut h = ready_with(&[
        row("BTCUSDT", "0.1", Some("1"), Some("3")),
        MALFORMED.into(),
    ]);
    // tickSize 0 is not tradable: the row is skipped and the stored market kept.
    reread(
        &mut h,
        &[
            row("BTCUSDT", "0", Some("10"), Some("10")),
            row("ETHUSDT", "0.1", Some("1"), Some("1")),
        ],
    );
    limit_of_two_is_sent(&mut h);
}

#[test]
fn every_order_kind_carries_the_minimum_order_value() {
    let row = row("BTCUSDT", "0.1", Some("1"), Some("3")).replace(
        r#""filters":["#,
        r#""filters":[{"filterType":"MIN_NOTIONAL","notional":"5"},"#,
    );
    let h = ready_with(&[row]);
    let market = h.engine.store().market("BTCUSDT").unwrap();
    for kind in [
        safe_cex_engine::model::OrderType::Market,
        safe_cex_engine::model::OrderType::Limit,
    ] {
        assert_eq!(h.engine.order_minimum(market, kind).value, 5.0, "{kind:?}");
    }
}
