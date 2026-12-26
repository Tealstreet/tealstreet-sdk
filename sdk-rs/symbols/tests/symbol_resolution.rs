//! Runs the shared symbol-resolution fixture (TEAL-569). The TS parity copy runs the
//! same file in `packages/safe-cex/src/utils/symbolResolver.test.ts`.
use safe_cex_symbols::{
    MarketFacts, MatchStep, ResolveRefusal, VENUES, base_quote, from_binance, named_market,
    resolve_market, to_binance, tradingview_symbol,
};
use serde_json::{Value, json};

fn fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/symbol-resolution.json")).unwrap()
}

fn exchange(row: &Value) -> &str {
    let venue = row["exchange"].as_str().unwrap();
    // A `refused` row names an unknown exchange on purpose.
    assert!(
        VENUES.contains(&venue) != (row["refused"] == "unknownExchange"),
        "{row}"
    );
    venue
}

fn rows<'a>(fixture: &'a Value, key: &str) -> &'a Vec<Value> {
    let rows = fixture[key].as_array().unwrap();
    assert!(!rows.is_empty(), "{key} has no rows");
    rows
}

fn facts(m: &Value) -> MarketFacts<'_> {
    let flag = |k: &str| m[k].as_bool();
    MarketFacts {
        id: m["id"].as_str().unwrap(),
        symbol: m["symbol"].as_str().unwrap(),
        base: m["base"].as_str().unwrap(),
        quote: m["quote"].as_str().unwrap(),
        active: m["active"].as_bool().unwrap_or(true),
        read_only: flag("isReadOnly").unwrap_or(false),
        spot: flag("isSpot"),
        inverse: flag("isInverse"),
        expiring: flag("isExpiring"),
        volume_24h: m["volume24h"].as_f64(),
    }
}

#[test]
fn venue_to_canonical() {
    let fixture = fixture();
    for row in rows(&fixture, "venueToCanonical") {
        let actual = to_binance(row["symbol"].as_str().unwrap(), exchange(row));
        assert_eq!(actual, row["canonical"].as_str().unwrap(), "{row}");
    }
}

#[test]
fn canonical_to_venue() {
    let fixture = fixture();
    for row in rows(&fixture, "canonicalToVenue") {
        let actual = from_binance(row["canonical"].as_str().unwrap(), exchange(row));
        assert_eq!(actual, row["symbol"].as_str().unwrap(), "{row}");
    }
}

#[test]
fn base_and_quote() {
    let fixture = fixture();
    for row in rows(&fixture, "baseQuote") {
        let venue = (!row["exchange"].is_null()).then(|| exchange(row));
        let actual = base_quote(row["symbol"].as_str().unwrap(), venue);
        assert_eq!(actual.base, row["base"].as_str().unwrap(), "{row}");
        assert_eq!(actual.quote.as_deref(), row["quote"].as_str(), "{row}");
    }
}

#[test]
fn tradingview_symbols() {
    let fixture = fixture();
    for row in rows(&fixture, "tradingViewSymbol") {
        let actual = tradingview_symbol(exchange(row), &facts(&row["market"]));
        assert_eq!(actual.as_deref(), row["tv"].as_str(), "{row}");
    }
}

#[test]
fn resolve() {
    let fixture = fixture();
    for row in rows(&fixture, "resolve") {
        let set = &fixture["marketSets"][row["markets"].as_str().unwrap()];
        let markets: Vec<MarketFacts<'_>> = set.as_array().unwrap().iter().map(facts).collect();
        let input = row["input"].as_str().unwrap();
        let result = resolve_market(input, exchange(row), &markets, row["defaultQuote"].as_str());
        let refused = result.as_ref().err().map(|refusal| match refusal {
            ResolveRefusal::UnknownExchange { exchange } => {
                assert_eq!(exchange, row["exchange"].as_str().unwrap(), "{row}");
                "unknownExchange"
            }
            ResolveRefusal::NoMatch { input: named } => {
                assert_eq!(named, input, "{row}");
                "noMatch"
            }
        });
        assert_eq!(
            refused,
            row["refused"]
                .as_str()
                .or(row["symbol"].is_null().then_some("noMatch")),
            "{row}"
        );
        let actual = result.ok();
        let symbol = actual.map(|r| markets[r.index].symbol);
        assert_eq!(symbol, row["symbol"].as_str(), "{row}");
        if let Some(id) = row["id"].as_str() {
            assert_eq!(actual.map(|r| markets[r.index].id), Some(id), "{row}");
        }
        let step = actual.map(|r| match r.step {
            MatchStep::Exact => "exact",
            MatchStep::TradingView => "tradingView",
            MatchStep::Canonical => "canonical",
            MatchStep::BaseQuote => "baseQuote",
        });
        assert_eq!(step, row["step"].as_str(), "{row}");
    }
}

fn named<'a>(fixture: &'a Value, venue: &str, markets: &str, input: &str) -> Option<&'a str> {
    let rows = fixture["markets"][markets].as_array().unwrap();
    let facts: Vec<_> = rows.iter().map(facts).collect();
    named_market(input, venue, &facts).map(|hit| facts[hit.index].symbol)
}

/// An unattended order's symbol names one market or none (TEAL-656).
#[test]
fn a_named_market_is_never_another_quote_product_or_exchange() {
    let market = |symbol: &str, base: &str, quote: &str| json!({"id": symbol, "symbol": symbol, "base": base, "quote": quote});
    let fixture = json!({"markets": {
        "bybit": [
            market("BTCUSDT", "BTC", "USDT"),
            market("BTCPERP", "BTC", "USDC"),
            {"id": "BTCUSD", "symbol": "BTCUSD", "base": "BTC", "quote": "USD", "isInverse": true},
            market("BTCUSDT-26MAR27", "BTC", "USDT"),
            market("ETHPERP", "ETH", "USDC"),
            market("SOLUSDT", "SOL", "USDT"),
            market("1000PEPEUSDT", "1000PEPE", "USDT"),
        ],
        "spot": [market("SOLUSDT", "SOL", "USDT")],
        "hyperliquid": [
            {"id": "BTC", "symbol": "BTC-PERP", "base": "BTC", "quote": "USDC"},
            {"id": "kPEPE", "symbol": "KPEPE-PERP", "base": "kPEPE", "quote": "USDC"},
            {"id": "hyna:BTC", "symbol": "HYNA|BTC-PERP", "base": "BTC", "quote": "USDC"},
            {"id": "xyz:TSLA", "symbol": "XYZ|TSLA-PERP", "base": "TSLA", "quote": "USDC"},
        ],
        "kraken": [
            {"id": "PF_XBTUSD", "symbol": "PF_XBTUSD", "base": "XBT", "quote": "USD"},
            {"id": "PI_XBTUSD", "symbol": "PI_XBTUSD", "base": "XBT", "quote": "USD", "isInverse": true},
        ],
    }});
    for (venue, markets, input, expected) in [
        ("bybit", "bybit", "BTCUSDT", Some("BTCUSDT")),
        ("bybit", "bybit", "BTCUSDT.P", Some("BTCUSDT")),
        ("bybit", "bybit", "bybit:btcusdt.p", Some("BTCUSDT")),
        ("bybit", "bybit", "BTC/USDT:USDT", Some("BTCUSDT")),
        ("bybit", "bybit", "BTC-USDT", Some("BTCUSDT")),
        ("bybit", "bybit", "BTCUSD.P", Some("BTCUSD")),
        ("bybit", "bybit", "BTC/USD:BTC", Some("BTCUSD")),
        ("bybit", "bybit", "BTCUSDC.P", Some("BTCPERP")),
        ("bybit", "bybit", "BTCUSDT-26MAR27", Some("BTCUSDT-26MAR27")),
        // One listing of that base: there is no other market it could be.
        ("bybit", "bybit", "SOL", Some("SOLUSDT")),
        // Another exchange.
        ("bybit", "bybit", "BINANCE:BTCUSDT.P", None),
        ("bybit", "bybit", "FX:BTCUSDT.P", None),
        ("bybit", "bybit", "XYZ:BTCUSDT", None),
        // Another quote.
        ("bybit", "bybit", "ETHUSDT", None),
        ("bybit", "bybit", "ETHUSDT.P", None),
        ("bybit", "bybit", "SOLUSDC", None),
        ("bybit", "bybit", "SOLUSD.P", None),
        ("bybit", "bybit", "SOL/USDC:USDC", None),
        ("bybit", "bybit", "SOL/USDT:USDC", None),
        // Another product.
        ("bybit", "bybit", "BYBIT:SOLUSDT", None),
        ("bybit", "bybit", "BTCUSDT.PI", None),
        ("bybit", "bybit", "BTC/USDT:BTC", None),
        ("bybitspot", "spot", "SOLUSDT.P", None),
        ("bybitspot", "spot", "SOL-PERP", None),
        ("bybitspot", "spot", "BYBIT:SOLUSDT", Some("SOLUSDT")),
        // An expiry, or a contract multiple, that is not the listed one.
        ("bybit", "bybit", "BTCUSDT-25JUN27", None),
        ("bybit", "bybit", "BTCUSDTH27", None),
        ("bybit", "bybit", "PEPEUSDT", None),
        // Several listings fit.
        ("bybit", "bybit", "BTC", None),
        ("bybit", "bybit", "BTC-PERP", None),
        ("kraken", "kraken", "BTCUSD", None),
        ("kraken", "kraken", "BTCUSD.PM", Some("PF_XBTUSD")),
        ("kraken", "kraken", "KRAKEN:BTCUSD.PI", Some("PI_XBTUSD")),
        ("hyperliquid", "hyperliquid", "BTC", Some("BTC-PERP")),
        ("hyperliquid", "hyperliquid", "BTCUSDC", Some("BTC-PERP")),
        (
            "hyperliquid",
            "hyperliquid",
            "HYPERLIQUID:BTCUSDC.P",
            Some("BTC-PERP"),
        ),
        (
            "hyperliquid",
            "hyperliquid",
            "HYPERLIQUID:KPEPEUSDC.P",
            Some("KPEPE-PERP"),
        ),
        ("hyperliquid", "hyperliquid", "BTCUSDT.P", None),
        ("hyperliquid", "hyperliquid", "BTCUSD", None),
        ("hyperliquid", "hyperliquid", "HYPERLIQUID:BTCUSDC", None),
        (
            "hyperliquid",
            "hyperliquid",
            "hyna:BTC",
            Some("HYNA|BTC-PERP"),
        ),
        (
            "hyperliquid",
            "hyperliquid",
            "HIP3XYZ:TSLAUSDC.P",
            Some("XYZ|TSLA-PERP"),
        ),
        (
            "hyperliquid",
            "hyperliquid",
            "XYZ:TSLA-PERP",
            Some("XYZ|TSLA-PERP"),
        ),
        ("hyperliquid", "hyperliquid", "TSLA", None),
        ("hyperliquid", "hyperliquid", "HIP3PARA:TSLAUSDC.P", None),
        ("nowhere", "bybit", "BTCUSDT", None),
        ("bybit", "bybit", "", None),
    ] {
        assert_eq!(
            named(&fixture, venue, markets, input),
            expected,
            "{input} on {venue}"
        );
    }
}

/// Every listing in the shared fixture is named by its own symbol and its TradingView ticker,
/// and where both resolvers name a market from the shared inputs, it is the same one.
#[test]
fn a_named_market_agrees_with_the_shared_fixture() {
    let fixture = fixture();
    let (mut named, mut refused) = (0, 0);
    for row in rows(&fixture, "resolve") {
        let Some(symbol) = row["symbol"].as_str() else {
            continue;
        };
        let set = &fixture["marketSets"][row["markets"].as_str().unwrap()];
        let markets: Vec<MarketFacts<'_>> = set.as_array().unwrap().iter().map(facts).collect();
        let venue = exchange(row);
        match named_market(row["input"].as_str().unwrap(), venue, &markets) {
            Some(hit) => {
                assert_eq!(markets[hit.index].symbol, symbol, "{row}");
                named += 1;
            }
            None => refused += 1,
        }
        for market in &markets {
            let names = |text: &str| {
                named_market(text, venue, &markets).map(|hit| markets[hit.index].symbol)
            };
            assert_eq!(names(market.symbol), Some(market.symbol), "{venue}");
            if let Some(tv) = tradingview_symbol(venue, market) {
                assert_eq!(names(&tv), Some(market.symbol), "{tv} {venue}");
            }
        }
    }
    assert!(
        named > 50 && refused > 20,
        "{named} named, {refused} refused"
    );
}
