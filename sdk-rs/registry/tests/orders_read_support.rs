//! Which venues answer a causal open-orders read: one that started after the ask, so it cannot
//! miss an order placed before it. A venue joins `COVERS` only with a read that commits its
//! covers (`Cx::commit_orders_read*`) and its own tests for a failed and an overtaken read.
use safe_cex_engine::{Engine, Venue};
use safe_cex_venues::{EngineOptions, Visit, build, supported};

/// Take the ask and advertise the covers their reads commit.
const COVERS: &[&str] = &[
    "apexomni",
    "asterdex",
    "binance",
    "binanceinverse",
    "binancepm",
    "binanceoptions",
    "binancespot",
    "bingx",
    "bitget",
    "bitgetinverse",
    "bitgetusdc",
    "blofin",
    "bybit",
    "bybitdemo",
    "bybitinverse",
    "bybitspot",
    "paper",
    "hyperliquid",
    "hyperliquidspot",
    "lighter",
    "lighter-robinhood",
    "okx",
    "okxdemo",
    "okxdemospot",
    "okxeu",
    "okxeudemo",
    "okxspot",
    "paradex",
    "phemex",
];
/// Take the ask and re-read, but advertise no covers.
const ASK_ONLY: &[&str] = &["txflow"];
/// Refuse the ask `Unsupported`.
const UNSUPPORTED: &[&str] = &[
    "backpack",
    "bitrue",
    "bitunix",
    "hyrotrader",
    "coinbase",
    "coinbasespot",
    "cryptocom",
    "derive",
    "grvt",
    "kraken",
    "krakenspot",
    "kucoin",
    "kucoinspot",
    "mexc",
    "orderly",
    "kodiakfi",
    "mode",
    "what",
    "woofi",
    "polymarket",
    "weex",
    "woo",
];

struct Support;
impl Visit for Support {
    /// `(refreshes_orders, order_read_covers)`.
    type Output = (bool, bool);
    fn visit<V: Venue + 'static>(self, engine: Engine<V>) -> (bool, bool) {
        (
            engine.venue().refreshes_orders(),
            engine.capabilities().order_read_covers,
        )
    }
}

/// Every production alias, read from the hosts' own roster.
fn aliases() -> Vec<&'static str> {
    include_str!("../../hosts/wasm/js/venues.mjs")
        .lines()
        .filter_map(|line| {
            let (name, family) = line.trim().strip_suffix(',')?.split_once(": ")?;
            (family.starts_with('\'') && family.ends_with('\'')).then(|| name.trim_matches('\''))
        })
        .collect()
}

#[test]
fn every_venue_declares_its_orders_read_support_here() {
    let mut wrong = Vec::new();
    let mut checked = 0;
    for name in aliases().into_iter().filter(|name| supported(name)) {
        // OKX Spot refuses the flag: its demo is the separate okxdemospot venue.
        let mut options =
            serde_json::json!({ "publicDataOnly": true, "testnet": name != "okxspot" });
        if name == "hyrotrader" {
            options["endpoints"] = serde_json::json!({
                "rest": "https://hyro.test", "publicWs": "wss://hyro.test/public", "privateWs": "wss://hyro.test/private",
            });
        }
        let options: EngineOptions = serde_json::from_value(options).expect("fixture options");
        let entropy = safe_cex_engine::test_support::seeded_entropy(17);
        let actual = build(name, options, Some(entropy), Support)
            .unwrap_or_else(|error| panic!("{name}: {error:?}"));
        let listed: Vec<_> = [
            (COVERS, (true, true)),
            (ASK_ONLY, (true, false)),
            (UNSUPPORTED, (false, false)),
        ]
        .into_iter()
        .filter(|(names, _)| names.contains(&name))
        .map(|(_, support)| support)
        .collect();
        if listed != [actual] {
            wrong.push(format!("{name}: is {actual:?}, listed {listed:?}"));
        }
        checked += 1;
    }
    assert!(checked > 0, "no production alias was read");
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
