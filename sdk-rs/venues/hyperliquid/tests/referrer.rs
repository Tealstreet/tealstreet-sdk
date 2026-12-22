//! `ensureReferrer` sets Tealstreet's referral code once per account start, only
//! where the master has none. Reply bodies are Hyperliquid's own mainnet answers
//! (2026-12-22): an agent-signed setReferrer acts on its master account.
mod support;
use safe_cex_engine::{Action, Engine, ErrorKind, Event, HttpRequest, Notice, Outcome, Response};
use safe_cex_venue_hyperliquid::{Hyperliquid, Options};
use support::prepared_now;

const SCALAR: &str = "0x1111111111111111111111111111111111111111111111111111111111111111";
const ACCOUNT: &str = "0x0000000000000000000000000000000000000002";
const VAULT: &str = "0x0000000000000000000000000000000000000003";
const OK: &str = r#"{"status":"ok","response":{"type":"default"}}"#;
const UNREFERRED: &str =
    r#"{"referredBy":null,"cumVlm":"0.0","referrerState":{"stage":"needToTrade"}}"#;
const REFERRED: &str = r#"{"referredBy":{"referrer":"0xb2f44d7297312f52e599591b0038d702d3248c3e","code":"TEALSTREET"},"cumVlm":"33640.77"}"#;
const MISSING: &str = r#"{"status":"err","response":"User or API Wallet 0x18107ab3c392892b39ae75f102f7a4b3aa5d2ae8 does not exist."}"#;
const ALREADY: &str = r#"{"status":"err","response":"Referrer already set"}"#;

struct Account {
    engine: Engine<Hyperliquid>,
    referral: &'static str,
    referral_reads: Vec<String>,
    writes: Vec<HttpRequest>,
    actions: Vec<Action>,
    now: f64,
}

impl Account {
    fn start(options: Options, referral: &'static str) -> Self {
        let mut engine = support::private_engine(options, SCALAR.into(), false);
        engine.start(1000.0);
        let mut account = Self {
            engine,
            referral,
            referral_reads: Vec::new(),
            writes: Vec::new(),
            actions: Vec::new(),
            now: 1000.0,
        };
        account.pump();
        account.actions.clear();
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
                let body = match value["type"].as_str().unwrap() {
                    "referral" => {
                        self.referral_reads
                            .push(value["user"].as_str().unwrap().into());
                        self.referral
                    }
                    "metaAndAssetCtxs" => support::META,
                    "perpDexs" => "[null]",
                    "userFees" => r#"{"userCrossRate":"0.0002","userAddRate":"0.00005"}"#,
                    "userAbstraction" => r#""disabled""#,
                    "maxBuilderFee" => "30",
                    "clearinghouseState" => support::STATE,
                    "frontendOpenOrders" => "[]",
                    "spotClearinghouseState" => r#"{"balances":[]}"#,
                    "spotMeta" => r#"{"universe":[],"tokens":[]}"#,
                    _ => continue,
                };
                self.reply(&request, 200, body);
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

    fn ensure(&mut self, owner: u32) {
        let json = format!(r#"{{"op":"ensureReferrer","command":{owner}}}"#);
        let command = safe_cex_engine::command::decode_command(&json).unwrap();
        self.now += 1.0;
        self.engine.handle(self.now, Event::Command(command));
        self.pump();
    }

    fn answer_write(&mut self, body: &str) {
        let write = self.writes.last().cloned().expect("a setReferrer write");
        self.now += 1.0;
        self.reply(&write, 200, body);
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

    fn failed(&self, owner: u32) -> Option<Outcome> {
        let error = self.actions.iter().find_map(|action| match action {
            Action::Notice(Notice::CommandFailed { command, error }) if *command == owner => {
                Some(error)
            }
            _ => None,
        })?;
        // A wallet without a deposit is not a bad key: never an auth failure.
        assert_eq!(error.kind, Some(ErrorKind::Rejected), "{}", error.message);
        error.outcome
    }

    fn unset_logs(&self) -> Vec<String> {
        self.actions
            .iter()
            .filter_map(|action| match action {
                Action::Notice(Notice::Event(event)) if event.code == "referrer.unset" => {
                    Some(event.message.clone())
                }
                _ => None,
            })
            .collect()
    }
}

fn action(write: &HttpRequest) -> serde_json::Value {
    let body: serde_json::Value = serde_json::from_str(write.body.as_deref().unwrap()).unwrap();
    assert!(body["signature"]["r"].as_str().unwrap().starts_with("0x"));
    assert!(body.get("vaultAddress").is_none());
    body["action"].clone()
}

#[test]
fn both_products_advertise_the_referrer_action() {
    for venue in [
        Hyperliquid::new(Options::default()),
        Hyperliquid::new_spot(Options::default()),
    ] {
        let record = serde_json::to_value(safe_cex_engine::Venue::capabilities(&venue)).unwrap();
        assert_eq!(record["referrer"], true);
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
    account.ensure(7);
    assert_eq!(account.done(7).as_deref(), Some(r#""alreadySet""#));
    assert!(account.writes.is_empty());
}

#[test]
fn an_unreferred_account_gets_the_tealstreet_code_once() {
    let mut account = Account::start(Account::main(), UNREFERRED);
    account.ensure(7);
    assert_eq!(account.writes.len(), 1);
    assert_eq!(
        action(&account.writes[0]),
        serde_json::json!({"type": "setReferrer", "code": "TEALSTREET"})
    );
    account.answer_write(OK);
    assert_eq!(account.done(7).as_deref(), Some(r#""set""#));
    assert!(account.unset_logs().is_empty());
    account.ensure(8);
    assert_eq!(account.done(8).as_deref(), Some(r#""alreadySet""#));
    assert_eq!(account.writes.len(), 1);
}

#[test]
fn a_wallet_hyperliquid_does_not_know_yet_is_retried_on_the_next_start_only() {
    let mut account = Account::start(Account::main(), UNREFERRED);
    account.ensure(7);
    account.answer_write(MISSING);
    assert_eq!(account.failed(7), Some(Outcome::Rejected));
    assert_eq!(
        account.unset_logs(),
        ["Hyperliquid referral code not set: the wallet has no Hyperliquid account yet"]
    );
    // The same engine never asks again, however often a host calls.
    account.ensure(8);
    account.ensure(9);
    assert_eq!(account.done(8).as_deref(), Some(r#""skipped""#));
    assert_eq!(account.done(9).as_deref(), Some(r#""skipped""#));
    assert_eq!(account.writes.len(), 1);
    assert_eq!(account.unset_logs().len(), 1);
    // A later account start is a new engine, and tries once more.
    let mut restarted = Account::start(Account::main(), UNREFERRED);
    restarted.ensure(7);
    assert_eq!(restarted.writes.len(), 1);
}

#[test]
fn a_referrer_set_elsewhere_after_the_read_is_refused_by_hyperliquid_without_a_log() {
    let mut account = Account::start(Account::main(), UNREFERRED);
    account.ensure(7);
    account.answer_write(ALREADY);
    assert_eq!(account.failed(7), Some(Outcome::Rejected));
    assert!(account.unset_logs().is_empty());
    account.ensure(8);
    assert_eq!(account.done(8).as_deref(), Some(r#""alreadySet""#));
    assert_eq!(account.writes.len(), 1);
}

#[test]
fn an_unanswered_read_still_sends_and_lets_hyperliquid_decide() {
    let mut account = Account::start(Account::main(), "not json");
    account.ensure(7);
    assert_eq!(account.writes.len(), 1);
    account.answer_write(ALREADY);
    assert_eq!(account.failed(7), Some(Outcome::Rejected));
    assert!(account.unset_logs().is_empty());
}

#[test]
fn vaults_and_testnet_are_skipped_without_a_read_or_a_write() {
    for options in [
        Options {
            vault: Some(VAULT.into()),
            ..Account::main()
        },
        Options {
            testnet: true,
            ..Account::main()
        },
    ] {
        let mut account = Account::start(options, UNREFERRED);
        account.ensure(7);
        assert_eq!(account.done(7).as_deref(), Some(r#""skipped""#));
        assert!(account.referral_reads.is_empty());
        assert!(account.writes.is_empty());
    }
}
