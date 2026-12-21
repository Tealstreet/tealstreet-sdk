use super::*;

#[test]
fn auto_stop_trigger_per_venue() {
    for venue in [
        "binance", "bybit", "okx", "blofin", "kraken", "lighter", "phemex",
    ] {
        assert_eq!(
            auto_stop_trigger(venue),
            Some(StopTriggerType::MarkPrice),
            "{venue}"
        );
    }
    // Apex Omni has no mark and Hyperliquid fixes it; Bitget's entry path defaults to mark.
    for venue in [
        "apexomni",
        "hyperliquid",
        "bitget",
        "krakenspot",
        "unknown-venue",
    ] {
        assert_eq!(auto_stop_trigger(venue), None, "{venue}");
    }
}
