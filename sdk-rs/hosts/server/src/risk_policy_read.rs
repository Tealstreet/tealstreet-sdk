//! The server reads a user's risk policy itself, from the web app's box route, so a change reaches
//! a DELEGATED account with no client connected. Contract: DESIGN.md "The server reads the policy
//! itself". Nothing here polls: a read follows the router's word of a change, an account that
//! starts, a client that joins, or a client whose report differs from what was read.
use crate::accounts::{Account, Registry};
use crate::envelope::RiskPolicy;
use crate::farthest_brackets::{Transport, http_transport, parse_config};
use crate::resident_auto_stop::Delivery;
use crate::state::Log;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::Instant;

pub const URL_ENV: &str = "TEALSTREET_RISK_POLICY_URL";
/// Its own key: whoever holds it can read any user's risk settings, which no other key of this
/// server may.
pub const TOKEN_ENV: &str = "TEALSTREET_RISK_POLICY_TOKEN";
/// The header the router sets on an upgrade: the newest revision it gave out for the user.
pub const REVISION_HEADER: &str = "X-Tealstreet-Risk-Revision";
/// More users than any server sees between two restarts.
const MAX_USERS: usize = 65_536;
const MAX_REVISION: u64 = 9_007_199_254_740_991;
const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// One user's accounts with Auto SL's records.
const RESPONSE_MAX: usize = 2 * 1024 * 1024;
/// The revision is given out before the save, so the first read may still find the older one.
const FIRST_RETRY: Duration = Duration::from_millis(250);
const LAST_RETRY: Duration = Duration::from_secs(10);
/// Between two tries once the accounts were told (`GIVE_UP_AFTER`).
const OUTAGE_RETRY: Duration = Duration::from_secs(60);
/// Reads that fail this long leave the policy unknown (`AlgoInput::RiskPolicyUnread`). Reads that
/// work and show no save for this long mean that it never landed.
const GIVE_UP_AFTER: Duration = Duration::from_secs(60);
/// One more look after a save that never landed.
const LATE_LOOK_AFTER: Duration = Duration::from_secs(5 * 60);
/// How long the router's message waits for its answer to be final.
const ANSWER_WAIT: Duration = Duration::from_secs(3);

#[derive(Deserialize)]
struct Answer {
    revision: u64,
    accounts: HashMap<String, AccountAnswer>,
}

/// What a page reports for the account (`riskPolicyDelivery.ts` `AccountRiskPolicy`), from the same
/// function.
#[derive(Clone, Deserialize, PartialEq)]
struct AccountAnswer {
    mode: Value,
    records: Option<Records>,
    #[serde(default)]
    unsendable: bool,
    /// False where the stored settings hold nothing under this name. It may be an account the trader
    /// renamed, so its empty records prove nothing.
    #[serde(default = "yes")]
    named: bool,
}

fn yes() -> bool {
    true
}

#[derive(Clone, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct Records {
    planned_stops: Value,
    frozen: Value,
    excluded: Value,
    owned: Value,
}

impl AccountAnswer {
    /// What the account's resident takes. `None` where Auto SL is on and the trader's records cannot
    /// be read, since a stop could go where the trader keeps Auto SL out. Off places none, so it
    /// needs no records, and the account keeps those it has.
    fn delivery(&self, label: &str, resident: &str, revision: u64) -> Option<Delivery> {
        let on = self.mode["enabled"].as_bool()? && self.mode["autoStopLoss"].as_bool()?;
        let report = |records: Records| RiskPolicy {
            account_name: label.to_owned(),
            instance_id: None,
            revision,
            mode: self.mode.clone(),
            unsendable: false,
            planned_stops: records.planned_stops,
            frozen: records.frozen,
            excluded: records.excluded,
            owned: records.owned,
            lease: None,
        };
        let read = (self.records.clone()).filter(|_| self.named && !self.unsendable);
        // `mode_only`: a record is no object, or a row of it does not parse.
        let whole = read.map(|records| report(records).delivery(resident));
        if let Some(whole) = whole.filter(|delivery| !delivery.mode_only) {
            return Some(whole);
        }
        if on && self.named {
            return None;
        }
        let mut mode = report(Records::empty()).delivery(resident);
        mode.keeps_records = true;
        Some(mode)
    }
}

impl Records {
    fn empty() -> Self {
        let none = || json!({});
        Self {
            planned_stops: none(),
            frozen: none(),
            excluded: none(),
            owned: none(),
        }
    }
}

#[derive(Default)]
struct User {
    /// The newest revision the router named.
    due: u64,
    /// The newest one the stored policy was read at.
    read: u64,
    /// `due` was named and never saved, as far as a minute of reads can tell.
    unsaved: u64,
    /// Raised by each reason to read, so that one which comes during a read starts another.
    asks: u64,
    running: bool,
    wake: Arc<Notify>,
    /// What the last read said per account, to know a client's report that differs.
    told: HashMap<String, (u64, AccountAnswer)>,
    /// The last read brought nothing usable for some account.
    failed: bool,
    /// Accounts told so (`AlgoInput::RiskPolicyUnread`), for the next read to end it.
    unread: HashSet<String>,
    /// The name the last client knew each account by (`registry_name`), and the order they came in.
    labels: HashMap<String, (String, u64)>,
}

impl User {
    /// The name to read an account by: the one its last client used. Where another account's client
    /// used the same one later, it is that account's now, and nothing of it may reach this one: this
    /// one is asked for by a name no settings hold, which brings the mode alone.
    fn label(&self, account: &Account, accounts: &[Arc<Account>]) -> String {
        let of = |account: &Account| {
            let claimed = self.labels.get(account.registry_name()).cloned();
            claimed.unwrap_or_else(|| (account.name.clone(), 0))
        };
        let (label, at) = of(account);
        let others = accounts
            .iter()
            .filter(|other| !std::ptr::eq(&***other, account));
        let taken = others
            .map(|other| of(other))
            .any(|(other, later)| other == label && later >= at);
        if taken {
            return account.notify_scope().account_digest;
        }
        label
    }

    fn settled(&self) -> bool {
        self.due <= self.read.max(self.unsaved)
    }
}

/// The body of `/proof/risk-policy`. Without a revision something changed that raises none: an
/// exclusion, a planned stop or the ownership record.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Notice {
    pub user_id: String,
    pub revision: Option<u64>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Told {
    /// Every account of the user here acts on the newest stored policy.
    pub applied: bool,
    /// The newest revision read, 0 if none: never one that was only named.
    pub revision: u64,
    /// The user's DELEGATED accounts on this server.
    pub accounts: usize,
}

#[derive(Default)]
pub struct PolicyReads {
    transport: Option<Transport>,
    /// `URL_ENV` is set and cannot be used.
    misconfigured: bool,
    /// The newest revision the router named per user, with or without an account here: a user who
    /// moved to this server may have saved it while nothing of theirs ran here.
    named: Mutex<HashMap<String, u64>>,
    users: Mutex<HashMap<String, User>>,
    /// Reads that were answered, and those that were not, since the server started.
    done: AtomicU64,
    failed: AtomicU64,
}

impl PolicyReads {
    /// Unset, the server learns the policy from clients alone, as before. So it does where the
    /// setting is no use: this server holds customers' stops, and nothing here is worth not starting.
    pub fn from_env() -> Self {
        let var = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
        let reads = Self::parse(var(URL_ENV).as_deref(), var(TOKEN_ENV).as_deref());
        if reads.misconfigured {
            Log::error_line(&format!(
                "{URL_ENV} is set, but it is not https (or loopback http) or {TOKEN_ENV} is missing: risk settings are not read, and a change reaches an account only through a connected client"
            ));
        }
        reads
    }

    pub fn parse(url: Option<&str>, token: Option<&str>) -> Self {
        if url.is_none() {
            return Self::default();
        }
        let transport = parse_config(url, token)
            .and_then(|(url, token)| http_transport(url, &token, RESPONSE_MAX));
        transport.map_or_else(
            || Self {
                misconfigured: true,
                ..Self::default()
            },
            Self::new,
        )
    }

    fn count(&self, answered: bool) {
        let count = if answered { &self.done } else { &self.failed };
        count.fetch_add(1, Ordering::Relaxed);
    }

    /// For `GET /metrics`, so that somebody hears of a read that goes on failing. Counts only.
    pub fn metrics(&self, registry: &Registry) -> String {
        // The accounts are looked up without the lock: others take the two in the other order.
        let unread: Vec<(String, HashSet<String>)> = (self.users.lock().unwrap().iter())
            .filter(|(_, state)| !state.unread.is_empty())
            .map(|(user, state)| (user.clone(), state.unread.clone()))
            .collect();
        let here = |(user, names): &(String, HashSet<String>)| {
            let accounts = registry.delegated_accounts(user);
            (accounts.iter())
                .filter(|account| names.contains(account.registry_name()))
                .count()
        };
        let unread: usize = unread.iter().map(here).sum();
        let (done, failed) = (&self.done, &self.failed);
        let [done, failed] = [done, failed].map(|count| count.load(Ordering::Relaxed));
        let states = ["on", "off", "misconfigured"].map(|state| {
            let is = u8::from(state == self.state());
            format!("exchange_server_risk_policy_read_state{{state=\"{state}\"}} {is}\n")
        });
        format!(
            "# HELP exchange_server_risk_policy_read_state Whether this server reads risk settings itself.\n\
             # TYPE exchange_server_risk_policy_read_state gauge\n{}\
             # HELP exchange_server_risk_policy_reads_total Reads of a user's risk settings, by whether they were answered.\n\
             # TYPE exchange_server_risk_policy_reads_total counter\n\
             exchange_server_risk_policy_reads_total{{result=\"ok\"}} {done}\n\
             exchange_server_risk_policy_reads_total{{result=\"failed\"}} {failed}\n\
             # HELP exchange_server_risk_policy_unread_accounts Accounts here whose settings could not be read for a minute.\n\
             # TYPE exchange_server_risk_policy_unread_accounts gauge\n\
             exchange_server_risk_policy_unread_accounts {unread}\n",
            states.concat()
        )
    }

    /// For `/health`, which it never turns red.
    pub fn state(&self) -> &'static str {
        match (self.on(), self.misconfigured) {
            (true, _) => "on",
            (false, true) => "misconfigured",
            (false, false) => "off",
        }
    }

    pub fn new(transport: Transport) -> Self {
        Self {
            transport: Some(transport),
            ..Self::default()
        }
    }

    pub fn on(&self) -> bool {
        self.transport.is_some()
    }

    pub fn named(&self, user: &str, revision: u64) -> u64 {
        let mut named = self.named.lock().unwrap();
        if let Some(held) = named.get_mut(user) {
            *held = revision.min(MAX_REVISION).max(*held);
            return *held;
        }
        if revision > 0 && named.len() < MAX_USERS {
            named.insert(user.to_owned(), revision.min(MAX_REVISION));
        }
        revision.min(MAX_REVISION)
    }

    /// Reads the user's policy, and until it shows `revision` if one is named. Does nothing where
    /// the user has no DELEGATED account here: nothing would act on it.
    pub fn ask(&self, registry: &Arc<Registry>, user: &str, revision: Option<u64>) {
        self.ask_after(registry, user, revision, |_| true);
    }

    /// A client joined the account, which it knows as `label`.
    pub(crate) fn joined(&self, registry: &Arc<Registry>, account: &Account, label: &str) {
        self.ask_after(registry, &account.user, None, |state| {
            state.claim(account, label);
            true
        });
    }

    /// A client's report decides nothing against the stored row: one that says other than the last
    /// read starts a new one, which finds what the client saved, or corrects what it had wrong.
    /// Called before the account takes the report: a read already out is then not handed over it.
    pub(crate) fn reported(
        &self,
        registry: &Arc<Registry>,
        account: &Account,
        report: &RiskPolicy,
    ) {
        self.ask_after(registry, &account.user, None, |state| {
            state.claim(account, &report.account_name);
            let told = state.told.get(&report.account_name);
            told.is_none_or(|(revision, told)| {
                *revision != report.revision
                    || told.mode != report.mode
                    || told.records.as_ref().is_none_or(|records| {
                        records.planned_stops != report.planned_stops
                            || records.frozen != report.frozen
                            || records.excluded != report.excluded
                            || records.owned != report.owned
                    })
            })
        });
    }

    fn ask_after(
        &self,
        registry: &Arc<Registry>,
        user: &str,
        revision: Option<u64>,
        wanted: impl FnOnce(&mut User) -> bool,
    ) {
        if !self.on() {
            return;
        }
        let due = self.named(user, revision.unwrap_or(0));
        if registry.delegated_accounts(user).is_empty() {
            return;
        }
        let mut users = self.users.lock().unwrap();
        let state = users.entry(user.to_owned()).or_default();
        state.due = state.due.max(due);
        if !wanted(state) {
            return;
        }
        state.asks += 1;
        if std::mem::replace(&mut state.running, true) {
            state.wake.notify_one();
            return;
        }
        let wake = state.wake.clone();
        drop(users);
        tokio::spawn(read_until_settled(
            Arc::downgrade(registry),
            user.to_owned(),
            wake,
        ));
    }

    /// The router's message. Waits a little so that the usual answer is the final one; the router
    /// asks again while it is not.
    pub async fn notice(&self, registry: &Arc<Registry>, notice: &Notice) -> Told {
        self.ask(registry, &notice.user_id, notice.revision);
        let until = Instant::now() + ANSWER_WAIT;
        loop {
            let told = self.told(registry, &notice.user_id);
            if told.applied || Instant::now() >= until {
                return told;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn told(&self, registry: &Registry, user: &str) -> Told {
        let accounts = registry.delegated_accounts(user);
        let users = self.users.lock().unwrap();
        let state = users.get(user);
        let read = state.is_some_and(|state| state.settled() && !state.running && !state.failed);
        let taken = |account: &Arc<Account>| !account.running.risk_policy_in_transit();
        Told {
            // Nobody here acts on any policy, or everybody on the one just read.
            applied: accounts.is_empty() || read && accounts.iter().all(taken),
            revision: state.map_or(0, |state| state.read),
            accounts: accounts.len(),
        }
    }

    async fn read(&self, user: &str, names: Vec<String>) -> Result<Answer, Failed> {
        let transport = self.transport.as_ref().ok_or("off")?;
        let body = json!({ "userId": user, "accounts": names });
        let send = transport(body.to_string().into_bytes(), READ_TIMEOUT);
        let (status, body) = (tokio::time::timeout(READ_TIMEOUT, send).await)
            .map_err(|_| "timeout")?
            .map_err(|()| "transport")?;
        if status == 429 {
            return Err(Failed::Limited(limited_for(user, &body)));
        }
        if status != 200 {
            return Err("status".into());
        }
        let answer: Answer = serde_json::from_slice(&body).map_err(|_| "malformed")?;
        (answer.revision <= MAX_REVISION)
            .then_some(answer)
            .ok_or("malformed".into())
    }
}

/// Why a read brought nothing.
#[derive(Clone, Copy)]
enum Failed {
    /// As the log names it.
    Why(&'static str),
    /// The web app takes no more reads of this server until then.
    Limited(Duration),
}

impl From<&'static str> for Failed {
    fn from(why: &'static str) -> Self {
        Self::Why(why)
    }
}

/// A minute where a 429 does not say, and never longer, as the trader is told by then. Every user of a server
/// is refused at once, so each comes back at its own moment of the next few seconds.
fn limited_for(user: &str, retry_after: &[u8]) -> Duration {
    let seconds = std::str::from_utf8(retry_after).ok();
    let seconds = seconds.and_then(|text| text.trim().parse().ok());
    let after = seconds.map_or(OUTAGE_RETRY, Duration::from_secs);
    let spread = user.bytes().fold(0u64, |sum, byte| {
        sum.wrapping_mul(31).wrapping_add(byte.into())
    });
    after.min(OUTAGE_RETRY) + Duration::from_millis(spread % 5_000)
}

impl User {
    fn claim(&mut self, account: &Account, label: &str) {
        let last = self.labels.values().map(|(_, at)| *at).max().unwrap_or(0);
        let held = self.labels.get(account.registry_name());
        if held.is_none_or(|(held, at)| held != label || *at < last) {
            let claim = (label.to_owned(), last + 1);
            self.labels
                .insert(account.registry_name().to_owned(), claim);
        }
    }
}

/// Hands each account its policy, and names those it brought nothing usable for. Under the lock of
/// `PolicyReads::users`, so that no reason to read again comes in between.
fn hand_over(accounts: &[(Arc<Account>, String)], answer: &Answer) -> HashSet<String> {
    let mut failed = HashSet::new();
    for (account, label) in accounts {
        let newer = (account.running.automation_risk_policy())
            .is_some_and(|(reported, _)| reported > answer.revision);
        if newer {
            continue;
        }
        let told = answer.accounts.get(label);
        match told.and_then(|told| told.delivery(label, &account.name, answer.revision)) {
            Some(delivery) => {
                account.deliver_risk_policy(delivery);
            }
            None => {
                failed.insert(account.registry_name().to_owned());
            }
        }
    }
    failed
}

async fn read_until_settled(registry: Weak<Registry>, user: String, wake: Arc<Notify>) {
    // Since when each account's reads bring nothing usable, and which of them were told.
    let mut failing: HashMap<String, Instant> = HashMap::new();
    let mut unread: HashSet<String> = {
        let held = registry.upgrade();
        let mut users = held
            .as_ref()
            .map(|held| held.policy_reads.users.lock().unwrap());
        let state = users.as_mut().and_then(|users| users.get_mut(&user));
        state.map(|state| state.unread.clone()).unwrap_or_default()
    };
    let mut retry = FIRST_RETRY;
    // Since when reads work and do not show the revision that is due, and which one that is.
    let mut waiting: Option<(Instant, u64)> = None;
    loop {
        let Some(registry) = registry.upgrade() else {
            return;
        };
        let reads = &registry.policy_reads;
        let asks = (reads.users.lock().unwrap().get(&user)).map_or(0, |state| state.asks);
        let accounts = registry.delegated_accounts(&user);
        let accounts: Vec<(Arc<Account>, String)> = {
            let mut users = reads.users.lock().unwrap();
            let Some(state) = users.get(&user) else {
                return;
            };
            if accounts.is_empty() {
                if state.asks != asks {
                    continue; // one started since
                }
                // The next account reads as it starts.
                users.remove(&user);
                return;
            }
            let labels = accounts
                .iter()
                .map(|account| state.label(account, &accounts));
            accounts.iter().cloned().zip(labels).collect()
        };
        let names: BTreeSet<String> = accounts.iter().map(|(_, label)| label.clone()).collect();
        let answer = reads.read(&user, names.into_iter().collect()).await;
        reads.count(answer.is_ok());
        let now = Instant::now();
        let pause = {
            let mut users = reads.users.lock().unwrap();
            let Some(state) = users.get_mut(&user) else {
                return;
            };
            if answer.is_ok() && state.asks != asks {
                continue; // something changed meanwhile, and what was read may be from before it
            }
            let (failed, why) = match &answer {
                Ok(answer) => {
                    state.read = state.read.max(answer.revision);
                    state.told = (answer.accounts.iter())
                        .map(|(name, told)| (name.clone(), (answer.revision, told.clone())))
                        .collect();
                    (hand_over(&accounts, answer), "records")
                }
                Err(why) => {
                    let all = accounts.iter().map(|(account, _)| account.registry_name());
                    let why = match why {
                        Failed::Why(why) => why,
                        Failed::Limited(_) => "limit",
                    };
                    (all.map(str::to_owned).collect(), why)
                }
            };
            state.failed = !failed.is_empty();
            failing.retain(|name, _| failed.contains(name));
            for (account, _) in &accounts {
                let name = account.registry_name();
                if !failed.contains(name) {
                    if unread.remove(name) {
                        account.risk_policy_unread(false);
                    }
                    continue;
                }
                let since = *failing.entry(name.to_owned()).or_insert(now);
                if now - since >= GIVE_UP_AFTER && unread.insert(name.to_owned()) {
                    Log::warn(&format!("risk policy read failing for a minute: {why}"));
                    account.risk_policy_unread(true);
                }
            }
            state.unread.clone_from(&unread);
            if !failed.is_empty() {
                // Bad records stay bad until somebody saves, and that is told. An outage ends by itself.
                let told = failed.iter().all(|name| unread.contains(name));
                if told && answer.is_ok() {
                    state.running = false;
                    return;
                }
                if told { OUTAGE_RETRY } else { next(&mut retry) }
            } else if state.settled() {
                state.running = false;
                return;
            } else {
                if waiting.is_none_or(|(_, due)| due != state.due) {
                    waiting = Some((now, state.due));
                    retry = FIRST_RETRY;
                }
                if waiting.is_some_and(|(since, _)| now - since >= GIVE_UP_AFTER) {
                    Log::info("risk policy read: a named revision was never saved");
                    state.unsaved = state.due;
                    state.running = false;
                    drop(users);
                    tokio::spawn(look_late(Arc::downgrade(&registry), user));
                    return;
                }
                next(&mut retry)
            }
        };
        drop(accounts);
        drop(registry);
        if let Err(Failed::Limited(after)) = answer {
            // Whatever comes up meanwhile would be refused as well; it is read right after.
            tokio::time::sleep(after).await;
            continue;
        }
        tokio::select! {
            () = tokio::time::sleep(pause) => {}
            () = wake.notified() => {}
        }
    }
}

/// A save that took longer than anybody waits for it is found here at the latest.
async fn look_late(registry: Weak<Registry>, user: String) {
    tokio::time::sleep(LATE_LOOK_AFTER).await;
    if let Some(registry) = registry.upgrade() {
        registry.policy_reads.ask(&registry, &user, None);
    }
}

fn next(retry: &mut Duration) -> Duration {
    let pause = *retry;
    *retry = (pause * 2).min(LAST_RETRY);
    pause
}

/// The revision an upgrade names, which only the router sets.
pub fn named_revision(header: &str) -> Option<u64> {
    header
        .parse()
        .ok()
        .filter(|revision| *revision <= MAX_REVISION)
}
