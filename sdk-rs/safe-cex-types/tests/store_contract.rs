use safe_cex_types::store_model::{
    DisplayedMargin, FetchedLeverage, StoreData, StoreDataLoaded, StoreOptions, StoreUpdateIds,
    initial_store_data,
};
use serde_json::{Value, json};

#[test]
fn initial_store_is_complete_and_nullable_latency_is_required() {
    let initial = initial_store_data();
    let mut value = serde_json::to_value(&initial).unwrap();
    assert_eq!(value["latency"], Value::Null);
    assert_eq!(value["updateIds"], json!({"orders":0.0,"positions":0.0}));
    assert_eq!(
        value["loaded"],
        json!({"balance":false,"orders":false,"markets":false,"tickers":false,"positions":false})
    );
    assert!(value.get("userData").is_none());
    assert_eq!(
        serde_json::from_value::<StoreData>(value.clone()).unwrap(),
        initial
    );
    value["latency"] = json!(0.0);
    assert_eq!(
        serde_json::from_value::<StoreData>(value.clone())
            .unwrap()
            .latency,
        Some(0.0)
    );
    value.as_object_mut().unwrap().remove("latency");
    assert!(serde_json::from_value::<StoreData>(value).is_err());
}

#[test]
fn scalar_store_records_preserve_zero_false_and_optional_presence() {
    let leverage: FetchedLeverage =
        serde_json::from_value(json!({"buyLeverage":0.0,"sellLeverage":30.0,"isFetching":false}))
            .unwrap();
    assert_eq!(leverage.buy_leverage, 0.0);
    assert_eq!(leverage.sell_leverage, 30.0);
    assert_eq!(leverage.is_fetching, Some(false));
    assert_eq!(
        serde_json::to_value(leverage).unwrap(),
        json!({"buyLeverage":0.0,"sellLeverage":30.0,"isFetching":false})
    );
    for invalid in [
        json!({"buyLeverage":null,"sellLeverage":0}),
        json!({"buyLeverage":0}),
        json!({"buyLeverage":0,"sellLeverage":0,"isFetching":null}),
        json!({"buyLeverage":0,"sellLeverage":0,"marginType":"invalid"}),
    ] {
        assert!(serde_json::from_value::<FetchedLeverage>(invalid).is_err());
    }
    assert!(
        serde_json::from_value::<StoreDataLoaded>(json!([false, false, false, false, false]))
            .is_err()
    );
    assert!(serde_json::from_value::<StoreOptions>(json!([false])).is_err());
    assert!(serde_json::from_value::<StoreUpdateIds>(json!([0, 0])).is_err());
    assert!(serde_json::from_value::<DisplayedMargin>(json!([0, 0, 0])).is_err());
}

#[test]
fn margin_unknown_fields_are_required_nullable_and_survive_store_roundtrip() {
    let unknown = json!({"longExposure":null,"shortExposure":250.0,"totalNotional":null});
    let margin: DisplayedMargin = serde_json::from_value(unknown.clone()).unwrap();
    assert_eq!(serde_json::to_value(margin).unwrap(), unknown);
    let mut store = serde_json::to_value(initial_store_data()).unwrap();
    store["displayedMargin"] = unknown.clone();
    let decoded: StoreData = serde_json::from_value(store).unwrap();
    assert_eq!(
        serde_json::to_value(decoded).unwrap()["displayedMargin"],
        unknown
    );
    for field in ["longExposure", "shortExposure", "totalNotional"] {
        let mut missing = unknown.clone();
        missing.as_object_mut().unwrap().remove(field);
        assert!(serde_json::from_value::<DisplayedMargin>(missing).is_err());
        let mut invalid = unknown.clone();
        invalid[field] = json!("unknown");
        assert!(serde_json::from_value::<DisplayedMargin>(invalid).is_err());
    }
}

#[test]
fn position_settings_survive_without_exposure_and_older_snapshots_remain_readable() {
    use safe_cex_types::store_model::PositionSettings;
    let row =
        json!({"id":"p","symbol":"BTCUSDT","side":"long","leverage":7.0,"marginType":"isolated"});
    let native: PositionSettings = serde_json::from_value(row.clone()).unwrap();
    assert_eq!(native.leverage, 7.0);
    assert_eq!(
        native.margin_type,
        Some(safe_cex_types::MarginType::Isolated)
    );
    assert_eq!(native.position_mode, None);
    assert_eq!(serde_json::to_value(native).unwrap(), row);
    for invalid in [
        json!(["p", "BTCUSDT", "long", 7]),
        json!({"id":"p","symbol":"BTCUSDT","side":"long","leverage":null}),
        json!({"id":"p","symbol":"BTCUSDT","side":"long","leverage":7,"marginType":null}),
    ] {
        assert!(serde_json::from_value::<PositionSettings>(invalid).is_err());
    }
    let mut snapshot = serde_json::to_value(initial_store_data()).unwrap();
    snapshot["positionSettings"] = json!({"p": row});
    let decoded: StoreData = serde_json::from_value(snapshot.clone()).unwrap();
    assert!(decoded.positions.is_empty());
    assert_eq!(decoded.position_settings["p"].leverage, 7.0);
    assert_eq!(serde_json::to_value(decoded).unwrap(), snapshot);
    snapshot.as_object_mut().unwrap().remove("positionSettings");
    assert!(
        serde_json::from_value::<StoreData>(snapshot)
            .unwrap()
            .position_settings
            .is_empty()
    );
}

#[test]
fn positions_completeness_is_optional_but_cannot_be_null_or_invented() {
    let old = json!({"balance":true,"orders":true,"markets":true,"tickers":true,"positions":true});
    let loaded: StoreDataLoaded = serde_json::from_value(old.clone()).unwrap();
    assert_eq!(loaded.positions_complete, None);
    let mut value = old;
    value["positionsComplete"] = json!(true);
    assert_eq!(
        serde_json::from_value::<StoreDataLoaded>(value.clone())
            .unwrap()
            .positions_complete,
        Some(true)
    );
    value["positionsComplete"] = Value::Null;
    assert!(serde_json::from_value::<StoreDataLoaded>(value).is_err());
}

#[test]
fn stale_lists_are_optional_and_absent_from_an_older_source() {
    let old = json!({"balance":true,"orders":true,"markets":true,"tickers":true,"positions":true});
    let loaded: StoreDataLoaded = serde_json::from_value(old.clone()).unwrap();
    assert_eq!((loaded.orders_stale, loaded.positions_stale), (None, None));
    assert_eq!(serde_json::to_value(&loaded).unwrap(), old);
    let mut value = old.clone();
    value["ordersStale"] = json!(true);
    value["positionsStale"] = json!(true);
    let loaded: StoreDataLoaded = serde_json::from_value(value).unwrap();
    assert_eq!(
        (loaded.orders_stale, loaded.positions_stale),
        (Some(true), Some(true))
    );
    for key in ["ordersStale", "positionsStale"] {
        let mut value = old.clone();
        value[key] = Value::Null;
        assert!(serde_json::from_value::<StoreDataLoaded>(value).is_err());
    }
}

#[test]
fn stale_symbols_are_optional_and_round_trip() {
    let old = serde_json::to_value(initial_store_data()).unwrap();
    assert!(old.get("ordersStaleSymbols").is_none());
    let store: StoreData = serde_json::from_value(old.clone()).unwrap();
    assert_eq!(store.orders_stale_symbols, None, "the whole account");
    let mut value = old;
    value["ordersStaleSymbols"] = json!(["BTCUSDT"]);
    let store: StoreData = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(serde_json::to_value(&store).unwrap(), value);
}

#[test]
fn the_symbols_a_position_list_misses_are_optional_and_round_trip() {
    let old = serde_json::to_value(initial_store_data()).unwrap();
    assert!(old.get("positionsCompleteExcept").is_none());
    let store: StoreData = serde_json::from_value(old.clone()).unwrap();
    assert_eq!(store.positions_complete_except, None, "proves nothing");
    let mut value = old;
    value["positionsCompleteExcept"] = json!(["NEW-PERP"]);
    let store: StoreData = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(serde_json::to_value(&store).unwrap(), value);
}
