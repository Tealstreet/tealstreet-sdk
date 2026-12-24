use safe_cex_types::{
    AccountGreeks, ExchangeOptions, GreekConvention, Market, OptionChainRow, OptionRight,
    OptionSettlementStatus, OptionTermsSettlement, OptionTermsStyle, PlaceOrderOpts, Position,
    Ticker,
};
use serde_json::{Value, json};

fn market() -> Value {
    json!({"id":"BTC-27DEC26-100000-C", "symbol":"BTC-27DEC26-100000-C", "base":"BTC",
        "quote":"USDC", "active":true, "reduceOnlyMarket":false, "precision":{"amount":0.01,"price":5},
        "limits":{"amount":{"min":0.01,"max":500},"leverage":{"min":1,"max":1}}})
}

#[test]
fn market_option_terms_and_price_limit_decode_natively_and_round_trip() {
    let mut input = market();
    input["limits"]["price"] = json!({"min": 5});
    input["option"] = json!({"underlying":"BTC", "expiry":1798358400000.0_f64, "strike":100000,
        "right":"call", "style":"european", "settlement":"cash", "premiumAsset":"USDC",
        "settleAsset":"USDC", "chain":"BTCUSDC", "index":"BTCUSD", "settlementPrice":null});
    let native: Market = serde_json::from_value(input.clone()).unwrap();
    let option = native.option.as_ref().expect("OPTION native terms");
    assert_eq!(option.underlying, "BTC", "OPTION native underlying");
    assert_eq!(
        option.expiry.to_bits(),
        1798358400000.0_f64.to_bits(),
        "OPTION native expiry"
    );
    assert_eq!(
        option.strike.to_bits(),
        100000.0_f64.to_bits(),
        "OPTION native strike"
    );
    assert_eq!(option.right, OptionRight::Call, "OPTION native right");
    assert_eq!(
        option.style,
        OptionTermsStyle::European,
        "OPTION native style"
    );
    assert_eq!(
        option.settlement,
        OptionTermsSettlement::Cash,
        "OPTION native settlement"
    );
    assert_eq!(option.premium_asset, "USDC", "OPTION native premium asset");
    assert_eq!(option.settle_asset, "USDC", "OPTION native settle asset");
    assert_eq!(option.chain, "BTCUSDC", "OPTION native chain");
    assert_eq!(option.index, "BTCUSD", "OPTION native index");
    assert_eq!(option.settlement_price, None, "OPTION unsettled price");
    assert_eq!(
        native.limits.price.as_ref().map(|p| p.min.to_bits()),
        Some(5.0_f64.to_bits()),
        "OPTION native price limit"
    );
    // Number lexemes are not the claim (5 vs 5.0); field names, order and values are.
    let wire = serde_json::to_value(&native).unwrap();
    let keys = |v: &Value| v.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
    assert_eq!(keys(&wire), keys(&input), "OPTION wire market key order");
    assert_eq!(
        keys(&wire["option"]),
        keys(&input["option"]),
        "OPTION wire terms key order"
    );
    assert_eq!(
        keys(&wire["limits"]),
        ["amount", "leverage", "price"],
        "OPTION wire limits key order"
    );
    assert_eq!(
        serde_json::from_value::<Market>(wire).unwrap(),
        native,
        "OPTION wire decodes back to the same native market"
    );

    let plain: Market = serde_json::from_value(market()).unwrap();
    assert!(
        plain.option.is_none() && plain.limits.price.is_none(),
        "absent on every other market"
    );
    let wire = serde_json::to_value(plain).unwrap();
    assert!(
        wire.get("option").is_none() && wire["limits"].get("price").is_none(),
        "absent fields stay absent on the wire"
    );

    let mut put = market();
    put["option"] = input["option"].clone();
    put["option"]["right"] = json!("put");
    let put: Market = serde_json::from_value(put).unwrap();
    assert_eq!(
        put.option.unwrap().right,
        OptionRight::Put,
        "OPTION put right"
    );

    for (path, value) in [
        ("right", json!("straddle")),
        ("style", json!("american")),
        ("settlement", json!("physical")),
    ] {
        let mut bad = input.clone();
        bad["option"][path] = value;
        assert!(
            serde_json::from_value::<Market>(bad).is_err(),
            "OPTION refuses unknown {path}"
        );
    }
    let mut settled = input.clone();
    settled["option"]["settlementPrice"] = json!(101_250.5);
    let settled: Market = serde_json::from_value(settled).unwrap();
    assert_eq!(
        settled.option.as_ref().unwrap().settlement_price,
        Some(101_250.5),
        "OPTION published settlement price"
    );
    assert_eq!(
        serde_json::to_value(&native).unwrap()["option"]["settlementPrice"],
        Value::Null,
        "OPTION unsettled price stays an explicit null"
    );
    for path in ["chain", "index", "settlementPrice"] {
        let mut missing = input.clone();
        missing["option"].as_object_mut().unwrap().remove(path);
        assert!(
            serde_json::from_value::<Market>(missing).is_err(),
            "OPTION requires {path}"
        );
    }
    let mut null = input.clone();
    null["option"] = Value::Null;
    assert!(
        serde_json::from_value::<Market>(null).is_err(),
        "OPTION present null refusal"
    );
}

#[test]
fn position_greeks_order_iv_and_market_toggles_decode_natively() {
    let position: Position = serde_json::from_value(json!({"id":"p", "symbol":"S", "side":"long",
        "entryPrice":1, "notional":2, "leverage":1, "unrealizedPnl":0, "contracts":1,
        "liquidationPrice":0,
        "option":{"greeks":{"delta":0.5,"gamma":0.01,"vega":3,"theta":-4,"rho":null,
            "convention":"bsQuote","units":"per-1-vol"},
            "markIv":null, "maintenanceMargin":0,
            "settlement":{"status":"settled","price":97000}}}))
    .unwrap();
    let option = position.option.as_ref().unwrap();
    assert_eq!(option.mark_iv, None, "POSITION unknown IV stays null");
    assert_eq!(
        option.maintenance_margin,
        Some(0.0),
        "POSITION a published zero margin"
    );
    let settlement = option.settlement.as_ref().unwrap();
    assert_eq!(settlement.status, OptionSettlementStatus::Settled);
    assert_eq!(settlement.price, Some(97_000.0));
    // Unknown is written as null, never left out: a missing key is a malformed record.
    for key in ["markIv", "maintenanceMargin"] {
        let mut option = json!({"markIv":0.6, "maintenanceMargin":null});
        option.as_object_mut().unwrap().remove(key);
        assert!(
            serde_json::from_value::<safe_cex_types::PositionOption>(option).is_err(),
            "POSITION option requires {key}"
        );
    }
    let greeks = position
        .option
        .as_ref()
        .and_then(|o| o.greeks.as_ref())
        .unwrap();
    assert_eq!(
        [greeks.delta, greeks.gamma, greeks.vega, greeks.theta].map(|v| v.map(f64::to_bits)),
        [0.5_f64, 0.01, 3.0, -4.0].map(|v| Some(v.to_bits())),
        "GREEKS native numbers"
    );
    assert_eq!(greeks.rho, None, "GREEKS unpublished rho stays null");
    assert_eq!(greeks.convention, GreekConvention::BsQuote);
    assert_eq!(greeks.units, "per-1-vol", "GREEKS native units");

    let order: PlaceOrderOpts = serde_json::from_value(json!({"symbol":"S", "type":"limit",
        "side":"buy", "amount":1, "impliedVolatility":0.45}))
    .unwrap();
    assert_eq!(
        order.implied_volatility.map(f64::to_bits),
        Some(0.45_f64.to_bits()),
        "ORDER native implied volatility"
    );

    let options: ExchangeOptions = serde_json::from_value(json!({"key":"k", "secret":"s",
        "enableOptionMarkets":true, "enableInverseMarkets":false}))
    .unwrap();
    assert_eq!(
        (
            options.enable_option_markets,
            options.enable_inverse_markets
        ),
        (Some(true), Some(false)),
        "OPTIONS native market toggles"
    );
}

#[test]
fn option_tickers_keep_unknown_apart_from_zero_and_greeks_name_a_closed_convention() {
    let wire = json!({"id":"BTC-C", "symbol":"BTC-C", "bid":0.0, "ask":12.5, "last":0.0,
        "mark":11.0, "index":null, "percentage":0.0, "openInterest":0.0, "fundingRate":0.0,
        "fundingTime":0.0, "volume":0.0, "quoteVolume":0.0,
        "option":{"markIv":0.62, "bidIv":null, "askIv":0.65, "bidSize":null, "askSize":3.0,
            "underlyingPrice":48000.0, "forwardPrice":null, "minPrice":5.0, "maxPrice":750.0,
            "greeks":{"delta":0.1, "gamma":null, "vega":2.0, "theta":-3.0, "rho":null,
                "convention":"bsQuote", "units":"u"}}});
    let ticker: Ticker = serde_json::from_value(wire.clone()).unwrap();
    let option = ticker.option.as_ref().unwrap();
    assert_eq!(
        (option.bid_iv, option.ask_iv, option.bid_size),
        (None, Some(0.65), None)
    );
    assert_eq!(option.greeks.as_ref().unwrap().gamma, None);
    assert_eq!(
        serde_json::to_value(&ticker).unwrap(),
        wire,
        "nulls survive output"
    );

    // A perp ticker never grows an option section.
    let mut perp = wire.clone();
    perp.as_object_mut().unwrap().remove("option");
    let perp_ticker: Ticker = serde_json::from_value(perp.clone()).unwrap();
    assert!(perp_ticker.option.is_none());
    assert_eq!(serde_json::to_value(&perp_ticker).unwrap(), perp);

    // Unknown is spelled null: an absent field, an explicit null option or another
    // convention is refused rather than read as zero or as a convention.
    for (path, value) in [
        ("markIv", None),
        ("greeks", None),
        ("greeks.convention", Some(json!("blackScholes"))),
        ("greeks.convention", Some(json!(null))),
        ("greeks.rho", None),
    ] {
        let mut bad = wire.clone();
        let mut target = &mut bad["option"];
        let mut keys = path.split('.').peekable();
        while let Some(key) = keys.next() {
            if keys.peek().is_none() {
                match &value {
                    Some(value) => target[key] = value.clone(),
                    None => {
                        target.as_object_mut().unwrap().remove(key);
                    }
                }
                break;
            }
            target = &mut target[key];
        }
        assert!(
            serde_json::from_value::<Ticker>(bad).is_err(),
            "{path} refused"
        );
    }
    let mut null_option = wire;
    null_option["option"] = json!(null);
    assert!(serde_json::from_value::<Ticker>(null_option).is_err());
}

#[test]
fn chain_rows_are_a_market_and_a_ticker() {
    let row = json!({"market": {}, "quote": {}});
    assert!(
        serde_json::from_value::<OptionChainRow>(row).is_err(),
        "the retired quote shape"
    );
    let account: AccountGreeks = serde_json::from_value(json!({"underlying":"BTC",
        "delta":1, "gamma":null, "vega":null, "theta":null, "rho":null,
        "convention":"unmeasured", "units":"u"}))
    .unwrap();
    assert_eq!(account.convention, GreekConvention::Unmeasured);
    assert_eq!(account.gamma, None);
}
