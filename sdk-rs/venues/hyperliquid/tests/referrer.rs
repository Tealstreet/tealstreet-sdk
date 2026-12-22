//! `ensureReferrer` sets Tealstreet's referral code once per engine, only where the
//! `referral` read proved the master has none, never ahead of the user's writes, and
//! silently whatever Hyperliquid answers. Reply bodies are Hyperliquid's own mainnet
//! answers (2026-12-22): an agent-signed setReferrer acts on its master account.
mod support;
use safe_cex_engine::{
    Action, Command, Engine, ErrorKind, Event, HttpRequest, Level, Notice, Outcome, Response,
};
use safe_cex_venue_hyperliquid::{Hyperliquid, Options};
use support::prepared_now;

const SCALAR: &str = "0x1111111111111111111111111111111111111111111111111111111111111111";
const ACCOUNT: &str = "0x0000000000000000000000000000000000000002";
const VAULT: &str = "0x0000000000000000000000000000000000000003";
const MASTER: &str = "0x0000000000000000000000000000000000000004";
const OK: &str = r#"{"status":"ok","response":{"type":"default"}}"#;
const UNREFERRED: &str =
    r#"{"referredBy":null,"cumVlm":"0.0","referrerState":{"stage":"needToTrade"}}"#;
const REFERRED: &str = r#"{"referredBy":{"referrer":"0xb2f44d7297312f52e599591b0038d702d3248c3e","code":"TEALSTREET"},"cumVlm":"33640.77"}"#;
const MISSING: &str = r#"{"status":"err","response":"User or API Wallet 0x18107ab3c392892b39ae75f102f7a4b3aa5d2ae8 does not exist."}"#;
const ALREADY: &str = r#"{"status":"err","response":"Referrer already set"}"#;
const RESTING: &str =
    r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":77}}]}}}"#;
/// Past the venue's quiet window after the last trade write or the referral read.
const QUIET: f64 = 5_001.0;

struct Account {
    engine: Engine<Hyperliquid>,
    referral: Option<(u16, &'static str)>,
    role: &'static str,
    reads: Vec<String>,
    referral_reads: Vec<String>,
    writes: Vec<HttpRequest>,
    actions: Vec<Action>,
    now: f64,
}

impl Account {
    fn start(options: Options, referral: &'static str) -> Self {
        Self::start_with(options, Some((200, referral)), r#"{"role":"user"}"#)
    }

    /// `referral: None` leaves the read unanswered.
    fn start_with(
        options: Options,
        referral: Option<(u16, &'static str)>,
        role: &'static str,
    ) -> Self {
        let mut engine = support::private_engine(options, SCALAR.into(), false);
        // Debug too, so the silent checks see every event the engine would publish.
        engine.set_log_level(Level::Debug);
        engine.start(1000.0);
        let mut account = Self {
            engine,
            referral,
            role,
            reads: Vec::new(),
            referral_reads: Vec::new(),
            writes: Vec::new(),
            actions: Vec::new(),
            now: 1000.0,
        };
        account.pump();
        account.actions.clear();
        account.reads.clear();
        account
    }

    fn main() -> Options {
        Options {
            application_id: Some(ACCOUNT.into()),
            ..Options::default()
        }
    }

    fn pump(&mut self) {
        for _ in 0..40 {
            let actions = prepared_now(&mut self.engine);
            if actions.is_empty() {
                return;
            }
            for action in actions {
                let Action::Http(request) = action else {
                    self.actions.push(action);
                    continue;
                };
                if request.url.ends_with("/exchange") {
                    self.writes.push(request);
                    continue;
                }
                let value: serde_json::Value =
                    serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
                let kind = value["type"].as_str().unwrap();
                self.reads.push(kind.into());
                let (status, body) = match kind {
                    "referral" => {
                        self.referral_reads
                            .push(value["user"].as_str().unwrap().into());
                        let Some(referral) = self.referral else {
                            continue;
                        };
                        referral
                    }
                    "userRole" => (200, self.role),
                    "metaAndAssetCtxs" => (200, support::META),
                    "perpDexs" => (200, "[null]"),
                    "userFees" => (200, r#"{"userCrossRate":"0.0002","userAddRate":"0.00005"}"#),
                    "userAbstraction" => (200, r#""disabled""#),
                    "maxBuilderFee" => (200, "30"),
                    "clearinghouseState" => (200, support::STATE),
                    "frontendOpenOrders" => (200, "[]"),
                    "spotClearinghouseState" => (200, r#"{"balances":[]}"#),
                    "spotMeta" => (200, r#"{"universe":[],"tokens":[]}"#),
                    _ => continue,
                };
                self.reply(&request, status, body);
            }
        }
        panic!("account reads did not quiesce");
    }

    fn reply(&mut self, request: &HttpRequest, status: u16, body: &str) {
        self.engine.handle(
            self.now,
            Event::HttpResponse {
                request: request.id,
                response: Response {
                    status,
                    headers: "",
                    body,
                },
            },
        );
    }

    fn ensure(&mut self, owner: u32) -> Option<String> {
        let json = format!(r#"{{"op":"ensureReferrer","command":{owner}}}"#);
        let command = safe_cex_engine::command::decode_command(&json).unwrap();
        self.now += 1.0;
        self.engine.handle(self.now, Event::Command(command));
        self.pump();
        self.done(owner)
    }

    /// Asks once the read and the trade queue have been quiet long enough.
    fn ensure_quiet(&mut self, owner: u32) -> Option<String> {
        self.now += QUIET;
        self.ensure(owner)
    }

    fn place(&mut self, owner: u32) {
        let order = serde_json::from_str(
            r#"{"symbol":"BTC-PERP","type":"limit","side":"buy","amount":1,"price":100}"#,
        )
        .unwrap();
        self.now += 1.0;
        self.engine.handle(
            self.now,
            Event::Command(Command::PlaceOrders {
                command: owner,
                orders: vec![order],
            }),
        );
        self.pump();
    }

    fn answer_write(&mut self, status: u16, body: &str) {
        let write = self.writes.last().cloned().expect("an exchange write");
        self.now += 1.0;
        self.reply(&write, status, body);
        self.pump();
    }

    fn done(&self, owner: u32) -> Option<String> {
        self.actions.iter().find_map(|action| match action {
            Action::Notice(Notice::CommandDone { command, result }) if *command == owner => {
                Some(result.clone())
            }
            _ => None,
        })
    }

    fn failed(&self, owner: u32) -> Option<&safe_cex_engine::VenueError> {
        self.actions.iter().find_map(|action| match action {
            Action::Notice(Notice::CommandFailed { command, error }) if *command == owner => {
                Some(error)
            }
            _ => None,
        })
    }

    fn logs(&self, code: &str) -> Vec<String> {
        self.actions
            .iter()
            .filter_map(|action| match action {
                Action::Notice(Notice::Event(event)) if event.code == code => {
                    Some(event.message.clone())
                }
                _ => None,
            })
            .collect()
    }

    /// Nothing a user or Sentry would see: no command error, no Warn or Error event.
    fn assert_silent(&self) {
        for action in &self.actions {
            match action {
                Action::Notice(Notice::CommandError { message, .. }) => {
                    panic!("a referral outcome reported a command error: {message}")
                }
                Action::Notice(Notice::Event(event)) => assert!(
                    matches!(event.level, Level::Debug | Level::Info),
                    "{} at {:?}: {}",
                    event.code,
                    event.level,
                    event.message
                ),
                _ => {}
            }
        }
    }
}

fn action(write: &HttpRequest) -> serde_json::Value {
    let body: serde_json::Value = serde_json::from_str(write.body.as_deref().unwrap()).unwrap();
    assert!(body["signature"]["r"].as_str().unwrap().starts_with("0x"));
    assert!(body.get("vaultAddress").is_none());
    body["action"].clone()
}

/// Standalone spot reads no fees, so no referral either: the perps engine on the wallet sets it.
#[test]
fn perps_alone_advertises_the_referrer_action() {
    for (venue, advertised) in [
        (Hyperliquid::new(Options::default()), true),
        (Hyperliquid::new_spot(Options::default()), false),
    ] {
        let record = serde_json::to_value(safe_cex_engine::Venue::capabilities(&venue)).unwrap();
        assert_eq!(record["referrer"], advertised);
    }
}

#[test]
fn an_account_with_a_referrer_is_left_alone() {
    let mut account = Account::start(Account::main(), REFERRED);
    assert_eq!(
        account.referral_reads,
        [ACCOUNT],
        "the master's record, not the agent's"
    );
    assert_eq!(account.ensure_quiet(7).as_deref(), Some(r#""alreadySet""#));
    assert!(account.writes.is_empty());
}

#[test]
fn an_unreferred_account_gets_the_tealstreet_code_once_trading_is_quiet() {
    let mut account = Account::start(Account::main(), UNREFERRED);
    // The read only just landed: the host is asked to come back.
    assert_eq!(account.ensure(6).as_deref(), Some(r#""pending""#));
    assert!(account.writes.is_empty());
    account.ensure_quiet(7);
    assert_eq!(account.writes.len(), 1);
    assert_eq!(
        action(&account.writes[0]),
        serde_json::json!({"type": "setReferrer", "code": "TEALSTREET"})
    );
    account.answer_write(200, OK);
    assert_eq!(account.done(7).as_deref(), Some(r#""set""#));
    account.assert_silent();
    assert!(account.logs("referrer.unset").is_empty());
    assert_eq!(account.ensure_quiet(8).as_deref(), Some(r#""alreadySet""#));
    assert_eq!(account.writes.len(), 1);
}

#[test]
fn a_user_order_at_startup_is_never_queued_behind_the_referral_write() {
    let mut account = Account::start(Account::main(), UNREFERRED);
    // The host asks at load, and the user places an order straight away.
    assert_eq!(account.ensure(6).as_deref(), Some(r#""pending""#));
    account.place(1);
    assert_eq!(account.writes.len(), 1, "the order goes out alone");
    assert_eq!(action(&account.writes[0])["type"], "order");
    // Asked again while the order is still in flight, and just after it settles.
    account.now += QUIET;
    assert_eq!(account.ensure(7).as_deref(), Some(r#""pending""#));
    account.answer_write(200, RESTING);
    assert_eq!(account.ensure(8).as_deref(), Some(r#""pending""#));
    assert_eq!(account.writes.len(), 1);
    // A quiet account sends it, after the order.
    account.ensure_quiet(9);
    assert_eq!(account.writes.len(), 2);
    assert_eq!(action(&account.writes[1])["type"], "setReferrer");
}

#[test]
fn only_a_present_null_referred_by_sends() {
    for (status, body) in [
        (200, "not json"),
        (200, r#"{"cumVlm":"0.0"}"#),
        (200, r#"{"referredBy":"TEALSTREET"}"#),
        (200, r#"[null]"#),
        (200, "null"),
        (500, r#"{"referredBy":null}"#),
        (429, r#"{"referredBy":null}"#),
    ] {
        let mut account =
            Account::start_with(Account::main(), Some((status, body)), r#"{"role":"user"}"#);
        assert_eq!(
            account.ensure_quiet(7).as_deref(),
            Some(r#""skipped""#),
            "{status} {body}"
        );
        assert!(account.writes.is_empty(), "{status} {body}");
        account.assert_silent();
    }
}

#[test]
fn an_unanswered_read_never_sends() {
    let mut account = Account::start_with(Account::main(), None, r#"{"role":"user"}"#);
    assert_eq!(account.referral_reads, [ACCOUNT]);
    for owner in 7..10 {
        assert_eq!(account.ensure_quiet(owner).as_deref(), Some(r#""pending""#));
    }
    assert!(account.writes.is_empty());
}

#[test]
fn a_wallet_hyperliquid_does_not_know_yet_is_retried_on_the_next_start_only() {
    let mut account = Account::start(Account::main(), UNREFERRED);
    account.ensure_quiet(7);
    account.answer_write(200, MISSING);
    let error = account
        .failed(7)
        .expect("a refused write fails its command");
    assert_eq!(error.outcome, Some(Outcome::Rejected));
    // A wallet without a deposit is not a bad key: never an auth failure.
    assert_eq!(error.kind, Some(ErrorKind::Rejected));
    assert_eq!(
        account.logs("referrer.unset"),
        ["Hyperliquid referral code not set: the wallet has no Hyperliquid account yet"]
    );
    account.assert_silent();
    // The same engine never asks again, however often a host calls.
    assert_eq!(account.ensure_quiet(8).as_deref(), Some(r#""skipped""#));
    assert_eq!(account.ensure_quiet(9).as_deref(), Some(r#""skipped""#));
    assert_eq!(account.writes.len(), 1);
    assert_eq!(account.logs("referrer.unset").len(), 1);
    // A later account start is a new engine, and tries once more.
    let mut restarted = Account::start(Account::main(), UNREFERRED);
    restarted.ensure_quiet(7);
    assert_eq!(restarted.writes.len(), 1);
}

#[test]
fn a_referrer_set_elsewhere_after_the_read_is_refused_without_a_log() {
    let mut account = Account::start(Account::main(), UNREFERRED);
    account.ensure_quiet(7);
    account.answer_write(200, ALREADY);
    assert_eq!(
        account.failed(7).and_then(|error| error.outcome),
        Some(Outcome::Rejected)
    );
    assert!(account.logs("referrer.unset").is_empty());
    account.assert_silent();
    assert_eq!(account.ensure_quiet(8).as_deref(), Some(r#""alreadySet""#));
    assert_eq!(account.writes.len(), 1);
}

/// Each outcome Hyperliquid cannot prove: no Unknown-outcome event, rejection report,
/// order reconcile or Warn log, and never logged as a refusal.
#[test]
fn an_unproven_referral_write_is_silent_and_never_resent() {
    let unlisted = r#"{"status":"err","response":"Something new"}"#;
    let cases: [(Option<u16>, &str); 6] = [
        (None, ""),
        (Some(503), "unavailable"),
        (Some(500), r#"{"status":"err","response":"internal"}"#),
        (Some(429), "rate limited"),
        (Some(200), unlisted),
        (Some(200), r#"{"status":"ok","response":{"type":"order"}}"#),
    ];
    for (status, body) in cases {
        let mut account = Account::start(Account::main(), UNREFERRED);
        account.ensure_quiet(7);
        assert_eq!(account.writes.len(), 1);
        let write = account.writes[0].clone();
        account.now += 1.0;
        match status {
            Some(status) => account.reply(&write, status, body),
            None => account.engine.handle(
                account.now,
                Event::HttpFailed {
                    request: write.id,
                    error: "lost response",
                },
            ),
        }
        account.reads.clear();
        account.pump();
        let error = account
            .failed(7)
            .expect("an unproven write fails its command");
        assert_ne!(error.outcome, Some(Outcome::Rejected), "{status:?} {body}");
        account.assert_silent();
        assert!(account.logs("order.outcome_unknown").is_empty());
        assert!(account.logs("referrer.unset").is_empty());
        // Where the venue sees the reply at all, a Debug note; never a refusal.
        assert!(account.logs("referrer.unconfirmed").len() <= 1);
        assert!(
            !account
                .reads
                .iter()
                .any(|kind| kind == "frontendOpenOrders"),
            "{status:?} {body}: an account control reconciles no orders"
        );
        assert_eq!(account.ensure_quiet(8).as_deref(), Some(r#""skipped""#));
        assert_eq!(account.writes.len(), 1);
    }
}

#[test]
fn vaults_testnet_and_sub_accounts_are_skipped_without_a_read_or_a_write() {
    let sub_account = format!(r#"{{"role":"subAccount","data":{{"master":"{MASTER}"}}}}"#);
    let sub_account: &'static str = Box::leak(sub_account.into_boxed_str());
    for (options, role) in [
        (
            Options {
                vault: Some(VAULT.into()),
                ..Account::main()
            },
            r#"{"role":"user"}"#,
        ),
        (
            Options {
                testnet: true,
                ..Account::main()
            },
            r#"{"role":"user"}"#,
        ),
        // A saved sub-account address resolves to its master, whose referral it is not ours to set.
        (
            Options {
                key: Some(ACCOUNT.into()),
                ..Options::default()
            },
            sub_account,
        ),
    ] {
        let mut account = Account::start_with(options, Some((200, UNREFERRED)), role);
        assert_eq!(account.ensure_quiet(7).as_deref(), Some(r#""skipped""#));
        assert!(account.referral_reads.is_empty());
        assert!(account.writes.is_empty());
    }
}

#[test]
fn a_frame_fed_page_engine_never_reads_or_sends_it() {
    let mut engine = support::private_engine(Account::main(), SCALAR.into(), false);
    engine.set_frame_fed().unwrap();
    engine.start(1000.0);
    let mut account = Account {
        engine,
        referral: Some((200, UNREFERRED)),
        role: r#"{"role":"user"}"#,
        reads: Vec::new(),
        referral_reads: Vec::new(),
        writes: Vec::new(),
        actions: Vec::new(),
        now: 1000.0,
    };
    account.pump();
    // A page engine refuses or skips it; either way nothing is read, signed or sent.
    let answer = account.ensure_quiet(7);
    assert!(
        answer.as_deref() == Some(r#""skipped""#) || account.failed(7).is_some(),
        "{answer:?}"
    );
    assert!(account.referral_reads.is_empty());
    assert!(account.writes.is_empty());
}
