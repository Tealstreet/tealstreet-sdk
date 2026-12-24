//! Derive v3 action signing against Derive's published constants and an
//! independent alloy EIP-712 / ABI oracle.
use alloy_dyn_abi::{DynSolValue, TypedData};
use alloy_primitives::{Address, I256, U256};
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use safe_cex_venue_derive::sign::{
    Action, E18, MATCHING, Network, TRADE_MODULE, TradeData, action_typehash, login_digest,
    parse_address, parse_uint256, sign_digest,
};

// Synthetic keys, built at runtime so no key-shaped literal is committed.
fn key(byte: &str) -> String {
    format!("0x{}", byte.repeat(32))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn address(value: &str) -> [u8; 20] {
    parse_address(value).unwrap()
}

const ETH_PERP_ASSET: &str = "0x4bb4c3cdc7562f08e9910a0c7d8bb7e108861eb4";
const OPTION_SUB_ID: &str = "39614082545622357598554435968";

fn trade(limit: &str, amount: &str, max_fee: &str, sub_id: &str, is_bid: bool) -> TradeData {
    TradeData {
        asset: address(ETH_PERP_ASSET),
        sub_id: parse_uint256(sub_id).unwrap(),
        limit_price: E18::parse(limit).unwrap(),
        amount: E18::parse(amount).unwrap(),
        max_fee: E18::parse(max_fee).unwrap(),
        recipient_id: 9,
        is_bid,
    }
}

#[test]
fn published_typehash_and_domain_separators() {
    // docs.derive.xyz "EIP-712 signing constants".
    assert_eq!(
        hex(&action_typehash()),
        "4d7a9f27c403ff9c0f19bce61d76d82f9aa29f8d6d4b0c5474607d9770d1af17"
    );
    assert_eq!(Network::Mainnet.chain_id(), 1);
    assert_eq!(Network::Testnet.chain_id(), 11_155_111);
    assert_eq!(
        hex(&Network::Mainnet.domain_separator()),
        "da616dfabb88681b08e1592820a41d55ddc62d68de110e327ae99d734506fe19"
    );
    assert_eq!(
        hex(&Network::Testnet.domain_separator()),
        "24d674cd5f2b9d564691c51e9d88f649b99246a2244dd74ce27b96578d773e85"
    );
    assert_eq!(
        MATCHING,
        address("0xeB8d770ec18DB98Db922E9D83260A585b9F0DeAD")
    );
    assert_eq!(
        TRADE_MODULE,
        address("0xB8D20c2B7a1Ad2EE33Bc50eF10876eD3035b5e7b")
    );
}

fn oracle_trade_encoding(data: &TradeData) -> Vec<u8> {
    let e18 = |value: E18| I256::try_from(U256::from(value.raw())).unwrap();
    DynSolValue::Tuple(vec![
        DynSolValue::Address(Address::from(data.asset)),
        DynSolValue::Uint(U256::from_be_bytes(data.sub_id), 256),
        DynSolValue::Int(e18(data.limit_price), 256),
        DynSolValue::Int(e18(data.amount), 256),
        DynSolValue::Uint(U256::from(data.max_fee.raw()), 256),
        DynSolValue::Uint(U256::from(data.recipient_id), 256),
        DynSolValue::Bool(data.is_bid),
    ])
    .abi_encode_params()
}

#[test]
fn trade_data_is_canonical_seven_word_abi_encoding() {
    for data in [
        trade("310", "1", "0.01", "0", true),
        trade(
            "0.000000000001",
            "123456.789012345678",
            "0",
            OPTION_SUB_ID,
            false,
        ),
        trade("123456789012.5", "0.001", "1000", "0", false),
    ] {
        let encoded = data.encode().unwrap();
        assert_eq!(encoded.len(), 224);
        assert_eq!(hex(&encoded), hex(&oracle_trade_encoding(&data)));
    }
}

#[test]
fn trade_data_refuses_unsignable_orders() {
    assert!(trade("310", "0", "0.01", "0", true).encode().is_err());
    assert!(trade("0", "1", "0.01", "0", true).encode().is_err());
}

fn oracle_typed_data(action: &Action<'_>, network: Network) -> TypedData {
    let checksum = |bytes: [u8; 20]| Address::from(bytes).to_checksum(None);
    serde_json::from_value(serde_json::json!({
        "types": {
            "EIP712Domain": [
                {"name": "name", "type": "string"},
                {"name": "version", "type": "string"},
                {"name": "chainId", "type": "uint256"},
                {"name": "verifyingContract", "type": "address"}
            ],
            "Action": [
                {"name": "subaccountId", "type": "uint256"},
                {"name": "nonce", "type": "uint256"},
                {"name": "module", "type": "address"},
                {"name": "data", "type": "bytes"},
                {"name": "expiry", "type": "uint256"},
                {"name": "owner", "type": "address"},
                {"name": "signer", "type": "address"}
            ]
        },
        "primaryType": "Action",
        "domain": {
            "name": "Matching",
            "version": "1.0",
            "chainId": network.chain_id(),
            "verifyingContract": checksum(MATCHING)
        },
        "message": {
            "subaccountId": action.subaccount_id.to_string(),
            "nonce": action.nonce.to_string(),
            "module": checksum(action.module),
            "data": format!("0x{}", hex(action.data)),
            "expiry": action.expiry.to_string(),
            "owner": checksum(action.owner),
            "signer": checksum(action.signer)
        }
    }))
    .unwrap()
}

#[test]
fn action_digest_and_signature_match_eip712_oracle() {
    let session = PrivateKeySigner::from_slice(&[0x11; 32]).unwrap();
    let owner = PrivateKeySigner::from_slice(&[0x22; 32]).unwrap();
    for (network, data, signer) in [
        (
            Network::Mainnet,
            trade("310", "1", "0.01", "0", true),
            &session,
        ),
        (
            Network::Testnet,
            trade("2500.5", "0.25", "3.75", "0", false),
            &session,
        ),
        (
            Network::Mainnet,
            trade("1", "1", "0.5", OPTION_SUB_ID, true),
            &owner,
        ),
    ] {
        let encoded = data.encode().unwrap();
        let action = Action {
            subaccount_id: 9,
            nonce: 1_720_512_000_000_123_456,
            module: TRADE_MODULE,
            data: &encoded,
            expiry: 1_720_512_300,
            owner: owner.address().into(),
            signer: signer.address().into(),
        };
        let typed = oracle_typed_data(&action, network);
        let digest = action.digest(network);
        assert_eq!(
            digest,
            <[u8; 32]>::from(typed.eip712_signing_hash().unwrap())
        );

        let private_key = if std::ptr::eq(signer, &session) {
            key("11")
        } else {
            key("22")
        };
        let signature = sign_digest(&digest, &private_key).unwrap();
        assert_eq!(
            signature,
            signer
                .sign_dynamic_typed_data_sync(&typed)
                .unwrap()
                .to_string()
        );
        assert_eq!(signature.len(), 132);
        assert!(matches!(&signature[130..], "1b" | "1c"), "EVM v is 27/28");
    }
}

#[test]
fn action_digest_binds_every_envelope_field() {
    let encoded = trade("310", "1", "0.01", "0", true).encode().unwrap();
    let base = Action {
        subaccount_id: 9,
        nonce: 1_720_512_000_000_123_456,
        module: TRADE_MODULE,
        data: &encoded,
        expiry: 1_720_512_300,
        owner: [0x22; 20],
        signer: [0x11; 20],
    };
    let digest = base.digest(Network::Mainnet);
    let other_data = trade("310", "1", "0.01", "0", false).encode().unwrap();
    for changed in [
        Action {
            subaccount_id: 10,
            ..base
        },
        Action {
            nonce: base.nonce + 1,
            ..base
        },
        Action {
            module: MATCHING,
            ..base
        },
        Action {
            data: &other_data,
            ..base
        },
        Action {
            expiry: base.expiry + 1,
            ..base
        },
        Action {
            owner: [0x23; 20],
            ..base
        },
        Action {
            signer: [0x12; 20],
            ..base
        },
    ] {
        assert_ne!(changed.digest(Network::Mainnet), digest);
    }
    assert_ne!(base.digest(Network::Testnet), digest);
}

#[test]
fn login_signature_is_eip191_over_decimal_millisecond_timestamp() {
    let signer = PrivateKeySigner::from_slice(&[0x11; 32]).unwrap();
    let signature = sign_digest(&login_digest(1_720_512_000_000), &key("11")).unwrap();
    assert_eq!(
        signature,
        signer
            .sign_message_sync(b"1720512000000")
            .unwrap()
            .to_string()
    );
}

#[test]
fn e18_accepts_twelve_decimal_values_and_formats_the_signed_word() {
    for (input, raw, wire) in [
        ("310", 310_000_000_000_000_000_000u128, "310"),
        ("0.01", 10_000_000_000_000_000, "0.01"),
        ("0.0100", 10_000_000_000_000_000, "0.01"),
        ("1e-7", 100_000_000_000, "0.0000001"),
        ("2.5E3", 2_500_000_000_000_000_000_000, "2500"),
        ("0.000000000001", 1_000_000, "0.000000000001"),
        ("1.500000000000000000000", 1_500_000_000_000_000_000, "1.5"),
        ("0", 0, "0"),
        ("000.000", 0, "0"),
        (".5", 500_000_000_000_000_000, "0.5"),
        ("7.", 7_000_000_000_000_000_000, "7"),
    ] {
        let value = E18::parse(input).unwrap_or_else(|error| panic!("{input}: {error}"));
        assert_eq!(value.raw(), raw, "{input}");
        assert_eq!(value.wire(), wire, "{input}");
        assert_eq!(
            E18::parse(&value.wire()).unwrap(),
            value,
            "{input} round trip"
        );
    }
}

#[test]
fn e18_refuses_values_derive_cannot_verify() {
    for input in [
        "",
        ".",
        "-1",
        "+1",
        "1,5",
        "0x10",
        "abc",
        "1e",
        "1..2",
        "NaN",
        "inf",
        "0.0000000000001",
        "1e-13",
        "1000000000000000000000",
        "340282366920938463464",
    ] {
        assert!(E18::parse(input).is_err(), "{input} must refuse");
    }
}

#[test]
fn uint256_and_address_parsing_is_strict() {
    let sub_id = parse_uint256(OPTION_SUB_ID).unwrap();
    assert_eq!(U256::from_be_bytes(sub_id).to_string(), OPTION_SUB_ID);
    assert_eq!(parse_uint256("0").unwrap(), [0; 32]);
    for bad in ["", "-1", "0x10", "1.5", &"9".repeat(80)] {
        assert!(parse_uint256(bad).is_err(), "{bad}");
    }
    let checksummed = Address::from(address(ETH_PERP_ASSET)).to_checksum(None);
    assert_eq!(
        parse_address(&checksummed).unwrap(),
        address(ETH_PERP_ASSET)
    );
    assert_eq!(
        parse_address(&ETH_PERP_ASSET.to_ascii_uppercase().replacen("0X", "0x", 1)).unwrap(),
        address(ETH_PERP_ASSET)
    );
    // Flip the case of the first letter so the EIP-55 checksum no longer holds.
    let letter = checksummed[2..]
        .find(|c: char| c.is_ascii_alphabetic())
        .unwrap()
        + 2;
    let mut bad_checksum = checksummed.clone().into_bytes();
    bad_checksum[letter] ^= 0x20;
    let bad_checksum = String::from_utf8(bad_checksum).unwrap();
    for bad in [
        "",
        &ETH_PERP_ASSET[2..],
        &ETH_PERP_ASSET[..41],
        &bad_checksum,
        "XE7338O073KYGTWWZN0F2WZ0R8PX5ZPPZS",
    ] {
        assert!(parse_address(bad).is_err(), "{bad}");
    }
}

#[test]
fn signing_refuses_malformed_keys() {
    let digest = login_digest(1);
    assert!(sign_digest(&digest, "").is_err());
    assert!(sign_digest(&digest, "0x1234").is_err());
}
