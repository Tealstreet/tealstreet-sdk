//! The shared symbol module (`safe-cex-symbols`, TEAL-569) for the native server host
//! (TEAL-577); kept out of the engine so no venue wasm links it.
//! A session resolves any written symbol (TradingView `BYBIT:BTCUSDT.P`, a venue or
//! canonical spelling, a bare base) against its own `Store` markets.
pub use safe_cex_symbols::*;

use std::collections::HashMap;

use safe_cex_engine::model::{InstrumentClassification, Market, Ticker};

/// What the resolver reads from one market; `volume_24h` is its 24h quote volume.
pub fn market_facts(market: &Market, volume_24h: Option<f64>) -> MarketFacts<'_> {
    MarketFacts {
        id: &market.id,
        symbol: &market.symbol,
        base: &market.base,
        quote: &market.quote,
        active: market.active,
        read_only: market.is_read_only == Some(true),
        spot: market.is_spot,
        inverse: market.is_inverse,
        expiring: market.is_expiring,
        volume_24h,
        kind: None,
    }
}

/// Bybit's `symbolType`, the one label a venue publishes here. `innovation` is a coin.
fn asset_kind(label: &InstrumentClassification) -> Option<AssetKind<'_>> {
    match label.symbol_type.as_deref()?.trim() {
        "stock" | "ETF" => Some(AssetKind::Stock {
            region: label.market_region.as_deref().map(str::trim),
        }),
        "commodity" | "forex" => Some(AssetKind::Macro),
        _ => None,
    }
}

/// `input` resolved to one of the session's `markets`, success first, with the rule
/// that matched for the audit trail. Ties fall to the higher 24h quote volume in
/// `tickers`. Refuses an unknown `venue`, and otherwise only when nothing matches.
pub fn resolve_account_market<'a>(
    input: &str,
    venue: &str,
    markets: &'a [Market],
    tickers: &[Ticker],
    default_quote: Option<&str>,
) -> Result<(&'a Market, MatchStep), ResolveRefusal> {
    let volumes: HashMap<&str, f64> = tickers
        .iter()
        .map(|t| (t.symbol.as_str(), t.quote_volume))
        .collect();
    let facts: Vec<MarketFacts<'_>> = markets
        .iter()
        .map(|m| market_facts(m, volumes.get(m.symbol.as_str()).copied()))
        .collect();
    resolve_market(input, venue, &facts, default_quote).map(|r| (&markets[r.index], r.step))
}

/// Why a symbol named no market, with the markets to tell the user about.
#[derive(Clone, Debug, PartialEq)]
pub enum UnnamedMarket<'a> {
    NoMarket(Vec<&'a Market>),
    NoStockMarket,
    Ambiguous(Vec<&'a Market>),
    Multiplier(Vec<&'a Market>),
}

/// The one of the session's `markets` that `input` means, for an unattended order
/// (`named_market`): it never picks among several that fit. `labels` are the venue's own marks
/// (`Store::instrument_classifications`), which tell a stock from the coin with its ticker.
pub fn named_account_market<'a>(
    input: &str,
    venue: &str,
    markets: &'a [Market],
    labels: &[InstrumentClassification],
) -> Result<(&'a Market, MatchStep), UnnamedMarket<'a>> {
    let mut facts: Vec<MarketFacts<'_>> = markets.iter().map(|m| market_facts(m, None)).collect();
    for label in labels {
        if let Some(market) = facts.get_mut(label.market as usize) {
            market.kind = asset_kind(label);
        }
    }
    let listed = |found: Vec<usize>| found.into_iter().map(|i| &markets[i]).collect();
    match named_market(input, venue, &facts) {
        Ok(found) => Ok((&markets[found.index], found.step)),
        Err(NamedRefusal::NoMarket(found)) => Err(UnnamedMarket::NoMarket(listed(found))),
        Err(NamedRefusal::NoStockMarket) => Err(UnnamedMarket::NoStockMarket),
        Err(NamedRefusal::Ambiguous(found)) => Err(UnnamedMarket::Ambiguous(listed(found))),
        Err(NamedRefusal::Multiplier(found)) => Err(UnnamedMarket::Multiplier(listed(found))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn market(symbol: &str, base: &str, quote: &str) -> Market {
        use safe_cex_engine::model::{Limits, MinMax, Precision};
        Market {
            id: symbol.into(),
            symbol: symbol.into(),
            pretty_symbol: None,
            base: base.into(),
            quote: quote.into(),
            active: true,
            precision: Precision {
                amount: 0.001,
                price: 0.1,
            },
            limits: Limits {
                amount: MinMax {
                    min: 0.001,
                    max: 100.,
                },
                leverage: MinMax { min: 1., max: 100. },
                price: None,
            },
            contract_size: Some(1.),
            is_expiring: Some(symbol.contains('-')),
            is_inverse: None,
            is_spot: None,
            is_perpetual: Some(!symbol.contains('-')),
            is_read_only: None,
            isolated_only: None,
            reduce_only_market: false,
            taker_fee: None,
            maker_fee: None,
        }
    }

    fn ticker(symbol: &str, quote_volume: f64) -> Ticker {
        Ticker {
            symbol: symbol.into(),
            quote_volume,
            ..Ticker::default()
        }
    }

    #[test]
    fn resolves_written_symbols_against_session_markets() {
        let markets = [
            market("BTCUSDT", "BTC", "USDT"),
            market("BTCPERP", "BTC", "USDC"),
            market("BTCUSDT-01JAN27", "BTC", "USDT"),
            market("1000PEPEUSDT", "1000PEPE", "USDT"),
        ];
        let resolve = |input: &str, default_quote: Option<&str>| {
            resolve_account_market(input, "bybit", &markets, &[], default_quote)
                .ok()
                .map(|(m, step)| (m.symbol.as_str(), step))
        };
        assert_eq!(
            resolve("BYBIT:BTCUSDT.P", None),
            Some(("BTCUSDT", MatchStep::TradingView))
        );
        assert_eq!(
            resolve("BTCPERP", None),
            Some(("BTCPERP", MatchStep::Exact))
        );
        assert_eq!(
            resolve("BTC-USDC", None),
            Some(("BTCPERP", MatchStep::Canonical))
        );
        assert_eq!(
            resolve("btc", Some("USDT")),
            Some(("BTCUSDT", MatchStep::BaseQuote))
        );
        assert_eq!(
            resolve("BTC", Some("USDC")),
            Some(("BTCPERP", MatchStep::BaseQuote))
        );
        // A multiplier is a different instrument, never an alias.
        assert_eq!(resolve("PEPEUSDT", None), None);
        assert_eq!(resolve("NOPE", Some("USDT")), None);
        // An unknown venue is refused by name, never read as some other venue.
        assert_eq!(
            resolve_account_market("BTCUSDT", "test-exchange", &markets, &[], None).err(),
            Some(ResolveRefusal::UnknownExchange {
                exchange: "test-exchange".into()
            })
        );
    }

    #[test]
    fn ticker_volume_breaks_ties() {
        let markets = [
            market("ETHUSDT", "ETH", "USDT"),
            market("ETHUSDC", "ETH", "USDC"),
        ];
        let tickers = [ticker("ETHUSDT", 10.0), ticker("ETHUSDC", 20.0)];
        let (hit, step) =
            resolve_account_market("ETH", "binance", &markets, &tickers, None).unwrap();
        assert_eq!(
            (hit.symbol.as_str(), step),
            ("ETHUSDC", MatchStep::BaseQuote)
        );
    }
}
