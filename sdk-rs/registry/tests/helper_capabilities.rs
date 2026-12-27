use safe_cex_venues::EngineOptions;
#[cfg(any(
    feature = "phemex",
    feature = "okx",
    feature = "bybit",
    feature = "bitget"
))]
use serde_json::json;

#[test]
#[cfg(any(
    feature = "phemex",
    feature = "okx",
    feature = "bybit",
    feature = "bitget"
))]
fn native_helper_capabilities_match_the_shared_declaration() {
    let options = serde_json::from_str::<EngineOptions>("{}").unwrap();
    let phemex = serde_json::to_value(options.construction("phemex").bridge).unwrap();
    assert_eq!(phemex["helpers"], json!({"resolveLeverageContext":true}));
    for venue in [
        "bybit",
        "bybitinverse",
        "bybitspot",
        "bybitdemo",
        "bitget",
        "bitgetusdc",
        "bitgetinverse",
    ] {
        let narrowed = serde_json::to_value(options.construction(venue).bridge).unwrap();
        assert_eq!(
            narrowed["helpers"],
            json!({"tickerInterest":true}),
            "{venue}"
        );
    }
    for venue in ["okx", "binance", "unknown"] {
        let other = serde_json::to_value(options.construction(venue).bridge).unwrap();
        assert!(other.get("helpers").is_none(), "{venue}");
    }
}

#[test]
#[cfg(not(any(
    feature = "phemex",
    feature = "okx",
    feature = "bybit",
    feature = "bitget"
)))]
fn unrelated_families_keep_the_original_construction_record() {
    let options = serde_json::from_str::<EngineOptions>("{}").unwrap();
    for venue in ["asterdex", "bybit", "bitget", "phemex", "okx", "unknown"] {
        let bridge = serde_json::to_value(options.construction(venue).bridge).unwrap();
        assert!(bridge.get("helpers").is_none(), "{venue}");
    }
}
