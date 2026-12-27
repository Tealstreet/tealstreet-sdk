//! Hosted account registry keyed by canonical private identity. Connections keep
//! their labels, with DELEGATED retention independent of the socket resume grace.
use crate::auth::BuilderFeePolicy;
use crate::delegated::{DelegatedPair, PreparedDelegated, ResidentCopy, prepare_delegated};
use crate::envelope::InitPayload;
use crate::state::Log;
use crate::threads::EngineThreads;
use safe_cex_crypto::admission::Family;
use safe_cex_native::DisposalCause;
use safe_cex_native::resolve::{self, AccountTransport, Provider};
use safe_cex_native::{
    AccountHandle, NetworkTransport, ProxyTokenProvider, RoutingPlan, ServerConfig,
};
use safe_cex_remote_signer::{Outbox, SignerLink};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;

mod admission;
mod label_state;
use label_state::LabelState;
mod settings;
mod signing;
pub(crate) use settings::SettingsConflict;
use signing::AccountSigner;
mod flowstack_cap;
pub mod partner_accounts;
mod proof_queue;
mod resident_budget;
mod retention;
pub(crate) use admission::ProbePermit;
pub(crate) mod identity;

#[cfg(test)]
mod all_venues_tests;
#[cfg(test)]
mod fill_claim_tests;
#[cfg(test)]
mod identity_tests;

/// The unauthenticated public pseudo-account, as in NX `server.ts`.
pub const PUBLIC_ACCOUNT: &str = "__pub_bybit";
pub const PUBLIC_EXCHANGE: &str = "bybit";

/// Closed diagnostic labels; never include identity material or account labels.
#[derive(Clone, Copy, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SigningModeRefusalReason {
    InvalidIdentity,
    IdentityNamespaceConflict,
    ResidentModeConflict,
}

enum DelegatedSetup {
    Pair(DelegatedPair),
    Resident(Arc<ResidentCopy>),
}

#[derive(Debug)]
enum InitError {
    Message(String),
    RequestBudget,
}
impl From<String> for InitError {
    fn from(message: String) -> Self {
        Self::Message(message)
    }
}
impl From<&str> for InitError {
    fn from(message: &str) -> Self {
        Self::Message(message.into())
    }
}
impl From<crate::admission::RegistrationError> for InitError {
    fn from(error: crate::admission::RegistrationError) -> Self {
        match error {
            crate::admission::RegistrationError::RateLimited => Self::RequestBudget,
            crate::admission::RegistrationError::Unavailable => {
                Self::Message("Signer registration unavailable".into())
            }
        }
    }
}
impl InitError {
    fn message(self) -> String {
        match self {
            Self::Message(message) => message,
            Self::RequestBudget => safe_cex_native::HttpPrepareError::BudgetRefused
                .message()
                .into(),
        }
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

/// The proxy token of the socket that owns an account. The transport reads it
/// per operation and refuses once it has expired, so it never outlives its socket.
#[derive(Clone)]
pub struct ProxyToken(Arc<RwLock<Option<(String, u64)>>>);

impl ProxyToken {
    fn new() -> Self {
        Self(Arc::new(RwLock::new(None)))
    }
    pub fn set(&self, token: Option<(String, u64)>) {
        *self.0.write().unwrap() = token;
    }
    fn provider(&self) -> ProxyTokenProvider {
        let cell = self.0.clone();
        Arc::new(move || {
            let current = cell.read().unwrap().clone();
            Box::pin(async move {
                match current {
                    Some((token, expires_at_ms)) if expires_at_ms > now_ms() => Ok(token),
                    Some(_) => Err("Tealstreet proxy token expired".to_owned()),
                    None => Err("Tealstreet proxy token unavailable".to_owned()),
                }
            })
        })
    }
}

pub struct Account {
    pub user: String,
    pub name: String,
    /// Product-scoped actor/algo owner; credential identity remains family-scoped.
    identity: Option<String>,
    pub venue: String,
    /// `identity::venue_account`: shared by every user on this venue account.
    venue_account: String,
    pub handle: AccountHandle,
    /// Explicit construction mode, independent of a remote signer link.
    public_only: bool,
    builder_fee_policy: Mutex<BuilderFeePolicy>,
    /// The builder-fee stop generation this retired account's parked sessions claimed.
    fee_stop_claim: Mutex<Option<u64>>,
    pub(crate) signing: Arc<AccountSigner>,
    /// Original browser link; permanently retired for signing after handover.
    pub link: Option<Arc<SignerLink>>,
    pub token: ProxyToken,
    /// Resolved account transport depends on the socket-issued proxy authority.
    proxy_authority_required: bool,
    pub fingerprint: String,
    /// Live sockets carry their outbox and token; park holders carry none.
    holders: LabelState<Holders>,
    /// Private accounts' algo host (chaser, TWAP, exec); it also owns disposal.
    pub algos: Option<mpsc::UnboundedSender<crate::algos::AlgoInput>>,
    /// The algo host runs a resident Auto SL maintainer (TEAL-838): it hears holders leave.
    resident_auto_stop: bool,
    /// Lets algo replies reach the account's signing socket without a cycle.
    algo_owner: Arc<Mutex<Option<std::sync::Weak<Account>>>>,
    /// Every symbol a placement was attempted on, by a client or an algo.
    pub placed: PlacedSymbols,
    /// A live socket holds the account (not only parked resumes); account-only
    /// background reads run just while it does.
    pub held: Arc<std::sync::atomic::AtomicBool>,
    /// Frame-built account reads in flight; each is a whole engine snapshot.
    pub frame_reads: Arc<tokio::sync::Semaphore>,
    /// Other store reads in flight (balance, position mode), which may wait for load.
    pub reads: Arc<tokio::sync::Semaphore>,
    /// Metadata refreshes waiting for load, one per selected symbol.
    pub metadata_refreshes: Arc<tokio::sync::Semaphore>,
    /// Chases and TWAPs its algo host is running; none for public accounts.
    pub running: Arc<crate::algos::Running>,
    pub twap_owner: Arc<crate::twap_owner::Binding>,
}

/// Concurrent waiting store reads per account; more are refused, not queued.
pub const MAX_READS: usize = 4;

/// Own pool: a selection during load must not be refused, nor crowd out other reads.
pub const MAX_METADATA_REFRESHES: usize = 32;

/// Concurrent `fetchOrders`/`fetchPositions` per account; more are refused, not queued.
pub const MAX_FRAME_READS: usize = 2;

/// Symbols a placement was attempted on, kept for the account's lifetime, as
/// `rust.exchange.ts` `attemptedPlacementSymbols`: on `eachPlacedSymbol` venues a
/// cancel-all also cancels them, since frames can lag a placement's ACK.
/// Only the account's own markets are kept, and at most `MAX_PLACED_SYMBOLS`:
/// client text must never widen a cancel-all fan-out through the shared egress.
#[derive(Clone, Default)]
pub struct PlacedSymbols(Arc<Mutex<Placed>>);

pub const MAX_PLACED_SYMBOLS: usize = 256;

#[derive(Default)]
struct Placed {
    symbols: std::collections::BTreeSet<String>,
    markets: std::collections::HashSet<String>,
    warned: bool,
}

impl PlacedSymbols {
    fn lock(&self) -> std::sync::MutexGuard<'_, Placed> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// The account's engine markets; recorded symbols outside them are dropped.
    pub fn sync_markets<'a>(&self, markets: impl ExactSizeIterator<Item = &'a String> + Clone) {
        let mut placed = self.lock();
        if placed.markets.len() == markets.len()
            && markets
                .clone()
                .all(|market| placed.markets.contains(market))
        {
            return;
        }
        placed.markets = markets.cloned().collect();
        let Placed {
            symbols, markets, ..
        } = &mut *placed;
        symbols.retain(|symbol| markets.contains(symbol));
    }

    pub fn record<'a>(&self, symbols: impl IntoIterator<Item = &'a str>) {
        let mut placed = self.lock();
        for symbol in symbols {
            if placed.symbols.contains(symbol) || !placed.markets.contains(symbol) {
                continue;
            }
            if placed.symbols.len() >= MAX_PLACED_SYMBOLS {
                if !placed.warned {
                    placed.warned = true;
                    Log::warn("placed-symbol scopes full; later placements are not recorded");
                }
                continue;
            }
            placed.symbols.insert(symbol.to_owned());
        }
    }

    /// The symbols of an engine `placeOrders` command, if it is one.
    pub fn record_command(&self, command: &Value) {
        if command["op"] == "placeOrders"
            && let Some(orders) = command["orders"].as_array()
        {
            self.record(orders.iter().filter_map(|order| order["symbol"].as_str()));
        }
    }

    pub fn symbols(&self) -> Vec<String> {
        self.lock().symbols.iter().cloned().collect()
    }
}

/// Why an account was disposed, as `disposal=<kind>` on its audit line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Disposal {
    /// Re-inited on public data: the page saw its key refused, or its start fail.
    PublicData,
    /// Re-inited with other key or connection settings.
    SettingsChanged,
    /// A concurrent init of the same name won the race.
    Replaced,
    /// Remote signing failed repeatedly.
    SignerFailures,
    /// No browser came back within the resume grace.
    NoBrowser,
    /// No admitted client returned during DELEGATED retention.
    NoClient48h,
    /// Interim #3424: retained proxy authority expired; erase and stop.
    ProxyTokenExpired,
    /// The page disposed it: the user removed or deactivated it, or the page dropped it.
    PageDisposed,
    /// The page's ping stopped listing it.
    Orphaned,
    /// It never joined the socket that built it.
    JoinFailed,
    /// Its last socket closed without resuming.
    SocketClosed,
    /// Its last socket deliberately moved under an active drain.
    Moving,
    /// A verified explicit COSIGNED choice replaced the DELEGATED resident and erased its key.
    ModeReleased,
    BuilderFeePolicyChanged {
        mode_released: bool,
    },
}

impl Disposal {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PublicData => "public_data",
            Self::SettingsChanged => "settings_changed",
            Self::Replaced => "replaced",
            Self::SignerFailures => "signer_failures",
            Self::NoBrowser => "no_browser",
            Self::NoClient48h => "no_client_48h",
            Self::ProxyTokenExpired => "proxy_token_expired",
            Self::PageDisposed => "page_disposed",
            Self::Orphaned => "orphaned",
            Self::JoinFailed => "join_failed",
            Self::SocketClosed => "socket_closed",
            Self::Moving => "moving",
            Self::ModeReleased => "mode_released",
            Self::BuilderFeePolicyChanged { .. } => "builder_fee_policy_changed",
        }
    }

    /// A rebuild for a new init: onto public data only when a keyed account loses its key.
    pub fn rebuild(was_public: bool, now_public: bool) -> Self {
        if now_public && !was_public {
            Self::PublicData
        } else {
            Self::SettingsChanged
        }
    }
}

/// A live socket holding an account: where its signing and proxy token go.
#[derive(Clone)]
pub struct Live {
    pub outbox: Outbox,
    pub token: Option<(String, u64)>,
}

/// Accounts an explicit Cosigned choice released, by `(user, registry_name)`: owner, venue
/// scope and key id, so no client instance id can slip past it. Each bar lapses with the
/// DELEGATED retention window, as long as the box would have kept the key; a device that
/// returns later than that can hand its key over again.
type DelegatedBars = HashMap<(String, String), DelegatedBar>;

struct DelegatedBar {
    until: tokio::time::Instant,
    builder_fee_policy: BuilderFeePolicy,
}

/// The TWAP ids each release stopped, by the bar's key, each until its own release's
/// deadline. A client's saved copy of one is never restored: the box answers it with
/// `twap:complete`. Bounded like `interruption`'s per-user state.
pub(crate) type ReleasedTwaps = Arc<Mutex<ReleasedTwapRecord>>;

#[derive(Default)]
pub(crate) struct ReleasedTwapRecord {
    by_account: HashMap<(String, String), HashMap<String, tokio::time::Instant>>,
    handovers: HashMap<(String, String), Vec<tokio::sync::watch::Receiver<()>>>,
}

impl ReleasedTwapRecord {
    const MAX_ACCOUNTS: usize = 4096;
    /// Several releases' worth of `MAX_TWAPS_PER_ACCOUNT`; past it the soonest to lapse go.
    const MAX_PER_ACCOUNT: usize = 64;
    /// Engine TWAP ids are UUIDs; a longer client-chosen id is not recorded (it restores).
    const MAX_ID_LEN: usize = 128;

    pub(crate) fn record(
        &mut self,
        key: &(String, String),
        twaps: impl IntoIterator<Item = String>,
        until: tokio::time::Instant,
    ) {
        let now = tokio::time::Instant::now();
        self.by_account.retain(|_, ids| {
            ids.retain(|_, lapses| *lapses > now);
            !ids.is_empty()
        });
        if until <= now {
            return;
        }
        let ids = self.by_account.entry(key.clone()).or_default();
        for twap in twaps
            .into_iter()
            .filter(|twap| twap.len() <= Self::MAX_ID_LEN)
        {
            let lapses = ids.entry(twap).or_insert(until);
            *lapses = (*lapses).max(until);
        }
        while ids.len() > Self::MAX_PER_ACCOUNT {
            let soonest = ids
                .iter()
                .min_by_key(|(_, lapses)| **lapses)
                .map(|(id, _)| id.clone());
            ids.remove(&soonest.unwrap());
        }
        if ids.is_empty() {
            self.by_account.remove(key);
        }
        while self.by_account.len() > Self::MAX_ACCOUNTS {
            let soonest = self
                .by_account
                .iter()
                .filter(|(account, _)| *account != key)
                .min_by_key(|(_, ids)| ids.values().max().copied())
                .map(|(account, _)| account.clone());
            self.by_account.remove(&soonest.unwrap());
        }
    }

    fn contains(&self, key: &(String, String), twap: &str) -> bool {
        let now = tokio::time::Instant::now();
        self.by_account
            .get(key)
            .and_then(|ids| ids.get(twap))
            .is_some_and(|lapses| *lapses > now)
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> (usize, usize) {
        (
            self.by_account.len(),
            self.by_account.values().map(HashMap::len).sum(),
        )
    }
}

/// One account's view of `ReleasedTwaps`.
pub(crate) struct ReleasedTwapGuard {
    released: ReleasedTwaps,
    key: (String, String),
}

impl ReleasedTwapGuard {
    #[cfg(test)]
    pub(crate) fn for_test(released: ReleasedTwaps, key: (String, String)) -> Self {
        Self { released, key }
    }

    pub(crate) fn begin_handover(&self) -> tokio::sync::watch::Sender<()> {
        let (done, waiting) = tokio::sync::watch::channel(());
        let mut released = self.released.lock().unwrap();
        released.handovers.retain(|_, waits| {
            waits.retain(|wait| wait.has_changed().is_ok());
            !waits.is_empty()
        });
        released
            .handovers
            .entry(self.key.clone())
            .or_default()
            .push(waiting);
        done
    }

    pub(crate) fn handover_waiters(&self) -> Vec<tokio::sync::watch::Receiver<()>> {
        self.released
            .lock()
            .unwrap()
            .handovers
            .get(&self.key)
            .cloned()
            .unwrap_or_default()
    }

    /// Records TWAPs a release stopped, each until that release's deadline.
    pub(crate) fn record(
        &self,
        twaps: impl IntoIterator<Item = String>,
        until: tokio::time::Instant,
    ) {
        self.released
            .lock()
            .unwrap()
            .record(&self.key, twaps, until);
    }

    pub(crate) fn contains(&self, twap: &str) -> bool {
        self.released.lock().unwrap().contains(&self.key, twap)
    }
}

type Confirmed = (
    crate::envelope::AccountSigningMode,
    Outbox,
    Option<Arc<str>>,
);

#[derive(Default)]
struct Holders {
    retention: Option<retention::Retention>,
    /// Departed identity aliases remain valid for explicit revocation.
    departed_labels: std::collections::BTreeSet<String>,
    disposed: bool,
    by_id: HashMap<u64, Option<Live>>,
    /// Live holders in init/resume order; socket IDs do not order later reinits.
    init_order: Vec<u64>,
    labels: HashMap<u64, std::collections::BTreeMap<String, Option<Live>>>,
    /// Each confirmed registration's requested mode, output and client `instanceId`.
    confirmed: HashMap<(u64, String), Confirmed>,
    /// Labels held under a DELEGATED request, confirmed or not yet (AGT-383).
    delegated_holds: std::collections::HashSet<(u64, String)>,
    /// Sockets an in-place return to COSIGNED detached (AGT-383). Their sessions still list
    /// the account until their next ping, so a close must not park them on it. A new hold
    /// or that socket's one close removes its entry; socket ids are never reused.
    detached_sockets: std::collections::HashSet<u64>,
    /// Labels detached from a socket that keeps another alias. A COSIGNED account's
    /// `holds_label` otherwise answers for the socket, not the label (AGT-383).
    detached_labels: std::collections::HashSet<(u64, String)>,
    /// The socket the signer and proxy token follow.
    signing: Option<u64>,
    /// Registrations whose init said they stand their Auto SL maintainer down while the
    /// resident writes (TEAL-838, §15.1): they never count as a writer.
    auto_stop_stands_down: std::collections::HashSet<(u64, String)>,
    /// Holds recorded for a registration that did not stand down (TEAL-838), ever: the resident
    /// compares it with what it last read, so a client that joined and left between its reads
    /// still costs the takeover settle.
    maintaining_holds: u64,
}

impl Holders {
    fn has_label(&self, name: &str) -> bool {
        self.departed_labels.contains(name)
            || self.labels.values().any(|labels| labels.contains_key(name))
            || self
                .retention
                .as_ref()
                .is_some_and(|retention| retention.labels.contains(name))
    }

    /// Whether a live holder maintains Auto SL itself: one with a label whose init did not say it
    /// stands down, or one holding no label at all. The resident writes only while none does.
    fn client_writes_auto_stop(&self) -> bool {
        self.by_id
            .iter()
            .filter(|(_, live)| live.is_some())
            .any(|(id, _)| {
                let mut live_labels = self
                    .labels
                    .get(id)
                    .into_iter()
                    .flatten()
                    .filter(|(_, live)| live.is_some())
                    .peekable();
                live_labels.peek().is_none()
                    || live_labels.any(|(label, _)| {
                        !self.auto_stop_stands_down.contains(&(*id, label.clone()))
                    })
            })
    }

    fn insert(&mut self, id: u64, live: Option<Live>) {
        self.init_order.retain(|holder| *holder != id);
        if live.is_some() {
            self.init_order.push(id);
        }
        self.by_id.insert(id, live);
    }

    /// AGT-79: whether a live holder of another client registration confirmed a
    /// DELEGATED request. A COSIGNED tab, or the leaving registration's own
    /// half-open socket, never keeps the resident key alone.
    fn delegated_live_besides(&self, leaving: &[Arc<str>]) -> bool {
        self.confirmed
            .iter()
            .any(|((holder, label), (requested, _, registration))| {
                *requested == crate::envelope::AccountSigningMode::Delegated
                    && registration
                        .as_ref()
                        .is_none_or(|registration| !leaving.contains(registration))
                    && self
                        .labels
                        .get(holder)
                        .and_then(|labels| labels.get(label))
                        .is_some_and(Option::is_some)
            })
    }

    /// The client registrations `holder` confirmed, for `label` or all of them.
    fn registrations(&self, holder: u64, label: Option<&str>) -> Vec<Arc<str>> {
        self.confirmed
            .iter()
            .filter(|((id, held), _)| *id == holder && label.is_none_or(|label| held == label))
            .filter_map(|(_, (_, _, registration))| registration.clone())
            .collect()
    }

    /// Detaches the leaving registrations' labels on other sockets (their stale,
    /// half-open copies) without touching those sockets' other registrations.
    fn detach_registrations(&mut self, account: &Account, leaving: &[Arc<str>]) {
        let stale: Vec<(u64, String)> = self
            .confirmed
            .iter()
            .filter(|(_, (_, _, registration))| {
                registration.as_ref().is_some_and(|r| leaving.contains(r))
            })
            .map(|(key, _)| key.clone())
            .collect();
        for (id, label) in stale {
            self.detach_label(account, id, &label);
        }
    }

    /// Detaches one socket's label; a socket left with no label stops holding.
    fn detach_label(&mut self, account: &Account, id: u64, label: &str) {
        self.confirmed.remove(&(id, label.to_owned()));
        self.delegated_holds.remove(&(id, label.to_owned()));
        let remaining = self.labels.get_mut(&id).and_then(|labels| {
            labels.remove(label);
            labels.values().find_map(Clone::clone)
        });
        if let Some(live) = remaining {
            self.detached_labels.insert((id, label.to_owned()));
            self.by_id.insert(id, Some(live.clone()));
            if self.signing == Some(id) {
                account.sign_through(self, id, &live);
            }
        } else if self.by_id.contains_key(&id) {
            self.remove(id);
            self.labels.remove(&id);
            account.hand_over(self, id);
        }
    }

    /// AGT-383: an in-place return to COSIGNED keeps only what can sign through a browser.
    /// Parked holders go (none can be told which mode it held), and so does every other
    /// socket's DELEGATED hold, confirmed or not yet; those are returned to be told
    /// `mode_released`. Signing is left to the joiner's hold that follows, never handed on.
    fn detach_for_cosigned(
        &mut self,
        joiner: u64,
        joining_label: &str,
    ) -> Vec<(String, Outbox, Option<Arc<str>>)> {
        let parked: Vec<u64> = self
            .by_id
            .iter()
            .filter(|(_, live)| live.is_none())
            .map(|(id, _)| *id)
            .collect();
        for id in parked {
            self.remove(id);
            self.labels.remove(&id);
        }
        let mut delegated: Vec<(u64, String)> = self
            .confirmed
            .iter()
            .filter(|(_, (requested, _, _))| {
                *requested == crate::envelope::AccountSigningMode::Delegated
            })
            .map(|(key, _)| key.clone())
            .chain(self.delegated_holds.iter().cloned())
            .filter(|(id, label)| *id != joiner || label != joining_label)
            .collect();
        delegated.sort();
        delegated.dedup();
        let mut told = Vec::with_capacity(delegated.len());
        for (id, label) in delegated {
            self.delegated_holds.remove(&(id, label.clone()));
            let held = self
                .labels
                .get(&id)
                .and_then(|labels| labels.get(&label))
                .cloned()
                .flatten();
            match self.confirmed.remove(&(id, label.clone())) {
                Some((_, out, instance)) => told.push((label.clone(), out, instance)),
                None => {
                    if let Some(live) = held {
                        told.push((label.clone(), live.outbox, None));
                    }
                }
            }
            let remaining = self.labels.get_mut(&id).and_then(|labels| {
                labels.remove(&label);
                labels.values().find_map(Clone::clone)
            });
            match remaining {
                Some(live) => {
                    self.detached_labels.insert((id, label.clone()));
                    self.by_id.insert(id, Some(live));
                }
                None => {
                    self.remove(id);
                    self.labels.remove(&id);
                    self.detached_sockets.insert(id);
                    // The joiner holds again at once, under the label it joined with.
                    if id == joiner {
                        self.detached_labels.insert((id, label.clone()));
                    }
                }
            }
        }
        told
    }

    fn remove(&mut self, id: u64) {
        self.confirmed.retain(|(holder, _), _| *holder != id);
        self.delegated_holds.retain(|(holder, _)| *holder != id);
        self.detached_labels.retain(|(holder, _)| *holder != id);
        self.auto_stop_stands_down
            .retain(|(holder, _)| *holder != id);
        self.init_order.retain(|holder| *holder != id);
        self.by_id.remove(&id);
    }

    /// `None` when `leaving` was not signing; otherwise the newest live holder
    /// to sign through next, or `Some(None)` when none is live.
    fn successor(&self, leaving: u64) -> Option<Option<(u64, Live)>> {
        if self.signing != Some(leaving) {
            return None;
        }
        Some(
            self.init_order
                .iter()
                .rev()
                .filter(|id| **id != leaving)
                .find_map(|id| self.by_id.get(id)?.as_ref().map(|live| (*id, live.clone()))),
        )
    }
}

/// A hold's decision, taken under the holders lock (AGT-383).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HoldOutcome {
    Held,
    /// A DELEGATED request on an account that has left DELEGATED.
    Released,
    /// A stopped, retention-expired or key-unavailable DELEGATED account.
    Refused,
}

impl Account {
    fn notice_key(&self) -> NoticeKey {
        (
            self.user.clone(),
            self.registry_name().to_owned(),
            self.fingerprint.clone(),
        )
    }

    /// Builder-fee claims follow the registry key, not the fingerprint: a device
    /// parked on DELEGATED may come back as COSIGNED, which fingerprints differently.
    fn fee_notice_key(&self) -> NoticeKey {
        (
            self.user.clone(),
            self.registry_name().to_owned(),
            String::new(),
        )
    }

    pub fn delegated(&self) -> Option<Arc<ResidentCopy>> {
        self.signing.resident()
    }

    /// An automation dispatch's send gates (TEAL-656): whether a leg may still start (its
    /// deadline not reached, the resident key still signing), and, on a venue that fences its
    /// writes, the same as each command's send authority, so a leg queued past either is not sent.
    pub(crate) fn automation_gates(
        &self,
        deadline_ms: u64,
    ) -> (
        Arc<dyn Fn() -> bool + Send + Sync>,
        Option<safe_cex_engine::CommandAuthority>,
    ) {
        let signing = Arc::downgrade(&self.signing);
        let may_start: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(move || {
            now_ms() < deadline_ms
                && signing
                    .upgrade()
                    .is_some_and(|signing| signing.resident_available())
        });
        let authority = self.handle.fences_command_writes().then(|| {
            let lease = self.signing.resident_authority();
            Arc::new(move || {
                if now_ms() >= deadline_ms {
                    return None;
                }
                lease.as_ref()?()
            }) as safe_cex_engine::CommandAuthority
        });
        (may_start, authority)
    }

    pub(crate) fn actual_signing_mode(&self) -> crate::envelope::AccountSigningMode {
        if self.delegated().is_some() {
            crate::envelope::AccountSigningMode::Delegated
        } else {
            crate::envelope::AccountSigningMode::Cosigned
        }
    }

    /// Whether the confirmation committed: false when the label is no longer held (or its
    /// token expired), and for a DELEGATED request on an account that left DELEGATED.
    pub(crate) fn confirm_signing_mode(
        &self,
        holder: u64,
        label: &str,
        requested: crate::envelope::AccountSigningMode,
        outbox: Outbox,
        registration: Option<&str>,
    ) -> bool {
        // Serialize confirmations with broadcasts, so an old COSIGNED
        // confirmation cannot follow the newer DELEGATED state.
        let mut holders = self.holders.lock().unwrap();
        if holders
            .labels
            .get(&holder)
            .and_then(|labels| labels.get(label))
            .and_then(Option::as_ref)
            .is_none_or(|live| {
                live.token
                    .as_ref()
                    .is_some_and(|(_, expiry)| *expiry <= now_ms())
            })
        {
            return false;
        }
        // AGT-383: a DELEGATED registration never confirms on an account that left
        // DELEGATED (an in-place return during its join); it is detached and told.
        if requested == crate::envelope::AccountSigningMode::Delegated && self.delegated().is_none()
        {
            holders.detach_label(self, holder, label);
            if !holders.by_id.contains_key(&holder) {
                holders.detached_sockets.insert(holder);
            }
            drop(holders);
            let notice = crate::envelope::delegated_released(label);
            outbox(match registration {
                Some(instance) => crate::envelope::with_instance_id(notice, instance),
                None => notice,
            });
            return false;
        }
        let actual = self.actual_signing_mode();
        holders.confirmed.insert(
            (holder, label.into()),
            (requested, outbox.clone(), registration.map(Arc::from)),
        );
        outbox(crate::envelope::account_signing_mode(
            label,
            &self.notify_scope().account_digest,
            requested,
            actual,
            // A browser signer survives, so a Cosigned choice returns it in place (AGT-383).
            self.link.is_some(),
        ));
        true
    }

    fn broadcast_signing_mode(&self) {
        let holders = self.holders.lock().unwrap();
        let actual = self.actual_signing_mode();
        let digest = self.notify_scope().account_digest;
        for ((holder, label), (requested, outbox, _)) in &holders.confirmed {
            if holders
                .labels
                .get(holder)
                .and_then(|labels| labels.get(label))
                .and_then(Option::as_ref)
                .is_some_and(|live| {
                    live.token
                        .as_ref()
                        .is_none_or(|(_, expiry)| *expiry > now_ms())
                })
            {
                outbox(crate::envelope::account_signing_mode(
                    label,
                    &digest,
                    *requested,
                    actual,
                    self.link.is_some(),
                ));
            }
        }
    }

    pub(crate) fn registry_name(&self) -> &str {
        self.identity.as_deref().unwrap_or(&self.name)
    }

    pub(crate) fn matches_init(&self, user: &str, init: &InitPayload) -> bool {
        self.user == user
            && identity::registry_name(user, init).as_deref() == Ok(self.registry_name())
    }

    pub(crate) fn moving(&self) -> bool {
        self.handle.disposal_cause() == Some(DisposalCause::Moving)
    }

    pub(crate) fn stop_reason(&self) -> crate::envelope::AccountStopReason {
        use crate::envelope::AccountStopReason;
        match self.handle.disposal_cause() {
            Some(DisposalCause::ResumeExpired) => AccountStopReason::ResumeExpired,
            Some(DisposalCause::Removed) => AccountStopReason::Removed,
            Some(DisposalCause::Replaced) => AccountStopReason::Replaced,
            Some(DisposalCause::Crashed) => AccountStopReason::Crashed,
            Some(DisposalCause::Stopped | DisposalCause::Moving) | None => {
                AccountStopReason::Unknown
            }
        }
    }

    fn proxy_authority_required(&self) -> bool {
        self.proxy_authority_required
    }

    pub(crate) fn notify_scope(&self) -> crate::host_notify::Scope {
        crate::host_notify::Scope::new(
            &self.user,
            &self.venue,
            self.registry_name(),
            &self.venue_account,
        )
    }

    /// Raised by every change of the resident signer (an upgrade, a return, a
    /// re-claim), and odd while one is in progress: a mode generation.
    pub(crate) fn signing_generation(&self) -> u64 {
        self.signing.label_version()
    }

    pub fn is_public(&self) -> bool {
        self.public_only
    }

    /// Live (not parked) sockets holding this account, other than `holder`.
    pub(crate) fn live_holders_besides(&self, holder: u64) -> Vec<u64> {
        self.holders
            .lock()
            .unwrap()
            .by_id
            .iter()
            .filter(|(id, live)| **id != holder && live.is_some())
            .map(|(id, _)| *id)
            .collect()
    }

    /// Signing and the proxy token follow `id` (the newest init or resume).
    fn sign_through(&self, holders: &mut Holders, id: u64, live: &Live) {
        self.twap_owner
            .rebind_owner(self.identity.as_deref().unwrap_or(&self.user));
        holders.signing = Some(id);
        self.held.store(true, Ordering::Relaxed);
        self.token.set(live.token.clone());
        if let Some(link) = &self.link {
            link.attach(id, live.outbox.clone());
        }
    }

    /// The signing socket left: hand over to the most recent live holder, or
    /// suspend when only parked holders remain.
    fn hand_over(&self, holders: &mut Holders, leaving: u64) {
        match holders.successor(leaving) {
            None => {}
            Some(Some((id, live))) => self.sign_through(holders, id, &live),
            Some(None) => {
                holders.signing = None;
                self.held.store(false, Ordering::Relaxed);
                if let Some(link) = &self.link {
                    link.suspend();
                }
            }
        }
    }

    fn hold(&self, id: u64, live: Live) -> bool {
        self.hold_label(id, live, &self.name)
    }

    fn hold_before_publication(
        &self,
        id: u64,
        live: Live,
        label: &str,
        requested: crate::envelope::AccountSigningMode,
    ) -> bool {
        let mut holders = self.holders.lock().unwrap();
        // A settings successor may share a retained owner. Only publication
        // admits it; a superseded build must leave the old deadline intact.
        if self.delegated().as_ref().is_some_and(|resident| {
            holders.disposed || holders.retention.is_some() || !resident.available()
        }) {
            return false;
        }
        self.record_hold(&mut holders, id, live, label, Some(requested));
        true
    }

    fn hold_label(&self, id: u64, live: Live, label: &str) -> bool {
        self.hold_requested(id, live, label, None) == HoldOutcome::Held
    }

    /// A hold whose join requested `requested`. A DELEGATED request commits only while the
    /// account still holds a resident: checked under the holders lock an in-place return to
    /// COSIGNED also takes (AGT-383), so a DELEGATED device never holds a COSIGNED account.
    fn hold_requested(
        &self,
        id: u64,
        live: Live,
        label: &str,
        requested: Option<crate::envelope::AccountSigningMode>,
    ) -> HoldOutcome {
        let mut holders = self.holders.lock().unwrap();
        if requested == Some(crate::envelope::AccountSigningMode::Delegated)
            && self.delegated().is_none()
        {
            return HoldOutcome::Released;
        }
        if self.delegated().as_ref().is_some_and(|resident| {
            holders.disposed
                || holders
                    .retention
                    .as_ref()
                    .is_some_and(|retention| tokio::time::Instant::now() >= retention.deadline)
                || !resident.admit()
        }) {
            return HoldOutcome::Refused;
        }
        holders.cancel_retention();
        self.record_hold(&mut holders, id, live, label, requested);
        HoldOutcome::Held
    }

    fn record_hold(
        &self,
        holders: &mut Holders,
        id: u64,
        live: Live,
        label: &str,
        requested: Option<crate::envelope::AccountSigningMode>,
    ) {
        holders.confirmed.remove(&(id, label.into()));
        // A detached socket or label that holds again (a COSIGNED rejoin) is ordinary.
        holders.detached_sockets.remove(&id);
        holders.detached_labels.remove(&(id, label.to_owned()));
        match requested {
            Some(crate::envelope::AccountSigningMode::Delegated) => {
                holders.delegated_holds.insert((id, label.to_owned()));
            }
            Some(_) => {
                holders.delegated_holds.remove(&(id, label.to_owned()));
                holders
                    .auto_stop_stands_down
                    .remove(&(id, label.to_owned()));
            }
            None => {}
        }
        if !holders
            .auto_stop_stands_down
            .contains(&(id, label.to_owned()))
        {
            holders.maintaining_holds += 1;
        }
        holders
            .labels
            .entry(id)
            .or_default()
            .insert(label.to_owned(), Some(live.clone()));
        holders.insert(id, Some(live.clone()));
        self.sign_through(holders, id, &live);
    }

    fn has_label(&self, name: &str) -> bool {
        if self.name == name {
            return true;
        }
        let holders = self.holders.lock().unwrap();
        holders.has_label(name)
    }

    /// Every label the box knows for this account, the set `has_label` tests: its name, its
    /// holders' labels and those kept after they left and through retention. The resident folds
    /// its farthest-bracket record under each (REALTIME_EVENTS_v1 §14).
    pub(crate) fn known_labels(&self) -> std::collections::BTreeSet<String> {
        let holders = self.holders.lock().unwrap();
        let mut labels = std::collections::BTreeSet::from([self.name.clone()]);
        labels.extend(holders.departed_labels.iter().cloned());
        labels.extend(
            holders
                .labels
                .values()
                .flat_map(|held| held.keys().cloned()),
        );
        if let Some(retention) = &holders.retention {
            labels.extend(retention.labels.iter().cloned());
        }
        labels
    }

    /// Labels a park holder keeps; an unlabeled park holder holds the account name.
    fn parked_labels(&self, park_holder: u64) -> Vec<String> {
        let holders = self.holders.lock().unwrap();
        if !holders.by_id.get(&park_holder).is_some_and(Option::is_none) {
            return Vec::new();
        }
        match holders.labels.get(&park_holder) {
            Some(labels) if !labels.is_empty() => labels.keys().cloned().collect(),
            _ => vec![self.name.clone()],
        }
    }

    /// Moves `label` off its park holder; true when that holder is now gone.
    fn release_parked_label(&self, park_holder: u64, label: &str) -> bool {
        let mut holders = self.holders.lock().unwrap();
        let remaining = holders.labels.get_mut(&park_holder).map(|labels| {
            labels.remove(label);
            labels.len()
        });
        if remaining.unwrap_or(0) > 0 {
            return false;
        }
        holders.remove(park_holder);
        holders.labels.remove(&park_holder);
        self.hand_over(&mut holders, park_holder);
        true
    }

    pub(crate) fn labels(&self, id: u64) -> Vec<String> {
        self.holders
            .lock()
            .unwrap()
            .labels
            .get(&id)
            .map(|labels| labels.keys().cloned().collect())
            .unwrap_or_default()
    }

    pub(crate) fn hold_registration(
        &self,
        id: u64,
        outbox: Outbox,
        token: Option<(String, u64)>,
        label: &str,
        requested: crate::envelope::AccountSigningMode,
    ) -> HoldOutcome {
        self.hold_requested(id, Live { outbox, token }, label, Some(requested))
    }

    pub(crate) fn has_parked_holders(&self) -> bool {
        let holders = self.holders.lock().unwrap();
        holders.retention.is_some() || holders.by_id.values().any(Option::is_none)
    }

    /// TEAL-835: the one ingress for a client's risk policy; TEAL-656 wires its message here.
    /// The revision is published to the account before the algo host reads it, so a resident
    /// round on an older one stops before its next write. False when no algo host reads it.
    pub fn deliver_risk_policy(&self, delivery: crate::resident_auto_stop::Delivery) -> bool {
        {
            // under the holders lock, as the resident gate admits: a write on an older revision
            // is queued wholly before this one is published, or refused
            // a poisoned lock refuses every resident write, so publishing without it is safe
            let _holders = self.holders.lock();
            self.running.note_risk_revision(delivery.revision);
        }
        self.algos.as_ref().is_some_and(|algos| {
            algos
                .send(crate::algos::AlgoInput::RiskPolicy(Box::new(delivery)))
                .is_ok()
        })
    }

    /// TEAL-838: records whether this registration stands its Auto SL maintainer down. Only a
    /// DELEGATED request can: any other mode maintains. Every hold path calls it before its hold,
    /// under its own lock, so the joiner never counts as a writer for a moment;
    /// `auto_stop_holders_changed` after the hold tells the resident. Returns whether it stood
    /// down before, for `restore_auto_stop_stand_down` when the hold is refused.
    pub(crate) fn note_auto_stop_stand_down(
        &self,
        socket: u64,
        label: &str,
        init_stands_down: Option<bool>,
        requested: crate::envelope::AccountSigningMode,
    ) -> bool {
        let stands_down = init_stands_down == Some(true)
            && requested == crate::envelope::AccountSigningMode::Delegated;
        let Ok(mut holders) = self.holders.lock() else {
            return false;
        };
        let holders = &mut *holders;
        // never pruned here: a joining socket's note precedes its hold, so another join's note
        // would drop it; `Holders::remove` clears a leaving socket's entries
        let key = (socket, label.to_owned());
        if stands_down {
            !holders.auto_stop_stands_down.insert(key)
        } else {
            let was = holders.auto_stop_stands_down.remove(&key);
            // a hold that stood down now maintains: the resident must hear it even if the
            // socket leaves before its next read
            if was {
                holders.maintaining_holds += 1;
            }
            was
        }
    }

    /// TEAL-838: undoes a note whose hold was refused, so the refused init neither changes how
    /// the socket's existing hold is counted nor leaves an entry behind. `previous` is what
    /// `note_auto_stop_stand_down` returned.
    pub(crate) fn restore_auto_stop_stand_down(&self, socket: u64, label: &str, previous: bool) {
        let Ok(mut holders) = self.holders.lock() else {
            return;
        };
        let key = (socket, label.to_owned());
        if previous {
            holders.auto_stop_stands_down.insert(key);
        } else {
            holders.auto_stop_stands_down.remove(&key);
        }
    }

    /// TEAL-838: a registration was held; the resident re-reads who writes and tells every live
    /// holder, the new one included, who it is (`auto-stop-writer`).
    pub(crate) fn auto_stop_holders_changed(&self) {
        if let Some(algos) = &self.algos {
            let _ = algos.send(crate::algos::AlgoInput::AutoStopHolders);
        }
    }

    /// TEAL-838: a registration left; the resident re-reads who writes now, so taking over from
    /// a client that maintained starts its settle at once rather than at the next idle round.
    pub(crate) fn auto_stop_holder_left(&self) {
        if !self.resident_auto_stop {
            return;
        }
        if let Some(algos) = &self.algos {
            let _ = algos.send(crate::algos::AlgoInput::AutoStopHolderLeft);
        }
    }

    /// TEAL-1060: tells the resident of the whole orders an engine command (as JSON) places, before
    /// it is sent; the watch tells it their answer.
    pub(crate) fn watch_whole_orders(
        &self,
        command: &serde_json::Value,
    ) -> Option<crate::resident_auto_stop::WholeOrdersWatch> {
        let algos = self.algos.as_ref().filter(|_| self.resident_auto_stop)?;
        if command["op"] != "placeOrders" {
            return None;
        }
        let orders: Vec<_> = command["orders"]
            .as_array()?
            .iter()
            .filter_map(|order| serde_json::from_value(order.clone()).ok())
            .collect();
        let algos = algos.clone();
        crate::resident_auto_stop::watch_whole_orders(&self.venue, &orders, move |input| {
            let _ = algos.send(crate::algos::AlgoInput::WholeOrders(input));
        })
    }

    /// Sends a frame, if given, to every live socket holding this account.
    fn reach_live(&self, text: Option<String>) -> crate::algos::Holding {
        let holders = self.holders.lock().unwrap();
        let mut holding = crate::algos::Holding {
            client_writes_auto_stop: holders.client_writes_auto_stop(),
            maintaining_holds: holders.maintaining_holds,
            ..Default::default()
        };
        for (id, holder) in &holders.by_id {
            match holder {
                Some(live) => {
                    holding.live.push(*id);
                    if let Some(text) = &text {
                        if self.identity.is_some()
                            && let Some(labels) = holders.labels.get(id)
                        {
                            for live in labels.values().flatten() {
                                (live.outbox)(text.clone());
                            }
                        } else {
                            (live.outbox)(text.clone());
                        }
                    }
                }
                None => holding.parked = true,
            }
        }
        holding
    }

    /// The current signing socket's outbox, for notices about the account itself.
    pub fn notify(&self, text: String) {
        let holders = self.holders.lock().unwrap();
        if let Some(Some(live)) = holders.signing.and_then(|id| holders.by_id.get(&id)) {
            (live.outbox)(text);
        }
    }

    fn live_outboxes(&self) -> Vec<Outbox> {
        let holders = self.holders.lock().unwrap();
        let mut outboxes = Vec::new();
        for (id, live) in &holders.by_id {
            if let Some(labels) = holders.labels.get(id).filter(|labels| !labels.is_empty()) {
                outboxes.extend(labels.values().flatten().map(|live| live.outbox.clone()));
            } else if let Some(live) = live {
                outboxes.push(live.outbox.clone());
            }
        }
        outboxes
    }

    /// One outbox per holding socket, its first live label's when it holds several: a
    /// stop notice is one event per socket, not one per registration on it. `joining`
    /// is told through its own output instead.
    fn live_socket_outboxes(&self, joining: u64) -> Vec<Outbox> {
        let holders = self.holders.lock().unwrap();
        let mut outboxes = Vec::new();
        for (id, live) in holders.by_id.iter().filter(|(id, _)| **id != joining) {
            let labelled = holders.labels.get(id).and_then(|labels| {
                labels
                    .iter()
                    .filter_map(|(label, live)| live.as_ref().map(|live| (label, live)))
                    .min_by(|a, b| a.0.cmp(b.0))
                    .map(|(_, live)| live.outbox.clone())
            });
            if let Some(outbox) = labelled.or_else(|| live.as_ref().map(|live| live.outbox.clone()))
            {
                outboxes.push(outbox);
            }
        }
        outboxes
    }

    /// Signing and the proxy token follow this socket, which already holds the account.
    pub fn sign_through_socket(&self, id: u64, outbox: Outbox, token: Option<(String, u64)>) {
        self.hold(id, Live { outbox, token });
    }

    pub(crate) fn update_reply_outbox(&self, id: u64, outbox: Outbox, label: &str) {
        let mut holders = self.holders.lock().unwrap();
        if let Some(Some(live)) = holders.by_id.get_mut(&id) {
            live.outbox = outbox.clone();
        }
        if let Some(Some(live)) = holders
            .labels
            .get_mut(&id)
            .and_then(|labels| labels.get_mut(label))
        {
            live.outbox = outbox;
        }
    }
}

/// TEAL-835: the resident Auto SL gate a private account's algo host gets while the box flag is
/// on. It holds the signer, account and registry weakly, so it never extends their lives, and
/// reads at each write whether this account is still published (the registry's current entry
/// for its key, its holders not yet disposed) and the resident key can still sign: false once
/// replaced, retired, COSIGNED, revoked or wiped. Replacement is read from the registry, which
/// installs a successor before the old account's holders are disposed, and retirement from the
/// holders, not the algo host's `Dispose`, which arrives later; a settings successor sharing the
/// key keeps it signing, so the key alone cannot fence the old account.
/// The resident Auto SL gate a build gives its algo host, when the box flag is on.
fn resident_auto_stop_gate_when(
    enabled: bool,
    public_only: bool,
    signing: &Arc<AccountSigner>,
    owner: &Arc<Mutex<Option<std::sync::Weak<Account>>>>,
    registry: &Arc<LabelState<AccountEntries>>,
    holds: crate::resident_auto_stop::Holds,
) -> Option<crate::resident_auto_stop::Gate> {
    if !enabled || public_only {
        return None;
    }
    let (signing, owner) = (Arc::downgrade(signing), owner.clone());
    let (registry, publishing) = (Arc::downgrade(registry), Arc::downgrade(registry));
    let account = move || {
        owner
            .lock()
            .ok()
            .and_then(|owner| owner.as_ref().and_then(std::sync::Weak::upgrade))
    };
    let (current, delivered, sending) = (account.clone(), account.clone(), account.clone());
    let (admitting, authorizing) = (signing.clone(), signing.clone());
    let fencing = registry.clone();
    Some(crate::resident_auto_stop::Gate {
        may_write: Arc::new(move || {
            current().is_some_and(|account| {
                publishing.upgrade().is_some_and(|entries| {
                    entries
                        .lock()
                        .is_ok_and(|accounts| is_current(&accounts, &account))
                }) && account
                    .holders
                    .lock()
                    .is_ok_and(|holders| !holders.disposed)
            }) && signing
                .upgrade()
                .is_some_and(|signing| signing.resident_available())
        }),
        admit: Arc::new(move |revision, maintaining, enqueue| {
            resident_may_send(&account, &registry, revision, maintaining, || {
                let hold = admitting.upgrade()?.hold_resident()?;
                enqueue();
                Some(hold)
            })
        }),
        delivered: Arc::new(move || {
            delivered().map_or(0, |account| account.running.risk_revision())
        }),
        authority: Arc::new(move |revision, maintaining| {
            let lease = authorizing.upgrade()?.resident_authority()?;
            let (account, registry) = (sending.clone(), fencing.clone());
            // #4464 review J2: the count the resident's settle check read, never a fresh one: a
            // maintaining client held since, even one gone before the engine claims the write,
            // may have written its side
            Some(Arc::new(move || {
                resident_may_send(&account, &registry, revision, maintaining, || lease())
            }))
        }),
        holds,
    })
}

/// `AccountSigner::hold_resident` for the algo host's background writes, held weakly.
fn resident_holder(signing: &Arc<AccountSigner>) -> crate::algos::ResidentSigner {
    let signing = Arc::downgrade(signing);
    Arc::new(move || signing.upgrade()?.hold_resident())
}

/// `AccountSigner::resident_authority` for those writes, held weakly.
fn resident_authority(signing: &Arc<AccountSigner>) -> crate::algos::ResidentAuthority {
    let signing = Arc::downgrade(signing);
    Arc::new(move || signing.upgrade()?.resident_authority())
}

/// Runs `take` while the resident may send on `revision`: the account is still the registry's
/// current entry, its holders not disposed, no live client writes Auto SL (TEAL-838: one standing
/// down does not), no maintaining client held it since `maintaining` (the count the resident's
/// settle check read, #4464 review J2) and no newer
/// revision was delivered. It runs under the registry's `accounts` lock, then the account's holders lock, the
/// order `stop` and a return to the browser take them, so none of those lands between the checks
/// and what `take` holds (the resident signer or a signing lease, under the signer lock last).
fn resident_may_send<T>(
    account: &impl Fn() -> Option<Arc<Account>>,
    registry: &std::sync::Weak<LabelState<AccountEntries>>,
    revision: u64,
    maintaining: u64,
    take: impl FnOnce() -> Option<T>,
) -> Option<T> {
    let account = account()?;
    let entries = registry.upgrade()?;
    let accounts = entries.lock().ok()?;
    let holders = account.holders.lock().ok()?;
    if !is_current(&accounts, &account)
        || holders.disposed
        || holders.client_writes_auto_stop()
        || holders.maintaining_holds > maintaining
        || account.running.risk_revision() > revision
    {
        return None;
    }
    take()
}

/// Whether `account` is still the registry's entry for its key: a replacement installs its
/// successor before the old account's holders are disposed.
fn is_current(accounts: &AccountEntries, account: &Arc<Account>) -> bool {
    accounts
        .get(&(account.user.clone(), account.registry_name().to_owned()))
        .is_some_and(|current| Arc::ptr_eq(current, account))
}

/// How an account's algo host reaches its sockets, without a cycle back to it.
fn algo_reach(
    owner: Arc<Mutex<Option<std::sync::Weak<Account>>>>,
) -> (crate::algos::Emit, crate::algos::Broadcast) {
    let upgrade = |owner: &Mutex<Option<std::sync::Weak<Account>>>| {
        owner
            .lock()
            .unwrap()
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
    };
    let emit_owner = owner.clone();
    (
        Box::new(move |text| {
            if let Some(account) = upgrade(&emit_owner) {
                account.notify(text);
            }
        }),
        Box::new(move |text| {
            upgrade(&owner).map_or_else(Default::default, |account| account.reach_live(text))
        }),
    )
}

struct Parked {
    user: String,
    /// The socket that parked these accounts.
    socket: u64,
    accounts: Vec<(Arc<Account>, u64)>,
    /// The grace window's end. Checked by every claim, so a late expiry timer never extends it.
    expires_at: tokio::time::Instant,
    alias_until: Option<u64>,
    /// The one socket whose resume consumed this id; only it may claim DELEGATED labels.
    resumed_by: Option<u64>,
    /// In-band proof issued to the parking socket; never part of a URL.
    proof: Option<String>,
}

type AccountEntries = HashMap<(String, String), Arc<Account>>;

type PendingInits = Arc<Mutex<HashMap<(String, String), InitIncarnation>>>;

struct InitIncarnation {
    fingerprint: String,
    public_only: bool,
    builder_fee_policy: BuilderFeePolicy,
    attempts: Vec<Arc<AtomicBool>>,
    probes: Vec<Arc<AtomicBool>>,
}

#[derive(Clone)]
struct InitAuthority {
    current: Arc<AtomicBool>,
    lease: Option<crate::router_lease::Permit>,
    probe_lease: Option<crate::router_lease::Permit>,
    admission_expires_at: Option<u64>,
    probe_current: Option<Arc<AtomicBool>>,
    probe_deadline: Option<tokio::time::Instant>,
    proved_registration: Option<Arc<safe_cex_crypto::admission::PublicKey>>,
}

impl InitAuthority {
    fn check(&self) -> Result<(), String> {
        if !self.current.load(Ordering::Acquire) {
            return Err("Account init superseded; initialization stopped".into());
        }
        if self
            .probe_current
            .as_ref()
            .is_some_and(|current| !current.load(Ordering::Acquire))
        {
            return Err("Account settings changed during verification".into());
        }
        if self.lease.as_ref().is_some_and(|lease| !lease.allowed()) {
            return Err("Router lease expired; initialization stopped".into());
        }
        if self
            .probe_lease
            .as_ref()
            .is_some_and(|lease| !lease.allowed())
        {
            return Err("Account verification expired; initialization stopped".into());
        }
        Ok(())
    }

    fn check_admission(&self) -> Result<(), String> {
        self.check()?;
        if self
            .probe_deadline
            .is_some_and(|deadline| tokio::time::Instant::now() >= deadline)
        {
            return Err("Account verification expired; initialization stopped".into());
        }
        if self
            .admission_expires_at
            .is_some_and(|expiry| expiry <= now_ms())
        {
            return Err("Account verification expired; initialization stopped".into());
        }
        Ok(())
    }
}

struct InitAttempt<'a> {
    pending: &'a PendingInits,
    bars: &'a Mutex<DelegatedBars>,
    parked: &'a Mutex<HashMap<String, Parked>>,
    notices: &'a Notices,
    /// The resume ID the publishing init's session resumed from; set before `publish`.
    joining_resumed_from: Option<String>,
    /// The publishing init's socket, told a fee retirement it causes through its output.
    joining_socket: Option<u64>,
    fee_stop_joiners: &'a FeeStopJoiners,
    /// A DELEGATED claim: the bar its `ProbePermit` saw on arrival (`None`: no bar).
    /// It lifts only that bar; one set after it arrived is a newer choice and wins.
    claim: Option<Option<tokio::time::Instant>>,
    key: (String, String),
    authority: InitAuthority,
    builder_fee_policy: BuilderFeePolicy,
    /// Admission only: an account can subsequently be held by other tokens.
    expires_at_ms: Option<u64>,
    published: bool,
    /// Keep the reset registration alive through construction and publication.
    _probe: Option<ProbePermit>,
    budget: &'a resident_budget::Budget,
    resident_reservation: Option<resident_budget::Reservation<'a>>,
    _flowstack_slot: Option<flowstack_cap::Reservation>,
    retired_resident: Option<Arc<Account>>,
    fee_rebuild_source: Option<Arc<Account>>,
}

impl InitAttempt<'_> {
    fn forget(&self, pending: &mut HashMap<(String, String), InitIncarnation>) {
        if let Some(incarnation) = pending.get_mut(&self.key) {
            incarnation
                .attempts
                .retain(|current| !Arc::ptr_eq(current, &self.authority.current));
            if incarnation.attempts.is_empty() && incarnation.probes.is_empty() {
                pending.remove(&self.key);
            }
        }
    }

    fn publish(
        &mut self,
        accounts: &LabelState<AccountEntries>,
        account: &Arc<Account>,
    ) -> Result<Option<Arc<Account>>, String> {
        // Serialize the final check and insertion with a newer init's admission.
        let mut pending = self.pending.lock().unwrap();
        let mut accounts = accounts.lock().unwrap();
        if let Some(source) = &self.fee_rebuild_source
            && (!accounts
                .get(&self.key)
                .is_some_and(|current| Arc::ptr_eq(current, source))
                || !source
                    .delegated()
                    .zip(account.delegated())
                    .is_some_and(|(previous, next)| Arc::ptr_eq(&previous, &next)))
        {
            return Err("The account registration changed; account not attached".into());
        }
        self.authority.check_admission()?;
        crate::auth::Verifier::check_expiry(self.expires_at_ms, now_ms())?;
        if let Some(current) = accounts.get(&self.key)
            && !current.is_public()
            && !account.is_public()
        {
            let old = *current.builder_fee_policy.lock().unwrap();
            let mut new = account.builder_fee_policy.lock().unwrap();
            if !old.accepts(*new) {
                return Err(STALE_BUILDER_FEE_POLICY.into());
            }
            *new = old.newest(*new);
        }
        if !account.is_public()
            && let Some(incarnation) = pending.get(&self.key).filter(|entry| !entry.public_only)
        {
            let latest = incarnation.builder_fee_policy;
            let mut policy = account.builder_fee_policy.lock().unwrap();
            if !latest.accepts(*policy) {
                return Err(STALE_BUILDER_FEE_POLICY.into());
            }
            *policy = latest.newest(*policy);
        }
        if !account.is_public()
            && let Some(bar) = self
                .bars
                .lock()
                .unwrap()
                .get(&self.key)
                .filter(|bar| bar.until > tokio::time::Instant::now())
        {
            let mut policy = account.builder_fee_policy.lock().unwrap();
            if !bar.builder_fee_policy.accepts(*policy) {
                return Err(STALE_BUILDER_FEE_POLICY.into());
            }
            *policy = bar.builder_fee_policy.newest(*policy);
        }
        // Renewal and replacement are atomic with the old owner's retention
        // cleanup. No failed or unpublished successor can renew that owner.
        if account
            .delegated()
            .as_ref()
            .is_some_and(|resident| !resident.admit())
        {
            return Err("account stopped".into());
        }
        if account.delegated().is_some() {
            self.check_delegated_bar()?;
            if let Some(reservation) = &self.resident_reservation {
                self.retired_resident = reservation.commit_replacement(&mut accounts)?;
            } else {
                self.budget.check(&accounts, &self.key, None)?;
            }
            self.lift_delegated_bar();
        }
        if let Some(current) = accounts.get(&self.key)
            && !current.is_public()
            && !account.is_public()
            && !Arc::ptr_eq(current, account)
            && current.builder_fee_policy.lock().unwrap().exempt
                != account.builder_fee_policy.lock().unwrap().exempt
        {
            // Before the successor is visible, so no parked session can miss it.
            claim_fee_stop_for_parked(
                self.parked,
                self.notices,
                current,
                self.joining_resumed_from.as_deref(),
            );
            if let Some(socket) = self.joining_socket {
                note_fee_stop_joiner(self.fee_stop_joiners, socket, current);
            }
            current.handle.begin_disposal(DisposalCause::Replaced);
            current.running.fence_algo_commands();
            current
                .running
                .fence_stopped_twaps(tokio::time::Instant::now() + retention::DELEGATED_RETENTION);
        }
        let replaced = accounts.insert(self.key.clone(), account.clone());
        self.forget(&mut pending);
        self.published = true;
        Ok(replaced)
    }
}

impl InitAttempt<'_> {
    /// Refuses a DELEGATED account the user released, unless this init's explicit claim
    /// saw that same bar. Callers hold the `accounts` lock, so a release cannot interleave.
    fn check_delegated_bar(&self) -> Result<(), String> {
        let mut bars = self.bars.lock().unwrap();
        let now = tokio::time::Instant::now();
        bars.retain(|_, bar| bar.until > now);
        match bars.get(&self.key) {
            Some(bar) if self.claim != Some(Some(bar.until)) => Err(DELEGATED_RELEASED.into()),
            _ => Ok(()),
        }
    }

    /// Removes the bar this claim saw, once its DELEGATED mode is actually established.
    fn lift_delegated_bar(&self) {
        let mut bars = self.bars.lock().unwrap();
        if let Some(seen) = self.claim.flatten()
            && bars.get(&self.key).is_some_and(|bar| bar.until == seen)
        {
            bars.remove(&self.key);
        }
    }
}

const STALE_BUILDER_FEE_POLICY: &str =
    "Builder fee policy changed; refresh the Tealstreet session before reattaching";

/// A DELEGATED join of an account an explicit Cosigned choice released.
pub(crate) const DELEGATED_RELEASED: &str = "Cosigned was chosen for this account in another tab or on another device; choose Delegated again to switch back";

impl Drop for InitAttempt<'_> {
    fn drop(&mut self) {
        if !self.published {
            self.authority.current.store(false, Ordering::Release);
        }
        let mut pending = self.pending.lock().unwrap();
        self.forget(&mut pending);
    }
}

pub struct Registry {
    pub public_topics: Arc<crate::public_topics::PublicTopics>,
    pub user_drains: crate::user_drain::Users,
    pub router_leases: Arc<crate::router_lease::Users>,
    pub interruptions: Arc<crate::interruption::Notices>,
    accounts: Arc<LabelState<AccountEntries>>,
    pending_inits: PendingInits,
    proof_queues: proof_queue::ProofQueues,
    resident_budget: resident_budget::Budget,
    flowstack_cap: flowstack_cap::FlowstackCap,
    /// Told of each account after it is published; the router's heartbeat reads it.
    pub partner_accounts: partner_accounts::PartnerAccounts,
    parked: Mutex<HashMap<String, Parked>>,
    /// Only an init carrying an explicit Delegated choice (`claimDelegated`) lifts one.
    /// Lock order: `accounts` before this.
    delegated_bars: Mutex<DelegatedBars>,
    released_twaps: ReleasedTwaps,
    /// TEAL-835: each account's resident Auto SL held placements, by `(user, registry_name)`,
    /// so a rebuilt account's resident inherits them; memory only, never past this box.
    resident_holds: Mutex<HashMap<(String, String), crate::resident_auto_stop::Holds>>,
    /// TEAL-656: one automation dispatch at a time per account, across account rebuilds.
    pub(crate) automation_lanes: Arc<crate::automation_lanes::Lanes>,
    /// Resumable sessions still open, by resume id: a resume of one whose drop
    /// the server has not seen yet (no close frame) takes it over.
    open: Mutex<HashMap<String, OpenSession>>,
    threads: EngineThreads,
    ids: AtomicU64,
    engine_config: ServerConfig,
    pub resume_grace: Duration,
    /// The process is going away: no new account starts.
    stopping: AtomicBool,
    /// Sticky before forced cleanup starts, until explicit undrain.
    box_forced: AtomicBool,
    /// The operator's drain before a restart (see DESIGN "Drain and roll").
    drain: tokio::sync::watch::Sender<Drain>,
    /// Bumped as any account's chases or TWAPs end.
    algos_ended: Arc<tokio::sync::watch::Sender<u64>>,
    /// 5-10 account starts per second per egress IP, with jitter (DESIGN sizing).
    pacer: crate::pacing::Pacer,
    fairness: crate::admission_fairness::Fairness,
    venue_budget: Arc<crate::venue_budget::Budget>,
    /// Why algos stopped while no browser was there to see it, one per
    /// (user, account), for that account's next init.
    notices: Notices,
    /// When each user last opened a socket, and was last logged as not returning.
    presence: Arc<Mutex<HashMap<String, Presence>>>,
    /// Fee policy and verified token issuance for each authenticated socket.
    builder_fee_policies: Mutex<HashMap<u64, BuilderFeePolicy>>,
    /// Sessions whose verified proxy token names a BloFin BrokerID (TEAL-634).
    blofin_broker_sockets: Mutex<HashMap<u64, String>>,
    /// The resume ID each open socket resumed from, while it lives.
    resumed_from_sockets: Mutex<HashMap<u64, String>>,
    fee_stop_joiners: FeeStopJoiners,
    /// The last forced-reset repair of each (user, account, topic) in this process.
    repairs: Mutex<HashMap<(String, String, String), std::time::Instant>>,
    /// AGT-37 box -> gateway lane; `None` emits nothing and arms no timer.
    /// The event link's outbox; `None` turns transitions off.
    pub(crate) events: Option<Arc<crate::event_link::Outbox>>,
    /// Seeded test accounts can retain their pre-admission fixture setup.
    #[cfg(any(test, feature = "test-support"))]
    join_admission_override: Option<bool>,
    /// Test-only loopback routing; normal construction and transport run unchanged.
    #[cfg(any(test, feature = "test-support"))]
    construction_test_plans: HashMap<String, RoutingPlan>,
    #[cfg(test)]
    e2e_venue: Option<crate::delegated_e2e_io::MockVenue>,
    /// Overrides the box's resident Auto SL flag for builds in this registry.
    #[cfg(test)]
    resident_auto_stop_override: Option<bool>,
    #[cfg(test)]
    local_proof_bindings:
        HashMap<(String, String), Arc<safe_cex_crypto::admission::identity::Projection>>,
}

pub(crate) struct LiveAlgoAccounts {
    pub accounts: Vec<Arc<Account>>,
    membership: u64,
    candidates: Vec<(Arc<Account>, u64)>,
}

impl LiveAlgoAccounts {
    pub fn unchanged(&self, registry: &Registry) -> bool {
        !registry.stopping.load(Ordering::Acquire)
            && self.membership == registry.accounts.version()
            && self.candidates.iter().all(|(account, signing)| {
                *signing == account.signing.label_version() && account.running.io_allowed()
            })
    }
}

/// A chart's forced reset repairs its upstream stream at most this often per account and topic.
pub const REPAIR_EVERY: Duration = Duration::from_secs(30);

#[derive(Clone)]
struct Presence {
    socket_at: std::time::Instant,
    told_at: Option<std::time::Instant>,
    chat_handle: Option<crate::auth::ChatHandle>,
}

/// How long after its session is disposed for no browser a user may stay away unlogged.
const RETURN_WAIT: Duration = Duration::from_secs(5 * 60);
/// A user absent again within this is not logged again.
const RETURN_LOG_EVERY: Duration = Duration::from_secs(60 * 60);

/// An opaque, stable tag for a user in logs: never the raw id. The same form as the
/// routing Worker's tag (the first six bytes of SHA-256, hex), so the journals line up.
pub fn user_tag(user: &str) -> String {
    safe_cex_crypto::sha256(user.as_bytes())[..6]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn user_log_label(user: &str, chat_handle: Option<&crate::auth::ChatHandle>) -> String {
    let tag = user_tag(user);
    match chat_handle {
        Some(handle) => format!("{tag} chat={}", handle.as_str()),
        None => tag,
    }
}

/// The operator's drain of this box before a restart.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Drain {
    #[default]
    Off,
    /// Sockets move as their accounts' chases and TWAPs end; users new here are moved.
    Waiting,
    /// Break-glass: algos were stopped and told; every socket moves.
    Now,
}

/// A still-open resumable session, as a resume of its id reaches it.
struct OpenSession {
    user: String,
    /// The in-band proof issued to this session; a takeover must present it.
    proof: String,
    socket: u64,
    /// Tells its socket loop to close now, as though the drop had been seen.
    close: Arc<tokio::sync::Notify>,
    /// Told once its accounts are parked.
    parked: Vec<tokio::sync::oneshot::Sender<()>>,
}

/// Why an account's algos stopped, until each session owed it has been told.
struct StopRecord {
    at: tokio::time::Instant,
    /// Stops still owed to each resume ID, oldest first. One is consumed only once
    /// its frames were all accepted by that recipient's output.
    owed: HashMap<String, Vec<OwedStop>>,
    /// The latest expiry stop for a session that cannot be its owner (a reopened
    /// tab, another device), until one such session has been told.
    other: Option<crate::algos::Kept>,
}

/// One stop owed to one resume ID. A builder-fee retirement claims its parked
/// recipients before its successor is published, so `kept` is `None` until the
/// retired algo host reports what it stopped.
struct OwedStop {
    generation: Option<u64>,
    kept: Option<crate::algos::Kept>,
}

/// A session that took a claim still waiting for its outcomes: they go to its live
/// output when they are ready, and stay owed if that output refuses them.
struct NoticeWaiter {
    out: crate::out::Out,
    label: String,
}

/// Stop notices by (user, account, source fingerprint), even while unregistered.
type NoticeKey = (String, String, String);

#[derive(Default)]
struct NoticeState {
    records: HashMap<NoticeKey, StopRecord>,
    waiters: HashMap<(NoticeKey, String), NoticeWaiter>,
    /// Builder-fee retirements whose host has reported, and live holders been told.
    reported: HashMap<u64, tokio::time::Instant>,
}

impl NoticeState {
    fn expire(&mut self) {
        self.records
            .retain(|_, record| record.at.elapsed() < NOTICE_TTL);
        self.reported.retain(|_, at| at.elapsed() < NOTICE_TTL);
        let records = &self.records;
        self.waiters
            .retain(|(key, owner), _| records.get(key).is_some_and(|r| r.owed.contains_key(owner)));
    }
}

type Notices = Arc<Mutex<NoticeState>>;

static FEE_STOP_GENERATION: AtomicU64 = AtomicU64::new(1);

impl NoticeState {
    fn record(&mut self, key: &NoticeKey) -> &mut StopRecord {
        let record = self
            .records
            .entry(key.clone())
            .or_insert_with(|| StopRecord {
                at: tokio::time::Instant::now(),
                owed: HashMap::new(),
                other: None,
            });
        record.at = tokio::time::Instant::now();
        record
    }

    fn drop_if_settled(&mut self, key: &NoticeKey) {
        if self
            .records
            .get(key)
            .is_some_and(|record| record.owed.is_empty() && record.other.is_none())
        {
            self.records.remove(key);
        }
    }
}

/// What [`Registry::deliver_notices`] sends; `recipient` is `None` only for tests,
/// which take every ready stop as sent and keep any claim under `from`.
fn deliver_owed(
    notices: &mut NoticeState,
    key: &NoticeKey,
    from: Option<&str>,
    recipient: Option<(&str, &crate::out::Out, &str)>,
) -> Vec<crate::algos::Kept> {
    let send = |kept: &crate::algos::Kept| {
        recipient.is_none_or(|(_, out, label)| {
            kept.frames(label).into_iter().all(|frame| out.send(frame))
        })
    };
    let Some(record) = notices.records.get_mut(key) else {
        return Vec::new();
    };
    let own = recipient.map(|(resume_id, _, _)| resume_id);
    let mut owed = Vec::new();
    let mut owner = false;
    for id in from.into_iter().chain(own.filter(|own| Some(*own) != from)) {
        if let Some(stops) = record.owed.remove(id) {
            owner = true;
            owed.extend(stops);
        }
    }
    let mut delivered = Vec::new();
    if !owner {
        if let Some(kept) = record.other.take() {
            if send(&kept) {
                delivered.push(kept);
            } else {
                record.other = Some(kept);
            }
        }
        notices.drop_if_settled(key);
        return delivered;
    }
    let mut refused = false;
    let mut remaining = Vec::new();
    for stop in owed {
        match &stop.kept {
            Some(kept) if !refused && send(kept) => delivered.push(kept.clone()),
            Some(_) => {
                refused = true;
                remaining.push(stop);
            }
            None => remaining.push(stop),
        }
    }
    let waiting = !refused && remaining.iter().any(|stop| stop.kept.is_none());
    // As before per-recipient claims: once every owner has heard, nobody else is told.
    if remaining.is_empty() && record.owed.is_empty() {
        record.other = None;
    }
    if let Some(holder) = own.or(from)
        && !remaining.is_empty()
    {
        record.owed.insert(holder.to_owned(), remaining);
        if waiting && let Some((own, out, label)) = recipient {
            notices.waiters.insert(
                (key.clone(), own.to_owned()),
                NoticeWaiter {
                    out: out.clone(),
                    label: label.to_owned(),
                },
            );
        }
    }
    notices.drop_if_settled(key);
    delivered
}

/// Sends newly ready stops to the sessions that took their claims while waiting.
fn flush_notice_waiters(notices: &mut NoticeState, key: &NoticeKey) {
    let owners: Vec<String> = notices
        .waiters
        .keys()
        .filter(|(waiting, _)| waiting == key)
        .map(|(_, owner)| owner.clone())
        .collect();
    for owner in owners {
        let Some(waiter) = notices.waiters.remove(&(key.clone(), owner.clone())) else {
            continue;
        };
        if notices
            .records
            .get(key)
            .is_some_and(|record| record.owed.contains_key(&owner))
        {
            deliver_owed(
                notices,
                key,
                None,
                Some((&owner, &waiter.out, &waiter.label)),
            );
        }
    }
}

/// The retired algo host reported what one builder-fee stop ended; an empty
/// report owes nobody anything.
fn fill_fee_stop(
    notices: &mut NoticeState,
    key: &NoticeKey,
    generation: u64,
    kept: &crate::algos::Kept,
) {
    notices
        .reported
        .insert(generation, tokio::time::Instant::now());
    let Some(record) = notices.records.get_mut(key) else {
        return;
    };
    let empty = *kept == crate::algos::Kept::default();
    for stops in record.owed.values_mut() {
        stops.retain(|stop| !(empty && stop.generation == Some(generation)));
        for stop in stops
            .iter_mut()
            .filter(|stop| stop.generation == Some(generation))
        {
            stop.kept = Some(kept.clone());
        }
    }
    record.owed.retain(|_, stops| !stops.is_empty());
    record.at = tokio::time::Instant::now();
    flush_notice_waiters(notices, key);
    notices.expire();
    notices.drop_if_settled(key);
}

/// A claimed retirement that will not stop: its recipients are owed nothing.
fn release_fee_stop_claim(notices: &Notices, account: &Account) {
    if let Some(generation) = account.fee_stop_claim.lock().unwrap().take() {
        let mut notices = notices.lock().unwrap();
        fill_fee_stop(
            &mut notices,
            &account.fee_notice_key(),
            generation,
            &crate::algos::Kept::default(),
        );
    }
}

/// Fee retirements each socket is told only through its own joining or releasing output.
type FeeStopJoiners = Mutex<HashMap<u64, Vec<std::sync::Weak<Account>>>>;

/// Records that `socket` hears `retired`'s claimed fee stop live: if it parks before the
/// retired host reports, that output is closing, so `park` owes the stop to its session.
fn note_fee_stop_joiner(joiners: &FeeStopJoiners, socket: u64, retired: &Arc<Account>) {
    let mut joiners = joiners.lock().unwrap();
    joiners.retain(|_, retired| {
        retired.retain(|account| account.strong_count() > 0);
        !retired.is_empty()
    });
    joiners
        .entry(socket)
        .or_default()
        .push(Arc::downgrade(retired));
}

/// Claims a builder-fee stop for every session parked on `account`, before its
/// successor can be published or a park can expire. Callers hold the accounts lock.
/// `joining` is the resume ID the session causing the retirement resumed from: it is
/// told through its joining output, so that park claims nothing.
fn claim_fee_stop_for_parked(
    parked: &Mutex<HashMap<String, Parked>>,
    notices: &Notices,
    account: &Arc<Account>,
    joining: Option<&str>,
) {
    let mut claim = account.fee_stop_claim.lock().unwrap();
    if claim.is_some() {
        return;
    }
    let generation = FEE_STOP_GENERATION.fetch_add(1, Ordering::Relaxed);
    *claim = Some(generation);
    let owners: Vec<String> = parked
        .lock()
        .unwrap()
        .iter()
        .filter(|(resume, parked)| {
            joining != Some(resume.as_str())
                && parked
                    .accounts
                    .iter()
                    .any(|(held, _)| Arc::ptr_eq(held, account))
        })
        .map(|(resume, _)| resume.clone())
        .collect();
    if owners.is_empty() {
        return;
    }
    let mut notices = notices.lock().unwrap();
    notices.expire();
    let record = notices.record(&account.fee_notice_key());
    for owner in owners {
        record.owed.entry(owner).or_default().push(OwedStop {
            generation: Some(generation),
            kept: None,
        });
    }
}

/// How long an undelivered stop notice waits for the account's next init.
pub const NOTICE_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Hyro's hosted endpoint map is derived only from the native canonical origin.
/// If that origin is absent, refuse instead of falling back to Bybit.
pub const HYROTRADER_UNHOSTED: &str = "HyroTrader accounts cannot run on the hosted server: its HyroTrader endpoints are not configured. Turn hosted mode off for this account.";

/// A venue the server cannot run correctly is refused at init, never started degraded.
pub fn refuse_unhosted(venue: &str) -> Result<(), String> {
    if venue == "hyrotrader" && resolve::rest_base_url(venue, false).is_err() {
        return Err(HYROTRADER_UNHOSTED.into());
    }
    Ok(())
}

/// As NX `BYBIT_SITE_ID_EXCHANGES`: only these venues have a regional site.
const BYBIT_SITE_VENUES: [&str; 3] = ["bybit", "bybitinverse", "bybitspot"];
/// Venues that read the Hyperliquid builder and vault; the browser sends the
/// builder with every account's init, whatever its venue.
const HYPERLIQUID_VENUES: [&str; 2] = ["hyperliquid", "hyperliquidspot"];
const OKX_VENUES: [&str; 4] = ["okx", "okxeu", "okxdemo", "okxeudemo"];

/// A Bybit site on another venue would change nothing the browser engine does,
/// so the init is refused rather than trusted to route.
pub fn refuse_misplaced_site(init: &InitPayload) -> Result<(), String> {
    let has_site = init
        .bybit_site_id
        .as_ref()
        .is_some_and(|site| !site.is_empty());
    if has_site && !BYBIT_SITE_VENUES.contains(&init.exchange_name.as_str()) {
        return Err(format!(
            "bybitSiteId applies only to Bybit accounts, not {}",
            init.exchange_name
        ));
    }
    Ok(())
}

/// Carries the verified fee policy for the lifetime of an authenticated socket.
pub(crate) struct BuilderFeeExemptSocket {
    registry: Arc<Registry>,
    socket: u64,
}

impl BuilderFeeExemptSocket {
    pub(crate) fn mark(registry: &Arc<Registry>, socket: u64, policy: BuilderFeePolicy) -> Self {
        registry
            .builder_fee_policies
            .lock()
            .unwrap()
            .insert(socket, policy);
        Self {
            registry: registry.clone(),
            socket,
        }
    }
}

impl Drop for BuilderFeeExemptSocket {
    fn drop(&mut self) {
        self.registry
            .builder_fee_policies
            .lock()
            .unwrap()
            .remove(&self.socket);
    }
}

/// A session whose verified proxy token carried `blofinBrokerId` (TEAL-634): BloFin
/// accounts it builds send that BrokerID as the payload `brokerId`, until the session ends.
pub(crate) struct BlofinBrokerSocket {
    registry: Arc<Registry>,
    socket: u64,
}

impl BlofinBrokerSocket {
    pub(crate) fn mark(registry: &Arc<Registry>, socket: u64, broker_id: String) -> Self {
        registry
            .blofin_broker_sockets
            .lock()
            .unwrap()
            .insert(socket, broker_id);
        Self {
            registry: registry.clone(),
            socket,
        }
    }
}

impl Drop for BlofinBrokerSocket {
    fn drop(&mut self) {
        self.registry
            .blofin_broker_sockets
            .lock()
            .unwrap()
            .remove(&self.socket);
    }
}

/// A socket that resumed a session: a builder-fee retirement its own init causes tells
/// it live, so the park it resumed is owed nothing, however often that ID is retried.
pub(crate) struct ResumedFromSocket {
    registry: Arc<Registry>,
    socket: u64,
}

impl ResumedFromSocket {
    pub(crate) fn mark(registry: &Arc<Registry>, socket: u64, resume_id: String) -> Self {
        registry
            .resumed_from_sockets
            .lock()
            .unwrap()
            .insert(socket, resume_id);
        Self {
            registry: registry.clone(),
            socket,
        }
    }
}

impl Drop for ResumedFromSocket {
    fn drop(&mut self) {
        self.registry
            .resumed_from_sockets
            .lock()
            .unwrap()
            .remove(&self.socket);
    }
}

/// A private BloFin account's built options with the building session's BrokerID as
/// `extra.blofinBrokerId`; every other build is unchanged. Init fields never reach it:
/// `engine_options` copies an allowlist without it.
fn with_session_blofin_broker_id(
    options: String,
    venue: &str,
    public_only: bool,
    broker_id: Option<String>,
) -> Result<String, String> {
    let Some(broker_id) = broker_id.filter(|_| !public_only && venue == "blofin") else {
        return Ok(options);
    };
    let mut value: Value =
        serde_json::from_str(&options).map_err(|_| "Invalid engine options".to_owned())?;
    let options = value.as_object_mut().ok_or("Invalid engine options")?;
    match options.entry("extra").or_insert_with(|| json!({})) {
        Value::Object(extra) => {
            extra.insert("blofinBrokerId".into(), broker_id.into());
        }
        _ => return Err("Invalid engine options".to_owned()),
    }
    Ok(value.to_string())
}

/// Built engine options with the exemption switch set. Init fields never reach
/// it: `engine_options` copies an allowlist, and `InitPayload` has no such field.
fn exempt_from_builder_fees(options: String) -> Result<String, String> {
    let mut value: Value =
        serde_json::from_str(&options).map_err(|_| "Invalid engine options".to_owned())?;
    value
        .as_object_mut()
        .ok_or("Invalid engine options")?
        .insert("builderFeeExempt".into(), true.into());
    Ok(value.to_string())
}

pub fn engine_options(init: &InitPayload, public_only: bool) -> Value {
    let mut options = Map::new();
    if let Some(tuning) = &init.tuning {
        options.insert(
            "tuning".into(),
            serde_json::to_value(tuning).expect("display tuning"),
        );
    }
    if !public_only && matches!(init.exchange_name.as_str(), "coinbase" | "coinbasespot") {
        options.insert(
            "coinbaseJwtAlgorithm".into(),
            serde_json::to_value(init.coinbase_jwt_algorithm.unwrap_or_default())
                .expect("Coinbase algorithm is a closed enum"),
        );
    }
    if !public_only {
        options.insert("key".into(), init.key.clone().into());
        if crate::delegated::probe::asterdex_v1_init(init) {
            options.insert("asterdex".into(), json!({"apiVersion":"v1"}));
        }
    }
    let text = [
        ("passphrase", &init.passphrase),
        ("applicationId", &init.application_id),
        ("apiKeyIndex", &init.api_key_index),
        ("paradexAddress", &init.paradex_address),
        ("subkeyAddress", &init.subkey_address),
        ("subaccount", &init.subaccount),
        ("orderlyExchangeId", &init.orderly_exchange_id),
        ("grvtTradingAccountId", &init.grvt_trading_account_id),
    ];
    for (field, value) in text {
        if let Some(value) = value.as_ref().filter(|value| !value.is_empty())
            && !public_only
        {
            options.insert(field.into(), value.clone().into());
        }
    }
    if init.exchange_name == "grvt"
        && !public_only
        && let Some(address) = init.grvt_signer_address.as_ref().filter(|v| !v.is_empty())
    {
        options.insert("grvtSignerAddress".into(), address.clone().into());
    }
    if init.testnet == Some(true) {
        options.insert("testnet".into(), true.into());
    }
    // Use the same canonical challenge origin as native routing; init JSON and
    // browser build overrides never select the hosted endpoint map.
    if init.exchange_name == "hyrotrader"
        && let Ok(rest) = resolve::rest_base_url("hyrotrader", init.testnet.unwrap_or(false))
        && let Some(authority) = rest.strip_prefix("https://")
    {
        options.insert(
            "endpoints".into(),
            json!({
                "rest": rest,
                "publicWs": format!("wss://{authority}/v5/public/linear"),
                "privateWs": format!("wss://{authority}/v5/private")
            }),
        );
    }
    // The page sets this in production; BloFin refuses orders without its broker id.
    options.insert("brokerAttribution".into(), true.into());
    let hyperliquid = HYPERLIQUID_VENUES.contains(&init.exchange_name.as_str());
    if let Some(vault) = init.vault.as_ref().filter(|vault| !vault.is_empty())
        && !public_only
        && hyperliquid
    {
        options.insert("vault".into(), vault.clone().into());
    }
    // As the browser engine: the site and the market toggles shape public data too.
    if let Some(site) = init.bybit_site_id.as_ref().filter(|site| !site.is_empty()) {
        options.insert("bybitSiteId".into(), site.clone().into());
    }
    for (field, enabled) in [
        ("enableSpotMarkets", init.enable_spot_markets),
        ("enableInverseMarkets", init.enable_inverse_markets),
        ("enableOptionMarkets", init.enable_option_markets),
    ] {
        if enabled == Some(true) {
            options.insert(field.into(), true.into());
        }
    }
    // An unusable builder falls back to the default; an explicit 0 fee is usable.
    // The registry parses `feeTenthsBps` as u32, so it must go out as an integer.
    if let Some(builder) = init
        .hyperliquid_builder
        .as_ref()
        .filter(|builder| hyperliquid && usable_builder(builder))
    {
        options.insert(
            "hyperliquidBuilder".into(),
            json!({"address": builder.address, "feeTenthsBps": builder.fee_tenths_bps as u32}),
        );
    }
    // An affiliate's OKX sub-broker code, as the page's `extra.okxBrokerId`; anything
    // that is not a valid OKX `tag` stays off the engine, which then sends the main code.
    if let Some(code) = init
        .okx_broker_id
        .as_ref()
        .filter(|code| valid_okx_broker_code(code))
        && !public_only
        && OKX_VENUES.contains(&init.exchange_name.as_str())
    {
        options.insert("extra".into(), json!({ "okxBrokerId": code }));
    }
    // Lighter promotes a failing direct socket to read-only, never a routed one.
    if init.exchange_name.starts_with("lighter") && init.tealstreet_ws_route == Some(true) {
        options.insert("lighterWsRoute".into(), true.into());
    }
    if public_only {
        options.insert("publicDataOnly".into(), true.into());
    }
    Value::Object(options)
}

/// What an init resolves to before its engine thread: the routing plan and the
/// keyless engine options, rewritten for remote signing when `link` is given.
pub struct Prepared {
    pub plan: RoutingPlan,
    pub options: String,
    pub remote: Option<safe_cex_remote_signer::RemoteAccount>,
}

/// The account's resolved routing, as its engine thread receives it.
pub(crate) fn routing_plan(init: &InitPayload, public_only: bool) -> Result<RoutingPlan, String> {
    let venue = &init.exchange_name;
    // The demo account talks to Tealstreet's own service, so no saved route applies:
    // its key never passes through a proxy, tunnel or relay (TEAL-594).
    let transport_flags = if venue == "paper" {
        AccountTransport::default()
    } else {
        AccountTransport {
            tealstreet_proxy: init.tealstreet_proxy,
            tealstreet_tunnel: init.tealstreet_tunnel,
            tealstreet_ws_route: init.tealstreet_ws_route,
            proxy_region: init.proxy_region.clone(),
            testnet: init.testnet,
        }
    };
    refuse_unhosted(venue)?;
    refuse_misplaced_site(init)?;
    let mut inputs =
        resolve::account_transport(venue, &transport_flags).map_err(|error| error.to_string())?;
    // The Brazil site has its own host and `x-site-id` header.
    inputs.bybit_site_id = init.bybit_site_id.clone().filter(|site| !site.is_empty());
    // WOO's private relay embeds the same public application ID as its engine.
    if venue == "woo" {
        inputs.application_id = init.application_id.clone().filter(|id| !id.is_empty());
    }
    if public_only {
        inputs.public_data_only = Some(true);
        inputs.has_key = false;
    }
    let base_url = resolve::rest_base_url(venue, init.testnet.unwrap_or(false)).map_err(|_| {
        format!("{venue} cannot run on the Hosted server. Turn Hosted off to use this account.")
    })?;
    resolve::resolve_routing_plan(venue, &inputs, base_url, Provider::Tealstreet)
        .map_err(|error| error.to_string())
}

/// What an account's engine is built from: its venue, its venue-scoped engine
/// options and its resolved routing, as one flat JSON object (so the names of
/// differing fields stay readable). Two inits that would build the same engine
/// share it, whatever else differs between the clients that sent them: a field
/// another venue reads, a default sent explicitly, flags resolving alike.
/// Hands a disposed account's stop notices and chase ends to its sockets. A later,
/// fuller `Kept` repeats what came before it, so only what is new is sent.
fn tell_through(account: &Account, outboxes: Vec<Outbox>) -> crate::algos::StopNotice {
    let name = account.name.clone();
    let told = Mutex::new((0, 0));
    Box::new(move |kept: crate::algos::Kept| {
        let mut told = told.lock().unwrap();
        let new = crate::algos::Kept {
            notices: kept.notices.get(told.0..).unwrap_or_default().to_vec(),
            ends: kept.ends.get(told.1..).unwrap_or_default().to_vec(),
        };
        *told = (kept.notices.len(), kept.ends.len());
        for frame in new.frames(&name) {
            for outbox in &outboxes {
                outbox(frame.clone());
            }
        }
    })
}

pub fn build_fingerprint(init: &InitPayload) -> String {
    let public_only = init.public_only == Some(true) || init.account_name.starts_with("__pub_");
    let mut fields = match engine_options(init, public_only) {
        Value::Object(options) => options,
        _ => Map::new(),
    };
    settings::canonicalize_tuning(&mut fields, init);
    // naming the engine's own default builder changes nothing it is built from (TEAL-965)
    if fields.get("hyperliquidBuilder").is_some_and(|builder| {
        builder["address"]
            .as_str()
            .zip(builder["feeTenthsBps"].as_u64())
            .is_some_and(|(address, fee)| {
                let testnet = init.testnet == Some(true);
                safe_cex_venues::is_default_hyperliquid_builder(testnet, address, fee)
            })
    }) {
        fields.remove("hyperliquidBuilder");
    }
    fields.insert("venue".into(), init.exchange_name.clone().into());
    if matches!(
        init.exchange_name.as_str(),
        "hyperliquid" | "hyperliquidspot"
    ) {
        fields.insert(
            "hyperliquidSignerAddress".into(),
            init.hyperliquid_signer_address.clone().into(),
        );
    }
    // An init that cannot route is refused at build; its raw flags still tell inits apart.
    let routing = match routing_plan(init, public_only) {
        Ok(plan) => serde_json::to_value(plan).unwrap_or(Value::Null),
        Err(_) => json!([
            init.tealstreet_proxy,
            init.tealstreet_tunnel,
            init.tealstreet_ws_route,
            init.proxy_region
        ]),
    };
    fields.insert("routing".into(), routing);
    let captured_passphrase = safe_cex_venues::remote_signing_policy(&init.exchange_name)
        .passphrase_header
        .is_some();
    // GRVT's login key and Hyperliquid's API-wallet `key` are settings, not identity.
    let settings_key = matches!(
        init.exchange_name.as_str(),
        "grvt" | "hyperliquid" | "hyperliquidspot"
    );
    for field in ["key", "passphrase"] {
        let provider_bound =
            (field == "key" && settings_key) || (field == "passphrase" && captured_passphrase);
        if identity::enabled(init) && !provider_bound {
            fields.remove(field);
            continue;
        }
        if let Some(Value::String(text)) = fields.get_mut(field) {
            *text = fingerprint_digest(text);
        }
    }
    if identity::enabled(init) {
        let identity_fields: &[&str] = match init.exchange_name.as_str() {
            "hyperliquid" | "hyperliquidspot" => &["vault"],
            "grvt" => &["grvtTradingAccountId", "grvtSignerAddress"],
            "derive" => &["applicationId", "subaccount"],
            "paradex" => &["paradexAddress", "subkeyAddress"],
            _ => &[],
        };
        for field in identity_fields {
            fields.remove(*field);
        }
    }
    Value::Object(fields).to_string()
}

/// A fingerprint only compares credentials, so it keeps none: this digest is
/// salted per process, and nothing outlives the process to compare against.
fn fingerprint_digest(text: &str) -> String {
    static SALT: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    let salt = SALT.get_or_init(|| {
        let mut salt = [0u8; 32];
        getrandom::getrandom(&mut salt).expect("OS entropy");
        salt
    });
    let digest = safe_cex_crypto::sha256(&[&salt[..], text.as_bytes()].concat());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn prepare(
    init: &InitPayload,
    public_only: bool,
    link: Option<Arc<SignerLink>>,
) -> Result<Prepared, String> {
    let venue = &init.exchange_name;
    let plan = routing_plan(init, public_only)?;
    let options = engine_options(init, public_only).to_string();
    let Some(link) = link else {
        return Ok(Prepared {
            plan,
            options,
            remote: None,
        });
    };
    let key_id = identity::enabled(init)
        .then(|| identity::key_id(init))
        .transpose()?;
    let remote = safe_cex_remote_signer::remote_account_with_key_id(
        link,
        venue,
        Some(init.account_name.clone()),
        &options,
        key_id,
    )
    .map_err(|error| error.to_string())?;
    Ok(Prepared {
        plan,
        options: remote.options_json.clone(),
        remote: Some(remote),
    })
}

/// OKX takes `tag` as 1-16 ASCII alphanumerics; the venue crate checks the same again.
fn valid_okx_broker_code(code: &str) -> bool {
    (1..=16).contains(&code.len()) && code.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

fn usable_builder(builder: &crate::envelope::HyperliquidBuilder) -> bool {
    let address = builder.address.as_bytes();
    address.len() == 42
        && address.starts_with(b"0x")
        && address[2..].iter().all(u8::is_ascii_hexdigit)
        && builder.fee_tenths_bps.fract() == 0.0
        && builder.fee_tenths_bps >= 0.0
        && builder.fee_tenths_bps <= f64::from(u32::MAX)
}

impl Registry {
    pub fn new(threads: EngineThreads, account_flush: Duration, resume_grace: Duration) -> Self {
        Self {
            public_topics: Arc::default(),
            user_drains: crate::user_drain::Users::default(),
            router_leases: Arc::new(crate::router_lease::Users::new(Default::default())),
            interruptions: Default::default(),
            accounts: Arc::default(),
            pending_inits: Arc::default(),
            proof_queues: Default::default(),
            resident_budget: Default::default(),
            flowstack_cap: Default::default(),
            partner_accounts: Default::default(),
            parked: Mutex::default(),
            delegated_bars: Mutex::default(),
            released_twaps: ReleasedTwaps::default(),
            resident_holds: Mutex::default(),
            automation_lanes: Arc::default(),
            open: Mutex::default(),
            threads,
            ids: AtomicU64::new(1),
            engine_config: ServerConfig {
                flush_every: account_flush,
                ..ServerConfig::default()
            },
            resume_grace,
            stopping: AtomicBool::new(false),
            box_forced: AtomicBool::new(false),
            drain: tokio::sync::watch::channel(Drain::Off).0,
            algos_ended: Arc::new(tokio::sync::watch::channel(0).0),
            pacer: crate::pacing::Pacer::new(7, Duration::from_millis(60)),
            fairness: Default::default(),
            venue_budget: Arc::default(),
            notices: Arc::default(),
            presence: Arc::default(),
            builder_fee_policies: Mutex::default(),
            blofin_broker_sockets: Mutex::default(),
            resumed_from_sockets: Mutex::default(),
            fee_stop_joiners: Mutex::default(),
            repairs: Mutex::default(),
            events: None,
            #[cfg(any(test, feature = "test-support"))]
            join_admission_override: None,
            #[cfg(any(test, feature = "test-support"))]
            construction_test_plans: HashMap::new(),
            #[cfg(test)]
            e2e_venue: None,
            #[cfg(test)]
            resident_auto_stop_override: None,
            #[cfg(test)]
            local_proof_bindings: HashMap::new(),
        }
    }

    pub fn with_resident_limits(mut self, limits: crate::config::ResidentLimits) -> Self {
        self.resident_budget = resident_budget::Budget::new(limits);
        self
    }

    pub fn with_flowstack_limits(mut self, limits: crate::config::FlowstackLimits) -> Self {
        self.flowstack_cap = flowstack_cap::FlowstackCap::new(limits);
        self
    }

    /// See `DESIGN.md` "Open addresses of partner sessions".
    pub fn with_partner_accounts(
        mut self,
        partner_accounts: partner_accounts::PartnerAccounts,
    ) -> Self {
        self.partner_accounts = partner_accounts;
        self
    }

    /// See [`flowstack_cap::FlowstackCap::exchange_refusal`].
    pub(crate) fn exchange_refusal(&self, user: &str, venue: &str) -> Option<String> {
        self.flowstack_cap.exchange_refusal(user, venue)
    }

    /// See [`flowstack_cap::FlowstackCap::open_socket`].
    pub(crate) fn open_flowstack_socket(
        &self,
        user: &str,
        limit: usize,
    ) -> Result<Option<Arc<()>>, ()> {
        self.flowstack_cap.open_socket(user, limit)
    }

    pub fn with_router_lease(mut self, config: crate::router_lease::Config) -> Self {
        self.interruptions = Arc::new(crate::interruption::Notices::with_box(
            config.box_id.clone(),
            config.display_name.clone(),
        ));
        self.router_leases = Arc::new(crate::router_lease::Users::new(config));
        self
    }

    pub fn with_events(mut self, outbox: Option<Arc<crate::event_link::Outbox>>) -> Self {
        self.events = outbox;
        self
    }

    /// Queues one transition scoped to `account`, under its resident's epoch;
    /// callers decide DELEGATED.
    pub(crate) fn emit_event(&self, account: &Arc<Account>, draft: crate::host_notify::Draft) {
        if let Some(outbox) = &self.events {
            let epoch = crate::event_link::resident_epoch(
                outbox,
                &self.router_leases,
                account,
                Some(Vec::new()),
            );
            outbox.push(
                draft.build(
                    &account.notify_scope(),
                    account.held.load(Ordering::Relaxed),
                    now_ms(),
                ),
                epoch.as_deref(),
            );
        }
    }

    /// A stop site's epoch end, sent only when the account has no algo host to
    /// send it after its final flush (§7): an empty list.
    fn end_epoch(&self, account: &Arc<Account>, end: tealstreet_events::v1::EpochEnd) {
        if let Some(outbox) = &self.events
            && let Some(epoch) =
                crate::event_link::resident_epoch(outbox, &self.router_leases, account, None)
        {
            outbox.end(&epoch, end, Vec::new(), now_ms());
        }
    }

    pub fn user_lease_fenced(&self, user: &str) -> bool {
        self.router_leases.fenced(user)
    }

    pub fn park_expired_router_leases(self: &Arc<Self>) {
        let accounts: Vec<_> = self.accounts.lock().unwrap().values().cloned().collect();
        for account in accounts {
            if !account.running.claim_lease_park() {
                continue;
            }
            let tag = user_tag(&account.user);
            let (jobs, pending_work) = account.running.jobs();
            let paused_jobs = jobs.iter().filter(|job| job.parked).count();
            let running_jobs = jobs.len() - paused_jobs;
            let summary = if running_jobs > 0 {
                "router lease fenced; running algos stopped on this box"
            } else {
                "router lease fenced; no running algos on this box"
            };
            let message = format!(
                "{summary} user_tag={tag} running_jobs={running_jobs} paused_jobs={paused_jobs} pending_work={pending_work}"
            );
            // Only running algos are alertable; paused/pending work remains diagnostic context.
            if running_jobs == 0 {
                Log::info(&message);
            } else {
                Log::error(
                    &message,
                    &crate::telemetry::Report {
                        kind: "router_lease.fenced",
                        summary,
                        user_id: (!account.public_only).then_some(account.user.as_str()),
                        user_tag: Some(tag.clone()),
                        venue: Some(&account.venue),
                        running_jobs: Some(running_jobs),
                        paused_jobs: Some(paused_jobs),
                        pending_work: Some(pending_work),
                        ..Default::default()
                    },
                );
            }
            account.handle.begin_disposal(DisposalCause::Stopped);
            let stopped = self.keep_notice(&account, "router-lease");
            if !account.algos.as_ref().is_some_and(|sender| {
                sender
                    .send(crate::algos::AlgoInput::RouterFence { stopped })
                    .is_ok()
            }) {
                self.end_epoch(&account, tealstreet_events::v1::EpochEnd::Fence);
                account.handle.dispose();
                if let Some(link) = &account.link {
                    link.mark_unavailable();
                }
            }
            let mut cached = self.accounts.lock().unwrap();
            let key = (account.user.clone(), account.registry_name().to_owned());
            if cached
                .get(&key)
                .is_some_and(|current| Arc::ptr_eq(current, &account))
            {
                cached.remove(&key);
            }
        }
    }

    /// Whether a forced reset may repair `topic` on `account` now, and records it if so.
    /// Each user's engine has its own venue socket, so the limit is per account, not per topic.
    pub fn allow_repair(
        &self,
        user: &str,
        account: &str,
        topic: &str,
        now: std::time::Instant,
    ) -> bool {
        let mut repairs = self.repairs.lock().unwrap();
        repairs.retain(|_, at| now.duration_since(*at) < REPAIR_EVERY);
        let key = (user.to_owned(), account.to_owned(), topic.to_owned());
        if repairs.contains_key(&key) {
            return false;
        }
        repairs.insert(key, now);
        true
    }

    /// Server-allocated, process-unique IDs for sockets, park holders and clients.
    pub fn next_id(&self) -> u64 {
        self.ids.fetch_add(1, Ordering::Relaxed)
    }

    fn resident_auto_stop_enabled(&self) -> bool {
        #[cfg(test)]
        if let Some(enabled) = self.resident_auto_stop_override {
            return enabled;
        }
        crate::resident_auto_stop::enabled()
    }

    fn resumed_from(&self, socket: u64) -> Option<String> {
        self.resumed_from_sockets
            .lock()
            .unwrap()
            .get(&socket)
            .cloned()
    }

    pub(crate) fn blofin_broker_id(&self, socket: u64) -> Option<String> {
        self.blofin_broker_sockets
            .lock()
            .unwrap()
            .get(&socket)
            .cloned()
    }

    pub(crate) fn matches_builder_fee_policy(&self, account: &Account, socket: u64) -> bool {
        let incoming = self.builder_fee_policy(socket);
        account.is_public()
            || !incoming.confirmed()
            || account.builder_fee_policy.lock().unwrap().exempt == incoming.exempt
    }

    /// A repeated attachment and its verified observation commit before any replacement.
    pub(crate) fn with_current_fee_policy(
        &self,
        account: &Arc<Account>,
        socket: u64,
        attach: impl FnOnce() -> HoldOutcome,
    ) -> HoldOutcome {
        let incoming = self.builder_fee_policy(socket);
        let accounts = self.accounts.lock().unwrap();
        let key = (account.user.clone(), account.registry_name().to_owned());
        if !accounts
            .get(&key)
            .is_some_and(|current| Arc::ptr_eq(current, account))
            || account.handle.disposal_cause().is_some()
            || (!account.is_public()
                && incoming.confirmed()
                && incoming.exempt != account.builder_fee_policy.lock().unwrap().exempt)
        {
            return HoldOutcome::Refused;
        }
        let outcome = attach();
        if outcome == HoldOutcome::Held {
            self.record_reused_fee_policy(account, &key, incoming);
        }
        outcome
    }

    // Caller holds the accounts lock, serializing the observation with publication.
    fn record_reused_fee_policy(
        &self,
        account: &Account,
        key: &(String, String),
        incoming: BuilderFeePolicy,
    ) {
        if account.is_public() || !incoming.confirmed() {
            return;
        }
        let mut policy = account.builder_fee_policy.lock().unwrap();
        if policy.exempt == incoming.exempt {
            *policy = policy.newest(incoming);
            if let Some(bar) = self.delegated_bars.lock().unwrap().get_mut(key) {
                bar.builder_fee_policy = bar.builder_fee_policy.newest(incoming);
            }
        }
    }

    fn builder_fee_policy(&self, socket: u64) -> BuilderFeePolicy {
        self.builder_fee_policies
            .lock()
            .unwrap()
            .get(&socket)
            .copied()
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub(crate) fn builder_fee_exempt(&self, socket: u64) -> bool {
        self.builder_fee_policy(socket).exempt
    }

    pub fn router_lease_counts(&self) -> crate::router_lease::Counts {
        let mut users = self.user_drains.users_with_sockets();
        users.extend(
            self.accounts
                .lock()
                .unwrap()
                .values()
                .filter(|account| !account.is_public())
                .map(|account| account.user.clone()),
        );
        self.router_leases.counts(&users)
    }

    pub fn account_count(&self) -> usize {
        self.accounts.lock().unwrap().len()
    }

    pub fn threads(&self) -> &EngineThreads {
        &self.threads
    }

    /// Private settings changes require an explicit admitted-client action.
    /// Live/parked sockets and resident copies keep their existing settings.
    pub fn rebuild_refusal(
        &self,
        user: &str,
        init: &InitPayload,
        public_only: bool,
        holder: u64,
    ) -> Option<String> {
        self.rebuild_refusal_for_mode(user, init, public_only, holder, false)
    }

    /// Admission check shared by socket fast paths and trusted construction.
    pub fn signing_mode_refusal(
        &self,
        user: &str,
        init: &InitPayload,
        public_only: bool,
        delegated: bool,
    ) -> Option<String> {
        self.signing_mode_refusal_detail(user, init, public_only, delegated)
            .map(|(_, message)| message)
    }

    pub(crate) fn signing_mode_refusal_detail(
        &self,
        user: &str,
        init: &InitPayload,
        public_only: bool,
        delegated: bool,
    ) -> Option<(SigningModeRefusalReason, String)> {
        let accounts = self.accounts.lock().unwrap();
        let name = match if public_only {
            Ok(init.account_name.clone())
        } else {
            identity::registry_name(user, init)
        } {
            Ok(name) => name,
            Err(error) => return Some((SigningModeRefusalReason::InvalidIdentity, error)),
        };
        let keyed = accounts.get(&(user.to_owned(), name));
        if keyed.is_some_and(|account| {
            account.identity.is_some() != (!public_only && identity::enabled(init))
        }) {
            return Some((
                SigningModeRefusalReason::IdentityNamespaceConflict,
                "An existing account has a conflicting label. Rename it and try again.".into(),
            ));
        }
        let account = keyed.or_else(|| {
            if !public_only {
                return None;
            }
            accounts.values().find(|account| {
                account.user == user
                    && account.delegated().is_some()
                    && account.has_label(&init.account_name)
            })
        })?;
        if public_only && account.delegated().is_none() {
            return None;
        }
        (!account.is_public() && account.delegated().is_some() != delegated).then(|| {
            (
                SigningModeRefusalReason::ResidentModeConflict,
                "Account signing mode differs; account not attached".to_owned(),
            )
        })
    }

    fn rebuild_refusal_for_mode(
        &self,
        user: &str,
        init: &InitPayload,
        public_only: bool,
        holder: u64,
        delegated: bool,
    ) -> Option<String> {
        if let Some(refusal) = self.signing_mode_refusal(user, init, public_only, delegated) {
            return Some(refusal);
        }
        let name = if public_only {
            init.account_name.clone()
        } else {
            match identity::registry_name(user, init) {
                Ok(name) => name,
                Err(error) => return Some(error),
            }
        };
        let key = (user.to_owned(), name);
        let account = {
            let accounts = self.accounts.lock().unwrap();
            let identity_account = if public_only {
                accounts
                    .values()
                    .find(|account| {
                        account.user == user
                            && account.identity.is_some()
                            && account.has_label(&init.account_name)
                    })
                    .cloned()
            } else {
                None
            };
            identity_account.or_else(|| accounts.get(&key).cloned())
        }?;
        // Shared public data carries no signer or algos; it rebuilds as before.
        if account.is_public() {
            return None;
        }
        let fingerprint = if delegated {
            crate::delegated::fingerprint(init)
        } else {
            init.fingerprint()
        };
        if account.fingerprint == fingerprint && !public_only {
            return None;
        }
        let differs = differing_fields(&account.fingerprint, &fingerprint);
        Log::warn(&format!(
            "init {} from socket {holder} refused: explicit settings action required ({})",
            init.account_name,
            differs.join(", ")
        ));
        Some(format!(
            "{} is already running with different settings ({}). The change was not applied. Join with the current settings and use apply-settings before reinitializing.",
            init.account_name,
            differs.join(", ")
        ))
    }

    #[cfg(test)]
    fn begin_init(
        &self,
        user: &str,
        name: &str,
        public_only: bool,
        fingerprint: &str,
        expires_at_ms: Option<u64>,
    ) -> Result<InitAttempt<'_>, String> {
        self.begin_init_with_policy(
            user,
            name,
            public_only,
            fingerprint,
            expires_at_ms,
            BuilderFeePolicy::default(),
        )
    }

    fn begin_init_with_policy(
        &self,
        user: &str,
        name: &str,
        public_only: bool,
        fingerprint: &str,
        expires_at_ms: Option<u64>,
        mut builder_fee_policy: BuilderFeePolicy,
    ) -> Result<InitAttempt<'_>, String> {
        crate::auth::Verifier::check_expiry(expires_at_ms, now_ms())?;
        let lease = if public_only {
            None
        } else {
            match self.router_leases.get(user) {
                Some(lease) => Some(lease.permit()),
                None if !self.router_leases.enforced() => None,
                None => return Err("Router lease unavailable; no account work was sent".into()),
            }
        };
        let authority = InitAuthority {
            current: Arc::new(AtomicBool::new(true)),
            lease,
            probe_lease: None,
            admission_expires_at: None,
            probe_current: None,
            probe_deadline: None,
            proved_registration: None,
        };
        authority.check_admission()?;
        let key = (user.to_owned(), name.to_owned());
        let flowstack_slot = self
            .flowstack_cap
            .reserve(&self.accounts, &key)
            .map_err(|reason| reason.message().to_owned())?;
        {
            let mut pending = self.pending_inits.lock().unwrap();
            if !public_only
                && let Some(account) = self
                    .accounts
                    .lock()
                    .unwrap()
                    .get(&key)
                    .filter(|account| !account.is_public())
            {
                let current = *account.builder_fee_policy.lock().unwrap();
                if !builder_fee_policy.confirmed() {
                    builder_fee_policy = current;
                } else if !current.accepts(builder_fee_policy) {
                    return Err(STALE_BUILDER_FEE_POLICY.into());
                }
            }
            if !public_only
                && let Some(bar) = self
                    .delegated_bars
                    .lock()
                    .unwrap()
                    .get(&key)
                    .filter(|bar| bar.until > tokio::time::Instant::now())
            {
                if !builder_fee_policy.confirmed() {
                    builder_fee_policy = bar.builder_fee_policy;
                } else if !bar.builder_fee_policy.accepts(builder_fee_policy) {
                    return Err(STALE_BUILDER_FEE_POLICY.into());
                }
            }
            // Opposite policies cannot publish as interchangeable concurrent builds.
            let policy_fingerprint = builder_fee_policy
                .exempt
                .then(|| format!("{fingerprint}\nbuilderFeeExempt"));
            let fingerprint = policy_fingerprint.as_deref().unwrap_or(fingerprint);
            let incarnation = pending
                .entry(key.clone())
                .or_insert_with(|| InitIncarnation {
                    fingerprint: fingerprint.to_owned(),
                    public_only,
                    builder_fee_policy,
                    attempts: vec![],
                    probes: vec![],
                });
            if !public_only
                && !incarnation.public_only
                && !incarnation.builder_fee_policy.accepts(builder_fee_policy)
            {
                return Err(STALE_BUILDER_FEE_POLICY.into());
            }
            incarnation.builder_fee_policy =
                incarnation.builder_fee_policy.newest(builder_fee_policy);
            // Keep observations across a failed build while the released account has no resident.
            if !public_only && let Some(bar) = self.delegated_bars.lock().unwrap().get_mut(&key) {
                bar.builder_fee_policy = bar.builder_fee_policy.newest(builder_fee_policy);
            }
            if incarnation.fingerprint != fingerprint || incarnation.public_only != public_only {
                for previous in &incarnation.attempts {
                    previous.store(false, Ordering::Release);
                }
                incarnation.attempts.clear();
                incarnation.fingerprint = fingerprint.to_owned();
                incarnation.public_only = public_only;
            }
            incarnation.attempts.push(authority.current.clone());
        }
        Ok(InitAttempt {
            pending: &self.pending_inits,
            bars: &self.delegated_bars,
            parked: &self.parked,
            notices: &self.notices,
            joining_resumed_from: None,
            joining_socket: None,
            fee_stop_joiners: &self.fee_stop_joiners,
            claim: None,
            key,
            authority,
            builder_fee_policy,
            expires_at_ms,
            published: false,
            _probe: None,
            budget: &self.resident_budget,
            resident_reservation: None,
            _flowstack_slot: flowstack_slot,
            retired_resident: None,
            fee_rebuild_source: None,
        })
    }

    /// The account this user's `init` names, built or reused. Reuse requires an
    /// identical fingerprint; private settings changes require `apply_settings`.
    pub async fn obtain(
        self: &Arc<Self>,
        user: &str,
        init: &InitPayload,
        public_only: bool,
        holder: u64,
        token: Option<(String, u64)>,
        outbox: Outbox,
    ) -> Result<Arc<Account>, String> {
        self.obtain_with_pair(user, init, public_only, holder, token, outbox, None, None)
            .await
            .map_err(InitError::message)
    }

    /// Host-only entry point after handover verification. Never opens socket data.
    #[allow(clippy::too_many_arguments)]
    pub async fn obtain_delegated(
        self: &Arc<Self>,
        user: &str,
        init: &InitPayload,
        holder: u64,
        token: Option<(String, u64)>,
        outbox: Outbox,
        pair: DelegatedPair,
    ) -> Result<Arc<Account>, String> {
        pair.validate(init)?;
        self.obtain_with_pair(user, init, false, holder, token, outbox, Some(pair), None)
            .await
            .map_err(InitError::message)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn apply_settings(
        self: &Arc<Self>,
        user: &str,
        init: &InitPayload,
        account: Arc<Account>,
        holder: u64,
        token: Option<(String, u64)>,
        outbox: Outbox,
    ) -> Result<Arc<Account>, String> {
        if account.identity.is_none()
            || !account.matches_init(user, init)
            || !self.holds(&account, holder)
            || init.sealed.is_some()
            || account.delegated().is_some() != (init.signing_mode.as_deref() == Some("delegated"))
        {
            return Err("Settings can only be applied to the joined account identity".into());
        }
        if token
            .as_ref()
            .is_none_or(|(_, expires)| *expires <= now_ms())
        {
            return Err("Tealstreet proxy token expired; settings were not applied".into());
        }
        let setup = if let Some(resident) = &account.delegated() {
            resident.reconfigure(init)?;
            Some(DelegatedSetup::Resident(resident.clone()))
        } else {
            prepare(
                init,
                false,
                Some(crate::signing_diagnostics::link(holder, outbox.clone())),
            )?;
            None
        };
        self.obtain_with_setup(
            user,
            init,
            false,
            holder,
            token,
            outbox,
            setup,
            None,
            Some(account),
        )
        .await
        .map_err(InitError::message)
    }

    #[allow(clippy::too_many_arguments)]
    async fn obtain_with_pair(
        self: &Arc<Self>,
        user: &str,
        init: &InitPayload,
        public_only: bool,
        holder: u64,
        token: Option<(String, u64)>,
        outbox: Outbox,
        pair: Option<DelegatedPair>,
        proof: Option<ProbePermit>,
    ) -> Result<Arc<Account>, InitError> {
        self.obtain_with_setup(
            user,
            init,
            public_only,
            holder,
            token,
            outbox,
            pair.map(DelegatedSetup::Pair),
            proof,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn obtain_with_setup(
        self: &Arc<Self>,
        user: &str,
        init: &InitPayload,
        public_only: bool,
        holder: u64,
        token: Option<(String, u64)>,
        outbox: Outbox,
        mut setup: Option<DelegatedSetup>,
        proof: Option<ProbePermit>,
        apply: Option<Arc<Account>>,
    ) -> Result<Arc<Account>, InitError> {
        let expires_at_ms = token.as_ref().map(|(_, expires)| *expires);
        crate::auth::Verifier::check_expiry(expires_at_ms, now_ms())?;
        if self.stopping.load(Ordering::Relaxed) {
            return Err("The server is restarting; reconnecting".into());
        }
        let delegated = setup.is_some();
        // The session refuses this first; no other caller may install such a key either.
        if delegated && crate::auth::is_flowstack_user(user) {
            return Err(crate::envelope::DELEGATED_NOT_OFFERED.into());
        }
        if let Some(refusal) = self.exchange_refusal(user, &init.exchange_name) {
            return Err(refusal.into());
        }
        let requested = if delegated {
            crate::envelope::AccountSigningMode::Delegated
        } else {
            crate::envelope::AccountSigningMode::Cosigned
        };
        let probed = proof.is_some();
        if let Some((reason, refusal)) =
            self.signing_mode_refusal_detail(user, init, public_only, delegated)
            && (!probed || !matches!(reason, SigningModeRefusalReason::ResidentModeConflict))
        {
            return Err(refusal.into());
        }
        if public_only
            && let Some(refusal) =
                self.rebuild_refusal_for_mode(user, init, public_only, holder, delegated)
        {
            return Err(refusal.into());
        }
        let mut fingerprint = if delegated {
            crate::delegated::fingerprint(init)
        } else {
            init.fingerprint()
        };
        let registry_name = if public_only {
            init.account_name.clone()
        } else {
            identity::registry_name(user, init)?
        };
        let builder_fee_policy = if public_only {
            BuilderFeePolicy::default()
        } else {
            self.builder_fee_policy(holder)
        };
        let mut attempt = self.begin_init_with_policy(
            user,
            &registry_name,
            public_only,
            &fingerprint,
            expires_at_ms,
            builder_fee_policy,
        )?;
        let builder_fee_policy = attempt.builder_fee_policy;
        if apply.is_some() {
            attempt.authority.admission_expires_at = token.as_ref().map(|(_, expiry)| *expiry);
        }
        if let Some(proof) = proof {
            if delegated {
                attempt.claim = proof.claim;
            }
            proof
                .check(user, init)
                .map_err(|_| "Account verification expired".to_owned())?;
            attempt.authority.probe_lease = proof.lease.clone();
            attempt.authority.admission_expires_at = proof.token_expires_at;
            attempt.authority.probe_current = Some(proof.current.clone());
            attempt.authority.probe_deadline = proof.local_deadline;
            attempt.authority.proved_registration = proof.registered_public.clone();
            attempt._probe = Some(proof);
        }
        let key = attempt.key.clone();
        let existing = self.accounts.lock().unwrap().get(&key).cloned();
        let public = attempt
            ._probe
            .as_ref()
            .and_then(|proof| proof.public_join.as_ref());
        if public.is_some_and(|proof| {
            existing
                .as_ref()
                .is_none_or(|current| !proof.account.ptr_eq(&Arc::downgrade(current)))
        }) {
            return Err("Account verification expired".into());
        }
        if let Some(expected) = &apply
            && (expected.identity.is_none()
                || !self.holds(expected, holder)
                || existing
                    .as_ref()
                    .is_none_or(|current| !Arc::ptr_eq(current, expected)))
        {
            return Err("The account registration changed; settings were not applied".into());
        }
        let joining_stop_outbox = attempt
            ._probe
            .as_ref()
            .and_then(|probe| probe.stop_outbox.clone())
            .unwrap_or_else(|| outbox.clone());
        'existing: {
            let Some(account) = existing else {
                break 'existing;
            };
            {
                if probed {
                    if account.is_public()
                        || !same_handover_settings(&account.fingerprint, &fingerprint)
                    {
                        return Err(settings::VERIFIED_SETTINGS_DIFFER.into());
                    }
                    attempt.authority.check_admission()?;
                    crate::auth::Verifier::check_expiry(expires_at_ms, now_ms())?;
                    if let Some(proof) = attempt._probe.as_ref() {
                        proof.check_resident_public(&account)?;
                    }
                    if let Some(expected) = &attempt.authority.proved_registration {
                        let actual = account
                            .signing
                            .public_binding(Family::Schnorr)
                            .map_err(|_| "Signer registration unavailable")?
                            .ok_or("Signer registration unavailable")?;
                        if actual.as_bytes() != expected.as_bytes() {
                            return Err("Signer registration changed during verification".into());
                        }
                    }
                    let fee_policy_changed = account.builder_fee_policy.lock().unwrap().exempt
                        != builder_fee_policy.exempt;
                    if fee_policy_changed && account.delegated().is_some() == delegated {
                        break 'existing;
                    }
                    if fee_policy_changed
                        && init.release_delegated != Some(true)
                        && let Some(resident) = account.delegated()
                    {
                        // The independently proved COSIGNED holder keeps the hosted signing mode.
                        setup = Some(DelegatedSetup::Resident(resident));
                        fingerprint = account.fingerprint.clone();
                        attempt.fee_rebuild_source = Some(account);
                        break 'existing;
                    }
                    if fee_policy_changed && delegated {
                        return Err("Builder fee policy changed; reattach in the current signing mode first".into());
                    }
                    if !delegated && init.release_delegated == Some(true) {
                        attempt.authority.check_admission()?;
                        // Built COSIGNED: its browser signer survives, so it returns in
                        // place and its algos keep running (AGT-383). Built DELEGATED: no
                        // browser signer yet, so it is released and rebuilt as before.
                        if account.link.is_some() && !fee_policy_changed {
                            if self.return_delegated(
                                &account,
                                holder,
                                outbox.clone(),
                                token.clone(),
                                &init.account_name,
                            )? {
                                return Ok(account);
                            }
                        } else if init.release_in_place_only == Some(true) {
                            // The page promised these algos keep running (TEAL-26); a resident
                            // that would stop them is not the one it confirmed.
                            return Err(crate::envelope::ModeTransitionRefusal::Changed
                                .reason()
                                .into());
                        } else if self.release_delegated(
                            &account,
                            holder,
                            joining_stop_outbox.clone(),
                            builder_fee_policy,
                        )? {
                            break 'existing;
                        }
                    }
                    if delegated && account.delegated().is_none() {
                        let resident = match setup {
                            Some(DelegatedSetup::Pair(pair)) => {
                                prepare_delegated(init, pair)?.resident
                            }
                            _ => {
                                return Err(crate::envelope::ModeTransitionRefusal::Unavailable
                                    .reason()
                                    .into());
                            }
                        };
                        attempt.authority.check_admission()?;
                        if account.handle.disposal_cause().is_some()
                            || !account.running.io_allowed()
                        {
                            return Err("Account is retiring; account not attached".into());
                        }
                        // One step under the accounts lock with a release's mode decision, so
                        // an upgrade cannot land after a release read this account as COSIGNED.
                        let upgraded = {
                            let pending = self.pending_inits.lock().unwrap();
                            let accounts = self.accounts.lock().unwrap();
                            if !accounts
                                .get(&(account.user.clone(), account.registry_name().to_owned()))
                                .is_some_and(|current| Arc::ptr_eq(current, &account))
                            {
                                return Err("Account is retiring; account not attached".into());
                            }
                            attempt.check_delegated_bar()?;
                            self.resident_budget.check(&accounts, &attempt.key, None)?;
                            let mut policy = account.builder_fee_policy.lock().unwrap();
                            let mut observed = policy.newest(builder_fee_policy);
                            if let Some(entry) =
                                pending.get(&attempt.key).filter(|entry| !entry.public_only)
                            {
                                observed = observed.newest(entry.builder_fee_policy);
                            }
                            if let Some(bar) = self.delegated_bars.lock().unwrap().get(&attempt.key)
                            {
                                observed = observed.newest(bar.builder_fee_policy);
                            }
                            if observed.exempt != policy.exempt {
                                return Err(STALE_BUILDER_FEE_POLICY.into());
                            }
                            let upgraded =
                                match (public, attempt.authority.proved_registration.as_deref()) {
                                    (Some(proof), _) => account
                                        .signing
                                        .upgrade_proven(resident, Some(&proof.public)),
                                    (None, Some(public)) => {
                                        account.signing.upgrade_proven(resident, Some(public))
                                    }
                                    (None, None) => account.signing.upgrade(resident),
                                }
                                .map_err(|reason| reason.reason().to_owned())?;
                            *policy = observed;
                            attempt.lift_delegated_bar();
                            upgraded
                        };
                        if upgraded {
                            account.broadcast_signing_mode();
                        }
                    }
                    let outcome = self.with_current_fee_policy(&account, holder, || {
                        let stood_down = account.note_auto_stop_stand_down(
                            holder,
                            &init.account_name,
                            init.auto_stop_stands_down,
                            requested,
                        );
                        let outcome = account.hold_requested(
                            holder,
                            Live { outbox, token },
                            &init.account_name,
                            Some(requested),
                        );
                        if outcome != HoldOutcome::Held {
                            account.restore_auto_stop_stand_down(
                                holder,
                                &init.account_name,
                                stood_down,
                            );
                        }
                        outcome
                    });
                    match outcome {
                        HoldOutcome::Held => {}
                        // An in-place return to COSIGNED won the race since the mode check.
                        HoldOutcome::Released => return Err(DELEGATED_RELEASED.into()),
                        HoldOutcome::Refused => return Err("account stopped".into()),
                    }
                    return Ok(account);
                }
                if !account.is_public() && account.delegated().is_some() != delegated {
                    return Err("Account signing mode differs; account not attached".into());
                }
                if account.fingerprint == fingerprint && account.is_public() == public_only {
                    crate::auth::Verifier::check_expiry(expires_at_ms, now_ms())?;
                    if account.builder_fee_policy.lock().unwrap().exempt
                        != builder_fee_policy.exempt
                    {
                        break 'existing;
                    }
                    let outcome = self.with_current_fee_policy(&account, holder, || {
                        let stood_down = account.note_auto_stop_stand_down(
                            holder,
                            &init.account_name,
                            init.auto_stop_stands_down,
                            requested,
                        );
                        let outcome = account.hold_requested(
                            holder,
                            Live { outbox, token },
                            &init.account_name,
                            Some(requested),
                        );
                        if outcome != HoldOutcome::Held {
                            account.restore_auto_stop_stand_down(
                                holder,
                                &init.account_name,
                                stood_down,
                            );
                        }
                        outcome
                    });
                    match outcome {
                        HoldOutcome::Held => {}
                        HoldOutcome::Released => return Err(DELEGATED_RELEASED.into()),
                        HoldOutcome::Refused => return Err("account stopped".into()),
                    }
                    return Ok(account);
                }
                if apply.is_none()
                    && let Some(refusal) =
                        self.rebuild_refusal_for_mode(user, init, public_only, holder, delegated)
                {
                    return Err(refusal.into());
                }
                if apply.is_none() {
                    self.dispose(
                        &account,
                        Disposal::rebuild(account.is_public(), public_only),
                    );
                }
            }
        }
        if setup.is_some() {
            let accounts = self.accounts.lock().unwrap();
            attempt.resident_reservation = Some(self.resident_budget.reserve(
                &accounts,
                key.clone(),
                if delegated {
                    init.replace_retained_account.as_deref()
                } else {
                    None
                },
            )?);
        }
        let live = Live {
            outbox: outbox.clone(),
            token: token.clone(),
        };
        let (account, remote) = self
            .build(
                user,
                init,
                public_only,
                fingerprint,
                token,
                holder,
                outbox.clone(),
                &attempt.authority,
                setup,
                builder_fee_policy,
            )
            .await?;
        let account = Arc::new(account);
        if let Err(error) = attempt.authority.check_admission().and_then(|()| {
            crate::auth::Verifier::check_expiry(expires_at_ms, now_ms()).map_err(str::to_owned)
        }) {
            account.handle.dispose();
            if let Some(link) = &account.link {
                link.mark_unavailable();
            }
            return Err(error.into());
        }
        self.user_drains.track(
            user,
            account.registry_name(),
            &account.running,
            Arc::downgrade(&account),
        );
        if self.user_drains.get(user).latched() {
            self.stop(
                &account,
                "the user is draining",
                None,
                DisposalCause::Moving,
                None,
            );
            return Err("The user is draining; reconnecting".into());
        }
        *account.algo_owner.lock().unwrap() = Some(Arc::downgrade(&account));
        let stood_down = account.note_auto_stop_stand_down(
            holder,
            &init.account_name,
            init.auto_stop_stands_down,
            requested,
        );
        if !account.hold_before_publication(holder, live, &init.account_name, requested) {
            account.restore_auto_stop_stand_down(holder, &init.account_name, stood_down);
            account.handle.dispose();
            return Err("account stopped".into());
        }
        if let Some(remote) = remote {
            let registry = Arc::downgrade(self);
            let weak = Arc::downgrade(&account);
            remote.on_fatal(move || {
                if let (Some(registry), Some(account)) = (registry.upgrade(), weak.upgrade()) {
                    registry.signer_failed(&account);
                }
            });
        }
        attempt.joining_resumed_from = self.resumed_from(holder);
        attempt.joining_socket = Some(holder);
        let replaced = match attempt.publish(&self.accounts, &account) {
            Ok(replaced) => replaced,
            Err(error) => {
                account.handle.dispose();
                if let Some(link) = &account.link {
                    link.mark_unavailable();
                }
                return Err(error.into());
            }
        };
        self.partner_accounts.watch(&account, init);
        if let Some(retired) = attempt.retired_resident.take() {
            self.dispose_for(
                &retired,
                Disposal::Replaced,
                "retained account replaced by its owner",
                None,
            );
        }
        if let Some(replaced) = replaced {
            // Only current settings can publish; identical inits may still race.
            // Its holders go too, so the losing socket stops calling a stopped account.
            let fee_policy_changed = !replaced.is_public()
                && !account.is_public()
                && replaced.builder_fee_policy.lock().unwrap().exempt
                    != account.builder_fee_policy.lock().unwrap().exempt;
            if fee_policy_changed {
                let mut recipients = replaced.live_socket_outboxes(holder);
                recipients.push(joining_stop_outbox);
                self.dispose_for(
                    &replaced,
                    Disposal::BuilderFeePolicyChanged {
                        mode_released: false,
                    },
                    "its builder fee policy changed",
                    Some(tell_through(&replaced, recipients)),
                );
            } else if apply.is_some() {
                self.stop_for_new_settings(&replaced, outbox, Disposal::SettingsChanged);
            } else {
                self.dispose_for(
                    &replaced,
                    Disposal::Replaced,
                    "account replaced by a newer init",
                    Some(tell_through(&replaced, replaced.live_outboxes())),
                );
            }
        }
        Ok(account)
    }

    async fn registered_key_for_build(
        &self,
        user: &str,
        init: &InitPayload,
        plan: &RoutingPlan,
        token: Option<(String, u64)>,
        authority: &InitAuthority,
    ) -> Result<safe_cex_crypto::admission::PublicKey, InitError> {
        let account_index = init
            .application_id
            .as_deref()
            .and_then(|value| value.parse().ok())
            .ok_or("Missing signer registration account")?;
        let index = init
            .api_key_index
            .as_deref()
            .and_then(|value| value.parse().ok())
            .ok_or("Missing signer registration index")?;
        let captured = authority.clone();
        let expiry = token.as_ref().map(|(_, expiry)| *expiry);
        let allowed: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(move || {
            captured.check_admission().is_ok() && expiry.is_none_or(|expiry| expiry > now_ms())
        });
        let proxy_token = ProxyToken::new();
        proxy_token.set(token);
        let transport = NetworkTransport::with_routing(plan.clone(), proxy_token.provider())
            .with_venue(&init.exchange_name)
            .with_report_user(safe_cex_native::report::ReportUser::new(user))
            .with_request_budget(self.venue_budget.admission(user, &init.exchange_name, true))
            .with_io_guard(allowed.clone());
        #[cfg(test)]
        let transport = crate::delegated_e2e_io::Io::new(transport, self.e2e_venue.clone());
        let network = safe_cex_venues::lighter_registration::Network::from_options(
            init.exchange_name == "lighter-robinhood",
            init.testnet == Some(true),
        );
        let public = crate::admission::fetch_lighter_registered_key(
            &transport,
            network,
            account_index,
            index,
            allowed,
        )
        .await?;
        authority.check_admission()?;
        crate::auth::Verifier::check_expiry(expiry, now_ms())?;
        if let Some(expected) = &authority.proved_registration
            && expected.as_bytes() != public.as_bytes()
        {
            return Err("Signer registration changed during verification".into());
        }
        Ok(public)
    }

    #[allow(clippy::too_many_arguments)]
    async fn build(
        &self,
        user: &str,
        init: &InitPayload,
        public_only: bool,
        fingerprint: String,
        token: Option<(String, u64)>,
        socket: u64,
        outbox: Outbox,
        authority: &InitAuthority,
        setup: Option<DelegatedSetup>,
        builder_fee_policy: BuilderFeePolicy,
    ) -> Result<(Account, Option<safe_cex_remote_signer::RemoteAccount>), InitError> {
        let admission = self.fairness.reserve(user)?;
        admission.admit(&self.pacer).await;
        authority.check_admission()?;
        crate::auth::Verifier::check_expiry(token.as_ref().map(|(_, expires)| *expires), now_ms())?;
        let venue = init.exchange_name.clone();
        let delegated_build = setup.is_some();
        let (link, plan, options, remote, signer, delegated) = if let Some(setup) = setup {
            let PreparedDelegated {
                plan,
                options,
                resident,
            } = match setup {
                DelegatedSetup::Pair(pair) => prepare_delegated(init, pair)?,
                DelegatedSetup::Resident(resident) => resident.reconfigure(init)?,
            };
            if authority.proved_registration.is_some() {
                let public = self
                    .registered_key_for_build(user, init, &plan, token.clone(), authority)
                    .await?;
                let reference = resident
                    .identities()
                    .primary
                    .as_ref()
                    .ok_or("Signer registration unavailable")?
                    .signing_ref()
                    .map_err(|_| "Signer registration unavailable")?;
                if !public
                    .matches_provider(&resident.provider(), reference)
                    .map_err(|_| "Signer registration unavailable")?
                {
                    return Err("Signer registration changed during verification".into());
                }
            }
            let signer = Some(resident.provider());
            (None, plan, options, None, signer, Some(resident))
        } else {
            let link = (!public_only).then(|| crate::signing_diagnostics::link(socket, outbox));
            let Prepared {
                plan,
                options,
                remote,
            } = prepare(init, public_only, link.clone())?;
            let remote = match remote {
                Some(remote) if Family::for_venue(&venue) == Some(Family::Schnorr) => {
                    let public = self
                        .registered_key_for_build(user, init, &plan, token.clone(), authority)
                        .await?;
                    Some(
                        remote
                            .with_registered_public_key(&public)
                            .map_err(|error| error.to_string())?,
                    )
                }
                remote => remote,
            };
            let signer = remote.as_ref().map(|remote| remote.provider.clone());
            (link, plan, options, remote, signer, None)
        };
        let options = if builder_fee_policy.exempt {
            exempt_from_builder_fees(options)?
        } else {
            options
        };
        let options = with_session_blofin_broker_id(
            options,
            &venue,
            public_only,
            self.blofin_broker_id(socket),
        )?;
        let identities = if let Some(resident) = &delegated {
            resident.identities().clone()
        } else {
            serde_json::from_str::<Value>(&options)
                .ok()
                .and_then(|options| options.get("signing").cloned())
                .map(serde_json::from_value)
                .transpose()
                .map_err(|_| "Invalid signer identities".to_owned())?
                .unwrap_or_default()
        };
        let signing = AccountSigner::new_bound(
            signer.clone(),
            identities,
            link.clone(),
            delegated.clone(),
            remote
                .as_ref()
                .and_then(|remote| remote.public_binding_source()),
        );
        let signer: Option<safe_cex_engine::signing::Provider> = if !delegated_build && !public_only
        {
            Some(signing.provider())
        } else {
            signer
        };
        let proxy_token = ProxyToken::new();
        // Preserve COSIGNED keyed construction; DELEGATED supplies its own provider.
        if !delegated_build {
            assert_eq!(
                signer.is_none(),
                public_only,
                "private accounts sign remotely"
            );
        } else {
            assert!(!public_only && signer.is_some() && link.is_none());
        }
        // Public-only reads on a proxied venue need the proxy too.
        proxy_token.set(token);
        let tokens = proxy_token.provider();
        let mut config = self.engine_config.clone();
        config.trusted_signer_state = None;
        config.trusted_signer_identities = None;
        if let Some(resident) = &delegated {
            resident.configure(&mut config);
        }
        config.log_label = Some(self.account_log_label(user, &init.account_name, &venue));
        config.report_user = (!public_only).then(|| safe_cex_native::report::ReportUser::new(user));
        // Public and COSIGNED diagnostic modes retain their original values.
        config.signing_mode = Some(if public_only {
            "public"
        } else if delegated_build {
            "hosted_delegated"
        } else {
            "hosted_cosign"
        });
        let algo_owner: Arc<Mutex<Option<std::sync::Weak<Account>>>> = Arc::default();
        let placed_symbols = PlacedSymbols::default();
        let algo_placed = placed_symbols.clone();
        let held = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let algo_held = held.clone();
        let running = Arc::new(crate::algos::Running::new(self.algos_ended.clone()));
        running.set_resident_signer(resident_holder(&signing), resident_authority(&signing));
        let identity = if public_only {
            None
        } else {
            identity::actor_digest(user, init)?
        };
        let registry_name = identity.as_deref().unwrap_or(&init.account_name);
        let venue_account = shared_venue_account(user, &venue, registry_name, init);
        self.user_drains
            .track(user, registry_name, &running, std::sync::Weak::new());
        if let Some(lease) = &authority.lease {
            running.attach_lease(lease.clone());
        }
        running.attach_restores(self.interruptions.account(user, registry_name));
        running.attach_released(self.released_twap_guard(user, registry_name));
        let algo_running = running.clone();
        let algo_identity = identity.clone();
        // A weak signer: the algo host must never extend the key owner's life.
        let algo_notify = self.events.clone().filter(|_| !public_only).map(|outbox| {
            let signing = Arc::downgrade(&signing);
            // The account object, once published, names the resident's epoch.
            let epochs: crate::algo_notify::Epochs = {
                let (outbox, leases, owner) = (
                    outbox.clone(),
                    self.router_leases.clone(),
                    algo_owner.clone(),
                );
                Arc::new(move |start| {
                    let account = owner.lock().unwrap().as_ref()?.upgrade()?;
                    crate::event_link::resident_epoch(&outbox, &leases, &account, start)
                })
            };
            crate::algo_notify::AlgoNotify::new(
                outbox,
                crate::host_notify::Scope::new(user, &venue, registry_name, &venue_account)
                    .with_push_account(&init.exchange_name, &init.account_name),
                Arc::new(move || {
                    signing
                        .upgrade()
                        .is_some_and(|signing| signing.resident().is_some())
                }),
                held.clone(),
            )
            .with_epochs(epochs)
        });
        let algo_auto_stop = resident_auto_stop_gate_when(
            self.resident_auto_stop_enabled(),
            public_only,
            &signing,
            &algo_owner,
            &self.accounts,
            self.resident_holds(user, registry_name),
        );
        let resident_auto_stop = algo_auto_stop.is_some();
        let (algos, algo_inbox) = if public_only {
            (None, None)
        } else {
            let (tx, rx) = mpsc::unbounded_channel();
            (Some(tx), Some(rx))
        };
        let algo_client = self.next_id();
        let twap_owner = Arc::new(crate::twap_owner::Binding::new(
            identity.as_deref().unwrap_or(user),
        ));
        let algo_twap_owner = twap_owner.clone();
        let algo_signer = link.clone();
        let owner = algo_owner.clone();
        let (emit, broadcast) = algo_reach(owner);
        let algo_who = crate::audit::Who {
            user: user.to_owned(),
            account: init.account_name.clone(),
            venue: venue.clone(),
        };
        if public_only {
            config.interest_observer = Some(self.public_topics.observer(&venue));
        }
        let (spawned, receive) = tokio::sync::oneshot::channel();
        #[cfg(any(test, feature = "test-support"))]
        let plan = self
            .construction_test_plans
            .get(user)
            .cloned()
            .unwrap_or(plan);
        let proxy_authority_required = [
            Some(&plan.http),
            plan.public_http.as_ref(),
            plan.read_http.as_ref(),
            plan.read_public_http.as_ref(),
            plan.public_read_http.as_ref(),
            plan.public_cors_http.as_ref(),
        ]
        .into_iter()
        .flatten()
        .any(|route| route.authorize || route.tunnel_url.is_some());
        let authority = authority.clone();
        let running_guard = running.clone();
        #[cfg(test)]
        let e2e_venue = self.e2e_venue.clone();
        let request_budget =
            (!user.is_empty()).then(|| self.venue_budget.admission(user, &venue, false));
        let placed = self.threads.place(move |placement| {
            if let Err(error) = authority.check_admission() {
                let _ = spawned.send(Err(error));
                return;
            }
            let mut transport = NetworkTransport::with_routing(plan, tokens).with_venue(&venue);
            if let Some(budget) = request_budget {
                transport = transport.with_request_budget(budget);
            }
            if let Some(user) = &config.report_user {
                transport = transport.with_report_user(user.clone());
            }
            // A fee retirement fences this engine: a write queued on it before the fence
            // must not reach the venue with the old fee policy after the successor publishes.
            let retired = running_guard.clone();
            transport = transport.with_io_guard(Arc::new(move || {
                authority.check().is_ok() && !retired.commands_fenced()
            }));
            #[cfg(test)]
            let transport = crate::delegated_e2e_io::Io::new(transport, e2e_venue);
            let result =
                safe_cex_native::spawn_venue_account(&venue, &options, transport, signer, config)
                    .map(|(handle, task)| {
                        tokio::task::spawn_local(async move {
                            let _ = task.await;
                            drop(placement);
                        });
                        if let Some(inbox) = algo_inbox {
                            #[cfg(test)]
                            let test_running = algo_running.clone();
                            let task = tokio::task::spawn_local(crate::algos::run_with_identity(
                                handle.clone(),
                                algo_client,
                                algo_who,
                                emit,
                                broadcast,
                                algo_signer,
                                algo_placed,
                                algo_held,
                                algo_running,
                                algo_twap_owner,
                                algo_identity,
                                algo_notify,
                                algo_auto_stop,
                                inbox,
                            ));
                            #[cfg(test)]
                            let _ = test_running.test_host_abort.set(task.abort_handle());
                            drop(task);
                        }
                        handle
                    });
            let _ = spawned.send(result.map_err(|error| error.to_string()));
        });
        if !placed {
            return Err("engine threads stopped".into());
        }
        let handle = receive
            .await
            .map_err(|_| "engine thread failed".to_owned())??;
        let account = Account {
            user: user.to_owned(),
            name: init.account_name.clone(),
            identity,
            venue: init.exchange_name.clone(),
            venue_account,
            handle,
            link,
            public_only,
            builder_fee_policy: Mutex::new(builder_fee_policy),
            fee_stop_claim: Mutex::default(),
            signing,
            token: proxy_token,
            proxy_authority_required,
            fingerprint,
            holders: LabelState::default(),
            resident_auto_stop,
            algos,
            algo_owner,
            placed: placed_symbols,
            held,
            frame_reads: Arc::new(tokio::sync::Semaphore::new(MAX_FRAME_READS)),
            reads: Arc::new(tokio::sync::Semaphore::new(MAX_READS)),
            metadata_refreshes: Arc::new(tokio::sync::Semaphore::new(MAX_METADATA_REFRESHES)),
            running,
            twap_owner,
        };
        Ok((account, remote))
    }

    /// The account `user` holds under `name` through `holder`, never another user's.
    pub fn held(&self, user: &str, name: &str, holder: u64) -> Option<Arc<Account>> {
        let accounts = self.accounts.lock().unwrap();
        let account = accounts
            .get(&(user.to_owned(), name.to_owned()))
            .filter(|account| account.identity.is_none() && self.holds(account, holder))
            .cloned()
            .or_else(|| {
                accounts
                    .values()
                    .find(|account| {
                        account.user == user
                            && account.labels(holder).iter().any(|label| label == name)
                    })
                    .cloned()
            })?;
        let holds = account.holders.lock().unwrap().by_id.contains_key(&holder);
        holds.then_some(account)
    }

    /// Releases a holder; DELEGATED disconnects start their separate retention clock.
    pub fn release(self: &Arc<Self>, account: &Arc<Account>, holder: u64, disposal: Disposal) {
        self.release_with_labels(account, holder, disposal, Vec::new(), Vec::new(), None);
    }

    fn release_with_labels(
        self: &Arc<Self>,
        account: &Arc<Account>,
        holder: u64,
        disposal: Disposal,
        mut labels: Vec<String>,
        mut leaving: Vec<Arc<str>>,
        page: Option<crate::algos::LeavingPage>,
    ) {
        let page_dispose = matches!(disposal, Disposal::PageDisposed | Disposal::Orphaned);
        let (last, stopped, delegated_live, delegated) = {
            let mut holders = account.holders.lock().unwrap();
            // Read once under the lock an in-place return to COSIGNED also takes (AGT-383).
            let delegated = account.delegated().is_some();
            let removed = holders.by_id.get(&holder).cloned();
            leaving.extend(holders.registrations(holder, None));
            holders.remove(holder);
            if let Some(held) = holders.labels.remove(&holder) {
                labels.extend(held.into_keys());
            }
            if removed.is_none() && delegated {
                return;
            }
            account.hand_over(&mut holders, holder);
            if page_dispose && delegated {
                // The leaving registration's stale copies leave with it, before the
                // keep decision, so a removed socket can never be what keeps the key.
                holders.detach_registrations(account, &leaving);
            }
            let delegated_live = holders.delegated_live_besides(&leaving);
            let last = if delegated {
                holders.by_id.values().all(Option::is_none)
            } else {
                holders.by_id.is_empty()
            };
            (last, holders.disposed, delegated_live, delegated)
        };
        account.auto_stop_holder_left();
        if delegated {
            // AGT-79: a page dispose detaches only its own holder. The account and its
            // resident signer stop with the last live DELEGATED holder; a parked one may
            // be this device's own stale socket and must not keep a removed key resident.
            if page_dispose {
                let keep = if stopped { !last } else { delegated_live };
                if !keep {
                    self.dispose_departed_delegated(account, disposal);
                } else {
                    Log::info(&format!(
                        "detach {}: holder {holder} left, a DELEGATED holder keeps it (disposal={})",
                        account.name,
                        disposal.as_str()
                    ));
                }
                return;
            }
            if disposal == Disposal::SocketClosed && !stopped {
                self.retain_delegated(account, labels);
                return;
            }
        }
        if last && delegated {
            self.dispose_departed_delegated(account, disposal);
        } else if last {
            if let Some(page) = page {
                account.running.page_leaves(page);
            }
            self.dispose_for(account, disposal, "account disposed", None);
        } else if let Some(page) = page {
            page.still_held();
        }
    }

    pub(crate) fn release_label(
        self: &Arc<Self>,
        account: &Arc<Account>,
        holder: u64,
        label: &str,
        disposal: Disposal,
    ) {
        self.release_page(account, holder, label, disposal, None);
    }

    /// `release_label` for a page that stays to sign its algos' stop cancels.
    pub(crate) fn release_page(
        self: &Arc<Self>,
        account: &Arc<Account>,
        holder: u64,
        label: &str,
        disposal: Disposal,
        page: Option<crate::algos::LeavingPage>,
    ) {
        let page_dispose = matches!(disposal, Disposal::PageDisposed | Disposal::Orphaned)
            && account.delegated().is_some();
        let (still_held, leaving, stop) = {
            let mut holders = account.holders.lock().unwrap();
            let leaving = holders.registrations(holder, Some(label));
            holders.confirmed.remove(&(holder, label.into()));
            let (remaining, removed) = if let Some(labels) = holders.labels.get_mut(&holder) {
                let removed = labels.remove(label).is_some();
                (labels.values().find_map(Clone::clone), removed)
            } else {
                (None, false)
            };
            if removed
                && disposal == Disposal::SocketClosed
                && account.delegated().is_some()
                && !holders.disposed
            {
                holders.departed_labels.insert(label.to_owned());
            }
            if let Some(live) = remaining {
                holders.by_id.insert(holder, Some(live.clone()));
                if holders.signing == Some(holder) {
                    account.sign_through(&mut holders, holder, &live);
                }
                // AGT-79: this socket keeps another alias, but the disposed
                // registration's stale copies still leave, and a remaining COSIGNED
                // alias never keeps the resident key alone.
                let stop = page_dispose && !holders.disposed && {
                    holders.detach_registrations(account, &leaving);
                    !holders.delegated_live_besides(&leaving)
                };
                (true, leaving, stop)
            } else {
                (false, leaving, false)
            }
        };
        account.auto_stop_holder_left();
        if stop {
            self.dispose_departed_delegated(account, disposal);
        } else if !still_held {
            self.release_with_labels(
                account,
                holder,
                disposal,
                vec![label.to_owned()],
                leaving,
                page,
            );
        } else if let Some(page) = page {
            page.still_held();
        }
    }

    pub(crate) fn account_log_label(&self, user: &str, name: &str, venue: &str) -> String {
        let presence = self.presence.lock().unwrap();
        let handle = presence
            .get(user)
            .and_then(|seen| seen.chat_handle.as_ref());
        format!("{} {name} {venue}", user_log_label(user, handle))
    }

    /// A socket of `user` opened: retain only its validated public handle for logs.
    pub fn user_connected(&self, user: &str, chat_handle: Option<&crate::auth::ChatHandle>) {
        Log::info(&format!(
            "hosted user connected: {}",
            user_log_label(user, chat_handle)
        ));
        let now = std::time::Instant::now();
        let mut presence = self.presence.lock().unwrap();
        presence
            .entry(user.to_owned())
            .and_modify(|seen| {
                seen.socket_at = now;
                seen.chat_handle = chat_handle.cloned();
            })
            .or_insert(Presence {
                socket_at: now,
                told_at: None,
                chat_handle: chat_handle.cloned(),
            });
    }

    /// The line for a user whose session was disposed for no browser at `disposed_at`
    /// and who has opened no socket since, at most once per user per RETURN_LOG_EVERY.
    fn did_not_return(
        &self,
        user: &str,
        disposed_at: std::time::Instant,
        now: std::time::Instant,
    ) -> Option<String> {
        let mut presence = self.presence.lock().unwrap();
        let seen = presence.entry(user.to_owned()).or_insert(Presence {
            socket_at: disposed_at,
            told_at: None,
            chat_handle: None,
        });
        if seen.socket_at > disposed_at
            || seen
                .told_at
                .is_some_and(|told| now.duration_since(told) < RETURN_LOG_EVERY)
        {
            return None;
        }
        seen.told_at = Some(now);
        Some(format!(
            "hosted user did not return: {} after {} min",
            user_log_label(user, seen.chat_handle.as_ref()),
            now.duration_since(disposed_at).as_secs() / 60
        ))
    }

    /// Sends the stops still owed to this session for one account, oldest first, and
    /// consumes each only once `out` accepted all of its frames. A session resumed
    /// `from` an owner carries that owner's claims under its own `resume_id`, so one
    /// it cannot receive yet survives its next park, and a claim still waiting for
    /// its outcomes reaches this output when they are ready. A session that can't be
    /// an owner (a reopened tab, a second device) is told an expiry stop once between
    /// them; another session's init never costs an owner its claim.
    pub(crate) fn deliver_notices(
        &self,
        account: &Account,
        from: Option<&str>,
        resume_id: &str,
        out: &crate::out::Out,
        label: &str,
    ) -> Vec<crate::algos::Kept> {
        let mut notices = self.notices.lock().unwrap();
        notices.expire();
        let mut delivered = deliver_owed(
            &mut notices,
            &account.notice_key(),
            from,
            Some((resume_id, out, label)),
        );
        delivered.extend(deliver_owed(
            &mut notices,
            &account.fee_notice_key(),
            from,
            Some((resume_id, out, label)),
        ));
        delivered
    }

    /// Takes what `from` is owed, or the told-once notice, as though every frame sent.
    #[cfg(any(test, feature = "test-support"))]
    pub fn take_notice(
        &self,
        user: &str,
        name: &str,
        fingerprint: &str,
        from: Option<&str>,
    ) -> Option<crate::algos::Kept> {
        let mut notices = self.notices.lock().unwrap();
        notices.expire();
        let key = (user.to_owned(), name.to_owned(), fingerprint.to_owned());
        let mut delivered = deliver_owed(&mut notices, &key, from, None);
        let fee_key = (user.to_owned(), name.to_owned(), String::new());
        delivered.extend(deliver_owed(&mut notices, &fee_key, from, None));
        (!delivered.is_empty()).then(|| {
            delivered
                .into_iter()
                .fold(crate::algos::Kept::default(), |mut all, kept| {
                    all.notices.extend(kept.notices);
                    all.ends.extend(kept.ends);
                    all
                })
        })
    }

    /// Where the algo host leaves a notice for a browser that is gone.
    pub(crate) fn keep_notice(&self, account: &Account, owner: &str) -> crate::algos::StopNotice {
        let notices = self.notices.clone();
        let accounts = Arc::downgrade(&self.accounts);
        let key = (account.user.clone(), account.registry_name().to_owned());
        let fingerprint = account.fingerprint.clone();
        let notice_key = account.notice_key();
        let owner = owner.to_owned();
        Box::new(move |kept| {
            let Some(accounts) = accounts.upgrade() else {
                return;
            };
            // Keep the ownership comparison and retained insertion atomic with replacement.
            let accounts = accounts.lock().unwrap();
            if accounts
                .get(&key)
                .is_some_and(|current| current.fingerprint != fingerprint)
            {
                return;
            }
            let mut notices = notices.lock().unwrap();
            notices.expire();
            let record = notices.record(&notice_key);
            // One expiry stop per owner and account; builder-fee stops it is owed stay.
            let stops = record.owed.entry(owner.clone()).or_default();
            stops.retain(|stop| stop.generation.is_some());
            stops.push(OwedStop {
                generation: None,
                kept: Some(kept.clone()),
            });
            record.other = Some(kept);
            flush_notice_waiters(&mut notices, &notice_key);
        })
    }

    /// A session parking on an account whose fee retirement has not reported yet would
    /// be told live through an output that is closing: it is owed the stop instead.
    fn owe_parking_fee_stop(&self, account: &Account, resume_id: &str) {
        let Some(generation) = *account.fee_stop_claim.lock().unwrap() else {
            return;
        };
        let mut notices = self.notices.lock().unwrap();
        notices.expire();
        if notices.reported.contains_key(&generation) {
            return;
        }
        let stops = notices
            .record(&account.fee_notice_key())
            .owed
            .entry(resume_id.to_owned())
            .or_default();
        if !stops.iter().any(|stop| stop.generation == Some(generation)) {
            stops.push(OwedStop {
                generation: Some(generation),
                kept: None,
            });
        }
    }

    /// Fills the claim this retirement's parked sessions took, then tells live holders.
    fn keep_fee_stop_for_parked(
        &self,
        account: &Arc<Account>,
        live: Option<crate::algos::StopNotice>,
    ) -> crate::algos::StopNotice {
        let generation = *account.fee_stop_claim.lock().unwrap();
        let key = account.fee_notice_key();
        let notices = self.notices.clone();
        Box::new(move |kept| {
            // Live holders are told under the same lock `park` takes, so a holder
            // parking now is either told here or owed a claim, never neither.
            let mut notices = notices.lock().unwrap();
            if let Some(generation) = generation {
                notices.expire();
                fill_fee_stop(&mut notices, &key, generation, &kept);
            }
            if let Some(live) = &live {
                live(kept);
            }
        })
    }

    /// With algos, their host settles chases first, then disposes the engine and signer.
    /// `server_stopped` marks a stop the box itself made (`AlgoInput::Dispose`).
    fn stop(
        &self,
        account: &Arc<Account>,
        reason: &str,
        stopped: Option<crate::algos::StopNotice>,
        cause: DisposalCause,
        server_stopped: Option<tokio::sync::oneshot::Sender<()>>,
    ) {
        self.stop_with_order_policy(account, reason, stopped, cause, server_stopped, false);
    }

    fn stop_with_order_policy(
        &self,
        account: &Arc<Account>,
        reason: &str,
        stopped: Option<crate::algos::StopNotice>,
        cause: DisposalCause,
        server_stopped: Option<tokio::sync::oneshot::Sender<()>>,
        leave_resting_orders: bool,
    ) {
        if let Some(resident) = &account.delegated() {
            let mut accounts = self.accounts.lock().unwrap();
            let mut holders = account.holders.lock().unwrap();
            holders.cancel_retention();
            holders.disposed = true;
            let key = (account.user.clone(), account.registry_name().to_owned());
            let transferred = accounts.get(&key).is_some_and(|current| {
                !Arc::ptr_eq(current, account)
                    && current
                        .delegated()
                        .as_ref()
                        .is_some_and(|next| Arc::ptr_eq(next, resident))
            });
            if !transferred {
                resident.revoke();
            }
            if holders.by_id.values().all(Option::is_none)
                && accounts
                    .get(&key)
                    .is_some_and(|current| Arc::ptr_eq(current, account))
            {
                accounts.remove(&key);
            }
        }
        account.handle.begin_disposal(cause);
        if leave_resting_orders {
            account
                .running
                .register_fee_stop(self.keep_fee_stop_for_parked(account, stopped));
            #[cfg(test)]
            if account
                .running
                .test_abort_on_fee_disposal
                .load(Ordering::Acquire)
                && let Some(host) = account.running.test_host_abort.get()
            {
                host.abort();
            }
            let sent = account.algos.as_ref().is_some_and(|sender| {
                sender
                    .send(crate::algos::AlgoInput::DisposeKeepingOrders {
                        reason: reason.to_owned(),
                        stopped: None,
                    })
                    .is_ok()
            });
            if !sent {
                account.running.finish_release_without_algo_host();
                self.end_epoch(account, tealstreet_events::v1::EpochEnd::Stop);
                account
                    .running
                    .dispose_fee_engine(&account.handle, account.link.as_deref());
            }
            return;
        }
        if !account.running.io_allowed() {
            let stopped = stopped.unwrap_or_else(|| Box::new(|_| {}));
            if !account.algos.as_ref().is_some_and(|sender| {
                sender
                    .send(crate::algos::AlgoInput::RouterFence { stopped })
                    .is_ok()
            }) {
                account.running.finish_release_without_algo_host();
                self.end_epoch(account, tealstreet_events::v1::EpochEnd::Fence);
                account.handle.dispose();
                if let Some(link) = &account.link {
                    link.mark_unavailable();
                }
            }
            return;
        }
        let server_stopped_sent = server_stopped.is_some();
        if let Some(link) = &account.link {
            account.running.sign_stop_through(link);
        }
        let handed = account.algos.as_ref().is_some_and(|algos| {
            algos
                .send(crate::algos::AlgoInput::Dispose {
                    reason: reason.to_owned(),
                    stopped,
                    server_stopped,
                    signer_failed: cause == DisposalCause::Crashed,
                })
                .is_ok()
        });
        if !handed {
            account.running.finish_release_without_algo_host();
            self.end_epoch(
                account,
                if server_stopped_sent {
                    tealstreet_events::v1::EpochEnd::ServerStop
                } else if cause == DisposalCause::Crashed {
                    tealstreet_events::v1::EpochEnd::SignerFailure
                } else {
                    tealstreet_events::v1::EpochEnd::Stop
                },
            );
            if let Some(link) = &account.link {
                link.mark_unavailable();
            }
            account.handle.dispose();
            // Dropped instead when an algo host died: its orders are unknown.
            if let Some(page) = account.running.take_leaving()
                && account.algos.is_none()
            {
                page.stopped(Vec::new());
            }
        }
    }

    /// A signer that keeps answering with failures stops the account. The page
    /// re-inits on its next pong; algos do not restart, so whoever holds it is told.
    fn signer_failed(&self, account: &Arc<Account>) {
        Log::error(
            &format!("signer for {} failing; disposing", account.venue),
            &crate::telemetry::Report {
                kind: "signer.failing",
                summary: "signer keeps failing; account disposed",
                user_id: Some(&account.user),
                user_tag: Some(user_tag(&account.user)),
                venue: Some(&account.venue),
                ..Default::default()
            },
        );
        let name = account.name.clone();
        let live = account.live_outboxes();
        for outbox in &live {
            outbox(crate::envelope::algo_error(
                &name,
                Value::String(
                    "Remote signing failed repeatedly: this account stopped and is restarting. \
                     Orders and Nuke need it back; reload if it does not return."
                        .to_owned(),
                ),
            ));
        }
        let stopped: crate::algos::StopNotice = Box::new(move |kept| {
            let frames = kept.frames(&name);
            for outbox in &live {
                for frame in &frames {
                    outbox(frame.clone());
                }
            }
        });
        self.dispose_for(
            account,
            Disposal::SignerFailures,
            "remote signing failed repeatedly",
            Some(stopped),
        );
    }

    /// Whether `holder` still holds `account`; disposing drops every holder.
    pub fn holds(&self, account: &Account, holder: u64) -> bool {
        account.holders.lock().unwrap().by_id.contains_key(&holder)
    }

    /// Whether `holder` still holds `account` under `label`. AGT-79 can detach a
    /// stale DELEGATED label while its socket keeps another alias.
    pub fn holds_label(&self, account: &Account, holder: u64, label: &str) -> bool {
        let holders = account.holders.lock().unwrap();
        holders.by_id.contains_key(&holder)
            && !holders
                .detached_labels
                .contains(&(holder, label.to_owned()))
            && (account.delegated().is_none()
                || holders
                    .labels
                    .get(&holder)
                    .is_none_or(|labels| labels.contains_key(label)))
    }

    /// The held placements of `(user, registry_name)`'s resident Auto SL, shared by every
    /// account built for it on this box. An entry lives while a hold does, or its resident's
    /// confirmed stops (TEAL-871) for a retention period: an idle one is dropped when the next
    /// account is built.
    pub(crate) fn resident_holds(
        &self,
        user: &str,
        registry_name: &str,
    ) -> crate::resident_auto_stop::Holds {
        let mut holds = self.resident_holds.lock().unwrap();
        let now = safe_cex_algos::executor::now_ms();
        holds.retain(|_, held| {
            Arc::strong_count(held) > 1 || !held.lock().is_ok_and(|held| held.idle(now))
        });
        holds
            .entry((user.to_owned(), registry_name.to_owned()))
            .or_default()
            .clone()
    }

    /// Disposes regardless of other holders (a rebuilt init or a fatal signer).
    pub fn dispose(&self, account: &Arc<Account>, disposal: Disposal) {
        self.dispose_for(account, disposal, "account disposed", None);
    }

    /// New settings rebuild `account`: its algos stop now, their finals told through
    /// `outbox`, rather than left running for a page told they stopped.
    pub fn stop_for_new_settings(
        &self,
        account: &Arc<Account>,
        outbox: Outbox,
        disposal: Disposal,
    ) {
        self.dispose_for(
            account,
            disposal,
            "its key or connection settings changed",
            Some(tell_through(account, vec![outbox])),
        );
    }

    /// The newest explicit mode choice wins (Sam, 2026-11-15): a verified COSIGNED join
    /// erases the DELEGATED resident's key and stops its algos, telling the joining page.
    /// Resting venue orders stay; the caller then builds the account as COSIGNED.
    /// `stop` revokes the key unless a successor already holds the same resident. Every live
    /// holder hears the algo finals; every other confirmed registration is told it was released.
    /// `Ok(false)`: the account holds no DELEGATED key, so the join attaches as usual.
    fn release_delegated(
        &self,
        account: &Arc<Account>,
        holder: u64,
        outbox: Outbox,
        builder_fee_policy: BuilderFeePolicy,
    ) -> Result<bool, String> {
        const CHANGED: &str = "The account registration changed; account not attached";
        let key = (account.user.clone(), account.registry_name().to_owned());
        let leave_resting_orders = {
            let pending = self.pending_inits.lock().unwrap();
            // One step with the currency check: a DELEGATED publish or upgrade that wins the
            // accounts lock first makes this release stale, and one that loses it sees the bar.
            let mut accounts = self.accounts.lock().unwrap();
            if !accounts
                .get(&key)
                .is_some_and(|current| Arc::ptr_eq(current, account))
            {
                return Err(CHANGED.into());
            }
            if account.delegated().is_none() {
                return Ok(false);
            }
            let current_policy = *account.builder_fee_policy.lock().unwrap();
            let observed_policy = pending
                .get(&key)
                .filter(|entry| !entry.public_only)
                .map_or(current_policy, |entry| {
                    current_policy.newest(entry.builder_fee_policy)
                });
            if !observed_policy.accepts(builder_fee_policy) {
                return Err(STALE_BUILDER_FEE_POLICY.into());
            }
            let leave_resting_orders = current_policy.exempt != builder_fee_policy.exempt;
            let until = tokio::time::Instant::now() + retention::DELEGATED_RETENTION;
            self.delegated_bars.lock().unwrap().insert(
                key.clone(),
                DelegatedBar {
                    until,
                    builder_fee_policy: observed_policy.newest(builder_fee_policy),
                },
            );
            // In the same step: no join can attach to the released account and miss the notice.
            if leave_resting_orders {
                claim_fee_stop_for_parked(
                    &self.parked,
                    &self.notices,
                    account,
                    self.resumed_from(holder).as_deref(),
                );
                note_fee_stop_joiner(&self.fee_stop_joiners, holder, account);
                account.handle.begin_disposal(DisposalCause::Removed);
                account.running.fence_algo_commands();
            }
            account.running.fence_stopped_twaps(until);
            accounts.remove(&key);
            leave_resting_orders
        };
        // Parked, retained and offline registrations hold no outbox; the bar refuses them
        // with `mode_released` when they return.
        let others: Vec<(String, Outbox, Option<Arc<str>>)> = account
            .holders
            .lock()
            .unwrap()
            .confirmed
            .iter()
            .filter(|((id, _), (requested, _, _))| {
                *id != holder && *requested == crate::envelope::AccountSigningMode::Delegated
            })
            .map(|((_, label), (_, out, instance))| (label.clone(), out.clone(), instance.clone()))
            .collect();
        let mut told = if leave_resting_orders {
            account.live_socket_outboxes(holder)
        } else {
            account.live_outboxes()
        };
        let same = |a: &Outbox, b: &Outbox| std::ptr::addr_eq(Arc::as_ptr(a), Arc::as_ptr(b));
        if !told.iter().any(|live| same(live, &outbox)) {
            told.push(outbox);
        }
        self.dispose_for(
            account,
            if leave_resting_orders {
                Disposal::BuilderFeePolicyChanged {
                    mode_released: true,
                }
            } else {
                Disposal::ModeReleased
            },
            "Cosigned was selected",
            Some(tell_through(account, told)),
        );
        // Tagged: an attached registration awaits no reply, so the client admits only its own.
        for (label, out, instance) in &others {
            let notice = crate::envelope::delegated_released(label);
            out(match instance {
                Some(instance) => crate::envelope::with_instance_id(notice, instance),
                None => notice,
            });
        }
        // A successor published meanwhile keeps its resident; this join must not replace it.
        if self.accounts.lock().unwrap().contains_key(&key) {
            return Err(CHANGED.into());
        }
        Ok(true)
    }

    /// AGT-383: an account built COSIGNED and upgraded to DELEGATED still has its browser
    /// signer, so a verified explicit COSIGNED join returns it to that signer in place.
    /// One locked step (accounts, holders, signer) erases the resident key, re-points the
    /// link at the joining socket, bars a quiet DELEGATED return and detaches the DELEGATED
    /// devices, which cannot sign; the actor and its algos are never told anything.
    /// `Ok(false)`: the account holds no DELEGATED key, so the join attaches as usual.
    pub(crate) fn return_delegated(
        &self,
        account: &Arc<Account>,
        holder: u64,
        outbox: Outbox,
        token: Option<(String, u64)>,
        label: &str,
    ) -> Result<bool, String> {
        let key = (account.user.clone(), account.registry_name().to_owned());
        let incoming = self.builder_fee_policy(holder);
        // The DELEGATED resident's epoch, before the return changes its signer.
        let epoch = self.events.as_ref().and_then(|outbox| {
            crate::event_link::resident_epoch(outbox, &self.router_leases, account, None)
        });
        let told = {
            let pending = self.pending_inits.lock().unwrap();
            let accounts = self.accounts.lock().unwrap();
            if !accounts
                .get(&key)
                .is_some_and(|current| Arc::ptr_eq(current, account))
            {
                return Err("The account registration changed; account not attached".into());
            }
            if account.delegated().is_none() {
                return Ok(false);
            }
            let current = *account.builder_fee_policy.lock().unwrap();
            let incoming = if incoming.confirmed() {
                incoming
            } else {
                current
            };
            let observed = pending
                .get(&key)
                .filter(|entry| !entry.public_only)
                .map_or(current, |entry| current.newest(entry.builder_fee_policy));
            if current.exempt != incoming.exempt || !observed.accepts(incoming) {
                return Err(STALE_BUILDER_FEE_POLICY.into());
            }
            let observed = observed.newest(incoming);
            let mut holders = account.holders.lock().unwrap();
            if holders.disposed
                || account.handle.disposal_cause().is_some()
                || !account.running.io_allowed()
            {
                return Err("Account is retiring; account not attached".into());
            }
            account
                .signing
                .return_to_browser(holder, outbox.clone())
                .map_err(|reason| reason.reason().to_owned())?;
            self.delegated_bars.lock().unwrap().insert(
                key,
                DelegatedBar {
                    until: tokio::time::Instant::now() + retention::DELEGATED_RETENTION,
                    builder_fee_policy: observed,
                },
            );
            holders.cancel_retention();
            let told = holders.detach_for_cosigned(holder, label);
            account.record_hold(
                &mut holders,
                holder,
                Live { outbox, token },
                label,
                Some(crate::envelope::AccountSigningMode::Cosigned),
            );
            told
        };
        // Its own end: the algo host is never told and its jobs run on under
        // COSIGNED, so the hub drops them without a notice (§7's table).
        if let (Some(outbox), Some(epoch)) = (&self.events, epoch) {
            outbox.end(
                &epoch,
                tealstreet_events::v1::EpochEnd::Returned,
                Vec::new(),
                now_ms(),
            );
        }
        Log::info(&format!(
            "return {}: Cosigned was selected; the resident key is erased and {} DELEGATED registration(s) detached",
            account.name,
            told.len()
        ));
        account.broadcast_signing_mode();
        for (label, out, instance) in &told {
            let notice = crate::envelope::delegated_released(label);
            out(match instance {
                Some(instance) => crate::envelope::with_instance_id(notice, instance),
                None => notice,
            });
        }
        Ok(true)
    }

    fn released_twap_guard(&self, user: &str, registry_name: &str) -> ReleasedTwapGuard {
        ReleasedTwapGuard {
            released: self.released_twaps.clone(),
            key: (user.to_owned(), registry_name.to_owned()),
        }
    }

    #[cfg(test)]
    pub(crate) fn bar_for_test(&self, user: &str, init: &InitPayload) {
        let name = identity::registry_name(user, init).unwrap();
        let until = tokio::time::Instant::now() + retention::DELEGATED_RETENTION;
        self.delegated_bars.lock().unwrap().insert(
            (user.to_owned(), name),
            DelegatedBar {
                until,
                builder_fee_policy: BuilderFeePolicy::default(),
            },
        );
    }

    #[cfg(test)]
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn release_twaps_for_test(&self, user: &str, init: &InitPayload, twaps: &[&str]) {
        let name = identity::registry_name(user, init).unwrap();
        let until = tokio::time::Instant::now() + retention::DELEGATED_RETENTION;
        let twaps = twaps.iter().map(|twap| (*twap).to_owned());
        self.released_twaps
            .lock()
            .unwrap()
            .record(&(user.to_owned(), name), twaps, until);
    }

    /// The live bar on this account, if an explicit Cosigned choice released it.
    fn delegated_bar(&self, key: &(String, String)) -> Option<tokio::time::Instant> {
        let mut bars = self.delegated_bars.lock().unwrap();
        let now = tokio::time::Instant::now();
        bars.retain(|_, bar| bar.until > now);
        bars.get(key).map(|bar| bar.until)
    }

    /// A DELEGATED init of a released account that does not carry an explicit Delegated
    /// choice. Every client instance of that owner and key is barred alike.
    pub(crate) fn delegated_barred(&self, user: &str, init: &InitPayload) -> bool {
        init.claim_delegated != Some(true) && self.delegated_bar_set(user, init)
    }

    /// The bar regardless of `claimDelegated`: only a fresh verified claim may pass it,
    /// never a resume, which carries no possession proof.
    pub(crate) fn delegated_bar_set(&self, user: &str, init: &InitPayload) -> bool {
        identity::registry_name(user, init)
            .is_ok_and(|name| self.delegated_bar(&(user.to_owned(), name)).is_some())
    }

    /// Reset only the live admitted holder's current account; retire older joins.
    pub(crate) fn reset_settings(
        &self,
        account: &Arc<Account>,
        holder: u64,
        outbox: Outbox,
    ) -> bool {
        let key = (account.user.clone(), account.registry_name().to_owned());
        let mut pending = self.pending_inits.lock().unwrap();
        let mut accounts = self.accounts.lock().unwrap();
        if account.is_public()
            || !account.running.io_allowed()
            || account.handle.disposal_cause().is_some()
            || !accounts
                .get(&key)
                .is_some_and(|current| Arc::ptr_eq(current, account))
        {
            return false;
        }
        let mut holders = account.holders.lock().unwrap();
        if !holders.by_id.get(&holder).is_some_and(Option::is_some) {
            return false;
        }
        accounts.remove(&key);
        *holders = Holders {
            disposed: true,
            ..Default::default()
        };
        if let Some(incarnation) = pending.remove(&key) {
            for current in incarnation.attempts.iter().chain(&incarnation.probes) {
                current.store(false, Ordering::Release);
            }
        }
        drop(holders);
        drop(accounts);
        drop(pending);
        self.stop_for_new_settings(account, outbox, Disposal::SettingsChanged);
        true
    }

    fn dispose_for(
        &self,
        account: &Arc<Account>,
        disposal: Disposal,
        reason: &str,
        stopped: Option<crate::algos::StopNotice>,
    ) {
        self.dispose_unless(account, disposal, reason, stopped, |_| false);
    }

    /// AGT-79's DELEGATED holder count decided this disposal outside the accounts lock. An
    /// in-place return to COSIGNED (AGT-383), which holds that lock throughout, may have
    /// landed since: then the account is COSIGNED and stays while anyone holds it.
    fn dispose_departed_delegated(&self, account: &Arc<Account>, disposal: Disposal) {
        self.dispose_unless(account, disposal, "account disposed", None, |holders| {
            account.delegated().is_none() && !holders.by_id.is_empty()
        });
    }

    /// Disposes unless `kept`, read under the accounts lock, says otherwise.
    fn dispose_unless(
        &self,
        account: &Arc<Account>,
        disposal: Disposal,
        reason: &str,
        stopped: Option<crate::algos::StopNotice>,
        kept: impl FnOnce(&Holders) -> bool,
    ) {
        let mut accounts = self.accounts.lock().unwrap();
        let holders: Vec<u64> = {
            let holders = account.holders.lock().unwrap();
            if kept(&holders) {
                Log::info(&format!(
                    "keep {}: returned to COSIGNED and still held (disposal={})",
                    account.name,
                    disposal.as_str()
                ));
                drop(holders);
                release_fee_stop_claim(&self.notices, account);
                return;
            }
            holders.by_id.keys().copied().collect()
        };
        Log::info(&format!(
            "dispose {}: {reason} (disposal={}, holders {holders:?})",
            account.name,
            disposal.as_str()
        ));
        let key = (account.user.clone(), account.registry_name().to_owned());
        if accounts
            .get(&key)
            .is_some_and(|current| Arc::ptr_eq(current, account))
        {
            accounts.remove(&key);
        }
        if account.delegated().is_some() {
            let mut holders = account.holders.lock().unwrap();
            holders.cancel_retention();
            *holders = Holders {
                disposed: true,
                ..Default::default()
            };
        }
        drop(accounts);
        if account.delegated().is_none() {
            *account.holders.lock().unwrap() = Holders {
                disposed: true,
                ..Default::default()
            };
        }
        let stopped = if stopped.is_none() && !account.running.io_allowed() {
            Some(self.keep_notice(account, "router-lease"))
        } else {
            stopped
        };
        let cause = match disposal {
            Disposal::NoBrowser => DisposalCause::ResumeExpired,
            Disposal::PageDisposed
            | Disposal::Orphaned
            | Disposal::ModeReleased
            | Disposal::BuilderFeePolicyChanged {
                mode_released: true,
            } => DisposalCause::Removed,
            Disposal::PublicData
            | Disposal::SettingsChanged
            | Disposal::Replaced
            | Disposal::BuilderFeePolicyChanged {
                mode_released: false,
            } => DisposalCause::Replaced,
            Disposal::SignerFailures => DisposalCause::Crashed,
            Disposal::Moving if self.planned_move(&account.user) => DisposalCause::Moving,
            Disposal::Moving
            | Disposal::NoClient48h
            | Disposal::ProxyTokenExpired
            | Disposal::JoinFailed
            | Disposal::SocketClosed => DisposalCause::Stopped,
        };
        self.stop_with_order_policy(
            account,
            reason,
            stopped,
            cause,
            None,
            matches!(disposal, Disposal::BuilderFeePolicyChanged { .. }),
        );
    }

    /// The process is stopping: every account's algos settle and its engine ends,
    /// within `deadline`. Holders stay, so browsers still sign those cancels and
    /// are told. False if some account had not ended by then.
    pub async fn drain(&self, deadline: Duration) -> bool {
        self.stopping.store(true, Ordering::Relaxed);
        self.user_drains.box_draining(true);
        let accounts: Vec<Arc<Account>> = self.accounts.lock().unwrap().values().cloned().collect();
        let mut queued = Vec::new();
        for account in &accounts {
            let server_stopped = if account.delegated().is_some() {
                self.emit_event(account, crate::host_notify::restart_shutdown());
                self.events.as_ref().map(|_| {
                    let (sender, receiver) = tokio::sync::oneshot::channel();
                    queued.push(receiver);
                    sender
                })
            } else {
                None
            };
            self.stop(
                account,
                "the server is restarting",
                None,
                DisposalCause::Stopped,
                server_stopped,
            );
        }
        let until = tokio::time::Instant::now() + deadline;
        let stopped = async {
            while self.threads.accounts() > 0 {
                if tokio::time::Instant::now() >= until {
                    return false;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            true
        };
        // Best-effort and bounded; it runs beside, never after, the engine wait.
        // Each algo host queues its `algoStopped` notices first; a host that is
        // gone drops its sender, which ends that wait too.
        let flushed = async {
            if let Some(outbox) = &self.events {
                let until = tokio::time::Instant::now() + crate::host_notify::RESTART_FLUSH;
                let _ = tokio::time::timeout_at(until, async {
                    for receiver in queued {
                        let _ = receiver.await;
                    }
                })
                .await;
                outbox
                    .flush(until.saturating_duration_since(tokio::time::Instant::now()))
                    .await;
            }
        };
        tokio::join!(stopped, flushed).0
    }

    /// The operator drains the box: sockets move as their algos end, and only
    /// users already live here may init. Running algos are never stopped for it.
    pub fn start_drain(&self) {
        self.user_drains.box_draining(true);
        self.drain.send_if_modified(|drain| {
            let starts = *drain == Drain::Off;
            if starts {
                *drain = Drain::Waiting;
            }
            starts
        });
    }

    /// Break-glass: stop every chase and TWAP through the SIGTERM path, which tells
    /// each live page what stopped, and only then move every socket. False if some
    /// account had not ended within `deadline`.
    pub async fn break_glass(&self, deadline: Duration) -> bool {
        self.box_forced.store(true, Ordering::Release);
        self.start_drain();
        let until = tokio::time::Instant::now() + deadline;
        let mut settled = self.drain(deadline).await;
        // A host zeroes its counts only after telling its pages what stopped.
        while settled && self.running_algos() != (0, 0) {
            if tokio::time::Instant::now() >= until {
                settled = false;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        self.drain.send_replace(Drain::Now);
        settled
    }

    /// Ends a drain that did not end in a restart.
    pub fn undrain(&self) {
        self.stopping.store(false, Ordering::Relaxed);
        self.drain.send_replace(Drain::Off);
        self.user_drains.box_draining(false);
        self.box_forced.store(false, Ordering::Release);
    }

    pub(crate) fn planned_move(&self, user: &str) -> bool {
        let entry = self.user_drains.get(user);
        if self.box_forced.load(Ordering::Acquire)
            || entry.forced()
            || self.drain_state() == Drain::Now
        {
            return false;
        }
        self.drain_state() == Drain::Waiting || entry.planned_move()
    }

    pub fn start_user_drain(&self, user: &str, cap_ms: u64) -> Value {
        let status = self.user_drains.start(user, cap_ms);
        self.algos_ended
            .send_modify(|revision| *revision = revision.wrapping_add(1));
        status
    }

    pub(crate) fn start_protected_user_drain(
        &self,
        user: &str,
        cap_ms: u64,
    ) -> Result<Value, &'static str> {
        let status = self
            .user_drains
            .start_guarded(user, cap_ms, || self.has_retained_delegated(user))?;
        self.algos_ended
            .send_modify(|revision| *revision = revision.wrapping_add(1));
        Ok(status)
    }

    pub(crate) fn start_rebalance_user_drain(
        &self,
        user: &str,
        cap_ms: u64,
        protect_residents: bool,
        attempt: crate::user_drain::RebalanceAttempt,
    ) -> Result<Value, &'static str> {
        if attempt.boot_id != self.router_leases.boot_id() {
            return Err("source-restarted");
        }
        let status =
            self.user_drains
                .start_rebalance(user, cap_ms, protect_residents, attempt, || {
                    self.has_retained_delegated(user)
                })?;
        self.algos_ended
            .send_modify(|revision| *revision = revision.wrapping_add(1));
        Ok(status)
    }

    pub(crate) fn has_retained_delegated(&self, user: &str) -> bool {
        let accounts = self.accounts.lock().unwrap();
        accounts.values().any(|account| {
            if account.user != user {
                return false;
            }
            let holders = account.holders.lock().unwrap();
            !holders.disposed
                && holders.retention.is_some()
                && account
                    .delegated()
                    .is_some_and(|resident| resident.available())
        })
    }

    pub(crate) fn return_home_release(
        &self,
        user: &str,
        request: &str,
        ttl: Duration,
    ) -> Result<Value, crate::user_drain::IdleReleaseError> {
        self.user_drains.idle_release_guarded(
            user,
            request,
            ttl,
            crate::user_drain::IdleReleasePurpose::ReturnHome,
            || self.has_retained_delegated(user),
        )
    }

    /// Detached from the HTTP request: disconnecting an operator cannot abandon cleanup.
    pub fn force_user_drain(
        self: &Arc<Self>,
        user: &str,
        id: &str,
    ) -> Option<tokio::task::JoinHandle<bool>> {
        let accounts = self.user_drains.begin_force(user, id)?;
        let registry = self.clone();
        let (user, id) = (user.to_owned(), id.to_owned());
        Some(tokio::spawn(async move {
            let until = tokio::time::Instant::now() + crate::user_drain::FORCE_DEADLINE;
            let mut queued = Vec::new();
            for account in &accounts {
                let keep = registry.keep_notice(account, &id);
                let weak = Arc::downgrade(account);
                let stopped = Box::new(move |kept: crate::algos::Kept| {
                    if let Some(account) = weak.upgrade() {
                        for frame in kept.frames(&account.name) {
                            account.reach_live(Some(frame));
                        }
                    }
                    keep(kept);
                });
                let (server_stopped, receiver) = tokio::sync::oneshot::channel();
                queued.push(receiver);
                registry.stop(
                    account,
                    "the operator forced a user drain",
                    Some(stopped),
                    DisposalCause::Stopped,
                    Some(server_stopped),
                );
            }
            // The host's DELEGATED check reads the signer weakly, and an absent user's
            // account may have no other owner: hold it until its stops are queued.
            let _ = tokio::time::timeout(crate::host_notify::RESTART_FLUSH, async {
                for receiver in queued {
                    let _ = receiver.await;
                }
            })
            .await;
            drop(accounts);
            let settled = loop {
                if registry.user_drains.status(&user)["algosDone"] == true {
                    break true;
                }
                if tokio::time::Instant::now() >= until {
                    break false;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            };
            registry.user_drains.end_force(&user, &id);
            registry
                .algos_ended
                .send_modify(|revision| *revision = revision.wrapping_add(1));
            settled
        }))
    }

    pub fn drain_state(&self) -> Drain {
        *self.drain.borrow()
    }

    /// Changes as a drain starts, goes break-glass or ends.
    pub fn watch_drain(&self) -> tokio::sync::watch::Receiver<Drain> {
        self.drain.subscribe()
    }

    /// Changes as any account's chases or TWAPs end.
    pub fn watch_algos_ended(&self) -> tokio::sync::watch::Receiver<u64> {
        self.algos_ended.subscribe()
    }

    /// `(chases, twaps)` running on this box, parked accounts included.
    pub fn running_algos(&self) -> (usize, usize) {
        self.accounts
            .lock()
            .unwrap()
            .values()
            .map(|account| account.running.counts())
            .fold((0, 0), |(chases, twaps), (more_chases, more_twaps)| {
                (chases + more_chases, twaps + more_twaps)
            })
    }

    /// The one account `user` has on `venue` under `label` (its registry name,
    /// or a label a live, parked, departed or retained client used), for the
    /// Live Activity position read (TEAL-268), when it is DELEGATED. `None` when
    /// there is none here, the label names more than one account of any mode
    /// (never guess between two), or the one it names is not DELEGATED.
    pub fn delegated_by_label(&self, user: &str, venue: &str, label: &str) -> Option<Arc<Account>> {
        self.scan_delegated_label(user, venue, label, |_, _| {})
    }

    fn scan_delegated_label(
        &self,
        user: &str,
        venue: &str,
        label: &str,
        after_candidate: impl FnMut(usize, &Arc<Account>),
    ) -> Option<Arc<Account>> {
        self.scan_live_label(user, venue, label, false, after_candidate)
    }

    pub(crate) fn hosted_by_label(
        &self,
        user: &str,
        venue: &str,
        label: &str,
    ) -> Option<Arc<Account>> {
        self.scan_live_label(user, venue, label, true, |_, _| {})
    }

    /// The event link's accounts for `user` (REALTIME_EVENTS_v1 §8): every
    /// private account here, in either signing mode. Empty while stopping.
    pub(crate) fn event_link_accounts(&self, user: &str) -> Vec<Arc<Account>> {
        if self.stopping.load(Ordering::Acquire) {
            return Vec::new();
        }
        let Ok(accounts) = self.accounts.lock() else {
            return Vec::new();
        };
        accounts
            .values()
            .filter(|account| account.user == user && !account.public_only)
            .cloned()
            .collect()
    }

    pub(crate) fn live_algo_accounts(&self, user: &str) -> Option<LiveAlgoAccounts> {
        let membership = self.accounts.version();
        if !membership.is_multiple_of(2) || self.stopping.load(Ordering::Acquire) {
            return None;
        }
        let candidates: Vec<_> = self
            .accounts
            .lock()
            .ok()?
            .values()
            .filter(|account| account.user == user && !account.public_only)
            .cloned()
            .collect();
        if candidates.len() > 64 {
            return None;
        }
        let candidates: Vec<_> = candidates
            .into_iter()
            .map(|account| {
                let signing = account.signing.label_version();
                (account, signing)
            })
            .collect();
        let mut accounts = Vec::new();
        for (account, signing) in &candidates {
            if !signing.is_multiple_of(2) {
                return None;
            }
            if account.signing.live_activity_delegated()? {
                accounts.push(account.clone());
            }
        }
        accounts.sort_by(|a, b| (&a.venue, a.registry_name()).cmp(&(&b.venue, b.registry_name())));
        let snapshot = LiveAlgoAccounts {
            accounts,
            membership,
            candidates,
        };
        snapshot.unchanged(self).then_some(snapshot)
    }

    fn scan_live_label(
        &self,
        user: &str,
        venue: &str,
        label: &str,
        hosted: bool,
        mut after_candidate: impl FnMut(usize, &Arc<Account>),
    ) -> Option<Arc<Account>> {
        for _ in 0..3 {
            let membership = self.accounts.version();
            let candidates: Vec<_> = self
                .accounts
                .lock()
                .ok()?
                .values()
                .filter(|account| account.user == user && account.venue == venue)
                .cloned()
                .collect();
            // Capture every version before reading any label: the unchanged
            // intervals must overlap across the entire owner-scoped scan.
            let versions: Vec<_> = candidates
                .iter()
                .map(|account| (account.holders.version(), account.signing.label_version()))
                .collect();
            if !membership.is_multiple_of(2)
                || versions
                    .iter()
                    .any(|(h, s)| !h.is_multiple_of(2) || !s.is_multiple_of(2))
            {
                continue;
            }
            let mut found = None;
            let mut ambiguous = false;
            for (index, account) in candidates.iter().enumerate() {
                let holders = account.holders.lock().ok()?;
                let matches = account.name == label || holders.has_label(label);
                drop(holders);
                if matches {
                    ambiguous |= found.is_some();
                    found = Some(account.clone());
                }
                after_candidate(index, account);
            }
            let delegated = match &found {
                Some(account) => account.signing.live_activity_delegated()? || hosted,
                None => false,
            };
            if membership == self.accounts.version()
                && candidates
                    .iter()
                    .zip(&versions)
                    .all(|(account, (holders, signing))| {
                        *holders == account.holders.version()
                            && *signing == account.signing.label_version()
                    })
            {
                return found.filter(|_| !ambiguous && delegated);
            }
        }
        None
    }

    /// Whether `user` holds any private account here, live or parked.
    pub fn live_here(&self, user: &str) -> bool {
        self.accounts
            .lock()
            .unwrap()
            .keys()
            .any(|(holder, _)| holder == user)
    }

    /// A closing socket's fee retirements it was told of only live: one whose host has not
    /// reported is owed to its session under `resume_id`, or to no one if it cannot resume.
    pub(crate) fn owe_closing_joiner_fee_stops(
        &self,
        socket: u64,
        user: &str,
        resume_id: Option<&str>,
    ) {
        let retired = self.fee_stop_joiners.lock().unwrap().remove(&socket);
        let Some(resume_id) = resume_id else {
            return;
        };
        for account in retired
            .into_iter()
            .flatten()
            .filter_map(|account| account.upgrade())
        {
            if account.user == user {
                self.owe_parking_fee_stop(&account, resume_id);
            }
        }
    }

    /// Moves a closing socket's private accounts under `resume_id` for the grace
    /// window. Their signers suspend: signs already sent wait for a resume.
    /// COSIGNED retirement stays marked when holders clear, so a late close cannot park it.
    pub fn park(
        self: &Arc<Self>,
        resume_id: String,
        user: &str,
        accounts: Vec<(Arc<Account>, u64)>,
    ) {
        let Some(&(_, socket)) = accounts.first() else {
            return;
        };
        let mut parked = Vec::with_capacity(accounts.len());
        for (account, holder) in accounts {
            if account.user != user
                || parked
                    .iter()
                    .any(|(previous, _)| Arc::ptr_eq(previous, &account))
            {
                continue;
            }
            self.owe_parking_fee_stop(&account, &resume_id);
            let park_holder = self.next_id();
            {
                let mut holders = account.holders.lock().unwrap();
                // A socket an in-place return to COSIGNED detached (AGT-383) parks nothing,
                // unless it has held again since. Either way its one close consumes the entry.
                if holders.detached_sockets.remove(&holder)
                    && !holders.by_id.get(&holder).is_some_and(Option::is_some)
                {
                    continue;
                }
                if account.delegated().is_some() {
                    if !holders.by_id.get(&holder).is_some_and(Option::is_some) {
                        continue;
                    }
                    if holders.disposed {
                        // Stopped accounts keep live holders only for their final notices.
                        drop(holders);
                        self.release(&account, holder, Disposal::SocketClosed);
                        continue;
                    }
                } else if holders.disposed {
                    continue;
                } else if account.handle.disposal_cause().is_some() {
                    drop(holders);
                    self.release(&account, holder, Disposal::SocketClosed);
                    continue;
                }
                holders.remove(holder);
                if let Some(mut labels) = holders.labels.remove(&holder) {
                    for live in labels.values_mut() {
                        *live = None;
                    }
                    holders.labels.insert(park_holder, labels);
                }
                holders.insert(park_holder, None);
                account.hand_over(&mut holders, holder);
            }
            self.retain_delegated(&account, Vec::new());
            account.auto_stop_holder_left();
            parked.push((account, park_holder));
        }
        if parked.is_empty() {
            return;
        }
        let parking: Vec<Arc<Account>> =
            parked.iter().map(|(account, _)| account.clone()).collect();
        self.parked.lock().unwrap().insert(
            resume_id.clone(),
            Parked {
                user: user.to_owned(),
                socket,
                accounts: parked,
                expires_at: tokio::time::Instant::now() + self.resume_grace,
                alias_until: None,
                resumed_by: None,
                proof: None,
            },
        );
        // A retirement claimed after this loop removed the holder but before this insert
        // saw neither a live holder nor this park; the per-generation owe dedupes.
        for account in &parking {
            self.owe_parking_fee_stop(account, &resume_id);
        }
        let registry = self.clone();
        let grace = self.resume_grace;
        tokio::spawn(async move {
            tokio::time::sleep(grace).await;
            let expired = registry.parked.lock().unwrap().remove(&resume_id);
            if let Some(expired) = expired {
                let reason = format!("no browser for {}s", grace.as_secs());
                let disposed_at = std::time::Instant::now();
                let user = expired.user.clone();
                let watcher = registry.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(RETURN_WAIT).await;
                    if let Some(line) =
                        watcher.did_not_return(&user, disposed_at, std::time::Instant::now())
                    {
                        Log::warn(&line);
                    }
                });
                for (account, park_holder) in expired.accounts {
                    // No browser to tell: the next init of the account is told.
                    let last = {
                        let mut holders = account.holders.lock().unwrap();
                        holders.remove(park_holder);
                        holders.labels.remove(&park_holder);
                        account.hand_over(&mut holders, park_holder);
                        holders.by_id.is_empty()
                    };
                    if last && account.delegated().is_none() {
                        let stopped = registry.keep_notice(&account, &resume_id);
                        registry.dispose_for(&account, Disposal::NoBrowser, &reason, Some(stopped));
                    }
                }
            }
            // A resumed id stays an alias for one more grace window.
            tokio::time::sleep(grace).await;
            let mut parked = registry.parked.lock().unwrap();
            if parked
                .get(&resume_id)
                .is_some_and(|alias| alias.alias_until.is_some())
            {
                parked.remove(&resume_id);
            }
        });
    }

    /// A resumable session opened under `resume_id`; it closes when told.
    pub fn open_session(
        &self,
        resume_id: &str,
        user: &str,
        proof: &str,
        socket: u64,
    ) -> Arc<tokio::sync::Notify> {
        let close = Arc::new(tokio::sync::Notify::new());
        self.open.lock().unwrap().insert(
            resume_id.to_owned(),
            OpenSession {
                user: user.to_owned(),
                proof: proof.to_owned(),
                socket,
                close: close.clone(),
                parked: Vec::new(),
            },
        );
        close
    }

    /// The session under `resume_id` has closed and parked its accounts.
    pub fn session_closed(&self, resume_id: &str) {
        if let Some(open) = self.open.lock().unwrap().remove(resume_id) {
            for parked in open.parked {
                let _ = parked.send(());
            }
        }
    }

    /// A resume naming a session still open for the same user: the old socket
    /// dropped without a close frame. Tells it to close; resolves once parked.
    /// Only that session's in-band proof closes it, never the URL id alone (TEAL-376).
    pub fn take_over(
        &self,
        resume_id: &str,
        user: &str,
        proof: Option<&str>,
    ) -> Option<tokio::sync::oneshot::Receiver<()>> {
        let mut open = self.open.lock().unwrap();
        let session = open
            .get_mut(resume_id)
            .filter(|session| session.user == user && proof_matches(Some(&session.proof), proof))?;
        let (parked, wait) = tokio::sync::oneshot::channel();
        session.parked.push(parked);
        session.close.notify_one();
        Some(wait)
    }

    /// Releases a COSIGNED label the page's earlier session still holds, for a page whose
    /// resume of `resume_id` took nothing back: that session is still open, or an earlier
    /// socket already resumed it and dropped before the page learned its new id (TEAL-1098).
    /// Only that session's hold goes; any other holder keeps the account. The release is
    /// immediate, since the page's `init` for a re-added account may follow at once.
    /// The caller has checked that session's in-band proof with `resume_proven`.
    pub(crate) fn release_unresumed_label(
        self: &Arc<Self>,
        resume_id: &str,
        user: &str,
        socket: u64,
        label: &str,
    ) -> bool {
        let mut next = Some(resume_id.to_owned());
        // Each step moves to a later socket, so this ends.
        while let Some(id) = next {
            let open = self
                .open
                .lock()
                .unwrap()
                .get(&id)
                .filter(|session| session.user == user)
                .map(|session| session.socket);
            if open.is_some_and(|holder| self.release_open_label(holder, user, label)) {
                return true;
            }
            let (released, resumed_by) = {
                let mut parked = self.parked.lock().unwrap();
                let Some(entry) = parked.get_mut(&id).filter(|entry| entry.user == user) else {
                    return false;
                };
                let index = entry.accounts.iter().position(|(account, holder)| {
                    account.delegated().is_none()
                        && account
                            .parked_labels(*holder)
                            .iter()
                            .any(|held| held == label)
                });
                let released = index.map(|index| {
                    let (account, holder) = entry.accounts[index].clone();
                    // Lock order parked -> holders, as in `resume_delegated`.
                    if account.release_parked_label(holder, label) {
                        entry.accounts.remove(index);
                    }
                    account
                });
                (released, entry.resumed_by)
            };
            if let Some(account) = released {
                account.auto_stop_holder_left();
                let unheld = account.holders.lock().unwrap().by_id.is_empty();
                if unheld {
                    self.dispose_for(&account, Disposal::PageDisposed, "account disposed", None);
                }
                return true;
            }
            // What this socket itself resumed, it disposes as its own.
            next = resumed_by
                .filter(|&by| by != socket)
                .and_then(|by| self.session_of(by));
        }
        false
    }

    /// The resume id of the session `socket` serves, or parked.
    fn session_of(&self, socket: u64) -> Option<String> {
        let open = self
            .open
            .lock()
            .unwrap()
            .iter()
            .find_map(|(id, session)| (session.socket == socket).then(|| id.clone()));
        // A closing session parks before it leaves `open`, so one of the two has it.
        open.or_else(|| {
            let parked = self.parked.lock().unwrap();
            parked
                .iter()
                .find_map(|(id, entry)| (entry.socket == socket).then(|| id.clone()))
        })
    }

    /// Releases `label` from a socket that looks open but whose page has moved on. Its
    /// session still lists the account, so its close must not park it there again.
    fn release_open_label(self: &Arc<Self>, socket: u64, user: &str, label: &str) -> bool {
        let Some(account) = self
            .held(user, label, socket)
            .filter(|account| account.delegated().is_none())
        else {
            return false;
        };
        {
            let mut holders = account.holders.lock().unwrap();
            let only = holders
                .labels
                .get(&socket)
                .is_none_or(|labels| labels.keys().all(|held| held == label));
            if only {
                holders.detached_sockets.insert(socket);
            }
        }
        self.release_label(&account, socket, label, Disposal::PageDisposed);
        true
    }

    /// Takes back parked COSIGNED accounts for the same user. DELEGATED
    /// accounts retain their parked holder until their original expiry; only
    /// this socket may claim them, one label at a time, with `resume_delegated`.
    /// Unknown, expired and foreign ids return no accounts.
    pub fn resume(
        &self,
        resume_id: &str,
        user: &str,
        holder: u64,
        token: (String, u64),
        outbox: &dyn Fn(&str) -> Outbox,
    ) -> Vec<Arc<Account>> {
        let mut parked = self.parked.lock().unwrap();
        let Some(entry) = parked.get_mut(resume_id) else {
            return Vec::new();
        };
        if entry.user != user
            || entry.alias_until.is_some()
            || tokio::time::Instant::now() >= entry.expires_at
            || crate::auth::Verifier::check_expiry(Some(token.1), now_ms()).is_err()
        {
            return Vec::new();
        }
        let accounts = entry
            .accounts
            .extract_if(.., |(account, _)| {
                account.delegated().is_none() && self.matches_builder_fee_policy(account, holder)
            })
            .collect::<Vec<_>>();
        entry.alias_until = Some(now_ms() + 2 * self.resume_grace.as_millis() as u64);
        entry.resumed_by = Some(holder);
        drop(parked);
        accounts
            .into_iter()
            .filter_map(|(account, park_holder)| {
                let incoming = self.builder_fee_policy(holder);
                let key = (user.to_owned(), account.registry_name().to_owned());
                let current = self.accounts.lock().unwrap();
                if !current
                    .get(&key)
                    .is_some_and(|resident| Arc::ptr_eq(resident, &account))
                    || account.delegated().is_some()
                    || account.handle.disposal_cause().is_some()
                    || (incoming.confirmed()
                        && !account.is_public()
                        && account.builder_fee_policy.lock().unwrap().exempt != incoming.exempt)
                {
                    return None;
                }
                let labels = {
                    let mut holders = account.holders.lock().unwrap();
                    // An in-place return to COSIGNED ended this park (AGT-383).
                    if !holders.by_id.get(&park_holder).is_some_and(Option::is_none) {
                        return None;
                    }
                    holders.remove(park_holder);
                    holders.labels.remove(&park_holder).unwrap_or_default()
                };
                let labels = if labels.is_empty() {
                    vec![account.name.clone()]
                } else {
                    labels.into_keys().collect()
                };
                for label in labels {
                    let outbox = outbox(&label);
                    let routed = if account.identity.is_some() {
                        let (outbox, label) = (outbox.clone(), label.clone());
                        Arc::new(move |text| {
                            outbox(crate::envelope::with_account_label(text, &label))
                        }) as Outbox
                    } else {
                        outbox.clone()
                    };
                    if account.hold_requested(
                        holder,
                        Live {
                            outbox: routed,
                            token: Some(token.clone()),
                        },
                        &label,
                        Some(crate::envelope::AccountSigningMode::Cosigned),
                    ) != HoldOutcome::Held
                    {
                        return None;
                    }
                }
                self.record_reused_fee_policy(&account, &key, incoming);
                Some(account)
            })
            .collect()
    }
}

impl Registry {
    /// Whether `proof` is the in-band proof issued to the session `resume_id` names, parked or
    /// still open. The URL's resume id alone never authorizes a resume or a takeover (TEAL-376).
    pub fn resume_proven(&self, resume_id: &str, user: &str, proof: Option<&str>) -> bool {
        // The open entry first: `close` binds the parked proof before it drops the open entry, so
        // once the open entry is gone the parked proof is already bound. No window refuses it.
        if let Some(open) = self
            .open
            .lock()
            .unwrap()
            .get(resume_id)
            .map(|session| (session.user.clone(), session.proof.clone()))
        {
            return open.0 == user && proof_matches(Some(&open.1), proof);
        }
        self.parked
            .lock()
            .unwrap()
            .get(resume_id)
            .is_some_and(|entry| entry.user == user && proof_matches(entry.proof.as_deref(), proof))
    }

    /// Binds the parking socket's in-band proof; called before `session_closed`.
    pub fn bind_resume_proof(&self, resume_id: &str, proof: &str) {
        if let Some(entry) = self.parked.lock().unwrap().get_mut(resume_id) {
            entry.proof = Some(proof.to_owned());
        }
    }

    /// DELEGATED labels still parked under `resume_id` that `socket` may claim.
    pub fn delegated_resumable(&self, resume_id: &str, user: &str, socket: u64) -> Vec<String> {
        let parked = self.parked.lock().unwrap();
        let Some(entry) = parked.get(resume_id).filter(|entry| {
            entry.user == user
                && entry.resumed_by == Some(socket)
                && tokio::time::Instant::now() < entry.expires_at
        }) else {
            return Vec::new();
        };
        let mut labels: Vec<String> = entry
            .accounts
            .iter()
            .filter(|(account, _)| {
                account.delegated().is_some() && self.matches_builder_fee_policy(account, socket)
            })
            .flat_map(|(account, park_holder)| account.parked_labels(*park_holder))
            .collect();
        labels.sort();
        labels.dedup();
        labels
    }

    /// AGT-54: re-attaches one parked DELEGATED label to the socket that resumed
    /// its session, keeping the resident signer. Owner, label, venue, identity
    /// digest and settings must all match; anything else needs a fresh handover.
    pub fn resume_delegated(
        &self,
        resume_id: &str,
        user: &str,
        socket: u64,
        token: (String, u64),
        init: &InitPayload,
        outbox: Outbox,
    ) -> Option<Arc<Account>> {
        if crate::auth::Verifier::check_expiry(Some(token.1), now_ms()).is_err() {
            return None;
        }
        let label = init.account_name.as_str();
        let fingerprint = init.fingerprint();
        let account = {
            let mut parked = self.parked.lock().unwrap();
            let entry = parked.get_mut(resume_id).filter(|entry| {
                entry.user == user
                    && entry.resumed_by == Some(socket)
                    && tokio::time::Instant::now() < entry.expires_at
                    && proof_matches(entry.proof.as_deref(), init.resume_proof.as_deref())
            })?;
            let index = entry.accounts.iter().position(|(account, park_holder)| {
                account.delegated().is_some()
                    && self.matches_builder_fee_policy(account, socket)
                    && account.venue == init.exchange_name
                    && account.matches_init(user, init)
                    && same_handover_settings(&account.fingerprint, &fingerprint)
                    && account
                        .parked_labels(*park_holder)
                        .iter()
                        .any(|parked| parked == label)
            })?;
            let (account, park_holder) = entry.accounts[index].clone();
            // Lock order parked -> holders; nothing takes them in reverse.
            if account.release_parked_label(park_holder, label) {
                entry.accounts.remove(index);
            }
            account
        };
        let incoming = self.builder_fee_policy(socket);
        let key = (user.to_owned(), account.registry_name().to_owned());
        let accounts = self.accounts.lock().unwrap();
        let current = accounts
            .get(&key)
            .is_some_and(|current| Arc::ptr_eq(current, &account));
        // The resumed socket is new: say again that it stands down, before it holds (TEAL-838).
        let stood_down = account.note_auto_stop_stand_down(
            socket,
            label,
            init.auto_stop_stands_down,
            crate::envelope::AccountSigningMode::Delegated,
        );
        // A disposed, replaced or expired account is never revived by a resume.
        let held = current
            && (!incoming.confirmed()
                || account.builder_fee_policy.lock().unwrap().exempt == incoming.exempt)
            && account.hold_requested(
                socket,
                Live {
                    outbox,
                    token: Some(token),
                },
                label,
                Some(crate::envelope::AccountSigningMode::Delegated),
            ) == HoldOutcome::Held;
        if held {
            self.record_reused_fee_policy(&account, &key, incoming);
        } else {
            account.restore_auto_stop_stand_down(socket, label, stood_down);
        }
        held.then_some(account)
    }
}

/// Constant-time over equal lengths; a missing proof never matches.
fn proof_matches(expected: Option<&str>, presented: Option<&str>) -> bool {
    let (Some(expected), Some(presented)) = (expected, presented) else {
        return false;
    };
    expected.len() == presented.len()
        && expected
            .bytes()
            .zip(presented.bytes())
            .fold(0u8, |diff, (a, b)| diff | (a ^ b))
            == 0
}

/// Engine/routing settings after possession proof. Mode and passphrase can differ
/// between COSIGNED and sealed DELEGATED init; two COSIGNED fingerprints still
/// compare a captured passphrase digest, whose change needs explicit settings.
pub(crate) fn same_handover_settings(old: &str, new: &str) -> bool {
    let parse = |text: &str| serde_json::from_str::<Map<String, Value>>(text).ok();
    let (Some(mut old), Some(mut new)) = (parse(old), parse(new)) else {
        return false;
    };
    let delegated = old.contains_key("hostedSigningMode") || new.contains_key("hostedSigningMode");
    for fields in [&mut old, &mut new] {
        fields.remove("hostedSigningMode");
        if delegated {
            fields.remove("passphrase");
        }
    }
    old == new
}

/// The top-level init fields (names only) on which two fingerprints differ.
fn differing_fields(old: &str, new: &str) -> Vec<String> {
    let parse = |text: &str| {
        serde_json::from_str::<serde_json::Map<String, Value>>(text).unwrap_or_default()
    };
    let (old, new) = (parse(old), parse(new));
    let mut fields: Vec<String> = old
        .keys()
        .chain(new.keys())
        .filter(|field| old.get(*field) != new.get(*field))
        .cloned()
        .collect();
    fields.sort();
    fields.dedup();
    fields
}

/// 128 bits from the OS CSPRNG, hex; never derived from time, counters or users.
pub fn resume_id() -> String {
    let mut bytes = [0u8; 16];
    getrandom::getrandom(&mut bytes).expect("OS entropy");
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// AGT-196: the venue account `init` connects to, the same for every login
/// holding its key, so their fills share one `fillKey`. A key this cannot read
/// falls back to this user's own account, which no other login shares: its
/// fills match no other login's claim and fail open, so it is logged.
pub(crate) fn shared_venue_account(
    user: &str,
    venue: &str,
    registry_name: &str,
    init: &InitPayload,
) -> String {
    identity::venue_account(init).unwrap_or_else(|_| {
        // Closed fields only: the venue name, never the key or the user.
        Log::warn(&format!(
            "fill claims: venue account unavailable (cause=unreadable_key venue={}); \
             its fills stay unclaimed",
            if safe_cex_venues::supported(venue) {
                venue
            } else {
                "unknown"
            }
        ));
        crate::host_notify::Scope::new(user, venue, registry_name, "").account_digest
    })
}

/// Test accounts on a test venue, for this crate's tests and the two-box harness
/// (`tests/boxes.rs`); built only for tests or the `test-support` feature.
#[cfg(any(test, feature = "test-support"))]
pub mod testing {
    /// Inspect real native account sections in transport fixtures. This creates
    /// no production store message or mutable-store implementation.
    pub fn native_frame_data(envelope: &serde_json::Value) -> Option<serde_json::Value> {
        use base64::Engine;
        if envelope["d"]["op"] != "frame" {
            return None;
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(envelope["d"]["data"].as_str()?)
            .ok()?;
        let mut rows = serde_json::Map::new();
        for (kind, payload) in safe_cex_engine::wire::sections(&bytes) {
            let field = match kind {
                26 => "socketHealth",
                27 => "activeChasers",
                28 => "activeTWAPs",
                29 => "ordersRisk",
                30 => "displayedPositions",
                31 => "displayedMargin",
                32 => "balanceInfo",
                _ => continue,
            };
            let value = safe_cex_store_frames::decode_section(payload).expect("native section");
            rows.insert(
                field.into(),
                serde_json::to_value(value).expect("fixture native value"),
            );
        }
        Some(serde_json::Value::Object(rows))
    }

    /// Integration fixtures route real probe and resident transports to loopback.
    /// This does not disable admission, replace proof strategies or inject outcomes.
    pub fn set_routing(
        registry: &mut super::Registry,
        user: &str,
        plan: safe_cex_native::RoutingPlan,
    ) {
        registry.construction_test_plans.insert(user.into(), plan);
    }

    /// Synthetic venue fixtures have no real private-startup transport. The
    /// production proof requirement remains the default; legacy fixtures opt out explicitly.
    pub fn set_join_admission(registry: &mut super::Registry, enabled: bool) {
        registry.join_admission_override = Some(enabled);
    }

    use super::*;

    #[cfg(test)]
    pub(crate) fn local_proof_binding(
        registry: &mut Registry,
        user: &str,
        init: &InitPayload,
        facts: &str,
    ) {
        let projection =
            safe_cex_crypto::admission::identity::Projection::from_json(user, facts).unwrap();
        registry.local_proof_bindings.insert(
            (user.into(), admission::admission_fingerprint(init)),
            Arc::new(projection),
        );
        let http = safe_cex_native::HttpRoute {
            prefix: "in-memory://local-proof-fixture".into(),
            ..Default::default()
        };
        let ws = safe_cex_native::WsRoute {
            host: Some("in-memory://local-proof-fixture".into()),
            ..Default::default()
        };
        registry.construction_test_plans.insert(
            user.into(),
            RoutingPlan {
                http: http.clone(),
                public_http: Some(http.clone()),
                read_http: Some(http.clone()),
                read_public_http: Some(http.clone()),
                public_read_http: Some(http),
                ws: safe_cex_native::WsRoutes {
                    public: ws.clone(),
                    private: ws.clone(),
                    business: ws,
                },
                ..Default::default()
            },
        );
    }

    pub fn identity_digest(user: &str, init: &InitPayload) -> Result<Option<String>, String> {
        identity::digest(user, init)
    }

    pub fn bind_identity(account: &mut Arc<Account>, init: &InitPayload) {
        let identity = identity::actor_digest(&account.user, init).unwrap();
        let account =
            Arc::get_mut(account).expect("identity is bound before sharing the test account");
        account.twap_owner = Arc::new(crate::twap_owner::Binding::new(
            identity.as_deref().unwrap_or(&account.user),
        ));
        account.identity = identity;
    }

    #[cfg(test)]
    pub(crate) fn e2e_registry(
        user: &str,
        venue: crate::delegated_e2e_io::MockVenue,
    ) -> Arc<Registry> {
        e2e_registry_with_grace(user, venue, Duration::from_secs(60))
    }

    #[cfg(test)]
    pub(crate) fn e2e_registry_with_grace(
        user: &str,
        venue: crate::delegated_e2e_io::MockVenue,
        resume_grace: Duration,
    ) -> Arc<Registry> {
        let mut registry = Registry::new(
            EngineThreads::start(1).unwrap(),
            Duration::from_millis(1),
            resume_grace,
        );
        registry.e2e_venue = Some(venue);
        // A missing override must fail locally rather than reach a venue.
        let http = safe_cex_native::HttpRoute {
            prefix: "in-memory://delegated-e2e".into(),
            ..Default::default()
        };
        let ws = safe_cex_native::WsRoute {
            host: Some("in-memory://delegated-e2e".into()),
            ..Default::default()
        };
        registry.construction_test_plans.insert(
            user.into(),
            RoutingPlan {
                http: http.clone(),
                public_http: Some(http.clone()),
                read_http: Some(http.clone()),
                read_public_http: Some(http.clone()),
                public_read_http: Some(http),
                ws: safe_cex_native::WsRoutes {
                    public: ws.clone(),
                    private: ws.clone(),
                    business: ws,
                },
                ..Default::default()
            },
        );
        Arc::new(registry)
    }

    #[cfg(test)]
    pub(crate) fn engine_count(registry: &Registry) -> usize {
        registry.threads.accounts()
    }

    #[cfg(test)]
    pub(crate) fn probe_registry(plan: RoutingPlan) -> Arc<Registry> {
        let mut registry = Registry::new(
            EngineThreads::start(1).unwrap(),
            Duration::from_millis(1),
            Duration::from_secs(60),
        );
        for user in ["alice", "bob"] {
            registry
                .construction_test_plans
                .insert(user.into(), plan.clone());
        }
        Arc::new(registry)
    }

    /// A private account of `user` named `name` on `venue`, held by no socket yet,
    /// and the inbox its algo host would read.
    pub fn account_on<V: safe_cex_engine::Venue + 'static>(
        venue: V,
        names: (&str, &str, &str),
        link: Option<Arc<SignerLink>>,
        fingerprint: String,
        running: Arc<crate::algos::Running>,
    ) -> (
        Arc<Account>,
        mpsc::UnboundedReceiver<crate::algos::AlgoInput>,
    ) {
        // Tests name one venue account by its label, whoever connects it.
        let venue_account = names.1.to_owned();
        account_sharing(venue, names, link, fingerprint, running, venue_account)
    }

    /// `account_on`, connected to `venue_account` (`shared_venue_account`).
    pub fn account_sharing<V: safe_cex_engine::Venue + 'static>(
        venue: V,
        (user, name, venue_name): (&str, &str, &str),
        link: Option<Arc<SignerLink>>,
        fingerprint: String,
        running: Arc<crate::algos::Running>,
        venue_account: String,
    ) -> (
        Arc<Account>,
        mpsc::UnboundedReceiver<crate::algos::AlgoInput>,
    ) {
        let engine = safe_cex_engine::test_support::seeded_engine(venue);
        let (handle, _task) = safe_cex_native::spawn_account(
            safe_cex_native::Host::new(engine, NoIo),
            ServerConfig::default(),
        )
        .unwrap();
        let (algos, inbox) = mpsc::unbounded_channel();
        let account = Arc::new(Account {
            user: user.into(),
            name: name.into(),
            identity: None,
            venue: venue_name.into(),
            venue_account,
            handle,
            public_only: link.is_none(),
            builder_fee_policy: Mutex::default(),
            fee_stop_claim: Mutex::default(),
            signing: AccountSigner::new(None, Default::default(), link.clone(), None),
            link,
            token: ProxyToken::new(),
            proxy_authority_required: false,
            fingerprint,
            holders: LabelState::default(),
            resident_auto_stop: false,
            algos: Some(algos),
            algo_owner: Arc::default(),
            placed: PlacedSymbols::default(),
            held: Arc::default(),
            frame_reads: Arc::new(tokio::sync::Semaphore::new(MAX_FRAME_READS)),
            reads: Arc::new(tokio::sync::Semaphore::new(MAX_READS)),
            metadata_refreshes: Arc::new(tokio::sync::Semaphore::new(MAX_METADATA_REFRESHES)),
            running,
            twap_owner: Arc::new(crate::twap_owner::Binding::new(user)),
        });
        (account, inbox)
    }

    /// `user`'s loaded BTCUSDT account under `registry`, as `build` would leave it
    /// for `init`: no socket holds it until one sends that init, its algo host runs
    /// and is counted, and every command is answered at once. Call in a `LocalSet`.
    pub fn trading_account(registry: &Registry, user: &str, init: &InitPayload) -> Arc<Account> {
        let link = SignerLink::new(0, Arc::new(|_| false));
        let running = Arc::new(crate::algos::Running::new(registry.algos_ended.clone()));
        let venue = HeldLoad {
            placed: Arc::default(),
            load_after_ms: Some(0.),
            ticker: true,
        };
        let names = (
            user,
            init.account_name.as_str(),
            init.exchange_name.as_str(),
        );
        let (mut account, inbox) = account_on(
            venue,
            names,
            Some(link.clone()),
            init.fingerprint(),
            running,
        );
        bind_identity(&mut account, init);
        let account = run_algos(account, link, inbox);
        register(registry, &account);
        account
    }

    #[cfg(test)]
    pub(crate) fn registered_lighter_account(
        registry: &Registry,
        user: &str,
        init: &InitPayload,
        public: &safe_cex_crypto::admission::PublicKey,
    ) -> Arc<Account> {
        let link = SignerLink::new(0, Arc::new(|_| false));
        let running = Arc::new(crate::algos::Running::new(registry.algos_ended.clone()));
        let (mut account, inbox) = account_on(
            HeldLoad {
                placed: Arc::default(),
                load_after_ms: Some(0.),
                ticker: true,
            },
            (user, &init.account_name, &init.exchange_name),
            Some(link.clone()),
            init.fingerprint(),
            running,
        );
        let remote = safe_cex_remote_signer::remote_account(
            link.clone(),
            &init.exchange_name,
            Some(init.account_name.clone()),
            &engine_options(init, false).to_string(),
        )
        .unwrap()
        .with_registered_public_key(public)
        .unwrap();
        let options: Value = serde_json::from_str(&remote.options_json).unwrap();
        let identities = serde_json::from_value(options["signing"].clone()).unwrap();
        Arc::get_mut(&mut account).unwrap().signing = AccountSigner::new_bound(
            Some(remote.provider.clone()),
            identities,
            Some(link.clone()),
            None,
            remote.public_binding_source(),
        );
        let account = run_algos(account, link, inbox);
        register(registry, &account);
        account
    }

    /// Sends the web's algo `op` to `account`'s algo host.
    pub fn algo_op(account: &Account, op: &str, data: &str) {
        let input = crate::algos::AlgoInput::Op {
            op: op.into(),
            data: data.into(),
            origin: "test".into(),
            twap_owner: account.twap_owner.snapshot(),
            action: None,
        };
        let sent = account.algos.as_ref().map(|algos| algos.send(input));
        assert!(
            matches!(sent, Some(Ok(()))),
            "{} runs no algo host",
            account.name
        );
    }

    /// Who holds one account on this box, and whether it can sign.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Held {
        pub live: Vec<u64>,
        pub parked: bool,
        /// The live socket signing goes through.
        pub signing: Option<u64>,
        /// Its signer link would send a sign-req now (no suspended or ended session).
        pub can_sign: bool,
        pub chases: usize,
        pub twaps: usize,
    }

    /// Every account `registry` holds.
    pub fn accounts(registry: &Registry) -> Vec<Arc<Account>> {
        registry
            .accounts
            .lock()
            .unwrap()
            .values()
            .cloned()
            .collect()
    }

    /// Every account `registry` holds, by (user, account), live or parked.
    pub fn holdings(registry: &Registry) -> std::collections::BTreeMap<(String, String), Held> {
        let accounts = registry.accounts.lock().unwrap();
        accounts
            .iter()
            .map(|(key, account)| {
                let holders = account.holders.lock().unwrap();
                let mut live: Vec<u64> = holders
                    .by_id
                    .iter()
                    .filter(|(_, holder)| holder.is_some())
                    .map(|(id, _)| *id)
                    .collect();
                live.sort_unstable();
                let (chases, twaps) = account.running.counts();
                let held = Held {
                    live,
                    parked: holders.by_id.values().any(Option::is_none),
                    signing: holders.signing,
                    can_sign: account
                        .link
                        .as_ref()
                        .is_some_and(|link| link.is_available()),
                    chases,
                    twaps,
                };
                (key.clone(), held)
            })
            .collect()
    }

    #[derive(Clone)]
    pub struct NoIo;
    impl safe_cex_native::Transport for NoIo {
        fn connect(
            &self,
            _: safe_cex_engine::SocketId,
            _: String,
            _: safe_cex_native::Events,
        ) -> mpsc::UnboundedSender<String> {
            mpsc::unbounded_channel().0
        }
        fn request(&self, _: safe_cex_engine::HttpRequest, _: safe_cex_native::Events) {}
    }

    /// A BTCUSDT venue that loads after `load_after_ms`, if ever.
    pub struct HeldLoad {
        /// Placements seen while `ticker` is off; they never settle.
        pub placed: Arc<std::sync::atomic::AtomicUsize>,
        pub load_after_ms: Option<f64>,
        /// A BTCUSDT ticker, and every command answered: chases run as on a trading venue.
        pub ticker: bool,
    }
    impl safe_cex_engine::Venue for HeldLoad {
        fn fences_command_writes() -> bool {
            true
        }
        type Pending = ();
        fn start(&mut self, cx: &mut safe_cex_engine::Cx<'_, ()>) {
            if let Some(delay) = self.load_after_ms {
                cx.set_timer(delay);
            }
        }
        fn on_open(&mut self, _: &mut safe_cex_engine::Cx<'_, ()>, _: safe_cex_engine::SocketId) {}
        fn on_message(
            &mut self,
            _: &mut safe_cex_engine::Cx<'_, ()>,
            _: safe_cex_engine::SocketId,
            _: &str,
        ) {
        }
        fn on_close(
            &mut self,
            _: &mut safe_cex_engine::Cx<'_, ()>,
            _: safe_cex_engine::SocketId,
            _: u16,
        ) {
        }
        fn on_response(
            &mut self,
            _: &mut safe_cex_engine::Cx<'_, ()>,
            _: (),
            _: safe_cex_engine::Response<'_>,
        ) {
        }
        fn on_request_failed(&mut self, _: &mut safe_cex_engine::Cx<'_, ()>, _: (), _: &str) {}
        fn on_command(
            &mut self,
            cx: &mut safe_cex_engine::Cx<'_, ()>,
            command: safe_cex_engine::Command,
        ) {
            if self.ticker {
                if let Some(id) = command.completion_id() {
                    let result = match &command {
                        safe_cex_engine::Command::PlaceOrders { orders, .. } => {
                            let ids: Vec<String> =
                                (0..orders.len()).map(|i| format!("o-{i}")).collect();
                            serde_json::to_string(&ids).unwrap()
                        }
                        _ => "null".into(),
                    };
                    cx.done(id, result);
                }
                return;
            }
            match command {
                safe_cex_engine::Command::PlaceOrders { .. } => {
                    self.placed.fetch_add(1, Ordering::SeqCst);
                }
                // The nuke's cancels precede its close.
                safe_cex_engine::Command::CancelSymbolOrders { command, .. } => {
                    cx.done(command, "[]".to_owned());
                }
                _ => {}
            }
        }
        fn on_timer(&mut self, cx: &mut safe_cex_engine::Cx<'_, ()>, _: safe_cex_engine::TimerId) {
            use safe_cex_engine::model::{
                Limits, Market, MinMax, Position, PositionSide, Precision,
            };
            cx.store.set_markets(vec![Market {
                id: "BTCUSDT".into(),
                symbol: "BTCUSDT".into(),
                pretty_symbol: None,
                base: "BTC".into(),
                quote: "USDT".into(),
                active: true,
                precision: Precision {
                    amount: 0.001,
                    price: 0.1,
                },
                limits: Limits {
                    amount: MinMax {
                        min: 0.001,
                        max: 1000.,
                    },
                    leverage: MinMax { min: 1., max: 100. },
                    price: None,
                },
                contract_size: None,
                is_expiring: None,
                is_inverse: None,
                is_spot: None,
                is_perpetual: Some(true),
                is_read_only: None,
                isolated_only: None,
                reduce_only_market: false,
                taker_fee: None,
                maker_fee: None,
            }]);
            if self.ticker {
                cx.store.set_tickers(vec![safe_cex_engine::model::Ticker {
                    id: "BTCUSDT".into(),
                    symbol: "BTCUSDT".into(),
                    bid: 77_000.,
                    ask: 77_000.1,
                    last: 77_000.,
                    mark: 77_000.,
                    index: 77_000.,
                    mid_price: None,
                    percentage: 0.,
                    open_interest: 0.,
                    funding_rate: 0.,
                    funding_time: 0.,
                    volume: 0.,
                    quote_volume: 0.,
                }]);
            }
            cx.store.set_orders(Vec::new());
            cx.store.set_positions(vec![Position {
                id: "BTCUSDT-long".into(),
                symbol: "BTCUSDT".into(),
                side: PositionSide::Long,
                entry_price: 77_000.,
                notional: 77.,
                leverage: 10.,
                margin_type: None,
                position_mode: None,
                unrealized_pnl: 0.,
                realized_pnl: None,
                contracts: 0.001,
                liquidation_price: 0.,
                margin_size: None,
                last_update: None,
            }]);
        }
        fn book(&self, _: &str) -> Option<&safe_cex_engine::book::Book> {
            None
        }
        fn books(&self) -> Box<dyn Iterator<Item = (&str, &safe_cex_engine::book::Book)> + '_> {
            Box::new(std::iter::empty())
        }
    }

    /// Runs `account`'s algo host on this `LocalSet`, wired as `build` wires it.
    pub fn run_algos(
        account: Arc<Account>,
        link: Arc<SignerLink>,
        inbox: mpsc::UnboundedReceiver<crate::algos::AlgoInput>,
    ) -> Arc<Account> {
        run_algos_notifying(account, link, inbox, None)
    }

    /// `run_algos` with the host notification tap `build` adds when the lane is on.
    pub(crate) fn run_algos_notifying(
        account: Arc<Account>,
        link: Arc<SignerLink>,
        inbox: mpsc::UnboundedReceiver<crate::algos::AlgoInput>,
        notify: Option<crate::algo_notify::AlgoNotify>,
    ) -> Arc<Account> {
        run_algos_with(account, link, inbox, notify, None)
    }

    /// Whether a signature or resident write in flight holds the account's signer, which refuses
    /// a return to the browser `Busy`.
    #[cfg(test)]
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn signer_busy(account: &Account) -> bool {
        matches!(
            account.signing.return_to_browser(0, Arc::new(|_| true)),
            Err(crate::envelope::ModeTransitionRefusal::Busy)
        )
    }

    /// The resident Auto SL gate the flag on gives `account`, published in `registry` (TEAL-835).
    #[cfg(test)]
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn resident_auto_stop_gate_on(
        registry: &Registry,
        account: &Arc<Account>,
    ) -> Option<crate::resident_auto_stop::Gate> {
        super::resident_auto_stop_gate_when(
            true,
            account.public_only,
            &account.signing,
            &account.algo_owner,
            &registry.accounts,
            Default::default(),
        )
    }

    /// `run_algos_notifying` with the resident Auto SL gate the build would give (TEAL-835).
    pub(crate) fn run_algos_with(
        account: Arc<Account>,
        link: Arc<SignerLink>,
        inbox: mpsc::UnboundedReceiver<crate::algos::AlgoInput>,
        notify: Option<crate::algo_notify::AlgoNotify>,
        auto_stop: Option<crate::resident_auto_stop::Gate>,
    ) -> Arc<Account> {
        *account.algo_owner.lock().unwrap() = Some(Arc::downgrade(&account));
        let owner = account.algo_owner.clone();
        let (emit, broadcast) = algo_reach(owner);
        tokio::task::spawn_local(crate::algos::run_with_identity(
            account.handle.clone(),
            1_000_000,
            crate::audit::Who {
                user: account.user.clone(),
                account: account.name.clone(),
                venue: account.venue.clone(),
            },
            emit,
            broadcast,
            Some(link),
            account.placed.clone(),
            account.held.clone(),
            account.running.clone(),
            account.twap_owner.clone(),
            account.identity.clone(),
            notify,
            auto_stop,
            inbox,
        ));
        account
    }

    /// `account` as the registry's account for its (user, name).
    pub fn register(registry: &Registry, account: &Arc<Account>) {
        account.running.attach_restores(
            registry
                .interruptions
                .account(&account.user, account.registry_name()),
        );
        account
            .running
            .attach_released(registry.released_twap_guard(&account.user, account.registry_name()));
        if let Some(user) = registry.router_leases.get(&account.user) {
            account.running.attach_lease(user.permit());
        }
        registry.user_drains.track(
            &account.user,
            account.registry_name(),
            &account.running,
            Arc::downgrade(account),
        );
        registry.accounts.lock().unwrap().insert(
            (account.user.clone(), account.registry_name().to_owned()),
            account.clone(),
        );
    }
}

#[cfg(test)]
pub(crate) mod tests {
    /// TEAL-1060: a client's whole orders reach the algo host, for the resident, only on an account
    /// that runs one: its whole stop where a side has one, its take profit where it re-places that.
    #[tokio::test(flavor = "current_thread")]
    async fn a_clients_whole_orders_are_told_to_the_resident_where_they_change_the_slot() {
        use crate::{algos::AlgoInput, resident_auto_stop::Input};
        let order = |kind: &str| {
            serde_json::json!({"op": "placeOrders", "command": 7, "orders": [{
                "symbol": "BTCUSDT", "type": kind, "side": "sell", "amount": 0.0, "price": 70_000.0}]})
        };
        for (venue, resident, kind, told) in [
            ("woo", true, "take_profit_market", true),
            ("blofin", true, "take_profit_market", true),
            ("okx", true, "take_profit_market", false),
            ("woo", false, "take_profit_market", false),
            ("woo", true, "stop_market", true),
            ("bybit", true, "stop_market", true),
            ("hyperliquid", true, "stop_market", false),
        ] {
            tokio::task::LocalSet::new()
                .run_until(async {
                    let (mut account, mut inbox) = testing::account_on(
                        testing::HeldLoad {
                            placed: Arc::default(),
                            load_after_ms: None,
                            ticker: false,
                        },
                        ("A", "main", venue),
                        None,
                        "fingerprint".into(),
                        Arc::new(crate::algos::Running::new(Arc::new(
                            tokio::sync::watch::channel(0).0,
                        ))),
                    );
                    Arc::get_mut(&mut account).unwrap().resident_auto_stop = resident;
                    let watch = account.watch_whole_orders(&order(kind));
                    assert_eq!(watch.is_some(), told, "{venue} {resident} {kind}");
                    assert_eq!(
                        matches!(
                            inbox.try_recv(),
                            Ok(AlgoInput::WholeOrders(Input::WholeOrdersSent(..)))
                        ),
                        told,
                        "{venue} {resident} {kind}"
                    );
                    account.handle.dispose();
                })
                .await;
        }
    }

    fn grant_init_owner(registry: &Registry, epoch: u64) {
        let now = now_ms();
        registry
            .router_leases
            .accept(&crate::router_lease::Heartbeat {
                r#box: "01".into(),
                issued_at: now,
                users: vec![crate::router_lease::Assertion {
                    user_id: "u".into(),
                    owner_epoch: epoch,
                    sequence: 1,
                    not_after: now + 45_000,
                }],
            })
            .unwrap();
    }

    async fn router_lease_fence_log(chase: bool, twaps: &[Value], pending: usize) -> Value {
        tokio::task::LocalSet::new()
            .run_until(async {
                let registry = Arc::new(
                    Registry::new(
                        EngineThreads::start(1).unwrap(),
                        Duration::from_millis(1),
                        Duration::from_secs(60),
                    )
                    .with_router_lease(crate::router_lease::Config {
                        box_id: Some("01".into()),
                        enforce: true,
                        ..Default::default()
                    }),
                );
                grant_init_owner(&registry, 1);
                let (account, mut inputs) = held_account();
                testing::register(&registry, &account);
                let chases = if chase {
                    vec![safe_cex_chaser::ActiveChaser {
                        id: "synthetic-chase".into(),
                        symbol: "BTCUSDT".into(),
                        size: 1.,
                        side: safe_cex_engine::model::OrderSide::Buy,
                        max_attempts: 10.,
                        reduce_only: false,
                        attempts: 0,
                        is_stopped: false,
                        stop_reason: String::new(),
                        current_order_ids: Vec::new(),
                        origin: None,
                        twap_id: None,
                    }]
                } else {
                    Vec::new()
                };
                account.running.refresh(&chases, twaps, pending);
                let capture = crate::state::log_capture::capture();
                registry.park_expired_router_leases();
                assert!(
                    inputs.try_recv().is_err(),
                    "a live grant must not stop work"
                );
                tokio::time::advance(Duration::from_secs(46)).await;
                registry.park_expired_router_leases();
                registry.park_expired_router_leases();
                assert!(matches!(
                    inputs.try_recv().unwrap(),
                    crate::algos::AlgoInput::RouterFence { .. }
                ));
                assert!(inputs.try_recv().is_err(), "fencing remains exactly once");
                assert_eq!(registry.account_count(), 0);
                assert!(account.running.parked_by_lease());
                grant_init_owner(&registry, 2);
                assert!(
                    !account.running.io_allowed(),
                    "renewal cannot revive old work"
                );
                let lines: Vec<Value> = capture
                    .finish()
                    .into_iter()
                    .map(|line| serde_json::from_str::<Value>(&line).unwrap())
                    .filter(|line| {
                        line["msg"]
                            .as_str()
                            .is_some_and(|msg| msg.starts_with("router lease fenced"))
                    })
                    .collect();
                assert_eq!(lines.len(), 1);
                lines.into_iter().next().unwrap()
            })
            .await
    }

    #[tokio::test(start_paused = true)]
    async fn router_lease_fence_empty_account_is_info() {
        let line = router_lease_fence_log(false, &[], 0).await;
        assert_eq!(line["level"], "info");
        let msg = line["msg"].as_str().unwrap();
        assert!(msg.starts_with("router lease fenced; no running algos on this box "));
        for field in ["running_jobs=0", "paused_jobs=0", "pending_work=0"] {
            assert!(msg.contains(field), "{msg}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn router_lease_fence_chase_is_error_with_work_counts() {
        let line = router_lease_fence_log(true, &[], 0).await;
        assert_eq!(line["level"], "error");
        let msg = line["msg"].as_str().unwrap();
        assert!(msg.starts_with("router lease fenced; running algos stopped on this box "));
        assert!(msg.contains("running_jobs=1"));
    }

    #[tokio::test(start_paused = true)]
    async fn router_lease_fence_running_twap_is_error_with_work_counts() {
        let line = router_lease_fence_log(
            false,
            &[serde_json::json!({"id":"synthetic-twap","status":"running"})],
            0,
        )
        .await;
        assert_eq!(line["level"], "error");
        let msg = line["msg"].as_str().unwrap();
        assert!(msg.starts_with("router lease fenced; running algos stopped on this box "));
        assert!(msg.contains("running_jobs=1"));
    }

    #[tokio::test(start_paused = true)]
    async fn router_lease_fence_paused_twap_is_info_with_work_counts() {
        let line = router_lease_fence_log(
            false,
            &[serde_json::json!({"id":"synthetic-twap","status":"paused"})],
            0,
        )
        .await;
        assert_eq!(line["level"], "info");
        let msg = line["msg"].as_str().unwrap();
        assert!(msg.starts_with("router lease fenced; no running algos on this box "));
        assert!(msg.contains("running_jobs=0"));
        assert!(msg.contains("paused_jobs=1"));
    }

    #[tokio::test(start_paused = true)]
    async fn router_lease_fence_pending_exec_is_info_with_work_counts() {
        let line = router_lease_fence_log(false, &[], 1).await;
        assert_eq!(line["level"], "info");
        let msg = line["msg"].as_str().unwrap();
        assert!(msg.starts_with("router lease fenced; no running algos on this box "));
        assert!(msg.contains("running_jobs=0"));
        assert!(msg.contains("pending_work=1"));
    }

    #[tokio::test(start_paused = true)]
    async fn router_lease_fence_mixed_work_is_error_only_for_running_jobs() {
        let line = router_lease_fence_log(
            true,
            &[serde_json::json!({"id":"synthetic-twap","status":"paused"})],
            1,
        )
        .await;
        assert_eq!(line["level"], "error");
        let msg = line["msg"].as_str().unwrap();
        assert!(msg.starts_with("router lease fenced; running algos stopped on this box "));
        for field in ["running_jobs=1", "paused_jobs=1", "pending_work=1"] {
            assert!(msg.contains(field), "{msg}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn paced_private_init_drops_its_retired_router_generation() {
        use std::future::Future;
        let mut registry = Registry::new(
            EngineThreads::start(1).unwrap(),
            Duration::from_millis(1),
            Duration::from_secs(60),
        )
        .with_router_lease(crate::router_lease::Config {
            box_id: Some("01".into()),
            enforce: true,
            ..Default::default()
        });
        registry.pacer = crate::pacing::Pacer::new(1, Duration::ZERO);
        let registry = Arc::new(registry);
        grant_init_owner(&registry, 1);
        let old_permit = registry.router_leases.get("u").unwrap().permit();
        assert!(old_permit.allowed());
        registry.pacer.admit().await;
        // Hyro now has hosted endpoints; TxFlow retains the unhosted preparation control.
        let init = InitPayload {
            account_name: "acct".into(),
            exchange_name: "txflow".into(),
            ..Default::default()
        };
        let expected_control = prepare(&init, false, Some(SignerLink::new(8, Arc::new(|_| true))))
            .err()
            .unwrap();
        let stale = registry.obtain("u", &init, false, 7, None, Arc::new(|_| true));
        tokio::pin!(stale);
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(stale.as_mut().poll(cx).is_pending()))
                .await
        );
        tokio::time::advance(Duration::from_secs(46)).await;
        assert!(
            !old_permit.allowed(),
            "original authority is retired during pacing"
        );
        grant_init_owner(&registry, 2);
        assert!(registry.router_leases.get("u").unwrap().permit().allowed());
        assert!(
            !old_permit.allowed(),
            "fresh grant cannot revive original authority"
        );
        let error = stale.await.err().expect("stale init must be refused");
        assert!(
            error.contains("Router lease expired"),
            "stale init adopted fresh authority and reached preparation: {error}"
        );
        let fresh = registry
            .obtain("u", &init, false, 8, None, Arc::new(|_| true))
            .await;
        assert_eq!(
            fresh.err().unwrap(),
            expected_control,
            "fresh-owner control reaches ordinary preparation"
        );
        assert_eq!(registry.account_count(), 0);
        assert_eq!(
            registry.threads.accounts(),
            0,
            "no account/private transport was created"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn paced_init_drops_after_newer_same_name_settings() {
        use std::future::Future;
        let mut registry = Registry::new(
            EngineThreads::start(1).unwrap(),
            Duration::from_millis(1),
            Duration::from_secs(60),
        );
        registry.pacer = crate::pacing::Pacer::new(1, Duration::ZERO);
        let registry = Arc::new(registry);
        registry.pacer.admit().await;
        // Hyro now has hosted endpoints; TxFlow retains the unhosted preparation control.
        let old = InitPayload {
            account_name: "acct".into(),
            exchange_name: "txflow".into(),
            key: "synthetic-A".into(),
            ..Default::default()
        };
        let new = InitPayload {
            enable_spot_markets: Some(true),
            ..old.clone()
        };
        let stale = registry.obtain("u", &old, false, 7, None, Arc::new(|_| true));
        tokio::pin!(stale);
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(stale.as_mut().poll(cx).is_pending()))
                .await
        );
        let fresh = registry.obtain("u", &new, false, 8, None, Arc::new(|_| true));
        let (fresh, stale) = tokio::join!(fresh, stale);
        let expected = prepare(&new, false, Some(SignerLink::new(8, Arc::new(|_| true))))
            .err()
            .unwrap();
        assert_eq!(
            fresh.err().unwrap(),
            expected,
            "new settings reach ordinary preparation"
        );
        let error = stale.err().expect("superseded init must be refused");
        assert!(
            error.contains("superseded"),
            "older settings resumed after a newer init: {error}"
        );
        assert_eq!(registry.account_count(), 0);
        assert_eq!(registry.threads.accounts(), 0);
    }

    #[tokio::test]
    async fn completed_init_cannot_publish_under_a_fresh_router_generation() {
        use std::future::Future;
        tokio::task::LocalSet::new()
            .run_until(async {
                let registry = Arc::new(
                    Registry::new(
                        EngineThreads::start(1).unwrap(),
                        Duration::from_millis(1),
                        Duration::from_secs(60),
                    )
                    .with_router_lease(crate::router_lease::Config {
                        box_id: Some("01".into()),
                        enforce: true,
                        ..Default::default()
                    }),
                );
                grant_init_owner(&registry, 1);
                let mut old = registry
                    .begin_init("u", "acct", false, "synthetic-A", None)
                    .unwrap();
                let (old_account, _old_inbox) = held_account_with(
                    Some(SignerLink::new(7, Arc::new(|_| true))),
                    "synthetic-A".into(),
                );
                let (release, receive) = tokio::sync::oneshot::channel();
                let completion = async {
                    receive.await.unwrap();
                    old.publish(&registry.accounts, &old_account)
                };
                tokio::pin!(completion);
                assert!(
                    std::future::poll_fn(|cx| std::task::Poll::Ready(
                        completion.as_mut().poll(cx).is_pending()
                    ))
                    .await
                );
                grant_init_owner(&registry, 2);
                let (fresh, _fresh_inbox) = held_account_with(
                    Some(SignerLink::new(8, Arc::new(|_| true))),
                    "synthetic-B".into(),
                );
                register(&registry, &fresh);
                assert!(fresh.running.io_allowed(), "fresh B control is authorized");
                release.send(()).unwrap();
                let error = completion
                    .await
                    .err()
                    .expect("old completion must be dropped");
                assert!(error.contains("Router lease expired"));
                assert!(Arc::ptr_eq(
                    registry
                        .accounts
                        .lock()
                        .unwrap()
                        .get(&("u".into(), "acct".into()))
                        .unwrap(),
                    &fresh
                ));
                old_account.handle.dispose();
                fresh.handle.dispose();
            })
            .await;
    }

    #[tokio::test]
    async fn completed_init_cannot_overwrite_newer_settings_or_fence_a_published_control() {
        use std::future::Future;
        tokio::task::LocalSet::new()
            .run_until(async {
                let registry = registry();
                let mut old = registry
                    .begin_init("u", "acct", false, "synthetic-A", None)
                    .unwrap();
                let (old_account, _old_inbox) = held_account_with(
                    Some(SignerLink::new(7, Arc::new(|_| true))),
                    "synthetic-A".into(),
                );
                let (release, receive) = tokio::sync::oneshot::channel();
                let completion = async {
                    receive.await.unwrap();
                    old.publish(&registry.accounts, &old_account)
                };
                tokio::pin!(completion);
                assert!(
                    std::future::poll_fn(|cx| std::task::Poll::Ready(
                        completion.as_mut().poll(cx).is_pending()
                    ))
                    .await
                );
                let mut new = registry
                    .begin_init("u", "acct", false, "synthetic-B", None)
                    .unwrap();
                let (fresh, _fresh_inbox) = held_account_with(
                    Some(SignerLink::new(8, Arc::new(|_| true))),
                    "synthetic-B".into(),
                );
                assert!(new.publish(&registry.accounts, &fresh).unwrap().is_none());
                let next = registry
                    .begin_init("u", "acct", false, "synthetic-B", None)
                    .unwrap();
                assert!(
                    new.authority.check().is_ok(),
                    "publishing detaches B from pending-init cancellation before returning"
                );
                drop(next);
                release.send(()).unwrap();
                let error = completion
                    .await
                    .err()
                    .expect("old completion must be dropped");
                assert!(error.contains("superseded"));
                assert!(Arc::ptr_eq(
                    registry
                        .accounts
                        .lock()
                        .unwrap()
                        .get(&("u".into(), "acct".into()))
                        .unwrap(),
                    &fresh
                ));
                old_account.handle.dispose();
                fresh.handle.dispose();
            })
            .await;
    }

    #[tokio::test]
    async fn queued_private_init_drops_its_original_router_generation_before_engine_start() {
        use std::future::Future;
        let registry = Arc::new(
            Registry::new(
                EngineThreads::start(1).unwrap(),
                Duration::from_millis(1),
                Duration::from_secs(60),
            )
            .with_router_lease(crate::router_lease::Config {
                box_id: Some("01".into()),
                enforce: true,
                ..Default::default()
            }),
        );
        grant_init_owner(&registry, 1);
        let (release, blocker) = std::sync::mpsc::channel::<()>();
        let (entered, receive) = tokio::sync::oneshot::channel();
        assert!(registry.threads.place(move |_| {
            let _ = entered.send(());
            let _ = blocker.recv();
        }));
        receive.await.unwrap();
        let init = InitPayload {
            account_name: "acct".into(),
            exchange_name: "bybit".into(),
            key: "synthetic-A".into(),
            ..Default::default()
        };
        let stale = registry.obtain("u", &init, false, 7, None, Arc::new(|_| true));
        tokio::pin!(stale);
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                assert!(
                    std::future::poll_fn(|cx| std::task::Poll::Ready(
                        stale.as_mut().poll(cx).is_pending()
                    ))
                    .await
                );
                if registry.threads.accounts() == 2 {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("init really queues behind the held engine lane");
        grant_init_owner(&registry, 2);
        assert!(
            registry.router_leases.get("u").unwrap().permit().allowed(),
            "fresh B control is authorized"
        );
        release.send(()).unwrap();
        let error = tokio::time::timeout(Duration::from_secs(5), stale)
            .await
            .unwrap()
            .err()
            .unwrap();
        assert!(error.contains("Router lease expired"));
        assert_eq!(registry.account_count(), 0);
    }

    #[tokio::test]
    async fn review_3086_box_force_is_unquieted_during_cleanup() {
        use std::future::Future;
        let registry = registry();
        let (send, receive) = tokio::sync::oneshot::channel();
        assert!(registry.threads.place(move |placement| {
            assert!(send.send(placement).is_ok());
        }));
        let _held_actor_cleanup = receive.await.unwrap();
        registry.start_drain();
        assert!(
            registry.planned_move("u"),
            "ordinary box drain is a working control"
        );
        let force = registry.break_glass(Duration::from_secs(25));
        tokio::pin!(force);
        let pending =
            std::future::poll_fn(|cx| std::task::Poll::Ready(force.as_mut().poll(cx).is_pending()))
                .await;
        assert!(pending, "forced box cleanup is really in flight");
        assert!(registry.stopping.load(Ordering::Relaxed));
        assert_eq!(registry.drain_state(), Drain::Waiting);
        assert!(
            !registry.planned_move("u"),
            "break-glass cannot be quieted while forced actor cleanup is still pending"
        );
    }

    #[tokio::test]
    async fn box_force_intent_survives_cancelled_cleanup_until_explicit_undrain() {
        use std::future::Future;
        let registry = registry();
        let (send, receive) = tokio::sync::oneshot::channel();
        assert!(registry.threads.place(move |placement| {
            assert!(send.send(placement).is_ok());
        }));
        let held_actor_cleanup = receive.await.unwrap();
        {
            let force = registry.break_glass(Duration::from_secs(25));
            tokio::pin!(force);
            assert!(
                std::future::poll_fn(|cx| std::task::Poll::Ready(
                    force.as_mut().poll(cx).is_pending()
                ))
                .await
            );
        }
        registry.start_drain();
        assert!(
            !registry.planned_move("u"),
            "dropping force must not clear its intent"
        );
        drop(held_actor_cleanup);
        registry.undrain();
        registry.start_drain();
        assert!(registry.planned_move("u"));
    }

    #[test]
    fn a_forced_drain_never_becomes_a_quiet_move_even_after_cleanup() {
        let registry = registry();
        let status = registry.start_user_drain("u", crate::user_drain::DEFAULT_CAP_MS);
        let id = status["drainId"].as_str().unwrap();
        assert!(registry.planned_move("u"));
        assert!(registry.user_drains.begin_force("u", id).is_some());
        registry.user_drains.end_force("u", id);
        assert!(!registry.planned_move("u"));
        registry.start_drain();
        assert!(
            !registry.planned_move("u"),
            "a box drain cannot hide a forced user stop"
        );
        registry.start_user_drain("other", crate::user_drain::DEFAULT_CAP_MS);
        registry.drain.send_replace(Drain::Now);
        assert!(
            !registry.planned_move("other"),
            "break-glass box drain wins over a user latch"
        );
    }

    #[test]
    fn a_rebuild_onto_public_data_is_told_apart_from_new_settings() {
        assert_eq!(Disposal::rebuild(false, true), Disposal::PublicData);
        assert_eq!(Disposal::rebuild(false, false), Disposal::SettingsChanged);
        assert_eq!(Disposal::rebuild(true, true), Disposal::SettingsChanged);
        assert_eq!(Disposal::rebuild(true, false), Disposal::SettingsChanged);
        assert_eq!(Disposal::PublicData.as_str(), "public_data");
        assert_eq!(Disposal::SignerFailures.as_str(), "signer_failures");
    }

    pub(crate) use super::testing::register;
    use super::testing::{HeldLoad, NoIo, account_on, run_algos};
    use super::*;

    /// A venue that does nothing: the registry tests need only its handle.
    struct Idle;
    impl safe_cex_engine::Venue for Idle {
        type Pending = ();
        fn start(&mut self, _: &mut safe_cex_engine::Cx<'_, ()>) {}
        fn on_open(&mut self, _: &mut safe_cex_engine::Cx<'_, ()>, _: safe_cex_engine::SocketId) {}
        fn on_message(
            &mut self,
            _: &mut safe_cex_engine::Cx<'_, ()>,
            _: safe_cex_engine::SocketId,
            _: &str,
        ) {
        }
        fn on_close(
            &mut self,
            _: &mut safe_cex_engine::Cx<'_, ()>,
            _: safe_cex_engine::SocketId,
            _: u16,
        ) {
        }
        fn on_response(
            &mut self,
            _: &mut safe_cex_engine::Cx<'_, ()>,
            _: (),
            _: safe_cex_engine::Response<'_>,
        ) {
        }
        fn on_request_failed(&mut self, _: &mut safe_cex_engine::Cx<'_, ()>, _: (), _: &str) {}
        fn on_timer(&mut self, _: &mut safe_cex_engine::Cx<'_, ()>, _: safe_cex_engine::TimerId) {}
        fn on_command(&mut self, _: &mut safe_cex_engine::Cx<'_, ()>, _: safe_cex_engine::Command) {
        }
        fn book(&self, _: &str) -> Option<&safe_cex_engine::book::Book> {
            None
        }
        fn books(&self) -> Box<dyn Iterator<Item = (&str, &safe_cex_engine::book::Book)> + '_> {
            Box::new(std::iter::empty())
        }
    }

    /// A private account held by socket 7, and the inbox its algo host would read.
    fn held_account() -> (
        Arc<Account>,
        mpsc::UnboundedReceiver<crate::algos::AlgoInput>,
    ) {
        held_account_with(None, String::new())
    }

    /// `held_account` with a signer link and the fingerprint it was built from.
    pub(crate) fn held_account_with(
        link: Option<Arc<SignerLink>>,
        fingerprint: String,
    ) -> (
        Arc<Account>,
        mpsc::UnboundedReceiver<crate::algos::AlgoInput>,
    ) {
        held_account_on(Idle, link, fingerprint, Arc::default())
    }

    fn held_account_on<V: safe_cex_engine::Venue + 'static>(
        venue: V,
        link: Option<Arc<SignerLink>>,
        fingerprint: String,
        running: Arc<crate::algos::Running>,
    ) -> (
        Arc<Account>,
        mpsc::UnboundedReceiver<crate::algos::AlgoInput>,
    ) {
        let (account, inbox) =
            account_on(venue, ("u", "acct", "bitget"), link, fingerprint, running);
        account.hold(
            7,
            Live {
                outbox: Arc::new(|_| true),
                token: None,
            },
        );
        (account, inbox)
    }

    pub(crate) fn held_account_for_init(
        link: Option<Arc<SignerLink>>,
        init: &InitPayload,
    ) -> (
        Arc<Account>,
        mpsc::UnboundedReceiver<crate::algos::AlgoInput>,
    ) {
        let (mut account, inbox) = held_account_with(link, init.fingerprint());
        testing::bind_identity(&mut account, init);
        (account, inbox)
    }

    /// `held_account_with` plus its real algo host, emitting as `build` wires it.
    pub(crate) fn held_account_running_algos(
        link: Arc<SignerLink>,
        fingerprint: String,
        init: Option<&InitPayload>,
    ) -> Arc<Account> {
        let (mut account, inbox) = held_account_with(Some(link.clone()), fingerprint);
        if let Some(init) = init {
            testing::bind_identity(&mut account, init);
        }
        run_algos(account, link, inbox)
    }

    /// A private account whose startup is held until `HeldLoad` releases it, as a
    /// silent signer holds it, with one long open on BTCUSDT.
    pub(crate) fn held_load_account(
        link: Arc<SignerLink>,
        load_after_ms: Option<f64>,
    ) -> (Arc<Account>, Arc<std::sync::atomic::AtomicUsize>) {
        let placed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let venue = HeldLoad {
            placed: placed.clone(),
            load_after_ms,
            ticker: false,
        };
        let (account, inbox) =
            held_account_on(venue, Some(link.clone()), String::new(), Arc::default());
        (run_algos(account, link, inbox), placed)
    }

    /// `HeldLoad` whose venue states a finer minimum than its market's
    /// `limits.amount.min`, from its own state, as Binance's LOT_SIZE map does.
    struct FinerMinimum {
        inner: HeldLoad,
        step: f64,
    }

    impl safe_cex_engine::Venue for FinerMinimum {
        type Pending = ();
        fn start(&mut self, cx: &mut safe_cex_engine::Cx<'_, ()>) {
            self.inner.start(cx)
        }
        fn on_open(&mut self, cx: &mut safe_cex_engine::Cx<'_, ()>, s: safe_cex_engine::SocketId) {
            self.inner.on_open(cx, s)
        }
        fn on_message(
            &mut self,
            cx: &mut safe_cex_engine::Cx<'_, ()>,
            s: safe_cex_engine::SocketId,
            text: &str,
        ) {
            self.inner.on_message(cx, s, text)
        }
        fn on_close(
            &mut self,
            cx: &mut safe_cex_engine::Cx<'_, ()>,
            s: safe_cex_engine::SocketId,
            code: u16,
        ) {
            self.inner.on_close(cx, s, code)
        }
        fn on_response(
            &mut self,
            cx: &mut safe_cex_engine::Cx<'_, ()>,
            p: (),
            r: safe_cex_engine::Response<'_>,
        ) {
            self.inner.on_response(cx, p, r)
        }
        fn on_request_failed(&mut self, cx: &mut safe_cex_engine::Cx<'_, ()>, p: (), e: &str) {
            self.inner.on_request_failed(cx, p, e)
        }
        fn on_command(
            &mut self,
            cx: &mut safe_cex_engine::Cx<'_, ()>,
            c: safe_cex_engine::Command,
        ) {
            self.inner.on_command(cx, c)
        }
        fn on_timer(&mut self, cx: &mut safe_cex_engine::Cx<'_, ()>, t: safe_cex_engine::TimerId) {
            self.inner.on_timer(cx, t)
        }
        fn book(&self, symbol: &str) -> Option<&safe_cex_engine::book::Book> {
            self.inner.book(symbol)
        }
        fn books(&self) -> Box<dyn Iterator<Item = (&str, &safe_cex_engine::book::Book)> + '_> {
            self.inner.books()
        }
        fn order_minimum(
            &self,
            market: &safe_cex_engine::model::Market,
            _: safe_cex_engine::model::OrderType,
        ) -> safe_cex_engine::order_minimum::OrderMinimum {
            safe_cex_engine::order_minimum::OrderMinimum {
                step: self.step,
                amount: self.step,
                ..safe_cex_engine::order_minimum::OrderMinimum::of_market(market)
            }
        }
    }

    #[tokio::test]
    async fn the_hosted_twap_gate_reads_the_venues_own_minimum() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let link = SignerLink::new(7, Arc::new(|_| true));
                let placed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let venue = FinerMinimum {
                    inner: HeldLoad {
                        placed: placed.clone(),
                        load_after_ms: Some(0.),
                        ticker: false,
                    },
                    step: 0.0001,
                };
                let (account, inbox) =
                    held_account_on(venue, Some(link.clone()), String::new(), Arc::default());
                let account = run_algos(account, link, inbox);
                tokio::time::sleep(Duration::from_millis(50)).await;
                // 0.0005 slices: below the market's 0.001 step, above the venue's 0.0001.
                crate::accounts::testing::algo_op(
                    &account,
                    "twap:start",
                    &json!({
                        "accountName": account.name, "activeMarket": { "symbol": "BTCUSDT" },
                        "size": 0.001, "duration": 1, "ordersCount": 2, "side": "buy",
                        "chaserDelay": 1000, "reduceOnly": false, "randomnessPercentage": 0,
                        "useLimitOrders": false, "useChaserOrders": false,
                    })
                    .to_string(),
                );
                tokio::time::timeout(Duration::from_secs(2), async {
                    while placed.load(Ordering::SeqCst) == 0 {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("the TWAP started and placed its first slice");
            })
            .await;
    }

    /// An unloaded account's actor on its own thread, so a test can keep the engine
    /// busy without blocking the test's own tasks.
    pub(crate) fn idle_handle_on_own_thread() -> safe_cex_native::AccountHandle {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            tokio::task::LocalSet::new().block_on(&runtime, async move {
                let engine = safe_cex_engine::test_support::seeded_engine(Idle);
                let (handle, task) = safe_cex_native::spawn_account(
                    safe_cex_native::Host::new(engine, NoIo),
                    ServerConfig::default(),
                )
                .unwrap();
                tx.send(handle).unwrap();
                let _ = task.await;
            });
        });
        rx.recv().unwrap()
    }

    /// A loaded BTCUSDT account under `registry` running its algo host and
    /// counting its algos there, as `build` wires it. Placements never settle.
    pub(crate) fn held_account_counted(
        registry: &Registry,
        link: Arc<SignerLink>,
        fingerprint: String,
        init: Option<&InitPayload>,
    ) -> Arc<Account> {
        let running = Arc::new(crate::algos::Running::new(registry.algos_ended.clone()));
        let venue = HeldLoad {
            placed: Arc::default(),
            load_after_ms: Some(0.),
            ticker: true,
        };
        let (mut account, inbox) = held_account_on(venue, Some(link.clone()), fingerprint, running);
        if let Some(init) = init {
            testing::bind_identity(&mut account, init);
        }
        let account = run_algos(account, link, inbox);
        register(registry, &account);
        account
    }

    /// An account whose algo host kept one algo error no frame followed, counted in
    /// its own budget, and how it ends.
    async fn ends_with_an_unheard_error(
        end: impl FnOnce(crate::algos::StopNotice) -> crate::algos::AlgoInput,
    ) -> (usize, Option<crate::algos::Kept>) {
        let (running, budget) = crate::algos::Running::default().with_unheard_budget(64);
        let link = SignerLink::new(7, Arc::new(|_| true));
        let (account, inbox) =
            held_account_on(Idle, Some(link.clone()), String::new(), Arc::new(running));
        let account = run_algos(account, link, inbox);
        let settle = || tokio::time::sleep(Duration::from_millis(200));
        settle().await;
        let algos = account.algos.as_ref().unwrap();
        algos
            .send(crate::algos::AlgoInput::Op {
                op: "chaser:start".into(),
                data: "not a chase".into(),
                origin: "test".into(),
                twap_owner: account.twap_owner.snapshot(),
                action: None,
            })
            .unwrap();
        settle().await;
        let kept_before = budget.kept();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let tx = Mutex::new(Some(tx));
        algos
            .send(end(Box::new(move |kept| {
                if let Some(tx) = tx.lock().unwrap().take() {
                    let _ = tx.send(kept);
                }
            })))
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while budget.kept() > 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the account's kept outcomes are freed once its algo host ends");
        (kept_before, rx.await.ok())
    }

    #[tokio::test]
    async fn a_stopped_algo_host_never_serves_its_live_activity_as_running() {
        let dispose = || crate::algos::AlgoInput::Dispose {
            reason: "no browser".into(),
            stopped: None,
            server_stopped: None,
            signer_failed: false,
        };
        let fence = || crate::algos::AlgoInput::RouterFence {
            stopped: Box::new(|_| {}),
        };
        for (exit, stop) in [
            ("dispose", &dispose as &dyn Fn() -> crate::algos::AlgoInput),
            ("router fence", &fence),
        ] {
            tokio::task::LocalSet::new()
                .run_until(async {
                    let link = SignerLink::new(7, Arc::new(|_| true));
                    let (account, inbox) = held_account_on(
                        Idle,
                        Some(link.clone()),
                        String::new(),
                        Arc::new(crate::algos::Running::default()),
                    );
                    let account = run_algos(account, link, inbox);
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    let row = serde_json::json!({"jobId":"exec", "algoType":"exec", "symbol":"EXEC",
                        "status":"running", "target":1, "filled":0, "updatedAt":now_ms()});
                    let activities = || account.running.algo_snapshots.lock().unwrap();
                    activities().observe("algo:activity", &row.to_string());
                    assert_eq!(
                        activities().read("exec", "EXEC", "exec")["algo"]["status"],
                        "running"
                    );
                    account.algos.as_ref().unwrap().send(stop()).unwrap();
                    tokio::time::timeout(Duration::from_secs(5), async {
                        while activities().read("exec", "EXEC", "exec")["algo"]["status"]
                            == "running"
                        {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    })
                    .await
                    .unwrap_or_else(|_| panic!("the {exit} invalidates its live rows"));
                    // Late progress from a step still settling cannot make it live again.
                    activities().observe("algo:activity", &row.to_string());
                    let read = activities().read("exec", "EXEC", "exec");
                    assert_eq!(read["algo"]["status"], "unknown", "{exit}");
                    assert_eq!(read["algo"]["endsAt"], serde_json::Value::Null);
                    assert!(activities().active_execs().is_empty());
                })
                .await;
        }
    }

    #[tokio::test]
    async fn a_disposed_or_fenced_account_frees_its_unheard_outcomes() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let dispose = |stopped| crate::algos::AlgoInput::Dispose {
                    reason: "no browser".into(),
                    stopped,
                    server_stopped: None,
                    signer_failed: false,
                };
                // A live browser: nothing is kept past the dispose.
                let (kept, notice) = ends_with_an_unheard_error(|_| dispose(None)).await;
                assert_eq!((kept, notice), (1, None));
                // No browser: the error moves to the next init's notice.
                let (kept, notice) =
                    ends_with_an_unheard_error(|stopped| dispose(Some(stopped))).await;
                assert_eq!(kept, 1);
                assert_eq!(notice.expect("kept for the next init").notices.len(), 1);
                // A router fence keeps it as a dispose does. With no chase or TWAP to stop,
                // the fence adds no notice of its own.
                let (kept, notice) = ends_with_an_unheard_error(|stopped| {
                    crate::algos::AlgoInput::RouterFence { stopped }
                })
                .await;
                assert_eq!(kept, 1);
                let notices = notice.expect("the fence's kept outcomes").notices;
                assert_eq!(notices.len(), 1, "{notices:?}");
                assert!(!notices[0].text.starts_with("The server connection expired"));
                assert_eq!(notices[0].code, None);
            })
            .await;
    }

    /// Another live socket holding `account`, which then signs through it.
    pub(crate) fn hold_live(account: &Account, id: u64, outbox: Outbox) {
        account.hold(
            id,
            Live {
                outbox,
                token: None,
            },
        );
    }

    /// The socket `account` signs through.
    pub(crate) fn signing(account: &Account) -> Option<u64> {
        account.holders.lock().unwrap().signing
    }

    #[tokio::test]
    async fn a_drain_stops_every_account_keeps_its_holders_and_refuses_new_ones() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let registry = Arc::new(Registry::new(
                    EngineThreads::start(1).unwrap(),
                    Duration::from_millis(1),
                    Duration::from_secs(60),
                ));
                let (account, mut inbox) = held_account();
                registry
                    .accounts
                    .lock()
                    .unwrap()
                    .insert(("u".into(), "acct".into()), account.clone());
                assert!(registry.drain(Duration::from_millis(100)).await);
                assert!(matches!(
                    inbox.try_recv(),
                    Ok(crate::algos::AlgoInput::Dispose { .. })
                ));
                assert_eq!(account.holders.lock().unwrap().by_id.len(), 1);
                let refused = registry
                    .obtain("u", &init_frame(""), true, 2, None, Arc::new(|_| true))
                    .await;
                assert!(refused.is_err_and(|error| error.contains("restarting")));
            })
            .await;
    }

    #[tokio::test]
    async fn a_failing_signer_tells_live_sockets_what_stopped_with_the_account() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let registry = registry();
                let (account, mut algos) = held_account();
                let sent: Arc<Mutex<Vec<String>>> = Arc::default();
                let seen = sent.clone();
                hold_live(
                    &account,
                    8,
                    Arc::new(move |text| {
                        seen.lock().unwrap().push(text);
                        true
                    }),
                );
                registry.signer_failed(&account);
                let frames = sent.lock().unwrap().clone();
                assert!(
                    frames.iter().any(|frame| frame.contains("restarting")
                        && frame.contains("Nuke")
                        && frame.contains("forceToast")),
                    "says what stopped, even to a hidden tab: {frames:?}"
                );
                let Ok(crate::algos::AlgoInput::Dispose { stopped, .. }) = algos.try_recv() else {
                    panic!("the algo host is told to stop");
                };
                // The holders are gone by the time the host reports what it stopped.
                stopped.expect("the live socket stays reachable")(
                    "Chase on BTCUSDT stopped".into(),
                );
                assert!(
                    sent.lock()
                        .unwrap()
                        .last()
                        .is_some_and(|frame| frame.contains("Chase on BTCUSDT stopped")
                            && frame.contains("forceToast"))
                );
            })
            .await;
    }

    /// The page starts a chase on what its frames show; the algo host's store may
    /// not have caught up with that frame yet, and the chase must not fail on it.
    #[tokio::test(start_paused = true)]
    async fn a_chase_started_before_the_algo_host_read_the_loaded_market_runs() {
        tokio::task::LocalSet::new()
            .run_until(async {
                for _ in 0..16 {
                    let link = SignerLink::new(7, Arc::new(|_| true));
                    let running = Arc::new(crate::algos::Running::default());
                    let venue = HeldLoad {
                        placed: Arc::default(),
                        load_after_ms: Some(0.),
                        ticker: true,
                    };
                    let (account, inbox) =
                        held_account_on(venue, Some(link.clone()), String::new(), running.clone());
                    // The engine loads; the op is queued before the algo host has read a frame.
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    super::testing::algo_op(
                        &account,
                        "chaser:start",
                        r#"{"symbol":"BTCUSDT","size":0.01,"side":"buy","maxAttempts":1000,"reduceOnly":false,"delay":500,"origin":"web"}"#,
                    );
                    let _account = run_algos(account, link, inbox);
                    tokio::time::sleep(Duration::from_millis(600)).await;
                    assert_eq!(running.counts(), (1, 0), "the chase runs");
                }
            })
            .await;
    }

    /// AGT-119: a box stop (drain, SIGTERM, a forced user drain) reports each chase
    /// it cut short once, before the host settles, and the chase's own end adds none.
    #[tokio::test(start_paused = true)]
    async fn a_box_stop_reports_the_running_chase_its_algo_host_stops() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let link = SignerLink::new(7, Arc::new(|_| true));
                let running = Arc::new(crate::algos::Running::default());
                let venue = HeldLoad {
                    placed: Arc::default(),
                    load_after_ms: Some(0.),
                    ticker: true,
                };
                let (account, inbox) =
                    held_account_on(venue, Some(link.clone()), String::new(), running.clone());
                let notifier = crate::event_link::Outbox::new("exchange-01");
                let notify = crate::algo_notify::AlgoNotify::new(
                    notifier.clone(),
                    account.notify_scope(),
                    Arc::new(|| true),
                    account.held.clone(),
                );
                let account = testing::run_algos_notifying(account, link, inbox, Some(notify));
                tokio::time::sleep(Duration::from_millis(200)).await;
                testing::algo_op(
                    &account,
                    "chaser:start",
                    r#"{"symbol":"BTCUSDT","size":0.01,"side":"buy","maxAttempts":1000,"reduceOnly":false,"delay":500,"origin":"web"}"#,
                );
                tokio::time::sleep(Duration::from_millis(600)).await;
                assert_eq!(running.counts(), (1, 0), "the chase runs");
                let (queued, done) = tokio::sync::oneshot::channel();
                assert!(
                    account
                        .algos
                        .as_ref()
                        .unwrap()
                        .send(crate::algos::AlgoInput::Dispose {
                            reason: "the server is restarting".into(),
                            stopped: None,
                            server_stopped: Some(queued),
                            signer_failed: false,
                        })
                        .is_ok()
                );
                done.await.expect("the host says once its stops are queued");
                let stops = || -> Vec<Value> {
                    notifier
                        .queued()
                        .iter()
                        .map(|notification| serde_json::to_value(notification).unwrap())
                        .filter(|notification| notification["kind"] == "algo.stopped")
                        .collect()
                };
                let first = stops();
                assert_eq!(first.len(), 1, "{first:?}");
                assert_eq!(
                    first[0]["t0"],
                    json!({"algo":"chase","cause":"serverRestart","symbol":"BTCUSDT","side":"buy"})
                );
                tokio::time::sleep(Duration::from_secs(30)).await;
                assert_eq!(running.counts(), (0, 0), "the host settled");
                assert_eq!(stops(), first, "the settled chase's own end is not reported");
            })
            .await;
    }

    /// §7: a fence's end lists the jobs the algo host found before it paused
    /// or disposed anything, after the start that listed them.
    #[tokio::test(start_paused = true)]
    async fn a_fence_ends_the_epoch_listing_the_chase_it_found_before_acting() {
        assert_stop_ends_the_epoch(
            crate::algos::AlgoInput::RouterFence {
                stopped: Box::new(|_| {}),
            },
            tealstreet_events::v1::EpochEnd::Fence,
        )
        .await;
    }

    /// TEAL-571: a builder-fee rebuild leaves orders resting, but its epoch still ends.
    #[tokio::test(start_paused = true)]
    async fn a_builder_fee_stop_ends_the_epoch_listing_the_chase_it_stopped() {
        assert_stop_ends_the_epoch(
            crate::algos::AlgoInput::DisposeKeepingOrders {
                reason: "builder fee policy changed".to_owned(),
                stopped: None,
            },
            tealstreet_events::v1::EpochEnd::Stop,
        )
        .await;
    }

    async fn assert_stop_ends_the_epoch(
        stop: crate::algos::AlgoInput,
        expected: tealstreet_events::v1::EpochEnd,
    ) {
        tokio::task::LocalSet::new()
            .run_until(async {
                let link = SignerLink::new(7, Arc::new(|_| true));
                let running = Arc::new(crate::algos::Running::default());
                let venue = HeldLoad {
                    placed: Arc::default(),
                    load_after_ms: Some(0.),
                    ticker: true,
                };
                let (account, inbox) =
                    held_account_on(venue, Some(link.clone()), String::new(), running.clone());
                let outbox = crate::event_link::Outbox::new("exchange-01");
                let scope = account.notify_scope();
                let who: Arc<dyn std::any::Any + Send + Sync> = Arc::new(());
                let epochs: crate::algo_notify::Epochs = {
                    let (outbox, scope) = (outbox.clone(), scope.clone());
                    Arc::new(move |start| {
                        let account = tealstreet_events::v1::AccountRef {
                            digest: scope.account_digest.clone(),
                            venue: scope.venue.clone(),
                        };
                        match start {
                            Some(jobs) => {
                                outbox.resident(&scope.user, account, &who, 2, Some(1), || jobs)
                            }
                            None => outbox.lookup(&scope.user, &account.digest, &who, 2),
                        }
                    })
                };
                let notify = crate::algo_notify::AlgoNotify::new(
                    outbox.clone(),
                    scope,
                    Arc::new(|| true),
                    account.held.clone(),
                )
                .with_epochs(epochs);
                let account = testing::run_algos_notifying(account, link, inbox, Some(notify));
                tokio::time::sleep(Duration::from_millis(200)).await;
                testing::algo_op(
                    &account,
                    "chaser:start",
                    r#"{"symbol":"BTCUSDT","size":0.01,"side":"buy","maxAttempts":1000,"reduceOnly":false,"delay":500,"origin":"web"}"#,
                );
                tokio::time::sleep(Duration::from_millis(600)).await;
                assert_eq!(running.counts(), (1, 0), "the chase runs");
                assert!(
                    account
                        .algos
                        .as_ref()
                        .unwrap()
                        .send(stop)
                        .is_ok()
                );
                tokio::time::sleep(Duration::from_secs(1)).await;
                let frames = outbox.pending_epochs();
                let end = frames.last().expect("an end");
                assert_eq!(end.end, Some(expected));
                assert_eq!(end.clean, Some(expected != tealstreet_events::v1::EpochEnd::Fence));
                assert_eq!(end.jobs.len(), 1, "{frames:?}");
                assert_eq!(end.jobs[0].symbol.as_deref(), Some("BTCUSDT"));
                assert!(
                    frames.iter().any(|frame| frame.end.is_none() && frame.job_count == 1),
                    "the running chase was listed before the stop: {frames:?}"
                );
            })
            .await;
    }

    pub(crate) fn registry() -> Arc<Registry> {
        let mut registry = Registry::new(
            EngineThreads::start(1).unwrap(),
            Duration::from_millis(1),
            Duration::from_secs(60),
        );
        testing::set_join_admission(&mut registry, false);
        Arc::new(registry)
    }

    #[tokio::test]
    async fn token_expiry_is_rechecked_after_init_pacing_before_preparation() {
        use std::future::Future;
        let mut registry = Registry::new(
            EngineThreads::start(1).unwrap(),
            Duration::from_millis(1),
            Duration::from_secs(60),
        );
        registry.pacer = crate::pacing::Pacer::new(1, Duration::ZERO);
        let registry = Arc::new(registry);
        registry.pacer.admit().await;
        // This venue's ordinary preparation refuses locally, with no venue IO.
        // Hyro now has hosted endpoints; TxFlow retains the unhosted preparation control.
        let init = InitPayload {
            account_name: "acct".into(),
            exchange_name: "txflow".into(),
            key: "synthetic".into(),
            ..Default::default()
        };
        let token = Some(("synthetic".into(), now_ms() + 50));
        let work = registry.obtain("alice", &init, false, 9, token, Arc::new(|_| true));
        tokio::pin!(work);
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(work.as_mut().poll(cx).is_pending()))
                .await
        );
        let error = work.await.err().expect("expired init refuses");
        assert!(error.contains("Tealstreet proxy token expired"), "{error}");
        assert_eq!(registry.account_count(), 0);
    }

    #[tokio::test]
    async fn summary_counts_account_and_socket_users_once_without_creating_lease_records() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let registry = registry();
                let link = SignerLink::new(0, Arc::new(|_| false));
                let (first, _inbox) = account_on(
                    Idle,
                    ("parked-private", "first", "bitget"),
                    Some(link.clone()),
                    String::new(),
                    Arc::default(),
                );
                let (second, _inbox) = account_on(
                    Idle,
                    ("parked-private", "second", "bitget"),
                    Some(link),
                    String::new(),
                    Arc::default(),
                );
                let (public, _inbox) = account_on(
                    Idle,
                    ("", PUBLIC_ACCOUNT, PUBLIC_EXCHANGE),
                    None,
                    String::new(),
                    Arc::default(),
                );
                for account in [&first, &second, &public] {
                    registry.accounts.lock().unwrap().insert(
                        (account.user.clone(), account.name.clone()),
                        (*account).clone(),
                    );
                }
                let socket = registry.user_drains.socket("socket-only");
                let duplicate = registry.user_drains.socket("parked-private");
                registry.user_drains.start("latch-only", 1000);
                let counts = registry.router_lease_counts();
                assert_eq!(counts.live_users_without_lease, 2);
                assert_eq!(counts.tracked_users, 0);
                registry.router_leases.get("socket-only").unwrap();
                let counts = registry.router_lease_counts();
                assert_eq!(counts.live_users_without_lease, 1);
                assert_eq!(counts.tracked_users, 1);
                assert_eq!(counts.would_fence_users, 1);
                assert_eq!(counts.live_would_fence_users, 1);
                drop(socket);
                drop(duplicate);
                let counts = registry.router_lease_counts();
                assert_eq!(counts.would_fence_users, 1);
                assert_eq!(
                    counts.live_would_fence_users, 0,
                    "a user whose socket closed keeps its record but is not live"
                );
                assert_eq!(
                    registry.router_lease_counts().live_users_without_lease,
                    1,
                    "parked account remains live without any socket"
                );
                registry
                    .accounts
                    .lock()
                    .unwrap()
                    .remove(&(first.user.clone(), first.name.clone()));
                assert_eq!(
                    registry.router_lease_counts().live_users_without_lease,
                    1,
                    "second private account keeps the same user live"
                );
                registry
                    .accounts
                    .lock()
                    .unwrap()
                    .remove(&(second.user.clone(), second.name.clone()));
                assert_eq!(
                    registry.router_lease_counts().live_users_without_lease,
                    0,
                    "public account and operator latch do not count as hosted activity"
                );
            })
            .await;
    }
    /// The builder-fee claim publication takes, then the retired host's report.
    fn retire_for_fee(registry: &Registry, account: &Arc<Account>, kept: &str) {
        let _accounts = registry.accounts.lock().unwrap();
        claim_fee_stop_for_parked(&registry.parked, &registry.notices, account, None);
        drop(_accounts);
        (registry.keep_fee_stop_for_parked(account, None))(kept.into());
    }

    fn summaries(kept: Vec<crate::algos::Kept>) -> Vec<String> {
        kept.iter().map(crate::algos::Kept::summary).collect()
    }

    fn texts(rx: &mut crate::out::Receiver) -> Vec<String> {
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    #[tokio::test]
    async fn builder_fee_stop_replays_to_each_parked_holder() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let registry = registry();
                let (account, _algos) = held_account();
                account.hold(
                    8,
                    Live {
                        outbox: Arc::new(|_| true),
                        token: None,
                    },
                );
                registry.park("phone".into(), "u", vec![(account.clone(), 7)]);
                registry.park("laptop".into(), "u", vec![(account.clone(), 8)]);
                let _accounts = registry.accounts.lock().unwrap();
                claim_fee_stop_for_parked(&registry.parked, &registry.notices, &account, None);
                drop(_accounts);

                let (live, mut output) = mpsc::unbounded_channel();
                let live = Box::new(move |kept| {
                    let _ = live.send(kept);
                });
                let notify = registry.keep_fee_stop_for_parked(&account, Some(live));
                notify("stopped".into());
                assert_eq!(output.try_recv().unwrap().summary(), "stopped");
                assert!(
                    registry
                        .take_notice("u", "acct", &account.fingerprint, None)
                        .is_none()
                );
                for resume in ["phone", "laptop"] {
                    assert_eq!(
                        registry
                            .take_notice("u", "acct", &account.fingerprint, Some(resume))
                            .unwrap()
                            .summary(),
                        "stopped"
                    );
                    assert!(
                        registry
                            .take_notice("u", "acct", &account.fingerprint, Some(resume))
                            .is_none()
                    );
                }
            })
            .await;
    }

    #[tokio::test]
    async fn successive_fee_retirements_keep_each_recipients_own_unseen_stops() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let registry = registry();
                let (first, _algos) = held_account();
                first.hold(
                    8,
                    Live {
                        outbox: Arc::new(|_| true),
                        token: None,
                    },
                );
                registry.park("phone".into(), "u", vec![(first.clone(), 7)]);
                registry.park("laptop".into(), "u", vec![(first.clone(), 8)]);
                retire_for_fee(&registry, &first, "first");

                // The phone hears the first stop, then parks on the successor.
                let (out, mut rx, _) = crate::out::Out::channel(8);
                assert_eq!(
                    summaries(registry.deliver_notices(
                        &first,
                        Some("phone"),
                        "phone-2",
                        &out,
                        "acct"
                    )),
                    ["first"]
                );
                assert_eq!(texts(&mut rx).len(), 1);
                let (second, _algos) = held_account();
                assert_eq!(second.fingerprint, first.fingerprint);
                registry.park("phone-2".into(), "u", vec![(second.clone(), 9)]);
                retire_for_fee(&registry, &second, "second");

                // The same fingerprint did not overwrite the laptop's first claim,
                // and the phone is not told the first stop again.
                assert_eq!(
                    registry
                        .take_notice("u", "acct", &first.fingerprint, Some("phone-2"))
                        .map(|kept| kept.summary())
                        .as_deref(),
                    Some("second")
                );
                assert_eq!(
                    registry
                        .take_notice("u", "acct", &first.fingerprint, Some("laptop"))
                        .map(|kept| kept.summary())
                        .as_deref(),
                    Some("first")
                );
                for owner in ["phone", "phone-2", "laptop"] {
                    assert_eq!(
                        registry.take_notice("u", "acct", &first.fingerprint, Some(owner)),
                        None,
                        "{owner} once"
                    );
                }
            })
            .await;
    }

    #[tokio::test]
    async fn a_session_back_before_the_report_receives_it_live_once() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let registry = registry();
                let (account, _algos) = held_account();
                registry.park("phone".into(), "u", vec![(account.clone(), 7)]);
                let _accounts = registry.accounts.lock().unwrap();
                claim_fee_stop_for_parked(&registry.parked, &registry.notices, &account, None);
                drop(_accounts);
                // Its park ends before the retired host reports; the claim does not.
                registry.parked.lock().unwrap().clear();

                let (out, mut rx, _) = crate::out::Out::channel(8);
                let live = out.account("acct");
                assert!(
                    registry
                        .deliver_notices(&account, Some("phone"), "phone-2", &live, "acct")
                        .is_empty()
                );
                (registry.keep_fee_stop_for_parked(&account, None))("stopped".into());
                let sent = texts(&mut rx);
                assert_eq!(sent.len(), 1);
                assert!(sent[0].contains("stopped"));
                for (from, own) in [(Some("phone"), "phone-3"), (Some("phone-2"), "phone-3")] {
                    assert!(
                        registry
                            .deliver_notices(&account, from, own, &live, "acct")
                            .is_empty()
                    );
                }
                assert!(texts(&mut rx).is_empty());
            })
            .await;
    }

    #[tokio::test]
    async fn a_refused_output_keeps_the_claim_for_the_sessions_next_resume() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let registry = registry();
                let (account, _algos) = held_account();
                registry.park("phone".into(), "u", vec![(account.clone(), 7)]);
                let _accounts = registry.accounts.lock().unwrap();
                claim_fee_stop_for_parked(&registry.parked, &registry.notices, &account, None);
                drop(_accounts);

                // Waiting, then its account output retires before the report.
                let (out, mut rx, _) = crate::out::Out::channel(8);
                let retiring = out.account("acct");
                assert!(
                    registry
                        .deliver_notices(&account, Some("phone"), "phone-2", &retiring, "acct")
                        .is_empty()
                );
                out.retire_account("acct");
                (registry.keep_fee_stop_for_parked(&account, None))("stopped".into());
                assert!(texts(&mut rx).is_empty());

                // A ready stop refused at take time also stays owed.
                assert!(
                    registry
                        .deliver_notices(&account, Some("phone-2"), "phone-3", &retiring, "acct")
                        .is_empty()
                );

                let (next, mut next_rx, _) = crate::out::Out::channel(8);
                assert_eq!(
                    summaries(registry.deliver_notices(
                        &account,
                        Some("phone-3"),
                        "phone-4",
                        &next.account("acct"),
                        "acct"
                    )),
                    ["stopped"]
                );
                assert_eq!(texts(&mut next_rx).len(), 1);
                assert_eq!(
                    registry.take_notice("u", "acct", &account.fingerprint, Some("phone-4")),
                    None
                );
            })
            .await;
    }

    #[tokio::test]
    async fn a_fee_claim_reaches_its_owner_on_a_differently_fingerprinted_successor() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let registry = registry();
                let (delegated, _algos) = held_account_with(None, "delegated-build".into());
                registry.park("phone".into(), "u", vec![(delegated.clone(), 7)]);
                retire_for_fee(&registry, &delegated, "stopped");
                let (cosigned, _algos) = held_account_with(None, "cosigned-build".into());
                assert_eq!(cosigned.registry_name(), delegated.registry_name());
                let (out, mut rx, _) = crate::out::Out::channel(8);
                assert_eq!(
                    summaries(registry.deliver_notices(
                        &cosigned,
                        Some("phone"),
                        "phone-2",
                        &out.account("acct"),
                        "acct"
                    )),
                    ["stopped"]
                );
                assert_eq!(texts(&mut rx).len(), 1);
            })
            .await;
    }

    #[tokio::test]
    async fn the_joining_session_is_told_live_and_the_park_it_resumed_owes_nothing() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let registry = registry();
                let (account, _algos) = held_account();
                account.hold(
                    8,
                    Live {
                        outbox: Arc::new(|_| true),
                        token: None,
                    },
                );
                registry.park("phone".into(), "u", vec![(account.clone(), 7)]);
                registry.park("laptop".into(), "u", vec![(account.clone(), 8)]);
                // The phone's session, resumed from its park on any socket, rebuilds.
                let _accounts = registry.accounts.lock().unwrap();
                claim_fee_stop_for_parked(
                    &registry.parked,
                    &registry.notices,
                    &account,
                    Some("phone"),
                );
                drop(_accounts);
                (registry.keep_fee_stop_for_parked(&account, None))("stopped".into());
                assert_eq!(
                    registry.take_notice("u", "acct", &account.fingerprint, Some("phone")),
                    None
                );
                assert_eq!(
                    registry
                        .take_notice("u", "acct", &account.fingerprint, Some("laptop"))
                        .map(|kept| kept.summary())
                        .as_deref(),
                    Some("stopped")
                );
            })
            .await;
    }

    #[tokio::test]
    async fn a_holder_parking_before_the_report_is_owed_the_stop_and_after_it_is_not() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let registry = registry();
                for (resume, park_first, owed) in [("laptop", true, true), ("tablet", false, false)]
                {
                    let (account, _algos) = held_account();
                    account.hold(
                        8,
                        Live {
                            outbox: Arc::new(|_| true),
                            token: None,
                        },
                    );
                    // Live at the claim, so in no parked snapshot.
                    let _accounts = registry.accounts.lock().unwrap();
                    claim_fee_stop_for_parked(&registry.parked, &registry.notices, &account, None);
                    drop(_accounts);
                    let report = registry.keep_fee_stop_for_parked(&account, None);
                    if park_first {
                        registry.park(resume.into(), "u", vec![(account.clone(), 8)]);
                        report("stopped".into());
                    } else {
                        report("stopped".into());
                        registry.park(resume.into(), "u", vec![(account.clone(), 8)]);
                    }
                    assert_eq!(
                        registry
                            .take_notice("u", "acct", &account.fingerprint, Some(resume))
                            .is_some(),
                        owed,
                        "{resume}"
                    );
                }
            })
            .await;
    }

    #[tokio::test]
    async fn a_joiner_closing_before_its_fee_report_is_owed_the_stop_once() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let registry = registry();
                for (resume, close_first, resumable, owed) in [
                    ("closed-early", true, true, true),
                    ("closed-late", false, true, false),
                    ("not-resumable", true, false, false),
                ] {
                    let (account, _algos) = held_account();
                    // The joining socket 9 is told through its own output, so no park claims.
                    let _accounts = registry.accounts.lock().unwrap();
                    claim_fee_stop_for_parked(&registry.parked, &registry.notices, &account, None);
                    note_fee_stop_joiner(&registry.fee_stop_joiners, 9, &account);
                    drop(_accounts);
                    let report = registry.keep_fee_stop_for_parked(&account, None);
                    let close = || {
                        registry.owe_closing_joiner_fee_stops(9, "u", resumable.then_some(resume))
                    };
                    if close_first {
                        close();
                        report("stopped".into());
                    } else {
                        report("stopped".into());
                        close();
                    }
                    assert_eq!(
                        registry
                            .take_notice("u", "acct", &account.fingerprint, Some(resume))
                            .is_some(),
                        owed,
                        "{resume}"
                    );
                    assert!(
                        registry
                            .take_notice("u", "acct", &account.fingerprint, Some(resume))
                            .is_none(),
                        "{resume} is told once"
                    );
                    assert!(registry.fee_stop_joiners.lock().unwrap().is_empty());
                }
            })
            .await;
    }

    #[tokio::test]
    async fn a_fee_stop_tells_each_socket_once_however_many_labels_it_holds() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (account, _algos) = held_account();
                let (registrations, sockets) = (
                    account.live_outboxes().len(),
                    account.live_socket_outboxes(0).len(),
                );
                let live = || Live {
                    outbox: Arc::new(|_| true),
                    token: None,
                };
                for label in ["acct", "acct-copy"] {
                    assert_eq!(
                        account.hold_requested(8, live(), label, None),
                        HoldOutcome::Held
                    );
                }
                account.hold(9, live());
                assert_eq!(account.live_outboxes().len(), registrations + 3);
                assert_eq!(account.live_socket_outboxes(0).len(), sockets + 2);
                assert_eq!(
                    account.live_socket_outboxes(8).len(),
                    sockets + 1,
                    "the joiner is told apart"
                );
            })
            .await;
    }

    #[tokio::test]
    async fn an_empty_fee_stop_report_owes_nothing() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let registry = registry();
                let (account, _algos) = held_account();
                registry.park("phone".into(), "u", vec![(account.clone(), 7)]);
                let _accounts = registry.accounts.lock().unwrap();
                claim_fee_stop_for_parked(&registry.parked, &registry.notices, &account, None);
                drop(_accounts);
                (registry.keep_fee_stop_for_parked(&account, None))(Default::default());
                assert!(registry.notices.lock().unwrap().records.is_empty());
            })
            .await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_stop_notice_reaches_its_owner_past_another_session_and_expires_after_a_day() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let registry = registry();
                let (account, _algos) = held_account();
                (registry.keep_notice(&account, "owner"))("stopped".into());
                assert_eq!(
                    registry.take_notice("other", "acct", &account.fingerprint, Some("owner")),
                    None,
                    "never another user's"
                );
                assert_eq!(
                    registry
                        .take_notice("u", "acct", &account.fingerprint, None)
                        .map(|kept| kept.summary())
                        .as_deref(),
                    Some("stopped"),
                    "a second device, or a reopened tab, is told"
                );
                assert_eq!(
                    registry.take_notice("u", "acct", &account.fingerprint, Some("elsewhere")),
                    None,
                    "and a page load after it is not told again"
                );
                assert_eq!(
                    registry
                        .take_notice("u", "acct", &account.fingerprint, Some("owner"))
                        .map(|kept| kept.summary())
                        .as_deref(),
                    Some("stopped"),
                    "the device that owned the chase still is"
                );
                assert_eq!(
                    registry.take_notice("u", "acct", &account.fingerprint, Some("owner")),
                    None,
                    "once"
                );
                (registry.keep_notice(&account, "owner"))("first".into());
                (registry.keep_notice(&account, "owner"))("second".into());
                assert_eq!(
                    registry
                        .take_notice("u", "acct", &account.fingerprint, Some("owner"))
                        .map(|kept| kept.summary())
                        .as_deref(),
                    Some("second"),
                    "one per account"
                );
                (registry.keep_notice(&account, "owner"))("stale".into());
                tokio::time::sleep(NOTICE_TTL).await;
                assert_eq!(
                    registry.take_notice("u", "acct", &account.fingerprint, Some("owner")),
                    None,
                    "dropped after 24h"
                );
            })
            .await;
    }

    #[test]
    fn public_chat_handle_labels_keep_the_tag_and_do_not_cross_users() {
        let registry = Registry::new(
            EngineThreads::start(1).unwrap(),
            Duration::from_millis(1),
            Duration::from_secs(60),
        );
        let user = "auth0|opaque-user";
        let handle = crate::auth::ChatHandle::parse("Trader-063249").unwrap();
        registry.user_connected(user, Some(&handle));
        assert_eq!(
            registry.account_log_label(user, "existing-account", "bingx"),
            format!(
                "{} chat=Trader-063249 existing-account bingx",
                user_tag(user)
            )
        );
        assert_eq!(
            registry.account_log_label("other-user", "existing-account", "bingx"),
            format!("{} existing-account bingx", user_tag("other-user"))
        );
        let disposed = std::time::Instant::now();
        let line = registry
            .did_not_return(user, disposed, disposed + RETURN_WAIT)
            .unwrap();
        assert_eq!(
            line,
            format!(
                "hosted user did not return: {} chat=Trader-063249 after 5 min",
                user_tag(user)
            )
        );
        assert!(!line.contains(user) && !line.contains("existing-account"));
        registry.user_connected(user, None);
        assert_eq!(
            registry.account_log_label(user, "existing-account", "bingx"),
            format!("{} existing-account bingx", user_tag(user))
        );
    }

    #[test]
    fn a_user_who_does_not_return_is_logged_by_tag_once_an_hour() {
        let registry = Registry::new(
            EngineThreads::start(1).unwrap(),
            Duration::from_millis(1),
            Duration::from_secs(60),
        );
        let user = "auth0|5f1d00c0ffee";
        let disposed = std::time::Instant::now();
        let five = disposed + Duration::from_secs(5 * 60);
        let line = registry.did_not_return(user, disposed, five).unwrap();
        assert_eq!(
            line,
            format!("hosted user did not return: {} after 5 min", user_tag(user))
        );
        assert!(
            !line.contains("auth0") && user_tag(user).len() == 12,
            "{line}"
        );
        assert_eq!(
            registry.did_not_return(user, disposed, five + Duration::from_secs(60)),
            None
        );
        let later = five + Duration::from_secs(60 * 60);
        assert!(
            registry.did_not_return(user, disposed, later).is_some(),
            "again after an hour"
        );
        // One who came back is not logged.
        let back = "auth0|returning";
        let gone = std::time::Instant::now();
        std::thread::sleep(Duration::from_millis(2));
        registry.user_connected(back, None);
        assert_eq!(
            registry.did_not_return(back, gone, gone + Duration::from_secs(300)),
            None
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_parked_account_keeps_its_algos_then_stops_them_for_no_browser() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let registry = registry();
                let (account, mut algos) = held_account();
                registry.park("r1".into(), "u", vec![(account.clone(), 7)]);
                tokio::time::sleep(Duration::from_secs(59)).await;
                assert!(
                    algos.try_recv().is_err(),
                    "chases and TWAPs run on through the window"
                );
                assert_eq!(account.handle.disposal_cause(), None);
                tokio::time::sleep(Duration::from_secs(2)).await;
                assert_eq!(
                    account.handle.disposal_cause(),
                    Some(DisposalCause::ResumeExpired)
                );
                match algos.try_recv() {
                    Ok(crate::algos::AlgoInput::Dispose {
                        reason, stopped, ..
                    }) => {
                        assert!(stopped.is_some(), "expiry keeps a notice for the next init");
                        assert_eq!(reason, "no browser for 60s")
                    }
                    _ => panic!("the window expired without disposing the algos"),
                }
            })
            .await;
    }

    #[tokio::test]
    async fn native_stopped_cosigned_close_releases_its_holder_without_parking() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let registry = registry();
                let link = SignerLink::new(7, Arc::new(|_| true));
                let (account, _algos) = held_account_with(Some(link), String::new());
                testing::register(&registry, &account);
                account.handle.begin_disposal(DisposalCause::Stopped);
                assert!(registry.holds(&account, 7));

                registry.park("r1".into(), "u", vec![(account.clone(), 7)]);

                assert!(
                    !registry.holds(&account, 7),
                    "closed socket releases its hold"
                );
                assert_eq!(registry.account_count(), 0, "stopped account is evicted");
                assert!(
                    registry
                        .resume("r1", "u", 8, ("t".into(), u64::MAX), &|_| Arc::new(|_| {
                            true
                        }))
                        .is_empty(),
                    "stopped account is never resumable"
                );
            })
            .await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_resume_within_the_window_keeps_the_account_and_its_algos() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let registry = registry();
                let (account, mut algos) = held_account();
                register(&registry, &account);
                registry.park("r1".into(), "u", vec![(account, 7)]);
                tokio::time::sleep(Duration::from_secs(30)).await;
                let outbox: Outbox = Arc::new(|_| true);
                let resumed =
                    registry.resume("r1", "u", 8, ("t".into(), u64::MAX), &|_| outbox.clone());
                assert_eq!(resumed.len(), 1);
                tokio::time::sleep(Duration::from_secs(150)).await;
                assert!(
                    algos.try_recv().is_err(),
                    "a resumed account is never disposed by the old window"
                );
            })
            .await;
    }

    #[tokio::test]
    async fn a_claim_after_the_window_is_refused_before_its_expiry_timer_runs() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mut registry = registry();
                Arc::get_mut(&mut registry).unwrap().resume_grace = Duration::from_millis(5);
                let (account, _algos) = held_account();
                registry.park("r1".into(), "u", vec![(account, 7)]);
                registry.bind_resume_proof("r1", "proof-r1");
                // Blocks the runtime, so the window's expiry task cannot run first (TEAL-376).
                std::thread::sleep(Duration::from_millis(30));
                let outbox: Outbox = Arc::new(|_| true);
                assert!(
                    registry
                        .resume("r1", "u", 8, ("t".into(), u64::MAX), &|_| outbox.clone())
                        .is_empty(),
                    "the 60 s window is a deadline, not only a timer"
                );
            })
            .await;
    }

    #[tokio::test]
    async fn only_the_sessions_in_band_proof_authorizes_its_resume_or_takeover() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let registry = registry();
                let _close = registry.open_session("r1", "u", "proof-r1", 7);
                assert!(!registry.resume_proven("r1", "u", None), "the URL id alone");
                assert!(!registry.resume_proven("r1", "u", Some("proof-r2")));
                assert!(!registry.resume_proven("r1", "other", Some("proof-r1")));
                assert!(!registry.resume_proven("r2", "u", Some("proof-r1")));
                assert!(registry.resume_proven("r1", "u", Some("proof-r1")));
                let (account, _algos) = held_account();
                registry.park("r1".into(), "u", vec![(account, 7)]);
                assert!(
                    registry.resume_proven("r1", "u", Some("proof-r1")),
                    "parked before its proof is bound: the open session still answers"
                );
                registry.bind_resume_proof("r1", "proof-r1");
                registry.session_closed("r1");
                assert!(registry.resume_proven("r1", "u", Some("proof-r1")));
                assert!(!registry.resume_proven("r1", "u", Some("proof-r2")));
                assert!(!registry.resume_proven("r1", "u", None));
            })
            .await;
    }

    #[tokio::test(start_paused = true)]
    async fn an_abrupt_drop_resumed_at_8s_takes_over_the_open_session() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let registry = registry();
                let (account, mut algos) = held_account();
                register(&registry, &account);
                let taken_over = registry.open_session("r1", "u", "proof-r1", 7);
                // The old socket loop as http.rs runs it: it never saw the drop,
                // and closes and parks only when the resume tells it to.
                let old = {
                    let (registry, account) = (registry.clone(), account.clone());
                    tokio::task::spawn_local(async move {
                        taken_over.notified().await;
                        registry.park("r1".into(), "u", vec![(account, 7)]);
                        registry.session_closed("r1");
                    })
                };
                tokio::time::sleep(Duration::from_secs(8)).await;
                let outbox: Outbox = Arc::new(|_| true);
                let token = ("t".to_owned(), u64::MAX);
                assert!(
                    registry
                        .resume("r1", "u", 8, token.clone(), &|_| outbox.clone())
                        .is_empty(),
                    "nothing is parked while the old socket looks open"
                );
                assert!(
                    registry
                        .take_over("r1", "other", Some("proof-r1"))
                        .is_none(),
                    "never another user's"
                );
                for presented in [None, Some("proof-r2")] {
                    assert!(
                        registry.take_over("r1", "u", presented).is_none(),
                        "never the URL id alone (TEAL-376)"
                    );
                }
                registry
                    .take_over("r1", "u", Some("proof-r1"))
                    .expect("the open session")
                    .await
                    .unwrap();
                old.await.unwrap();
                let resumed = registry.resume("r1", "u", 8, token, &|_| outbox.clone());
                assert_eq!(resumed.len(), 1, "resumed, not re-inited");
                assert!(Arc::ptr_eq(&resumed[0], &account));
                assert_eq!(account.holders.lock().unwrap().signing, Some(8));
                tokio::time::sleep(Duration::from_secs(200)).await;
                assert!(algos.try_recv().is_err(), "algos alive: never disposed");
            })
            .await;
    }

    #[tokio::test(start_paused = true)]
    async fn an_identical_reinit_on_a_new_socket_never_disposes_or_stops_algos() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let registry = registry();
                let init = InitPayload {
                    account_name: "acct".into(),
                    exchange_name: "bitget".into(),
                    key: "synthetic-key".into(),
                    ..InitPayload::default()
                };
                let link = SignerLink::new(7, Arc::new(|_| true));
                let (account, mut algos) = held_account_for_init(Some(link), &init);
                register(&registry, &account);
                let again = registry
                    .obtain("u", &init, false, 8, None, Arc::new(|_| true))
                    .await
                    .unwrap();
                assert!(Arc::ptr_eq(&again, &account), "reused, not rebuilt");
                // The old socket's drop is seen later: it parks, and its window expires.
                registry.park("r1".into(), "u", vec![(account.clone(), 7)]);
                tokio::time::sleep(Duration::from_secs(200)).await;
                assert!(algos.try_recv().is_err(), "algos alive: never disposed");
                assert_eq!(registry.account_count(), 1);
                assert_eq!(account.holders.lock().unwrap().signing, Some(8));
            })
            .await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_second_client_with_other_settings_never_disposes_a_live_account() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let registry = registry();
                let init = InitPayload {
                    account_name: "acct".into(),
                    exchange_name: "bitget".into(),
                    key: "synthetic-key".into(),
                    ..InitPayload::default()
                };
                let link = SignerLink::new(7, Arc::new(|_| true));
                let (account, mut algos) = held_account_for_init(Some(link), &init);
                register(&registry, &account);
                let other = InitPayload {
                    enable_spot_markets: Some(true),
                    ..init.clone()
                };
                for _ in 0..3 {
                    let refused = registry
                        .obtain("u", &other, false, 8, None, Arc::new(|_| true))
                        .await
                        .map(|_| ())
                        .unwrap_err();
                    assert!(refused.contains("enableSpotMarkets"), "{refused}");
                    assert!(
                        refused.contains("use apply-settings before reinitializing"),
                        "{refused}"
                    );
                }
                assert!(registry.rebuild_refusal("u", &other, false, 8).is_some());
                assert!(
                    registry.rebuild_refusal("u", &init, false, 8).is_none(),
                    "same settings join"
                );
                assert!(
                    registry.rebuild_refusal("u", &other, false, 7).is_some(),
                    "the holder itself must explicitly apply new settings"
                );
                assert!(algos.try_recv().is_err(), "the live holder's algos run on");
                assert_eq!(account.holders.lock().unwrap().signing, Some(7));
                let current = registry
                    .accounts
                    .lock()
                    .unwrap()
                    .get(&("u".into(), account.registry_name().to_owned()))
                    .cloned();
                assert!(current.is_some_and(|current| Arc::ptr_eq(&current, &account)));

                // A parked client still holds its settings.
                registry.park("r1".into(), "u", vec![(account.clone(), 7)]);
                assert!(registry.rebuild_refusal("u", &other, false, 8).is_some());
            })
            .await;
    }

    #[test]
    fn public_key_identity_and_captured_passphrase_settings_remain_separate() {
        let init = InitPayload {
            account_name: "a".into(),
            exchange_name: "okx".into(),
            key: "account-key-text".into(),
            passphrase: Some("account-passphrase-text".into()),
            ..InitPayload::default()
        };
        let fingerprint = init.fingerprint();
        assert!(!fingerprint.contains("account-key-text"));
        assert!(!fingerprint.contains("account-passphrase-text"));
        assert_eq!(fingerprint, init.clone().fingerprint());
        let rotated = InitPayload {
            passphrase: Some("other".into()),
            ..init.clone()
        };
        assert_eq!(
            differing_fields(&fingerprint, &rotated.fingerprint()),
            ["passphrase"]
        );
        assert_eq!(
            identity::digest("u", &init).unwrap(),
            identity::digest("u", &rotated).unwrap()
        );
        let rekeyed = InitPayload {
            key: "other".into(),
            ..init.clone()
        };
        assert!(differing_fields(&fingerprint, &rekeyed.fingerprint()).is_empty());
        assert_ne!(
            identity::digest("u", &init).unwrap(),
            identity::digest("u", &rekeyed).unwrap()
        );
    }

    #[test]
    fn differing_fields_name_only_the_fields_that_changed() {
        let a = InitPayload {
            account_name: "a".into(),
            exchange_name: "bybit".into(),
            ..InitPayload::default()
        };
        let b = InitPayload {
            enable_spot_markets: Some(true),
            ..a.clone()
        };
        assert_eq!(
            differing_fields(&a.fingerprint(), &b.fingerprint()),
            ["enableSpotMarkets"]
        );
        assert!(differing_fields(&a.fingerprint(), &a.fingerprint()).is_empty());
    }

    pub(crate) fn signing_holder(account: &Account) -> Option<u64> {
        account.holders.lock().unwrap().signing
    }

    pub(crate) fn fail_signer(registry: &Registry, account: &Arc<Account>) {
        registry.signer_failed(account);
    }

    #[tokio::test(start_paused = true)]
    async fn algo_replies_reach_every_live_holder() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let link = SignerLink::new(7, Arc::new(|_| true));
                let account = held_account_running_algos(link, String::new(), None);
                tokio::time::sleep(Duration::from_millis(200)).await;
                let seen = Arc::new(Mutex::new(Vec::new()));
                for id in [8, 9] {
                    let seen = seen.clone();
                    hold_live(
                        &account,
                        id,
                        Arc::new(move |frame| {
                            seen.lock().unwrap().push((id, frame));
                            true
                        }),
                    );
                }
                // A refused algo command is still a reply for every holder;
                // native state itself now travels on each holder's SCXF pump.
                testing::algo_op(&account, "chaser:start", "{}");
                tokio::time::sleep(Duration::from_millis(200)).await;
                let seen = seen.lock().unwrap();
                for id in [8, 9] {
                    assert!(
                        seen.iter()
                            .any(|(holder, frame)| *holder == id
                                && frame.contains(r#""op":"error""#)),
                        "holder {id}: {seen:?}"
                    );
                }
            })
            .await;
    }

    #[tokio::test]
    async fn the_loser_of_an_init_race_no_longer_holds_the_stopped_account() {
        let registry = registry();
        let init = init_frame("");
        let out = || -> Outbox { Arc::new(|_| true) };
        let (first, second) = tokio::join!(
            registry.obtain("u", &init, true, 1, None, out()),
            registry.obtain("u", &init, true, 2, None, out()),
        );
        let (first, second) = (first.unwrap(), second.unwrap());
        assert!(!Arc::ptr_eq(&first, &second), "both built");
        assert_eq!(
            [registry.holds(&first, 1), registry.holds(&second, 2)]
                .iter()
                .filter(|held| **held)
                .count(),
            1
        );
        assert_eq!(registry.account_count(), 1);
    }

    #[test]
    fn signing_hands_over_to_the_newest_live_holder_then_suspends() {
        let live = |token: &str| {
            Some(Live {
                outbox: Arc::new(|_| true),
                token: Some((token.to_owned(), u64::MAX)),
            })
        };
        let mut holders = Holders::default();
        holders.insert(1, live("first tab"));
        holders.insert(2, live("second tab"));
        holders.insert(3, None);
        holders.signing = Some(2);
        assert!(
            holders.successor(1).is_none(),
            "a non-signing tab leaving changes nothing"
        );
        holders.remove(2);
        let (id, next) = holders.successor(2).unwrap().unwrap();
        assert_eq!((id, next.token.unwrap().0.as_str()), (1, "first tab"));
        holders.signing = Some(1);
        holders.remove(1);
        assert!(
            holders.successor(1).unwrap().is_none(),
            "only a parked holder: suspend"
        );
    }

    #[test]
    fn unusable_builders_fall_back_to_the_default() {
        let init = |address: &str, fee: f64| InitPayload {
            account_name: "a".into(),
            exchange_name: "hyperliquid".into(),
            hyperliquid_builder: Some(crate::envelope::HyperliquidBuilder {
                address: address.into(),
                fee_tenths_bps: fee,
            }),
            ..InitPayload::default()
        };
        let good = format!("0x{}", "a".repeat(40));
        // The browser's builder fee arrives as an f64; the registry parses it as u32.
        let options = engine_options(&init(&good, 10.0), false).to_string();
        assert!(
            options.contains(r#""feeTenthsBps":10}"#),
            "the fee must serialize as an integer: {options}"
        );
        // An explicit 0 is a rate, not a missing one (TEAL-927).
        let options = engine_options(&init(&good, 0.0), false).to_string();
        assert!(options.contains(r#""feeTenthsBps":0}"#), "{options}");
        for (address, fee) in [
            (good.as_str(), -10.0),
            (good.as_str(), f64::NAN),
            (good.as_str(), f64::INFINITY),
            (good.as_str(), 10.5),
            (good.as_str(), 5e9),
            ("0x12", 10.0),
        ] {
            assert!(
                engine_options(&init(address, fee), false)
                    .get("hyperliquidBuilder")
                    .is_none()
            );
        }
    }

    /// Missing is not 0: only a fee the client sent may set one (TEAL-927).
    #[test]
    fn a_missing_builder_or_fee_never_becomes_a_zero_fee() {
        let init = |builder: Option<serde_json::Value>| {
            let mut init = json!({"accountName": "a", "exchangeName": "hyperliquid"});
            if let Some(builder) = builder {
                init["hyperliquidBuilder"] = builder;
            }
            serde_json::from_value::<InitPayload>(init)
        };
        for absent in [None, Some(serde_json::Value::Null)] {
            let options = engine_options(&init(absent).unwrap(), false);
            assert!(options.get("hyperliquidBuilder").is_none(), "{options}");
        }
        let address = format!("0x{}", "a".repeat(40));
        let sent = init(Some(json!({"address": address, "feeTenthsBps": 0}))).unwrap();
        assert_eq!(
            engine_options(&sent, false)["hyperliquidBuilder"]["feeTenthsBps"],
            0
        );
        for unset in [
            json!({"address": address}),
            json!({"address": address, "feeTenthsBps": null}),
        ] {
            assert!(init(Some(unset.clone())).is_err(), "{unset}");
        }
    }

    #[test]
    fn resume_ids_are_128_bit_random_hex() {
        let (a, b) = (resume_id(), resume_id());
        assert_eq!(a.len(), 32);
        assert!(a.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn engine_options_carry_no_secret_and_public_accounts_carry_no_key() {
        let init = InitPayload {
            account_name: "a".into(),
            exchange_name: "bybit".into(),
            key: "pub-key".into(),
            passphrase: Some("pp".into()),
            testnet: Some(true),
            ..InitPayload::default()
        };
        let private = engine_options(&init, false);
        assert_eq!(private["key"], "pub-key");
        assert!(private.get("secret").is_none());
        let public = engine_options(&init, true);
        assert!(public.get("key").is_none() && public.get("passphrase").is_none());
        assert_eq!(public["publicDataOnly"], true);
        assert_eq!(private["brokerAttribution"], true);
    }

    /// The browser's init frame, as ExchangeServerWorker sends it.
    fn init_frame(fields: &str) -> InitPayload {
        let frame = format!(
            r#"{{"t":"init","d":{{"accountName":"a","exchangeName":"hyperliquid","key":"0x1111111111111111111111111111111111111111","hyperliquidSignerAddress":"0x2222222222222222222222222222222222222222"{fields}}}}}"#
        );
        match serde_json::from_str::<crate::envelope::Inbound>(&frame).unwrap() {
            crate::envelope::Inbound::Init(init) => *init,
            _ => panic!("not an init"),
        }
    }

    #[test]
    fn a_client_init_cannot_claim_a_builder_fee_exemption() {
        let plain = init_frame("");
        let claimed = init_frame(r#","builderFeeExempt":true"#);
        for public_only in [false, true] {
            assert!(
                engine_options(&claimed, public_only)
                    .get("builderFeeExempt")
                    .is_none()
            );
            let prepared = prepare(&claimed, public_only, None).unwrap();
            assert!(!prepared.options.contains("builderFeeExempt"));
        }
        assert_eq!(build_fingerprint(&claimed), build_fingerprint(&plain));
        assert!(!build_fingerprint(&claimed).contains("builderFeeExempt"));
    }

    /// TEAL-835's gate reaches the algo host a real build starts, only with the box flag on.
    #[cfg(target_os = "linux")]
    #[tokio::test(start_paused = true)]
    async fn a_registry_build_gives_its_algo_host_the_resident_auto_stop_gate_only_when_enabled() {
        tokio::task::LocalSet::new()
            .run_until(async {
                for enabled in [true, false] {
                    let mut init = init_frame("");
                    init.account_name = "acct".into();
                    let mut registry = testing::e2e_registry(
                        "u",
                        crate::delegated_e2e_io::MockVenue::for_hyperliquid(
                            init.key.clone(),
                            String::new(),
                        ),
                    );
                    let inner = Arc::get_mut(&mut registry).unwrap();
                    testing::set_join_admission(inner, false);
                    inner.resident_auto_stop_override = Some(enabled);
                    let socket = registry.next_id();
                    let account = registry
                        .obtain("u", &init, false, socket, None, Arc::new(|_| true))
                        .await
                        .unwrap();
                    tokio::time::timeout(Duration::from_secs(5), async {
                        while account.running.test_auto_stop_gated.load(Ordering::Acquire)
                            != enabled
                        {
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                    })
                    .await
                    .unwrap_or_else(|_| panic!("algo host gate with the flag {enabled}"));
                }
            })
            .await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(start_paused = true)]
    async fn resident_rebuilds_when_verified_builder_fee_policy_changes() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let mut init = init_frame("");
                init.account_name = "acct".into();
                let mut registry = testing::e2e_registry(
                    "u",
                    crate::delegated_e2e_io::MockVenue::for_hyperliquid(
                        init.key.clone(),
                        String::new(),
                    ),
                );
                testing::set_join_admission(Arc::get_mut(&mut registry).unwrap(), false);
                let socket = registry.next_id();
                let outbox: Outbox = Arc::new(|_| true);
                let (original, mut algos) =
                    held_account_for_init(Some(SignerLink::new(socket, outbox.clone())), &init);
                register(&registry, &original);
                original.running.refresh(
                    &[],
                    &[json!({"id": "saved-twap", "status": "running"})],
                    0,
                );
                let stale = registry.next_id();
                let _stale_session = BuilderFeeExemptSocket::mark(
                    &registry,
                    stale,
                    BuilderFeePolicy::new(false, 10),
                );
                let exempt_socket = BuilderFeeExemptSocket::mark(
                    &registry,
                    socket,
                    BuilderFeePolicy::new(true, 20),
                );
                let exempt = registry
                    .obtain("u", &init, false, socket, None, outbox.clone())
                    .await
                    .unwrap();
                assert!(!Arc::ptr_eq(&original, &exempt));
                assert!(
                    registry
                        .released_twap_guard("u", original.registry_name())
                        .contains("saved-twap")
                );
                assert!(
                    !registry
                        .released_twap_guard("other-owner", original.registry_name())
                        .contains("saved-twap")
                );
                assert!(exempt.builder_fee_policy.lock().unwrap().exempt);
                assert!(
                    matches!(
                        algos.try_recv(),
                        Ok(crate::algos::AlgoInput::DisposeKeepingOrders { .. })
                    ),
                    "the previous algo host must be notified"
                );

                assert!(
                    registry
                        .obtain("u", &init, false, stale, None, outbox.clone())
                        .await
                        .is_err()
                );
                let unavailable = registry
                    .obtain("u", &init, false, registry.next_id(), None, outbox.clone())
                    .await
                    .unwrap();
                assert!(Arc::ptr_eq(&exempt, &unavailable));
                assert!(exempt.handle.disposal_cause().is_none());

                drop(exempt_socket);
                let _restored_session = BuilderFeeExemptSocket::mark(
                    &registry,
                    socket,
                    BuilderFeePolicy::new(false, 30),
                );
                let restored = registry
                    .obtain("u", &init, false, socket, None, outbox)
                    .await
                    .unwrap();
                assert!(!Arc::ptr_eq(&exempt, &restored));
                assert!(!restored.builder_fee_policy.lock().unwrap().exempt);
                let stale_exempt = registry.next_id();
                let _stale_exemption = BuilderFeeExemptSocket::mark(
                    &registry,
                    stale_exempt,
                    BuilderFeePolicy::new(true, 20),
                );
                assert!(
                    registry
                        .obtain("u", &init, false, stale_exempt, None, Arc::new(|_| true))
                        .await
                        .is_err()
                );
                assert!(restored.handle.disposal_cause().is_none());
                assert_eq!(registry.account_count(), 1);
            })
            .await;
    }

    #[tokio::test]
    async fn an_older_builder_fee_policy_cannot_fence_a_pending_replacement() {
        let registry = registry();
        let current = registry
            .begin_init_with_policy(
                "u",
                "acct",
                false,
                "builder-on",
                None,
                BuilderFeePolicy::new(false, 20),
            )
            .unwrap();
        for stale in [
            BuilderFeePolicy::new(true, 10),
            BuilderFeePolicy::new(true, 20),
        ] {
            assert!(
                registry
                    .begin_init_with_policy("u", "acct", false, "builder-off", None, stale)
                    .is_err()
            );
            assert!(current.authority.check_admission().is_ok());
        }
        let newer = registry
            .begin_init_with_policy(
                "u",
                "acct",
                false,
                "builder-off",
                None,
                BuilderFeePolicy::new(true, 30),
            )
            .unwrap();
        assert!(current.authority.check_admission().is_err());
        assert!(newer.authority.check_admission().is_ok());
    }

    #[tokio::test]
    async fn fee_policy_publication_claims_the_stop_for_parked_sessions_first() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let registry = registry();
                let authority = Arc::new(|_| true) as Outbox;
                let init = InitPayload {
                    account_name: "acct".into(),
                    exchange_name: "bitget".into(),
                    key: "synthetic-key".into(),
                    ..Default::default()
                };
                let (original, _algos) =
                    held_account_for_init(Some(SignerLink::new(7, authority.clone())), &init);
                let key = original.registry_name().to_owned();
                register(&registry, &original);
                registry.park("phone".into(), "u", vec![(original.clone(), 7)]);
                let mut pending = registry
                    .begin_init_with_policy(
                        "u",
                        &key,
                        false,
                        &init.fingerprint(),
                        None,
                        BuilderFeePolicy::new(true, 2),
                    )
                    .unwrap();
                let (replacement, _algos) =
                    held_account_for_init(Some(SignerLink::new(8, authority)), &init);
                *replacement.builder_fee_policy.lock().unwrap() = BuilderFeePolicy::new(true, 2);
                assert!(
                    pending
                        .publish(&registry.accounts, &replacement)
                        .unwrap()
                        .is_some_and(|replaced| Arc::ptr_eq(&replaced, &original))
                );
                assert!(original.fee_stop_claim.lock().unwrap().is_some());

                // Back on the successor and its park gone, all before disposal runs.
                registry.parked.lock().unwrap().clear();
                let (out, mut rx, _) = crate::out::Out::channel(8);
                let live = out.account(&key);
                assert!(
                    registry
                        .deliver_notices(&replacement, Some("phone"), "phone-2", &live, &key)
                        .is_empty()
                );
                (registry.keep_fee_stop_for_parked(&original, None))("stopped".into());
                assert_eq!(texts(&mut rx).len(), 1);
            })
            .await;
    }

    #[tokio::test]
    async fn newer_matching_builder_fee_observation_fences_publication() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let registry = registry();
                let authority = Arc::new(|_| true) as Outbox;
                let init = InitPayload {
                    account_name: "acct".into(),
                    exchange_name: "bitget".into(),
                    key: "synthetic-key".into(),
                    ..Default::default()
                };
                let (original, _algos) =
                    held_account_for_init(Some(SignerLink::new(7, authority.clone())), &init);
                let key = original.registry_name().to_owned();
                register(&registry, &original);
                let mut pending = registry
                    .begin_init_with_policy(
                        "u",
                        &key,
                        false,
                        &init.fingerprint(),
                        None,
                        BuilderFeePolicy::new(true, 2),
                    )
                    .unwrap();
                let _socket =
                    BuilderFeeExemptSocket::mark(&registry, 7, BuilderFeePolicy::new(false, 3));
                registry.park("builder-policy".into(), "u", vec![(original.clone(), 7)]);
                let resumed = registry.resume(
                    "builder-policy",
                    "u",
                    7,
                    ("synthetic".into(), u64::MAX),
                    &|_| authority.clone(),
                );
                assert!(
                    resumed
                        .first()
                        .is_some_and(|account| Arc::ptr_eq(account, &original))
                );

                let (replacement, _algos) =
                    held_account_for_init(Some(SignerLink::new(8, authority)), &init);
                *replacement.builder_fee_policy.lock().unwrap() = BuilderFeePolicy::new(true, 2);
                assert_eq!(
                    pending
                        .publish(&registry.accounts, &replacement)
                        .err()
                        .as_deref(),
                    Some(STALE_BUILDER_FEE_POLICY)
                );
                assert!(original.handle.disposal_cause().is_none());
            })
            .await;
    }

    #[test]
    fn a_client_init_cannot_name_a_blofin_broker_id() {
        let init = |fields: &str| {
            let frame = format!(
                r#"{{"t":"init","d":{{"accountName":"a","exchangeName":"blofin","key":"k","passphrase":"p"{fields}}}}}"#
            );
            match serde_json::from_str::<crate::envelope::Inbound>(&frame).unwrap() {
                crate::envelope::Inbound::Init(init) => *init,
                _ => panic!("not an init"),
            }
        };
        let plain = init("");
        let claimed = init(
            r#","blofinBrokerId":"SyntheticAffil02","extra":{"blofinBrokerId":"SyntheticAffil02"}"#,
        );
        for public_only in [false, true] {
            assert!(
                !engine_options(&claimed, public_only)
                    .to_string()
                    .contains("SyntheticAffil02")
            );
        }
        assert_eq!(build_fingerprint(&claimed), build_fingerprint(&plain));
    }

    #[tokio::test]
    async fn only_a_live_broker_session_puts_its_broker_id_on_private_blofin_builds() {
        let registry = registry();
        let (a, b) = (registry.next_id(), registry.next_id());
        let marked = BlofinBrokerSocket::mark(&registry, a, "SyntheticAffil02".into());
        assert_eq!(
            registry.blofin_broker_id(a).as_deref(),
            Some("SyntheticAffil02")
        );
        assert_eq!(registry.blofin_broker_id(b), None);
        drop(marked);
        assert_eq!(registry.blofin_broker_id(a), None);

        let built = r#"{"key":"k","brokerAttribution":true}"#;
        let broker = || Some("SyntheticAffil02".to_owned());
        let options: Value = serde_json::from_str(
            &with_session_blofin_broker_id(built.into(), "blofin", false, broker()).unwrap(),
        )
        .unwrap();
        assert_eq!(options["extra"]["blofinBrokerId"], "SyntheticAffil02");
        assert_eq!(options["key"], "k");
        assert_eq!(options["brokerAttribution"], true);
        for (venue, public_only, id) in [
            ("blofin", true, broker()),
            ("blofin", false, None),
            ("okx", false, broker()),
            ("bybit", false, broker()),
        ] {
            assert_eq!(
                with_session_blofin_broker_id(built.into(), venue, public_only, id).unwrap(),
                built,
                "{venue} public_only={public_only}"
            );
        }
        // An existing `extra` keeps its other keys.
        let options: Value = serde_json::from_str(
            &with_session_blofin_broker_id(
                r#"{"extra":{"other":1}}"#.into(),
                "blofin",
                false,
                broker(),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            options["extra"],
            json!({"other": 1, "blofinBrokerId": "SyntheticAffil02"})
        );
        assert!(with_session_blofin_broker_id("[]".into(), "blofin", false, broker()).is_err());
    }

    #[tokio::test]
    async fn only_a_live_exempt_session_marks_its_builds_exempt() {
        let registry = registry();
        let (a, b) = (registry.next_id(), registry.next_id());
        let marked = BuilderFeeExemptSocket::mark(&registry, a, BuilderFeePolicy::new(true, 1));
        assert!(registry.builder_fee_exempt(a));
        assert!(!registry.builder_fee_exempt(b));
        drop(marked);
        assert!(!registry.builder_fee_exempt(a));
        let options = exempt_from_builder_fees(r#"{"key":"k","testnet":true}"#.into()).unwrap();
        let options: Value = serde_json::from_str(&options).unwrap();
        assert_eq!(options["builderFeeExempt"], true);
        assert_eq!(options["key"], "k");
        assert_eq!(options["testnet"], true);
        assert!(exempt_from_builder_fees("[]".into()).is_err());
    }

    #[test]
    fn venue_behaviour_fields_reach_the_engine() {
        let init = init_frame(
            r#","vault":"0x3333333333333333333333333333333333333333","bybitSiteId":"BRA_BTL","enableSpotMarkets":true,"enableInverseMarkets":true,"enableOptionMarkets":true,"hyperliquidBuilder":{"address":"0x4444444444444444444444444444444444444444","feeTenthsBps":10}"#,
        );
        let private = engine_options(&init, false);
        assert_eq!(
            private["vault"],
            "0x3333333333333333333333333333333333333333"
        );
        assert_eq!(private["bybitSiteId"], "BRA_BTL");
        for field in [
            "enableSpotMarkets",
            "enableInverseMarkets",
            "enableOptionMarkets",
        ] {
            assert_eq!(private[field], true, "{field}");
        }
        // The registry parses the fee as u32: an integer on the wire, not 10.0.
        assert_eq!(
            private["hyperliquidBuilder"]["feeTenthsBps"].to_string(),
            "10"
        );
        // A public account trades nothing, so it names no vault; the site still picks its host.
        let public = engine_options(&init, true);
        assert!(public.get("vault").is_none());
        assert_eq!(public["bybitSiteId"], "BRA_BTL");
    }

    #[test]
    fn absent_or_off_venue_fields_are_omitted() {
        let init = init_frame(r#","vault":"","bybitSiteId":"","enableSpotMarkets":false"#);
        let options = engine_options(&init, false);
        for field in [
            "vault",
            "bybitSiteId",
            "enableSpotMarkets",
            "enableInverseMarkets",
            "enableOptionMarkets",
        ] {
            assert!(options.get(field).is_none(), "{field}");
        }
    }

    #[test]
    fn a_vault_selects_an_identity_separately_from_runtime_settings() {
        let main = init_frame("");
        let vault = init_frame(r#","vault":"0x3333333333333333333333333333333333333333""#);
        assert_eq!(main.fingerprint(), vault.fingerprint());
        assert_ne!(
            identity::digest("u", &main).unwrap(),
            identity::digest("u", &vault).unwrap()
        );
    }

    const OKX_SUB_BROKER: &str = "9ab882ede824SUDE";

    fn okx_init(venue: &str, broker: &str) -> InitPayload {
        let frame = format!(
            r#"{{"t":"init","d":{{"accountName":"a","exchangeName":"{venue}","key":"okx-key","passphrase":"okx-pass"{broker}}}}}"#
        );
        match serde_json::from_str::<crate::envelope::Inbound>(&frame).unwrap() {
            crate::envelope::Inbound::Init(init) => *init,
            _ => panic!("not an init"),
        }
    }

    #[test]
    fn a_valid_okx_sub_broker_code_reaches_the_okx_engine_options() {
        let code = format!(r#","okxBrokerId":"{OKX_SUB_BROKER}""#);
        for venue in ["okx", "okxeu", "okxdemo", "okxeudemo"] {
            let init = okx_init(venue, &code);
            // DELEGATED construction parses these same options before adding its signer.
            let native: safe_cex_venues::EngineOptions =
                serde_json::from_value(engine_options(&init, false)).unwrap();
            assert_eq!(
                native
                    .extra
                    .as_ref()
                    .and_then(|extra| extra.okx_broker_id.as_deref()),
                Some(OKX_SUB_BROKER),
                "{venue}"
            );
            // COSIGNED: the remote-signer rewrite keeps it.
            let cosigned = prepare(&init, false, Some(SignerLink::new(8, Arc::new(|_| true))))
                .unwrap()
                .options;
            let cosigned: Value = serde_json::from_str(&cosigned).unwrap();
            assert_eq!(
                cosigned["extra"],
                json!({"okxBrokerId": OKX_SUB_BROKER}),
                "{venue}"
            );
        }
    }

    // OKX protected signer setup is unavailable off Linux, as for the DELEGATED e2e tests.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_valid_okx_sub_broker_code_survives_delegated_construction() {
        let code = format!(r#","okxBrokerId":"{OKX_SUB_BROKER}""#);
        for (broker, expected) in [(code.as_str(), Some(OKX_SUB_BROKER)), ("", None)] {
            let prepared = crate::delegated::prepare_delegated(
                &okx_init("okx", broker),
                crate::delegated::DelegatedPair::new(
                    "okx-key".into(),
                    "okx-material".into(),
                    Some("okx-pass".into()),
                ),
            )
            .unwrap_or_else(|_| panic!("synthetic OKX setup"));
            let native: safe_cex_venues::EngineOptions =
                serde_json::from_str(&prepared.options).unwrap();
            assert_eq!(
                native
                    .extra
                    .as_ref()
                    .and_then(|extra| extra.okx_broker_id.as_deref()),
                expected
            );
        }
    }

    #[test]
    fn an_invalid_absent_or_off_venue_okx_sub_broker_code_is_never_sent() {
        let absent = okx_init("okx", "");
        for broker in [
            "",
            r#","okxBrokerId":null"#,
            r#","okxBrokerId":"""#,
            r#","okxBrokerId":"9ab882ede824SUDE0""#,
            r#","okxBrokerId":"9ab8-2ede824SUDE""#,
            r#","okxBrokerId":"9ab882ede824SUDé""#,
            r#","okxBrokerId":12345"#,
            r#","okxBrokerId":{"code":"9ab882ede824SUDE"}"#,
        ] {
            // A malformed code never refuses the init; the engine keeps the main code.
            let init = okx_init("okx", broker);
            assert!(
                engine_options(&init, false).get("extra").is_none(),
                "{broker}"
            );
            assert_eq!(init.fingerprint(), absent.fingerprint(), "{broker}");
        }
        let code = format!(r#","okxBrokerId":"{OKX_SUB_BROKER}""#);
        // A public account places nothing, and no other venue reads the code.
        assert!(
            engine_options(&okx_init("okx", &code), true)
                .get("extra")
                .is_none()
        );
        for venue in ["bybit", "binance", "bitget"] {
            let init = okx_init(venue, &code);
            assert!(
                engine_options(&init, false).get("extra").is_none(),
                "{venue}"
            );
            assert_eq!(
                init.fingerprint(),
                okx_init(venue, "").fingerprint(),
                "{venue}"
            );
        }
    }

    #[test]
    fn a_changed_okx_sub_broker_code_is_a_settings_change() {
        let assigned = okx_init("okx", &format!(r#","okxBrokerId":"{OKX_SUB_BROKER}""#));
        assert_eq!(
            differing_fields(&okx_init("okx", "").fingerprint(), &assigned.fingerprint()),
            ["extra"]
        );
    }

    #[test]
    fn only_what_builds_the_engine_makes_two_inits_differ() {
        let bybit = InitPayload {
            account_name: "bear5".into(),
            exchange_name: "bybitinverse".into(),
            key: "k".into(),
            ..InitPayload::default()
        };
        let builder = || {
            Some(crate::envelope::HyperliquidBuilder {
                address: format!("0x{}", "4".repeat(40)),
                fee_tenths_bps: 10.0,
            })
        };
        // A Hyperliquid-only setting, a default sent explicitly, diagnostics: same engine.
        for same in [
            InitPayload {
                hyperliquid_builder: builder(),
                ..bybit.clone()
            },
            InitPayload {
                enable_spot_markets: Some(false),
                testnet: Some(false),
                ..bybit.clone()
            },
            InitPayload {
                vault: Some("0x33".into()),
                ..bybit.clone()
            },
            InitPayload {
                verbose: Some(true),
                ..bybit.clone()
            },
        ] {
            assert_eq!(same.fingerprint(), bybit.fingerprint(), "{same:?}");
        }
        // What the Bybit engine reads still tells them apart.
        for other in [
            InitPayload {
                enable_spot_markets: Some(true),
                ..bybit.clone()
            },
            InitPayload {
                bybit_site_id: Some("BRA_BTL".into()),
                ..bybit.clone()
            },
        ] {
            assert_ne!(other.fingerprint(), bybit.fingerprint(), "{other:?}");
        }
        let rekeyed = InitPayload {
            key: "k2".into(),
            ..bybit.clone()
        };
        assert_eq!(rekeyed.fingerprint(), bybit.fingerprint());
        assert_ne!(
            identity::digest("u", &rekeyed).unwrap(),
            identity::digest("u", &bybit).unwrap()
        );
        // On Hyperliquid the builder is part of the engine.
        let hyperliquid = InitPayload {
            exchange_name: "hyperliquid".into(),
            key: format!("0x{}", "1".repeat(40)),
            hyperliquid_signer_address: Some(format!("0x{}", "2".repeat(40))),
            ..bybit.clone()
        };
        assert_ne!(
            InitPayload {
                hyperliquid_builder: builder(),
                ..hyperliquid.clone()
            }
            .fingerprint(),
            hyperliquid.fingerprint()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_second_device_with_a_changed_builder_requires_apply_settings() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let registry = registry();
                let builder = |fee: f64| {
                    Some(crate::envelope::HyperliquidBuilder {
                        address: format!("0x{}", "4".repeat(40)),
                        fee_tenths_bps: fee,
                    })
                };
                let init = InitPayload {
                    account_name: "acct".into(),
                    exchange_name: "hyperliquid".into(),
                    key: format!("0x{}", "1".repeat(40)),
                    hyperliquid_signer_address: Some(format!("0x{}", "2".repeat(40))),
                    hyperliquid_builder: builder(10.0),
                    ..InitPayload::default()
                };
                let link = SignerLink::new(7, Arc::new(|_| true));
                let (account, mut algos) = held_account_for_init(Some(link), &init);
                register(&registry, &account);
                // A different effective builder is a settings change too.
                let default_builder = InitPayload {
                    hyperliquid_builder: None,
                    ..init.clone()
                };
                assert_ne!(default_builder.fingerprint(), init.fingerprint());
                assert!(
                    registry
                        .rebuild_refusal("u", &default_builder, false, 8)
                        .is_some()
                );
                assert!(
                    registry
                        .obtain("u", &default_builder, false, 8, None, Arc::new(|_| true))
                        .await
                        .is_err()
                );
                assert!(algos.try_recv().is_err(), "never disposed");
                assert_eq!(signing(&account), Some(7));
                assert!(!registry.holds(&account, 8));
                // Anything else that differs is still refused while a live holder exists.
                let spot = InitPayload {
                    enable_spot_markets: Some(true),
                    ..default_builder.clone()
                };
                assert!(registry.rebuild_refusal("u", &spot, false, 9).is_some());
                assert!(
                    registry
                        .rebuild_refusal(
                            "u",
                            &InitPayload {
                                enable_spot_markets: Some(true),
                                ..init.clone()
                            },
                            false,
                            9
                        )
                        .is_some()
                );
                let same = registry
                    .obtain("u", &init, false, 8, None, Arc::new(|_| true))
                    .await
                    .unwrap();
                assert!(
                    Arc::ptr_eq(&same, &account),
                    "unchanged settings still share the live account"
                );
            })
            .await;
    }

    const DEFAULT_BUILDER: &str = "0xea629e1e8534B82f704A818643F2DAF38cB7Fd4d";
    const TESTNET_BUILDER: &str = "0x76676949EA8f83A3a461AdfefD9a8C35d8e41fba";

    fn hyperliquid_init(venue: &str, builder: Option<(&str, f64)>) -> InitPayload {
        InitPayload {
            account_name: "acct".into(),
            exchange_name: venue.into(),
            key: format!("0x{}", "1".repeat(40)),
            hyperliquid_signer_address: Some(format!("0x{}", "2".repeat(40))),
            hyperliquid_builder: builder.map(|(address, fee_tenths_bps)| {
                crate::envelope::HyperliquidBuilder {
                    address: address.into(),
                    fee_tenths_bps,
                }
            }),
            ..InitPayload::default()
        }
    }

    // TEAL-965: naming the engine's own default builder is the same setting as naming none. An explicit
    // 0 is a rate of its own (TEAL-927), and any other rate or wallet differs.
    #[test]
    fn naming_the_default_builder_is_the_same_as_naming_none() {
        let other = format!("0x{}", "4".repeat(40));
        for venue in HYPERLIQUID_VENUES {
            for (testnet, default, elsewhere) in [
                (false, DEFAULT_BUILDER, TESTNET_BUILDER),
                (true, TESTNET_BUILDER, DEFAULT_BUILDER),
            ] {
                for mode in ["cosigned", "delegated"] {
                    let fingerprint = |builder: Option<(&str, f64)>| {
                        admission::admission_fingerprint(&InitPayload {
                            testnet: Some(testnet),
                            signing_mode: Some(mode.into()),
                            ..hyperliquid_init(venue, builder)
                        })
                    };
                    let missing = fingerprint(None);
                    let lowercase = default.to_ascii_lowercase();
                    for same in [default, lowercase.as_str()] {
                        let named = fingerprint(Some((same, 10.0)));
                        assert!(
                            same_handover_settings(&missing, &named),
                            "{venue} {testnet} {mode} {same}"
                        );
                    }
                    for differs in [
                        (default, 0.0),
                        (default, 5.0),
                        (default, 11.0),
                        (other.as_str(), 10.0),
                        (elsewhere, 10.0),
                    ] {
                        let named = fingerprint(Some(differs));
                        assert!(
                            !same_handover_settings(&missing, &named),
                            "{venue} {testnet} {mode} {differs:?}"
                        );
                        assert_eq!(differing_fields(&missing, &named), ["hyperliquidBuilder"]);
                    }
                }
            }
        }
    }

    // TEAL-965: an init that names the default builder joins the parked resident built without one, and
    // the other way round. The controls are still refused, and nothing is disposed.
    #[tokio::test(start_paused = true)]
    async fn a_parked_resident_takes_an_init_that_only_spells_out_the_default_builder() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let named = Some((DEFAULT_BUILDER, 10.0));
                for venue in HYPERLIQUID_VENUES {
                    for (built, joins) in [(None, named), (named, None)] {
                        let registry = registry();
                        let link = SignerLink::new(7, Arc::new(|_| true));
                        let init = hyperliquid_init(venue, built);
                        let (account, mut algos) = held_account_for_init(Some(link), &init);
                        register(&registry, &account);
                        registry.park("r1".into(), "u", vec![(account.clone(), 7)]);
                        assert!(account.live_holders_besides(0).is_empty(), "parked");
                        for differs in [(DEFAULT_BUILDER, 0.0), (DEFAULT_BUILDER, 5.0)] {
                            let init = hyperliquid_init(venue, Some(differs));
                            assert!(registry.rebuild_refusal("u", &init, false, 8).is_some());
                        }
                        let init = hyperliquid_init(venue, joins);
                        assert_eq!(registry.rebuild_refusal("u", &init, false, 8), None);
                        let joined = registry
                            .obtain("u", &init, false, 8, None, Arc::new(|_| true))
                            .await
                            .unwrap();
                        assert!(Arc::ptr_eq(&joined, &account), "{venue} {built:?}");
                        assert!(algos.try_recv().is_err(), "never disposed");
                    }
                }
            })
            .await;
    }

    #[tokio::test(start_paused = true)]
    async fn the_sole_holder_changing_its_builder_requires_an_explicit_action() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let registry = registry();
                let init = InitPayload {
                    account_name: "acct".into(),
                    exchange_name: "hyperliquid".into(),
                    key: format!("0x{}", "1".repeat(40)),
                    hyperliquid_signer_address: Some(format!("0x{}", "2".repeat(40))),
                    ..InitPayload::default()
                };
                let link = SignerLink::new(7, Arc::new(|_| true));
                let (account, _algos) = held_account_for_init(Some(link), &init);
                register(&registry, &account);
                let assigned = InitPayload {
                    hyperliquid_builder: Some(crate::envelope::HyperliquidBuilder {
                        address: format!("0x{}", "4".repeat(40)),
                        fee_tenths_bps: 10.0,
                    }),
                    ..init.clone()
                };
                // Holder 7 is the only live holder: nothing to join, so its own change is no join.
                assert!(account.live_holders_besides(7).is_empty());
                assert!(registry.rebuild_refusal("u", &assigned, false, 7).is_some());
                assert_eq!(
                    differing_fields(&account.fingerprint, &assigned.fingerprint()),
                    vec!["hyperliquidBuilder".to_owned()]
                );
            })
            .await;
    }

    #[tokio::test(start_paused = true)]
    async fn two_clients_differing_only_in_the_hyperliquid_builder_share_a_bybit_account() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let registry = registry();
                let init = InitPayload {
                    account_name: "acct".into(),
                    exchange_name: "bybit".into(),
                    key: "k".into(),
                    ..InitPayload::default()
                };
                let link = SignerLink::new(1, Arc::new(|_| true));
                let (mut account, mut algos) = held_account_with(Some(link), init.fingerprint());
                testing::bind_identity(&mut account, &init);
                register(&registry, &account);
                let other_device = InitPayload {
                    hyperliquid_builder: Some(crate::envelope::HyperliquidBuilder {
                        address: format!("0x{}", "4".repeat(40)),
                        fee_tenths_bps: 10.0,
                    }),
                    ..init.clone()
                };
                assert!(
                    registry
                        .rebuild_refusal("u", &other_device, false, 5)
                        .is_none()
                );
                let shared = registry
                    .obtain("u", &other_device, false, 5, None, Arc::new(|_| true))
                    .await
                    .unwrap();
                assert!(
                    Arc::ptr_eq(&shared, &account),
                    "one account for both clients"
                );
                assert!(algos.try_recv().is_err(), "never disposed");
            })
            .await;
    }

    #[test]
    fn woo_hosted_routing_resolves_before_loading_on_both_environments() {
        for testnet in [false, true] {
            for public_only in [false, true] {
                for (proxy, tunnel) in [(false, false), (true, false), (false, true)] {
                    let init = InitPayload {
                        account_name: "fixture-woo".into(),
                        exchange_name: "woo".into(),
                        key: "fixture-key".into(),
                        application_id: Some("fixture-app".into()),
                        testnet: Some(testnet),
                        tealstreet_proxy: Some(proxy),
                        tealstreet_tunnel: Some(tunnel),
                        ..InitPayload::default()
                    };
                    let plan = routing_plan(&init, public_only).unwrap();
                    assert!(plan.ws.public.host.is_none());
                    if testnet || !(proxy || tunnel) {
                        assert!(plan.ws.private.host.is_none());
                    } else {
                        let relay =
                            reqwest::Url::parse(plan.ws.private.host.as_ref().unwrap()).unwrap();
                        assert_eq!(
                            relay
                                .query_pairs()
                                .find(|(key, _)| key == "ts-relay")
                                .unwrap()
                                .1,
                            "wss://wss.woox.io/v2/ws/private/stream/fixture-app"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn woo_hosted_relay_suffix_matches_the_engine_application_id() {
        for application_id in [None, Some(""), Some("fixture-app")] {
            let init = InitPayload {
                account_name: "fixture-woo".into(),
                exchange_name: "woo".into(),
                key: "fixture-key".into(),
                application_id: application_id.map(str::to_owned),
                tealstreet_proxy: Some(true),
                ..InitPayload::default()
            };
            let options = engine_options(&init, false);
            let suffix = options["applicationId"].as_str().unwrap_or("undefined");
            let plan = routing_plan(&init, false).unwrap();
            let relay = reqwest::Url::parse(plan.ws.private.host.as_ref().unwrap()).unwrap();
            assert_eq!(
                relay
                    .query_pairs()
                    .find(|(key, _)| key == "ts-relay")
                    .unwrap()
                    .1,
                format!("wss://wss.woox.io/v2/ws/private/stream/{suffix}")
            );
        }
    }

    #[test]
    fn asterdex_origins_use_existing_hosted_japan_how_route() {
        for testnet in [false, true] {
            let init = InitPayload {
                account_name: "fixture-asterdex".into(),
                exchange_name: "asterdex".into(),
                testnet: Some(testnet),
                tealstreet_proxy: Some(false),
                tealstreet_tunnel: Some(false),
                ..InitPayload::default()
            };
            for public_only in [false, true] {
                let plan = routing_plan(&init, public_only).unwrap();
                assert_eq!(plan.http.mode, safe_cex_native::HttpRouteMode::How);
                assert_eq!(
                    plan.http.tunnel_url,
                    Some(resolve::route_bases().unwrap().tunnel["jp"].clone())
                );
                assert!(plan.http.prefix.is_empty());
                assert!(!plan.http.authorize);
                assert!(plan.http.header_aliases.is_empty());
            }
        }
    }

    #[test]
    fn binanceoptions_hosted_testnet_is_refused_in_plain_words() {
        // Mainnet gains an origin; hosted Options testnet remains deliberately closed.
        let init = InitPayload {
            account_name: "a".into(),
            exchange_name: "binanceoptions".into(),
            testnet: Some(true),
            ..InitPayload::default()
        };
        let refusal = routing_plan(&init, true).unwrap_err();
        assert_eq!(
            refusal,
            "binanceoptions cannot run on the Hosted server. Turn Hosted off to use this account."
        );
    }

    #[test]
    fn binanceoptions_hosted_mainnet_preserves_existing_japan_and_public_routes() {
        let init = InitPayload {
            account_name: "fixture-options".into(),
            exchange_name: "binanceoptions".into(),
            tealstreet_proxy: Some(true),
            tealstreet_tunnel: Some(false),
            ..InitPayload::default()
        };
        let bases = resolve::route_bases().unwrap();
        for public in [false, true] {
            let plan = routing_plan(&init, public).unwrap();
            assert_eq!(plan.http.mode, safe_cex_native::HttpRouteMode::Direct);
            assert_eq!(
                plan.http.prefix,
                if public {
                    &bases.public_proxy
                } else {
                    &bases.private_proxy["jp"]
                }
                .as_str()
            );
            assert!(plan.http.authorize);
            assert!(plan.http.header_aliases.is_empty());
            assert!(plan.http.tunnel_url.is_none());
        }
    }

    #[test]
    fn hosted_hyrotrader_endpoints_are_server_owned_and_testnet_stays_refused() {
        let mut init: InitPayload = serde_json::from_value(json!({
            "exchangeName":"hyrotrader", "accountName":"fixture", "key":"synthetic-key",
            "endpoints":{"rest":"https://client.invalid","publicWs":"wss://client.invalid/public","privateWs":"wss://client.invalid/private"},
            "hyrotrader":{"mode":"demo","production":{"rest":{"livenet":"https://client.invalid"}}}
        })).unwrap();
        let options = engine_options(&init, false);
        assert_eq!(
            options["endpoints"],
            json!({
                "rest":"https://sim-tealstreet.hyro.site",
                "publicWs":"wss://sim-tealstreet.hyro.site/v5/public/linear",
                "privateWs":"wss://sim-tealstreet.hyro.site/v5/private"
            })
        );
        assert!(!options.to_string().contains("client.invalid"));
        assert!(routing_plan(&init, false).is_ok());
        init.testnet = Some(true);
        assert!(engine_options(&init, false).get("endpoints").is_none());
        assert!(routing_plan(&init, false).is_err());
        let other = InitPayload {
            exchange_name: "bybit".into(),
            ..Default::default()
        };
        assert!(engine_options(&other, false).get("endpoints").is_none());
    }

    #[test]
    fn hosted_hyrotrader_uses_the_native_origin_gate() {
        assert_eq!(refuse_unhosted("hyrotrader"), Ok(()));
        assert_eq!(refuse_unhosted("bybit"), Ok(()));
    }

    #[test]
    fn hosted_paper_reaches_only_the_paper_service() {
        const PAPER: &str = "https://paper-tyo.tealstreet.io";
        assert_eq!(refuse_unhosted("paper"), Ok(()));
        assert!(crate::delegated::enabled("paper"));
        assert_eq!(resolve::rest_base_url("paper", false), Ok(PAPER));
        for venue in crate::delegated::enabled_venues() {
            if venue != "paper" {
                assert_ne!(
                    resolve::rest_base_url(&venue, false),
                    Ok(PAPER),
                    "{venue}: a real key must never reach the paper service"
                );
            }
        }
        let plain: InitPayload = serde_json::from_value(json!({
            "accountName":"demo", "exchangeName":"paper", "key":"synthetic-key",
            "endpoints":{"rest":"https://client.invalid"}
        }))
        .unwrap();
        assert_eq!(
            engine_options(&plain, false),
            json!({"brokerAttribution":true,"key":"synthetic-key"})
        );
        // No saved route may put a proxy, tunnel or relay between a demo key and its service.
        let mut routed = plain.clone();
        routed.tealstreet_proxy = Some(true);
        routed.tealstreet_tunnel = Some(true);
        routed.tealstreet_ws_route = Some(true);
        routed.proxy_region = Some("JA".into());
        for public_only in [false, true] {
            let expected = routing_plan(&plain, public_only).unwrap();
            assert_eq!(expected.http.prefix, "");
            assert!(expected.http.tunnel_url.is_none());
            assert!(expected.ws.private.host.is_none());
            assert_eq!(
                serde_json::to_value(routing_plan(&routed, public_only).unwrap()).unwrap(),
                serde_json::to_value(expected).unwrap()
            );
        }
        // The paper service has one network; a testnet flag would name a second account on it.
        routed.testnet = Some(true);
        assert!(routing_plan(&routed, false).is_err());
    }

    #[test]
    fn a_bybit_site_is_refused_outside_the_bybit_family() {
        let site = |venue: &str, site: &str| InitPayload {
            account_name: "a".into(),
            exchange_name: venue.into(),
            key: "k".into(),
            bybit_site_id: Some(site.into()),
            ..InitPayload::default()
        };
        for venue in BYBIT_SITE_VENUES {
            assert_eq!(refuse_misplaced_site(&site(venue, "BRA_BTL")), Ok(()));
        }
        for venue in ["binance", "hyperliquid", "okx"] {
            let refused = prepare(&site(venue, "BRA_BTL"), true, None).err();
            assert_eq!(
                refused.as_deref(),
                Some(format!("bybitSiteId applies only to Bybit accounts, not {venue}").as_str())
            );
            assert_eq!(refuse_misplaced_site(&site(venue, "")), Ok(()));
        }
    }

    #[test]
    fn hosted_lighter_tells_the_engine_its_sockets_are_routed() {
        for (venue, route, expected) in [
            ("lighter", Some(true), Some(true)),
            ("lighter-robinhood", Some(true), Some(true)),
            ("lighter", None, None),
            ("okx", Some(true), None),
        ] {
            let init = InitPayload {
                account_name: "a".into(),
                exchange_name: venue.into(),
                key: "k".into(),
                tealstreet_ws_route: route,
                ..InitPayload::default()
            };
            let options = engine_options(&init, false);
            assert_eq!(
                options["lighterWsRoute"].as_bool(),
                expected,
                "{venue} {route:?}"
            );
        }
    }

    /// Legacy sent Lighter REST through the public CORS proxy; Hosted keeps that, unauthorized.
    #[test]
    fn hosted_lighter_rest_goes_through_the_public_cors_proxy() {
        for (venue, testnet, proxy, expected) in [
            ("lighter", None, None, true),
            ("lighter", None, Some(false), true),
            ("lighter", Some(true), None, true),
            ("lighter-robinhood", None, None, true),
            ("lighter-robinhood", Some(true), None, false),
        ] {
            let init = InitPayload {
                account_name: "a".into(),
                exchange_name: venue.into(),
                key: "k".into(),
                tealstreet_proxy: proxy,
                testnet,
                ..InitPayload::default()
            };
            let plan = routing_plan(&init, false).unwrap();
            let http = serde_json::to_value(&plan).unwrap()["http"].clone();
            let prefix = http["prefix"].as_str().unwrap();
            let label = format!("{venue} {testnet:?} {proxy:?}: {prefix}");
            if expected {
                assert!(prefix.ends_with("/api/public_proxy"), "{label}");
            } else {
                assert_eq!(prefix, "", "{label}");
            }
            assert_eq!(http["authorize"], false, "{venue} {testnet:?} {proxy:?}");
        }
    }

    #[test]
    fn the_brazil_site_routes_to_its_host_and_header() {
        let venue = "bybit";
        let mut inputs = resolve::account_transport(venue, &AccountTransport::default()).unwrap();
        inputs.bybit_site_id = Some("BRA_BTL".into());
        let base = resolve::rest_base_url(venue, false).unwrap();
        let plan =
            resolve::resolve_routing_plan(venue, &inputs, base, Provider::Tealstreet).unwrap();
        let text = serde_json::to_string(&plan).unwrap();
        assert!(text.contains("BRA_BTL"), "{text}");
    }

    #[test]
    fn placed_symbols_keep_only_the_accounts_markets_and_are_capped() {
        let placed = PlacedSymbols::default();
        placed.record(["BTC-USDT-SWAP"]);
        assert!(
            placed.symbols().is_empty(),
            "nothing before markets are known"
        );
        let markets: Vec<String> = (0..MAX_PLACED_SYMBOLS + 10)
            .map(|index| format!("M{index}"))
            .chain(["BTC-USDT-SWAP".into(), "ETH-USDT-SWAP".into()])
            .collect();
        placed.sync_markets(markets.iter());
        placed.record_command(&json!({"op":"placeOrders","orders":[
            {"symbol":"BTC-USDT-SWAP","side":"buy"},
            {"symbol":"JUNK-1","side":"buy"},
            {"symbol":"ETH-USDT-SWAP","side":"sell"},
        ]}));
        placed.record_command(&json!({"op":"cancelSymbolOrders","symbol":"M1"}));
        assert_eq!(placed.symbols(), ["BTC-USDT-SWAP", "ETH-USDT-SWAP"]);
        placed.record(markets.iter().map(String::as_str));
        assert_eq!(placed.symbols().len(), MAX_PLACED_SYMBOLS);
        placed.sync_markets(markets[..3].iter());
        assert!(
            placed
                .symbols()
                .iter()
                .all(|symbol| markets[..3].contains(symbol))
        );
        // A same-size swap: one delisted, one listed.
        let swapped: Vec<String> = vec!["M0".into(), "M1".into(), "NEW-USDT-SWAP".into()];
        placed.record(["M2"]);
        assert!(placed.symbols().contains(&"M2".to_owned()));
        placed.sync_markets(swapped.iter());
        assert!(
            !placed.symbols().contains(&"M2".to_owned()),
            "the delisted symbol is pruned"
        );
        placed.record(["NEW-USDT-SWAP", "M2"]);
        assert!(placed.symbols().contains(&"NEW-USDT-SWAP".to_owned()));
        assert!(!placed.symbols().contains(&"M2".to_owned()));
    }

    #[tokio::test]
    async fn a_public_only_account_carries_and_follows_its_socket_token() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let registry = registry();
                let token = |name: &str| Some((name.to_owned(), now_ms() + 60_000));
                let account = registry
                    .obtain(
                        "u",
                        &init_frame(""),
                        true,
                        1,
                        token("first"),
                        Arc::new(|_| true),
                    )
                    .await
                    .unwrap();
                assert_eq!(account.token.provider()().await.unwrap(), "first");
                let first = account.twap_owner.snapshot();
                account.sign_through_socket(2, Arc::new(|_| true), token("second"));
                assert_eq!(account.token.provider()().await.unwrap(), "second");
                let second = account.twap_owner.snapshot();
                assert_eq!(first.owner_id, "u");
                assert_eq!(second.owner_id, first.owner_id);
                // Same-user handovers stay inside the COSIGNED resume window's generation.
                assert_eq!(second.generation, first.generation);
                account.sign_through_socket(2, Arc::new(|_| true), token("refreshed"));
                assert_eq!(account.twap_owner.snapshot(), first);
                account.sign_through_socket(1, Arc::new(|_| true), token("returned"));
                assert_eq!(account.twap_owner.snapshot(), first);
                registry.dispose(&account, Disposal::SettingsChanged);
            })
            .await;
    }

    #[tokio::test]
    async fn the_proxy_token_refuses_once_expired() {
        let token = ProxyToken::new();
        let provider = token.provider();
        assert!(provider().await.is_err());
        token.set(Some(("t".into(), now_ms() + 60_000)));
        assert_eq!(token.provider()().await.unwrap(), "t");
        token.set(Some(("t".into(), now_ms().saturating_sub(1))));
        assert!(token.provider()().await.is_err());
    }
}

#[cfg(test)]
#[path = "delegated_accounts_tests.rs"]
mod delegated_accounts_tests;

#[cfg(test)]
#[path = "delegated_construction_tests.rs"]
mod delegated_construction_tests;

#[cfg(test)]
#[path = "delegated_retention_tests.rs"]
mod delegated_retention_tests;

#[cfg(test)]
#[path = "delegated_return_tests.rs"]
mod delegated_return_tests;

#[cfg(test)]
mod apply_settings_tests {
    use super::*;

    #[tokio::test]
    async fn apply_settings_retires_even_preconstruction_proofs_without_crossing_users() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let registry = tests::registry();
                let init = InitPayload {
                    account_name: "acct".into(),
                    exchange_name: "bybit".into(),
                    key: "synthetic-settings-key".into(),
                    ..Default::default()
                };
                let proof = registry.probe_permit("u", &init).unwrap();
                let other_user = registry.probe_permit("other", &init).unwrap();
                let attempt = registry
                    .begin_init(
                        "u",
                        &identity::registry_name("u", &init).unwrap(),
                        false,
                        &init.fingerprint(),
                        None,
                    )
                    .unwrap();
                let (mut account, _algos) = tests::held_account_with(
                    Some(SignerLink::new(7, Arc::new(|_| true))),
                    init.fingerprint(),
                );
                Arc::get_mut(&mut account).unwrap().venue = "bybit".into();
                testing::bind_identity(&mut account, &init);
                testing::register(&registry, &account);
                assert!(proof.check("u", &init).is_ok());
                assert!(registry.reset_settings(&account, 7, Arc::new(|_| true)));
                assert!(proof.check("u", &init).is_err());
                assert!(attempt.authority.check().is_err());
                assert!(other_user.check("other", &init).is_ok());
                let replacement = registry.probe_permit("u", &init).unwrap();
                drop(proof);
                drop(attempt);
                assert!(
                    replacement.check("u", &init).is_ok(),
                    "old cleanup cannot retire the new generation"
                );
                drop(replacement);
                drop(other_user);
                assert!(
                    registry.pending_inits.lock().unwrap().is_empty(),
                    "registrations must be reclaimed"
                );
            })
            .await;
    }

    #[tokio::test(start_paused = true)]
    async fn apply_settings_is_required_for_live_and_parked_holders() {
        tokio::task::LocalSet::new()
            .run_until(async {
                for parked in [false, true] {
                    let registry = tests::registry();
                    let init = InitPayload {
                        account_name: "acct".into(),
                        exchange_name: "bitget".into(),
                        key: "synthetic-key".into(),
                        ..Default::default()
                    };
                    let (account, mut algos) = tests::held_account_for_init(
                        Some(SignerLink::new(7, Arc::new(|_| true))),
                        &init,
                    );
                    testing::register(&registry, &account);
                    if parked {
                        registry.park("resume".into(), "u", vec![(account.clone(), 7)]);
                    }
                    let changed = InitPayload {
                        enable_spot_markets: Some(true),
                        ..init.clone()
                    };
                    for holder in [7, 8] {
                        assert!(
                            registry
                                .rebuild_refusal("u", &changed, false, holder)
                                .is_some(),
                            "parked={parked}, holder={holder}"
                        );
                        assert!(
                            registry
                                .obtain("u", &changed, false, holder, None, Arc::new(|_| true))
                                .await
                                .is_err()
                        );
                        let public = InitPayload {
                            public_only: Some(true),
                            ..changed.clone()
                        };
                        assert!(
                            registry
                                .rebuild_refusal("u", &public, true, holder)
                                .is_some(),
                            "public fallback must not bypass an explicit settings action"
                        );
                    }
                    assert!(algos.try_recv().is_err());
                    assert!(account.handle.disposal_cause().is_none());
                    assert!(
                        registry.rebuild_refusal("u", &init, false, 8).is_none(),
                        "identical settings still join"
                    );
                    registry.dispose(&account, Disposal::PageDisposed);
                }
            })
            .await;
    }
}
