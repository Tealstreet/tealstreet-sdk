//! Runs the shared symbol-resolution fixture (TEAL-569). The TS parity copy runs the
//! same file in `packages/safe-cex/src/utils/symbolResolver.test.ts`.
use safe_cex_symbols::{
    MarketFacts, MatchStep, NamedRefusal, ResolveRefusal, VENUES, base_quote, from_binance,
    named_market, resolve_market, to_binance, tradingview_symbol,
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

/// The market `input` names, or why none: `tie:A,B` and `multiple:A` name the markets to tell.
fn named(fixture: &Value, venue: &str, markets: &str, input: &str) -> String {
    let rows = fixture["markets"][markets].as_array().unwrap();
    let facts: Vec<_> = rows.iter().map(facts).collect();
    let names = |found: Vec<usize>| {
        let names: Vec<&str> = found.iter().map(|&i| facts[i].symbol).collect();
        names.join(",")
    };
    match named_market(input, venue, &facts) {
        Ok(hit) => facts[hit.index].symbol.to_owned(),
        Err(NamedRefusal::NoMarket) => "none".into(),
        Err(NamedRefusal::Ambiguous(found)) => format!("tie:{}", names(found)),
        Err(NamedRefusal::Multiplier(found)) => format!("multiple:{}", names(found)),
    }
}

/// An unattended order's symbol is matched whenever its meaning is clear (TEAL-566). The TEAL-656
/// rows that refused another exchange's prefix, a chart without `.P` on a perps-only account and
/// another USD quote moved from "none" to a market here, on purpose; the refusals left are the
/// ones that would trade something else.
#[test]
fn a_named_market_is_the_one_the_text_means_on_this_account() {
    let market = |symbol: &str, base: &str, quote: &str| json!({"id": symbol, "symbol": symbol, "base": base, "quote": quote});
    let spot = |symbol: &str, base: &str, quote: &str| json!({"id": format!("spot:{symbol}"), "symbol": symbol, "base": base, "quote": quote, "isSpot": true});
    let fixture = json!({"markets": {
        "bybit": [
            market("BTCUSDT", "BTC", "USDT"),
            market("BTCPERP", "BTC", "USDC"),
            {"id": "BTCUSD", "symbol": "BTCUSD", "base": "BTC", "quote": "USD", "isInverse": true},
            market("BTCUSDT-26MAR27", "BTC", "USDT"),
            market("ETHPERP", "ETH", "USDC"),
            market("SOLUSDT", "SOL", "USDT"),
            market("1000PEPEUSDT", "1000PEPE", "USDT"),
            market("SHIB1000USDT", "SHIB1000", "USDT"),
            market("XAUUSDT", "XAU", "USDT"),
            market("XAUPERP", "XAU", "USDC"),
        ],
        "spot": [market("SOLUSDT", "SOL", "USDT")],
        "both": [
            spot("SOL-USDT", "SOL", "USDT"),
            market("SOL-USDT-SWAP", "SOL", "USDT"),
            market("BTC-USDT-SWAP", "BTC", "USDT"),
        ],
        "hyperliquid": [
            {"id": "BTC", "symbol": "BTC-PERP", "base": "BTC", "quote": "USDC"},
            {"id": "kPEPE", "symbol": "KPEPE-PERP", "base": "kPEPE", "quote": "USDC"},
            {"id": "hyna:BTC", "symbol": "HYNA|BTC-PERP", "base": "BTC", "quote": "USDC"},
            {"id": "xyz:TSLA", "symbol": "XYZ|TSLA-PERP", "base": "TSLA", "quote": "USDC"},
            {"id": "xyz:GOLD", "symbol": "XYZ|GOLD-PERP", "base": "GOLD", "quote": "USDC"},
            {"id": "flx:GOLD", "symbol": "FLX|GOLD-PERP", "base": "GOLD", "quote": "USDC"},
            {"id": "nasdaq:AAPL", "symbol": "NASDAQ|AAPL-PERP", "base": "AAPL", "quote": "USDC"},
        ],
        "kraken": [
            {"id": "PF_XBTUSD", "symbol": "PF_XBTUSD", "base": "XBT", "quote": "USD"},
            {"id": "PI_XBTUSD", "symbol": "PI_XBTUSD", "base": "XBT", "quote": "USD", "isInverse": true},
        ],
    }});
    let bybit = [
        ("BTCUSDT", "BTCUSDT"),
        ("BTCUSDT.P", "BTCUSDT"),
        ("bybit:btcusdt.p", "BTCUSDT"),
        ("BTC/USDT:USDT", "BTCUSDT"),
        ("BTC-USDT", "BTCUSDT"),
        ("BTCUSD.P", "BTCUSD"),
        ("BTC/USD:BTC", "BTCUSD"),
        ("BTCUSDC.P", "BTCPERP"),
        ("BTCUSDT-26MAR27", "BTCUSDT-26MAR27"),
        ("SOL", "SOLUSDT"),
        // Another exchange's chart, known or not.
        ("BINANCE:BTCUSDT.P", "BTCUSDT"),
        ("BINANCE:BTCUSDC.P", "BTCPERP"),
        ("BINANCE:BTCUSD.P", "BTCUSD"),
        ("OKX:BTCUSDT.P", "BTCUSDT"),
        ("KRAKEN:XBTUSDT.P", "BTCUSDT"),
        ("KRAKEN:SOLUSD.PM", "SOLUSDT"),
        ("FX:BTCUSDT.P", "BTCUSDT"),
        ("XYZ:BTCUSDT", "BTCUSDT"),
        ("CRYPTO_FEED:SOLUSD", "SOLUSDT"),
        ("HYPERLIQUID:KPEPEUSDC.P", "1000PEPEUSDT"),
        // A plain chart pair is spot, but this account trades only perps.
        ("BYBIT:SOLUSDT", "SOLUSDT"),
        ("BINANCE:SOLUSDT", "SOLUSDT"),
        // Another USD quote, only where the written one is not listed.
        ("ETHUSDT", "ETHPERP"),
        ("ETHUSDT.P", "ETHPERP"),
        ("SOLUSDC", "SOLUSDT"),
        ("SOLUSD.P", "SOLUSDT"),
        ("SOL/USDC:USDC", "SOLUSDT"),
        ("COINBASE:SOLUSD", "SOLUSDT"),
        ("SOLBTC", "none"),
        // The same multiple in another spelling.
        ("BINANCE:1000SHIBUSDT.P", "SHIB1000USDT"),
        // Another product.
        ("BTCUSDT.PI", "none"),
        ("BTC/USDT:BTC", "none"),
        // Another expiry.
        ("BTCUSDT-25JUN27", "none"),
        ("BTCUSDTH27", "none"),
        ("BINANCE:BTCUSDT-25JUN27", "none"),
        // Another contract multiple is never a match, and says which one is listed.
        ("PEPEUSDT", "multiple:1000PEPEUSDT"),
        ("BINANCE:PEPEUSDT", "multiple:1000PEPEUSDT"),
        ("PEPE", "multiple:1000PEPEUSDT"),
        ("PEPEUSDC.P", "multiple:1000PEPEUSDT"),
        ("SHIBUSDT.P", "multiple:SHIB1000USDT"),
        ("10000SHIBUSDT.P", "multiple:SHIB1000USDT"),
        // Several fit equally well.
        ("BTC", "tie:BTCUSDT,BTCPERP,BTCUSD"),
        ("BTC-PERP", "tie:BTCUSDT,BTCPERP,BTCUSD"),
        ("OANDA:XAUUSD", "tie:XAUUSDT,XAUPERP"),
        ("DOGEUSDT", "none"),
        // That exchange's own spelling names USDC.
        ("COINBASE:BTC-PERP-INTX", "BTCPERP"),
        ("CME_MINI:ES1", "none"),
        ("KAVAUSDT", "none"),
        ("", "none"),
    ]
    .map(|(input, expected)| ("bybit", "bybit", input, expected));
    let others = [
        // `.P` is a perp, which a spot account does not have.
        ("bybitspot", "spot", "SOLUSDT.P", "none"),
        ("bybitspot", "spot", "BINANCE:SOLUSDT.P", "none"),
        ("bybitspot", "spot", "SOL-PERP", "none"),
        ("bybitspot", "spot", "BYBIT:SOLUSDT", "SOLUSDT"),
        ("bybitspot", "spot", "BINANCE:SOLUSDT", "SOLUSDT"),
        // An account that trades both keeps TradingView's meaning.
        ("okx", "both", "BINANCE:SOLUSDT", "SOL-USDT"),
        ("okx", "both", "BINANCE:SOLUSDT.P", "SOL-USDT-SWAP"),
        ("okx", "both", "BINANCE:BTCUSDT", "none"),
        ("okx", "both", "SOLUSDT", "tie:SOL-USDT,SOL-USDT-SWAP"),
        ("kraken", "kraken", "BTCUSD", "tie:PF_XBTUSD,PI_XBTUSD"),
        ("kraken", "kraken", "BTCUSD.PM", "PF_XBTUSD"),
        ("kraken", "kraken", "KRAKEN:BTCUSD.PI", "PI_XBTUSD"),
        ("kraken", "kraken", "BINANCE:BTCUSDT.P", "PF_XBTUSD"),
        ("nowhere", "bybit", "BTCUSDT", "none"),
    ];
    let hyperliquid = [
        ("BTC", "BTC-PERP"),
        ("BTCUSDC", "BTC-PERP"),
        ("HYPERLIQUID:BTCUSDC.P", "BTC-PERP"),
        ("HYPERLIQUID:KPEPEUSDC.P", "KPEPE-PERP"),
        ("BINANCE:1000PEPEUSDT.P", "KPEPE-PERP"),
        ("BINANCE:PEPEUSDT.P", "multiple:KPEPE-PERP"),
        ("BTCUSDT.P", "BTC-PERP"),
        ("BINANCE:BTCUSDT.P", "BTC-PERP"),
        ("BTCUSD", "BTC-PERP"),
        ("HYPERLIQUID:BTCUSDC", "BTC-PERP"),
        // A builder DEX is part of the name, so another DEX's market is not it.
        ("hyna:BTC", "HYNA|BTC-PERP"),
        ("HIP3XYZ:TSLAUSDC.P", "XYZ|TSLA-PERP"),
        ("XYZ:TSLA-PERP", "XYZ|TSLA-PERP"),
        ("HYPERLIQUID:XYZ:TSLA", "XYZ|TSLA-PERP"),
        ("HIP3PARA:TSLAUSDC.P", "none"),
        ("hyna:TSLA", "none"),
        // Unnamed, a builder market counts only where no core market fits, and only one of them.
        ("TSLA", "XYZ|TSLA-PERP"),
        ("NASDAQ:TSLA", "XYZ|TSLA-PERP"),
        ("BYBIT:TSLAUSDT.P", "XYZ|TSLA-PERP"),
        ("GOLD", "tie:XYZ|GOLD-PERP,FLX|GOLD-PERP"),
        ("TVC:GOLDUSDC.P", "tie:XYZ|GOLD-PERP,FLX|GOLD-PERP"),
        // Anyone may open a DEX called `nasdaq`: its market needs its own symbol.
        ("NASDAQ:AAPL", "none"),
        ("NASDAQ|AAPL-PERP", "NASDAQ|AAPL-PERP"),
    ]
    .map(|(input, expected)| ("hyperliquid", "hyperliquid", input, expected));
    for (venue, markets, input, expected) in bybit.into_iter().chain(others).chain(hyperliquid) {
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
            // No default quote reaches an unattended order: a bare base there means its USD market.
            Ok(_) if row["defaultQuote"] == "BTC" => {}
            Ok(hit) => {
                assert_eq!(markets[hit.index].symbol, symbol, "{row}");
                named += 1;
            }
            Err(_) => refused += 1,
        }
        for market in &markets {
            let names = |text: &str| {
                named_market(text, venue, &markets)
                    .ok()
                    .map(|hit| markets[hit.index].symbol)
            };
            assert_eq!(names(market.symbol), Some(market.symbol), "{venue}");
            if let Some(tv) = tradingview_symbol(venue, market) {
                assert_eq!(names(&tv), Some(market.symbol), "{tv} {venue}");
            }
        }
    }
    assert!(
        named > 110 && refused > 10,
        "{named} named, {refused} refused"
    );
}
