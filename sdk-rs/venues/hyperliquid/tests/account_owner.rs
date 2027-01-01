//! The signer's owner is compared once with the saved main wallet. Every answer
//! here has the shape Hyperliquid gave for a real account of that kind (2026-12-31).
mod support;
use safe_cex_engine::log::code::CONFIG_INVALID;
use safe_cex_engine::{Action, Engine, Event, Notice, Outcome, TimerId};
use safe_cex_venue_hyperliquid::{Hyperliquid, Options, WRONG_MAIN_WALLET};
use support::{META, STATE, TEST_SECRET, kind, prepared_now, reply};

const MAIN: &str = "0x2222222222222222222222222222222222222222";
const OTHER: &str = "0x3333333333333333333333333333333333333333";
const SUB: &str = "0x4444444444444444444444444444444444444444";
const USER: &str = r#"{"role":"user"}"#;
const MISSING: &str = r#"{"role":"missing"}"#;
const VAULT: &str = r#"{"role":"vault"}"#;
const NOT_SHARED: &str = "null";
const SHARED: &str =
    r#"{"authorizedUsers":["0x5555555555555555555555555555555555555555"],"threshold":2}"#;
const WRITES: [&str; 5] = [
    r#"{"op":"placeOrders","command":1,"orders":[{"symbol":"BTC-PERP","type":"limit","side":"buy","amount":1,"price":88}]}"#,
    r#"{"op":"placeOrders","command":2,"orders":[{"symbol":"BTC-PERP","type":"stop_market","side":"sell","amount":1,"price":80,"triggerPrice":80,"reduceOnly":true}]}"#,
    r#"{"op":"amendOrder","command":3,"id":"11","price":89}"#,
    r#"{"op":"cancelOrders","command":4,"ids":["11"]}"#,
    r#"{"op":"setLeverage","command":5,"symbol":"BTC-PERP","leverage":5}"#,
];

fn agent_of(user: &str) -> String {
    format!(r#"{{"role":"agent","data":{{"user":"{user}"}}}}"#)
}
fn sub_account_of(main: &str) -> String {
    format!(r#"{{"role":"subAccount","data":{{"master":"{main}"}}}}"#)
}

struct Rig {
    engine: Engine<Hyperliquid>,
    signer: String,
    role: (u16, String),
    shared: (u16, String),
    /// The account reads, as `type user`.
    asked: Vec<String>,
    writes: usize,
    problems: Vec<String>,
    failures: Vec<(String, Option<Outcome>)>,
    timers: Vec<(TimerId, f64)>,
    now: f64,
}
impl Rig {
    fn new(options: Options, role: (u16, String), shared: (u16, &str), page: bool) -> Self {
        let secret = support::test_agent_secret(TEST_SECRET);
        let signer = safe_cex_crypto::ethereum::private_key_address(&secret).unwrap();
        let (provider, identities) = support::agent(&secret);
        let options = Options {
            credentials: identities.primary.clone(),
            key: Some(signer.clone()),
            ..options
        };
        let mut engine = safe_cex_engine::test_support::seeded_engine(Hyperliquid::new(options));
        if page {
            engine.set_frame_fed().unwrap();
        }
        engine.set_signer(Some(provider)).unwrap();
        engine.set_identities(identities).unwrap();
        engine.initialize_address_nonce(999.).unwrap();
        engine.start(1000.);
        let mut rig = Self {
            engine,
            // As it is sealed and asked about.
            signer: signer.to_lowercase(),
            role,
            shared: (shared.0, shared.1.to_owned()),
            asked: vec![],
            writes: 0,
            problems: vec![],
            failures: vec![],
            timers: vec![],
            now: 1000.,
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
                        (self.failures).push((error.message.clone(), error.outcome));
                    }
                    Action::Http(request) if request.url.ends_with("/exchange") => self.writes += 1,
                    Action::Http(request) => {
                        let read = kind(&request);
                        let user = serde_json::from_str::<serde_json::Value>(
                            request.body.as_deref().unwrap(),
                        )
                        .unwrap()["user"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned();
                        let (status, body) = match read.as_str() {
                            "userRole" => self.role.clone(),
                            "userToMultiSigSigners" => self.shared.clone(),
                            "metaAndAssetCtxs" => (200, META.into()),
                            "perpDexs" => (200, "[null]".into()),
                            "userAbstraction" => (200, r#""disabled""#.into()),
                            "maxBuilderFee" => (200, "30".into()),
                            "userFees" => (
                                200,
                                r#"{"userCrossRate":"0.00045","userAddRate":"0.00015"}"#.into(),
                            ),
                            "clearinghouseState" => (200, STATE.into()),
                            "spotClearinghouseState" => (200, r#"{"balances":[]}"#.into()),
                            "frontendOpenOrders" => (200, r#"[{"coin":"BTC","oid":11,"side":"B","limitPx":"90","origSz":"1","sz":"1","timestamp":1,"orderType":"Limit","tif":"Gtc","reduceOnly":false,"isTrigger":false,"triggerPx":"0.0","isPositionTpsl":false,"children":[],"cloid":null}]"#.into()),
                            "referral" => (200, r#"{"referredBy":{"code":"SET"}}"#.into()),
                            _ => continue,
                        };
                        if read.starts_with("userRole") || read.starts_with("userToMulti") {
                            self.asked.push(format!("{read} {user}"));
                        }
                        reply(&mut self.engine, &request, status, &body);
                    }
                    Action::WsConnect { socket, .. } => {
                        self.engine.handle(self.now, Event::WsOpened { socket });
                    }
                    Action::SetTimer { timer, at_ms } => self.timers.push((timer, at_ms)),
                    Action::ClearTimer { timer } => self.timers.retain(|own| own.0 != timer),
                    _ => {}
                }
            }
        }
    }
    fn until(&mut self, until: f64) {
        for _ in 0..200 {
            self.timers.sort_by(|a, b| b.1.total_cmp(&a.1));
            let Some((timer, at)) = self.timers.pop_if(|(_, at)| *at <= until) else {
                break;
            };
            self.now = self.now.max(at);
            self.engine.handle(self.now, Event::TimerFired { timer });
            self.run();
        }
        self.now = until;
    }
    fn command(&mut self, json: &str) {
        let command = safe_cex_engine::command::decode_command(json).unwrap();
        self.engine.handle(self.now, Event::Command(command));
        self.run();
    }
    fn sends(&mut self) -> bool {
        self.now += 1000.;
        let before = self.writes;
        self.command(WRITES[0]);
        self.writes > before
    }
}
fn options(main: &str, vault: Option<&str>) -> Options {
    Options {
        application_id: Some(main.into()),
        vault: vault.map(Into::into),
        ..Options::default()
    }
}
fn ok(body: impl Into<String>) -> (u16, String) {
    (200, body.into())
}

#[test]
fn a_signer_of_another_main_wallet_sends_nothing() {
    for page in [false, true] {
        let role = ok(agent_of(OTHER));
        let mut rig = Rig::new(options(MAIN, None), role, (200, NOT_SHARED), page);
        let signer = &rig.signer;
        assert_eq!(
            rig.asked,
            [
                format!("userRole {signer}"),
                format!("userToMultiSigSigners {MAIN}")
            ]
        );
        // The engine that reads the account tells it while loading; a page's own engine does not.
        let told: &[&str] = if page { &[] } else { &[WRONG_MAIN_WALLET] };
        assert_eq!(rig.problems, told, "page {page}");
        for write in WRITES {
            // This page was given no orders, so it has none to change or cancel.
            if page && write.contains(r#""11""#) {
                continue;
            }
            rig.failures.clear();
            rig.command(write);
            let refused = (WRONG_MAIN_WALLET.to_owned(), Some(Outcome::NotSent));
            assert_eq!(rig.failures, [refused], "page {page}: {write}");
        }
        assert_eq!(rig.writes, 0);
        rig.until(600_000.);
        assert_eq!(rig.asked.len(), 2, "asked once");
    }
}

/// Without a certain answer everything goes out.
#[test]
fn an_account_that_matches_or_is_not_certain_trades() {
    let mixed = "0xAbCdEf0000000000000000000000000000000000";
    for (case, main, vault, role, shared) in [
        (
            "its own API wallet",
            MAIN,
            None,
            ok(agent_of(MAIN)),
            NOT_SHARED,
        ),
        (
            "another spelling",
            mixed,
            None,
            ok(agent_of(&mixed.to_lowercase())),
            NOT_SHARED,
        ),
        (
            "a sub-account in its field",
            MAIN,
            Some(SUB),
            ok(agent_of(OTHER)),
            NOT_SHARED,
        ),
        (
            "a multi-signature main wallet",
            MAIN,
            None,
            ok(agent_of(OTHER)),
            SHARED,
        ),
        ("a signer of one", MAIN, None, ok(USER), SHARED),
        (
            "an unknown or expired API wallet",
            MAIN,
            None,
            ok(MISSING),
            NOT_SHARED,
        ),
        ("a vault", MAIN, None, ok(VAULT), NOT_SHARED),
        (
            "a sub-account",
            MAIN,
            None,
            ok(sub_account_of(OTHER)),
            NOT_SHARED,
        ),
        (
            "an unknown role",
            MAIN,
            None,
            ok(r#"{"role":"new"}"#),
            NOT_SHARED,
        ),
        (
            "an agent without its user",
            MAIN,
            None,
            ok(r#"{"role":"agent"}"#),
            NOT_SHARED,
        ),
        ("an unreadable answer", MAIN, None, ok("null"), NOT_SHARED),
        (
            "an unreadable second answer",
            MAIN,
            None,
            ok(agent_of(OTHER)),
            "{",
        ),
    ] {
        let mut rig = Rig::new(options(main, vault), role, (200, shared), false);
        assert!(rig.sends(), "{case}");
        assert!(rig.problems.is_empty(), "{case}: {:?}", rig.problems);
        assert_eq!(rig.asked.is_empty(), vault.is_some(), "{case}");
    }
}

#[test]
fn the_main_wallet_may_sign_for_itself_and_is_not_asked_about() {
    let signer = {
        let secret = support::test_agent_secret(TEST_SECRET);
        safe_cex_crypto::ethereum::private_key_address(&secret).unwrap()
    };
    let mut rig = Rig::new(options(&signer, None), ok(USER), (200, NOT_SHARED), false);
    assert!(rig.sends() && rig.asked.is_empty() && rig.problems.is_empty());
}

/// A wallet's own key belongs to that wallet alone.
#[test]
fn a_main_wallet_that_signs_under_another_address_is_named() {
    let mut rig = Rig::new(options(MAIN, None), ok(USER), (200, NOT_SHARED), false);
    assert_eq!(rig.problems, [WRONG_MAIN_WALLET]);
    assert!(!rig.sends());
}

#[test]
fn no_answer_holds_nothing_and_is_asked_for_again() {
    for (role, shared) in [
        ((500, String::new()), (200, NOT_SHARED)),
        (ok(agent_of(OTHER)), (429, "")),
    ] {
        let mut rig = Rig::new(options(MAIN, None), role, shared, false);
        assert!(rig.sends(), "trading goes on without an answer");
        rig.role = ok(agent_of(OTHER));
        rig.shared = ok(NOT_SHARED);
        rig.until(30_000.);
        assert_eq!(rig.problems, [WRONG_MAIN_WALLET]);
        assert!(!rig.sends(), "an answer that came later counts");
    }
    // It gives up quietly after a few tries.
    let mut rig = Rig::new(
        options(MAIN, None),
        (500, String::new()),
        (200, NOT_SHARED),
        false,
    );
    rig.until(600_000.);
    assert_eq!(rig.asked.len(), 4);
    assert!(rig.sends() && rig.problems.is_empty());
}
