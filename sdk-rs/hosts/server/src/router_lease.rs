//! Router ownership assertions and generation-bound account IO authority.
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::Instant;

pub const DEFAULT_LEASE_MS: u64 = 90_000;
pub const CLOCK_SKEW_MS: u64 = 5_000;
pub const MAX_USERS: usize = 256;
const MAX_TRACKED_USERS: usize = 4096;
const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;
const RENEWAL_INTERVAL: Duration = Duration::from_secs(10);
const HEARTBEAT_RATE: f64 = 512.;
// One synchronized renewal for every lease slot, plus the original reconnect burst.
const HEARTBEAT_BURST: usize = MAX_TRACKED_USERS + 1024;
const EXTRA_BURST: f64 = (HEARTBEAT_BURST - MAX_TRACKED_USERS) as f64;
// Reserve capacity for every inventory slot before allocating reconnect traffic.
const EXTRA_RATE: f64 =
    HEARTBEAT_RATE - MAX_TRACKED_USERS as f64 / RENEWAL_INTERVAL.as_secs() as f64;

struct Bucket {
    at: Instant,
    tokens: f64,
}
impl Bucket {
    fn new(tokens: f64) -> Self {
        Self {
            at: Instant::now(),
            tokens,
        }
    }
    fn refill(&mut self, burst: f64, rate: f64) {
        let now = Instant::now();
        self.tokens = (self.tokens + now.duration_since(self.at).as_secs_f64() * rate).min(burst);
        self.at = now;
    }
}

struct HeartbeatBudget {
    renewal_at: Instant,
    extra: Bucket,
}
impl HeartbeatBudget {
    fn new() -> Self {
        Self {
            renewal_at: Instant::now() + RENEWAL_INTERVAL,
            extra: Bucket::new(40.),
        }
    }
    fn allow(&mut self, renewal: bool, shared: &mut Bucket) -> bool {
        if renewal && Instant::now() >= self.renewal_at {
            self.renewal_at = Instant::now() + RENEWAL_INTERVAL;
            return true;
        }
        self.extra.refill(40., 10.);
        if self.extra.tokens < 1. || shared.tokens < 1. {
            return false;
        }
        self.extra.tokens -= 1.;
        shared.tokens -= 1.;
        true
    }
}

#[derive(Debug)]
pub enum HeartbeatError {
    Invalid(&'static str),
    RateLimited,
}

#[derive(Clone, Debug)]
pub struct Config {
    pub box_id: Option<String>,
    pub display_name: Option<String>,
    pub lease_ms: u64,
    pub enforce: bool,
    pub enable_grace_until: Option<u64>,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            box_id: None,
            display_name: None,
            lease_ms: DEFAULT_LEASE_MS,
            enforce: false,
            enable_grace_until: None,
        }
    }
}

impl Config {
    pub fn parse(
        box_id: Option<String>,
        display_name: Option<String>,
        lease_ms: u64,
        enforce: Option<&str>,
        enable_grace_until: Option<&str>,
    ) -> Result<Self, String> {
        let enforce = match enforce {
            None | Some("0") => false,
            Some("1") => true,
            _ => return Err("TEALSTREET_ROUTER_LEASE_ENFORCE must be 0 or 1".into()),
        };
        let enable_grace_until = enable_grace_until
            .map(|value| {
                value.parse::<u64>().ok()
                    .filter(|parsed| value.bytes().all(|b| b.is_ascii_digit()) && *parsed <= MAX_SAFE_INTEGER)
                    .ok_or_else(|| "TEALSTREET_ROUTER_LEASE_ENABLE_GRACE_UNTIL must be a JS-safe Unix-millisecond integer".to_owned())
            }).transpose()?;
        let box_id = box_id.filter(|id| {
            !id.trim().is_empty() && id.len() <= 128 && !id.chars().any(char::is_control)
        });
        if enforce && box_id.is_none() {
            return Err(
                "TEALSTREET_ROUTER_BOX_ID is required when TEALSTREET_ROUTER_LEASE_ENFORCE=1"
                    .into(),
            );
        }
        Ok(Self {
            box_id,
            display_name,
            lease_ms,
            enforce,
            enable_grace_until,
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Heartbeat {
    pub r#box: String,
    pub issued_at: u64,
    pub users: Vec<Assertion>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Assertion {
    pub user_id: String,
    pub owner_epoch: u64,
    pub sequence: u64,
    pub not_after: u64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Ack {
    pub accepted: usize,
    pub untracked: usize,
    pub checked_at: u64,
    pub enforcing: bool,
    pub grace_until: Option<u64>,
    pub boot_id: &'static str,
    /// A partner session's open addresses; never evidence about the lease.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub open_addresses: Vec<String>,
}

struct Grace {
    until: u64,
    deadline: Instant,
}
struct Policy {
    enforce: bool,
    grace: Option<Grace>,
}
impl Policy {
    fn grace_until(&mut self, now: u64) -> Option<u64> {
        if self
            .grace
            .as_ref()
            .is_some_and(|grace| now > grace.until || Instant::now() > grace.deadline)
        {
            self.grace = None;
        }
        self.grace.as_ref().map(|grace| grace.until)
    }
}
struct State {
    heartbeat_budget: HeartbeatBudget,
    accepted: Option<(u64, u64)>,
    prune_after_ms: u64,
    prune_after: Instant,
    not_after: Option<u64>,
    deadline: Option<Instant>,
    generation: u64,
    retired_at: Option<Instant>,
    /// The router was told that nothing ran here, and nothing has since: the lapse that
    /// follows interrupts no job, so it must not pause the TWAPs restored later.
    released_idle: bool,
    fenced: bool,
    permit_issued: bool,
    authority_issued: bool,
}

impl State {
    /// Starts the restore fence, unless the lease ended with nothing running.
    fn retire(&mut self) {
        if !self.released_idle {
            self.retired_at = Some(Instant::now());
        }
    }
}

pub struct User {
    policy: Arc<Mutex<Policy>>,
    state: Mutex<State>,
    clock: Arc<dyn Fn() -> u64 + Send + Sync>,
}

#[derive(Clone)]
pub struct Permit {
    user: Arc<User>,
    generation: u64,
}
impl Permit {
    pub fn restore_generation(&self) -> Option<u64> {
        self.user.restore_generation()
    }
    pub fn allowed(&self) -> bool {
        self.user.allowed(self.generation)
    }
    /// Whether this permit's grant is still the owner's current one, enforced
    /// or only shadowed (`allowed` ignores the generation when not enforced).
    /// The realtime events link attributes positions only to such a grant.
    pub fn current(&self) -> bool {
        self.user.current(self.generation)
    }
    /// Runs `f` while holding this grant's lock, only if the grant is current
    /// and not past its expiry: what `f` commits cannot race a fence, a new
    /// owner epoch or a lapse. `f` must be short and must not take this lock.
    pub fn while_current<R>(&self, f: impl FnOnce() -> R) -> Option<R> {
        self.user.while_current(self.generation, f)
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub enforced: bool,
    pub would_fence: bool,
    pub fenced: bool,
    pub owner_epoch: Option<u64>,
    pub sequence: Option<u64>,
    pub not_after: Option<u64>,
    pub generation: u64,
    pub missing_heartbeat_grace_ms: u64,
}

impl User {
    fn expired(&self, state: &State) -> bool {
        state.not_after.is_none_or(|until| (self.clock)() > until)
            || state.deadline.is_none_or(|until| Instant::now() > until)
    }
    fn observe(&self, policy: &mut Policy, state: &mut State) {
        let missing_grace =
            state.accepted.is_none() && policy.grace_until((self.clock)()).is_some();
        if policy.enforce && !missing_grace && self.expired(state) && !state.fenced {
            state.fenced = true;
            state.generation = state.generation.saturating_add(1);
            state.retire();
        }
    }
    /// An idle-release proof was given. An earlier interruption keeps its own fence.
    pub(crate) fn released_idle(&self) {
        self.state.lock().unwrap().released_idle = true;
    }
    pub fn permit(self: &Arc<Self>) -> Permit {
        let mut policy = self.policy.lock().unwrap();
        let mut state = self.state.lock().unwrap();
        self.observe(&mut policy, &mut state);
        state.permit_issued = true;
        state.released_idle = false;
        state.authority_issued |= !policy.enforce || !state.fenced;
        Permit {
            user: self.clone(),
            generation: state.generation,
        }
    }
    fn allowed(&self, generation: u64) -> bool {
        let mut policy = self.policy.lock().unwrap();
        if !policy.enforce {
            return true;
        }
        let mut state = self.state.lock().unwrap();
        self.observe(&mut policy, &mut state);
        let allowed = !state.fenced && state.generation == generation;
        state.authority_issued |= allowed;
        // An account that still sends was not idle after all.
        state.released_idle &= !allowed;
        allowed
    }
    fn while_current<R>(&self, generation: u64, f: impl FnOnce() -> R) -> Option<R> {
        let mut policy = self.policy.lock().unwrap();
        let mut state = self.state.lock().unwrap();
        self.observe(&mut policy, &mut state);
        (!state.fenced && state.generation == generation && !self.expired(&state)).then(f)
    }
    fn current(&self, generation: u64) -> bool {
        let mut policy = self.policy.lock().unwrap();
        let mut state = self.state.lock().unwrap();
        self.observe(&mut policy, &mut state);
        !state.fenced && state.generation == generation
    }
    fn restore_generation(&self) -> Option<u64> {
        let policy = self.policy.lock().unwrap();
        let state = self.state.lock().unwrap();
        (policy.enforce
            && state
                .retired_at
                .is_some_and(|at| at.elapsed() < crate::interruption::RETENTION))
        .then_some(state.generation)
    }
    pub fn status(&self) -> Status {
        let mut policy = self.policy.lock().unwrap();
        let mut state = self.state.lock().unwrap();
        self.observe(&mut policy, &mut state);
        Status {
            enforced: policy.enforce,
            would_fence: self.expired(&state),
            fenced: policy.enforce && state.fenced,
            owner_epoch: state.accepted.map(|v| v.0),
            sequence: state.accepted.map(|v| v.1),
            not_after: state.not_after,
            generation: state.generation,
            missing_heartbeat_grace_ms: if policy.enforce && state.accepted.is_none() {
                policy.grace.as_ref().map_or(0, |grace| {
                    grace.until.saturating_sub((self.clock)()).min(
                        grace
                            .deadline
                            .saturating_duration_since(Instant::now())
                            .as_millis() as u64,
                    )
                })
            } else {
                0
            },
        }
    }
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Counts {
    pub tracked_users: usize,
    pub fenced_users: usize,
    pub would_fence_users: usize,
    /// Live hosted users whose record would fence; tracked users who left count only above.
    pub live_would_fence_users: usize,
    pub live_users_without_lease: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    router_box_id: Option<String>,
    enforced: bool,
    enable_grace_until: Option<u64>,
    capacity: usize,
    remaining: usize,
    #[serde(flatten)]
    counts: Counts,
    checked_at: u64,
}

pub struct Users {
    config: Config,
    boot_id: &'static str,
    policy: Arc<Mutex<Policy>>,
    entries: Mutex<HashMap<String, Arc<User>>>,
    clock: Arc<dyn Fn() -> u64 + Send + Sync>,
    extra_heartbeats: Mutex<Bucket>,
    /// Where a new record's generation starts: above every dropped record's, so that a
    /// resume acknowledged under an old generation never covers a later interruption.
    next_generation: std::sync::atomic::AtomicU64,
}
impl Users {
    pub fn new(config: Config) -> Self {
        Self::with_clock(config, Arc::new(crate::accounts::now_ms))
    }
    fn with_clock(config: Config, clock: Arc<dyn Fn() -> u64 + Send + Sync>) -> Self {
        let now = clock();
        let grace = config
            .enable_grace_until
            .filter(|until| *until > now)
            .and_then(|until| {
                Instant::now()
                    .checked_add(Duration::from_millis(until - now))
                    .map(|deadline| Grace { until, deadline })
            });
        Self {
            extra_heartbeats: Mutex::new(Bucket::new(EXTRA_BURST)),
            next_generation: Default::default(),
            boot_id: crate::state::boot_id(),
            policy: Arc::new(Mutex::new(Policy {
                enforce: config.enforce,
                grace,
            })),
            config,
            entries: Mutex::default(),
            clock,
        }
    }
    pub fn boot_id(&self) -> &'static str {
        self.boot_id
    }
    pub fn box_id(&self) -> Option<&str> {
        self.config.box_id.as_deref()
    }
    pub fn enforced(&self) -> bool {
        self.policy.lock().unwrap().enforce
    }
    pub fn lookup(&self, user: &str) -> Option<Arc<User>> {
        self.entries.lock().unwrap().get(user).cloned()
    }
    pub fn fenced(&self, user: &str) -> bool {
        if let Some(entry) = self.lookup(user) {
            return entry.status().fenced;
        }
        let full = self.entries.lock().unwrap().len() >= MAX_TRACKED_USERS;
        let mut policy = self.policy.lock().unwrap();
        policy.enforce && (full || policy.grace_until((self.clock)()).is_none())
    }
    pub fn get(&self, user: &str) -> Option<Arc<User>> {
        self.get_with_warning(user, crate::state::Log::warn)
    }
    fn get_with_warning(&self, user: &str, warn: impl FnOnce(&str)) -> Option<Arc<User>> {
        let mut entries = self.entries.lock().unwrap();
        if let Some(entry) = entries.get(user) {
            return Some(entry.clone());
        }
        // Unexpired high-water marks and records used by sockets/accounts stay tracked.
        if entries.len() >= MAX_TRACKED_USERS {
            return None;
        }
        let entry = Arc::new(User {
            policy: self.policy.clone(),
            state: Mutex::new(State {
                heartbeat_budget: HeartbeatBudget::new(),
                accepted: None,
                prune_after_ms: (self.clock)()
                    .saturating_add(self.config.lease_ms / 2 + CLOCK_SKEW_MS),
                prune_after: Instant::now()
                    + Duration::from_millis(self.config.lease_ms / 2 + CLOCK_SKEW_MS),
                not_after: None,
                deadline: None,
                generation: self
                    .next_generation
                    .load(std::sync::atomic::Ordering::Relaxed),
                retired_at: None,
                released_idle: false,
                fenced: false,
                permit_issued: false,
                authority_issued: false,
            }),
            clock: self.clock.clone(),
        });
        entries.insert(user.to_owned(), entry.clone());
        let tracked = entries.len();
        drop(entries);
        // Report a threshold crossing; reclamation makes later crossings possible.
        let crossing = [80, 95]
            .into_iter()
            .find(|percent| tracked == (MAX_TRACKED_USERS * percent).div_ceil(100));
        if let Some(percent) = crossing {
            warn(&format!(
                "router lease inventory reached {percent}% capacity: tracked={tracked} capacity={MAX_TRACKED_USERS} remaining={}; expired idle entries are reclaimed",
                MAX_TRACKED_USERS - tracked,
            ));
        }
        Some(entry)
    }
    pub fn counts(&self, live_users: &HashSet<String>) -> Counts {
        let mut entries = self.entries.lock().unwrap();
        entries.retain(|user, entry| {
            if live_users.contains(user) || Arc::strong_count(entry) > 1 {
                return true;
            }
            let _ = entry.status();
            let state = entry.state.lock().unwrap();
            if state.authority_issued
                && state
                    .retired_at
                    .is_some_and(|at| at.elapsed() < crate::interruption::RETENTION)
            {
                return true;
            }
            // Both clocks must leave the assertion-validity horizon behind. A
            // rollback must not let an older epoch become admissible after pruning.
            let keep = !entry.expired(&state)
                || (self.clock)() <= state.prune_after_ms
                || Instant::now() <= state.prune_after;
            if !keep {
                self.next_generation.fetch_max(
                    state.generation.saturating_add(1),
                    std::sync::atomic::Ordering::Relaxed,
                );
            }
            keep
        });
        let mut counts = Counts {
            tracked_users: entries.len(),
            ..Default::default()
        };
        for entry in entries.values() {
            let status = entry.status();
            counts.fenced_users += usize::from(status.fenced);
            counts.would_fence_users += usize::from(status.would_fence);
        }
        for user in live_users {
            match entries.get(user) {
                Some(entry) => {
                    counts.live_would_fence_users += usize::from(entry.status().would_fence)
                }
                None => counts.live_users_without_lease += 1,
            }
        }
        counts
    }
    pub fn summary(&self, counts: Counts) -> Summary {
        let mut policy = self.policy.lock().unwrap();
        let checked_at = (self.clock)();
        let enable_grace_until = if policy.enforce {
            policy.grace_until(checked_at)
        } else {
            None
        };
        Summary {
            router_box_id: self.config.box_id.clone(),
            enforced: policy.enforce,
            enable_grace_until,
            capacity: MAX_TRACKED_USERS,
            remaining: MAX_TRACKED_USERS.saturating_sub(counts.tracked_users),
            counts,
            checked_at,
        }
    }
    pub fn accept_budgeted(&self, heartbeat: &Heartbeat) -> Result<Ack, HeartbeatError> {
        let mut extra = self.extra_heartbeats.lock().unwrap();
        extra.refill(EXTRA_BURST, EXTRA_RATE);
        self.accept_with_budget(heartbeat, Some(&mut extra))
    }
    pub fn accept(&self, heartbeat: &Heartbeat) -> Result<Ack, &'static str> {
        self.accept_with_budget(heartbeat, None)
            .map_err(|error| match error {
                HeartbeatError::Invalid(reason) => reason,
                HeartbeatError::RateLimited => unreachable!(),
            })
    }
    fn accept_with_budget(
        &self,
        heartbeat: &Heartbeat,
        mut extra: Option<&mut Bucket>,
    ) -> Result<Ack, HeartbeatError> {
        let now = (self.clock)();
        if self.config.box_id.as_deref() != Some(&heartbeat.r#box)
            || heartbeat.r#box.is_empty()
            || now.abs_diff(heartbeat.issued_at) > CLOCK_SKEW_MS
            || heartbeat.users.is_empty()
            || heartbeat.users.len() > MAX_USERS
        {
            return Err(HeartbeatError::Invalid("invalid router heartbeat"));
        }
        let mut names = std::collections::HashSet::new();
        for assertion in &heartbeat.users {
            if assertion.user_id.is_empty()
                || assertion.user_id.len() > 512
                || assertion.user_id.chars().any(char::is_control)
                || !names.insert(&assertion.user_id)
                || assertion.owner_epoch == 0
                || assertion.owner_epoch > MAX_SAFE_INTEGER
                || assertion.sequence == 0
                || assertion.sequence > MAX_SAFE_INTEGER
                || assertion.not_after <= now
                || assertion.not_after <= heartbeat.issued_at
                || assertion.not_after.saturating_sub(heartbeat.issued_at)
                    > self.config.lease_ms / 2
            {
                return Err(HeartbeatError::Invalid("invalid router assertion"));
            }
        }
        let mut accepted = 0;
        let mut untracked = 0;
        let mut limited = 0;
        for assertion in &heartbeat.users {
            if let Some(shared) = extra.as_deref_mut() {
                let allowed = if let Some(entry) = self.lookup(&assertion.user_id) {
                    let mut state = entry.state.lock().unwrap();
                    let renewal = !entry.expired(&state)
                        && !state.fenced
                        && state.accepted.is_some_and(|previous| {
                            (assertion.owner_epoch, assertion.sequence) > previous
                        });
                    state.heartbeat_budget.allow(renewal, shared)
                } else if shared.tokens >= 1. {
                    shared.tokens -= 1.;
                    true
                } else {
                    false
                };
                if !allowed {
                    limited += 1;
                    continue;
                }
            }
            let Some(entry) = self.get(&assertion.user_id) else {
                untracked += 1;
                continue;
            };
            let mut policy = self.policy.lock().unwrap();
            let mut state = entry.state.lock().unwrap();
            if state.accepted.is_some() || state.permit_issued {
                entry.observe(&mut policy, &mut state);
            }
            let incoming = (assertion.owner_epoch, assertion.sequence);
            if state.accepted.is_some_and(|previous| incoming <= previous) {
                continue;
            }
            if state
                .accepted
                .is_some_and(|previous| previous.0 != incoming.0)
                && !state.fenced
            {
                state.generation = state.generation.saturating_add(1);
                state.retire();
            }
            state.accepted = Some(incoming);
            state.prune_after_ms = now.saturating_add(self.config.lease_ms / 2 + CLOCK_SKEW_MS);
            state.prune_after =
                Instant::now() + Duration::from_millis(self.config.lease_ms / 2 + CLOCK_SKEW_MS);
            state.not_after = Some(assertion.not_after);
            state.deadline =
                Some(Instant::now() + Duration::from_millis(assertion.not_after - now));
            state.fenced = false;
            accepted += 1;
        }
        if limited == heartbeat.users.len() {
            return Err(HeartbeatError::RateLimited);
        }
        let mut policy = self.policy.lock().unwrap();
        let checked_at = (self.clock)();
        // Readiness stays conservative for every user until the explicit grace ends.
        let grace_until = if policy.enforce {
            policy.grace_until(checked_at)
        } else {
            None
        };
        Ok(Ack {
            accepted,
            untracked,
            checked_at,
            enforcing: policy.enforce && grace_until.is_none(),
            grace_until,
            boot_id: self.boot_id,
            open_addresses: Vec::new(),
        })
    }
    #[cfg(test)]
    fn enforce(&self, enabled: bool) {
        let mut policy = self.policy.lock().unwrap();
        policy.enforce = enabled;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn probe_at_capacity_a_new_user_ahead_in_a_heartbeat_does_not_block_existing_renewals() {
        let (users, now) = setup(true);
        let at = now.load(Ordering::Relaxed);
        assert_eq!(users.accept(&beat(at, 5, 10)).unwrap().accepted, 1);
        for index in 1..4096 {
            users.get(&format!("user-{index}")).unwrap();
        }
        let assertion = |user: &str, sequence| Assertion {
            user_id: user.into(),
            owner_epoch: 5,
            sequence,
            not_after: at + 45_000,
        };
        let mixed = Heartbeat {
            r#box: "exchange-01".into(),
            issued_at: at,
            users: vec![assertion("brand-new", 1), assertion("u", 11)],
        };
        let result = users.accept(&mixed);
        assert_eq!(
            users.lookup("u").unwrap().status().sequence,
            Some(11),
            "existing user after a new one was not renewed: {:?}",
            result.as_ref().map(|ack| ack.accepted)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn renewed_permit_keeps_the_restore_fence_after_authority_becomes_available() {
        let (users, now) = setup(true);
        let permit = users.get("u").unwrap().permit();
        assert!(!permit.allowed());
        users
            .accept(&beat(now.load(Ordering::Relaxed), 1, 1))
            .unwrap();
        assert!(permit.allowed());
        advance(&now, 50_001).await;
        assert!(!permit.allowed());
        drop(permit);
        assert_eq!(users.counts(&HashSet::new()).tracked_users, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_lease_that_ends_after_an_idle_release_does_not_pause_restores() {
        // (what happens after the proof, whether the next return restores paused)
        for (after, paused) in [("nothing", false), ("send", true), ("return", true)] {
            let (users, now) = setup(true);
            users
                .accept(&beat(now.load(Ordering::Relaxed), 1, 1))
                .unwrap();
            let user = users.get("u").unwrap();
            let permit = user.permit();
            assert!(permit.allowed());
            user.released_idle();
            match after {
                "send" => assert!(permit.allowed()),
                "return" => drop(user.permit()),
                _ => {}
            }
            advance(&now, 50_001).await;
            assert!(user.status().fenced, "the lease itself still ends");
            users
                .accept(&beat(now.load(Ordering::Relaxed), 2, 1))
                .unwrap();
            assert_eq!(
                user.permit().restore_generation().is_some(),
                paused,
                "{after}"
            );
            assert!(!permit.allowed(), "the old authority never comes back");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_dropped_record_never_gives_its_generation_to_a_later_interruption() {
        let (users, now) = setup(true);
        let interrupted = async |epoch| {
            users
                .accept(&beat(now.load(Ordering::Relaxed), epoch, 1))
                .unwrap();
            assert!(users.get("u").unwrap().permit().allowed());
            advance(&now, 50_001).await;
            users
                .accept(&beat(now.load(Ordering::Relaxed), epoch + 1, 1))
                .unwrap();
            users
                .get("u")
                .unwrap()
                .permit()
                .restore_generation()
                .unwrap()
        };
        let first = interrupted(1).await;
        advance(
            &now,
            crate::interruption::RETENTION.as_millis() as u64 + 50_001,
        )
        .await;
        // The first pass sees the last lease end; a day later the record goes.
        users.counts(&HashSet::new());
        advance(
            &now,
            crate::interruption::RETENTION.as_millis() as u64 + 50_001,
        )
        .await;
        assert_eq!(users.counts(&HashSet::new()).tracked_users, 0);
        assert!(interrupted(3).await > first);
    }

    #[tokio::test(start_paused = true)]
    async fn an_idle_release_keeps_the_fence_of_an_earlier_interruption() {
        let (users, now) = setup(true);
        users
            .accept(&beat(now.load(Ordering::Relaxed), 1, 1))
            .unwrap();
        let user = users.get("u").unwrap();
        assert!(user.permit().allowed());
        advance(&now, 50_001).await;
        assert!(user.status().fenced);
        users
            .accept(&beat(now.load(Ordering::Relaxed), 2, 1))
            .unwrap();
        user.released_idle();
        advance(&now, 50_001).await;
        assert!(user.status().fenced);
        assert!(user.permit().restore_generation().is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn grace_admitted_authority_keeps_its_restore_fence_without_a_heartbeat() {
        let (users, now) = setup_with_grace(true, Some(1_090_000));
        let permit = users.get("grace-user").unwrap().permit();
        assert!(permit.allowed());
        advance(&now, 90_001).await;
        assert!(!permit.allowed());
        let generation = permit.restore_generation().unwrap();
        drop(permit);
        assert_eq!(users.counts(&HashSet::new()).tracked_users, 1);
        let returning = users.get("grace-user").unwrap().permit();
        assert_eq!(returning.restore_generation(), Some(generation));
        drop(returning);
        advance(&now, crate::interruption::RETENTION.as_millis() as u64 + 1).await;
        assert_eq!(users.counts(&HashSet::new()).tracked_users, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn pruning_preserves_assertion_horizon_and_restore_fences() {
        let (users, now) = setup(true);
        let at = now.load(Ordering::Relaxed);
        users.accept(&beat(at, 1, 1)).unwrap();
        advance(&now, 45_001).await;
        assert_eq!(users.counts(&HashSet::new()).tracked_users, 1);
        advance(&now, 5_000).await;
        now.store(at, Ordering::Relaxed);
        assert_eq!(
            users.counts(&HashSet::new()).tracked_users,
            1,
            "wall rollback retains the high-water mark"
        );
        now.store(at + 50_001, Ordering::Relaxed);
        assert_eq!(users.counts(&HashSet::new()).tracked_users, 0);

        let at = now.load(Ordering::Relaxed);
        users.accept(&beat(at, 2, 1)).unwrap();
        let permit = users.get("u").unwrap().permit();
        advance(&now, 50_001).await;
        assert!(!permit.allowed());
        drop(permit);
        assert_eq!(
            users.counts(&HashSet::new()).tracked_users,
            1,
            "the 24-hour restore fence is still needed"
        );
        advance(&now, crate::interruption::RETENTION.as_millis() as u64 + 1).await;
        assert_eq!(users.counts(&HashSet::new()).tracked_users, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn expired_idle_inventory_is_reclaimed_but_activity_and_permits_remain() {
        let (users, now) = setup(true);
        let at = now.load(Ordering::Relaxed);
        users.accept(&beat(at, 1, 1)).unwrap();
        let permit = users.get("pending").unwrap().permit();
        users.get("socket").unwrap();
        users.get("resident").unwrap();
        for index in 4..MAX_TRACKED_USERS {
            users
                .get_with_warning(&format!("idle-{index}"), |_| {})
                .unwrap();
        }
        assert!(users.get("new").is_none());
        advance(&now, 150_001).await;
        let active = HashSet::from(["socket".to_owned(), "resident".to_owned()]);
        assert_eq!(users.counts(&active).tracked_users, 3);
        assert!(users.get("new").is_some());
        assert!(!permit.allowed());
        drop(permit);
        advance(&now, 50_001).await;
        assert_eq!(users.counts(&active).tracked_users, 2);
        assert!(users.lookup("u").is_none());
        assert!(
            users.accept(&beat(at, 1, 1)).is_err(),
            "old heartbeat stays expired"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn unknown_fence_checks_match_fresh_entries_without_consuming_capacity() {
        for enforce in [false, true] {
            for grace in [None, Some(1_090_000)] {
                let (users, now) = setup_with_grace(enforce, grace);
                for _ in 0..3 {
                    assert_eq!(users.fenced("viewer"), enforce && grace.is_none());
                }
                assert_eq!(users.counts(&HashSet::new()).tracked_users, 0);
                assert_eq!(
                    users.get("fresh").unwrap().status().fenced,
                    users.fenced("viewer")
                );
                advance(&now, 90_001).await;
                assert_eq!(users.fenced("viewer"), enforce);
                assert_eq!(users.counts(&HashSet::new()).tracked_users, 0);
            }
        }
    }

    #[test]
    fn capacity_refuses_unknown_users_even_during_enable_grace_without_allocating() {
        for enforce in [false, true] {
            let (users, _) = setup_with_grace(enforce, Some(1_090_000));
            for index in 0..4096 {
                users
                    .get_with_warning(&format!("user-{index}"), |_| {})
                    .unwrap();
            }
            assert_eq!(users.fenced("new-viewer"), enforce);
            assert_eq!(users.counts(&HashSet::new()).tracked_users, 4096);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn mixed_heartbeat_reports_overflow_and_renews_existing_users_on_both_sides() {
        let (users, now) = setup(true);
        let at = now.load(Ordering::Relaxed);
        users.accept(&beat(at, 1, 1)).unwrap();
        for index in 1..4096 {
            users
                .get_with_warning(&format!("user-{index}"), |_| {})
                .unwrap();
        }
        advance(&now, 10_000).await;
        let at = now.load(Ordering::Relaxed);
        let assertion = |user: &str, sequence| Assertion {
            user_id: user.into(),
            owner_epoch: 1,
            sequence,
            not_after: at + 45_000,
        };
        let heartbeat = Heartbeat {
            r#box: "exchange-01".into(),
            issued_at: at,
            users: vec![
                assertion("user-1", 1),
                assertion("new", 1),
                assertion("u", 2),
            ],
        };
        let ack = users.accept(&heartbeat).unwrap();
        assert_eq!((ack.accepted, ack.untracked), (2, 1));
        assert!(ack.enforcing);
        assert_eq!(users.accept(&heartbeat).unwrap().untracked, 1);
        assert!(users.lookup("new").is_none());
        advance(&now, 35_001).await;
        for name in ["user-1", "u"] {
            assert!(!users.fenced(name), "renewal was lost for {name}");
        }
        let mut only_new = beat(now.load(Ordering::Relaxed), 1, 1);
        only_new.users[0].user_id = "new".into();
        let ack = users.accept(&only_new).unwrap();
        assert_eq!((ack.accepted, ack.untracked), (0, 1));
    }

    #[test]
    fn status_lookup_never_allocates_and_summary_reports_capacity() {
        for enforce in [false, true] {
            let (users, _) = setup(enforce);
            assert!(users.lookup("unknown").is_none());
            let empty = users.summary(users.counts(&HashSet::new()));
            assert_eq!(empty.capacity, 4096);
            assert_eq!(empty.remaining, 4096);
            assert_eq!(empty.counts.tracked_users, 0);
            let user = users.get("known").unwrap();
            assert!(Arc::ptr_eq(&user, &users.lookup("known").unwrap()));
            for _ in 0..3 {
                assert!(users.lookup("unknown").is_none());
            }
            let summary = users.summary(users.counts(&HashSet::new()));
            assert_eq!(summary.capacity, 4096);
            assert_eq!(summary.remaining, 4095);
            assert_eq!(summary.counts.tracked_users, 1);
        }
    }

    #[test]
    fn inventory_warnings_fire_once_per_crossing_and_high_water_marks_survive_saturation() {
        let (users, now) = setup(true);
        let at = now.load(Ordering::Relaxed);
        assert_eq!(users.accept(&beat(at, 5, 10)).unwrap().accepted, 1);
        let mut warnings = Vec::new();
        for index in 1..4096 {
            let name = format!("user-{index}");
            assert!(
                users
                    .get_with_warning(&name, |message| warnings.push(message.to_owned()))
                    .is_some()
            );
            assert!(
                users
                    .get_with_warning(&name, |_| panic!("existing entry warned twice"))
                    .is_some()
            );
            assert!(users.lookup("untracked").is_none());
        }
        assert_eq!(warnings.len(), 2);
        assert!(warnings[0].contains("80% capacity: tracked=3277 capacity=4096 remaining=819"));
        assert!(warnings[1].contains("95% capacity: tracked=3892 capacity=4096 remaining=204"));
        assert!(warnings.iter().all(|line| !line.contains("user-")));
        assert!(
            users
                .get_with_warning("overflow", |_| panic!("full inventory repeated warning"))
                .is_none()
        );
        let summary = users.summary(users.counts(&HashSet::new()));
        assert_eq!(summary.remaining, 0);
        assert_eq!(summary.counts.tracked_users, 4096);
        assert_eq!(users.accept(&beat(at, 6, 1)).unwrap().accepted, 1);
        assert_eq!(users.accept(&beat(at, 5, 11)).unwrap().accepted, 0);
        assert_eq!(users.lookup("u").unwrap().status().owner_epoch, Some(6));
    }

    #[test]
    fn router_identity_is_separate_from_display_and_required_only_for_enforcement() {
        assert!(
            Config::parse(
                None,
                Some("exchange-01".into()),
                DEFAULT_LEASE_MS,
                Some("1"),
                None
            )
            .is_err()
        );
        let shadow = Config::parse(
            None,
            Some("exchange-01".into()),
            DEFAULT_LEASE_MS,
            None,
            None,
        )
        .unwrap();
        assert!(shadow.box_id.is_none());
        let active = Config::parse(
            Some("01".into()),
            Some("exchange-01".into()),
            DEFAULT_LEASE_MS,
            Some("1"),
            None,
        )
        .unwrap();
        let users = Users::with_clock(active, Arc::new(|| 1_000_000));
        let mut heartbeat = beat(1_000_000, 1, 1);
        assert!(users.accept(&heartbeat).is_err());
        heartbeat.r#box = "01".into();
        assert_eq!(users.accept(&heartbeat).unwrap().accepted, 1);
    }

    fn setup(enforce: bool) -> (Users, Arc<AtomicU64>) {
        setup_with_grace(enforce, None)
    }
    fn setup_with_grace(enforce: bool, until: Option<u64>) -> (Users, Arc<AtomicU64>) {
        let now = Arc::new(AtomicU64::new(1_000_000));
        let clock = now.clone();
        (
            Users::with_clock(
                Config {
                    box_id: Some("exchange-01".into()),
                    enforce,
                    enable_grace_until: until,
                    ..Config::default()
                },
                Arc::new(move || clock.load(Ordering::Relaxed)),
            ),
            now,
        )
    }
    fn beat(now: u64, epoch: u64, sequence: u64) -> Heartbeat {
        Heartbeat {
            r#box: "exchange-01".into(),
            issued_at: now,
            users: vec![Assertion {
                user_id: "u".into(),
                owner_epoch: epoch,
                sequence,
                not_after: now + 45_000,
            }],
        }
    }
    async fn advance(now: &AtomicU64, ms: u64) {
        now.fetch_add(ms, Ordering::Relaxed);
        tokio::time::advance(Duration::from_millis(ms)).await;
    }
    fn ack(users: &Users, now: &AtomicU64, sequence: u64) -> serde_json::Value {
        serde_json::to_value(
            users
                .accept(&beat(now.load(Ordering::Relaxed), 1, sequence))
                .unwrap(),
        )
        .unwrap()
    }
    #[tokio::test(start_paused = true)]
    async fn heartbeat_budget_reserves_every_active_user_under_shared_exhaustion() {
        let (users, now) = setup(true);
        for index in 0..MAX_TRACKED_USERS {
            let mut heartbeat = beat(now.load(Ordering::Relaxed), 1, 1);
            heartbeat.users[0].user_id = format!("user-{index}");
            assert_eq!(users.accept(&heartbeat).unwrap().accepted, 1);
        }
        advance(&now, 10_000).await;
        *users.extra_heartbeats.lock().unwrap() = Bucket::new(0.);
        for index in 0..MAX_TRACKED_USERS {
            let name = format!("user-{index}");
            let user = users.lookup(&name).unwrap();
            let permit = user.permit();
            let generation = user.status().generation;
            let mut heartbeat = beat(now.load(Ordering::Relaxed), 1, 2);
            heartbeat.users[0].user_id = name;
            let ack = users.accept_budgeted(&heartbeat).unwrap();
            assert_eq!(ack.accepted, 1);
            assert!(ack.enforcing && ack.grace_until.is_none());
            assert!(permit.allowed());
            assert_eq!(user.status().generation, generation);
        }
        assert_eq!(users.extra_heartbeats.lock().unwrap().tokens, 0.);
        assert_eq!(EXTRA_RATE + MAX_TRACKED_USERS as f64 / 10., HEARTBEAT_RATE);
    }

    #[tokio::test(start_paused = true)]
    async fn heartbeat_budget_limits_extras_and_never_spends_a_reservation_on_replay() {
        let (users, now) = setup(true);
        let first = beat(now.load(Ordering::Relaxed), 1, 1);
        users.accept_budgeted(&first).unwrap();
        advance(&now, 10_000).await;
        let replay = beat(now.load(Ordering::Relaxed), 1, 1);
        for _ in 0..40 {
            assert_eq!(users.accept_budgeted(&replay).unwrap().accepted, 0);
        }
        assert!(matches!(
            users.accept_budgeted(&replay),
            Err(HeartbeatError::RateLimited)
        ));
        assert!(matches!(
            users.accept_budgeted(&first),
            Err(HeartbeatError::Invalid(_))
        ));
        let newer = beat(now.load(Ordering::Relaxed), 1, 2);
        assert_eq!(users.accept_budgeted(&newer).unwrap().accepted, 1);
        assert!(matches!(
            users.accept_budgeted(&newer),
            Err(HeartbeatError::RateLimited)
        ));
        advance(&now, 46_000).await;
        *users.extra_heartbeats.lock().unwrap() = Bucket::new(0.);
        let expired = beat(now.load(Ordering::Relaxed), 1, 3);
        assert!(matches!(
            users.accept_budgeted(&expired),
            Err(HeartbeatError::RateLimited)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn heartbeat_budget_mixed_batch_keeps_other_users_renewal_and_ack_counts() {
        let (users, now) = setup(true);
        let mut heartbeat = beat(now.load(Ordering::Relaxed), 1, 1);
        heartbeat.users.push(Assertion {
            user_id: "other".into(),
            owner_epoch: 1,
            sequence: 1,
            not_after: heartbeat.users[0].not_after,
        });
        users.accept(&heartbeat).unwrap();
        advance(&now, 10_000).await;
        heartbeat.issued_at = now.load(Ordering::Relaxed);
        for assertion in &mut heartbeat.users {
            assertion.sequence = 2;
            assertion.not_after = heartbeat.issued_at + 45_000;
        }
        let mut first_only = beat(heartbeat.issued_at, 1, 2);
        assert_eq!(users.accept_budgeted(&first_only).unwrap().accepted, 1);
        *users.extra_heartbeats.lock().unwrap() = Bucket::new(0.);
        heartbeat.users[0].sequence = 3;
        let ack = users.accept_budgeted(&heartbeat).unwrap();
        assert_eq!(ack.accepted, 1);
        assert_eq!(ack.untracked, 0);
        assert_eq!(users.lookup("u").unwrap().status().sequence, Some(2));
        assert_eq!(users.lookup("other").unwrap().status().sequence, Some(2));
        first_only.users[0].sequence = 3;
        assert!(matches!(
            users.accept_budgeted(&first_only),
            Err(HeartbeatError::RateLimited)
        ));
        advance(&now, 10_000).await;
        first_only = beat(now.load(Ordering::Relaxed), 1, 3);
        assert_eq!(users.accept_budgeted(&first_only).unwrap().accepted, 1);
    }
    #[tokio::test(start_paused = true)]
    async fn heartbeat_ack_reports_shadow_and_enforces_without_implicit_grace() {
        let (users, now) = setup(false);
        let shadow = ack(&users, &now, 1);
        assert_eq!(shadow["accepted"], 1);
        assert_eq!(shadow["enforcing"], false);
        assert_eq!(shadow["graceUntil"], serde_json::Value::Null);
        assert_eq!(shadow["bootId"], users.boot_id());
        advance(&now, 300_000).await;
        users.enforce(true);
        let active = ack(&users, &now, 2);
        assert_eq!(active["enforcing"], true);
        assert_eq!(active["graceUntil"], serde_json::Value::Null);
        assert_eq!(active["checkedAt"], now.load(Ordering::Relaxed));
        assert!(!users.get("unknown").unwrap().permit().allowed());
        users.enforce(false);
        assert_eq!(ack(&users, &now, 3)["enforcing"], false);
        users.enforce(true);
        assert_eq!(ack(&users, &now, 4)["enforcing"], true);
    }
    #[tokio::test(start_paused = true)]
    async fn heartbeat_ack_preserves_the_explicit_absolute_grace_across_restart() {
        let until = 1_000_000 + DEFAULT_LEASE_MS;
        let (users, now) = setup_with_grace(true, Some(until));
        let first = ack(&users, &now, 1);
        assert_eq!(first["enforcing"], false);
        assert_eq!(first["graceUntil"], until);
        let unknown = users.get("unknown").unwrap().permit();
        assert!(unknown.allowed());
        advance(&now, 1_000).await;
        let clock = now.clone();
        let restarted = Users::with_clock(
            users.config.clone(),
            Arc::new(move || clock.load(Ordering::Relaxed)),
        );
        let within = ack(&restarted, &now, 1);
        assert_eq!(within["enforcing"], false);
        assert_eq!(within["graceUntil"], until);
        assert_eq!(
            restarted
                .get("unknown")
                .unwrap()
                .status()
                .missing_heartbeat_grace_ms,
            DEFAULT_LEASE_MS - 1000
        );
        advance(&now, DEFAULT_LEASE_MS - 1000).await;
        assert_eq!(ack(&restarted, &now, 2)["enforcing"], false);
        advance(&now, 1).await;
        assert_eq!(ack(&restarted, &now, 3)["enforcing"], true);
        assert!(!unknown.allowed());
        let clock = now.clone();
        let past = Users::with_clock(
            users.config.clone(),
            Arc::new(move || clock.load(Ordering::Relaxed)),
        );
        assert!(!past.get("unknown").unwrap().permit().allowed());
        let expired = ack(&past, &now, 1);
        assert_eq!(expired["enforcing"], true);
        assert!(expired["graceUntil"].is_null());
    }
    #[tokio::test(start_paused = true)]
    async fn explicit_grace_expires_on_either_clock_and_never_reopens() {
        let (users, now) = setup_with_grace(true, Some(1_000_000 + DEFAULT_LEASE_MS));
        now.store(1_000_000 + DEFAULT_LEASE_MS + 1, Ordering::Relaxed);
        assert!(!users.get("unknown").unwrap().permit().allowed());
        assert_eq!(ack(&users, &now, 1)["enforcing"], true);
        now.store(1_000_000, Ordering::Relaxed);
        assert_eq!(ack(&users, &now, 2)["enforcing"], true);
        assert!(!users.get("another").unwrap().permit().allowed());
        let (users, now) = setup_with_grace(true, Some(1_000_000 + DEFAULT_LEASE_MS));
        tokio::time::advance(Duration::from_millis(DEFAULT_LEASE_MS + 1)).await;
        assert!(!users.get("unknown").unwrap().permit().allowed());
        assert_eq!(ack(&users, &now, 1)["enforcing"], true);
    }
    #[test]
    fn explicit_grace_environment_is_strict_and_absent_means_none() {
        for invalid in [
            "",
            "-1",
            "+123",
            "1.5",
            " 123",
            "9007199254740992",
            "undefined",
        ] {
            assert!(
                Config::parse(
                    Some("01".into()),
                    None,
                    DEFAULT_LEASE_MS,
                    Some("1"),
                    Some(invalid)
                )
                .is_err()
            );
        }
        let parsed = Config::parse(
            Some("01".into()),
            None,
            DEFAULT_LEASE_MS,
            Some("1"),
            Some("1090000"),
        )
        .unwrap();
        assert_eq!(parsed.enable_grace_until, Some(1_090_000));
        assert_eq!(Config::default().enable_grace_until, None);
    }
    #[tokio::test(start_paused = true)]
    async fn explicit_grace_never_extends_an_already_granted_lease_or_revives_work() {
        let (users, now) = setup_with_grace(true, Some(1_000_000 + DEFAULT_LEASE_MS));
        let unknown = users.get("before-first-heartbeat").unwrap().permit();
        users
            .accept(&beat(now.load(Ordering::Relaxed), 1, 1))
            .unwrap();
        let known = users.get("u").unwrap().permit();
        assert_eq!(known.restore_generation(), None);
        advance(&now, 45_001).await;
        assert!(!known.allowed());
        assert!(unknown.allowed());
        advance(&now, 45_000).await;
        let mut heartbeat = beat(now.load(Ordering::Relaxed), 1, 1);
        heartbeat.users[0].user_id = "before-first-heartbeat".into();
        users.accept(&heartbeat).unwrap();
        assert!(!unknown.allowed());
        assert!(
            users
                .get("before-first-heartbeat")
                .unwrap()
                .permit()
                .allowed()
        );
    }
    #[tokio::test(start_paused = true)]
    async fn heartbeat_ack_is_conservative_for_known_and_new_users_in_a_batch() {
        let (users, now) = setup_with_grace(false, Some(1_000_000 + DEFAULT_LEASE_MS));
        users
            .accept(&beat(now.load(Ordering::Relaxed), 1, 1))
            .unwrap();
        users.enforce(true);
        let mut batch = beat(now.load(Ordering::Relaxed), 1, 2);
        batch.users.push(Assertion {
            user_id: "new-user".into(),
            owner_epoch: 1,
            sequence: 1,
            not_after: batch.issued_at + 45_000,
        });
        let grace = serde_json::to_value(users.accept(&batch).unwrap()).unwrap();
        assert_eq!(grace["accepted"], 2);
        assert_eq!(grace["enforcing"], false);
        assert_eq!(
            grace["graceUntil"],
            now.load(Ordering::Relaxed) + DEFAULT_LEASE_MS
        );
        advance(&now, DEFAULT_LEASE_MS + 1).await;
        batch.issued_at = now.load(Ordering::Relaxed);
        for user in &mut batch.users {
            user.sequence += 1;
            user.not_after = batch.issued_at + 45_000;
        }
        let active = serde_json::to_value(users.accept(&batch).unwrap()).unwrap();
        assert_eq!(active["accepted"], 2);
        assert_eq!(active["enforcing"], true);
        assert_eq!(active["graceUntil"], serde_json::Value::Null);
    }
    #[tokio::test(start_paused = true)]
    async fn summary_counts_use_status_predicate_and_never_create_absent_lease_records() {
        let (users, now) = setup(false);
        let empty = users.get("empty").unwrap();
        users
            .accept(&beat(now.load(Ordering::Relaxed), 1, 1))
            .unwrap();
        let granted = users.get("u").unwrap();
        let departed = users.get("departed").unwrap();
        let live = HashSet::from([
            "u".into(),
            "empty".into(),
            "socket-only".into(),
            "account-only".into(),
        ]);
        let before = users.counts(&live);
        assert_eq!(before.tracked_users, 3);
        assert_eq!(before.fenced_users, 0);
        assert_eq!(
            before.would_fence_users,
            usize::from(empty.status().would_fence)
                + usize::from(granted.status().would_fence)
                + usize::from(departed.status().would_fence)
        );
        assert_eq!(before.would_fence_users, 2);
        assert_eq!(
            before.live_would_fence_users,
            usize::from(empty.status().would_fence) + usize::from(granted.status().would_fence)
        );
        assert_eq!(before.live_would_fence_users, 1);
        assert_eq!(before.live_users_without_lease, 2);
        advance(&now, 45_001).await;
        let after = users.counts(&live);
        assert_eq!(after.would_fence_users, 3);
        assert_eq!(
            after.live_would_fence_users, 2,
            "the departed record is not live"
        );
        assert_eq!(after.fenced_users, 0);
        assert_eq!(after.tracked_users, 3);
        assert_eq!(after.live_users_without_lease, 2);
    }
    #[tokio::test(start_paused = true)]
    async fn summary_counts_include_monotonic_expiry_after_wall_rollback_and_actual_fences() {
        for enforce in [false, true] {
            let (users, now) = setup(enforce);
            users
                .accept(&beat(now.load(Ordering::Relaxed), 1, 1))
                .unwrap();
            let granted = users.get("u").unwrap();
            now.fetch_sub(20_000, Ordering::Relaxed);
            tokio::time::advance(Duration::from_millis(DEFAULT_LEASE_MS + 1)).await;
            let counts = users.counts(&HashSet::new());
            assert_eq!(counts.tracked_users, 1);
            assert_eq!(counts.would_fence_users, 1);
            assert_eq!(
                counts.would_fence_users,
                usize::from(granted.status().would_fence)
            );
            assert_eq!(counts.fenced_users, usize::from(enforce));
            assert_eq!(counts.live_users_without_lease, 0);
        }
    }
    #[tokio::test(start_paused = true)]
    async fn summary_default_deny_counts_unknown_users_without_creating_records() {
        for until in [None, Some(999_999)] {
            let (users, now) = setup_with_grace(true, until);
            let tracked = users.get("u").unwrap();
            let live = HashSet::from(["u".into(), "socket-only".into()]);
            let summary = users.summary(users.counts(&live));
            assert!(summary.enforced);
            assert_eq!(summary.enable_grace_until, None);
            assert_eq!(summary.counts.tracked_users, 1);
            assert_eq!(summary.counts.fenced_users, 1);
            assert_eq!(summary.counts.would_fence_users, 1);
            assert_eq!(summary.counts.live_users_without_lease, 1);
            assert!(!tracked.permit().allowed());
            assert_eq!(ack(&users, &now, 1)["enforcing"], true);
            let renewed = users.summary(users.counts(&live));
            assert_eq!(renewed.counts.fenced_users, 0);
            assert_eq!(renewed.counts.would_fence_users, 0);
            assert_eq!(renewed.counts.tracked_users, 1);
            assert_eq!(renewed.counts.live_users_without_lease, 1);
        }
    }
    #[tokio::test(start_paused = true)]
    async fn summary_explicit_grace_matches_ack_and_does_not_extend_on_restart() {
        let until = 1_000_000 + DEFAULT_LEASE_MS;
        let (users, now) = setup_with_grace(true, Some(until));
        users.get("unknown").unwrap();
        let summary = users.summary(users.counts(&HashSet::new()));
        assert!(summary.enforced);
        assert_eq!(summary.enable_grace_until, Some(until));
        assert_eq!(summary.counts.would_fence_users, 1);
        assert_eq!(summary.counts.fenced_users, 0);
        assert_eq!(ack(&users, &now, 1)["graceUntil"], until);
        advance(&now, 1_000).await;
        let clock = now.clone();
        let restarted = Users::with_clock(
            users.config.clone(),
            Arc::new(move || clock.load(Ordering::Relaxed)),
        );
        let _live_user = restarted.get("unknown").unwrap();
        let summary = restarted.summary(restarted.counts(&HashSet::new()));
        assert_eq!(summary.enable_grace_until, Some(until));
        assert_eq!(summary.counts.fenced_users, 0);
        advance(&now, DEFAULT_LEASE_MS).await;
        let summary = restarted.summary(restarted.counts(&HashSet::new()));
        assert_eq!(summary.enable_grace_until, None);
        assert_eq!(summary.counts.fenced_users, 1);
        assert_eq!(summary.counts.would_fence_users, 1);
        assert!(ack(&restarted, &now, 1)["graceUntil"].is_null());
    }
    #[tokio::test(start_paused = true)]
    async fn summary_grace_metadata_is_shadow_safe_and_expiry_never_reopens() {
        let until = 1_000_000 + DEFAULT_LEASE_MS;
        let (shadow, _) = setup_with_grace(false, Some(until));
        assert_eq!(shadow.summary(Counts::default()).enable_grace_until, None);
        for monotonic in [false, true] {
            let (users, now) = setup_with_grace(true, Some(until));
            users.get("unknown").unwrap();
            if monotonic {
                tokio::time::advance(Duration::from_millis(DEFAULT_LEASE_MS + 1)).await;
            } else {
                now.store(until + 1, Ordering::Relaxed);
            }
            assert_eq!(users.summary(Counts::default()).enable_grace_until, None);
            now.store(1_000_000, Ordering::Relaxed);
            let summary = users.summary(users.counts(&HashSet::new()));
            assert_eq!(summary.enable_grace_until, None);
            assert_eq!(summary.counts.fenced_users, 1);
            assert_eq!(summary.counts.would_fence_users, 1);
        }
    }
    #[tokio::test(start_paused = true)]
    async fn accepted_lease_fences_at_its_half_window_and_old_permits_never_revive() {
        let (users, now) = setup(true);
        users
            .accept(&beat(now.load(Ordering::Relaxed), 1, 1))
            .unwrap();
        let user = users.get("u").unwrap();
        let before = user.permit();
        advance(&now, 45_000).await;
        assert!(before.allowed());
        advance(&now, 1).await;
        assert!(!before.allowed());
        assert!(user.status().fenced);
        users
            .accept(&beat(now.load(Ordering::Relaxed), 1, 2))
            .unwrap();
        assert!(!user.status().fenced);
        assert!(user.permit().allowed());
        assert!(!before.allowed());
        assert!(!users.get("other").unwrap().status().owner_epoch.is_some());
    }
    #[tokio::test(start_paused = true)]
    async fn same_box_restore_generation_expires_after_one_day_without_changing_io_authority() {
        let (users, now) = setup(true);
        users
            .accept(&beat(now.load(Ordering::Relaxed), 1, 1))
            .unwrap();
        advance(&now, 45_001).await;
        assert!(users.get("u").unwrap().status().fenced);
        users
            .accept(&beat(now.load(Ordering::Relaxed), 1, 2))
            .unwrap();
        let permit = users.get("u").unwrap().permit();
        assert_eq!(permit.restore_generation(), Some(1));
        tokio::time::advance(crate::interruption::RETENTION).await;
        assert_eq!(permit.restore_generation(), None);
    }

    #[tokio::test(start_paused = true)]
    async fn regular_contact_keeps_a_live_generation_and_parked_users_are_explicit() {
        let (users, now) = setup(true);
        users
            .accept(&beat(now.load(Ordering::Relaxed), 1, 1))
            .unwrap();
        let user = users.get("u").unwrap();
        let permit = user.permit();
        for sequence in 2..=21 {
            users
                .accept(&beat(now.load(Ordering::Relaxed), 1, sequence))
                .unwrap();
            advance(&now, 10_000).await;
            assert!(permit.allowed());
        }
        assert!(users.get("other").unwrap().status().fenced);
    }
    #[tokio::test(start_paused = true)]
    async fn shadow_never_gates_and_enabling_without_an_explicit_deadline_fences() {
        let (users, now) = setup(false);
        let user = users.get("u").unwrap();
        let permit = user.permit();
        advance(&now, 300_000).await;
        assert!(user.status().would_fence);
        assert!(!user.status().fenced);
        assert!(permit.allowed());
        users.enforce(true);
        assert!(!permit.allowed());
    }
    #[tokio::test(start_paused = true)]
    async fn rejected_replays_and_clocks_cannot_extend_not_after() {
        let (users, now) = setup(true);
        let start = now.load(Ordering::Relaxed);
        let first = beat(start, 2, 3);
        users.accept(&first).unwrap();
        let user = users.get("u").unwrap();
        let mut old = beat(start, 1, 100);
        assert_eq!(users.accept(&old).unwrap().accepted, 0);
        old.users[0].owner_epoch = 2;
        old.users[0].sequence = 2;
        assert_eq!(users.accept(&old).unwrap().accepted, 0);
        old.users[0].sequence = 3;
        assert_eq!(users.accept(&old).unwrap().accepted, 0);
        assert_eq!(user.status().not_after, Some(start + 45_000));
        now.store(start - 10_000, Ordering::Relaxed);
        assert!(users.accept(&beat(start, 3, 1)).is_err());
        tokio::time::advance(Duration::from_millis(45_001)).await;
        assert!(!user.permit().allowed());
    }
    #[tokio::test(start_paused = true)]
    async fn wrong_box_future_stale_and_overlong_assertions_fail_closed() {
        let (users, now) = setup(true);
        let start = now.load(Ordering::Relaxed);
        let mut heartbeat = beat(start, 1, 1);
        heartbeat.r#box = "exchange-02".into();
        assert!(users.accept(&heartbeat).is_err());
        heartbeat.r#box = "exchange-01".into();
        heartbeat.issued_at = start + CLOCK_SKEW_MS + 1;
        assert!(users.accept(&heartbeat).is_err());
        heartbeat.issued_at = start - CLOCK_SKEW_MS - 1;
        assert!(users.accept(&heartbeat).is_err());
        heartbeat.issued_at = start;
        heartbeat.users[0].not_after += 1;
        assert!(users.accept(&heartbeat).is_err());
        assert_eq!(users.get("u").unwrap().status().owner_epoch, None);
    }
    #[tokio::test(start_paused = true)]
    async fn review_enforcing_ack_fences_every_named_user_even_after_wall_rollback() {
        let (users, now) = setup(true);
        advance(&now, DEFAULT_LEASE_MS + 1).await;
        let mut heartbeat = beat(now.load(Ordering::Relaxed), 1, 1);
        heartbeat.users.push(Assertion {
            user_id: "second".into(),
            owner_epoch: 1,
            sequence: 1,
            not_after: heartbeat.users[0].not_after,
        });
        let ack = users.accept(&heartbeat).unwrap();
        assert!(ack.enforcing);
        assert!(ack.grace_until.is_none());
        let first = users.get("u").unwrap().permit();
        let second = users.get("second").unwrap().permit();
        assert!(first.allowed() && second.allowed());
        now.fetch_sub(20_000, Ordering::Relaxed);
        tokio::time::advance(Duration::from_millis(45_001)).await;
        assert!(!first.allowed() && !second.allowed());
        assert!(!users.get("never-heartbeated").unwrap().permit().allowed());
    }

    #[tokio::test(start_paused = true)]
    async fn review_true_ack_cannot_authorize_takeover_while_restarted_old_box_allows_io() {
        let (users, now) = setup(true);
        advance(&now, DEFAULT_LEASE_MS + 1).await;
        let heartbeat = beat(now.load(Ordering::Relaxed), 1, 1);
        let not_after = heartbeat.users[0].not_after;
        let ack = users.accept(&heartbeat).unwrap();
        assert!(ack.enforcing);
        assert!(ack.grace_until.is_none());
        let old_process_permit = users.get("u").unwrap().permit();
        advance(&now, 1_000).await;
        let clock = now.clone();
        let restarted = Users::with_clock(
            users.config.clone(),
            Arc::new(move || clock.load(Ordering::Relaxed)),
        );
        let restarted_old_box = restarted.get("u").unwrap();
        let reconnect_permit = restarted_old_box.permit();
        assert!(
            !reconnect_permit.allowed(),
            "restart without an explicit grace must refuse IO immediately"
        );
        advance(&now, 49_001).await;
        assert!(now.load(Ordering::Relaxed) > not_after + CLOCK_SKEW_MS);
        assert!(
            !old_process_permit.allowed(),
            "same-process control must fence"
        );
        assert_eq!(restarted_old_box.status().missing_heartbeat_grace_ms, 0);
        assert!(
            !reconnect_permit.allowed(),
            "previous true ACK cannot authorize no-proof takeover while restarted source still admits native IO"
        );
    }
}
