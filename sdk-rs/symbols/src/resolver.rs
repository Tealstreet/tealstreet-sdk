//! Venue ↔ canonical is `converter::{to_binance, from_binance}` (canonical =
//! Binance spelling); this module adds base/quote extraction, the TradingView venue table and the
//! success-first resolver from any written symbol to one of an account's markets.
//! TS parity: `packages/safe-cex/src/utils/symbolResolver.ts`. Both run
//! `tests/fixtures/symbol-resolution.json`; change the three together.
use std::cmp::Ordering;

use crate::converter::{KNOWN_QUOTES, VENUES, to_binance};

/// Quotes a trader means interchangeably when the exact one is not listed.
/// Crypto quotes (`ETHBTC`) are only known from a market's own `quote`, never
/// guessed from a symbol: `WBTC` is not `W`/`BTC`.
pub const USD_QUOTES: [&str; 8] = [
    "USDT", "USDC", "USDG", "USD1", "FDUSD", "USDY", "USDD", "USD",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseQuote {
    pub base: String,
    /// `None` when the symbol names no recognizable quote (`BTC`, `BTC-PERP`).
    pub quote: Option<String>,
}

pub(crate) fn alias_base(base: &str) -> String {
    // Hyperliquid's lowercase `k` means 1000 (`kPEPE`); a capital K is a ticker (`KAVA`).
    if let Some(rest) = base.strip_prefix('k')
        && rest
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
    {
        return format!("1000{}", rest.to_ascii_uppercase());
    }
    let upper = base.to_ascii_uppercase();
    if upper == "XDG" {
        // Kraken spot's DOGE (`XDG/USD`).
        return "DOGE".into();
    }
    match upper.strip_prefix("XBT") {
        Some(rest) => format!("BTC{rest}"),
        None => upper,
    }
}

/// Trims Unicode White_Space plus the BOM, the same set as TS `trimInput`: Rust's
/// `trim` keeps U+FEFF and JS `trim` keeps U+0085, so neither alone gives parity.
pub(crate) fn trim_input(symbol: &str) -> &str {
    symbol.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}

/// OKX USD-margined listings (`HYPEUSD_UM`, `HYPE-USD_UM-SWAP`, `AAPLUSD_UM_XPERP310613`)
/// without that tag, or `None` when the symbol has none.
pub(crate) fn without_okx_usd_margin_tag(upper: &str) -> Option<usize> {
    let at = upper.find("_UM")?;
    let tail = &upper[at + 3..];
    let tail = match tail.strip_prefix("_XPERP") {
        Some(id)
            if id
                .trim_start_matches('-')
                .bytes()
                .all(|b| b.is_ascii_digit()) =>
        {
            ""
        }
        _ => tail,
    };
    (tail.is_empty() || tail == "-SWAP").then_some(at)
}

/// Venue spelling noise no market symbol keeps: vendor scope, Kraken/Bitrue prefixes,
/// perp tags and separators. Case is kept only for the Hyperliquid `k` marker.
pub(crate) fn strip_decorations(symbol: &str) -> String {
    let mut s = trim_input(symbol);
    if let Some(i) = s.find('|') {
        s = &s[i + 1..];
    }
    for prefix in ["PF_", "PI_", "pf_", "pi_", "E-"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest;
            break;
        }
    }
    let upper = s.to_ascii_uppercase();
    let join = |part: &str| -> String { part.chars().filter(|c| !"-_/ ".contains(*c)).collect() };
    if let Some(at) = without_okx_usd_margin_tag(&upper) {
        return join(&s[..at]);
    }
    for (suffix, implied_quote) in [
        ("-PERP-INTX", "USDC"),
        ("-SWAP", ""),
        ("_PERP", ""),
        ("-PERP", ""),
        ("PERP", ""),
    ] {
        if upper.len() > suffix.len() && upper.ends_with(suffix) {
            return join(&s[..s.len() - suffix.len()]) + implied_quote;
        }
    }
    join(s)
}

fn split_quote(joined: &str) -> BaseQuote {
    let upper = joined.to_ascii_uppercase();
    for quote in KNOWN_QUOTES {
        if upper.len() > quote.len() && upper.ends_with(quote) {
            return BaseQuote {
                base: alias_base(&joined[..joined.len() - quote.len()]),
                quote: Some(quote.into()),
            };
        }
    }
    BaseQuote {
        base: alias_base(joined),
        quote: None,
    }
}

/// Base and quote of a written symbol. With `venue`, the symbol is first read
/// in that venue's spelling (`PF_XBTUSD` on Kraken → BTC/USD). Multipliers stay in
/// the base (`1000PEPE`): they are different instruments, not aliases.
pub fn base_quote(symbol: &str, venue: Option<&str>) -> BaseQuote {
    let trimmed = trim_input(symbol);
    if let Some(venue) = venue {
        // Base-only venues (Hyperliquid, Lighter) append their quote; keep a written one.
        if split_quote(&strip_decorations(trimmed)).quote.is_none() || !appends_quote(venue) {
            return split_quote(&strip_decorations(&to_binance(trimmed, venue)));
        }
    }
    split_quote(&strip_decorations(trimmed))
}

fn appends_quote(venue: &str) -> bool {
    matches!(venue, "hyperliquid" | "lighter" | "lighter-robinhood")
}

/// A venue symbol's canonical (Binance) spelling, uppercased with aliases folded.
pub(crate) fn canonical_of(symbol: &str, venue: &str) -> String {
    let bq = split_quote(&strip_decorations(&to_binance(trim_input(symbol), venue)));
    format!("{}{}", bq.base, bq.quote.unwrap_or_default())
}

/// `kPEPE` in a market's own `base` means 1000PEPE even where its symbol is
/// uppercased (`KPEPE-PERP`). Other venue `base` values are not trusted over the
/// symbol: Bitunix lists `1000PEPEUSDT` with base `PEPE`, a 1000x price unit.
fn thousand_base(market: &MarketFacts<'_>) -> Option<String> {
    market
        .base
        .starts_with('k')
        .then(|| alias_base(market.base))
        .filter(|b| b.starts_with("1000"))
}

pub(crate) fn market_bases(market: &MarketFacts<'_>, venue: &str) -> Vec<String> {
    let split = base_quote(market.symbol, Some(venue));
    // A quote no symbol names (`ETHBTC`, `AAVE/GBP`): the market's own quote marks the split.
    let quote = alias_base(market.quote);
    let canonical = canonical_of(market.symbol, venue);
    let own = canonical
        .strip_suffix(quote.as_str())
        .filter(|base| !quote.is_empty() && !base.is_empty());
    let mut bases = Vec::new();
    // The same spelling cut before a different known quote misreads the base: Kraken's
    // `UFD/USD` is not `U` + `FDUSD`. Lighter's `SAMSUNGUSD` (quote USDC) keeps `SAMSUNG`.
    let misread = own.is_some()
        && split
            .quote
            .as_ref()
            .is_some_and(|q| *q != quote && format!("{}{q}", split.base) == canonical);
    if !misread {
        bases.push(split.base);
    }
    if let Some(base) = own.filter(|base| !bases.iter().any(|b| b == base)) {
        bases.push(base.to_owned());
    }
    bases.extend(thousand_base(market));
    bases
}

pub(crate) fn market_canonicals(market: &MarketFacts<'_>, venue: &str) -> Vec<String> {
    let mut spellings = vec![canonical_of(market.symbol, venue)];
    spellings
        .extend(thousand_base(market).map(|b| format!("{b}{}", market.quote.to_ascii_uppercase())));
    // A quote kept in its venue code (Kraken `ETH/XBT`) also reads in that code: `ETHXBT`.
    let venue_quote = market.quote.to_ascii_uppercase();
    if alias_base(market.quote) != venue_quote {
        spellings.push(strip_decorations(market.symbol).to_ascii_uppercase());
        spellings.extend(
            market_bases(market, venue)
                .into_iter()
                .map(|b| format!("{b}{venue_quote}")),
        );
    }
    spellings
}

// ---------------------------------------------------------------------------
// TradingView venue table (ported from NX hostedMarketProduct.ts)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TradingViewUnmapped {
    /// No verified TradingView feed for this venue.
    UnverifiedFeed,
    /// The feed exists but this venue's product convention is unverified.
    UnverifiedProduct,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TradingViewVenue {
    /// The `EXCHANGE` in `EXCHANGE:TICKER`.
    pub venue: &'static str,
    pub spot: bool,
    /// `Some(false)`: linear only; `Some(true)`: inverse only; `None`: per market.
    pub inverse: Option<bool>,
    pub perpetual_only: bool,
    /// Linear perp quotes TradingView lists; `None` means USDT and USDC.
    pub linear_quotes: Option<&'static [&'static str]>,
}

const fn tv(venue: &'static str) -> TradingViewVenue {
    TradingViewVenue {
        venue,
        spot: false,
        inverse: None,
        perpetual_only: false,
        linear_quotes: None,
    }
}
const fn tv_spot(venue: &'static str) -> TradingViewVenue {
    TradingViewVenue {
        spot: true,
        ..tv(venue)
    }
}
const fn tv_inverse(venue: &'static str) -> TradingViewVenue {
    TradingViewVenue {
        inverse: Some(true),
        ..tv(venue)
    }
}
const fn tv_linear(
    venue: &'static str,
    quotes: Option<&'static [&'static str]>,
) -> TradingViewVenue {
    TradingViewVenue {
        linear_quotes: quotes,
        ..tv(venue)
    }
}
const fn tv_perp(venue: &'static str, quotes: Option<&'static [&'static str]>) -> TradingViewVenue {
    TradingViewVenue {
        inverse: Some(false),
        perpetual_only: true,
        linear_quotes: quotes,
        ..tv(venue)
    }
}
const USDT: Option<&[&str]> = Some(&["USDT"]);

/// The TradingView feed and product convention for one Tealstreet venue.
pub fn tradingview_venue(venue: &str) -> Result<TradingViewVenue, TradingViewUnmapped> {
    use TradingViewUnmapped::*;
    Ok(match venue {
        "bybit" | "bybitdemo" | "hyrotrader" | "paper" => tv("BYBIT"),
        "bybitinverse" => tv_inverse("BYBIT"),
        "bybitspot" => tv_spot("BYBIT"),
        "binance" | "binancepm" => tv("BINANCE"),
        "binanceinverse" => tv_inverse("BINANCE"),
        "binancespot" => tv_spot("BINANCE"),
        "bitget" | "bitgetusdc" => tv("BITGET"),
        "bitgetinverse" => tv_inverse("BITGET"),
        "okx" | "okxdemo" | "okxeu" | "okxeudemo" => tv_linear("OKX", USDT),
        "coinbasespot" => tv_spot("COINBASE"),
        "krakenspot" => tv_spot("KRAKEN"),
        "kucoinspot" => tv_spot("KUCOIN"),
        "okxspot" | "okxdemospot" => tv_spot("OKX"),
        "woo" => tv_perp("WOONETWORK", USDT),
        "kucoin" => tv_perp("KUCOIN", USDT),
        "mexc" => tv_perp("MEXC", None),
        "bingx" => tv_perp("BINGX", None),
        "blofin" => tv_perp("BLOFIN", None),
        "bitunix" => tv_perp("BITUNIX", USDT),
        "weex" => tv_perp("WEEX", USDT),
        "coinbase" => TradingViewVenue {
            inverse: Some(false),
            ..tv_linear("COINBASE", Some(&["USDC"]))
        },
        "cryptocom" => tv_perp("CRYPTOCOM", Some(&["USD"])),
        "hyperliquid" => tv_perp("HYPERLIQUID", Some(&["USDC"])),
        "hyperliquidspot" => TradingViewVenue {
            inverse: Some(false),
            ..tv_spot("HYPERLIQUID")
        },
        "kraken" => tv_perp("KRAKEN", Some(&["USD"])),
        "phemex" => tv_perp("PHEMEX", USDT),
        "binanceoptions" | "bingxspot" | "bitrue" => return Err(UnverifiedProduct),
        _ => return Err(UnverifiedFeed),
    })
}

/// What the venue itself marks a market as, when that is not a coin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssetKind<'a> {
    /// A stock or ETF, with the country code the venue gives it.
    Stock { region: Option<&'a str> },
    /// Forex, a commodity or an index.
    Macro,
}

/// What the resolver and TradingView mapping read from a market. Hosts fill it
/// from their own `Market` plus the ticker's 24h quote volume.
#[derive(Debug, Clone, Default)]
pub struct MarketFacts<'a> {
    pub id: &'a str,
    pub symbol: &'a str,
    pub base: &'a str,
    pub quote: &'a str,
    pub active: bool,
    pub read_only: bool,
    pub spot: Option<bool>,
    pub inverse: Option<bool>,
    pub expiring: Option<bool>,
    pub volume_24h: Option<f64>,
    /// `None` for a coin, and where the venue marks nothing. Only `named_market` reads it.
    pub kind: Option<AssetKind<'a>>,
}

pub(crate) fn is_dated(symbol: &str) -> bool {
    let b = symbol.as_bytes();
    let n = b.len();
    // `-27DEC26` (Bybit dated), a futures month code `U26`, or a `_261225`/`-261225`
    // delivery date (Binance COIN-M, OKX, Kraken `FF_`), which those venues leave unflagged.
    let dash_date = n >= 8
        && b[n - 8] == b'-'
        && b[n - 7..n - 5].iter().all(u8::is_ascii_digit)
        && b[n - 5..n - 2].iter().all(u8::is_ascii_uppercase)
        && b[n - 2..].iter().all(u8::is_ascii_digit);
    let month_code =
        n >= 3 && b"FGHJKMNQUVXZ".contains(&b[n - 3]) && b[n - 2..].iter().all(u8::is_ascii_digit);
    let delivery_date =
        n > 7 && matches!(b[n - 7], b'-' | b'_') && b[n - 6..].iter().all(u8::is_ascii_digit);
    dash_date || month_code || delivery_date
}

fn alnum(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

/// The market's TradingView symbol (`BYBIT:BTCUSDT.P`), or `None` when its venue
/// or product has no verified TradingView convention. Dated contracts never map.
pub fn tradingview_symbol(venue: &str, market: &MarketFacts<'_>) -> Option<String> {
    let config = tradingview_venue(venue).ok()?;
    // Kraken reports its XBT code in `base` and `quote` (`AAVE/XBT`); TradingView writes BTC.
    let asset = |code: &str| {
        let upper = code.to_ascii_uppercase();
        if matches!(venue, "kraken" | "krakenspot") {
            to_binance(&upper, "kraken")
        } else {
            upper
        }
    };
    let base = asset(market.base);
    let quote = asset(market.quote);
    if !alnum(&base) || !alnum(&quote) {
        return None;
    }
    let spot = market.spot == Some(true) || config.spot;
    let inverse = market.inverse.or(config.inverse).unwrap_or(false);
    if spot && inverse || config.spot && market.spot == Some(false) {
        return None;
    }
    if config.inverse == Some(false) && inverse {
        return None;
    }
    let symbol = market.symbol.to_ascii_uppercase();
    let id = market.id.to_ascii_uppercase();
    let mut feed = config.venue;
    if venue == "hyperliquid" && (id.contains(':') || symbol.contains('|')) {
        // HIP-3: `XYZ|NFLX-PERP` with id `xyz:NFLX` charts as `HIP3XYZ:NFLXUSDC.P`.
        let (dex, rest) = symbol.split_once('|')?;
        let asset = rest.strip_suffix("-PERP")?;
        let (id_dex, id_asset) = id.split_once(':')?;
        if id_dex != dex || id_asset != base || asset != base {
            return None;
        }
        feed = match dex {
            "XYZ" => "HIP3XYZ",
            "PARA" => "HIP3PARA",
            _ => return None,
        };
    } else if symbol.contains('|') {
        return None;
    }
    if config.perpetual_only && spot {
        return None;
    }
    if venue == "kraken" && !symbol.starts_with("PF_") {
        return None;
    }
    let dated = market.expiring == Some(true) || is_dated(&symbol);
    if dated {
        return None;
    }
    if !spot {
        let quote_listed = if inverse {
            quote == "USD"
        } else {
            config
                .linear_quotes
                .unwrap_or(&["USDT", "USDC"])
                .contains(&quote.as_str())
        };
        // A ccxt-style id names its settlement coin (`BTC/USDT:USDT`).
        let settle_ok = id
            .split_once(':')
            .filter(|(pair, _)| pair.contains('/'))
            .is_none_or(|(_, settle)| settle == if inverse { &base } else { &quote });
        if !quote_listed || !settle_ok {
            return None;
        }
    }
    let mut ticker = to_binance(&symbol, venue);
    if venue == "krakenspot" && base == "BTC" {
        ticker = to_binance(&ticker, "kraken");
    }
    if ticker != format!("{base}{quote}") || !alnum(&ticker) {
        return None;
    }
    let suffix = match (spot, venue) {
        (true, _) => "",
        (false, "kraken") => ".PM",
        _ => ".P",
    };
    Some(format!("{feed}:{ticker}{suffix}"))
}

// ---------------------------------------------------------------------------
// Resolver
// ---------------------------------------------------------------------------

/// Which rule found the market. Every trigger records input → market and this step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MatchStep {
    /// The account's own market `symbol` or venue `id`.
    Exact,
    /// TradingView `EXCHANGE:TICKER.P`, the prefix used only as a hint.
    TradingView,
    /// The input's canonical (Binance) spelling equals the market's.
    Canonical,
    /// Base and quote, or a bare base on the account's default quote.
    BaseQuote,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Resolution {
    /// Index into the `markets` slice passed in.
    pub index: usize,
    pub step: MatchStep,
}

/// Why `resolve_market` named no market; each variant carries the input it refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveRefusal {
    /// `exchange` is no `ExchangeName` wire string (`VENUES`). Its spelling cannot be
    /// read, and reading it as some other venue would match the wrong market.
    UnknownExchange { exchange: String },
    /// No market of the account matches `input`.
    NoMatch { input: String },
}

impl std::fmt::Display for ResolveRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownExchange { exchange } => write!(f, "unknown exchange {exchange:?}"),
            Self::NoMatch { input } => write!(f, "no market matches {input:?}"),
        }
    }
}

impl std::error::Error for ResolveRefusal {}

struct Query<'a> {
    raw: &'a str,
    /// The `EXCHANGE` before the first `:`, uppercased.
    prefix: Option<String>,
    /// The ticker after the prefix, without a TradingView `.P`/`.PM`/`.PI` suffix.
    ticker: String,
    spot_explicit: bool,
}

/// A ccxt perp id (`BTC/USDT:USDT`) without its settle coin, and whether it had one.
pub(crate) fn without_ccxt_settle(raw: &str) -> (&str, bool) {
    match raw.rsplit_once(':') {
        Some((pair, settle))
            if pair.contains('/')
                && !settle.is_empty()
                && settle.bytes().all(|b| b.is_ascii_alphanumeric()) =>
        {
            (pair, true)
        }
        _ => (raw, false),
    }
}

fn parse_query(raw: &str) -> Query<'_> {
    let (body, ccxt_perp) = without_ccxt_settle(raw);
    let mut prefix = None;
    let mut rest = body.to_owned();
    if let Some((head, tail)) = body.split_once(':')
        && !head.is_empty()
        && head.bytes().all(|b| b.is_ascii_alphanumeric())
        && !tail.is_empty()
    {
        prefix = Some(head.to_ascii_uppercase());
        // A TradingView HIP-3 chart writes `DEX:ASSET-PERP` for `DEX|ASSET-PERP`.
        rest = tail.replacen(':', "|", 1);
    }
    rest.truncate(without_tv_suffix(&rest).len());
    let upper = rest.to_ascii_uppercase();
    let perp_written = ccxt_perp
        || upper.contains("PERP")
        || upper.contains("SWAP")
        || body.len() != rest.len() + prefix.as_ref().map_or(0, |p| p.len() + 1);
    Query {
        raw,
        prefix,
        spot_explicit: !perp_written && (upper.contains('/') || upper.ends_with("SPOT")),
        ticker: rest,
    }
}

/// The ticker without one TradingView perp suffix (`.P`, `.PM` or `.PI`).
pub(crate) fn without_tv_suffix(ticker: &str) -> &str {
    let upper = ticker.to_ascii_uppercase();
    [".PM", ".PI", ".P"]
        .iter()
        .find(|suffix| upper.ends_with(*suffix))
        .map_or(ticker, |suffix| &ticker[..ticker.len() - suffix.len()])
}

pub(crate) fn eq(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

/// The venue's own flag when it gives one: a perp may be spelled like a dated
/// contract (`M87`, a month code). Only an unflagged market is judged by its symbol.
pub(crate) fn is_dated_market(market: &MarketFacts<'_>) -> bool {
    market
        .expiring
        .unwrap_or_else(|| is_dated(&market.symbol.to_ascii_uppercase()))
}

fn kind_rank(market: &MarketFacts<'_>, spot_explicit: bool) -> u8 {
    let spot = market.spot == Some(true);
    match (spot, is_dated_market(market)) {
        (true, _) if spot_explicit => 2,
        (true, _) => 0,
        (false, false) if spot_explicit => 1,
        (false, false) => 2,
        (false, true) if spot_explicit => 0,
        (false, true) => 1,
    }
}

/// Picks among junk duplicates: tradable first, then perp (spot when written),
/// then 24h volume, then the earliest listed. Never refuses a non-empty set.
fn pick(
    markets: &[MarketFacts<'_>],
    candidates: &[usize],
    query: &Query<'_>,
    venue: &str,
) -> Option<usize> {
    let hinted: Vec<usize> = match &query.prefix {
        Some(prefix) => candidates
            .iter()
            .copied()
            .filter(|&i| {
                eq(prefix, venue)
                    || tradingview_symbol(venue, &markets[i])
                        .is_some_and(|tv| tv.split(':').next() == Some(prefix.as_str()))
            })
            .collect(),
        None => Vec::new(),
    };
    let pool = if hinted.is_empty() {
        candidates
    } else {
        &hinted
    };
    pool.iter().copied().max_by(|&a, &b| {
        let key = |i: usize| {
            let m = &markets[i];
            (m.active && !m.read_only, kind_rank(m, query.spot_explicit))
        };
        let volume = |i: usize| {
            markets[i]
                .volume_24h
                .filter(|v| v.is_finite())
                .unwrap_or(0.0)
        };
        // `partial_cmp` ties -0.0 with 0.0, like the TS subtraction; both are finite here.
        key(a)
            .cmp(&key(b))
            .then(volume(a).partial_cmp(&volume(b)).unwrap_or(Ordering::Equal))
            .then(b.cmp(&a))
    })
}

pub(crate) fn known_venues_for(prefix: &str) -> Vec<&'static str> {
    VENUES
        .iter()
        .copied()
        .filter(|v| eq(prefix, v) || tradingview_venue(v).is_ok_and(|tv| tv.venue == prefix))
        .collect()
}

/// Resolves any written symbol to one of the account's own markets, success first
/// (TEAL-566): exact `symbol`/`id`; TradingView form (prefix is a hint, never a
/// filter); canonical spelling; then base + quote, a bare base on `default_quote`.
/// A dated contract is reached only by its own symbol or id, and an input naming an
/// expiry only that way (TEAL-676): the later steps drop the expiry, so they would
/// trade a future for a perp, or a perp for a future.
/// Refuses an unknown `venue` before reading any input, and otherwise only when
/// nothing matches.
pub fn resolve_market(
    input: &str,
    venue: &str,
    markets: &[MarketFacts<'_>],
    default_quote: Option<&str>,
) -> Result<Resolution, ResolveRefusal> {
    if !VENUES.contains(&venue) {
        return Err(ResolveRefusal::UnknownExchange {
            exchange: venue.into(),
        });
    }
    let raw = trim_input(input);
    resolve_known(raw, venue, markets, default_quote).ok_or_else(|| ResolveRefusal::NoMatch {
        input: input.into(),
    })
}

fn resolve_known(
    raw: &str,
    venue: &str,
    markets: &[MarketFacts<'_>],
    default_quote: Option<&str>,
) -> Option<Resolution> {
    if raw.is_empty() {
        return None;
    }
    let query = parse_query(raw);
    let found = |step, candidates: Vec<usize>| {
        pick(markets, &candidates, &query, venue).map(|index| Resolution { index, step })
    };
    let all = 0..markets.len();
    let undated = |i: &usize| !is_dated_market(&markets[*i]);

    let exact: Vec<usize> = all
        .clone()
        .filter(|&i| eq(markets[i].symbol, query.raw) || eq(markets[i].id, query.raw))
        .collect();
    if let Some(hit) = found(MatchStep::Exact, exact) {
        return Some(hit);
    }

    let ticker = &query.ticker;
    let tradingview: Vec<usize> = all
        .clone()
        .filter(|&i| {
            let m = &markets[i];
            eq(m.symbol, ticker)
                || eq(m.id, ticker)
                || tradingview_symbol(venue, m).is_some_and(|tv| {
                    eq(
                        without_tv_suffix(&tv[tv.find(':').map_or(0, |p| p + 1)..]),
                        ticker,
                    )
                })
        })
        .collect();
    if let Some(hit) = found(MatchStep::TradingView, tradingview) {
        return Some(hit);
    }
    // An expiry no listed contract has is refused: the later steps drop it and would
    // trade the perp for the future the input asked for.
    if is_dated(&ticker.to_ascii_uppercase()) {
        return None;
    }

    let mut spellings = vec![canonical_generic(ticker), canonical_of(ticker, venue)];
    if let Some(prefix) = &query.prefix {
        spellings.extend(
            known_venues_for(prefix)
                .iter()
                .map(|v| canonical_of(ticker, v)),
        );
    }
    let canonical: Vec<usize> = all
        .filter(undated)
        .filter(|&i| {
            market_canonicals(&markets[i], venue)
                .iter()
                .any(|c| spellings.contains(c))
        })
        .collect();
    if let Some(hit) = found(MatchStep::Canonical, canonical) {
        return Some(hit);
    }

    let by_base_quote = |wanted: &BaseQuote| -> Option<Resolution> {
        let by_base: Vec<usize> = (0..markets.len())
            .filter(undated)
            .filter(|&i| market_bases(&markets[i], venue).contains(&wanted.base))
            .collect();
        let quote_of = |i: usize| alias_base(markets[i].quote);
        let with_quote = |q: &str| -> Vec<usize> {
            by_base
                .iter()
                .copied()
                .filter(|&i| quote_of(i) == q)
                .collect()
        };
        let defaulted = || {
            // An empty default is no default, as in TS.
            default_quote
                .filter(|d| !d.is_empty())
                .map(|d| with_quote(&alias_base(d)))
                .unwrap_or_default()
        };
        let usd_family = |i: &usize| USD_QUOTES.contains(&quote_of(*i).as_str());
        let tiers: Vec<Vec<usize>> = match &wanted.quote {
            Some(q) if USD_QUOTES.contains(&q.as_str()) => vec![
                with_quote(q),
                defaulted(),
                by_base.iter().copied().filter(usd_family).collect(),
            ],
            Some(q) => vec![with_quote(q)],
            // A bare base never lands on a crypto-quoted pair while a USD one is listed.
            None => vec![
                defaulted(),
                by_base.iter().copied().filter(usd_family).collect(),
                by_base.clone(),
            ],
        };
        tiers
            .into_iter()
            .find_map(|tier| found(MatchStep::BaseQuote, tier))
    };
    // A bare ticker that is itself a listed base (`TUSD`, `PYUSD`) is read whole before
    // it is split (`T`/`USD`). A separator or `EXCHANGE:` prefix names a pair (`T/USD`,
    // `KRAKEN:TUSD`), so those read whole only when the split finds nothing (`FX:EURUSD`).
    // A TradingView ticker (`AUSD` for Kraken's A/USD) has already matched above.
    let whole = BaseQuote {
        base: alias_base(&strip_decorations(ticker)),
        quote: None,
    };
    let bare = *ticker == query.raw && ticker.bytes().all(|b| b.is_ascii_alphanumeric());
    if bare && let Some(hit) = by_base_quote(&whole) {
        return Some(hit);
    }
    let wanted = base_quote(ticker, None);
    if let Some(hit) = by_base_quote(&wanted) {
        return Some(hit);
    }
    if !bare
        && wanted.quote.is_some()
        && let Some(hit) = by_base_quote(&whole)
    {
        return Some(hit);
    }
    // TradingView, Hyperliquid's own symbols and typed input lose the case of the `k`
    // (1000) marker: `HYPERLIQUID:KPEPEUSDC.P`, `KPEPE-PERP`, `kpepe`. Tried last, so a
    // listed real K ticker (`KAITO`) always wins.
    let thousand = wanted
        .base
        .strip_prefix('K')
        .filter(|rest| !rest.is_empty());
    thousand.and_then(|rest| {
        by_base_quote(&BaseQuote {
            base: format!("1000{rest}"),
            quote: wanted.quote.clone(),
        })
    })
}

pub(crate) fn canonical_generic(ticker: &str) -> String {
    let bq = split_quote(&strip_decorations(ticker));
    format!("{}{}", bq.base, bq.quote.unwrap_or_default())
}
