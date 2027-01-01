//! TS: `autoStopLeaseKey` (`apps/web/src/order/autoStopMaintainerLease.ts`). The key one venue
//! account's automation lease is held under, the same on every host that has the account's key.

use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// The hex digits of the hash a key keeps.
const HASH_DIGITS: usize = 40;

/// The fields of a stored account that name its venue account. Its label and secrets are not among
/// them, so reading one from a whole stored account drops both.
///
/// The optional fields stay raw JSON: the hash covers each value as it was stored, so `"3"` and `3`
/// are different accounts here as they are in TypeScript.
#[derive(Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LeaseIdentity {
    pub exchange: String,
    /// The public key id, never the secret.
    pub api_key: Option<String>,
    pub testnet: Option<bool>,
    pub application_id: Value,
    pub api_key_index: Value,
    pub vault: Value,
    pub subaccount: Value,
    pub orderly_exchange_id: Value,
    pub paradex_address: Value,
    pub grvt_trading_account_id: Value,
    pub bybit_site_id: Value,
    pub hyrotrader_demo: Option<bool>,
}

/// The account's lease key, or `None` without an API key: nothing then proves two hosts hold the
/// same account. Changing one byte of the hashed text would let an old and a new host both hold it.
pub fn lease_key(identity: &LeaseIdentity) -> Option<String> {
    let api_key = identity.api_key.as_deref().filter(|key| !key.is_empty())?;
    let hashed = json!([
        "tealstreet-auto-stop-lease",
        [
            identity.exchange,
            identity.testnet.unwrap_or(false),
            api_key,
            identity.application_id,
            identity.api_key_index,
            identity.vault,
            identity.subaccount,
            identity.orderly_exchange_id,
            identity.paradex_address,
            identity.grvt_trading_account_id,
            identity.bybit_site_id,
            identity.hyrotrader_demo.unwrap_or(false),
        ]
    ])
    .to_string();
    let mut key = String::from("asl:");
    for byte in &Sha256::digest(hashed.as_bytes())[..HASH_DIGITS / 2] {
        key.push_str(&format!("{byte:02x}"));
    }
    Some(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key_of(account: Value) -> Option<String> {
        lease_key(&serde_json::from_value(account).expect("an account"))
    }

    /// Every key here is what the TypeScript `autoStopLeaseKey` returned for the same account.
    #[test]
    fn keys_match_the_typescript_byte_for_byte() {
        let cases = [
            (
                json!({ "exchange": "binance", "apiKey": "key-1" }),
                "asl:011ed3dd8d0f769f180035271356649897bb8783",
            ),
            (
                json!({ "exchange": "bybit", "apiKey": "key-1", "testnet": true, "bybitSiteId": "BRA_BTL" }),
                "asl:087b1a6afbbff2ccfc01cd597dfc7ddb7f3a1e87",
            ),
            (
                json!({ "exchange": "bybit", "apiKey": "key-1", "testnet": false, "hyrotraderDemo": true }),
                "asl:1275b2c10991ca6ff6432f04f7875ee2667a3986",
            ),
            (
                json!({ "exchange": "okx", "apiKey": "key-1", "applicationId": "pass phrase" }),
                "asl:737f66644c4b8fea7694c567cfb5e0f2f9893e0f",
            ),
            (
                json!({ "exchange": "lighter", "apiKey": "0xabc", "applicationId": "42", "apiKeyIndex": "3" }),
                "asl:8ac9f0ea11c3e46342351b7efe50be696ba1cc0d",
            ),
            (
                json!({ "exchange": "lighter", "apiKey": "0xabc", "applicationId": "42", "apiKeyIndex": 3 }),
                "asl:4ea2b344113b318837934517c1d961a30afb0eb0",
            ),
            (
                json!({ "exchange": "hyperliquid", "apiKey": "0xabc", "vault": "0xdef" }),
                "asl:3e0c631dad9541f3a43f749b147750ef35e8095e",
            ),
            (
                json!({ "exchange": "orderly", "apiKey": "key-1", "orderlyExchangeId": "woofi_pro", "subaccount": "" }),
                "asl:257f9138c828cfc8b9b82abe1efcb791b1492bf3",
            ),
            (
                json!({ "exchange": "paradex", "apiKey": "key-1", "paradexAddress": "0x123", "subaccount": null }),
                "asl:c64455ce183560f57c2598760786497ffe0dda6b",
            ),
            (
                json!({ "exchange": "grvt", "apiKey": "key-1", "grvtTradingAccountId": "99" }),
                "asl:0af8ac675969c559d90a006f965f5c5bdb656415",
            ),
            // the characters JSON.stringify escapes, and the ones it leaves alone
            (
                json!({ "exchange": "phemex", "apiKey": "k\"\\/\n\u{1}\u{7f}\u{2028}é😀", "subaccount": "main" }),
                "asl:f082dd3cee5065ce2a91ad64da7977b48490b58b",
            ),
        ];
        for (account, key) in cases {
            assert_eq!(key_of(account.clone()).as_deref(), Some(key), "{account}");
        }
    }

    #[test]
    fn a_label_or_a_secret_never_changes_the_key() {
        let account = json!({ "exchange": "bybit", "apiKey": "key-1" });
        let named =
            json!({ "exchange": "bybit", "apiKey": "key-1", "name": "Main", "apiSecret": "s" });
        assert_eq!(key_of(account), key_of(named));
    }

    #[test]
    fn an_account_without_an_api_key_has_no_key() {
        assert_eq!(key_of(json!({ "exchange": "bybit" })), None);
        assert_eq!(key_of(json!({ "exchange": "bybit", "apiKey": "" })), None);
        assert_eq!(key_of(json!({ "exchange": "bybit", "apiKey": null })), None);
    }
}
