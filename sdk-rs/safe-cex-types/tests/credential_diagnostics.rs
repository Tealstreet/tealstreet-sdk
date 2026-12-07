use safe_cex_types::{ExchangeAccountConfig, ExchangeOptions, PublicExchangeOptions};
use serde_json::json;

#[test]
fn credential_fields_never_reach_config_debug() {
    let key = concat!("fixture-", "config-key");
    let account: ExchangeAccountConfig = serde_json::from_value(json!({"exchange":"bybit", "name":"fixture", "testnet":false, "apiKey":key, "apiSecret":key, "passphrase":key})).unwrap();
    let options: ExchangeOptions =
        serde_json::from_value(json!({"key":key, "secret":key, "passphrase":key})).unwrap();
    let public: PublicExchangeOptions = serde_json::from_value(
        json!({"key":key, "secret":key, "passphrase":key, "publicDataOnly":true}),
    )
    .unwrap();
    for shown in [
        format!("{account:?}"),
        format!("{options:?}"),
        format!("{public:?}"),
    ] {
        assert!(!shown.contains(key), "credential reached config Debug");
    }
}
