//! The one symbol module (TEAL-569): venue ↔ canonical conversion, base/quote
//! extraction, the TradingView venue table and the success-first market resolver.
//! Venues are named by their `ExchangeName` wire spelling (`"bybit"`,
//! `"lighter-robinhood"`). `resolve_market` refuses an unknown name; the conversions
//! read one generically.
//! No dependencies, so native hosts and the llt services link it directly.
mod converter;
mod named;
mod resolver;

pub use converter::{
    KNOWN_QUOTES, VENUES, convert_symbol, from_binance, parse_binance_symbol, to_binance,
};
pub use named::{HYPERLIQUID_BUILDERS, NamedRefusal, named_market};
pub use resolver::{
    AssetKind, BaseQuote, MarketFacts, MatchStep, Resolution, ResolveRefusal, TradingViewUnmapped,
    TradingViewVenue, USD_QUOTES, base_quote, resolve_market, tradingview_symbol,
    tradingview_venue,
};
