//! Venue symbol conversions through the Binance intermediate spelling.
use std::cell::RefCell;
use std::collections::HashMap;
/// Every venue name (`ExchangeName` wire spelling), in its declaration order; the
/// resolver reads TradingView prefixes against it.
pub const VENUES: [&str; 52] = [
    "apexomni",
    "asterdex",
    "backpack",
    "binance",
    "binanceinverse",
    "binanceoptions",
    "binancespot",
    "binancepm",
    "bingx",
    "bingxspot",
    "bitget",
    "bitgetinverse",
    "bitgetusdc",
    "bitrue",
    "bitunix",
    "blofin",
    "bybit",
    "bybitdemo",
    "bybitinverse",
    "bybitspot",
    "hyrotrader",
    "paper",
    "coinbase",
    "coinbasespot",
    "cryptocom",
    "derive",
    "grvt",
    "hyperliquid",
    "hyperliquidspot",
    "lighter",
    "lighter-robinhood",
    "mexc",
    "okx",
    "okxspot",
    "okxdemospot",
    "okxdemo",
    "okxeu",
    "okxeudemo",
    "paradex",
    "phemex",
    "polymarket",
    "kodiakfi",
    "mode",
    "txflow",
    "what",
    "weex",
    "woo",
    "woofi",
    "kucoin",
    "kucoinspot",
    "kraken",
    "krakenspot",
];
/// Known quote currencies, matched in order. BUSD is left out: it is delisted
/// everywhere, and as a suffix it split BNBUSD into BN/BUSD.
pub const KNOWN_QUOTES: [&str; 10] = [
    "USDT", "USDC", "USDG", "USD1", "FDUSD", "USDY", "USDD", "USDP", "USD", "EUR",
];
pub fn parse_binance_symbol(symbol: &str) -> (&str, &str) {
    for quote in KNOWN_QUOTES {
        if symbol.len() > quote.len() && symbol.ends_with(quote) {
            return (&symbol[..symbol.len() - quote.len()], quote);
        }
    }
    (symbol, "USDT")
}
pub fn to_binance(symbol: &str, venue: &str) -> String {
    match venue {
        "phemex" => {
            if symbol.as_bytes().first() == Some(&b'U')
                && symbol.as_bytes().get(1).is_some_and(u8::is_ascii_digit)
            {
                symbol[1..].into()
            } else {
                symbol.into()
            }
        }
        "bybitinverse" => {
            let b = symbol.as_bytes();
            if b.len() >= 3
                && b"FGHJKMNQUVXZ".contains(&b[b.len() - 3])
                && b[b.len() - 2..].iter().all(u8::is_ascii_digit)
            {
                symbol[..b.len() - 3].into()
            } else {
                symbol.into()
            }
        }
        "okx" | "okxdemo" | "okxspot" | "okxdemospot" | "okxeu" | "okxeudemo" => symbol
            .find('_')
            .filter(|i| *i > 0)
            .map(|i| &symbol[..i])
            .unwrap_or(symbol)
            .into(),
        "bybit" | "bybitdemo" | "hyrotrader" | "paper" => {
            let clean = symbol
                .find('-')
                .filter(|i| *i > 0)
                .map(|i| &symbol[..i])
                .unwrap_or(symbol);
            match clean.strip_suffix("PERP") {
                Some(base) => format!("{base}USDC"),
                None => clean.into(),
            }
        }
        "bitgetusdc" => symbol
            .strip_suffix("PERP")
            .map(|base| format!("{base}USDC"))
            .unwrap_or_else(|| symbol.into()),
        "bitrue" => symbol.strip_prefix("E-").unwrap_or(symbol).replace('-', ""),
        "binanceinverse" => {
            let b = symbol.as_bytes();
            let n = b.len();
            if n > 5 && symbol.ends_with("_PERP") {
                symbol[..n - 5].into()
            } else if n > 7 && b[n - 7] == b'_' && b[n - 6..].iter().all(u8::is_ascii_digit) {
                symbol[..n - 7].into()
            } else {
                symbol.into()
            }
        }
        "coinbase" if symbol.len() > 15 && symbol.ends_with("_USDC-PERPETUAL") => {
            format!("{}USDC", &symbol[..symbol.len() - 15])
        }
        "coinbase" => symbol
            .find("-PERP-INTX")
            .filter(|i| *i > 0)
            .map(|i| format!("{}USDC", &symbol[..i]))
            .unwrap_or_else(|| symbol.replace('-', "")),
        "coinbasespot" | "kucoinspot" | "txflow" => symbol.replace('-', ""),
        "paradex" => symbol
            .strip_suffix("-PERP")
            .unwrap_or(symbol)
            .replace('-', ""),
        "hyperliquid" => {
            let clean = symbol.find('|').map(|i| &symbol[i + 1..]).unwrap_or(symbol);
            format!("{}USDC", clean.strip_suffix("-PERP").unwrap_or(clean))
        }
        "derive" => symbol
            .strip_suffix("-PERP")
            .map(|base| format!("{base}USDC"))
            .unwrap_or_else(|| symbol.into()),
        "hyperliquidspot" => symbol.replacen('/', "", 1),
        // Kraken spot's wsname keeps two legacy codes: XBT (BTC) and XDG (DOGE).
        // Both sides fold: `AAVE/XBT` is AAVEBTC.
        "krakenspot" => match symbol.split_once('/') {
            Some((base, quote)) => {
                format!("{}{}", kraken_spot_asset(base), kraken_spot_asset(quote))
            }
            None => KRAKEN_SPOT_BASES
                .iter()
                .find_map(|(code, base)| {
                    symbol
                        .strip_prefix(code)
                        .map(|rest| format!("{base}{rest}"))
                })
                .unwrap_or_else(|| symbol.into()),
        },
        "kraken" | "kucoin" => {
            let clean = if venue == "kraken" {
                symbol.strip_prefix("PF_").unwrap_or(symbol)
            } else {
                symbol.strip_suffix('M').unwrap_or(symbol)
            };
            clean
                .strip_prefix("XBT")
                .map(|s| format!("BTC{s}"))
                .unwrap_or_else(|| clean.into())
        }
        "grvt" | "backpack" => symbol
            .strip_suffix("_PERP")
            .unwrap_or(symbol)
            .replace('_', ""),
        "mexc" => symbol.replace('_', ""),
        // WOO X's wire symbol: `PERP_BTC_USDT` / `SPOT_BTC_USDT`. App symbols pass through.
        "woo" => symbol
            .strip_prefix("PERP_")
            .or_else(|| symbol.strip_prefix("SPOT_"))
            .and_then(|pair| pair.rsplit_once('_'))
            .filter(|(base, quote)| {
                !base.is_empty()
                    && !quote.is_empty()
                    && quote
                        .bytes()
                        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            })
            .map_or_else(|| symbol.into(), |(base, quote)| format!("{base}{quote}")),
        // A builder-scoped Orderly listing: `AAOIUSDC_mythos`.
        "woofi" | "kodiakfi" | "mode" | "what" => symbol
            .rsplit_once('_')
            .filter(|(pair, scope)| {
                !pair.is_empty()
                    && !scope.is_empty()
                    && scope
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            })
            .map_or(symbol, |(pair, _)| pair)
            .into(),
        "cryptocom" => symbol.strip_suffix("-PERP").unwrap_or(symbol).into(),
        "lighter" | "lighter-robinhood" => {
            if symbol.contains('/') {
                symbol.replacen('/', "", 1)
            } else {
                format!(
                    "{symbol}{}",
                    if venue == "lighter" { "USDC" } else { "USDG" }
                )
            }
        }
        _ => symbol.into(),
    }
}
/// Kraken spot's wsname keeps two legacy base codes.
const KRAKEN_SPOT_BASES: [(&str, &str); 2] = [("XBT", "BTC"), ("XDG", "DOGE")];

fn kraken_spot_asset(code: &str) -> &str {
    KRAKEN_SPOT_BASES
        .iter()
        .find(|(kraken, _)| *kraken == code)
        .map_or(code, |(_, asset)| asset)
}

pub fn from_binance(symbol: &str, venue: &str) -> String {
    let (base, quote) = parse_binance_symbol(symbol);
    match venue {
        "bybit" | "bybitdemo" | "hyrotrader" | "paper" => symbol
            .strip_suffix("USDC")
            .map(|s| format!("{s}PERP"))
            .unwrap_or_else(|| symbol.into()),
        "bitgetusdc" => format!("{base}PERP"),
        "bitrue" => format!("E-{base}-{quote}"),
        "binanceinverse" => format!("{symbol}_PERP"),
        "coinbase" => format!("{base}_USDC-PERPETUAL"),
        "coinbasespot" | "kucoinspot" | "txflow" => format!("{base}-{quote}"),
        "paradex" => format!("{base}-{quote}-PERP"),
        "hyperliquid" => format!("{base}-PERP"),
        "derive" => format!("{base}USDC"),
        "hyperliquidspot" => format!("{base}/{quote}"),
        "krakenspot" => format!(
            "{}/{quote}",
            KRAKEN_SPOT_BASES
                .iter()
                .find(|(_, canonical)| *canonical == base)
                .map_or(base, |(code, _)| code)
        ),
        "kraken" => format!("PF_{}{quote}", if base == "BTC" { "XBT" } else { base }),
        "grvt" | "backpack" => format!("{base}_{quote}_PERP"),
        "cryptocom" => format!("{symbol}-PERP"),
        "lighter" | "lighter-robinhood" => base.into(),
        _ => symbol.into(),
    }
}
type ConversionCache = HashMap<String, HashMap<String, HashMap<String, String>>>;
pub fn convert_symbol(symbol: &str, from: &str, to: &str) -> String {
    thread_local! {static CONVERSION_CACHE:RefCell<ConversionCache>=RefCell::default();}

    if from == to {
        return symbol.into();
    }
    CONVERSION_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some(result) = cache
            .get(symbol)
            .and_then(|v| v.get(from))
            .and_then(|v| v.get(to))
        {
            return result.clone();
        }
        let result = from_binance(&to_binance(symbol, from), to);
        cache
            .entry(symbol.into())
            .or_default()
            .entry(from.into())
            .or_default()
            .insert(to.into(), result.clone());
        result
    })
}
