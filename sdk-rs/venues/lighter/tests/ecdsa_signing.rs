//! An ECDSA (secp256k1) API key signs every Lighter transaction and the auth
//! token byte for byte as lighter-go's `ECDSAKeyManager` (#107, #119). The
//! vectors are the TS signer's fixture, generated from lighter-go b1223ce.
use safe_cex_crypto::signer::{LighterPrincipal, LocalIdentity, LocalSetup, LocalSigner, Secret};
use safe_cex_engine::book::Book;
use safe_cex_engine::entropy::Entropy;
use safe_cex_engine::signing::Signer as _;
use safe_cex_engine::signing::{
    Algorithm, Capability, CredentialSetupPolicy, Identity, IdentitySetupPolicy, KeyEncoding,
};
use safe_cex_engine::test_support::prepared_actions;
use safe_cex_engine::{
    Action, Command, Cx, Engine, HttpRequest, Method, Response, SocketId, TimerId, Venue,
};
use safe_cex_venue_lighter::sign::{
    Account, AuthPlacement, AuthRecipe, Builder, KeyScheme, Modify, Order, Transaction, TxRecipe,
};
use serde_json::Value;
use std::sync::Arc;

const ORIGIN: &str = "https://mainnet.zklighter.elliot.ai";
const STANDARD_KEY: &str =
    "0x0b2d3a1c9e8f7d6c5b4a39281706f5e4d3c2b1a09f8e7d6c5b4a3928170605040302010000000000";

fn vectors() -> Value {
    serde_json::from_str(include_str!(
        "../../../../packages/lighter-sdk/src/signer/fixtures/lighter-go-ecdsa.json"
    ))
    .unwrap()
}

fn vector(name: &str) -> Value {
    vectors()["transactions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tx| tx["name"] == name)
        .unwrap_or_else(|| panic!("missing vector {name}"))
        .clone()
}

/// Exactly the registry's Lighter setup: the trusted policy declares Schnorr.
fn provider(secret: String) -> (Arc<LocalSigner>, Identity) {
    let policy = CredentialSetupPolicy {
        primary: Some(IdentitySetupPolicy {
            secret_encoding: Some(KeyEncoding::Hex),
            signing_algorithm: Some(Algorithm::SchnorrDigest),
            ..Default::default()
        }),
        secondary: None,
    };
    let (signer, ids, _) = LocalSigner::from_setup_with_lighter_principal(
        LocalSetup {
            primary: Some(LocalIdentity {
                key: Secret::new("0x93ee05dc27f2117111a2e4ef72676aa90b33ab14".into()),
                secret: Secret::new(secret),
                secret_encoding: KeyEncoding::Hex,
                ..Default::default()
            }),
            secondary: None,
        },
        policy,
        false,
        LighterPrincipal::new(3).unwrap(),
    )
    .unwrap();
    (Arc::new(signer), ids.primary.unwrap())
}

fn ecdsa_provider() -> (Arc<LocalSigner>, Identity) {
    provider(format!("0x{}", vectors()["privateKey"].as_str().unwrap()))
}

fn account() -> Account {
    let v = vectors();
    Account::new(
        v["chainId"].as_u64().unwrap() as u32,
        v["accountIndex"].as_u64().unwrap(),
        v["apiKeyIndex"].as_u64().unwrap() as u8,
    )
    .unwrap()
    .with_scheme(KeyScheme::Ecdsa)
}

enum Job {
    Tx(TxRecipe),
    Auth(AuthRecipe),
}

struct Issue(Option<Job>);
impl Venue for Issue {
    type Pending = ();
    fn start(&mut self, cx: &mut Cx<'_, ()>) {
        match self.0.take().unwrap() {
            Job::Tx(recipe) => {
                let id = cx.request(
                    Method::Post,
                    format!("{ORIGIN}/api/v1/sendTx"),
                    vec![("Content-Type", "application/x-www-form-urlencoded".into())],
                    None,
                    (),
                );
                cx.sign_http(id, Box::new(recipe));
            }
            Job::Auth(recipe) => {
                let id = cx.request(
                    Method::Get,
                    format!("{ORIGIN}/api/v1/accountLimits?account_index=718895"),
                    Vec::new(),
                    None,
                    (),
                );
                cx.sign_http(id, Box::new(recipe));
            }
        }
    }
    fn on_open(&mut self, _: &mut Cx<'_, ()>, _: SocketId) {}
    fn on_message(&mut self, _: &mut Cx<'_, ()>, _: SocketId, _: &str) {}
    fn on_close(&mut self, _: &mut Cx<'_, ()>, _: SocketId, _: u16) {}
    fn on_response(&mut self, _: &mut Cx<'_, ()>, _: (), _: Response<'_>) {}
    fn on_request_failed(&mut self, _: &mut Cx<'_, ()>, _: (), error: &str) {
        panic!("signing failed: {error}");
    }
    fn on_timer(&mut self, _: &mut Cx<'_, ()>, _: TimerId) {}
    fn on_command(&mut self, _: &mut Cx<'_, ()>, _: Command) {}
    fn book(&self, _: &str) -> Option<&Book> {
        None
    }
    fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
        Box::new(std::iter::empty())
    }
}

fn signed(job: Job, now: f64) -> HttpRequest {
    let (signer, _) = ecdsa_provider();
    // ECDSA is RFC6979-deterministic; the engine still requires an entropy source.
    let entropy = Entropy::new(
        Box::new(|bytes| {
            bytes.fill(1);
            Ok(())
        }),
        Box::new(|bytes| {
            bytes.fill(0x5a);
            Ok(())
        }),
    );
    let mut engine = Engine::new(Issue(Some(job)), Some(entropy)).unwrap();
    engine.set_signer(Some(signer)).unwrap();
    engine.start(now);
    prepared_actions(&mut engine, now)
        .into_iter()
        .find_map(|action| match action {
            Action::Http(http) => Some(http),
            _ => None,
        })
        .expect("signed request released")
}

fn tx_info(http: &HttpRequest) -> Value {
    let body = http.body.as_deref().unwrap();
    let encoded = body
        .split('&')
        .find_map(|pair| pair.strip_prefix("tx_info="))
        .unwrap();
    let decoded = percent_decode(encoded);
    serde_json::from_str(&decoded).unwrap()
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                out.push(u8::from_str_radix(&text[i + 1..i + 3], 16).unwrap());
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8(out).unwrap()
}

/// Builders stamp `ExpiredAt` as now plus ten minutes; pin now to the vectors'.
fn tx_now() -> f64 {
    vectors()["expiredAt"].as_f64().unwrap() - 600_000.
}

fn order(order_id: u64, is_buy: bool, price: u32, order_type: u8, tif: u8, trigger: u32) -> Order {
    Order {
        order_id,
        market_id: 1,
        is_buy,
        price,
        amount: 1_000,
        order_type,
        time_in_force: tif,
        reduce_only: !is_buy,
        trigger_price: trigger,
        order_expiry: Some(1_767_800_000_000),
    }
}

fn builder() -> Option<Builder> {
    Some(Builder {
        account_index: 281_474_976_710_654,
        maker_fee: 20,
        taker_fee: 50,
    })
}

#[test]
fn setup_declares_a_64_hex_key_secp256k1_and_an_80_hex_key_schnorr() {
    let (ecdsa, identity) = ecdsa_provider();
    let signing = identity.signing_ref().unwrap();
    assert_eq!(
        ecdsa.can_sign(signing, Algorithm::Secp256k1Digest),
        Capability::Supported
    );
    assert_eq!(
        ecdsa.can_sign(signing, Algorithm::SchnorrDigest),
        Capability::Unsupported
    );
    let (standard, identity) = provider(STANDARD_KEY.into());
    let signing = identity.signing_ref().unwrap();
    assert_eq!(
        standard.can_sign(signing, Algorithm::SchnorrDigest),
        Capability::Supported
    );
    assert_eq!(
        standard.can_sign(signing, Algorithm::Secp256k1Digest),
        Capability::Unsupported
    );
}

#[test]
fn every_transaction_type_signs_as_lighter_go() {
    let limit = order(1_234_567, true, 350_000, 0, 1, 0);
    let cases = [
        (
            "create_order",
            Transaction::Create {
                order: limit.clone(),
                builder: None,
            },
            11,
        ),
        (
            "create_order_builder",
            Transaction::Create {
                order: limit,
                builder: builder(),
            },
            12,
        ),
        (
            "modify_order",
            Transaction::Modify(Modify {
                market_index: 1,
                index: 1_234_567,
                base_amount: 1_200,
                price: 351_000,
                trigger_price: 0,
            }),
            13,
        ),
        (
            "cancel_order",
            Transaction::Cancel {
                market_id: 1,
                order_id: 1_234_567,
            },
            14,
        ),
        (
            "update_leverage",
            Transaction::Leverage {
                market_id: 1,
                leverage: 20.,
                margin_mode: 0,
            },
            15,
        ),
        (
            "create_grouped_orders_oco_builder",
            Transaction::Grouped {
                grouping: 2,
                orders: vec![
                    order(0, false, 300_000, 2, 0, 310_000),
                    order(0, false, 400_000, 4, 0, 390_000),
                ],
                builder: builder(),
            },
            18,
        ),
    ];
    for (name, tx, nonce) in cases {
        let (_, identity) = ecdsa_provider();
        let recipe = TxRecipe::new(identity, account(), vec![(tx, nonce)]).unwrap();
        let info = tx_info(&signed(Job::Tx(recipe), tx_now()));
        let expected = vector(name);
        assert_eq!(info["Sig"], expected["txInfo"]["Sig"], "{name} signature");
        assert_eq!(info["Nonce"], expected["txInfo"]["Nonce"], "{name} nonce");
        assert_eq!(
            info["ExpiredAt"], expected["txInfo"]["ExpiredAt"],
            "{name} expiry"
        );
    }
}

#[test]
fn auth_token_signs_the_raw_message_as_lighter_go() {
    let v = vectors();
    let (_, identity) = ecdsa_provider();
    let recipe = AuthRecipe::new(identity, account(), ORIGIN.into(), AuthPlacement::Query);
    // The recipe stamps deadline = floor(now / 1000) + 60.
    let now = (v["authToken"]["deadline"].as_f64().unwrap() - 60.) * 1000.;
    let http = signed(Job::Auth(recipe), now);
    let token = http.url.split_once("auth=").unwrap().1;
    assert_eq!(token, v["authToken"]["token"].as_str().unwrap());
}
