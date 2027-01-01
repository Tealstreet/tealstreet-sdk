#![cfg(feature = "derive")]

use safe_cex_engine::signing::{Identities, Provider, SignError};
use safe_cex_venue_derive::sign::sign_digest;
use safe_cex_venue_derive::statement::{self, Order, Signer};
use safe_cex_venues::hosted_wallet::{self, Account};

const WALLET: &str = "0x1111111111111111111111111111111111111111";
// The public disposable signing-vector key; it controls no account.
const KEY: &str = "0xabababababababababababababababababababababababababababababababab";
const NOW: u64 = 1_796_221_963_877;

fn device() -> (Provider, Identities) {
    let mut options: safe_cex_venues::EngineOptions =
        serde_json::from_value(serde_json::json!({ "applicationId": WALLET, "secret": KEY }))
            .unwrap();
    safe_cex_venues::prepare_local_signer_for("derive", &mut options).unwrap()
}

fn account(testnet: bool) -> Account {
    Account {
        key: Some(session_text()),
        application_id: Some(WALLET.into()),
        testnet,
        ..Account::default()
    }
}

fn sign(account: &Account, to_sign: &str, format: &str, now: u64) -> Result<String, SignError> {
    let (provider, identities) = device();
    hosted_wallet::sign(
        "derive",
        &identities,
        account,
        &provider,
        to_sign,
        format,
        now as f64,
    )
}

fn session_text() -> String {
    safe_cex_crypto::ethereum::private_key_address(KEY).unwrap()
}

fn session_address() -> [u8; 20] {
    safe_cex_venue_derive::sign::parse_address(
        &safe_cex_crypto::ethereum::private_key_address(KEY).unwrap(),
    )
    .unwrap()
}

fn order() -> Order {
    Order {
        kind: statement::ORDER.into(),
        owner: WALLET.into(),
        testnet: false,
        subaccount_id: 9,
        nonce: NOW * 1_000_000 + 3,
        expiry: NOW / 1000 + 100 * 86_400,
        timestamp: NOW,
        asset: "0xAf65752C4643E25C02F693f9D4FE19cF23a095E3".into(),
        sub_id: "0".into(),
        limit_price: "2900.5".into(),
        amount: "0.5".into(),
        max_fee: "1.82".into(),
        is_bid: true,
    }
}

/// The device's signatures are the venue's own local ones over the same statement,
/// so a hosted order body is byte-identical to a local one.
#[test]
fn device_signs_orders_and_logins_exactly_as_the_venue() {
    let text = statement::order(&order());
    let (action, login) = statement::order_digests(
        &text,
        &Signer {
            owner: WALLET,
            address: session_address(),
            testnet: false,
            now_ms: NOW as f64,
        },
    )
    .unwrap();
    let address = safe_cex_crypto::hex(&session_address());
    let bare = |signature: String| signature.trim_start_matches("0x").to_owned();
    assert_eq!(
        sign(&account(false), &text, "derive-order", NOW).unwrap(),
        format!(
            "0x{address}{}{}",
            bare(sign_digest(&action, KEY).unwrap()),
            bare(sign_digest(&login, KEY).unwrap())
        )
    );
    assert_eq!(
        sign(
            &account(false),
            &statement::login(WALLET, NOW),
            "derive-login",
            NOW + 5_000
        )
        .unwrap(),
        format!(
            "0x{address}{}",
            bare(sign_digest(&safe_cex_venue_derive::sign::login_digest(NOW), KEY).unwrap())
        )
    );
}

#[test]
fn device_confirms_only_its_own_session_key_address() {
    assert_eq!(
        sign(&account(false), &session_text(), "derive-address", NOW)
            .map(|text| text.to_ascii_lowercase()),
        Ok(format!("0x{}", safe_cex_crypto::hex(&session_address())))
    );
    // The owner wallet is not the signer, and neither is any other address.
    for other in [WALLET, "0x2222222222222222222222222222222222222222"] {
        assert_eq!(
            sign(&account(false), other, "derive-address", NOW),
            Err(SignError::InvalidRequest)
        );
    }
}

#[test]
fn device_refuses_statements_it_could_not_have_produced() {
    let own = account(false);
    let with = |edit: fn(&mut Order)| {
        let mut order = order();
        edit(&mut order);
        statement::order(&order)
    };
    let refused = [
        (
            with(|o| o.owner = "0x2222222222222222222222222222222222222222".into()),
            "foreign owner",
        ),
        (with(|o| o.testnet = true), "other network"),
        (
            with(|o| o.expiry = o.timestamp / 1000 + 121 * 86_400),
            "expiry past 120 days",
        ),
        (with(|o| o.expiry = o.timestamp / 1000), "expired"),
        (
            with(|o| {
                o.timestamp -= 59_000;
                o.nonce = o.timestamp * 1_000_000;
                o.expiry = o.timestamp / 1000 + 1;
            }),
            "expired on the device clock within a fresh stamp",
        ),
        (
            with(|o| o.nonce = (o.timestamp - 3_600_000) * 1_000_000),
            "nonce off the stamp",
        ),
        (with(|o| o.timestamp -= 120_000), "stale stamp"),
        (with(|o| o.kind = statement::LOGIN.into()), "login kind"),
        (
            statement::order(&order())
                .replace(r#""isBid":true"#, r#""isBid":true,"module":"0x01""#),
            "an unknown field",
        ),
        (
            statement::order(&order()).replace(r#""isBid":true"#, r#""isBid":true,"isBid":false"#),
            "a duplicate field",
        ),
        (format!("0x{}", "ab".repeat(32)), "a bare digest"),
    ];
    for (text, why) in refused {
        assert!(sign(&own, &text, "derive-order", NOW).is_err(), "{why}");
    }
    for (text, now, why) in [
        (statement::login(WALLET, NOW), NOW + 61_000, "stale login"),
        (
            statement::login("0x2222222222222222222222222222222222222222", NOW),
            NOW,
            "foreign login",
        ),
        (statement::order(&order()), NOW, "an order as a login"),
        (
            statement::login(WALLET, NOW).replace('}', &format!(r#","timestamp":{}}}"#, NOW + 1)),
            NOW,
            "a duplicate stamp",
        ),
        (
            statement::login(WALLET, NOW).replace('}', r#","nonce":1}"#),
            NOW,
            "an unknown login field",
        ),
    ] {
        assert!(sign(&own, &text, "derive-login", now).is_err(), "{why}");
    }
    assert_eq!(
        sign(&own, &statement::login(WALLET, NOW), "hex", NOW),
        Err(SignError::InvalidRequest)
    );
    let (provider, identities) = device();
    assert_eq!(
        hosted_wallet::sign(
            "bitget",
            &identities,
            &own,
            &provider,
            &statement::login(WALLET, NOW),
            "derive-login",
            NOW as f64
        ),
        Err(SignError::Unsupported)
    );
}
