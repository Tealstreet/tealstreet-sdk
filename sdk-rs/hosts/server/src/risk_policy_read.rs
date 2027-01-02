//! The server reads a user's risk policy itself, from the web app's box route, so a change reaches
//! a DELEGATED account with no client connected. Contract: DESIGN.md "The server reads the policy
//! itself". Nothing here polls: a read follows the router's word of a change, an account that
//! starts, a client that joins, or a client whose report differs from what was read.
use crate::accounts::{Account, Registry};
use crate::envelope::RiskPolicy;
use crate::farthest_brackets::{Transport, http_transport, parse_config};
use crate::state::Log;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::Instant;

pub const URL_ENV: &str = "TEALSTREET_RISK_POLICY_URL";
const TOKEN_ENV: &str = "TEALSTREET_HOST_NOTIFY_TOKEN";
/// The header the router sets on an upgrade: the newest revision it gave out for the user.
pub const REVISION_HEADER: &str = "X-Tealstreet-Risk-Revision";
/// More users than any server sees between two restarts.
const MAX_USERS: usize = 65_536;
const MAX_REVISION: u64 = 9_007_199_254_740_991;
const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// One user's accounts with Auto SL's records.
const RESPONSE_MAX: usize = 2 * 1024 * 1024;
/// The web app's own bound on names in one read.
const MAX_ACCOUNTS: usize = 64;
/// The revision is given out before the save, so the first read may still find the older one.
const FIRST_RETRY: Duration = Duration::from_millis(250);
const LAST_RETRY: Duration = Duration::from_secs(10);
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
    /// As a client's report; `None` where Auto SL is on and its records cannot be read. Off needs
    /// none: nothing is placed then.
    fn report(&self, account: &str, revision: u64) -> Option<RiskPolicy> {
        let on = self.mode["enabled"].as_bool()? && self.mode["autoStopLoss"].as_bool()?;
        let records = match &self.records {
            Some(records) if !self.unsendable => records.clone(),
            _ if on => return None,
            _ => Records {
                planned_stops: json!({}),
                frozen: json!({}),
                excluded: json!({}),
                owned: json!({}),
            },
        };
        Some(RiskPolicy {
            account_name: account.to_owned(),
            instance_id: None,
            revision,
            mode: self.mode.clone(),
            unsendable: false,
            planned_stops: records.planned_stops,
            frozen: records.frozen,
            excluded: records.excluded,
            owned: records.owned,
            lease: None,
        })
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
}

impl User {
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
    /// The newest revision the router named per user, with or without an account here: a user who
    /// moved to this server may have saved it while nothing of theirs ran here.
    named: Mutex<HashMap<String, u64>>,
    users: Mutex<HashMap<String, User>>,
}

impl PolicyReads {
    /// Unset, the server learns the policy from clients alone, as before.
    pub fn from_env() -> Result<Self, String> {
        let var = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
        let Some(url) = var(URL_ENV) else {
            return Ok(Self::default());
        };
        let transport = parse_config(Some(&url), var(TOKEN_ENV).as_deref())
            .and_then(|(url, token)| http_transport(url, &token, RESPONSE_MAX))
            .ok_or_else(|| {
                format!(
                    "{URL_ENV} must be an https URL (http only for loopback) and needs {TOKEN_ENV}"
                )
            })?;
        Ok(Self::new(transport))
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

    /// A client's report decides nothing against the stored row: one that says other than the last
    /// read starts a new one, which finds what the client saved, or corrects what it had wrong.
    pub(crate) fn reported(&self, registry: &Arc<Registry>, user: &str, report: &RiskPolicy) {
        let differs = {
            let users = self.users.lock().unwrap();
            let told = users
                .get(user)
                .and_then(|state| state.told.get(&report.account_name));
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
        };
        if differs {
            self.ask(registry, user, None);
        }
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
        let read = state.is_some_and(|state| state.settled() && !state.running);
        let taken = |account: &Arc<Account>| !account.running.risk_policy_in_transit();
        Told {
            // Nobody here acts on any policy, or everybody on the one just read.
            applied: accounts.is_empty() || read && accounts.iter().all(taken),
            revision: state.map_or(0, |state| state.read),
            accounts: accounts.len(),
        }
    }

    async fn read(&self, user: &str, names: Vec<String>) -> Result<Answer, &'static str> {
        let transport = self.transport.as_ref().ok_or("off")?;
        let body = json!({ "userId": user, "accounts": names });
        let send = transport(body.to_string().into_bytes(), READ_TIMEOUT);
        let (status, body) = (tokio::time::timeout(READ_TIMEOUT, send).await)
            .map_err(|_| "timeout")?
            .map_err(|()| "transport")?;
        if status != 200 {
            return Err("status");
        }
        let answer: Answer = serde_json::from_slice(&body).map_err(|_| "malformed")?;
        (answer.revision <= MAX_REVISION)
            .then_some(answer)
            .ok_or("malformed")
    }
}

/// Hands each account its policy. An error where one could not take it: its records are unreadable.
fn hand_over(accounts: &[Arc<Account>], answer: &Answer) -> Result<(), &'static str> {
    let mut unreadable = false;
    for account in accounts {
        // The name it runs as goes first, but one the trader's settings know before any they do not.
        let labels = account.known_labels();
        let known = || {
            let labels = std::iter::once(&account.name).chain(&labels);
            labels.filter_map(|label| Some((label, answer.accounts.get(label)?)))
        };
        let Some((label, told)) = known().find(|(_, told)| told.named).or(known().next()) else {
            // Left out of the answer: it keeps what it has.
            continue;
        };
        let newer = (account.running.automation_risk_policy())
            .is_some_and(|(reported, _)| reported > answer.revision);
        if newer {
            continue;
        }
        match told.report(label, answer.revision) {
            Some(report) => {
                let mut delivery = report.delivery(&account.name);
                delivery.keeps_records = !told.named;
                account.deliver_risk_policy(delivery);
            }
            None => unreadable = true,
        }
    }
    if unreadable { Err("records") } else { Ok(()) }
}

async fn read_until_settled(registry: Weak<Registry>, user: String, wake: Arc<Notify>) {
    let mut failing: Option<Instant> = None;
    let mut unread = false;
    let mut retry = FIRST_RETRY;
    // Since when reads work and do not show the revision that is due, and which one that is.
    let mut waiting: Option<(Instant, u64)> = None;
    loop {
        let Some(registry) = registry.upgrade() else {
            return;
        };
        let reads = &registry.policy_reads;
        let accounts = registry.delegated_accounts(&user);
        if accounts.is_empty() {
            // The next account reads as it starts.
            reads.users.lock().unwrap().remove(&user);
            return;
        }
        let asks = (reads.users.lock().unwrap().get(&user)).map_or(0, |state| state.asks);
        let names: BTreeSet<String> = (accounts.iter())
            .flat_map(|account| account.known_labels())
            .collect();
        let names = names.into_iter().take(MAX_ACCOUNTS).collect();
        let answer = reads.read(&user, names).await;
        let read = answer.and_then(|answer| hand_over(&accounts, &answer).map(|()| answer));
        let now = Instant::now();
        {
            let mut users = reads.users.lock().unwrap();
            let Some(state) = users.get_mut(&user) else {
                return;
            };
            match read {
                Ok(answer) => {
                    failing = None;
                    if std::mem::take(&mut unread) {
                        tell_unread(&accounts, false);
                    }
                    let revision = answer.revision;
                    state.read = state.read.max(revision);
                    let told = answer.accounts.into_iter();
                    state.told = told.map(|(name, told)| (name, (revision, told))).collect();
                    if state.asks != asks {
                        // Something changed meanwhile: what was read may be from before it.
                        continue;
                    }
                    if state.settled() {
                        state.running = false;
                        return;
                    }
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
                }
                Err(why) => {
                    if now - *failing.get_or_insert(now) >= GIVE_UP_AFTER {
                        if !std::mem::replace(&mut unread, true) {
                            Log::warn(&format!("risk policy read failing for a minute: {why}"));
                        }
                        // Again each time: an account may have started since.
                        tell_unread(&accounts, true);
                    }
                }
            }
        }
        drop(accounts);
        drop(registry);
        tokio::select! {
            () = tokio::time::sleep(next(&mut retry)) => {}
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

fn tell_unread(accounts: &[Arc<Account>], unread: bool) {
    for account in accounts {
        account.risk_policy_unread(unread);
    }
}

/// The revision an upgrade names, which only the router sets.
pub fn named_revision(header: &str) -> Option<u64> {
    header
        .parse()
        .ok()
        .filter(|revision| *revision <= MAX_REVISION)
}
