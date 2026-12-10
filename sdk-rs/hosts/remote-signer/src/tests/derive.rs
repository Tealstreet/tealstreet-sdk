//! A keyless origin's Derive signing, answered by the device's own `hosted_wallet`.
use super::*;
use safe_cex_venue_derive::sign::{login_digest, sign_digest};
use safe_cex_venue_derive::statement::{self, Order};
use safe_cex_venues::hosted_wallet::{self, Account};

const WALLET: &str = "0x1111111111111111111111111111111111111111";
// The public disposable signing-vector key; it controls no account.
const KEY: &str = "0xabababababababababababababababababababababababababababababababab";
const SESSION: &str = "0xe239cdc5fbe977a8a141b72194d3cf8c41bc5bc6";
const NOW: u64 = 1_796_221_963_877;

fn decode(text: &str) -> Vec<u8> {
    let text = text.trim_start_matches("0x");
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

/// The device holding the session key, signing for `owner` at its own clock.
fn session_device(owner: &'static str) -> (Arc<SignerLink>, Arc<Mutex<Vec<Value>>>) {
    device(Box::new(move |request| {
        let mut options: safe_cex_venues::EngineOptions =
            serde_json::from_value(json!({ "applicationId": owner, "secret": KEY })).unwrap();
        let (provider, identities) =
            safe_cex_venues::prepare_local_signer_for("derive", &mut options).unwrap();
        let account = Account {
            key: Some(SESSION.into()),
            application_id: Some(owner.into()),
            ..Account::default()
        };
        match hosted_wallet::sign(
            "derive",
            &identities,
            &account,
            &provider,
            request["wsAuth"]["toSign"].as_str().unwrap(),
            request["wsAuth"]["outputFormat"].as_str().unwrap(),
            NOW as f64,
        ) {
            Ok(signed) => json!({ "wsAuthSignature": signed }),
            Err(_) => json!({ "error": "refused" }),
        }
    }))
}

fn origin(link: Arc<SignerLink>) -> (RemoteAccount, KeyRef) {
    let (account, options) = account(
        link,
        "derive",
        json!({ "key": SESSION, "applicationId": WALLET }),
    );
    let (_, signing, _) = refs(&options);
    (account, signing)
}

fn sign(key: &KeyRef, digest: [u8; 32]) -> Operation {
    Operation::Sign {
        algorithm: Algorithm::Secp256k1Digest,
        key: key.clone(),
        payload: vec![PayloadPart::Bytes {
            bytes: digest.to_vec(),
        }],
    }
}

fn statement_work(key: &KeyRef, text: &str, digests: &[[u8; 32]]) -> SignRequest {
    let mut operations = vec![
        Operation::Sha256 {
            payload: vec![bytes(text)],
        },
        Operation::PublicAddress { key: key.clone() },
    ];
    operations.extend(digests.iter().map(|digest| sign(key, *digest)));
    request(
        operations,
        SignReceipt {
            stamp_ms: Some(NOW as f64),
            ..SignReceipt::default()
        },
    )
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

#[tokio::test]
async fn login_and_order_return_the_venues_own_signatures() {
    let (link, seen) = session_device(WALLET);
    let (account, signing) = origin(link);
    let session = decode(SESSION);

    let bound = account
        .provider
        .sign(request(
            vec![Operation::PublicAddress {
                key: signing.clone(),
            }],
            SignReceipt::default(),
        ))
        .await
        .unwrap();
    assert_eq!(bound.values, vec![session.clone()]);

    let login = statement::login(WALLET, NOW);
    let result = account
        .provider
        .sign(statement_work(&signing, &login, &[login_digest(NOW)]))
        .await
        .unwrap();
    assert_eq!(
        result.values,
        vec![
            Sha256::digest(login.as_bytes()).to_vec(),
            session.clone(),
            decode(&sign_digest(&login_digest(NOW), KEY).unwrap()),
        ]
    );

    let text = statement::order(&order());
    let (action, order_login) = statement::order_digests(
        &text,
        &statement::Signer {
            owner: WALLET,
            address: session.as_slice().try_into().unwrap(),
            testnet: false,
            now_ms: NOW as f64,
        },
    )
    .unwrap();
    let result = account
        .provider
        .sign(statement_work(&signing, &text, &[action, order_login]))
        .await
        .unwrap();
    assert_eq!(
        result.values,
        vec![
            Sha256::digest(text.as_bytes()).to_vec(),
            session.clone(),
            decode(&sign_digest(&action, KEY).unwrap()),
            decode(&sign_digest(&order_login, KEY).unwrap()),
        ]
    );

    let wire: Vec<_> = seen
        .lock()
        .unwrap()
        .iter()
        .map(|sent| (sent["exchangeName"].clone(), sent["wsAuth"].clone()))
        .collect();
    assert_eq!(
        wire,
        vec![
            (
                json!("derive"),
                json!({ "toSign": SESSION, "outputFormat": "derive-address" })
            ),
            (
                json!("derive"),
                json!({ "toSign": login, "outputFormat": "derive-login" })
            ),
            (
                json!("derive"),
                json!({ "toSign": text, "outputFormat": "derive-order" })
            ),
        ]
    );
}

#[tokio::test]
async fn a_statement_the_device_would_not_sign_is_refused() {
    // The device signs for another owner wallet, so it rebuilds nothing it was sent.
    let (link, seen) = session_device("0x2222222222222222222222222222222222222222");
    let (account, signing) = origin(link);
    let login = statement::login(WALLET, NOW);
    assert!(
        account
            .provider
            .sign(statement_work(&signing, &login, &[login_digest(NOW)]))
            .await
            .is_err()
    );
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn work_without_a_statement_never_reaches_the_device() {
    let (link, seen) = session_device(WALLET);
    let (account, signing) = origin(link);
    let login = statement::login(WALLET, NOW);
    let digest = login_digest(NOW);
    let shapes = [
        // A bare digest, with nothing for the device to rebuild it from.
        request(vec![sign(&signing, digest)], SignReceipt::default()),
        request(
            vec![
                Operation::PublicAddress {
                    key: signing.clone(),
                },
                sign(&signing, digest),
            ],
            SignReceipt::default(),
        ),
        // Three signatures: neither a login nor an order.
        statement_work(&signing, &login, &[digest, digest, digest]),
        // A foreign key.
        statement_work(&KeyRef("foreign".into()), &login, &[digest]),
    ];
    for work in shapes {
        assert!(account.provider.sign(work).await.is_err());
    }
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_second_session_key_address_is_refused() {
    let other = "0x3333333333333333333333333333333333333333";
    let answers = Arc::new(Mutex::new(vec![SESSION, other]));
    let (link, _) = device(Box::new(
        move |_| json!({ "wsAuthSignature": answers.lock().unwrap().remove(0) }),
    ));
    let (account, signing) = origin(link);
    let address = || {
        request(
            vec![Operation::PublicAddress {
                key: signing.clone(),
            }],
            SignReceipt::default(),
        )
    };
    assert!(account.provider.sign(address()).await.is_ok());
    assert!(account.provider.sign(address()).await.is_err());
}
