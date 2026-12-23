use std::sync::{Arc, Mutex};

use base64::Engine as _;
use safe_cex_engine::signing::{
    Algorithm, Capability, Encoding, KeyRef, Operation, PayloadPart, SignError, SignReceipt,
    SignRequest,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;

use super::*;

mod apexomni;
mod asterdex;
mod coinbase;
mod derive;
mod grvt;
mod kraken;
mod silent_browser;

type Answer = Box<dyn Fn(&Value) -> Value + Send + Sync>;

/// A device on the other end of the link: answers every sign-req with `answer`.
fn device(answer: Answer) -> (Arc<SignerLink>, Arc<Mutex<Vec<Value>>>) {
    let (sender, mut frames) = mpsc::unbounded_channel::<String>();
    let link = SignerLink::new(1, Arc::new(move |frame| sender.send(frame).is_ok()));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (weak, record) = (Arc::downgrade(&link), seen.clone());
    tokio::spawn(async move {
        while let Some(frame) = frames.recv().await {
            assert!(frame.starts_with(r#"{"t":"sign-req","d":"#), "{frame}");
            let request = serde_json::from_str::<Value>(&frame).unwrap()["d"].clone();
            record.lock().unwrap().push(request.clone());
            let mut response = answer(&request);
            response["id"] = request["id"].clone();
            if let Some(link) = weak.upgrade() {
                link.resolve(1, response);
            }
        }
    });
    (link, seen)
}

fn account(link: Arc<SignerLink>, venue: &str, options: Value) -> (RemoteAccount, Value) {
    let account = remote_account(link, venue, Some("main".into()), &options.to_string()).unwrap();
    let options: Value = serde_json::from_str(&account.options_json).unwrap();
    (account, options)
}

fn refs(options: &Value) -> (KeyRef, KeyRef, Option<KeyRef>) {
    let primary = &options["signing"]["primary"];
    let get = |field: &str| primary[field].as_str().map(|text| KeyRef(text.into()));
    (
        get("credential").unwrap(),
        get("signing").unwrap(),
        get("passphrase"),
    )
}

fn bytes(text: &str) -> PayloadPart {
    PayloadPart::Bytes {
        bytes: text.as_bytes().to_vec(),
    }
}

fn request(operations: Vec<Operation>, receipt: SignReceipt) -> SignRequest {
    SignRequest {
        receipt,
        operations,
        context: Default::default(),
    }
}

const MAC: [u8; 32] = [7; 32];

#[tokio::test]
async fn okx_login_sends_the_seconds_stamp_and_presents_the_passphrase() {
    let (link, seen) = device(Box::new(
        |_| json!({ "wsAuthSignature": base64::engine::general_purpose::STANDARD.encode(MAC) }),
    ));
    let (account, options) = account(
        link,
        "okx",
        json!({ "key": "pub", "secret": "", "passphrase": "pp", "testnet": false }),
    );
    assert!(
        options.get("key").is_none()
            && options.get("passphrase").is_none()
            && options.get("secret").is_none()
    );
    assert_eq!(options["remoteSigning"], true);
    assert_eq!(
        options["publicMode"],
        json!({ "requested": null, "remoteSigner": true, "payloadSigner": false, "apiKeyIndexPresent": false })
    );
    let (credential, signing, passphrase) = refs(&options);
    let passphrase = passphrase.unwrap();
    let work = request(
        vec![
            Operation::Present { key: credential },
            Operation::Sign {
                algorithm: Algorithm::HmacSha256,
                key: signing.clone(),
                payload: vec![
                    bytes("1700000000"),
                    bytes("GET"),
                    bytes("/users/self/verify"),
                ],
            },
            Operation::Present { key: passphrase },
        ],
        SignReceipt {
            stamp_ms: Some(1_700_000_000_000.),
            ..Default::default()
        },
    );
    let result = account.provider.sign(work).await.unwrap();
    assert_eq!(
        result.values,
        vec![b"pub".to_vec(), MAC.to_vec(), b"pp".to_vec()]
    );
    let sent = seen.lock().unwrap()[0].clone();
    assert_eq!(sent["type"], "ws-auth");
    assert_eq!(sent["exchangeName"], "okx");
    assert_eq!(sent["accountName"], "main");
    assert_eq!(
        sent["wsAuth"],
        json!({ "toSign": "1700000000GET/users/self/verify", "outputFormat": "base64", "extraData": { "timestamp": 1_700_000_000u64 } })
    );
    assert_eq!(
        account.provider.can_sign(&signing, Algorithm::HmacSha256),
        Capability::Supported
    );
    assert_eq!(
        account
            .provider
            .can_sign(&signing, Algorithm::Secp256k1Digest),
        Capability::Unsupported
    );
}

#[tokio::test]
async fn an_http_capture_has_no_metadata_and_a_mismatched_stamp_refuses() {
    let (link, seen) = device(Box::new(
        |_| json!({ "wsAuthSignature": base64::engine::general_purpose::STANDARD.encode(MAC) }),
    ));
    let (account, options) = account(link, "bitget", json!({ "key": "pub", "passphrase": "pp" }));
    let (_, signing, _) = refs(&options);
    let sign = |payload| Operation::Sign {
        algorithm: Algorithm::HmacSha256,
        key: signing.clone(),
        payload,
    };
    let http = request(
        vec![sign(vec![bytes("1700000000123POST/api/v2/order{}")])],
        SignReceipt {
            stamp_ms: Some(1_700_000_000_123.),
            ..Default::default()
        },
    );
    account.provider.sign(http).await.unwrap();
    assert_eq!(
        seen.lock().unwrap()[0]["wsAuth"],
        json!({ "toSign": "1700000000123POST/api/v2/order{}", "outputFormat": "base64" })
    );
    let wrong = request(
        vec![sign(vec![
            bytes("1700000001"),
            bytes("GET"),
            bytes("/user/verify"),
        ])],
        SignReceipt {
            stamp_ms: Some(1_700_000_000_000.),
            ..Default::default()
        },
    );
    assert_eq!(
        account.provider.sign(wrong).await.map(|_| ()),
        Err(SignError::Refused)
    );
}

#[tokio::test]
async fn blofin_answers_in_hex_base64_and_a_passphrase_alone_refuses() {
    let hex: String = MAC.iter().map(|byte| format!("{byte:02x}")).collect();
    let (link, _) = device(Box::new(
        move |_| json!({ "wsAuthSignature": base64::engine::general_purpose::STANDARD.encode(&hex) }),
    ));
    let (account, options) = account(link, "blofin", json!({ "key": "pub", "passphrase": "pp" }));
    let (_, signing, passphrase) = refs(&options);
    let sign = Operation::Sign {
        algorithm: Algorithm::HmacSha256,
        key: signing,
        payload: vec![bytes("x")],
    };
    assert_eq!(
        account
            .provider
            .sign(request(vec![sign], Default::default()))
            .await
            .unwrap()
            .values,
        vec![MAC.to_vec()]
    );
    let alone = request(
        vec![Operation::Present {
            key: passphrase.unwrap(),
        }],
        Default::default(),
    );
    assert_eq!(
        account.provider.sign(alone).await.map(|_| ()),
        Err(SignError::Refused)
    );
}

fn binance_spot_login(credential: KeyRef, signing: KeyRef) -> SignRequest {
    request(
        vec![Operation::Sign {
            algorithm: Algorithm::HmacSha256,
            key: signing,
            payload: vec![
                bytes("apiKey="),
                PayloadPart::Credential { key: credential },
                bytes("&recvWindow=5000&timestamp=1700000000000"),
            ],
        }],
        SignReceipt {
            stamp_ms: Some(1_700_000_000_000.),
            ..Default::default()
        },
    )
}

#[tokio::test]
async fn binance_spot_user_data_carries_its_metadata() {
    let (link, seen) = device(Box::new(|_| json!({ "wsAuthSignature": "07".repeat(32) })));
    let (account, options) = account(link, "binancespot", json!({ "key": "AK" }));
    let (credential, signing, _) = refs(&options);
    let work = binance_spot_login(credential, signing);
    account.provider.sign(work).await.unwrap();
    let sent = seen.lock().unwrap()[0].clone();
    assert_eq!(sent["exchangeName"], "binancespot");
    assert_eq!(
        sent["wsAuth"]["extraData"],
        json!({ "apiKey": "AK", "recvWindow": 5000, "timestamp": 1_700_000_000_000u64 })
    );
}

/// One browser socket carries every account's requests, and a reply names only its id.
#[tokio::test]
async fn two_binance_spot_logins_on_one_socket_each_get_their_own_signature() {
    let (sender, mut frames) = mpsc::unbounded_channel::<String>();
    let mut links = Vec::new();
    let mut logins = Vec::new();
    for key in ["AK", "BK"] {
        let sender = sender.clone();
        let link = SignerLink::new(1, Arc::new(move |frame| sender.send(frame).is_ok()));
        let (account, options) = account(link.clone(), "binancespot", json!({ "key": key }));
        let (credential, signing, _) = refs(&options);
        links.push(link);
        logins.push(tokio::spawn(async move {
            let work = binance_spot_login(credential, signing);
            account.provider.sign(work).await
        }));
    }
    let mut asked = Vec::new();
    for _ in 0..2 {
        let frame = frames.recv().await.unwrap();
        asked.push(serde_json::from_str::<Value>(&frame).unwrap()["d"].clone());
    }
    assert_ne!(asked[0]["id"], asked[1]["id"]);
    // Answer in reverse, trying each link in turn as the session does.
    asked.sort_by_key(|request| request["wsAuth"]["extraData"]["apiKey"] == "AK");
    for request in &asked {
        let byte = if request["wsAuth"]["extraData"]["apiKey"] == "AK" {
            "0a"
        } else {
            "0b"
        };
        let reply = json!({ "id": request["id"], "wsAuthSignature": byte.repeat(32) });
        assert!(links.iter().any(|link| link.resolve(1, reply.clone())));
    }
    for (login, byte) in logins.into_iter().zip([0x0a, 0x0b]) {
        assert_eq!(login.await.unwrap().unwrap().values, vec![vec![byte; 32]]);
    }
}

#[tokio::test]
async fn bybit_ws_auth_carries_the_expiry_and_answers_are_bounded() {
    let (link, seen) = device(Box::new(|request| {
        // An uppercase or short answer is refused, never coerced.
        if request["wsAuth"]["toSign"] == "GET/realtime1" {
            json!({ "wsAuthSignature": "07" })
        } else {
            json!({ "wsAuthSignature": "07".repeat(32) })
        }
    }));
    let (account, options) = account(link, "bybit", json!({ "key": "AK" }));
    let (_, signing, _) = refs(&options);
    let sign = |text: &str| {
        request(
            vec![Operation::Sign {
                algorithm: Algorithm::HmacSha256,
                key: signing.clone(),
                payload: vec![bytes(text)],
            }],
            SignReceipt {
                expiry_ms: Some(1_700_000_000_000.),
                ..Default::default()
            },
        )
    };
    account
        .provider
        .sign(sign("GET/realtime1700000000000"))
        .await
        .unwrap();
    assert_eq!(
        seen.lock().unwrap()[0]["wsAuth"]["extraData"],
        json!({ "expires": 1_700_000_000_000u64 })
    );
    assert_eq!(seen.lock().unwrap()[0]["exchangeName"], "bybit");
    assert_eq!(
        account
            .provider
            .sign(sign("GET/realtime1"))
            .await
            .map(|_| ()),
        Err(SignError::Refused)
    );
}

#[tokio::test]
async fn bitunix_double_sha256_sends_the_inner_preimage_and_presents_the_key() {
    let (link, seen) = device(Box::new(|_| json!({ "wsAuthSignature": "07".repeat(32) })));
    let (account, options) = account(link, "bitunix", json!({ "key": "  AK  " }));
    let (credential, signing, _) = refs(&options);
    let work = request(
        vec![
            Operation::Sha256 {
                payload: vec![
                    bytes("nonce1"),
                    PayloadPart::Credential {
                        key: credential.clone(),
                    },
                    bytes("body"),
                ],
            },
            Operation::Sign {
                algorithm: Algorithm::Sha256SecretSuffix,
                key: signing,
                payload: vec![PayloadPart::Result {
                    index: 0,
                    encoding: Encoding::Hex,
                }],
            },
            Operation::Present { key: credential },
        ],
        Default::default(),
    );
    let result = account.provider.sign(work).await.unwrap();
    assert_eq!(
        result.values,
        vec![
            Sha256::digest(b"nonce1AKbody").to_vec(),
            MAC.to_vec(),
            b"AK".to_vec()
        ]
    );
    assert_eq!(
        seen.lock().unwrap()[0]["wsAuth"],
        json!({ "toSign": "nonce1AKbody", "outputFormat": "bitunix-double-sha256" })
    );
}

fn poll_setup(
    setup: &mut Box<dyn safe_cex_engine::signing::OwnedSetupExecution>,
) -> impl std::future::Future<Output = Result<safe_cex_engine::signing::SignResult, SignError>> + '_
{
    std::future::poll_fn(move |cx| setup.poll_result(cx))
}

#[tokio::test]
async fn hyperliquid_binds_the_agent_then_signs_statements_only() {
    let address = format!("0x{}", "ab".repeat(20));
    let signature = format!("0x{}1b", "cd".repeat(64));
    let (answer_address, answer_signature) = (address.clone(), signature.clone());
    let (link, seen) = device(Box::new(
        move |request| match request["wsAuth"]["outputFormat"].as_str().unwrap() {
            "hyperliquid-address" => json!({ "wsAuthSignature": answer_address }),
            _ => json!({ "wsAuthSignature": answer_signature }),
        },
    ));
    let (account, options) = account(
        link,
        "hyperliquid",
        json!({ "key": "0xACCOUNT", "vault": "0xV" }),
    );
    assert_eq!(options["vault"], "0xV");
    let (_, signing, _) = refs(&options);
    assert_eq!(
        account.provider.owned_public_address_capability(),
        Capability::Supported
    );
    let statement = r#"{"kind":"l1","action":{"type":"cancel"},"nonce":1,"isMainnet":true}"#;
    let l1 = || {
        request(
            vec![
                Operation::Sha256 {
                    payload: vec![bytes(statement)],
                },
                Operation::PublicAddress {
                    key: signing.clone(),
                },
                Operation::Sign {
                    algorithm: Algorithm::Secp256k1Digest,
                    key: signing.clone(),
                    payload: vec![PayloadPart::Bytes { bytes: vec![1; 32] }],
                },
            ],
            Default::default(),
        )
    };
    // Nothing is signed before the agent address is bound.
    assert_eq!(
        account.provider.sign(l1()).await.map(|_| ()),
        Err(SignError::Refused)
    );
    let mut setup = account
        .provider
        .create_public_address_setup(request(
            vec![Operation::PublicAddress {
                key: signing.clone(),
            }],
            Default::default(),
        ))
        .unwrap();
    assert!(
        setup
            .poll_joined(&mut std::task::Context::from_waker(std::task::Waker::noop()))
            .is_pending()
    );
    setup.start().unwrap();
    assert_eq!(
        poll_setup(&mut setup).await.unwrap().values,
        vec![vec![0xab; 20]]
    );
    assert!(
        setup
            .poll_joined(&mut std::task::Context::from_waker(std::task::Waker::noop()))
            .is_ready()
    );
    let result = account.provider.sign(l1()).await.unwrap();
    let mut expected = vec![0xcd; 64];
    expected.push(0x1b);
    assert_eq!(
        result.values,
        vec![Sha256::digest(statement).to_vec(), vec![0xab; 20], expected]
    );
    let sent = seen.lock().unwrap().clone();
    assert_eq!(
        sent[0]["wsAuth"],
        json!({ "toSign": "0xACCOUNT", "outputFormat": "hyperliquid-address" })
    );
    assert_eq!(
        sent[1]["wsAuth"],
        json!({ "toSign": statement, "outputFormat": "hyperliquid-l1" })
    );
    // A bare digest is never sent.
    let bare = request(
        vec![Operation::Sign {
            algorithm: Algorithm::Secp256k1Digest,
            key: signing,
            payload: vec![PayloadPart::Bytes { bytes: vec![1; 32] }],
        }],
        Default::default(),
    );
    assert_eq!(
        account.provider.sign(bare).await.map(|_| ()),
        Err(SignError::Refused)
    );
}

#[tokio::test]
async fn lighter_splits_the_concatenated_signatures() {
    let (link, seen) = device(Box::new(
        |_| json!({ "wsAuthSignature": format!("0x{}{}", "11".repeat(80), "22".repeat(80)) }),
    ));
    let (account, options) = account(link, "lighter", json!({ "key": "0xL1", "apiKeyIndex": 3 }));
    assert_eq!(options["publicMode"]["apiKeyIndexPresent"], true);
    assert_eq!(options["apiKeyIndex"], 3);
    let (_, signing, _) = refs(&options);
    let sign = Operation::Sign {
        algorithm: Algorithm::SchnorrDigest,
        key: signing,
        payload: vec![PayloadPart::Bytes { bytes: vec![0; 40] }],
    };
    let work = request(
        vec![
            Operation::Sha256 {
                payload: vec![bytes("{\"tx\":1}")],
            },
            sign.clone(),
            sign,
        ],
        Default::default(),
    );
    let result = account.provider.sign(work).await.unwrap();
    assert_eq!(
        result.values,
        vec![
            Sha256::digest(b"{\"tx\":1}").to_vec(),
            vec![0x11; 80],
            vec![0x22; 80]
        ]
    );
    assert_eq!(
        seen.lock().unwrap()[0]["wsAuth"]["outputFormat"],
        "lighter-tx"
    );
}

#[tokio::test]
async fn paradex_binds_the_stark_key_then_signs_descriptors() {
    let (link, seen) = device(Box::new(|request| match request["wsAuth"]["outputFormat"]
        .as_str()
        .unwrap()
    {
        "paradex-public" => json!({ "wsAuthSignature": format!("0x{}", "0a".repeat(32)) }),
        _ => json!({ "wsAuthSignature": format!("0x{}", "0b".repeat(64)) }),
    }));
    let (account, options) = account(link, "paradex", json!({ "key": "0xPARADEX" }));
    let (_, signing, _) = refs(&options);
    let mut setup = account
        .provider
        .create_public_address_setup(request(
            vec![Operation::PublicKey {
                algorithm: Algorithm::StarkDigest,
                key: signing.clone(),
            }],
            Default::default(),
        ))
        .unwrap();
    setup.start().unwrap();
    assert_eq!(
        poll_setup(&mut setup).await.unwrap().values,
        vec![vec![0x0a; 32]]
    );
    let sign = Operation::Sign {
        algorithm: Algorithm::StarkDigest,
        key: signing,
        payload: vec![PayloadPart::Bytes { bytes: vec![0; 32] }],
    };
    let work = request(
        vec![
            Operation::Sha256 {
                payload: vec![bytes("paradex/1 d")],
            },
            sign,
        ],
        Default::default(),
    );
    assert_eq!(
        account.provider.sign(work).await.unwrap().values[1],
        vec![0x0b; 64]
    );
    let sent = seen.lock().unwrap().clone();
    assert_eq!(
        sent[0]["wsAuth"],
        json!({ "toSign": "0xPARADEX", "outputFormat": "paradex-public" })
    );
    assert_eq!(
        sent[1]["wsAuth"],
        json!({ "toSign": "paradex/1 d", "outputFormat": "paradex-stark" })
    );
}

#[tokio::test]
async fn setup_refuses_secrets_secondaries_missing_passphrases_and_undeclared_venues() {
    let link = SignerLink::new(1, Arc::new(|_| true));
    let build = |venue: &str, options: Value| {
        remote_account(link.clone(), venue, None, &options.to_string()).map(|_| ())
    };
    assert!(
        build(
            "okx",
            json!({ "key": "k", "secret": "s", "passphrase": "p" })
        )
        .is_err()
    );
    assert!(build("okx", json!({ "key": "k" })).is_err());
    assert!(build("okx", json!({ "key": "k", "publicDataOnly": true })).is_ok());
    assert!(build("bybit", json!({ "key": "k", "secondary_key": "r" })).is_err());
    assert!(build("bybit", json!({})).is_err());
    assert_eq!(
        build("kraken", json!({ "key": "k", "secret": "s" })),
        Err(SetupError("A remote-signed account holds no secret"))
    );
    assert_eq!(
        build("kraken", json!({ "key": "k", "secondary_key": "r" })),
        Err(SetupError("Secondary remote signing is not supported"))
    );
    assert_eq!(
        build("kraken", json!({})),
        Err(SetupError("A remote-signed account needs its public key"))
    );
    assert!(policy::policy("krakenspot").is_none());
    assert_eq!(
        build("krakenspot", json!({ "key": "k" })),
        Err(SetupError("Remote signing is not supported for this venue"))
    );
}

#[tokio::test]
async fn kraken_setup_accepts_a_public_key_without_a_local_secret() {
    // Legacy Kraken accepts key + RemoteSigner: kraken.api.ts:88 and
    // kraken.ws-private.ts:64-68 under src/__tests__/reference/kraken.
    let link = SignerLink::new(
        1,
        Arc::new(|_| panic!("setup and credential presentation must stay local")),
    );
    for input in [
        json!({ "key": "fixture-key" }),
        json!({ "key": "fixture-key", "secret": "" }),
    ] {
        let (account, options) = account(link.clone(), "kraken", input);
        assert_eq!(options["remoteSigning"], true);
        assert_eq!(options["payloadSigner"], false);
        assert_eq!(options["publicDataOnly"], false);
        assert_eq!(
            options["publicMode"],
            json!({ "requested": null, "remoteSigner": true, "payloadSigner": false, "apiKeyIndexPresent": false })
        );
        for field in CREDENTIAL_FIELDS {
            assert!(options.get(field).is_none(), "{field} must be stripped");
        }
        let (credential, signing, passphrase) = refs(&options);
        assert_ne!(credential, signing);
        assert_ne!(credential.0, "fixture-key");
        assert_ne!(signing.0, "fixture-key");
        assert_eq!(passphrase, None);
        assert_eq!(
            account
                .provider
                .sign(request(
                    vec![Operation::Present { key: credential }],
                    Default::default(),
                ))
                .await
                .unwrap()
                .values,
            vec![b"fixture-key".to_vec()]
        );
        assert_eq!(
            account
                .provider
                .sign(request(
                    vec![Operation::Present {
                        key: KeyRef("foreign".into()),
                    }],
                    Default::default(),
                ))
                .await
                .map(|_| ()),
            Err(SignError::Refused)
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_stalled_page_on_a_live_socket_never_trips_the_fatal_streak() {
    let link = SignerLink::new(1, Arc::new(|_| true));
    // A browser still sending frames on socket 1 that never answers a sign.
    let alive = Arc::downgrade(&link);
    tokio::spawn(async move {
        while let Some(link) = alive.upgrade() {
            link.heard(1);
            drop(link);
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    });
    let (account, options) = account(link.clone(), "bybit", json!({ "key": "k" }));
    let fired = Arc::new(Mutex::new(0));
    let count = fired.clone();
    account.on_fatal(move || *count.lock().unwrap() += 1);
    let (_, signing, _) = refs(&options);
    let work = || {
        request(
            vec![Operation::Sign {
                algorithm: Algorithm::HmacSha256,
                key: signing.clone(),
                payload: vec![bytes("x")],
            }],
            Default::default(),
        )
    };
    for _ in 0..MAX_CONSECUTIVE_FAILURES {
        assert_eq!(
            account.provider.sign(work()).await.map(|_| ()),
            Err(SignError::TimedOut)
        );
    }
    // Ten 15s timeouts span 150s, past the 30s floor: a stalled page thread
    // behind a worker that still answers echoes is slow, not a failed signer.
    assert_eq!(*fired.lock().unwrap(), 0);

    // Sent, then parked past its timeout with no browser: not a signer failure.
    let pending = tokio::spawn(account.provider.sign(work()));
    tokio::task::yield_now().await;
    link.suspend();
    assert_eq!(
        pending.await.unwrap().map(|_| ()),
        Err(SignError::Unavailable)
    );
    assert_eq!(*fired.lock().unwrap(), 0);
    let pending = tokio::spawn(account.provider.sign(work()));
    tokio::task::yield_now().await;
    assert!(!link.is_available());
    link.attach(2, Arc::new(|_| false));
    assert_eq!(
        pending.await.unwrap().map(|_| ()),
        Err(SignError::Unavailable),
        "a socket that cannot take it aborts the wait"
    );
    assert!(link.is_available());
    assert_eq!(
        account.provider.sign(work()).await.map(|_| ()),
        Err(SignError::Unavailable)
    );
    link.mark_unavailable();
    link.attach(1, Arc::new(|_| true));
    assert!(!link.is_available());
}

#[tokio::test]
async fn an_error_answer_refuses_and_a_late_answer_is_ignored() {
    let (link, _) = device(Box::new(|_| json!({ "error": "no key" })));
    let (account, options) = account(link.clone(), "phemex", json!({ "key": "k" }));
    let (_, signing, _) = refs(&options);
    let work = request(
        vec![Operation::Sign {
            algorithm: Algorithm::HmacSha256,
            key: signing,
            payload: vec![bytes("x")],
        }],
        Default::default(),
    );
    assert_eq!(
        account.provider.sign(work).await.map(|_| ()),
        Err(SignError::Refused)
    );
    assert!(!link.resolve(1, json!({ "id": "unknown", "wsAuthSignature": "00" })));
}

#[tokio::test]
async fn echo_probes_alternate_sizes_and_match_by_id() {
    let frames = Arc::new(Mutex::new(Vec::<String>::new()));
    let record = frames.clone();
    let link = SignerLink::new(
        1,
        Arc::new(move |frame| {
            record.lock().unwrap().push(frame);
            true
        }),
    );
    assert!(link.send_echo());
    assert!(!link.send_echo(), "one outstanding echo");
    assert_eq!(
        frames.lock().unwrap()[0],
        r#"{"t":"echo","d":{"id":1,"pad":""}}"#
    );
    assert_eq!(link.echo_res(&json!({ "id": 9 })), None);
    assert_eq!(
        link.echo_res(&json!({ "id": 1 })).map(|(_, size)| size),
        Some(EchoSize::Small)
    );
    assert!(link.send_echo());
    assert_eq!(
        link.echo_res(&json!({ "id": 2 })).map(|(_, size)| size),
        Some(EchoSize::Large)
    );
}

#[tokio::test]
async fn only_the_sending_socket_answers_and_a_new_socket_takes_over_what_waits() {
    let frames = Arc::new(Mutex::new(Vec::<String>::new()));
    let record = frames.clone();
    let outbox: Outbox = Arc::new(move |frame| {
        record.lock().unwrap().push(frame);
        true
    });
    let link = SignerLink::new(1, outbox.clone());
    let (account, options) = account(link.clone(), "binancespot", json!({ "key": "AK" }));
    let (_, signing, _) = refs(&options);
    let work = || {
        request(
            vec![Operation::Sign {
                algorithm: Algorithm::HmacSha256,
                key: signing.clone(),
                payload: vec![bytes("x")],
            }],
            Default::default(),
        )
    };
    let answer = |id: &Value| json!({ "id": id, "wsAuthSignature": "07".repeat(32) });

    let pending = tokio::spawn(account.provider.sign(work()));
    while frames.lock().unwrap().is_empty() {
        tokio::task::yield_now().await;
    }
    let id = serde_json::from_str::<Value>(&frames.lock().unwrap()[0]).unwrap()["d"]["id"].clone();
    assert!(
        !link.resolve(2, answer(&id)),
        "another socket cannot answer"
    );
    assert!(link.resolve(1, answer(&id)));
    assert!(!link.resolve(1, answer(&id)), "one response per id");
    assert_eq!(pending.await.unwrap().unwrap().values, vec![MAC.to_vec()]);

    let pending = tokio::spawn(account.provider.sign(work()));
    while frames.lock().unwrap().len() < 2 {
        tokio::task::yield_now().await;
    }
    link.attach(2, outbox.clone());
    let resent = frames.lock().unwrap().clone();
    assert_eq!(resent.len(), 3, "re-sent over the new socket");
    assert_eq!(resent[2], resent[1]);
    let id = serde_json::from_str::<Value>(&resent[2]).unwrap()["d"]["id"].clone();
    assert!(
        !link.resolve(1, answer(&id)),
        "the old socket no longer answers"
    );
    assert!(link.resolve(2, answer(&id)));
    assert_eq!(pending.await.unwrap().unwrap().values, vec![MAC.to_vec()]);

    let pending = tokio::spawn(account.provider.sign(work()));
    while frames.lock().unwrap().len() < 4 {
        tokio::task::yield_now().await;
    }
    let id = serde_json::from_str::<Value>(&frames.lock().unwrap()[3]).unwrap()["d"]["id"].clone();
    assert!(link.resolve(
        2,
        json!({ "id": id, "wsAuthSignature": "0".repeat(MAX_RESPONSE_FIELD + 1) })
    ));
    assert_eq!(pending.await.unwrap().map(|_| ()), Err(SignError::Refused));
}

#[tokio::test]
async fn options_carrying_signing_material_under_any_name_refuse() {
    let link = SignerLink::new(1, Arc::new(|_| true));
    for field in [
        "apiSecret",
        "privateKey",
        "agent_key",
        "starkKey",
        "omniSeed",
        "mnemonic",
        "l2Key",
        "secondaryPassphrase",
    ] {
        for options in [
            json!({ "key": "k", field: "x" }),
            json!({ "key": "k", "nested": { field: "x" } }),
            json!({ "key": "k", "list": [[{ field: "x" }]] }),
        ] {
            let result = remote_account(link.clone(), "bybit", None, &options.to_string());
            assert!(result.is_err(), "{options}");
        }
    }
    // Ordinary public fields stay.
    let (_, options) = account(
        link,
        "bybit",
        json!({ "key": "k", "privateOnly": true, "privateWsHeaders": false, "auth": { "privateKey": "x", "userAddress": "0xU" } }),
    );
    assert_eq!(options["auth"], json!({ "userAddress": "0xU" }));
    assert_eq!(options["privateOnly"], true);
}

#[tokio::test(start_paused = true)]
async fn an_undecodable_answer_counts_toward_the_fatal_streak() {
    let (link, _) = device(Box::new(
        |_| json!({ "error": "", "wsAuthSignature": "nope" }),
    ));
    let (account, options) = account(link, "bybit", json!({ "key": "k" }));
    let fired = Arc::new(Mutex::new(0));
    let count = fired.clone();
    account.on_fatal(move || *count.lock().unwrap() += 1);
    let (_, signing, _) = refs(&options);
    for _ in 0..MAX_CONSECUTIVE_FAILURES {
        let work = request(
            vec![Operation::Sign {
                algorithm: Algorithm::HmacSha256,
                key: signing.clone(),
                payload: vec![bytes("x")],
            }],
            Default::default(),
        );
        assert_eq!(
            account.provider.sign(work).await.map(|_| ()),
            Err(SignError::Refused)
        );
        tokio::time::advance(std::time::Duration::from_secs(4)).await;
    }
    assert_eq!(*fired.lock().unwrap(), 1);
}

#[tokio::test]
async fn two_identical_binance_spot_logins_are_each_asked_for() {
    let (link, seen) = device(Box::new(|_| json!({ "wsAuthSignature": "07".repeat(32) })));
    let (account, options) = account(link, "binancespot", json!({ "key": "AK" }));
    let (credential, signing, _) = refs(&options);
    let work = || {
        request(
            vec![Operation::Sign {
                algorithm: Algorithm::HmacSha256,
                key: signing.clone(),
                payload: vec![
                    bytes("apiKey="),
                    PayloadPart::Credential {
                        key: credential.clone(),
                    },
                    bytes("&recvWindow=5000&timestamp=1700000000000"),
                ],
            }],
            SignReceipt {
                stamp_ms: Some(1_700_000_000_000.),
                ..Default::default()
            },
        )
    };
    let (a, b) = tokio::join!(account.provider.sign(work()), account.provider.sign(work()));
    assert!(a.is_ok() && b.is_ok());
    assert_eq!(seen.lock().unwrap().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_sign_during_a_parked_gap_waits_for_the_browser_within_the_timeout() {
    let link = SignerLink::new(1, Arc::new(|_| true));
    link.suspend();
    let waiting = {
        let link = link.clone();
        tokio::spawn(async move { link.round_trip("gap", &json!({ "id": "gap" })).await })
    };
    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    let sent = Arc::new(Mutex::new(Vec::<String>::new()));
    let record = sent.clone();
    link.attach(
        2,
        Arc::new(move |frame| {
            record.lock().unwrap().push(frame);
            true
        }),
    );
    tokio::task::yield_now().await;
    assert_eq!(
        sent.lock().unwrap().len(),
        1,
        "sent over the reattached socket"
    );
    assert!(link.resolve(2, json!({ "id": "gap", "wsAuthSignature": "00" })));
    assert_eq!(waiting.await.unwrap().unwrap()["wsAuthSignature"], "00");
}

#[tokio::test(start_paused = true)]
async fn a_sign_during_a_parked_gap_fails_after_the_timeout_and_sends_nothing() {
    let sent = Arc::new(Mutex::new(0));
    let count = sent.clone();
    let link = SignerLink::new(
        1,
        Arc::new(move |_| {
            *count.lock().unwrap() += 1;
            true
        }),
    );
    link.suspend();
    let started = tokio::time::Instant::now();
    assert_eq!(
        link.round_trip("gap", &json!({ "id": "gap" })).await,
        Err(crate::link::Failure::Suspended)
    );
    assert_eq!(started.elapsed(), SIGN_TIMEOUT);
    assert_eq!(*sent.lock().unwrap(), 0);
    // A browser back after the timeout signs new requests again.
    link.attach(2, Arc::new(|_| true));
    assert!(link.is_available());
}

/// The only holder is gone, its drop not yet seen: nothing else can sign, and
/// the failure is the text the chaser reports as an offline signer.
#[tokio::test(start_paused = true)]
async fn a_lone_silent_signer_fails_a_cancel_sign_until_the_browser_returns() {
    let link = SignerLink::new(1, Arc::new(|_| true));
    let (account, options) = account(link.clone(), "bybit", json!({ "key": "AK" }));
    let (credential, signing, _) = refs(&options);
    let work = || {
        request(
            vec![Operation::Sign {
                algorithm: Algorithm::HmacSha256,
                key: signing.clone(),
                payload: vec![
                    bytes("1700000000000"),
                    PayloadPart::Credential {
                        key: credential.clone(),
                    },
                    bytes("5000"),
                    bytes("{}"),
                ],
            }],
            SignReceipt {
                stamp_ms: Some(1_700_000_000_000.),
                ..Default::default()
            },
        )
    };
    let started = tokio::time::Instant::now();
    let error = account.provider.sign(work()).await.map(|_| ()).unwrap_err();
    assert_eq!(started.elapsed(), SIGN_TIMEOUT);
    assert_eq!(error.to_string(), "Signing provider is unavailable");

    // Parked after the drop: still nothing signs.
    link.suspend();
    let error = account.provider.sign(work()).await.map(|_| ()).unwrap_err();
    assert_eq!(error.to_string(), "Signing provider is unavailable");

    // The browser returns: only now does a signature exist.
    let (answers, mut asked) = mpsc::unbounded_channel::<String>();
    link.attach(2, Arc::new(move |frame| answers.send(frame).is_ok()));
    let signed = account.provider.sign(work());
    tokio::pin!(signed);
    let frame = tokio::select! {
        _ = &mut signed => panic!("signed with no browser answer"),
        frame = asked.recv() => frame.unwrap(),
    };
    let frame: Value = serde_json::from_str(&frame).unwrap();
    assert!(link.resolve(
        2,
        json!({ "id": frame["d"]["id"], "wsAuthSignature": "07".repeat(32) })
    ));
    assert!(signed.await.is_ok());
}

#[tokio::test(start_paused = true)]
async fn a_sign_waiting_out_a_gap_fails_at_once_when_the_session_ends() {
    let link = SignerLink::new(1, Arc::new(|_| true));
    link.suspend();
    let waiting = {
        let link = link.clone();
        tokio::spawn(async move { link.round_trip("gap", &json!({ "id": "gap" })).await })
    };
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    link.mark_unavailable();
    assert_eq!(
        waiting.await.unwrap(),
        Err(crate::link::Failure::Unavailable)
    );
}

#[tokio::test(start_paused = true)]
async fn a_sign_in_flight_when_the_socket_drops_is_re_sent_on_resume_and_answered() {
    let link = SignerLink::new(1, Arc::new(|_| true));
    let waiting = {
        let link = link.clone();
        tokio::spawn(async move { link.round_trip("blip", &json!({ "id": "blip" })).await })
    };
    tokio::task::yield_now().await;
    link.suspend();
    // An 8s blip, inside the 15s timeout.
    tokio::time::sleep(std::time::Duration::from_secs(8)).await;
    assert!(!waiting.is_finished(), "still waiting through the blip");
    let sent = Arc::new(Mutex::new(Vec::<String>::new()));
    let record = sent.clone();
    link.attach(
        2,
        Arc::new(move |frame| {
            record.lock().unwrap().push(frame);
            true
        }),
    );
    assert_eq!(
        sent.lock().unwrap().as_slice(),
        [r#"{"t":"sign-req","d":{"id":"blip"}}"#.to_owned()]
    );
    assert!(!link.resolve(1, json!({ "id": "blip", "wsAuthSignature": "00" })));
    assert!(link.resolve(2, json!({ "id": "blip", "wsAuthSignature": "01" })));
    assert_eq!(waiting.await.unwrap().unwrap()["wsAuthSignature"], "01");
}

#[tokio::test(start_paused = true)]
async fn a_sign_in_flight_when_the_session_ends_fails_at_once() {
    let link = SignerLink::new(1, Arc::new(|_| true));
    let waiting = {
        let link = link.clone();
        tokio::spawn(async move { link.round_trip("end", &json!({ "id": "end" })).await })
    };
    tokio::task::yield_now().await;
    link.suspend();
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    link.mark_unavailable();
    assert_eq!(waiting.await.unwrap(), Err(crate::link::Failure::Aborted));
}

#[tokio::test(start_paused = true)]
async fn a_timeout_on_a_socket_silent_since_the_send_is_a_suspension() {
    // An abrupt drop the server has not seen: no close, no frames, not parked.
    let link = SignerLink::new(1, Arc::new(|_| true));
    assert_eq!(
        link.round_trip("silent", &json!({ "id": "silent" })).await,
        Err(crate::link::Failure::Suspended)
    );
    let (account, options) = account(link.clone(), "bybit", json!({ "key": "k" }));
    let fired = Arc::new(Mutex::new(0));
    let count = fired.clone();
    account.on_fatal(move || *count.lock().unwrap() += 1);
    let (_, signing, _) = refs(&options);
    for _ in 0..MAX_CONSECUTIVE_FAILURES + 2 {
        let work = request(
            vec![Operation::Sign {
                algorithm: Algorithm::HmacSha256,
                key: signing.clone(),
                payload: vec![bytes("x")],
            }],
            Default::default(),
        );
        assert_eq!(
            account.provider.sign(work).await.map(|_| ()),
            Err(SignError::Unavailable)
        );
    }
    assert_eq!(
        *fired.lock().unwrap(),
        0,
        "a silent socket never trips the fatal streak"
    );
}

mod backpack;
mod kucoin;
mod orderly;

#[tokio::test]
async fn enabled_bybit_requests_carry_the_public_key_id_and_other_variants_keep_their_shape() {
    for venue in ["bybit", "bybitinverse"] {
        let (link, seen) = device(Box::new(|_| json!({"wsAuthSignature":"07".repeat(32)})));
        let (account, options) = account(link, venue, json!({"key":"AK"}));
        let (_, signing, _) = refs(&options);
        account
            .provider
            .sign(request(
                vec![Operation::Sign {
                    algorithm: Algorithm::HmacSha256,
                    key: signing,
                    payload: vec![bytes("GET/realtime1700000000000")],
                }],
                SignReceipt {
                    expiry_ms: Some(1_700_000_000_000.),
                    ..Default::default()
                },
            ))
            .await
            .unwrap();
        let sent = seen.lock().unwrap()[0].clone();
        if venue == "bybit" {
            assert_eq!(sent["keyId"], "AK");
        } else {
            assert!(sent.get("keyId").is_none());
        }
        assert_eq!(sent["accountName"], "main");
        assert_eq!(sent["wsAuth"]["toSign"], "GET/realtime1700000000000");
    }
}

#[tokio::test]
async fn canonical_identity_hint_is_additive_to_the_existing_signing_wire() {
    let mut wires = Vec::new();
    for hint in [None, Some("canonical-public-id".to_owned())] {
        let (link, seen) = device(Box::new(
            |_| json!({"wsAuthSignature":safe_cex_crypto::hex(&MAC)}),
        ));
        let options = json!({"key":"pub"}).to_string();
        let remote = match &hint {
            None => remote_account(link, "binance", Some("main".into()), &options),
            Some(_) => remote_account_with_key_id(
                link,
                "binance",
                Some("main".into()),
                &options,
                hint.clone(),
            ),
        }
        .unwrap();
        let options: Value = serde_json::from_str(&remote.options_json).unwrap();
        let (_, signing, _) = refs(&options);
        let result = remote
            .provider
            .sign(request(
                vec![Operation::Sign {
                    algorithm: Algorithm::HmacSha256,
                    key: signing,
                    payload: vec![bytes("synthetic-public-read")],
                }],
                Default::default(),
            ))
            .await
            .unwrap();
        assert_eq!(result.values, [MAC.to_vec()]);
        let mut wire = seen.lock().unwrap()[0].clone();
        assert_eq!(wire.get("keyId").and_then(Value::as_str), hint.as_deref());
        wire.as_object_mut().unwrap().remove("keyId");
        wire.as_object_mut().unwrap().remove("id");
        wires.push(wire);
    }
    assert_eq!(wires[0], wires[1]);
}
mod bindings;
