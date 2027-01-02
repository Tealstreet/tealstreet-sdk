//! The box's transition outbox (REALTIME_EVENTS_v1 §7): every transition and
//! `epoch` frame waits here until the hub acks or refuses its id, and goes to
//! the hub on the event link in the order it was queued. Transitions keep the
//! old host-notification bounds and priority eviction, with live-only kinds
//! ranked lowest; each one lost is named in its epoch's `gap`. `epoch` frames
//! sit outside those caps, at most a start, the newest list and an end per
//! epoch. T1 rides a transition only under a live `kinds` lease asking for it.
use super::interest::Gaps;
use std::any::Any;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tealstreet_events::v1::{
    AUTO_STOP_PAST_MAX_LOSS_REASONS, AUTO_STOP_UNCONFIRMED, AccountBody, AccountEventV1,
    AccountKind, AccountRef, BoxFrame, EpochEnd, EpochJob, Interest, InterestTarget, LinkEpoch,
    LinkRefusal, MAX_EVENTS_PER_FRAME, PositionVerb, Stream, T1, event_id,
};
use tokio::time::Instant;

/// Total queued transitions; eviction stays within the incoming user.
pub const MAX_OUTBOX: usize = 1000;
/// Eight accounts can retain sixteen fill notices and three lifecycle notices each.
pub const MAX_USER_OUTBOX: usize = 200;
/// Epochs with unacked frames; a resident past this starts no epoch.
pub const MAX_EPOCHS: usize = 4096;
/// T1 `kinds` leases one box keeps; more are ignored.
pub const MAX_T1_LEASES: usize = 16_384;

/// The eviction rank: a full queue evicts the lowest first (§7).
fn rank(body: &AccountBody) -> u8 {
    let priority = match body {
        AccountBody::Shutdown { .. }
        | AccountBody::ShutdownWarning { .. }
        | AccountBody::AlgoStopped { .. }
        | AccountBody::AccountKeyRefused { .. }
        | AccountBody::StopRefused { .. }
        | AccountBody::RiskAutoStopFailed { .. }
        // a dropped all-clear would leave the trader believing Auto SL is still paused
        | AccountBody::RiskAutoStopPaused { .. }
        | AccountBody::RiskAutoStopResumed { .. } => true,
        AccountBody::PositionChanged { t0, .. } => t0.verb == PositionVerb::Liquidated,
        _ => false,
    };
    match body {
        _ if !body.is_stored() => 0,
        AccountBody::Fill { .. } => 1,
        _ if priority => 3,
        _ => 2,
    }
}
const PRIORITY: u8 = 3;

/// Drops a T1 section nobody asked for; one asked for but not captured reads null.
fn tier(body: &mut AccountBody, wanted: bool) {
    fn set<T>(t1: &mut T1<T>, wanted: bool) {
        match (wanted, t1.is_absent()) {
            (false, _) => *t1 = T1::Absent,
            (true, true) => *t1 = T1::NotCaptured,
            (true, false) => {}
        }
    }
    match body {
        AccountBody::Fill { t1, .. } => set(t1, wanted),
        AccountBody::OrderAccepted { t1, .. } | AccountBody::OrderRejected { t1, .. } => {
            set(t1, wanted)
        }
        AccountBody::PositionChanged { t1, .. } => set(t1, wanted),
        AccountBody::Positions { t1, .. } => set(t1, wanted),
        AccountBody::Account { t1, .. } => set(t1, wanted),
        AccountBody::Algos { t1, .. } => set(t1, wanted),
        AccountBody::AlgoStarted { t1, .. } => set(t1, wanted),
        AccountBody::AlgoStopped { t1, .. } => set(t1, wanted),
        AccountBody::RiskAutoStopFailed { t1, .. } => set(t1, wanted),
        AccountBody::RiskGateRefused { t1, .. } => set(t1, wanted),
        AccountBody::OrderCancelled { .. }
        | AccountBody::RiskAutoStopPaused { .. }
        | AccountBody::RiskAutoStopResumed { .. }
        | AccountBody::AccountKeyRefused { .. }
        | AccountBody::ShutdownWarning { .. }
        | AccountBody::Shutdown { .. }
        | AccountBody::TriggerExecuted { .. }
        | AccountBody::TriggerRefused { .. }
        | AccountBody::AlertFired { .. }
        | AccountBody::StopRefused { .. }
        | AccountBody::Unknown => {}
    }
}

struct Queued {
    order: u64,
    rank: u8,
    event: AccountEventV1,
    sent: bool,
}

/// A hub older than the three reasons of TEAL-1080 refuses them: the trader still hears, under the reason
/// every hub knows. Its stream `seq` stays, since the hub recorded nothing under it. False for any
/// other event, this one's second refusal included.
fn in_known_words(event: &mut AccountEventV1) -> bool {
    let AccountBody::RiskAutoStopFailed { t0, .. } = &mut event.body else {
        return false;
    };
    if !AUTO_STOP_PAST_MAX_LOSS_REASONS.contains(&t0.reason.as_str()) {
        return false;
    }
    t0.reason = AUTO_STOP_UNCONFIRMED.to_owned();
    t0.still_open = false;
    t0.position = None;
    let digest = event
        .meta
        .account
        .as_ref()
        .map_or("", |a| a.digest.as_str());
    event.meta.id = event_id(
        &event.owner,
        digest,
        AccountKind::RiskAutoStopFailed,
        &event.meta.id,
    );
    true
}

#[derive(Default)]
struct Queue {
    items: VecDeque<Queued>,
    dropped: u64,
}

impl Queue {
    /// Queues `item`, or returns what was lost for it: an evicted item, or the
    /// arrival itself when nothing it may evict is queued.
    fn push(&mut self, item: Queued) -> Option<Queued> {
        let owner = item.event.owner.clone();
        let user_full = self.user_len(&owner) >= MAX_USER_OUTBOX;
        if !user_full && self.items.len() < MAX_OUTBOX {
            self.items.push_back(item);
            return None;
        }
        self.dropped += 1;
        let priority = item.rank == PRIORITY;
        let victim = self.user_victim(&owner, item.rank).or_else(|| {
            (priority && !user_full)
                .then(|| self.any_victim())
                .flatten()
        });
        let victim = match victim {
            Some(index) => index,
            None if !priority => return Some(item),
            None => match self
                .items
                .iter()
                .position(|queued| queued.event.owner == owner)
            {
                Some(index) => index,
                None => return Some(item),
            },
        };
        let lost = self.items.remove(victim);
        self.items.push_back(item);
        lost
    }

    /// The user's oldest live-only event, then (for a stored arrival) fill,
    /// then other non-priority event.
    fn user_victim(&self, owner: &str, rank: u8) -> Option<usize> {
        let ceiling = if rank == 0 { 0 } else { PRIORITY - 1 };
        (0..=ceiling).find_map(|victim| {
            self.items
                .iter()
                .position(|queued| queued.event.owner == owner && queued.rank == victim)
        })
    }

    fn any_victim(&self) -> Option<usize> {
        (0..PRIORITY).find_map(|victim| self.items.iter().position(|queued| queued.rank == victim))
    }

    fn user_len(&self, owner: &str) -> usize {
        self.items
            .iter()
            .filter(|queued| queued.event.owner == owner)
            .count()
    }
}

struct PendingFrame {
    order: u64,
    frame: LinkEpoch,
    sent: bool,
}

struct EpochState {
    owner: String,
    account: AccountRef,
    owner_epoch: Option<u64>,
    started: u64,
    seq: u64,
    revision: u64,
    listed: Vec<EpochJob>,
    ended: bool,
    frames: Vec<PendingFrame>,
}

/// The resident an account's current epoch belongs to.
struct Resident {
    identity: Weak<dyn Any + Send + Sync>,
    generation: u64,
    epoch: String,
}

struct T1Lease {
    kinds: HashSet<AccountKind>,
    expires: Instant,
}

#[derive(Default)]
struct State {
    queue: Queue,
    epochs: HashMap<String, EpochState>,
    /// By (owner, account digest).
    residents: HashMap<(String, String), Resident>,
    gaps: Gaps,
    t1: HashMap<(String, Option<String>), T1Lease>,
    next_order: u64,
    next_epoch: u64,
}

impl State {
    fn order(&mut self) -> u64 {
        self.next_order += 1;
        self.next_order
    }

    fn t1_wanted(&mut self, owner: &str, digest: Option<&str>, kind: AccountKind) -> bool {
        let now = Instant::now();
        self.t1.retain(|_, lease| lease.expires > now);
        self.t1.iter().any(|((o, account), lease)| {
            o == owner
                && account
                    .as_deref()
                    .is_none_or(|account| Some(account) == digest)
                && lease.kinds.contains(&kind)
        })
    }

    fn lost(&mut self, lost: Queued) {
        let event = lost.event;
        let (Some(account), Some(stream)) = (event.meta.account, event.meta.stream) else {
            return;
        };
        let (Some(epoch), Some(seq)) = (stream.epoch, stream.seq) else {
            return;
        };
        if !self
            .gaps
            .report(&event.owner, account, &epoch, seq, seq, "outboxEvicted")
        {
            crate::state::Log::warn("event outbox: an evicted transition could not be named");
        }
    }

    fn idle(&self) -> bool {
        self.queue.items.is_empty() && self.epochs.values().all(|state| state.frames.is_empty())
    }
}

/// The outbox the box's producers write and the event link drains.
pub struct Outbox {
    prefix: String,
    state: Mutex<State>,
    /// The stops this box's residents place (TEAL-1248).
    pub(super) writers: super::writers::Writers,
    /// Something new to send.
    pub(crate) wake: tokio::sync::Notify,
    /// Something was retired.
    settled: tokio::sync::Notify,
    /// §10.4 replay windows the hub asked for, for the router.
    pub(crate) replays: super::replay::Requests,
}

impl Outbox {
    pub fn new(box_id: &str) -> Arc<Self> {
        Arc::new(Self {
            prefix: format!("{box_id}:{}", crate::state::boot_id()),
            state: Mutex::default(),
            writers: Default::default(),
            wake: tokio::sync::Notify::new(),
            settled: tokio::sync::Notify::new(),
            replays: Default::default(),
        })
    }

    /// The resident's epoch (§6.4): the same while `identity` (the account
    /// object) and its signing `generation` stay, a new one otherwise, whose
    /// start frame lists `jobs` (for an in-place upgrade, the jobs it adopts).
    /// `None` when the epoch table is full.
    pub fn resident(
        &self,
        owner: &str,
        account: AccountRef,
        identity: &Arc<dyn Any + Send + Sync>,
        generation: u64,
        owner_epoch: Option<u64>,
        jobs: impl FnOnce() -> Vec<EpochJob>,
    ) -> Option<String> {
        let key = (owner.to_owned(), account.digest.clone());
        let mut state = self.state.lock().unwrap();
        if let Some(resident) = state.residents.get(&key)
            && same(&resident.identity, identity)
            && resident.generation == generation
        {
            return Some(resident.epoch.clone());
        }
        state
            .residents
            .retain(|_, resident| resident.identity.strong_count() > 0);
        if state.epochs.len() >= MAX_EPOCHS {
            // Epochs no live resident names and with nothing left to send: their
            // ends never came (the hub reads them at the next `hello`).
            let live: HashSet<String> = state
                .residents
                .values()
                .map(|resident| resident.epoch.clone())
                .collect();
            state
                .epochs
                .retain(|epoch, current| live.contains(epoch) || !current.frames.is_empty());
        }
        if state.epochs.len() >= MAX_EPOCHS {
            crate::state::Log::warn("event outbox: epoch table full; resident starts no epoch");
            return None;
        }
        state.next_epoch += 1;
        let epoch = format!("{}:{}", self.prefix, state.next_epoch);
        let started = crate::accounts::now_ms();
        let listed = with_venue(jobs(), &account.venue);
        let frame = LinkEpoch::running(
            owner,
            account.clone(),
            &epoch,
            owner_epoch,
            1,
            started,
            listed.clone(),
        );
        let order = state.order();
        state.epochs.insert(
            epoch.clone(),
            EpochState {
                owner: owner.to_owned(),
                account,
                owner_epoch,
                started,
                seq: 0,
                revision: 1,
                listed,
                ended: false,
                frames: vec![PendingFrame {
                    order,
                    frame,
                    sent: false,
                }],
            },
        );
        state.residents.insert(
            key,
            Resident {
                identity: Arc::downgrade(identity),
                generation,
                epoch: epoch.clone(),
            },
        );
        drop(state);
        self.wake.notify_one();
        Some(epoch)
    }

    /// The current resident's epoch, without starting one.
    pub fn lookup(
        &self,
        owner: &str,
        digest: &str,
        identity: &Arc<dyn Any + Send + Sync>,
        generation: u64,
    ) -> Option<String> {
        let state = self.state.lock().unwrap();
        state
            .residents
            .get(&(owner.to_owned(), digest.to_owned()))
            .filter(|resident| {
                same(&resident.identity, identity) && resident.generation == generation
            })
            .map(|resident| resident.epoch.clone())
    }

    /// The epoch's running jobs changed: a newer list replaces an unsent or
    /// unacked older one (never the start). Nothing follows an end.
    pub fn list(&self, epoch: &str, jobs: Vec<EpochJob>) {
        let mut state = self.state.lock().unwrap();
        let order = state.order();
        let Some(current) = state.epochs.get_mut(epoch) else {
            return;
        };
        let jobs = with_venue(jobs, &current.account.venue);
        if current.ended || current.listed == jobs {
            return;
        }
        current.revision += 1;
        current.listed = jobs.clone();
        let frame = LinkEpoch::running(
            &current.owner,
            current.account.clone(),
            epoch,
            current.owner_epoch,
            current.revision,
            current.started,
            jobs,
        );
        current.frames.retain(|pending| pending.frame.revision == 1);
        current.frames.push(PendingFrame {
            order,
            frame,
            sent: false,
        });
        drop(state);
        self.wake.notify_one();
    }

    /// The epoch ended (§7's table): once, after its last transitions.
    pub fn end(&self, epoch: &str, end: EpochEnd, jobs: Vec<EpochJob>, ended_at: u64) {
        let mut state = self.state.lock().unwrap();
        let order = state.order();
        let Some(current) = state.epochs.get_mut(epoch) else {
            return;
        };
        if current.ended {
            return;
        }
        current.ended = true;
        current.revision += 1;
        let jobs = with_venue(jobs, &current.account.venue);
        let frame = LinkEpoch::running(
            &current.owner,
            current.account.clone(),
            epoch,
            current.owner_epoch,
            current.revision - 1,
            current.started,
            Vec::new(),
        )
        .ended(current.revision, ended_at, end, jobs);
        current.frames.push(PendingFrame {
            order,
            frame,
            sent: false,
        });
        drop(state);
        self.wake.notify_one();
    }

    /// Queues one transition under `epoch` (its `seq` is taken here) with T1
    /// only if a live lease asks for it. An invalid one is dropped first.
    pub fn push(&self, mut event: AccountEventV1, epoch: Option<&str>) {
        let mut state = self.state.lock().unwrap();
        if let Some(kind) = event.body.kind() {
            let digest = event.meta.account.as_ref().map(|a| a.digest.clone());
            let wanted = state.t1_wanted(&event.owner, digest.as_deref(), kind);
            tier(&mut event.body, wanted);
        }
        event.meta.stream = None;
        let frame = BoxFrame::Events {
            events: vec![event],
        };
        if let Err(why) = frame.validate() {
            crate::state::Log::warn(&format!(
                "event outbox: transition not sent ({why:?}): {frame:?}"
            ));
            return;
        }
        let BoxFrame::Events { mut events } = frame else {
            unreachable!("built above")
        };
        let mut event = events.remove(0);
        if let Some(current) = epoch.and_then(|epoch| state.epochs.get_mut(epoch)) {
            current.seq += 1;
            event.meta.stream = Some(Stream {
                epoch: epoch.map(str::to_owned),
                owner_epoch: current.owner_epoch,
                seq: Some(current.seq),
                as_of_seq: None,
            });
        }
        let order = state.order();
        let rank = rank(&event.body);
        if let Some(lost) = state.queue.push(Queued {
            order,
            rank,
            event,
            sent: false,
        }) {
            state.lost(lost);
        }
        let dropped = std::mem::take(&mut state.queue.dropped);
        drop(state);
        if dropped > 0 {
            crate::state::Log::warn(&format!("event outbox full; dropped {dropped}"));
        }
        self.wake.notify_one();
    }

    /// A `kinds` lease (§6.5): T1 for those kinds while it lives; 0 or
    /// `t1: false` withdraws it.
    pub fn apply_interest(&self, interest: &Interest, received: Instant) -> bool {
        let InterestTarget::Kinds(kinds) = &interest.target else {
            return false;
        };
        let key = (interest.owner.clone(), interest.account.clone());
        let mut state = self.state.lock().unwrap();
        state.t1.retain(|_, lease| lease.expires > received);
        if interest.lease_ms == 0 || !interest.t1 {
            state.t1.remove(&key);
            return true;
        }
        if !state.t1.contains_key(&key) && state.t1.len() >= MAX_T1_LEASES {
            return false;
        }
        state.t1.insert(
            key,
            T1Lease {
                kinds: kinds.iter().copied().collect(),
                expires: received + Duration::from_millis(interest.lease_ms),
            },
        );
        true
    }

    /// Names transitions `from..=to` an epoch lost. False when full.
    pub fn report_gap(
        &self,
        owner: &str,
        account: AccountRef,
        epoch: &str,
        from: u64,
        to: u64,
        reason: &str,
    ) -> bool {
        let reported = self
            .state
            .lock()
            .unwrap()
            .gaps
            .report(owner, account, epoch, from, to, reason);
        self.wake.notify_one();
        reported
    }

    /// Every frame not yet sent on this link, in queue order, transitions
    /// batched up to `MAX_EVENTS_PER_FRAME`, then the unsent gaps; all marked sent.
    pub fn unsent(&self) -> Vec<BoxFrame> {
        enum Next {
            Event(usize),
            Epoch(String, usize),
        }
        let mut state = self.state.lock().unwrap();
        let mut next: Vec<(u64, Next)> = state
            .queue
            .items
            .iter()
            .enumerate()
            .filter(|(_, queued)| !queued.sent)
            .map(|(index, queued)| (queued.order, Next::Event(index)))
            .collect();
        for (epoch, current) in &state.epochs {
            for (index, pending) in current.frames.iter().enumerate() {
                if !pending.sent {
                    next.push((pending.order, Next::Epoch(epoch.clone(), index)));
                }
            }
        }
        next.sort_by_key(|(order, _)| *order);
        let mut frames = Vec::new();
        let mut batch = Vec::new();
        for (_, item) in next {
            match item {
                Next::Event(index) => {
                    let queued = &mut state.queue.items[index];
                    queued.sent = true;
                    batch.push(queued.event.clone());
                    if batch.len() == MAX_EVENTS_PER_FRAME {
                        frames.push(BoxFrame::Events {
                            events: std::mem::take(&mut batch),
                        });
                    }
                }
                Next::Epoch(epoch, index) => {
                    if !batch.is_empty() {
                        frames.push(BoxFrame::Events {
                            events: std::mem::take(&mut batch),
                        });
                    }
                    let pending = &mut state.epochs.get_mut(&epoch).unwrap().frames[index];
                    pending.sent = true;
                    frames.push(BoxFrame::Epoch(pending.frame.clone()));
                }
            }
        }
        if !batch.is_empty() {
            frames.push(BoxFrame::Events { events: batch });
        }
        frames.extend(state.gaps.unsent().into_iter().map(BoxFrame::Gap));
        frames
    }

    /// Retires what the hub acked or refused (§7). An ended epoch whose
    /// frames are all retired is forgotten.
    pub fn ack(&self, ids: &[String], refused: &[LinkRefusal]) {
        if !refused.is_empty() {
            let mut reasons: Vec<&str> = refused.iter().map(|r| r.reason.as_str()).collect();
            reasons.sort_unstable();
            reasons.dedup();
            crate::state::Log::warn(&format!(
                "event link: hub refused {} frame(s): {}",
                refused.len(),
                reasons.join(",")
            ));
        }
        let retired: HashSet<&String> = ids.iter().chain(refused.iter().map(|r| &r.id)).collect();
        let invalid: HashSet<&String> = refused
            .iter()
            .filter(|refusal| refusal.reason == "invalid")
            .map(|refusal| &refusal.id)
            .collect();
        let mut state = self.state.lock().unwrap();
        let mut reworded = false;
        state.queue.items.retain_mut(|queued| {
            if invalid.contains(&queued.event.meta.id) && in_known_words(&mut queued.event) {
                queued.sent = false;
                reworded = true;
                return true;
            }
            !retired.contains(&queued.event.meta.id)
        });
        for current in state.epochs.values_mut() {
            current
                .frames
                .retain(|pending| !retired.contains(&pending.frame.id));
        }
        state
            .epochs
            .retain(|_, current| !(current.ended && current.frames.is_empty()));
        state.gaps.ack(retired.iter().copied());
        drop(state);
        if reworded {
            self.wake.notify_one();
        }
        self.settled.notify_waiters();
    }

    /// The `writers` frames to send now (`writers.rs`).
    pub(super) fn writers_due(&self, now: Instant) -> Vec<BoxFrame> {
        self.writers.due(now)
    }

    pub(crate) fn hear_pages(&self, pages: Vec<tealstreet_events::v1::StopPage>, now: Instant) {
        self.writers.hear(pages, now);
    }

    /// The accounts whose stops a resident cannot place now and asks about.
    #[cfg(test)]
    pub(crate) fn asked_pages(&self) -> Vec<String> {
        self.writers.asked()
    }

    /// The accounts whose stops a resident says it places now, with their kinds.
    #[cfg(test)]
    pub(crate) fn said_covers(&self) -> Vec<(String, Vec<tealstreet_events::v1::StopCover>)> {
        self.writers.said()
    }

    /// A new link resends everything unacked.
    pub fn reconnected(&self) {
        self.writers.reconnected();
        let mut state = self.state.lock().unwrap();
        for queued in &mut state.queue.items {
            queued.sent = false;
        }
        for current in state.epochs.values_mut() {
            for pending in &mut current.frames {
                pending.sent = false;
            }
        }
        state.gaps.reconnected();
    }

    /// True once every transition and `epoch` frame is retired; false at the bound.
    pub async fn flush(&self, within: Duration) -> bool {
        tokio::time::timeout(within, async {
            loop {
                let settled = self.settled.notified();
                tokio::pin!(settled);
                settled.as_mut().enable();
                if self.state.lock().unwrap().idle() {
                    return;
                }
                settled.await;
            }
        })
        .await
        .is_ok()
    }

    #[cfg(test)]
    pub(crate) fn queued(&self) -> Vec<AccountEventV1> {
        let state = self.state.lock().unwrap();
        state
            .queue
            .items
            .iter()
            .map(|queued| queued.event.clone())
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn epoch_frames(&self, epoch: &str) -> usize {
        self.state
            .lock()
            .unwrap()
            .epochs
            .get(epoch)
            .map_or(0, |current| current.frames.len())
    }

    /// Every `epoch` frame not yet retired, in order (tests).
    #[cfg(test)]
    pub(crate) fn pending_epochs(&self) -> Vec<LinkEpoch> {
        let state = self.state.lock().unwrap();
        let mut frames: Vec<_> = state
            .epochs
            .values()
            .flat_map(|current| current.frames.iter())
            .map(|pending| (pending.order, pending.frame.clone()))
            .collect();
        frames.sort_by_key(|(order, _)| *order);
        frames.into_iter().map(|(_, frame)| frame).collect()
    }
}

fn same(resident: &Weak<dyn Any + Send + Sync>, identity: &Arc<dyn Any + Send + Sync>) -> bool {
    std::ptr::addr_eq(resident.as_ptr(), Arc::as_ptr(identity))
}

fn with_venue(mut jobs: Vec<EpochJob>, venue: &str) -> Vec<EpochJob> {
    for job in &mut jobs {
        venue.clone_into(&mut job.venue);
    }
    jobs
}

#[cfg(test)]
#[path = "outbox_tests.rs"]
mod tests;
