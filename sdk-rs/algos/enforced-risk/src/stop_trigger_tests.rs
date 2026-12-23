use super::*;

#[test]
fn auto_stop_trigger_per_venue() {
    for venue in [
        "binance", "bybit", "okx", "blofin", "kraken", "lighter", "phemex", "bitunix", "grvt",
        "mexc",
    ] {
        assert_eq!(
            auto_stop_trigger(venue),
            Some(StopTriggerType::MarkPrice),
            "{venue}"
        );
    }
    // Apex Omni has no mark and Hyperliquid fixes it; Bitget's entry path defaults to mark.
    // KuCoin Futures keeps last: its mark is fresh only under an open book, and a mark stop's
    // amend needs it fresh, so the resident (no client, no book) could never move the stop.
    for venue in [
        "apexomni",
        "hyperliquid",
        "bitget",
        "krakenspot",
        "kucoin",
        "unknown-venue",
    ] {
        assert_eq!(auto_stop_trigger(venue), None, "{venue}");
    }
}
