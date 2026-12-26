use safe_cex_types::Market;
use serde_json::{Value, json};

#[test]
fn reduce_only_market_is_required_output_with_a_conservative_legacy_default() {
    let base = json!({"id":"btc", "symbol":"BTCUSDT", "base":"BTC", "quote":"USDT",
        "active":true, "precision":{"amount":0.001,"price":0.1},
        "limits":{"amount":{"min":0.001,"max":10},"leverage":{"min":1,"max":100}}});
    for input_value in [None, Some(false), Some(true)] {
        let mut input = base.clone();
        if let Some(value) = input_value {
            input["reduceOnlyMarket"] = json!(value);
        }
        let native: Market = serde_json::from_value(input).unwrap();
        assert_eq!(native.reduce_only_market, input_value.unwrap_or(false));
        let output = serde_json::to_value(native).unwrap();
        assert_eq!(output["reduceOnlyMarket"], input_value.unwrap_or(false));
    }
    for value in [Value::Null, json!("true"), json!(1)] {
        let mut input = base.clone();
        input["reduceOnlyMarket"] = value;
        assert!(serde_json::from_value::<Market>(input).is_err());
    }
}
