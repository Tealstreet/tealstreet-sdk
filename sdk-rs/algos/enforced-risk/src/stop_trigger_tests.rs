use super::*;

#[test]
fn auto_stop_trigger_per_venue() {
    for venue in [
        "binance", "bybit", "okx", "blofin", "kraken", "lighter", "phemex", "bitunix", "grvt",
        "mexc",
    ] {
        assert_eq!(
            auto_stop_trigger(venue, "BTCUSDT"),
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
        assert_eq!(auto_stop_trigger(venue, "BTCUSDT"), None, "{venue}");
    }
}

#[test]
fn coinbase_triggers_on_mark_on_its_usdc_perpetuals_only() {
    for symbol in ["BTC_USDC-PERPETUAL", "BTC-PERP-INTX"] {
        assert_eq!(
            auto_stop_trigger("coinbase", symbol),
            Some(StopTriggerType::MarkPrice),
            "{symbol}"
        );
    }
    // its US futures engine refuses any named source
    assert_eq!(auto_stop_trigger("coinbase", "BIT-26DEC25-CDE"), None);
}
