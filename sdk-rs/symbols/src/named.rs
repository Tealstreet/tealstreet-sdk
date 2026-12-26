//! The market a written symbol means on one account, for an order nobody is watching (TEAL-656,
//! TEAL-566). Success first: another exchange's chart, quote or spelling still finds the account's
//! market. Unlike `resolve_market` it never picks among equals, and it never crosses a contract
//! multiplier (`PEPE` / `1000PEPE`), an expiry, or an explicit perp to spot.
use crate::VENUES;
use crate::resolver::*;

/// Why a written symbol placed nothing. The indices are the markets to name to the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NamedRefusal {
    /// Nothing on the account fits.
    NoMarket,
    /// These fit equally well.
    Ambiguous(Vec<usize>),
    /// The same coin is listed only in another contract multiple, so size and price would differ.
    Multiplier(Vec<usize>),
}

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

/// The Hyperliquid builder DEXes a written `PREFIX:` may name (`perpDexs`, 2026-12-24). Closed on
/// purpose: anyone may open a DEX under any free name, so `NASDAQ:TSLA` must not mean one called `nasdaq`.
pub const HYPERLIQUID_BUILDERS: [&str; 10] = [
    "xyz", "flx", "vntl", "hyna", "km", "abcd", "cash", "para", "mkts", "io",
];

/// Hyperliquid's builder DEX scope: `XYZ` in `XYZ|NFLX-PERP`.
fn dex_of(symbol: &str) -> Option<&str> {
    symbol.split_once('|').map(|(dex, _)| dex)
}

/// The one index left, dead listings set aside while a tradable one remains.
fn only(
    markets: &[MarketFacts<'_>],
    found: Vec<usize>,
    step: MatchStep,
) -> Result<Resolution, NamedRefusal> {
    match tradable_first(markets, found)[..] {
        [index] => Ok(Resolution { index, step }),
        ref several => Err(NamedRefusal::Ambiguous(several.to_vec())),
    }
}

fn tradable_first(markets: &[MarketFacts<'_>], mut found: Vec<usize>) -> Vec<usize> {
    let tradable = |i: &usize| markets[*i].active && !markets[*i].read_only;
    if found.iter().any(tradable) {
        found.retain(tradable);
    }
    found
}

/// A base's contract multiple and coin: `1000PEPE`, `SHIB1000` and `1MBABYDOGE`. `1INCH` has none.
fn multiple(base: &str) -> (u64, &str) {
    if let Some(coin) = base.strip_prefix("1M").filter(|coin| coin.len() > 2) {
        return (1_000_000, coin);
    }
    let digits = base.len() - base.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let (number, coin) = base.split_at(digits);
    if !coin.is_empty()
        && let Some(zeros) = number.strip_prefix('1')
        && !zeros.is_empty()
        && zeros.bytes().all(|b| b == b'0')
        && let Ok(multiple) = number.parse()
    {
        return (multiple, coin);
    }
    match base.strip_suffix("1000") {
        Some(coin) if !coin.is_empty() => (1000, coin),
        _ => (1, base),
    }
}

/// How far a reading may move from what was written.
#[derive(Clone, Copy)]
struct Reach {
    /// Hyperliquid builder markets the text does not name with their DEX.
    builders: bool,
    /// Another spelling of the same contract multiple (`1000SHIB` / `SHIB1000`, `KPEPE`).
    respelled: bool,
    /// One USD quote for another (`BTCUSDT` where the account lists USDC).
    usd_quotes: bool,
}

/// The one market `input` means on `venue`. In order: the account's own symbol or id, this venue's
/// TradingView ticker, then another spelling of its base and quote. The nearest reading wins:
/// the written quote before another USD one, a core market before a builder DEX's.
/// An `EXCHANGE:` prefix is only a hint (people chart one exchange and trade another), except
/// that a builder DEX of `HYPERLIQUID_BUILDERS` on Hyperliquid is part of the market's name.
/// `.P`, `-PERP` or a ccxt settle coin is always a perp. A dated contract needs its own symbol or
/// id, and a market of any other builder DEX its own symbol.
pub fn named_market(
    input: &str,
    venue: &str,
    markets: &[MarketFacts<'_>],
) -> Result<Resolution, NamedRefusal> {
    let text = trim_input(input);
    if text.is_empty() || !VENUES.contains(&venue) {
        return Err(NamedRefusal::NoMarket);
    }
    let all = || 0..markets.len();
    let known_dex = |dex: &str| HYPERLIQUID_BUILDERS.iter().any(|known| eq(known, dex));
    let listed_dex = |market: &MarketFacts<'_>| dex_of(market.symbol).is_none_or(known_dex);
    let own: [Vec<usize>; 3] = [
        all().filter(|&i| markets[i].symbol == text).collect(),
        all().filter(|&i| eq(markets[i].symbol, text)).collect(),
        all()
            .filter(|&i| listed_dex(&markets[i]) && eq(markets[i].id, text))
            .collect(),
    ];
    if let Some(found) = own.into_iter().find(|found| !found.is_empty()) {
        return only(markets, found, MatchStep::Exact);
    }

    // `BTC/USDT:USDT`: a ccxt perp names its settle coin.
    let (body, settled) = without_ccxt_settle(text);
    let settle = settled.then(|| alias_base(&text[body.len() + 1..]));
    let scope = |text: &str| -> Option<(String, usize)> {
        let (head, tail) = text.split_once([':', '|'])?;
        let named = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
        (!head.is_empty() && !tail.is_empty() && head.bytes().all(named))
            .then(|| (head.to_ascii_uppercase(), head.len() + 1))
    };
    // On Hyperliquid a known builder DEX names the market (`flx:TSLA`, `HIP3FLX:TSLAUSDC.P`).
    let builder = |head: &str| {
        let dex = head.strip_prefix("HIP3").unwrap_or(head);
        (venue == "hyperliquid" && known_dex(dex)).then(|| dex.to_owned())
    };
    let (mut rest, mut feeds, mut dex) = (body, None, None);
    if let Some((head, at)) = scope(rest) {
        dex = builder(&head);
        rest = &rest[at..];
        // `HYPERLIQUID:xyz:TSLA`: an exchange, then its DEX.
        if dex.is_none() {
            let own = known_venues_for(&head).contains(&venue);
            feeds = Some(if own {
                vec![venue]
            } else {
                known_venues_for(&head)
            });
            if let Some((inner, at)) = scope(rest) {
                dex = builder(&inner);
                if dex.is_some() {
                    rest = &rest[at..];
                }
            }
        }
    }
    let feeds = feeds.unwrap_or_default();
    if rest.contains([':', '|']) {
        return Err(NamedRefusal::NoMarket);
    }
    let ticker = without_tv_suffix(rest);
    let suffix = rest[ticker.len()..].to_ascii_uppercase();
    // `BYBIT:BTCPERP` is that exchange's USDC perp, though its text names no quote.
    let typed = std::iter::once(None)
        .chain(feeds.iter().copied().map(Some))
        .map(|spelled| base_quote(ticker, spelled))
        .find(|typed| typed.quote.is_some())
        .unwrap_or_else(|| base_quote(ticker, None));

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
    // TradingView marks every perp, so an exchange's plain `BYBIT:BTCUSDT` is its spot pair. An
    // account that trades only perps has just the perp to mean by it.
    let trades_spot = markets.iter().any(|m| fits(Product::Spot, venue, m));
    let spot_chart = !feeds.is_empty() && dex.is_none() && is_pair && trades_spot;
    let product = product.or(spot_chart.then_some(Product::Spot));
    let usd = |quote: &str| USD_QUOTES.contains(&quote);

    let own_name = |market: &MarketFacts<'_>| {
        let symbol = market.symbol;
        let unscoped = dex_of(symbol).map_or(symbol, |dex| &symbol[dex.len() + 1..]);
        eq(unscoped, ticker) || eq(market.id, ticker)
    };
    let charted = |market: &MarketFacts<'_>| {
        tradingview_symbol(venue, market).is_some_and(|tv| {
            let own = tv.split_once(':').map_or(tv.as_str(), |(_, own)| own);
            eq(without_tv_suffix(own), ticker)
        })
    };
    let mut spellings = vec![canonical_generic(ticker), canonical_of(ticker, venue)];
    // Another exchange's code for a coin (`KRAKEN:XBTUSD.PM`) reads in that exchange's spelling.
    spellings.extend(feeds.iter().map(|feed| canonical_of(ticker, feed)));
    // `TUSD` may be a whole coin; a separator, prefix or suffix makes it the pair `T/USD`.
    let whole = (typed.quote.is_none()
        || (ticker == text && ticker.bytes().all(|b| b.is_ascii_alphanumeric())))
    .then(|| alias_base(&strip_decorations(ticker)));
    // Read last: a feed's pair may be one coin here (`FX:EURUSD` for `EURUSDUSDT`).
    let joined = alias_base(&strip_decorations(ticker));
    let same_quote = |market: &MarketFacts<'_>, reach: Reach| {
        let quote = alias_base(market.quote);
        typed
            .quote
            .as_ref()
            .is_none_or(|typed| *typed == quote || (reach.usd_quotes && usd(typed) && usd(&quote)))
    };
    let canonical = |market: &MarketFacts<'_>, reach: Reach| {
        // Lighter's `EURUSD` settles in USDC, but `EUR/USD` still spells that symbol out.
        let spelled_out = || strip_decorations(market.symbol).to_ascii_uppercase() == spellings[0];
        market_canonicals(market, venue)
            .iter()
            .any(|own| spellings.contains(own))
            && (same_quote(market, reach) || spelled_out())
    };
    // TradingView upper-cases Hyperliquid's `k` (1000), so `KPEPE` may be `1000PEPE`.
    let thousand = |base: &str| base.strip_prefix('K').map(|coin| format!("1000{coin}"));
    let pair_or_base = |market: &MarketFacts<'_>, reach: Reach| {
        let bases = market_bases(market, venue);
        let has = |written: &String| {
            bases.contains(written)
                || reach.respelled
                    && bases.iter().any(|own| {
                        multiple(own) == multiple(written)
                            || thousand(written).is_some_and(|k| multiple(own) == multiple(&k))
                    })
        };
        (typed.quote.is_some() && same_quote(market, reach) && has(&typed.base))
            || whole.as_ref().is_some_and(has)
            || (reach.respelled && bases.contains(&joined))
    };

    let listed = |reach: Reach| -> Vec<usize> {
        all()
            .filter(|&i| {
                let market = &markets[i];
                let quote = alias_base(market.quote);
                listed_dex(market)
                    && product.is_none_or(|product| fits(product, venue, market))
                    // Another USD quote never turns a coin-margined contract into the one meant.
                    && !(reach.usd_quotes && fits(Product::Inverse, venue, market))
                    && match (&dex, dex_of(market.symbol)) {
                        (Some(dex), Some(own)) => eq(own, dex),
                        (None, own) => own.is_some() == reach.builders,
                        (Some(_), None) => false,
                    }
                    && (product != Some(Product::Linear)
                        || settle.as_ref().is_none_or(|settle| {
                            *settle == quote || (reach.usd_quotes && usd(settle) && usd(&quote))
                        }))
            })
            .collect()
    };
    let read = |reach: Reach| -> Option<Result<Resolution, NamedRefusal>> {
        let listed = listed(reach);
        let pick = |step: MatchStep, fits: &dyn Fn(&MarketFacts<'_>) -> bool| {
            let mut found: Vec<usize> = listed
                .iter()
                .copied()
                .filter(|&i| fits(&markets[i]))
                .collect();
            // `ETH` alone is not `ETHBTC` while a USD market is listed.
            let in_usd = |i: &usize| usd(&alias_base(markets[*i].quote));
            if typed.quote.is_none() && found.iter().any(in_usd) {
                found.retain(in_usd);
            }
            (!found.is_empty()).then(|| only(markets, found, step))
        };
        if let Some(found) = pick(MatchStep::TradingView, &own_name) {
            return Some(found);
        }
        // Every reading below drops an expiry.
        if is_dated(&ticker.to_ascii_uppercase()) {
            return None;
        }
        // TradingView charts only some builder DEXes, which makes none of them likelier.
        if !reach.builders
            && (feeds.contains(&venue) || !suffix.is_empty())
            && let Some(found) = pick(MatchStep::TradingView, &|m| {
                !is_dated_market(m) && charted(m)
            })
        {
            return Some(found);
        }
        let found = pick(MatchStep::BaseQuote, &|m| {
            !is_dated_market(m) && (canonical(m, reach) || pair_or_base(m, reach))
        })?;
        Some(found.map(|found| Resolution {
            step: if canonical(&markets[found.index], reach) {
                MatchStep::Canonical
            } else {
                found.step
            },
            ..found
        }))
    };
    let reaches = [false, true].into_iter().flat_map(|builders| {
        [false, true].into_iter().flat_map(move |respelled| {
            [false, true].into_iter().map(move |usd_quotes| Reach {
                builders,
                respelled,
                usd_quotes,
            })
        })
    });
    if let Some(found) = reaches.clone().find_map(read) {
        return found;
    }
    if is_dated(&ticker.to_ascii_uppercase()) {
        return Err(NamedRefusal::NoMarket);
    }
    let coins: Vec<&str> = [typed.quote.as_ref().map(|_| &typed.base), whole.as_ref()]
        .into_iter()
        .flatten()
        .map(|base| multiple(base).1)
        .collect();
    let other_multiple = reaches
        .filter(|reach| !reach.respelled)
        .map(|reach| {
            let found = listed(reach).into_iter().filter(|&i| {
                let market = &markets[i];
                !is_dated_market(market)
                    && same_quote(market, reach)
                    && market_bases(market, venue)
                        .iter()
                        .any(|own| coins.contains(&multiple(own).1))
            });
            found.collect::<Vec<usize>>()
        })
        .find(|found| !found.is_empty());
    Err(other_multiple.map_or(NamedRefusal::NoMarket, |found| {
        NamedRefusal::Multiplier(tradable_first(markets, found))
    }))
}

/// The base of a ccxt pair (`BTC` in `BTC/USD`), whatever its quote.
fn typed_pair_base(pair: &str) -> String {
    alias_base(pair.split('/').next().unwrap_or(pair))
}
