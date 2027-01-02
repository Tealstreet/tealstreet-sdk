use super::*;
use serde_json::{Value, json};

fn init(venue: &str, key: &str) -> InitPayload {
    serde_json::from_value(json!({"accountName":"desktop", "exchangeName":venue, "key":key}))
        .unwrap()
}

fn digest(init: &InitPayload) -> String {
    identity::digest("alice", init)
        .unwrap()
        .unwrap_or_else(|| panic!("hosted private identity: {}", init.exchange_name))
}

// TEAL-1563: tealstreet-next pins the same keys in `order/autoStopMaintainerLease.test.ts`
#[test]
fn an_accounts_key_is_the_one_its_pages_work_out() {
    let main = json!({
        "accountName": "any label",
        "exchangeName": "hyperliquid",
        "key": "0x1111111111111111111111111111111111111111",
        "applicationId": "0x2222222222222222222222222222222222222222",
    });
    let mut empty = main.clone();
    for field in [
        "vault",
        "subaccount",
        "apiKeyIndex",
        "orderlyExchangeId",
        "paradexAddress",
        "grvtTradingAccountId",
        "bybitSiteId",
    ] {
        empty[field] = json!("");
    }
    let mut vault = main.clone();
    vault["vault"] = json!("0x3333333333333333333333333333333333333333");
    let other = json!({
        "accountName": "main",
        "exchangeName": "bitunix",
        "testnet": true,
        "key": "synthetic \"key\" é",
        "apiKeyIndex": "4",
        "subaccount": "sub",
    });
    let mut number = other.clone();
    number["apiKeyIndex"] = json!(4);
    // neither side trims
    let mut spaces = json!({ "accountName": "main", "exchangeName": "bitunix" });
    spaces["key"] = json!(" 123 ");
    spaces["subaccount"] = json!(" ");
    let digits = json!({ "accountName": "main", "exchangeName": "bitunix", "key": 123 });
    for (init, key) in [
        (spaces, "asl:e5907ad241fd510c61910e6d1b37e5b9204cfa89"),
        (digits, "asl:819bff2afbd148d36b134e994498bb1ae7841518"),
        (empty, "asl:a74dcac18b4b24cfcf3789524d72e80fd0d2287a"),
        (number, "asl:8a853d41b96ee28fc35d75c3fc3a3d29a13800ba"),
        (main, "asl:a74dcac18b4b24cfcf3789524d72e80fd0d2287a"),
        (vault, "asl:4ef860a3dd2b2a2bfcaa2010d42bc47f6376fde1"),
        (other, "asl:8a853d41b96ee28fc35d75c3fc3a3d29a13800ba"),
    ] {
        let init: InitPayload = serde_json::from_value(init).unwrap();
        assert_eq!(identity::page_lease(&init).as_deref(), Some(key));
    }
    assert_eq!(identity::page_lease(&init("bitunix", "")), None);
}

#[test]
fn hosted_identity_covers_each_declared_remote_venue() {
    let rules: Value = serde_json::from_str(include_str!(
        "../../../../../packages/safe-cex/src/exchanges/rust/construction-rules.json"
    ))
    .unwrap();
    let wallets = [
        "hyperliquid",
        "hyperliquidspot",
        "grvt",
        "derive",
        "paradex",
        "lighter",
        "lighter-robinhood",
        "backpack",
    ];
    let mut checked = 0;
    for (venue, rule) in rules["venues"].as_object().unwrap() {
        // Unhosted venues are refused before construction and keep label identity.
        if rule["remoteSigning"]["enabled"] != true
            || !crate::delegated::hosted(venue)
            || wallets.contains(&venue.as_str())
        {
            assert!(
                wallets.contains(&venue.as_str())
                    || identity::digest("alice", &init(venue, "synthetic-key-A"))
                        .unwrap()
                        .is_none(),
                "unhosted: {venue}"
            );
            continue;
        }
        let first = init(venue, "synthetic-key-A");
        let id = digest(&first);
        assert_eq!(id.len(), 64, "{venue}");
        let mut alias = first.clone();
        alias.account_name = "phone".into();
        assert_eq!(digest(&alias), id, "labels: {venue}");
        alias.key = "synthetic-key-B".into();
        assert_ne!(digest(&alias), id, "keys: {venue}");
        assert_ne!(
            identity::digest("bob", &first).unwrap().unwrap(),
            id,
            "owners: {venue}"
        );
        alias = first.clone();
        alias.testnet = Some(true);
        if matches!(venue.as_str(), "okxdemo" | "okxeudemo" | "okxdemospot") {
            assert_eq!(digest(&alias), id, "effective demo: {venue}");
        } else {
            assert_ne!(digest(&alias), id, "networks: {venue}");
        }
        alias = first.clone();
        alias.public_only = Some(true);
        assert!(
            identity::digest("", &alias).unwrap().is_none(),
            "public: {venue}"
        );
        checked += 1;
    }
    // Derive enabled remote signing in the wallet list; its identity test is below.
    assert_eq!(checked, 35);
}

#[test]
fn derive_identity_is_its_session_key_under_its_owner_wallet() {
    let address = |n: char| format!("0x{}", n.to_string().repeat(40));
    let init = |key: &str, wallet: &str| -> InitPayload {
        serde_json::from_value(json!({"accountName":"desktop", "exchangeName":"derive",
            "key":key, "applicationId":wallet}))
        .unwrap()
    };
    let id = digest(&init(&address('1'), &address('2')));
    let mut alias = init(
        &address('1').to_uppercase().replace("0X", "0x"),
        &address('2'),
    );
    alias.account_name = "phone".into();
    assert_eq!(digest(&alias), id, "labels and address case");
    // The identity holds the wallet, so its spelling cannot refuse a second join.
    let (lower, mixed) = (
        init(&address('1'), &address('a')),
        init(&address('1'), &format!("0x{}", "A".repeat(40))),
    );
    assert_eq!(digest(&lower), digest(&mixed), "wallet case");
    assert!(same_handover_settings(
        &lower.fingerprint(),
        &mixed.fingerprint()
    ));
    assert_ne!(
        digest(&init(&address('3'), &address('2'))),
        id,
        "another session key"
    );
    assert_ne!(
        digest(&init(&address('1'), &address('4'))),
        id,
        "another wallet"
    );
    for (key, wallet) in [
        ("synthetic-key".to_owned(), address('2')),
        (address('1'), String::new()),
    ] {
        assert!(identity::digest("alice", &init(&key, &wallet)).is_err());
    }
    // The venue accepts both addresses without `0x`; so does the identity.
    let bare = init(&"1".repeat(40), &"2".repeat(40));
    assert_eq!(digest(&bare), id, "unprefixed addresses");
    assert!(same_handover_settings(
        &bare.fingerprint(),
        &id_init().fingerprint()
    ));
}

fn id_init() -> InitPayload {
    serde_json::from_value(json!({"accountName":"desktop", "exchangeName":"derive",
        "key":format!("0x{}", "1".repeat(40)), "applicationId":format!("0x{}", "2".repeat(40))}))
    .unwrap()
}

#[test]
fn derive_identity_separates_subaccounts_under_one_session_key() {
    let with = |subaccount: Option<&str>| {
        let mut init = id_init();
        init.subaccount = subaccount.map(str::to_owned);
        init
    };
    let (nine, ten) = (with(Some("9")), with(Some("10")));
    assert_ne!(digest(&nine), digest(&ten), "another subaccount");
    assert_ne!(digest(&nine), digest(&with(None)), "a chosen subaccount");
    assert_eq!(digest(&with(None)), digest(&with(Some(""))), "unset");
    // Read as the venue reads it: trimmed, then a u64.
    let spelled = with(Some(" +9 "));
    assert_eq!(digest(&spelled), digest(&nine), "spelling");
    assert!(same_handover_settings(
        &spelled.fingerprint(),
        &nine.fingerprint()
    ));
    assert!(identity::digest("alice", &with(Some("nine"))).is_err());
}

#[test]
fn derive_sealed_signer_check_accepts_an_unprefixed_session_key_address() {
    use safe_cex_engine::signing::{Algorithm, KeyRef, Provider};
    let key = KeyRef("session".into());
    let mut signer = safe_cex_crypto::signer::LocalSigner::new();
    signer
        .insert_declared(key.clone(), vec![0x11; 32], Algorithm::Secp256k1Digest)
        .unwrap();
    let provider: Provider = std::sync::Arc::new(signer);
    let mut init = id_init();
    for (claimed, ok) in [
        ("0x19e7e376e7c213b7e7e7e46cc70a5dd086daff2a", true),
        ("19E7E376E7C213B7E7E7E46CC70A5DD086DAFF2A", true),
        ("0x1111111111111111111111111111111111111111", false),
    ] {
        init.key = claimed.into();
        assert_eq!(
            identity::check_sealed_signer(&init, &provider, &key).is_ok(),
            ok,
            "{claimed}"
        );
    }
}

#[test]
fn hosted_identity_preserves_opaque_key_case_and_declared_trimming() {
    for venue in ["bitunix", "mexc", "bybit", "kraken", "coinbase", "woo"] {
        let first = init(venue, "synthetic-Key-A");
        let padded = init(venue, " synthetic-Key-A ");
        let trim = safe_cex_venues::signer_setup_policy(venue)
            .primary
            .and_then(|p| p.trim_credential)
            == Some(true);
        assert_eq!(digest(&first) == digest(&padded), trim, "{venue}");
        assert_ne!(
            digest(&first),
            digest(&init(venue, "synthetic-key-a")),
            "{venue}"
        );
    }
}

#[test]
fn hosted_identity_scopes_related_markets_and_separates_sites_and_demo() {
    for family in [
        &["bybit", "bybitinverse", "bybitspot"][..],
        &[
            "binance",
            "binancepm",
            "binanceinverse",
            "binancespot",
            "binanceoptions",
        ][..],
        &["bitget", "bitgetinverse", "bitgetusdc"][..],
        &["kucoin", "kucoinspot"][..],
        &["coinbase", "coinbasespot"][..],
        &["okx", "okxspot"][..],
        &["okxdemo", "okxdemospot"][..],
    ] {
        let id = digest(&init(family[0], "synthetic-key"));
        for venue in family {
            assert_eq!(digest(&init(venue, "synthetic-key")), id, "{venue}");
        }
    }
    for (main, other) in [
        ("bybit", "bybitdemo"),
        ("bybit", "paper"),
        ("okx", "okxeu"),
        ("okx", "okxdemo"),
        ("okxeu", "okxeudemo"),
        ("okxspot", "okxdemospot"),
    ] {
        assert_ne!(
            digest(&init(main, "synthetic-key")),
            digest(&init(other, "synthetic-key"))
        );
    }
}

#[test]
fn hosted_wallet_identity_requires_its_public_signing_binding() {
    for venue in ["hyperliquid", "hyperliquidspot", "grvt", "paradex"] {
        let first = init(venue, "synthetic-key");
        assert!(identity::digest("alice", &first).is_err(), "{venue}");
    }
}

#[test]
fn hosted_lighter_keeps_its_label_identity() {
    for venue in ["lighter", "lighter-robinhood"] {
        let first = InitPayload {
            application_id: Some("42".into()),
            api_key_index: Some("1".into()),
            ..init(venue, "synthetic-key")
        };
        assert_eq!(identity::digest("alice", &first), Ok(None), "{venue}");
        assert_eq!(identity::registry_name("alice", &first).unwrap(), "desktop");
    }
}

#[test]
fn hosted_identity_settings_exclude_public_keys_for_every_hmac_venue() {
    for venue in [
        "bybitinverse",
        "binance",
        "okx",
        "bitget",
        "blofin",
        "kucoin",
        "phemex",
        "woo",
        "bitunix",
        "mexc",
        "kraken",
        "cryptocom",
        "apexomni",
        "coinbase",
    ] {
        let first = init(venue, "synthetic-key-A");
        let mut second = first.clone();
        second.key = "synthetic-key-B".into();
        assert_eq!(first.fingerprint(), second.fingerprint(), "{venue}");
    }
}

#[test]
fn captured_passphrases_change_settings_but_not_public_identity() {
    let rules: Value = serde_json::from_str(include_str!(
        "../../../../../packages/safe-cex/src/exchanges/rust/construction-rules.json"
    ))
    .unwrap();
    let mut checked = 0;
    for (venue, rule) in rules["venues"].as_object().unwrap() {
        if rule["remoteSigning"]["enabled"] != true
            || !rule["remoteSigning"]["passphraseHeader"].is_string()
        {
            continue;
        }
        let mut first = init(venue, "synthetic-key-A");
        first.passphrase = Some("synthetic-passphrase-A".into());
        let mut changed = first.clone();
        changed.passphrase = Some("synthetic-passphrase-B".into());
        assert_eq!(digest(&first), digest(&changed), "identity: {venue}");
        assert_ne!(
            first.fingerprint(),
            changed.fingerprint(),
            "settings: {venue}"
        );
        assert_eq!(first.fingerprint(), first.clone().fingerprint());
        let fields: Value = serde_json::from_str(&first.fingerprint()).unwrap();
        assert!(fields.get("key").is_none(), "public key: {venue}");
        let opaque = fields["passphrase"].as_str().unwrap();
        assert_eq!(opaque.len(), 64, "digest length: {venue}");
        assert!(opaque.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert!(!first.fingerprint().contains("synthetic-passphrase-A"));
        checked += 1;
    }
    assert_eq!(checked, 11);

    let mut kucoin = init("kucoin", "synthetic-key-A");
    kucoin.passphrase = Some("device-derived-control-A".into());
    let mut changed = kucoin.clone();
    changed.passphrase = Some("device-derived-control-B".into());
    assert_eq!(kucoin.fingerprint(), changed.fingerprint());

    let optional = init("apexomni", "synthetic-key-A");
    let mut supplied = optional.clone();
    supplied.passphrase = Some("synthetic-optional-passphrase".into());
    assert_eq!(digest(&optional), digest(&supplied));
    assert_ne!(optional.fingerprint(), supplied.fingerprint());
}

#[test]
fn hosted_hyperliquid_identity_uses_signer_and_vault_scope() {
    for venue in ["hyperliquid", "hyperliquidspot"] {
        let first: InitPayload = serde_json::from_value(json!({
            "accountName":"desktop", "exchangeName":venue,
            "key":"0x1111111111111111111111111111111111111111",
            "hyperliquidSignerAddress":"0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        }))
        .unwrap();
        let original = digest(&first);
        let mut alias = serde_json::to_value(&first).unwrap();
        alias["hyperliquidSignerAddress"] = "0xAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".into();
        assert_eq!(digest(&serde_json::from_value(alias).unwrap()), original);
        for (field, value) in [
            (
                "hyperliquidSignerAddress",
                "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            ),
            ("vault", "0x3333333333333333333333333333333333333333"),
        ] {
            let mut changed = serde_json::to_value(&first).unwrap();
            changed[field] = value.into();
            assert_ne!(
                digest(&serde_json::from_value(changed).unwrap()),
                original,
                "{field}"
            );
        }
        // The API-wallet `key` is a setting: it never selects another identity.
        let mut wallet = first.clone();
        wallet.key = "0x2222222222222222222222222222222222222222".into();
        assert_eq!(digest(&wallet), original);
        assert_ne!(wallet.fingerprint(), first.fingerprint());
        // Master accepted a `key` saved without `0x`; so does identity.
        let mut bare = first.clone();
        bare.key = "1111111111111111111111111111111111111111".into();
        assert_eq!(digest(&bare), original, "{venue}: bare-hex key");
        // Likewise a vault: the bare spelling is the same vault identity.
        let mut vault = first.clone();
        vault.vault = Some("0x3333333333333333333333333333333333333333".into());
        let mut bare_vault = first.clone();
        bare_vault.vault = Some("3333333333333333333333333333333333333333".into());
        assert_eq!(
            digest(&bare_vault),
            digest(&vault),
            "{venue}: bare-hex vault"
        );
        bare_vault.vault = Some("333333333333333333333333333333333333333".into());
        assert!(
            identity::digest("alice", &bare_vault).is_err(),
            "{venue}: short vault"
        );
        for invalid in [
            "",
            "0x",
            "not-an-address",
            "11111111111111111111111111111111111111",
        ] {
            let mut refused = first.clone();
            refused.key = invalid.into();
            assert!(
                identity::digest("alice", &refused).is_err(),
                "{venue}: {invalid}"
            );
        }
    }
}

#[test]
fn hosted_grvt_identity_uses_trading_account_and_signer() {
    let first: InitPayload = serde_json::from_value(json!({
        "accountName":"desktop", "exchangeName":"grvt", "key":"synthetic-login-A",
        "grvtTradingAccountId":"00042", "grvtSignerAddress":"0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    })).unwrap();
    let original = digest(&first);
    let mut same = first.clone();
    same.grvt_trading_account_id = Some("42".into());
    same.grvt_signer_address = Some("0xAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".into());
    same.key = "synthetic-login-B".into();
    assert_eq!(digest(&same), original);
    same.grvt_trading_account_id = Some("43".into());
    assert_ne!(digest(&same), original);
    same = first.clone();
    same.grvt_signer_address = Some("0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into());
    assert_ne!(digest(&same), original);
}

#[test]
fn hosted_paradex_identity_uses_the_account_and_subkey_public_key() {
    let mut scalar = [0; 32];
    scalar[31] = 7;
    let public = safe_cex_crypto::hex(&safe_cex_crypto::starknet::public_key_bytes(&scalar));
    let first: InitPayload = serde_json::from_value(json!({
        "accountName":"desktop", "exchangeName":"paradex", "key":format!("0x{public}"),
        "paradexAddress":"0xabc", "subkeyAddress":format!("0x{public}")
    }))
    .unwrap();
    let original = digest(&first);
    let mut same = serde_json::to_value(&first).unwrap();
    same["paradexAddress"] = format!("0x{:0>64}", "ABC").into();
    same["subkeyAddress"] = format!("0x{}", public.to_uppercase()).into();
    assert_eq!(digest(&serde_json::from_value(same).unwrap()), original);
    let mut other = first.clone();
    other.paradex_address = Some("0xabd".into());
    assert_ne!(digest(&other), original);
    scalar[31] = 8;
    let mut other = first.clone();
    other.subkey_address = Some(format!(
        "0x{}",
        safe_cex_crypto::hex(&safe_cex_crypto::starknet::public_key_bytes(&scalar))
    ));
    assert_ne!(digest(&other), original);
    for invalid in [None, Some("0x0".to_owned()), Some("not-hex".to_owned())] {
        let mut other = first.clone();
        other.subkey_address = invalid;
        assert!(identity::digest("u", &other).is_err());
    }
}

#[test]
fn hosted_backpack_identity_uses_validated_public_key_bytes() {
    use base64::Engine as _;
    let public = |n| {
        base64::engine::general_purpose::STANDARD
            .encode(safe_cex_crypto::ed25519::public_key(&[n; 32]).unwrap())
    };
    let first = init("backpack", &public(7));
    assert_ne!(digest(&first), digest(&init("backpack", &public(8))));
    for key in [
        "",
        "synthetic-invalid",
        "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
    ] {
        assert!(identity::digest("alice", &init("backpack", key)).is_err());
    }
}

#[test]
fn hosted_identity_uses_effective_demo_network_not_redundant_flags() {
    let network = |venue: &str, testnet| {
        let mut account = init(venue, "synthetic-key");
        account.testnet = Some(testnet);
        digest(&account)
    };
    assert_eq!(network("bybit", true), network("bybitdemo", true));
    assert_ne!(network("bybitdemo", false), network("bybitdemo", true));
    for (main, demo) in [
        ("okx", "okxdemo"),
        ("okxeu", "okxeudemo"),
        ("okxspot", "okxdemospot"),
    ] {
        assert_eq!(network(main, true), network(demo, false));
        assert_eq!(network(main, true), network(demo, true));
        assert_ne!(network(main, false), network(demo, false));
    }
}

#[test]
fn hosted_identity_separates_binance_spot_test_keys_from_derivatives_demo() {
    let mut spot = init("binancespot", "synthetic-key");
    let mut futures = init("binance", "synthetic-key");
    assert_eq!(digest(&spot), digest(&futures));
    spot.testnet = Some(true);
    futures.testnet = Some(true);
    assert_ne!(digest(&spot), digest(&futures));
    futures.exchange_name = "binancepm".into();
    assert_ne!(digest(&spot), digest(&futures));
}
