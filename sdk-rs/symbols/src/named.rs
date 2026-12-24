//! The market a written symbol names, for an unattended order (TEAL-656). `resolve_market`
//! aims for a match, so it may land on another quote, product or exchange. Here the symbol
//! resolves only when exactly one listed market is what it says; anything else is `None`.
use crate::VENUES;
use crate::resolver::*;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Product {
    Spot,
    /// Any undated perp: the written quote tells linear from inverse.
    Perp,
    Linear,
    Inverse,
}

fn fits(product: Product, venue: &str, market: &MarketFacts<'_>) -> bool {
    let config = tradingview_venue(venue).ok();
    let spot = market
        .spot
        .unwrap_or_else(|| config.map_or(venue.ends_with("spot"), |config| config.spot));
    let inverse = market
        .inverse
        .unwrap_or_else(|| config.is_some_and(|config| config.inverse == Some(true)));
    match product {
        Product::Spot => spot,
        Product::Perp => !spot,
        Product::Linear => !spot && !inverse,
        Product::Inverse => !spot && inverse,
    }
}

/// The product a ticker spells by itself, without its prefix or TradingView suffix.
fn spelled_product(ticker: &str) -> Option<Product> {
    let upper = ticker.to_ascii_uppercase();
    let tagged = |tag: &str| upper.len() > tag.len() && upper.ends_with(tag);
    if upper.starts_with("PI_") {
        return Some(Product::Inverse);
    }
    if upper.starts_with("PF_") || without_okx_usd_margin_tag(&upper).is_some() {
        return Some(Product::Linear);
    }
    let perp = ["PERP", "PERPETUAL", "PERP-INTX", "-SWAP", "_SWAP"]
        .into_iter()
        .any(tagged);
    (perp || upper.starts_with("E-")).then_some(Product::Perp)
}

/// The Hyperliquid builder DEXes a written `PREFIX:` may name: the router's own list
/// (`symbolMapping.ts`), pinned by the server's `automation-symbols.json`.
pub const HYPERLIQUID_BUILDERS: [&str; 10] = [
    "xyz", "flx", "vntl", "hyna", "km", "abcd", "cash", "para", "mkts", "io",
];

/// Hyperliquid's builder DEX scope: `XYZ` in `XYZ|NFLX-PERP`.
fn dex_of(symbol: &str) -> Option<&str> {
    symbol.split_once('|').map(|(dex, _)| dex)
}

/// The one index left, dead listings set aside while a tradable one remains.
fn only(markets: &[MarketFacts<'_>], mut found: Vec<usize>) -> Option<usize> {
    let tradable = |i: &usize| markets[*i].active && !markets[*i].read_only;
    if found.iter().any(tradable) {
        found.retain(tradable);
    }
    match found[..] {
        [index] => Some(index),
        _ => None,
    }
}

/// The one market `input` names on `venue`: its own symbol or id, this venue's TradingView
/// ticker, or another spelling of the same base and quote. A written quote, product
/// (`.P`, `-PERP`, a ccxt settle coin) or `EXCHANGE:` prefix must be the market's own, and
/// text that fits several markets names none. A dated contract needs its own symbol or id, and
/// a market of a builder DEX outside `HYPERLIQUID_BUILDERS` its own symbol.
pub fn named_market(input: &str, venue: &str, markets: &[MarketFacts<'_>]) -> Option<Resolution> {
    let text = trim_input(input);
    if text.is_empty() || !VENUES.contains(&venue) {
        return None;
    }
    let all = || 0..markets.len();
    let listed_dex = |market: &MarketFacts<'_>| {
        dex_of(market.symbol)
            .is_none_or(|dex| HYPERLIQUID_BUILDERS.iter().any(|known| eq(known, dex)))
    };
    let own: [Vec<usize>; 3] = [
        all().filter(|&i| markets[i].symbol == text).collect(),
        all().filter(|&i| eq(markets[i].symbol, text)).collect(),
        all()
            .filter(|&i| listed_dex(&markets[i]) && eq(markets[i].id, text))
            .collect(),
    ];
    if let Some(found) = own.into_iter().find(|found| !found.is_empty()) {
        let step = MatchStep::Exact;
        return only(markets, found).map(|index| Resolution { index, step });
    }

    // `BTC/USDT:USDT`: a ccxt perp names its settle coin.
    let (body, settled) = without_ccxt_settle(text);
    let settle = settled.then(|| alias_base(&text[body.len() + 1..]));
    let scope = |text: &str| -> Option<(String, usize)> {
        let (head, tail) = text.split_once([':', '|'])?;
        (!head.is_empty() && !tail.is_empty() && head.bytes().all(|b| b.is_ascii_alphanumeric()))
            .then(|| (head.to_ascii_uppercase(), head.len() + 1))
    };
    let feed = tradingview_venue(venue).ok().map(|config| config.venue);
    let prefix = scope(body);
    let chart = prefix
        .as_ref()
        .is_some_and(|(head, _)| feed == Some(head.as_str()));
    let own_prefix = chart || prefix.as_ref().is_some_and(|(head, _)| eq(head, venue));
    let rest = match &prefix {
        Some((_, at)) if own_prefix => &body[*at..],
        // Another exchange is never a builder DEX, whatever that DEX is called.
        Some((head, _)) if !known_venues_for(head).is_empty() => return None,
        _ => body,
    };
    let dex = scope(rest);
    let ticker = dex.as_ref().map_or(rest, |(_, at)| &rest[*at..]);
    let dex = dex.map(|(dex, _)| dex.strip_prefix("HIP3").unwrap_or(&dex).to_owned());
    if ticker.contains([':', '|']) {
        return None;
    }
    let bare = without_tv_suffix(ticker);
    let suffix = ticker[bare.len()..].to_ascii_uppercase();
    let ticker = bare;
    let typed = base_quote(ticker, None);

    let product = if let Some(settle) = &settle {
        Some(if *settle == typed_pair_base(ticker) {
            Product::Inverse
        } else {
            Product::Linear
        })
    } else {
        match suffix.as_str() {
            ".PM" => Some(Product::Linear),
            ".PI" => Some(Product::Inverse),
            ".P" => Some(Product::Perp),
            // A coin may itself end in PERP.
            _ if markets.iter().any(|m| eq(m.base, ticker)) => None,
            _ => spelled_product(ticker),
        }
    };
    let is_pair = typed.quote.is_some()
        || markets
            .iter()
            .any(|m| eq(&format!("{}{}", m.base, m.quote), ticker));
    // TradingView marks every perp, so its `BYBIT:BTCUSDT` is the spot pair.
    let product = product.or((chart && dex.is_none() && is_pair).then_some(Product::Spot));

    let listed: Vec<usize> = all()
        .filter(|&i| {
            let market = &markets[i];
            let quote = alias_base(market.quote);
            listed_dex(market)
                && product.is_none_or(|product| fits(product, venue, market))
                && match &dex {
                    Some(dex) => dex_of(market.symbol).is_some_and(|own| eq(own, dex)),
                    // A builder DEX's market has to be named with its DEX.
                    None => dex_of(market.symbol).is_none(),
                }
                && (product != Some(Product::Linear)
                    || settle.as_ref().is_none_or(|settle| *settle == quote))
        })
        .collect();
    let pick = |step: MatchStep, fits: &dyn Fn(&MarketFacts<'_>) -> bool| {
        let found: Vec<usize> = listed
            .iter()
            .copied()
            .filter(|&i| fits(&markets[i]))
            .collect();
        (!found.is_empty()).then(|| only(markets, found).map(|index| Resolution { index, step }))
    };

    let own_name = |market: &MarketFacts<'_>| {
        let symbol = market.symbol;
        let unscoped = dex_of(symbol).map_or(symbol, |dex| &symbol[dex.len() + 1..]);
        eq(unscoped, ticker) || eq(market.id, ticker)
    };
    if let Some(found) = pick(MatchStep::TradingView, &own_name) {
        return found;
    }
    // Every reading below drops an expiry.
    if is_dated(&ticker.to_ascii_uppercase()) {
        return None;
    }
    let charted = |market: &MarketFacts<'_>| {
        tradingview_symbol(venue, market).is_some_and(|tv| {
            let own = tv.split_once(':').map_or(tv.as_str(), |(_, own)| own);
            eq(without_tv_suffix(own), ticker)
        })
    };
    if (chart || !suffix.is_empty())
        && let Some(found) = pick(MatchStep::TradingView, &|m| {
            !is_dated_market(m) && charted(m)
        })
    {
        return found;
    }

    let spellings = [canonical_generic(ticker), canonical_of(ticker, venue)];
    // `TUSD` may be a whole coin; a separator, prefix or suffix makes it the pair `T/USD`.
    let whole = (typed.quote.is_none()
        || (ticker == text && ticker.bytes().all(|b| b.is_ascii_alphanumeric())))
    .then(|| alias_base(&strip_decorations(ticker)));
    let canonical = |market: &MarketFacts<'_>| {
        let quote = alias_base(market.quote);
        // Lighter's `EURUSD` settles in USDC, but `EUR/USD` still spells that symbol out.
        let spelled_out = || strip_decorations(market.symbol).to_ascii_uppercase() == spellings[0];
        market_canonicals(market, venue)
            .iter()
            .any(|own| spellings.contains(own))
            && typed
                .quote
                .as_ref()
                .is_none_or(|typed| *typed == quote || spelled_out())
    };
    let pair_or_base = |market: &MarketFacts<'_>| {
        let bases = market_bases(market, venue);
        (typed.quote == Some(alias_base(market.quote)) && bases.contains(&typed.base))
            || whole.as_ref().is_some_and(|whole| bases.contains(whole))
    };
    let found = pick(MatchStep::BaseQuote, &|m| {
        !is_dated_market(m) && (canonical(m) || pair_or_base(m))
    })??;
    Some(Resolution {
        step: if canonical(&markets[found.index]) {
            MatchStep::Canonical
        } else {
            found.step
        },
        ..found
    })
}

/// The base of a ccxt pair (`BTC` in `BTC/USD`), whatever its quote.
fn typed_pair_base(pair: &str) -> String {
    alias_base(pair.split('/').next().unwrap_or(pair))
}
