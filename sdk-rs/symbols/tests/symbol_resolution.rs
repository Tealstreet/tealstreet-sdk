//! Runs the shared symbol-resolution fixture (TEAL-569). The TS parity copy runs the
//! same file in `packages/safe-cex/src/utils/symbolResolver.test.ts`.
use safe_cex_symbols::{
    MarketFacts, MatchStep, ResolveRefusal, VENUES, base_quote, from_binance, resolve_market,
    to_binance, tradingview_symbol,
};
use serde_json::Value;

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
