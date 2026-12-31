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
    /// What startup emitted, before `actions` is cleared for the test proper.
    startup: Vec<Action>,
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
            startup: Vec::new(),
            now: 1000.0,
        };
        account.pump();
        account.startup = std::mem::take(&mut account.actions);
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

    /// `ensure_quiet` under a host's send authority (TEAL-872), as the server asks.
    fn ensure_under(&mut self, owner: u32, authority: safe_cex_engine::CommandAuthority) {
        self.now += QUIET + 1.0;
        assert!(
            self.engine
                .set_command_authority(self.now, owner, authority)
        );
        self.now -= 1.0;
        self.ensure_quiet(owner);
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

    /// Fires each timer set so far that is due by `until`, once and in order.
    fn fire_timers(&mut self, until: f64) {
        let mut fired = std::collections::HashSet::new();
        loop {
            let next = self
                .actions
                .iter()
                .filter_map(|action| match action {
                    Action::SetTimer { timer, at_ms }
                        if *at_ms <= until && !fired.contains(timer) =>
                    {
                        Some((*timer, *at_ms))
                    }
                    _ => None,
                })
                .min_by(|a, b| a.1.total_cmp(&b.1));
            let Some((timer, at)) = next else {
                self.now = self.now.max(until);
                return;
            };
            fired.insert(timer);
            self.now = self.now.max(at);
            self.engine.handle(self.now, Event::TimerFired { timer });
            self.pump();
        }
    }

    fn answer_write(&mut self, status: u16, body: &str) {
        let write = self.writes.last().cloned().expect("an exchange write");
        self.now += 1.0;
        self.reply(&write, status, body);
        self.pump();
    }

    /// One Info line's messages for `code`: never Debug, never Warn.
    fn info_logs(&self, code: &str) -> Vec<String> {
        self.actions
            .iter()
            .filter_map(|action| match action {
                Action::Notice(Notice::Event(event)) if event.code == code => {
                    assert_eq!(event.level, Level::Info, "{code}: {}", event.message);
                    Some(event.message.clone())
                }
                _ => None,
            })
            .collect()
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

    fn startup_events(&self) -> Vec<(String, String)> {
        self.startup
            .iter()
            .filter_map(|action| match action {
                Action::Notice(Notice::Event(event)) if event.level == Level::Info => {
                    Some((event.code.to_owned(), format!("{:?}", event.fields)))
                }
                _ => None,
            })
            .collect()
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
    // The one visible trace that the feature set a code, at Info.
    assert_eq!(
        account.info_logs("referrer.set"),
        ["Hyperliquid referral code set"]
    );
    assert_eq!(account.ensure_quiet(8).as_deref(), Some(r#""alreadySet""#));
    assert_eq!(account.writes.len(), 1);
}

/// A server's ask carries the resident's authority: once signing has left the resident (the
/// authority is revoked), the referral is neither signed nor sent, and never asked again.
#[test]
fn a_referral_ask_whose_authority_was_revoked_sends_nothing_and_is_never_resent() {
    use std::sync::atomic::{AtomicBool, Ordering};
    for revoked in [false, true] {
        let mut account = Account::start(Account::main(), UNREFERRED);
        let live = std::sync::Arc::new(AtomicBool::new(!revoked));
        let gate = live.clone();
        account.ensure_under(
            7,
            std::sync::Arc::new(move || {
                gate.load(Ordering::SeqCst)
                    .then(|| Box::new(()) as safe_cex_engine::AuthorityGuard)
            }),
        );
        if !revoked {
            assert_eq!(account.writes.len(), 1, "control: the resident sends it");
            continue;
        }
        assert!(account.writes.is_empty());
        assert!(
            !account
                .actions
                .iter()
                .any(|action| matches!(action, Action::Sign { .. })),
            "nothing is signed"
        );
        assert_eq!(
            account.failed(7).and_then(|error| error.outcome),
            Some(safe_cex_engine::Outcome::NotSent)
        );
        account.assert_silent();
        live.store(true, Ordering::SeqCst);
        assert_eq!(account.ensure_quiet(8).as_deref(), Some(r#""skipped""#));
        assert!(account.writes.is_empty(), "never asked again");
    }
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

/// Once out, the referral write holds the trade queue, so it has its own 2 s bound: a
/// user order placed behind a write HL never answers goes out once that bound passes.
#[test]
fn a_user_order_behind_an_unanswered_referral_write_waits_only_its_short_bound() {
    const BOUND_MS: f64 = 2_000.0;
    let mut account = Account::start(Account::main(), UNREFERRED);
    account.ensure_quiet(7);
    assert_eq!(account.writes.len(), 1);
    let sent_at = account.now;
    assert_eq!(account.writes[0].timeout_ms, Some(BOUND_MS as u32));
    account.place(1);
    assert_eq!(
        account.writes.len(),
        1,
        "the order waits behind the referral write"
    );
    account.fire_timers(sent_at + BOUND_MS - 1.0);
    assert_eq!(
        account.writes.len(),
        1,
        "still within the referral write's bound"
    );
    assert!(account.failed(7).is_none());
    // The bound passes with no answer: the write is unproven and the order goes out.
    account.fire_timers(sent_at + BOUND_MS + 1_000.0);
    let error = account
        .failed(7)
        .expect("the unanswered write fails at its bound");
    assert_ne!(error.outcome, Some(Outcome::Rejected));
    account.assert_silent();
    assert!(account.logs("referrer.unset").is_empty());
    assert_eq!(account.info_logs("referrer.unconfirmed").len(), 1);
    assert_eq!(
        account.writes.len(),
        2,
        "the user's order goes out after the bound"
    );
    assert_eq!(action(&account.writes[1])["type"], "order");
    assert_eq!(account.writes[1].timeout_ms, Some(20_000));
    assert_eq!(account.ensure_quiet(8).as_deref(), Some(r#""skipped""#));
    let referrals = account
        .writes
        .iter()
        .filter(|write| action(write)["type"] == "setReferrer")
        .count();
    assert_eq!(referrals, 1, "never resent");
}

/// Review of #4501: a user write the engine itself seals (a 5xx it never shows the venue)
/// still counts as trading, so the referral waits a full quiet window after it, behind any
/// retry the caller makes, instead of going out in the gap.
#[test]
fn a_user_write_the_engine_sealed_restarts_the_quiet_window() {
    let mut account = Account::start(Account::main(), UNREFERRED);
    account.now += QUIET;
    account.place(1);
    assert_eq!(account.writes.len(), 1);
    // HL answers after more than the quiet window, and the engine seals the write itself.
    let order = account.writes[0].clone();
    account.now += QUIET + 1_000.0;
    account.reply(&order, 503, "unavailable");
    account.pump();
    assert_eq!(account.ensure(7).as_deref(), Some(r#""pending""#));
    assert_eq!(
        account.writes.len(),
        1,
        "no referral right after the sealed write"
    );
    // Control: a full quiet window later it goes out.
    account.ensure_quiet(8);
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
    let cases: [(Option<u16>, &str); 5] = [
        (None, ""),
        (Some(503), "unavailable"),
        (Some(500), r#"{"status":"err","response":"internal"}"#),
        (Some(429), "rate limited"),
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
        // One Info note for every unproven outcome; never a refusal.
        assert_eq!(
            account.info_logs("referrer.unconfirmed").len(),
            1,
            "{status:?} {body}"
        );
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
        startup: Vec::new(),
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

/// A refusal Hyperliquid words in a way we have not listed (a new eligibility rule, say)
/// stays visible at Info with its own words, once per engine, and is never resent.
#[test]
fn an_unlisted_refusal_is_logged_once_with_the_venue_words() {
    let mut account = Account::start(Account::main(), UNREFERRED);
    account.ensure_quiet(7);
    account.answer_write(200, r#"{"status":"err","response":"Something new"}"#);
    assert!(account.failed(7).is_some());
    assert_eq!(
        account.logs("referrer.unset"),
        ["Hyperliquid referral code not set: Something new"]
    );
    account.assert_silent();
    assert_eq!(account.ensure_quiet(8).as_deref(), Some(r#""skipped""#));
    assert_eq!(account.writes.len(), 1);
    assert_eq!(account.logs("referrer.unset").len(), 1);
}

#[test]
fn a_failed_referral_read_is_logged_at_info() {
    let account = Account::start_with(
        Account::main(),
        Some((500, r#"{"referredBy":null}"#)),
        r#"{"role":"user"}"#,
    );
    let failed: Vec<_> = account
        .startup_events()
        .into_iter()
        .filter(|(code, fields)| code == "request.failed" && fields.contains("referral"))
        .collect();
    assert_eq!(failed.len(), 1, "{failed:?}");
}

/// A signer that can sign but not inline: the box's COSIGNED browser link, or any device.
/// It counts every signature it is asked for, as a person's device would see them.
struct Device(
    safe_cex_engine::signing::Provider,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
);
impl safe_cex_engine::signing::Signer for Device {
    fn sign(
        &self,
        request: safe_cex_engine::signing::SignRequest,
    ) -> safe_cex_engine::signing::SignFuture {
        self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.0.sign(request)
    }
    fn can_sign(
        &self,
        key: &safe_cex_engine::signing::KeyRef,
        algorithm: safe_cex_engine::signing::Algorithm,
    ) -> safe_cex_engine::signing::Capability {
        self.0.can_sign(key, algorithm)
    }
    fn owned_public_address_capability(&self) -> safe_cex_engine::signing::Capability {
        self.0.owned_public_address_capability()
    }
    fn create_public_address_setup(
        &self,
        request: safe_cex_engine::signing::SignRequest,
    ) -> Option<Box<dyn safe_cex_engine::signing::OwnedSetupExecution>> {
        self.0.create_public_address_setup(request)
    }
}

fn remote_account(device: bool) -> (Account, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    let asked = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (provider, identities) = support::agent(&support::test_agent_secret(SCALAR));
    let mut engine = safe_cex_engine::test_support::seeded_engine(Hyperliquid::new(Options {
        credentials: identities.primary.clone(),
        ..Account::main()
    }));
    if device {
        engine
            .set_signer(Some(std::sync::Arc::new(Device(provider, asked.clone()))))
            .unwrap();
    } else {
        // The browser `remoteSigner`/`payloadSigner` shape: the host signs Action::Sign.
        engine.set_signer(None).unwrap();
        engine
            .set_host_algorithms(Some(vec![
                safe_cex_engine::signing::Algorithm::Secp256k1Digest,
            ]))
            .unwrap();
    }
    engine.set_identities(identities).unwrap();
    let _ = engine.initialize_address_nonce(999.0);
    engine.set_log_level(Level::Debug);
    engine.start(1000.0);
    let mut account = Account {
        engine,
        referral: Some((200, UNREFERRED)),
        role: r#"{"role":"user"}"#,
        reads: Vec::new(),
        referral_reads: Vec::new(),
        writes: Vec::new(),
        actions: Vec::new(),
        startup: Vec::new(),
        now: 1000.0,
    };
    account.pump();
    account.actions.clear();
    (account, asked)
}

/// The one gate every host reaches (safe-cex, the server, any other): an engine whose
/// signature a person's device would give never reads the record or asks for one.
#[test]
fn a_remote_signer_is_never_asked_to_sign_the_referral() {
    for device in [true, false] {
        let (mut account, asked) = remote_account(device);
        assert!(account.referral_reads.is_empty(), "device={device}");
        assert_eq!(
            account.ensure_quiet(7).as_deref(),
            Some(r#""skipped""#),
            "device={device}"
        );
        assert!(account.writes.is_empty(), "device={device}");
        assert!(
            !account
                .actions
                .iter()
                .any(|action| matches!(action, Action::Sign { .. })),
            "device={device}: no signature was asked for"
        );
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 0);
    }
    // The gate is about who signs, not a broken signer: the same device passes the user's
    // order through signing admission to its identity receipt. (Its asynchronous signature
    // is polled by the native host, outside this sans-I/O harness.)
    let (mut account, _) = remote_account(true);
    account.ensure_quiet(7);
    account.place(1);
    assert!(
        account.actions.iter().any(|action| matches!(
            action,
            Action::Notice(Notice::CommandProgress { command: 1, receipts }) if !receipts.is_empty()
        )),
        "the device signer admits the user's own order"
    );
    assert!(account.failed(1).is_none());
}

/// The box's COSIGNED `EngineSigner` follows its installed provider: a browser link, then
/// the resident key once the account is upgraded to DELEGATED in place.
struct Switchable(
    safe_cex_engine::signing::Provider,
    std::sync::Arc<std::sync::atomic::AtomicBool>,
);
impl safe_cex_engine::signing::Signer for Switchable {
    fn sign(
        &self,
        request: safe_cex_engine::signing::SignRequest,
    ) -> safe_cex_engine::signing::SignFuture {
        self.0.sign(request)
    }
    fn can_sign(
        &self,
        key: &safe_cex_engine::signing::KeyRef,
        algorithm: safe_cex_engine::signing::Algorithm,
    ) -> safe_cex_engine::signing::Capability {
        self.0.can_sign(key, algorithm)
    }
    fn immediate(&self) -> bool {
        self.1.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn sign_ready(
        &self,
        request: &safe_cex_engine::signing::SignRequest,
    ) -> Option<Result<safe_cex_engine::signing::SignResult, safe_cex_engine::signing::SignError>>
    {
        self.immediate()
            .then(|| self.0.sign_ready(request))
            .flatten()
    }
    fn owned_public_address_capability(&self) -> safe_cex_engine::signing::Capability {
        self.0.owned_public_address_capability()
    }
    fn create_public_address_setup(
        &self,
        request: safe_cex_engine::signing::SignRequest,
    ) -> Option<Box<dyn safe_cex_engine::signing::OwnedSetupExecution>> {
        self.0.create_public_address_setup(request)
    }
}

/// A COSIGNED account switched in place to DELEGATED: the read skipped at start runs on
/// the first ask that finds the engine signing for itself, the code is set once, and a
/// later switch back and forth never sets it again.
#[test]
fn an_account_switched_in_place_to_its_own_key_reads_then_sets_the_code_once() {
    let local = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let (provider, identities) = support::agent(&support::test_agent_secret(SCALAR));
    let mut engine = safe_cex_engine::test_support::seeded_engine(Hyperliquid::new(Options {
        credentials: identities.primary.clone(),
        ..Account::main()
    }));
    engine
        .set_signer(Some(std::sync::Arc::new(Switchable(
            provider,
            local.clone(),
        ))))
        .unwrap();
    engine.set_identities(identities).unwrap();
    // The agent address was bound when the link was set up; the browser signs from here.
    engine.initialize_address_nonce(999.0).unwrap();
    local.store(false, std::sync::atomic::Ordering::SeqCst);
    engine.set_log_level(Level::Debug);
    engine.start(1000.0);
    let mut account = Account {
        engine,
        referral: Some((200, UNREFERRED)),
        role: r#"{"role":"user"}"#,
        reads: Vec::new(),
        referral_reads: Vec::new(),
        writes: Vec::new(),
        actions: Vec::new(),
        startup: Vec::new(),
        now: 1000.0,
    };
    account.pump();
    assert!(
        account.referral_reads.is_empty(),
        "a browser-signed start reads nothing"
    );
    assert_eq!(account.ensure_quiet(6).as_deref(), Some(r#""skipped""#));
    local.store(true, std::sync::atomic::Ordering::SeqCst);
    // The first ask after the switch reads the record, under bootstrap's admission.
    assert_eq!(account.ensure(7).as_deref(), Some(r#""pending""#));
    assert_eq!(account.referral_reads, [ACCOUNT]);
    assert!(account.writes.is_empty());
    account.ensure_quiet(8);
    assert_eq!(account.writes.len(), 1);
    assert_eq!(
        action(&account.writes[0]),
        serde_json::json!({"type": "setReferrer", "code": "TEALSTREET"})
    );
    account.answer_write(200, OK);
    assert_eq!(account.done(8).as_deref(), Some(r#""set""#));
    assert_eq!(
        account.info_logs("referrer.set"),
        ["Hyperliquid referral code set"]
    );
    account.assert_silent();
    // Returned to the browser, then upgraded again: nothing more is read or sent.
    local.store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(account.ensure_quiet(9).as_deref(), Some(r#""skipped""#));
    local.store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(account.ensure_quiet(10).as_deref(), Some(r#""alreadySet""#));
    assert_eq!(account.referral_reads.len(), 1);
    assert_eq!(account.writes.len(), 1);
}
