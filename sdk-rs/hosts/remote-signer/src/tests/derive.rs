use super::*;
use alloy_dyn_abi::{DynSolValue, TypedData};
use alloy_primitives::{Address, I256, U256, keccak256};
use safe_cex_crypto::signer::LocalSigner;
use safe_cex_engine::signing::{Identities, Identity, Provider, SignFuture, SignResult, Signer};
use safe_cex_venues::hosted_wallet;

const OWNER: &str = "0x2222222222222222222222222222222222222222";
const ADDRESS: &str = "0x19e7e376e7c213b7e7e7e46cc70a5dd086daff2a";
const STAMP: u64 = 1_720_512_000_000;

fn login() -> String {
    json!({"kind":"derive-login/1", "owner":OWNER, "timestamp":STAMP}).to_string()
}

fn order(testnet: bool) -> Value {
    json!({"kind":"derive-order/1", "owner":OWNER, "testnet":testnet,
        "subaccountId":9, "nonce":1_720_512_000_000_123_456u64,
        "expiry":1_720_512_300, "timestamp":STAMP,
        "asset":"0x4bb4c3cdc7562f08e9910a0c7d8bb7e108861eb4", "subId":"0",
        "limitPrice":"310", "amount":"1", "maxFee":"0.01", "isBid":true})
}

fn login_digest() -> Vec<u8> {
    // Independent EIP-191 encoding, including the decimal message length.
    keccak256(b"\x19Ethereum Signed Message:\n131720512000000").to_vec()
}

fn order_digest(testnet: bool) -> Vec<u8> {
    // Alloy encodes the seven ABI words and EIP-712 envelope, independently of
    // the venue's TradeData, Action and statement implementations.
    let data = DynSolValue::Tuple(vec![
        DynSolValue::Address(
            "0x4bb4c3cdc7562f08e9910a0c7d8bb7e108861eb4"
                .parse::<Address>()
                .unwrap(),
        ),
        DynSolValue::Uint(U256::ZERO, 256),
        DynSolValue::Int(
            I256::from_raw(U256::from(310_000_000_000_000_000_000u128)),
            256,
        ),
        DynSolValue::Int(
            I256::from_raw(U256::from(1_000_000_000_000_000_000u128)),
            256,
        ),
        DynSolValue::Uint(U256::from(10_000_000_000_000_000u128), 256),
        DynSolValue::Uint(U256::from(9), 256),
        DynSolValue::Bool(true),
    ])
    .abi_encode_params();
    let typed: TypedData = serde_json::from_value(json!({
        "types": {
            "EIP712Domain":[{"name":"name","type":"string"},{"name":"version","type":"string"},
                {"name":"chainId","type":"uint256"},{"name":"verifyingContract","type":"address"}],
            "Action":[{"name":"subaccountId","type":"uint256"},{"name":"nonce","type":"uint256"},
                {"name":"module","type":"address"},{"name":"data","type":"bytes"},
                {"name":"expiry","type":"uint256"},{"name":"owner","type":"address"},
                {"name":"signer","type":"address"}]
        },
        "primaryType":"Action", "domain":{"name":"Matching","version":"1.0",
            "chainId":if testnet {11_155_111} else {1},
            "verifyingContract":"0xeB8d770ec18DB98Db922E9D83260A585b9F0DeAD"},
        "message":{"subaccountId":"9","nonce":"1720512000000123456",
            "module":"0xB8D20c2B7a1Ad2EE33Bc50eF10876eD3035b5e7b",
            "data":format!("0x{}", safe_cex_crypto::hex(&data)), "expiry":"1720512300",
            "owner":OWNER,"signer":ADDRESS}
    }))
    .unwrap();
    typed.eip712_signing_hash().unwrap().to_vec()
}

struct Device {
    local: LocalSigner,
    seen: Arc<Mutex<Vec<SignRequest>>>,
}
impl Signer for Device {
    fn sign(&self, request: SignRequest) -> SignFuture {
        self.local.sign(request)
    }
    fn sign_ready(&self, request: &SignRequest) -> Option<Result<SignResult, SignError>> {
        self.seen.lock().unwrap().push(request.clone());
        Some(self.local.sign_now(request))
    }
}
fn device_signer() -> (Provider, Identities, Arc<Mutex<Vec<SignRequest>>>) {
    let signing = KeyRef("device/session".into());
    let mut local = LocalSigner::new();
    local
        .insert_declared(signing.clone(), vec![0x11; 32], Algorithm::Secp256k1Digest)
        .unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    (
        Arc::new(Device {
            local,
            seen: seen.clone(),
        }),
        Identities {
            primary: Some(Identity::new(KeyRef("device/owner".into()), Some(signing))),
            secondary: None,
        },
        seen,
    )
}
fn answer(
    provider: &Provider,
    ids: &Identities,
    text: &str,
    format: &str,
    testnet: bool,
    now: f64,
) -> Result<String, SignError> {
    hosted_wallet::sign(
        "derive",
        ids,
        &hosted_wallet::Account {
            key: Some(ADDRESS.into()),
            application_id: Some(OWNER.into()),
            testnet,
            ..Default::default()
        },
        provider,
        text,
        format,
        now,
    )
}
fn signed_digests(seen: &Arc<Mutex<Vec<SignRequest>>>) -> Vec<Vec<u8>> {
    seen.lock()
        .unwrap()
        .iter()
        .flat_map(|work| work.operations.iter())
        .filter_map(|op| {
            if let Operation::Sign {
                algorithm: Algorithm::Secp256k1Digest,
                payload,
                ..
            } = op
            {
                let [PayloadPart::Bytes { bytes }] = payload.as_slice() else {
                    panic!("nonliteral digest")
                };
                Some(bytes.clone())
            } else {
                None
            }
        })
        .collect()
}
fn work(key: &KeyRef, text: &str, digests: Vec<Vec<u8>>) -> SignRequest {
    let mut operations = vec![
        Operation::Sha256 {
            payload: vec![bytes(text)],
        },
        Operation::PublicAddress { key: key.clone() },
    ];
    operations.extend(digests.into_iter().map(|digest| Operation::Sign {
        algorithm: Algorithm::Secp256k1Digest,
        key: key.clone(),
        payload: vec![PayloadPart::Bytes { bytes: digest }],
    }));
    request(
        operations,
        SignReceipt {
            stamp_ms: Some(STAMP as f64),
            ..Default::default()
        },
    )
}

#[test]
fn derive_device_rebuilds_login_and_both_network_order_digests() {
    for testnet in [false, true] {
        for (text, format, expected) in [
            (login(), "derive-login", vec![login_digest()]),
            (
                order(testnet).to_string(),
                "derive-order",
                vec![order_digest(testnet), login_digest()],
            ),
        ] {
            let (provider, ids, seen) = device_signer();
            let output = answer(&provider, &ids, &text, format, testnet, STAMP as f64).unwrap();
            assert!(output.starts_with(ADDRESS));
            assert_eq!(output.len(), 2 + (20 + 65 * expected.len()) * 2);
            assert_eq!(signed_digests(&seen), expected);
            let raw = alloy_primitives::hex::decode(output.strip_prefix("0x").unwrap()).unwrap();
            for (signature, digest) in raw[20..].as_chunks::<65>().0.iter().zip(expected) {
                assert!(matches!(signature[64], 27 | 28));
                assert!(safe_cex_crypto::ethereum::signed_by(
                    &digest, signature, ADDRESS
                ));
            }
        }
    }
}

#[test]
fn derive_device_refuses_closed_schema_owner_clock_network_expiry_and_nonce_violations() {
    for (base, format) in [
        (login(), "derive-login"),
        (order(false).to_string(), "derive-order"),
    ] {
        let value: Value = serde_json::from_str(&base).unwrap();
        let mut invalid = vec![
            "{".into(),
            "[]".into(),
            "null".into(),
            format!("{base} trailing"),
            format!("{} ", " ".repeat(4096)),
            format!("{},\"owner\":\"{}\"}}", &base[..base.len() - 1], OWNER),
            format!("{},\"timestamp\":{} }}", &base[..base.len() - 1], STAMP),
        ];
        for (field, bad) in [
            ("unknown", json!(true)),
            ("digest", json!("00".repeat(32))),
            ("owner", json!(ADDRESS)),
            ("owner", json!("bad address")),
            ("kind", json!("derive-transfer/1")),
            ("timestamp", json!(STAMP - 60_001)),
            ("timestamp", json!(STAMP + 60_001)),
            ("timestamp", json!(-1)),
            ("timestamp", json!(1.5)),
            ("timestamp", json!("1720512000000")),
        ] {
            let mut v = value.clone();
            v[field] = bad;
            invalid.push(v.to_string());
        }
        for field in value.as_object().unwrap().keys() {
            let mut v = value.clone();
            v.as_object_mut().unwrap().remove(field);
            invalid.push(v.to_string());
            let mut v = value.clone();
            v[field] = Value::Null;
            invalid.push(v.to_string());
            invalid.push(format!(
                "{},{}:{} }}",
                &base[..base.len() - 1],
                serde_json::to_string(field).unwrap(),
                value[field]
            ));
        }
        if format == "derive-order" {
            for (field, bad) in [
                ("testnet", json!(true)),
                ("expiry", json!(STAMP / 1000)),
                ("expiry", json!(STAMP / 1000 + 120 * 86400 + 1)),
                ("nonce", json!((STAMP - 60_001) * 1_000_000)),
                ("nonce", json!((STAMP + 60_001) * 1_000_000)),
                ("asset", json!("0x00")),
                ("subId", json!("-1")),
                ("amount", json!("0")),
                ("limitPrice", json!("0")),
                ("maxFee", json!("-1")),
                ("amount", json!("0.0000000000001")),
                ("isBid", json!("true")),
            ] {
                let mut v = value.clone();
                v[field] = bad;
                invalid.push(v.to_string());
            }
        }
        for text in invalid {
            let (provider, ids, seen) = device_signer();
            assert_eq!(
                answer(&provider, &ids, &text, format, false, STAMP as f64),
                Err(SignError::InvalidRequest),
                "{format}: {text}"
            );
            assert!(
                signed_digests(&seen).is_empty(),
                "refused statement reached signing"
            );
        }
        for now in [f64::NAN, f64::INFINITY, -1.] {
            let (provider, ids, seen) = device_signer();
            assert_eq!(
                answer(&provider, &ids, &base, format, false, now),
                Err(SignError::InvalidRequest)
            );
            assert!(signed_digests(&seen).is_empty());
        }
    }
}

#[test]
fn derive_device_freshness_nonce_and_expiry_boundaries_are_inclusive() {
    for delta in [-60_000i64, 60_000] {
        let (provider, ids, _) = device_signer();
        assert!(
            answer(
                &provider,
                &ids,
                &login(),
                "derive-login",
                false,
                STAMP as f64 + delta as f64
            )
            .is_ok()
        );
        let mut value = order(false);
        value["nonce"] = json!((STAMP as i64 + delta) as u64 * 1_000_000);
        value["expiry"] = json!(STAMP / 1000 + 120 * 86400);
        assert!(
            answer(
                &provider,
                &ids,
                &value.to_string(),
                "derive-order",
                false,
                STAMP as f64 + delta as f64
            )
            .is_ok()
        );
    }
    let (provider, ids, seen) = device_signer();
    let mut expired = order(false);
    expired["expiry"] = json!(STAMP / 1000 + 1);
    assert_eq!(
        answer(
            &provider,
            &ids,
            &expired.to_string(),
            "derive-order",
            false,
            STAMP as f64 + 1000.
        ),
        Err(SignError::InvalidRequest)
    );
    assert!(signed_digests(&seen).is_empty());
}

#[tokio::test]
async fn derive_native_roundtrip_preserves_statement_receipt_and_signature_order() {
    for testnet in [false, true] {
        let (provider, ids, _) = device_signer();
        let (link, seen) = device(Box::new(move |request| {
            let auth = &request["wsAuth"];
            let signed = answer(
                &provider,
                &ids,
                auth["toSign"].as_str().unwrap(),
                auth["outputFormat"].as_str().unwrap(),
                testnet,
                STAMP as f64,
            )
            .unwrap();
            json!({"wsAuthSignature":signed})
        }));
        let (remote, options) = account(
            link,
            "derive",
            json!({"key":ADDRESS, "applicationId":OWNER, "testnet":testnet}),
        );
        assert_eq!(options["applicationId"], OWNER);
        let (_, key, _) = refs(&options);
        let setup = remote
            .provider
            .sign(request(
                vec![Operation::PublicAddress { key: key.clone() }],
                Default::default(),
            ))
            .await
            .unwrap();
        for (text, format, expected) in [
            (login(), "derive-login", vec![login_digest()]),
            (
                order(testnet).to_string(),
                "derive-order",
                vec![order_digest(testnet), login_digest()],
            ),
        ] {
            let work = work(&key, &text, expected.clone());
            let receipt = work.receipt;
            let result = remote.provider.sign(work).await.unwrap();
            assert_eq!(result.receipt, receipt);
            assert!(result.headers.is_empty());
            assert_eq!(result.values[0], Sha256::digest(text.as_bytes()).to_vec());
            assert_eq!(result.values[1], setup.values[0]);
            for (sig, digest) in result.values[2..].iter().zip(expected) {
                assert!(safe_cex_crypto::ethereum::signed_by(&digest, sig, ADDRESS));
            }
            let requests = seen.lock().unwrap();
            let sent = requests.last().unwrap();
            assert_eq!(sent["wsAuth"], json!({"toSign":text,"outputFormat":format}));
            assert_eq!(sent["exchangeName"], "derive");
            assert_eq!(sent["accountName"], "main");
            assert!(!sent.to_string().contains("delegated/"));
        }
    }
}

#[tokio::test]
async fn derive_native_refuses_wrong_keys_algorithms_shapes_and_malformed_replies() {
    let (link, seen) = device(Box::new(|_| panic!("invalid graph reached device")));
    let (remote, options) = account(
        link,
        "derive",
        json!({"key":ADDRESS, "applicationId":OWNER}),
    );
    let (credential, key, _) = refs(&options);
    let valid = work(&key, &login(), vec![login_digest()]);
    let mut invalid = vec![vec![], valid.operations[1..].to_vec()];
    for index in [1, 2] {
        for foreign in [credential.clone(), KeyRef("foreign".into())] {
            let mut ops = valid.operations.clone();
            match &mut ops[index] {
                Operation::PublicAddress { key } | Operation::Sign { key, .. } => *key = foreign,
                _ => unreachable!(),
            }
            invalid.push(ops);
        }
    }
    let mut ops = valid.operations.clone();
    ops.swap(0, 1);
    invalid.push(ops);
    let mut ops = valid.operations.clone();
    if let Operation::Sign { algorithm, .. } = &mut ops[2] {
        *algorithm = Algorithm::HmacSha256;
    }
    invalid.push(ops);
    for length in [0, 31, 33] {
        let mut ops = valid.operations.clone();
        if let Operation::Sign { payload, .. } = &mut ops[2] {
            *payload = vec![PayloadPart::Bytes {
                bytes: vec![0; length],
            }];
        }
        invalid.push(ops);
    }
    for ops in invalid {
        assert_eq!(
            remote
                .provider
                .sign(request(ops, valid.receipt))
                .await
                .map(|_| ()),
            Err(SignError::Refused)
        );
    }
    assert!(seen.lock().unwrap().is_empty());
    for reply in [
        json!({}),
        json!({"wsAuthSignature":false}),
        json!({"wsAuthSignature":"0x00"}),
        json!({"wsAuthSignature":format!("0x{}", "gg".repeat(85))}),
        json!({"error":"declined"}),
    ] {
        let (link, _) = device(Box::new(move |_| reply.clone()));
        let (remote, options) = account(
            link,
            "derive",
            json!({"key":ADDRESS, "applicationId":OWNER}),
        );
        let (_, key, _) = refs(&options);
        assert!(
            remote
                .provider
                .sign(work(&key, &login(), vec![login_digest()]))
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn derive_native_refuses_a_reply_from_a_different_session_address() {
    let (provider, ids, _) = device_signer();
    let (link, _) = device(Box::new(move |request| {
        let auth = &request["wsAuth"];
        let mut output = answer(
            &provider,
            &ids,
            auth["toSign"].as_str().unwrap(),
            auth["outputFormat"].as_str().unwrap(),
            false,
            STAMP as f64,
        )
        .unwrap();
        if auth["outputFormat"] != "derive-address" {
            output.replace_range(2..42, &"22".repeat(20));
        }
        json!({"wsAuthSignature":output})
    }));
    let (remote, options) = account(
        link,
        "derive",
        json!({"key":ADDRESS, "applicationId":OWNER}),
    );
    let (_, key, _) = refs(&options);
    remote
        .provider
        .sign(request(
            vec![Operation::PublicAddress { key: key.clone() }],
            Default::default(),
        ))
        .await
        .unwrap();
    for (text, digests) in [
        (login(), vec![login_digest()]),
        (
            order(false).to_string(),
            vec![order_digest(false), login_digest()],
        ),
    ] {
        assert_eq!(
            remote
                .provider
                .sign(work(&key, &text, digests))
                .await
                .map(|_| ()),
            Err(SignError::Refused)
        );
    }
}
