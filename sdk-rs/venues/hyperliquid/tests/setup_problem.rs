//! TEAL-1452: a saved setting nothing can be signed with is named while the account loads and on
//! every refused write. An account that signs is never named, however its addresses are spelled.
mod support;
use safe_cex_engine::log::code::CONFIG_INVALID;
use safe_cex_engine::test_support::prepared_now;
use safe_cex_engine::{Action, Engine, Event, Notice, Outcome};
use safe_cex_venue_hyperliquid::{
    Hyperliquid, INVALID_API_WALLET, INVALID_PRIVATE_KEY, INVALID_VAULT, Options,
};
use support::{META, STATE, TEST_SECRET, kind, reply};

const LOWER: &str = "0xdfc24b077bc1425ad1dea75bcb6f8158e10df303";
const WALLET: &str = "0x2222222222222222222222222222222222222222";
const ORDERS: &str = r#"[
    {"coin":"BTC","oid":11,"side":"B","limitPx":"90","origSz":"1","sz":"1","timestamp":1,"orderType":"Limit","tif":"Gtc","reduceOnly":false,"isTrigger":false,"triggerPx":"0.0","isPositionTpsl":false,"children":[],"cloid":null},
    {"coin":"BTC","oid":12,"side":"A","limitPx":"72","origSz":"1","sz":"1","timestamp":1,"orderType":"Stop Market","tif":null,"reduceOnly":true,"isTrigger":true,"triggerPx":"80","triggerCondition":"Price below 80","isPositionTpsl":false,"children":[],"cloid":null}
]"#;
const WRITES: [&str; 5] = [
    r#"{"op":"placeOrders","command":1,"orders":[{"symbol":"BTC-PERP","type":"limit","side":"buy","amount":1,"price":88}]}"#,
    r#"{"op":"amendOrder","command":2,"id":"11","price":89}"#,
    r#"{"op":"amendOrder","command":3,"id":"12","price":79}"#,
    r#"{"op":"cancelOrders","command":4,"ids":["11"]}"#,
    r#"{"op":"setLeverage","command":5,"symbol":"BTC-PERP","leverage":5}"#,
];

/// Mixed case with a checksum that does not fit the address.
fn wrong_checksum() -> String {
    let mixed = LOWER[2..].char_indices().map(|(at, c)| {
        if at % 2 == 1 {
            c.to_ascii_uppercase()
        } else {
            c
        }
    });
    format!("0x{}", mixed.collect::<String>())
}
fn checksummed() -> String {
    safe_cex_crypto::ethereum::get_address(LOWER).unwrap()
}

/// This test's own agent: engines in one process share a nonce sequence per agent.
fn own_agent() -> String {
    support::test_agent_secret(TEST_SECRET)
}

struct Rig {
    engine: Engine<Hyperliquid>,
    /// The bodies written to `/exchange`.
    writes: Vec<serde_json::Value>,
    problems: Vec<String>,
    failures: Vec<(String, Option<Outcome>)>,
}
impl Rig {
    fn load(options: Options, secret: &str) -> Self {
        Self::load_as(options, secret, false)
    }
    fn load_as(mut options: Options, secret: &str, frame_fed: bool) -> Self {
        let (provider, identities) = support::agent(secret);
        options.credentials = identities.primary.clone();
        let mut engine = safe_cex_engine::test_support::seeded_engine(Hyperliquid::new(options));
        if frame_fed {
            engine.set_frame_fed().unwrap();
        }
        engine.set_signer(Some(provider)).unwrap();
        engine.set_identities(identities).unwrap();
        engine.initialize_address_nonce(999.).unwrap();
        engine.start(1000.);
        let mut rig = Self {
            engine,
            writes: Vec::new(),
            problems: Vec::new(),
            failures: Vec::new(),
        };
        rig.run();
        rig
    }
    fn run(&mut self) {
        for _ in 0..40 {
            for action in prepared_now(&mut self.engine) {
                match action {
                    Action::Notice(Notice::Event(event)) if event.code == CONFIG_INVALID => {
                        self.problems.push(event.message.to_string());
                    }
                    Action::Notice(Notice::CommandFailed { error, .. }) => {
                        self.failures.push((error.message.clone(), error.outcome));
                    }
                    Action::Http(request) if request.url.ends_with("/exchange") => {
                        let body = request.body.as_deref().unwrap();
                        self.writes.push(serde_json::from_str(body).unwrap());
                    }
                    Action::Http(request) => {
                        let body = match kind(&request).as_str() {
                            "metaAndAssetCtxs" => META,
                            "perpDexs" => "[null]",
                            "userAbstraction" => r#""disabled""#,
                            "maxBuilderFee" => "30",
                            "userFees" => r#"{"userCrossRate":"0.00045","userAddRate":"0.00015"}"#,
                            "clearinghouseState" => STATE,
                            "spotClearinghouseState" => r#"{"balances":[]}"#,
                            "frontendOpenOrders" => ORDERS,
                            "referral" => r#"{"referredBy":{"code":"SET"}}"#,
                            "userRole" => r#"{"role":"vault"}"#,
                            _ => continue,
                        };
                        reply(&mut self.engine, &request, 200, body);
                    }
                    Action::WsConnect { socket, .. } => {
                        self.engine.handle(1000., Event::WsOpened { socket });
                    }
                    _ => {}
                }
            }
        }
    }
    fn command(&mut self, json: &str) {
        let command = safe_cex_engine::command::decode_command(json).unwrap();
        self.engine.handle(2000., Event::Command(command));
        self.run();
    }
}
fn account(vault: Option<&str>) -> Options {
    Options {
        application_id: Some(WALLET.into()),
        vault: vault.map(Into::into),
        ..Options::default()
    }
}

#[track_caller]
fn refuses_every_write(mut rig: Rig, problem: &str) {
    let loaded = rig.engine.store().loaded();
    assert!(loaded.orders && loaded.positions && loaded.balance);
    assert_eq!(rig.engine.store().orders().len(), 2);
    assert_eq!(rig.engine.store().positions().len(), 1);
    assert_eq!(rig.problems, [problem], "told once, while loading");
    for write in WRITES {
        rig.failures.clear();
        rig.command(write);
        assert_eq!(
            rig.failures,
            [(problem.to_owned(), Some(Outcome::NotSent))],
            "{write}"
        );
    }
    assert!(rig.writes.is_empty());
    assert_eq!(rig.problems.len(), 1);
}

#[test]
fn a_vault_with_a_wrong_checksum_loads_and_is_named() {
    let wrong = wrong_checksum();
    for vault in [wrong.as_str(), &wrong[2..], &LOWER[..41], "not an address"] {
        refuses_every_write(Rig::load(account(Some(vault)), &own_agent()), INVALID_VAULT);
    }
}

#[test]
fn a_private_key_of_the_wrong_length_or_outside_the_curve_loads_and_is_named() {
    let own = own_agent();
    let digits = own.trim_start_matches("0x");
    for (case, secret) in [
        ("40 digits", digits[..40].to_owned()),
        ("62 digits", digits[..62].to_owned()),
        ("66 digits", format!("{digits}01")),
        ("all zeros", "0".repeat(64)),
        (
            "the curve order",
            "fffffffffffffffffffffffffffffffebaaedce6af48a03bbfd25e8cd0364141".into(),
        ),
    ] {
        for secret in [format!("0x{secret}"), secret] {
            println!("{case}");
            refuses_every_write(Rig::load(account(None), &secret), INVALID_PRIVATE_KEY);
        }
    }
}

/// With no main wallet saved, an API wallet field that holds a vault becomes the vault.
#[test]
fn an_api_wallet_field_read_as_the_vault_is_named_as_that_field() {
    let load = |key: String| {
        let mut rig = Rig::load(
            Options {
                key: Some(key),
                ..Options::default()
            },
            &own_agent(),
        );
        // The signer is not the vault, which the account was always warned of.
        rig.problems.retain(|told| !told.contains("does not match"));
        rig
    };
    refuses_every_write(load(wrong_checksum()), INVALID_API_WALLET);
    for key in [LOWER.to_owned(), checksummed()] {
        let mut rig = load(key);
        assert!(rig.problems.is_empty());
        rig.command(WRITES[0]);
        assert_eq!(rig.writes.len(), 1);
    }
}

/// Every spelling that signed before this check, and the address it is sent with: unchanged.
#[test]
fn every_spelling_that_signs_still_signs_unnamed_and_unchanged() {
    let upper = format!("0x{}", LOWER[2..].to_uppercase());
    let checked = checksummed();
    let spaced = format!(" {LOWER}\n");
    for (vault, sent) in [
        (None, None),
        (Some(""), None),
        (Some(LOWER), Some(LOWER)),
        (Some(upper.as_str()), Some(upper.as_str())),
        (Some(checked.as_str()), Some(checked.as_str())),
        (Some(&LOWER[2..]), Some(&LOWER[2..])),
        (Some(&upper[2..]), Some(&upper[2..])),
        (Some(&checked[2..]), Some(&checked[2..])),
        // Loads and signs only since the spaces are left out.
        (Some(spaced.as_str()), Some(LOWER)),
    ] {
        let mut rig = Rig::load(account(vault), &own_agent());
        assert!(rig.problems.is_empty(), "{vault:?}");
        rig.command(WRITES[0]);
        assert!(rig.failures.is_empty(), "{vault:?}: {:?}", rig.failures);
        assert_eq!(rig.writes.len(), 1, "{vault:?}");
        assert_eq!(rig.writes[0]["vaultAddress"].as_str(), sent);
    }
    let own = own_agent();
    let digits = own.trim_start_matches("0x");
    for (case, secret) in [
        ("0x", format!("0x{digits}")),
        ("0X", format!("0X{digits}")),
        ("no prefix", digits.to_owned()),
        ("upper case", format!("{}AB", "0".repeat(62))),
    ] {
        let mut rig = Rig::load(account(None), &secret);
        assert!(rig.problems.is_empty(), "{case}");
        rig.command(WRITES[0]);
        assert_eq!(rig.writes.len(), 1, "{case}");
    }
    // These two name nobody's vault, so their checksum never kept an order from going out.
    let mut rig = Rig::load(
        Options {
            application_id: Some(wrong_checksum()),
            ..Options::default()
        },
        &own_agent(),
    );
    rig.command(WRITES[0]);
    assert_eq!((rig.problems.len(), rig.writes.len()), (0, 1));
    let agent = safe_cex_crypto::ethereum::private_key_address(&own).unwrap();
    let mut rig = Rig::load(
        Options {
            key: Some(format!("0x{}", agent[2..].to_uppercase())),
            ..account(None)
        },
        &own_agent(),
    );
    rig.command(WRITES[0]);
    assert_eq!((rig.problems.len(), rig.writes.len()), (0, 1));
}

/// The engine that reads the account speaks for the page's engine beside it.
#[test]
fn a_page_engine_refuses_with_the_same_words_and_adds_no_second_notice() {
    let mut rig = Rig::load_as(account(Some(&wrong_checksum())), &own_agent(), true);
    assert!(rig.problems.is_empty());
    rig.command(WRITES[0]);
    assert_eq!(
        rig.failures,
        [(INVALID_VAULT.to_owned(), Some(Outcome::NotSent))]
    );
    assert!(rig.writes.is_empty());
}

/// Starting an engine seals its key check, so the check is always over when the account loads: a bad
/// key can't come to light behind the notice. Hosts wait for it (`prepareAddressSetup`, the native server's `run`).
#[test]
fn a_key_check_never_ends_after_the_account_started_to_load() {
    let (provider, identities) = support::agent(&"0".repeat(64));
    let mut engine = safe_cex_engine::test_support::seeded_engine(Hyperliquid::new(Options {
        credentials: identities.primary.clone(),
        ..account(None)
    }));
    engine.set_signer(Some(provider)).unwrap();
    engine.set_identities(identities).unwrap();
    engine.start(1000.);
    assert!(engine.initialize_address_nonce(1001.).is_err());
    assert!(engine.reinitialize_address_nonce(1001.).is_err());
}
