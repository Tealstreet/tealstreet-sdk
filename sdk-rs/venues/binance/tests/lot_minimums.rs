//! Futures market limits merge LOT_SIZE and MARKET_LOT_SIZE minQty; MARKET_LOT_SIZE
//! binds market orders only, so the engine's minimum check holds other kinds to LOT_SIZE.
mod support;
use safe_cex_engine::{Command, Event, Method};
use safe_cex_venue_binance::Variant;
use support::{Harness, Options};

fn ready() -> Harness {
    let mut h = Harness::started(Options {
        variant: Variant::UsdM,
        key: Some("fixture-key".into()),
        secret: Some("fixture-seed".into()),
        ..Options::default()
    });
    h.respond("/fapi/v1/exchangeInfo", 200, r#"{"symbols":[{"symbol":"BTCUSDT","status":"TRADING","baseAsset":"BTC","quoteAsset":"USDT","marginAsset":"USDT","contractType":"PERPETUAL","filters":[{"filterType":"PRICE_FILTER","tickSize":"0.1"},{"filterType":"LOT_SIZE","stepSize":"1","minQty":"1","maxQty":"50"},{"filterType":"MARKET_LOT_SIZE","stepSize":"1","minQty":"3","maxQty":"50"}]}]}"#);
    h.respond("/fapi/v1/ticker/24hr", 200, support::DAILY);
    h.respond("/fapi/v1/ticker/bookTicker", 200, support::BOOK_TICKERS);
    h.respond("/fapi/v1/premiumIndex", 200, support::PREMIUM);
    h.requests.clear();
    h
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
