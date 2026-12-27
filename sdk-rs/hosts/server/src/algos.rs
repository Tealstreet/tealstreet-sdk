//! Server-side algos (chaser, TWAP, exec) for one private account: an
//! `AccountPort` over `AccountHandle`, run on an engine thread's `LocalSet`.
use safe_cex_algos::projection::{self, Snapshot};
use safe_cex_algos::{AccountPort, AlgoCx, AlgoStore, Change, CommandFuture, Registry, Scope};
use safe_cex_chaser::ActiveChaser;
use safe_cex_engine::engine::{Command, CommandId, Fill, VenueAction};
use safe_cex_engine::error::{ErrorCause, ErrorKind, Outcome, Protection, VenueError};
use safe_cex_engine::model::{OrderStatus, OrderType};
use safe_cex_native::{AccountHandle, Outgoing};
use serde_json::Value;
use std::cell::{Cell, Ref, RefCell};
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};

/// What a session asks of an account's algos.
pub enum AlgoInput {
    /// Observe current job membership without joining, restoring or retaining the account.
    ActivitySnapshot {
        reply: oneshot::Sender<Option<crate::live_algos::Rows>>,
    },
    Op {
        op: String,
        data: String,
        /// The socket that sent it, for the order audit line.
        origin: String,
        twap_owner: safe_cex_algo_twap::TwapOwner,
        action: Option<Box<crate::order_actions::NukeReceipt>>,
    },
    /// A hosted `nuke`/`nukePositions`/`nukeOrders` call: exec's nuke, answered
    /// with `callMethod:done` once every leg has settled.
    Nuke {
        mode: &'static str,
        request_id: Value,
        action: Option<Box<crate::order_actions::NukeReceipt>>,
    },
    /// A socket joined (a resume or another tab): resend the algo store rows, and
    /// replay to it what its device missed.
    Joined {
        socket: u64,
        /// The client registration (init `instanceId`): one device across its sockets.
        device: Option<Arc<str>>,
        /// Set only by a same-socket re-init: the registration this socket leaves.
        /// A plain join, such as another label of the account, moves nothing.
        replaces: Option<Reinit>,
        /// The joining socket's own output, whoever signs.
        outbox: safe_cex_remote_signer::Outbox,
        /// Its numbered queue, whose Pongs prove what reached the client.
        delivery: Arc<crate::out::Delivery>,
    },
    /// A router-signed automation dispatch (TEAL-656): placements on this port, or a chase
    /// start reported with its job.
    Automation(Box<crate::automation::Run>),
    /// Revoke local scheduling without canceling exchange orders or replaying work.
    RouterFence { stopped: StopNotice },
    DisposeKeepingOrders {
        reason: String,
        stopped: Option<StopNotice>,
    },
    /// A client delivered the account's risk policy (TEAL-835, §14), for the resident's Auto SL.
    RiskPolicy(Box<crate::resident_auto_stop::Delivery>),
    /// A registration was held (TEAL-838): the resident re-reads its writer and re-advertises it.
    AutoStopHolders,
    /// A registration left (TEAL-838): the resident re-reads its writer at once.
    AutoStopHolderLeft,
    /// A client's whole orders, for the resident's Auto SL (`watch_whole_orders`).
    WholeOrders(crate::resident_auto_stop::Input),
    /// The account is going away: settle algos, then dispose the engine.
    /// The reason reaches the order audit log and the client. With no browser
    /// to tell, `stopped` keeps the notice for the account's next init.
    Dispose {
        reason: String,
        stopped: Option<StopNotice>,
        /// Set when the box itself stops the account (drain, SIGTERM, a forced
        /// user drain): each running chase and TWAP gets an `algoStopped`, and
        /// this is sent once they are queued.
        server_stopped: Option<oneshot::Sender<()>>,
        /// A signer that kept failing stops the account: its epoch's end lists
        /// the jobs the host found when it took the stop (§7).
        signer_failed: bool,
    },
}

/// A same-socket re-init's replaced registration: its `instanceId`, or none if bare.
pub struct Reinit {
    pub previous: Option<Arc<str>>,
}

/// Where algo replies go: the account's current signing socket.
pub type Emit = Box<dyn Fn(String) + Send>;

/// Who holds the account now.
#[derive(Default)]
pub struct Holding {
    pub live: Vec<u64>,
    pub parked: bool,
    /// A live holder maintains Auto SL itself (TEAL-838): the resident does not write.
    pub client_writes_auto_stop: bool,
    /// How many holds by a client that maintains Auto SL itself the account has recorded: a
    /// rise the resident did not see as a live writer is a client that came and went.
    pub maintaining_holds: u64,
}

/// Sends a frame, if given, to every live holder; says who holds the account.
pub type Broadcast = Box<dyn Fn(Option<String>) -> Holding + Send>;

/// The algo a stop notice is about, as the page's `activeChasers` or
/// `activeTWAPs` row names it, so the page can dedupe the notice exactly.
#[derive(Clone, Debug, PartialEq)]
pub struct AlgoRef {
    /// `"chase"` or `"twap"`.
    pub kind: &'static str,
    pub id: String,
}

/// One error notice for the page: one algo's stop, or errors it may have missed.
#[derive(Clone, Debug, PartialEq)]
pub struct Notice {
    pub text: String,
    pub algo: Option<AlgoRef>,
    /// Set on a server-wide notice the page routes by code (`envelope::NoticeCode`).
    pub code: Option<crate::envelope::NoticeCode>,
}

impl Notice {
    pub fn frame(&self, account_name: &str) -> String {
        crate::envelope::coded_algo_notice(account_name, &self.text, self.algo.as_ref(), self.code)
    }
}

/// What a client that is not there to see it is told on its next init: why its
/// algos stopped, and the ends of chases it missed, as replayable frames.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Kept {
    pub notices: Vec<Notice>,
    pub ends: Vec<String>,
}

impl Kept {
    /// The notices, then the replayed chase ends, as frames for the page.
    pub fn frames(&self, account_name: &str) -> Vec<String> {
        self.notices
            .iter()
            .map(|notice| notice.frame(account_name))
            .chain(self.ends.iter().cloned())
            .collect()
    }

    /// The notices' text, for the log.
    pub fn summary(&self) -> String {
        let texts: Vec<&str> = self
            .notices
            .iter()
            .map(|notice| notice.text.as_str())
            .collect();
        texts.join("\n")
    }
}

impl From<&str> for Kept {
    fn from(text: &str) -> Self {
        Self {
            notices: vec![Notice {
                text: text.to_owned(),
                algo: None,
                code: None,
            }],
            ends: Vec::new(),
        }
    }
}

/// Keeps a stop notice for a client that is not there to see it.
pub type StopNotice = Box<dyn Fn(Kept) + Send>;

#[cfg(all(test, feature = "delegated-order-frames"))]
type NukeReadPause = (oneshot::Sender<()>, oneshot::Receiver<()>);

/// The chases and TWAPs running on one account, readable off its engine thread.
pub struct Running {
    pub(crate) algo_snapshots: Mutex<crate::live_algo::Activities>,
    chases: AtomicUsize,
    twaps: AtomicUsize,
    /// Bumped whenever an account's count falls, so drained sockets recheck.
    ended: Arc<tokio::sync::watch::Sender<u64>>,
    user: OnceLock<Arc<crate::user_drain::User>>,
    work: Mutex<(Vec<crate::user_drain::Job>, usize)>,
    /// Automations with an order handed off and no answer to their route yet (`AutomationSent`).
    automations: AtomicUsize,
    lease: OnceLock<crate::router_lease::Permit>,
    lease_parked: AtomicBool,
    restores: OnceLock<crate::interruption::RestoreGuard>,
    released: OnceLock<crate::accounts::ReleasedTwapGuard>,
    /// The page whose removal stops the account, waiting to hear how the stop ended.
    leaving: Mutex<Option<LeavingPage>>,
    /// Set by an explicit Cosigned choice, with its deadline, before it queues `Dispose`.
    release_marked: Mutex<Option<tokio::time::Instant>>,
    release_handover: Mutex<ReleaseHandover>,
    commands_fenced: Mutex<bool>,
    #[cfg(test)]
    pub(crate) test_host_abort: OnceLock<tokio::task::AbortHandle>,
    #[cfg(test)]
    pub(crate) test_abort_on_fee_disposal: AtomicBool,
    #[cfg(test)]
    pub(crate) test_scope_child_dropped: Arc<AtomicBool>,
    #[cfg(test)]
    pub(crate) test_fee_stop_observed_command_fence: AtomicBool,
    /// Whether this account's algo host started with a resident Auto SL gate.
    #[cfg(test)]
    pub(crate) test_auto_stop_gated: AtomicBool,
    unheard_budget: &'static UnheardBudget,
    /// The newest risk policy revision delivered to the account (TEAL-835), published before
    /// the algo host reads it, so a resident round on an older one yields before its next write.
    risk_revision: std::sync::atomic::AtomicU64,
    /// Holds the resident (DELEGATED) signer for one background write; None while the
    /// browser signs, so a COSIGNED browser is never asked to sign the referral code.
    resident_signer: OnceLock<ResidentSigner>,
    /// The resident's send authority (TEAL-872) for that write, ended by a change of signer.
    resident_authority: OnceLock<ResidentAuthority>,
    #[cfg(all(test, feature = "delegated-order-frames"))]
    nuke_read_pause: Mutex<Option<NukeReadPause>>,
}

/// `AccountSigner::hold_resident` for one account, without keeping its signer alive.
pub(crate) type ResidentSigner =
    Arc<dyn Fn() -> Option<crate::resident_auto_stop::WriteHold> + Send + Sync>;

/// `AccountSigner::resident_authority` for one account, without keeping its signer alive.
pub(crate) type ResidentAuthority =
    Arc<dyn Fn() -> Option<safe_cex_engine::CommandAuthority> + Send + Sync>;

/// Retirement state shared by the old host and registry. The fee fence closes
/// command admission before replacement publication; it does not close the inbox.
/// The inbox message wakes a running host. Open/closed and accepted/missed sends
/// do not transfer ownership of final TWAP IDs or the stop callback.
///
/// - Pending host: fallback may retire it before startup, with empty final IDs.
///   Once skipped, the host cannot start, even if its task is polled later.
/// - Started host: only its final snapshot or exit guard can publish final IDs.
///   If the feed exits before the fence, the fence uses that saved snapshot.
///   If it exits after the fence, the host records IDs before waking restores.
///   Its exit guard aborts the task scope even when the host future is cancelled.
///   The command fence shares the enqueue lock and precedes stop output on both
///   paths. Tokio task cancellation may settle later; a child cannot enqueue
///   new venue work after the fence. Previously admitted work may still settle.
/// - Stop output can arrive before or after the callback is registered. The
///   rendezvous delivers once outside the lock. A fee-fenced host leaves venue
///   orders resting. Either teardown path may claim disposal exactly once.
#[derive(Default)]
struct ReleaseHandover {
    sender: Option<tokio::sync::watch::Sender<()>>,
    final_ids: Option<Vec<String>>,
    fee_stop: Option<StopNotice>,
    final_stop: Option<Kept>,
    host: AlgoHostLifetime,
    fee_stop_registered: bool,
    engine_disposed: bool,
}

#[derive(Default, PartialEq)]
enum AlgoHostLifetime {
    #[default]
    Pending,
    Started,
    Skipped,
}

struct AlgoHostExit {
    running: Arc<Running>,
    handle: Option<AccountHandle>,
    link: Option<Arc<safe_cex_remote_signer::SignerLink>>,
    scope: Option<Scope>,
    final_chases: Option<Box<dyn Fn() -> Vec<ActiveChaser>>>,
    port: Option<Rc<Port>>,
    final_twaps: Option<Box<dyn Fn() -> Vec<Value>>>,
    name: String,
}

impl Drop for AlgoHostExit {
    fn drop(&mut self) {
        self.running.finish_release_without_algo_host();
        let twaps = self
            .final_twaps
            .as_ref()
            .map(|snapshot| snapshot())
            .unwrap_or_default();
        if let Some(scope) = &self.scope {
            scope.dispose();
        }
        self.running.finish_release_handover(&twaps);
        let chases = self
            .final_chases
            .as_ref()
            .map(|snapshot| snapshot())
            .unwrap_or_default();
        let mut kept = fee_stop_output(&chases, &twaps, &AlgoStore::default(), &self.name);
        if self.running.commands_fenced() {
            if let Some(port) = &self.port {
                let (notices, ends) = port.take_unheard_for_dispose();
                kept.notices.extend(notices);
                kept.ends.extend(ends);
            }
            self.running.clear_work();
        }
        self.running.publish_fee_stop(kept);
        if self.running.commands_fenced()
            && let Some(handle) = &self.handle
        {
            self.running
                .dispose_fee_engine(handle, self.link.as_deref());
        }
    }
}

impl Running {
    pub fn new(ended: Arc<tokio::sync::watch::Sender<u64>>) -> Self {
        Self {
            algo_snapshots: Mutex::default(),
            chases: AtomicUsize::new(0),
            twaps: AtomicUsize::new(0),
            ended,
            user: OnceLock::new(),
            work: Mutex::default(),
            automations: AtomicUsize::new(0),
            lease: OnceLock::new(),
            lease_parked: AtomicBool::new(false),
            restores: OnceLock::new(),
            released: OnceLock::new(),
            leaving: Mutex::new(None),
            release_marked: Mutex::new(None),
            release_handover: Mutex::default(),
            commands_fenced: Mutex::new(false),
            #[cfg(test)]
            test_host_abort: OnceLock::new(),
            #[cfg(test)]
            test_abort_on_fee_disposal: AtomicBool::new(false),
            #[cfg(test)]
            test_scope_child_dropped: Arc::default(),
            #[cfg(test)]
            test_fee_stop_observed_command_fence: AtomicBool::new(false),
            #[cfg(test)]
            test_auto_stop_gated: AtomicBool::new(false),
            unheard_budget: &UNHEARD,
            risk_revision: std::sync::atomic::AtomicU64::new(0),
            resident_signer: OnceLock::new(),
            resident_authority: OnceLock::new(),
            #[cfg(all(test, feature = "delegated-order-frames"))]
            nuke_read_pause: Mutex::default(),
        }
    }

    pub(crate) fn set_resident_signer(&self, hold: ResidentSigner, authority: ResidentAuthority) {
        let _ = self.resident_signer.set(hold);
        let _ = self.resident_authority.set(authority);
    }

    fn hold_resident_signer(&self) -> Option<crate::resident_auto_stop::WriteHold> {
        self.resident_signer.get().and_then(|hold| hold())
    }

    fn resident_authority(&self) -> Option<safe_cex_engine::CommandAuthority> {
        self.resident_authority
            .get()
            .and_then(|authority| authority())
    }

    pub(crate) fn note_risk_revision(&self, revision: u64) {
        self.risk_revision.fetch_max(revision, Ordering::AcqRel);
    }

    pub(crate) fn risk_revision(&self) -> u64 {
        self.risk_revision.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn with_unheard_budget(mut self, cap: usize) -> (Self, &'static UnheardBudget) {
        let budget = Box::leak(Box::new(UnheardBudget::new(cap)));
        self.unheard_budget = budget;
        (self, budget)
    }

    #[cfg(all(test, feature = "delegated-order-frames"))]
    pub(crate) fn pause_next_nuke_after_read(
        &self,
    ) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (reached, observed) = oneshot::channel();
        let (resume, paused) = oneshot::channel();
        assert!(
            self.nuke_read_pause
                .lock()
                .unwrap()
                .replace((reached, paused))
                .is_none()
        );
        (observed, resume)
    }

    pub(crate) fn attach_restores(&self, guard: crate::interruption::RestoreGuard) {
        let _ = self.restores.set(guard);
    }
    pub(crate) fn attach_released(&self, guard: crate::accounts::ReleasedTwapGuard) {
        let _ = self.released.set(guard);
    }
    pub(crate) fn page_leaves(&self, page: LeavingPage) {
        *self.leaving.lock().unwrap() = Some(page);
    }
    pub(crate) fn sign_stop_through(&self, link: &safe_cex_remote_signer::SignerLink) {
        if let Some(page) = &*self.leaving.lock().unwrap() {
            link.begin_stop(page.socket, page.outbox.clone(), SHUTDOWN_DEADLINE);
        }
    }
    pub(crate) fn take_leaving(&self) -> Option<LeavingPage> {
        self.leaving.lock().unwrap().take()
    }
    pub(crate) fn mark_released(&self, until: tokio::time::Instant) {
        *self.release_marked.lock().unwrap() = Some(until);
    }
    pub(crate) fn fence_algo_commands(&self) {
        let _handover = self.release_handover.lock().unwrap();
        *self.commands_fenced.lock().unwrap() = true;
    }

    /// Set once a builder-fee rebuild retires this engine; its transport refuses IO too.
    pub(crate) fn commands_fenced(&self) -> bool {
        *self.commands_fenced.lock().unwrap()
    }

    /// A builder-fee rebuild fences the retired engine: no manual write reaches it
    /// after that, since it would carry the old fee policy.
    pub(crate) fn unless_commands_fenced<T>(&self, send: impl FnOnce() -> T) -> Option<T> {
        let fenced = self.commands_fenced.lock().unwrap();
        (!*fenced).then(send)
    }

    fn send_algo_command(&self, send: impl FnOnce() -> bool) -> bool {
        let fenced = self.commands_fenced.lock().unwrap();
        !*fenced && send()
    }

    pub(crate) fn fence_stopped_twaps(&self, until: tokio::time::Instant) {
        let mut handover = self.release_handover.lock().unwrap();
        self.mark_released(until);
        if let Some(guard) = self.released.get() {
            if let Some(ids) = &handover.final_ids {
                guard.record(ids.iter().cloned(), until);
            } else {
                if handover.sender.is_none() {
                    handover.sender = Some(guard.begin_handover());
                }
                guard.record(
                    self.jobs()
                        .0
                        .into_iter()
                        .filter(|work| work.kind == "twap")
                        .map(|work| work.id),
                    until,
                );
            }
        }
    }

    /// Publish the final job IDs before waking successor restores.
    fn finish_release_handover(&self, twaps: &[Value]) {
        let mut handover = self.release_handover.lock().unwrap();
        let ids = handover.final_ids.get_or_insert_with(|| {
            twaps
                .iter()
                .filter_map(|row| row.get("id").and_then(Value::as_str))
                .map(str::to_owned)
                .collect()
        });
        if let Some(until) = *self.release_marked.lock().unwrap()
            && let Some(guard) = self.released.get()
        {
            guard.record(ids.iter().cloned(), until);
        }
        drop(handover.sender.take());
    }

    fn start_algo_host(&self) -> bool {
        let mut handover = self.release_handover.lock().unwrap();
        if handover.host != AlgoHostLifetime::Pending {
            return false;
        }
        handover.host = AlgoHostLifetime::Started;
        true
    }

    pub(crate) fn finish_release_without_algo_host(&self) {
        let mut handover = self.release_handover.lock().unwrap();
        if handover.host != AlgoHostLifetime::Pending {
            return;
        }
        handover.host = AlgoHostLifetime::Skipped;
        drop(handover);
        self.finish_release_handover(&[]);
        self.publish_fee_stop(Kept::default());
    }

    pub(crate) fn register_fee_stop(&self, stop: StopNotice) {
        let mut handover = self.release_handover.lock().unwrap();
        if handover.fee_stop_registered {
            return;
        }
        handover.fee_stop_registered = true;
        if let Some(kept) = handover.final_stop.clone() {
            drop(handover);
            self.deliver_fee_stop(stop, kept);
        } else {
            handover.fee_stop = Some(stop);
        }
    }

    /// The retired host's final report, as the host publishes it on settling.
    #[cfg(test)]
    pub(crate) fn test_publish_fee_stop(&self, kept: Kept) {
        self.publish_fee_stop(kept);
    }

    fn publish_fee_stop(&self, kept: Kept) {
        let mut handover = self.release_handover.lock().unwrap();
        if handover.final_stop.is_some() {
            return;
        }
        handover.final_stop = Some(kept.clone());
        let stop = handover.fee_stop.take();
        drop(handover);
        if let Some(stop) = stop {
            self.deliver_fee_stop(stop, kept);
        }
    }

    fn deliver_fee_stop(&self, stop: StopNotice, kept: Kept) {
        #[cfg(test)]
        self.test_fee_stop_observed_command_fence
            .store(!self.send_algo_command(|| true), Ordering::Release);
        stop(kept);
    }

    pub(crate) fn dispose_fee_engine(
        &self,
        handle: &AccountHandle,
        link: Option<&safe_cex_remote_signer::SignerLink>,
    ) {
        let mut handover = self.release_handover.lock().unwrap();
        if !handover.engine_disposed {
            handover.engine_disposed = true;
            if let Some(link) = link {
                link.mark_unavailable();
            }
            handle.dispose();
        }
    }

    async fn twap_restore_ready(&self) -> bool {
        let waiting = {
            let _handover = self.release_handover.lock().unwrap();
            if self.release_marked.lock().unwrap().is_some() {
                return false;
            }
            self.released
                .get()
                .map(|guard| guard.handover_waiters())
                .unwrap_or_default()
        };
        tokio::time::timeout(SHUTDOWN_DEADLINE, async {
            for mut wait in waiting {
                let _ = wait.changed().await;
            }
        })
        .await
        .is_ok()
            && self.release_marked.lock().unwrap().is_none()
    }

    fn with_twap_restore_admission<T>(&self, dispatch: impl FnOnce() -> T) -> Option<T> {
        // Serialize publishing the restored jobs with the retiring host's stop snapshot.
        let _handover = self.release_handover.lock().unwrap();
        if self.release_marked.lock().unwrap().is_some() || self.commands_fenced() {
            return None;
        }
        Some(dispatch())
    }

    fn clear_work(&self) {
        let (_, pending) = std::mem::take(&mut *self.work.lock().unwrap());
        self.set(0, 0);
        if pending != 0 {
            self.ended
                .send_modify(|revision| *revision = revision.wrapping_add(1));
        }
    }

    /// A TWAP an explicit Cosigned choice stopped on this account; no saved copy restores it.
    pub(crate) fn released_twap(&self, twap: &str) -> bool {
        self.released
            .get()
            .is_some_and(|guard| guard.contains(twap))
    }
    fn restore_epoch(&self) -> crate::interruption::RestoreEpoch {
        let lease = self
            .lease
            .get()
            .and_then(|permit| permit.restore_generation());
        self.restores.get().map_or(
            crate::interruption::RestoreEpoch {
                marker: None,
                lease,
            },
            |guard| guard.epoch(lease),
        )
    }
    pub(crate) fn attach_lease(&self, permit: crate::router_lease::Permit) {
        let _ = self.lease.set(permit);
    }
    /// Registered under a router grant that is still the owner's current one
    /// (`Permit::current`); false with no grant at all.
    pub(crate) fn lease_current(&self) -> bool {
        self.lease.get().is_some_and(|lease| lease.current())
    }
    /// Runs `f` under this resident's router grant (`Permit::while_current`);
    /// `None` when there is no grant or it is no longer current.
    pub(crate) fn while_lease_current<R>(&self, f: impl FnOnce() -> R) -> Option<R> {
        self.lease.get()?.while_current(f)
    }
    pub(crate) fn io_allowed(&self) -> bool {
        self.lease.get().is_none_or(|lease| lease.allowed())
    }
    pub(crate) fn claim_lease_park(&self) -> bool {
        !self.io_allowed() && !self.lease_parked.swap(true, Ordering::AcqRel)
    }
    pub(crate) fn parked_by_lease(&self) -> bool {
        self.lease_parked.load(Ordering::Acquire)
    }
    /// `(chases, twaps)`.
    pub fn counts(&self) -> (usize, usize) {
        (
            self.chases.load(Ordering::Relaxed),
            self.twaps.load(Ordering::Relaxed),
        )
    }

    pub fn any(&self) -> bool {
        self.counts() != (0, 0)
    }

    pub(crate) fn attach(&self, user: Arc<crate::user_drain::User>) {
        let _ = self.user.set(user);
    }

    pub(crate) fn jobs(&self) -> (Vec<crate::user_drain::Job>, usize) {
        let (jobs, pending) = self.work.lock().unwrap().clone();
        (jobs, pending + self.automations.load(Ordering::Acquire))
    }

    /// Whether this user or the box is draining, so no new order or job may start.
    fn draining(&self) -> bool {
        self.user.get().is_some_and(|user| user.admit().is_err())
    }

    /// Waits until every automation order already handed off is answered.
    async fn automations_settled(&self) {
        let mut ended = self.ended.subscribe();
        while self.automations.load(Ordering::Acquire) > 0 {
            if ended.changed().await.is_err() {
                return;
            }
        }
    }

    pub(crate) fn refresh(&self, chases: &[ActiveChaser], twaps: &[Value], pending: usize) {
        let mut jobs: Vec<_> = chases
            .iter()
            .map(|chase| crate::user_drain::Job {
                kind: "chase",
                id: chase.id.clone(),
                parked: false,
            })
            .collect();
        jobs.extend(twaps.iter().filter_map(|twap| {
            Some(crate::user_drain::Job {
                kind: "twap",
                id: twap.get("id")?.as_str()?.to_owned(),
                parked: twap.get("status").and_then(Value::as_str) == Some("paused"),
            })
        }));
        let pending = pending + chases.len() + twaps.len() - jobs.len();
        let previous = std::mem::replace(&mut *self.work.lock().unwrap(), (jobs, pending));
        if previous.1 > pending {
            self.ended
                .send_modify(|revision| *revision = revision.wrapping_add(1));
        }
        self.set(chases.len(), twaps.len());
    }

    fn set(&self, chases: usize, twaps: usize) {
        let before =
            self.chases.swap(chases, Ordering::Relaxed) + self.twaps.swap(twaps, Ordering::Relaxed);
        if chases + twaps < before {
            self.ended
                .send_modify(|ended| *ended = ended.wrapping_add(1));
        }
    }
}

impl Default for Running {
    fn default() -> Self {
        Self::new(Arc::new(tokio::sync::watch::channel(0).0))
    }
}

/// How often the algo host recounts its chases and TWAPs: a chase ends on its own task.
const RECOUNT_EVERY: Duration = Duration::from_millis(250);

/// Outcomes one account keeps for a browser that may not have seen them, oldest dropped first.
const UNHEARD_PER_ACCOUNT: usize = 32;
/// Outcomes kept across every account on the box. Past it an account replaces its
/// own oldest instead of growing, so the total passes it by at most one per account.
const UNHEARD_TOTAL: usize = 4096;
/// iOS suspends a backgrounded app for minutes to tens of minutes. A device that
/// wakes within this still hears how its chase or TWAP ended, not that it was lost.
const UNHEARD_TTL: Duration = Duration::from_secs(30 * 60);
/// Devices an account remembers, those that held it latest kept.
const KNOWN_DEVICES: usize = 64;
/// Devices an outcome remembers as having proved it, so none is told it twice.
const HEARD_DEVICES: usize = 256;
/// Devices an outcome is owed to by name; past this, debts wait as a count.
const OWED_DEVICES: usize = 256;
/// Sockets remembered as evicted from `Devices` while holding, before any holder
/// in no record counts.
const UNRECORDED_SOCKETS: usize = 256;
/// Sockets remembered per device, and sends kept per owed device: its latest.
const DEVICE_SOCKETS: usize = 4;
/// How often the devices holding the account are marked as holding it, so one
/// that leaves is remembered from when it last held it, not from its join.
const HELD_EVERY: Duration = Duration::from_secs(60);

/// The box's kept outcomes, counted across accounts. Each insert first gives back
/// the places of expired ones, whichever account still holds them.
pub(crate) struct UnheardBudget {
    state: Mutex<BudgetState>,
    cap: usize,
}

struct BudgetState {
    kept: usize,
    /// Each kept outcome's place, oldest first; a place goes false once given back.
    by_age: VecDeque<(Instant, Arc<AtomicBool>)>,
}

impl UnheardBudget {
    const fn new(cap: usize) -> Self {
        Self {
            state: Mutex::new(BudgetState {
                kept: 0,
                by_age: VecDeque::new(),
            }),
            cap,
        }
    }

    #[cfg(test)]
    pub(crate) fn kept(&self) -> usize {
        self.state.lock().unwrap().kept
    }
}

static UNHEARD: UnheardBudget = UnheardBudget::new(UNHEARD_TOTAL);

/// One kept outcome's place in the box's budget, given back when it is dropped
/// or, once expired, by the next insert anywhere on the box.
struct Counted {
    budget: &'static UnheardBudget,
    place: Arc<AtomicBool>,
}

impl Counted {
    fn new(budget: &'static UnheardBudget, at: Instant) -> Self {
        let place = Arc::new(AtomicBool::new(true));
        let mut state = budget.state.lock().unwrap();
        while let Some((kept_at, oldest)) = state.by_age.front() {
            let given_back = !oldest.load(Ordering::Relaxed);
            if !given_back && kept_at.elapsed() < UNHEARD_TTL {
                break;
            }
            if oldest.swap(false, Ordering::Relaxed) {
                state.kept -= 1;
            }
            state.by_age.pop_front();
        }
        // Places given back behind a long-kept front entry would pile up otherwise.
        if state.by_age.len() > 2 * state.kept + 64 {
            state
                .by_age
                .retain(|(_, place)| place.load(Ordering::Relaxed));
        }
        state.by_age.push_back((at, place.clone()));
        state.kept += 1;
        Self { budget, place }
    }

    /// The box was already at its cap without this one.
    fn over_cap(&self) -> bool {
        self.budget.state.lock().unwrap().kept > self.budget.cap
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        if self.place.swap(false, Ordering::Relaxed) {
            self.budget.state.lock().unwrap().kept -= 1;
        }
    }
}

/// One client: its init `instanceId` across its sockets, or a socket that named none.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Device {
    Registration(Arc<str>),
    Socket(u64),
}

/// One send of a kept outcome: queued on `socket` after frame `before`, by `after`.
#[derive(Clone)]
struct Sent {
    socket: u64,
    /// That socket's numbered queue; a socket that never joined has none to prove by.
    delivery: Option<Arc<crate::out::Delivery>>,
    before: u64,
    after: u64,
}

impl Sent {
    /// Sends through `send`, numbered on `delivery`.
    fn send(socket: u64, delivery: Option<Arc<crate::out::Delivery>>, send: impl FnOnce()) -> Self {
        let queued = || delivery.as_ref().map_or(0, |delivery| delivery.queued());
        let before = queued();
        send();
        let after = queued();
        Self {
            socket,
            delivery,
            before,
            after,
        }
    }

    /// A Pong to a Ping written after it: the socket's client received it.
    fn proved(&self) -> bool {
        self.delivery
            .as_ref()
            .is_some_and(|delivery| delivery.proves(self.before, self.after))
    }
}

/// A device that joined the account: its latest sockets' numbered queues, and
/// when it last held the account.
struct KnownDevice {
    device: Device,
    sockets: VecDeque<(u64, Arc<crate::out::Delivery>)>,
    held_at: Instant,
}

/// The devices an account remembers, one record each however often they reconnect.
#[derive(Default)]
struct Devices {
    known: VecDeque<KnownDevice>,
    /// When each bare socket left, within the TTL: it returns only as a new bare
    /// socket, so an end after it left is held for every bare joiner.
    bare_left: VecDeque<Instant>,
    /// When a cap last dropped a record or departure: a later end may be owed to a
    /// device the account no longer knows, so it is held to its expiry.
    overflowed_at: Option<Instant>,
    /// Sockets a cap dropped from their record (`KNOWN_DEVICES` or `DEVICE_SOCKETS`):
    /// they can leave unseen, so while any still holds, later ends are held.
    unrecorded: VecDeque<u64>,
    /// More sockets dropped than `unrecorded` keeps: any holder in no record counts.
    unrecorded_overflow: bool,
}

impl Devices {
    fn joined(
        &mut self,
        device: &Device,
        socket: u64,
        delivery: Arc<crate::out::Delivery>,
        now: Instant,
    ) {
        let known = match self.known.iter().position(|known| known.device == *device) {
            Some(index) => &mut self.known[index],
            None => {
                // A bare socket's record goes before any registration's: dropping it
                // records a departure, so its debt still holds a later end.
                if self.known.len() == KNOWN_DEVICES
                    && let Some(oldest) = (0..self.known.len()).min_by_key(|i| {
                        let known = &self.known[*i];
                        (
                            matches!(known.device, Device::Registration(_)),
                            known.held_at,
                        )
                    })
                    && let Some(dropped) = self.known.remove(oldest)
                {
                    // A bare socket dropped while holding can only leave unseen.
                    if matches!(dropped.device, Device::Socket(_)) {
                        self.depart_bare(now);
                    }
                    self.overflowed_at = Some(now);
                    for (socket, _) in dropped.sockets {
                        self.unrecord(socket);
                    }
                }
                self.known.push_back(KnownDevice {
                    device: device.clone(),
                    sockets: VecDeque::new(),
                    held_at: now,
                });
                self.known.back_mut().expect("just pushed")
            }
        };
        known.sockets.retain(|(held, _)| *held != socket);
        let popped = if known.sockets.len() == DEVICE_SOCKETS {
            known.sockets.pop_front().map(|(popped, _)| popped)
        } else {
            None
        };
        known.sockets.push_back((socket, delivery));
        known.held_at = now;
        self.unrecorded.retain(|unrecorded| *unrecorded != socket);
        // The oldest socket of a device past `DEVICE_SOCKETS` may still hold.
        if let Some(popped) = popped {
            self.unrecord(popped);
        }
    }

    /// A same-socket re-init moved `socket` from registration `from` to `to`. A record
    /// the move empties is that client replaced, not gone: dropped with no departure.
    /// Debts outlive records, and earlier sends on `socket` keep their own `Delivery`.
    fn moved(&mut self, from: &Device, to: &Device, socket: u64) {
        if from == to {
            return;
        }
        if let Some(index) = self.known.iter().position(|known| known.device == *from) {
            let known = &mut self.known[index];
            known.sockets.retain(|(held, _)| *held != socket);
            if known.sockets.is_empty() {
                self.known.remove(index);
            }
        }
    }

    /// Remembers a socket whose record a cap dropped, while it may still hold.
    fn unrecord(&mut self, socket: u64) {
        if self.unrecorded.len() == UNRECORDED_SOCKETS {
            self.unrecorded.pop_front();
            self.unrecorded_overflow = true;
        }
        self.unrecorded.push_back(socket);
    }

    /// The devices behind `live` hold the account now. A registration is forgotten
    /// once it last held the account longer than the TTL ago; a bare socket's record
    /// as soon as it leaves, leaving only the time it left.
    fn held(&mut self, live: &[u64], now: Instant) {
        let mut departed = 0;
        self.known.retain_mut(|known| {
            let holding = known
                .sockets
                .iter()
                .any(|(socket, _)| live.contains(socket));
            if holding {
                known.held_at = now;
            }
            match known.device {
                Device::Registration(_) => {
                    now.saturating_duration_since(known.held_at) < UNHEARD_TTL
                }
                Device::Socket(_) => {
                    departed += usize::from(!holding);
                    holding
                }
            }
        });
        for _ in 0..departed {
            self.depart_bare(now);
        }
        // A holder whose record a cap dropped can leave unseen: hold later ends until
        // 30 min after it was last seen holding.
        self.unrecorded.retain(|socket| live.contains(socket));
        let recorded = |socket: &u64| {
            self.known
                .iter()
                .any(|known| known.sockets.iter().any(|(held, _)| held == socket))
        };
        let untracked = self.unrecorded_overflow && live.iter().any(|socket| !recorded(socket));
        self.unrecorded_overflow = untracked;
        if !self.unrecorded.is_empty() || untracked {
            self.overflowed_at = Some(now);
        }
        self.bare_left
            .retain(|left| now.saturating_duration_since(*left) < UNHEARD_TTL);
    }

    fn depart_bare(&mut self, now: Instant) {
        if self.bare_left.len() == KNOWN_DEVICES {
            self.bare_left.pop_front();
            self.overflowed_at = Some(now);
        }
        self.bare_left.push_back(now);
    }

    /// Bare sockets that left within the TTL.
    fn bare_departed(&self) -> usize {
        self.bare_left.len()
    }

    /// Whether a cap dropped a record or departure within the TTL.
    fn overflowed(&self, now: Instant) -> bool {
        self.overflowed_at
            .is_some_and(|at| now.saturating_duration_since(at) < UNHEARD_TTL)
    }

    /// The device behind `socket` and its numbered queue, as its join named them.
    fn of(&self, socket: u64) -> (Device, Option<Arc<crate::out::Delivery>>) {
        self.known
            .iter()
            .find_map(|known| {
                let (_, delivery) = known.sockets.iter().find(|(held, _)| *held == socket)?;
                Some((known.device.clone(), Some(delivery.clone())))
            })
            .unwrap_or((Device::Socket(socket), None))
    }

    /// Registrations that held the account within the TTL; a bare socket that
    /// left never comes back as itself.
    fn registrations(&self) -> impl Iterator<Item = &Device> {
        self.known
            .iter()
            .map(|known| &known.device)
            .filter(|device| matches!(device, Device::Registration(_)))
    }
}

/// A device a kept outcome is owed to, and its sends there.
struct Owed {
    device: Device,
    sent: Vec<Sent>,
}

/// An outcome someone may not have seen. It is kept, until `UNHEARD_TTL`, while
/// any debt below is unsettled; while kept, every device not in `heard` is
/// replayed it on joining. Debts, and who may settle each:
/// - `owed`: a named device (told, or a registration away). Only its own Pong.
/// - `unheld_waiting`: nobody held the account and no bare client left within the
///   TTL. Any joiner not owed it takes it; then only that joiner's Pong settles it.
/// - `bare_held`: a bare client gone, told it or left within the TTL before it.
///   Nobody: bare clients cannot be told apart, so any bare join paying another's
///   debt could lose it. It holds the entry to its expiry, so a bare client may be
///   told it more than once within 30 min, never zero times.
/// - `evicted`: a named device dropped past `OWED_DEVICES`; or, within the TTL, a
///   `Devices` cap dropping a record or departure, or a socket whose record a cap
///   dropped (`KNOWN_DEVICES` or `DEVICE_SOCKETS`) last seen holding. Nobody: it
///   holds the entry to its expiry, so the device is replayed it when it returns.
///
/// Named devices settle precisely; only the unrecordable is held to expiry.
struct Unheard {
    /// When it happened: a replay never extends its life past `UNHEARD_TTL`.
    at: Instant,
    unheld_waiting: usize,
    bare_held: bool,
    evicted: bool,
    /// Each device not yet proved to have it: those told, and those that held
    /// the account within the TTL. A device's proof leaves the others owed, and a
    /// debt outlives the device's record in `Devices`: a registration evicted
    /// past `KNOWN_DEVICES` still keeps the entry, and so the sleeping phone's replay.
    owed: Vec<Owed>,
    /// Devices proved to have it, never told again.
    heard: Vec<Device>,
    /// An error's message, for the stop notice; None for an outcome notice.
    error: Option<String>,
    /// The frame replayed to a page that missed it.
    frame: String,
    /// The order a stop's retrying warning names: a later end of that cancel supersedes it.
    retrying: Option<String>,
    /// A chase's end: kept past a dispose for the account's next init.
    end: bool,
    counted: Counted,
}

impl Unheard {
    /// Moves each device whose send was proved from owed to heard.
    fn settle(&mut self, proved: impl Fn(&Sent) -> bool) {
        let heard = &mut self.heard;
        self.owed.retain(|owed| {
            let proved = owed.sent.iter().any(&proved);
            if proved {
                if heard.len() == HEARD_DEVICES {
                    heard.remove(0);
                }
                heard.push(owed.device.clone());
            }
            !proved
        });
    }

    /// Whether `device`, joining on `socket`, has yet to be sent it there.
    fn owed_on(&self, device: &Device, socket: u64) -> bool {
        !self.heard.contains(device)
            && !self.owed.iter().any(|owed| {
                owed.device == *device && owed.sent.iter().any(|sent| sent.socket == socket)
            })
    }

    /// A socket that named no registration and is gone can only come back as a
    /// new bare socket, unrecognisable: its debt holds the entry to its expiry.
    fn forget_gone_sockets(&mut self, live: &[u64]) {
        let owed = self.owed.len();
        self.owed.retain(|owed| match owed.device {
            Device::Socket(socket) => live.contains(&socket),
            Device::Registration(_) => true,
        });
        self.bare_held |= self.owed.len() < owed;
    }

    /// A device not yet owed it takes the unheld debt, if any. Past `OWED_DEVICES`
    /// the oldest device already sent it, else the oldest, is evicted and holds the
    /// entry to its expiry.
    fn sent(&mut self, device: Device, sent: Sent) {
        if !self.owed.iter().any(|owed| owed.device == device) {
            self.unheld_waiting = self.unheld_waiting.saturating_sub(1);
            if self.owed.len() == OWED_DEVICES {
                let oldest = self.owed.iter().position(|owed| !owed.sent.is_empty());
                self.owed.remove(oldest.unwrap_or(0));
                self.evicted = true;
            }
        }
        owe(&mut self.owed, device, Some(sent));
    }
}

/// Adds `sent` to what `device` is owed, keeping its latest sends.
fn owe(owed: &mut Vec<Owed>, device: Device, sent: Option<Sent>) {
    let index = match owed.iter().position(|owed| owed.device == device) {
        Some(index) => index,
        None => {
            owed.push(Owed {
                device,
                sent: Vec::new(),
            });
            owed.len() - 1
        }
    };
    if let Some(sent) = sent {
        let sends = &mut owed[index].sent;
        if sends.len() == DEVICE_SOCKETS {
            sends.remove(0);
        }
        sends.push(sent);
    }
}

/// Keeps `entry`, dropping this account's oldest at its cap or at the box's.
fn keep(unheard: &mut VecDeque<Unheard>, entry: Unheard) {
    if unheard.len() >= UNHEARD_PER_ACCOUNT || entry.counted.over_cap() {
        unheard.pop_front();
    }
    unheard.push_back(entry);
}

/// Whether `kept` is still owed to some device, once its proved sends are settled.
fn still_owed(kept: &mut Unheard, proved: impl Fn(&Sent) -> bool) -> bool {
    kept.settle(proved);
    kept.at.elapsed() < UNHEARD_TTL
        && (kept.unheld_waiting > 0 || kept.bare_held || kept.evicted || !kept.owed.is_empty())
}

/// A page that was away must not hear that a cancel is still retrying once
/// its end is known.
fn drop_superseded(unheard: &mut VecDeque<Unheard>, op: &str, data: &str) {
    if !matches!(op, "warning" | "error") {
        return;
    }
    let text = notice_text(data);
    let settled = safe_cex_chaser::settled_orders(&text);
    if !settled.is_empty() {
        unheard.retain(|kept| {
            kept.retrying
                .as_deref()
                .is_none_or(|id| !settled.contains(&id))
        });
    }
}

/// The order a retrying warning names, so its end can supersede it.
fn retrying_of(op: &str, data: &str) -> Option<String> {
    (op == "warning")
        .then(|| safe_cex_chaser::retrying_order(&notice_text(data)).map(str::to_owned))
        .flatten()
}

/// An algo notice's text: chaser notices are JSON strings.
fn notice_text(data: &str) -> std::borrow::Cow<'_, str> {
    serde_json::from_str::<String>(data).map_or(std::borrow::Cow::Borrowed(data), Into::into)
}

/// Bound on settling chaser cancels before the engine is disposed anyway.
const SHUTDOWN_DEADLINE: Duration = Duration::from_secs(10);
// An unanswered TWAP cancel is reported, naming its slices, before disposal.
const _: () =
    assert!((safe_cex_algo_twap::CANCEL_BOUND_MS as u128) < SHUTDOWN_DEADLINE.as_millis());

pub const OPS: [&str; 12] = [
    "chaser:start",
    "chaser:amend",
    "chaser:terminate",
    "chaser:terminateAll",
    "twap:start",
    "twap:amend",
    "twap:resume",
    "twap:cleanup",
    "twap:pause",
    "twap:stop",
    "twap:state",
    "exec",
];

pub(crate) struct Port {
    handle: AccountHandle,
    /// Changes when the feed rejoins after the account dropped it.
    client: Cell<u64>,
    store: RefCell<AlgoStore>,
    subscribers: RefCell<Vec<mpsc::UnboundedSender<Change>>>,
    next: Cell<CommandId>,
    pending: RefCell<HashMap<CommandId, PendingAlgoCommand>>,
    /// Commands whose pre-dispatch refusal settles them `NotSent`: Resident Auto SL writes (which
    /// also retain native write evidence) and the host's own venue reads (`venue_answer`).
    resident_commands: RefCell<std::collections::HashSet<CommandId>>,
    /// The resident Auto SL's inputs, where the account runs one.
    resident: std::cell::OnceCell<mpsc::UnboundedSender<crate::resident_auto_stop::Input>>,
    name: String,
    who: crate::audit::Who,
    emit: Emit,
    broadcast: Broadcast,
    placed: crate::accounts::PlacedSymbols,
    /// A send proves nothing until the socket's Pong answers a later Ping.
    unheard: RefCell<VecDeque<Unheard>>,
    /// The devices that joined, and when each last held the account.
    devices: RefCell<Devices>,
    /// Errors raised so far, to tell whether a shutdown raised any.
    errors: Cell<u64>,
    /// The account has a browser signer link (COSIGNED).
    page_signs: bool,
    running: Arc<Running>,
    /// AGT-37 host notifications; `None` when the lane is off.
    tap: Option<Rc<crate::algo_notify::Tap>>,
    #[cfg(test)]
    dispatched_authorities: RefCell<Vec<safe_cex_engine::CommandAuthority>>,
    /// The algos' own orders a stop has yet to see cancelled.
    own_orders: stop::OwnOrders,
}

#[path = "algo_stop.rs"]
mod stop;
pub(crate) use stop::LeavingPage;

struct PendingAlgoCommand {
    sender: oneshot::Sender<Result<String, VenueError>>,
    keep_partial_effects: bool,
}

/// Typed EXEC and nuke keep their initiating registration even when another
/// holder keeps the account resident. Check the guard before every native leg.
struct GuardedActionPort {
    port: Rc<Port>,
    guard: crate::order_actions::ActionGuard,
    keep_partial_effects: bool,
}

/// Whether a cancel only removes risk, so it may still go out after the nuke's limit. One of
/// an order that can only reduce a position does not, until that position is confirmed closed.
fn cancel_removes_risk(store: &AlgoStore, command: &Command, reduces: Option<&str>) -> bool {
    let ids: Vec<&str> = match command {
        Command::CancelOrders { ids, .. } => ids.iter().map(String::as_str).collect(),
        Command::CancelOrdersWithSymbols { orders, .. } => {
            orders.iter().map(|order| order.id.as_str()).collect()
        }
        _ => return false,
    };
    let closed = |symbol: &str| {
        store
            .loaded
            .as_ref()
            .is_some_and(|loaded| loaded.positions && loaded.positions_complete)
            && !store
                .positions
                .iter()
                .any(|row| row.symbol == symbol && (row.contracts != 0. || row.notional != 0.))
    };
    reduces.is_none_or(closed)
        && ids.iter().filter_map(|id| store.order(id)).all(|order| {
            let protects = order.reduce_only
                || order.close == Some(true)
                || matches!(
                    order.kind,
                    OrderType::StopLoss | OrderType::TakeProfit | OrderType::TrailingStopLoss
                );
            !protects || closed(&order.symbol)
        })
}

impl AccountPort for GuardedActionPort {
    fn store(&self) -> Ref<'_, AlgoStore> {
        self.port.store()
    }
    fn subscribe(&self) -> mpsc::UnboundedReceiver<Change> {
        self.port.subscribe()
    }
    fn next_command_id(&self) -> CommandId {
        self.port.next_command_id()
    }
    fn manages(&self, command: &Command) {
        self.port.manages(command)
    }
    fn command(&self, command: Command) -> CommandFuture {
        if let Err(message) = self.guard.check() {
            return Box::pin(
                async move { Err(VenueError::new(message).outcome(Outcome::Unknown)) },
            );
        }
        let guard = self.guard.clone();
        self.port.dispatch_command(
            command,
            self.keep_partial_effects,
            None,
            Some(Arc::new(move || guard.check())),
        )
    }
    fn cancel_own_orders(&self, command: Command, reduces: Option<&str>) -> CommandFuture {
        let removes_risk = cancel_removes_risk(&self.port.store.borrow(), &command, reduces);
        let checked = if removes_risk {
            self.guard.check_cleanup()
        } else {
            self.guard.check()
        };
        if let Err(message) = checked {
            // Nothing left this server, so a later try may still be allowed.
            return Box::pin(
                async move { Err(VenueError::new(message).outcome(Outcome::NotSent)) },
            );
        }
        let guard = self.guard.clone();
        let fence: safe_cex_native::CommandFence = if removes_risk {
            Arc::new(move || guard.check_cleanup())
        } else {
            Arc::new(move || guard.check())
        };
        self.port.dispatch_command(command, true, None, Some(fence))
    }
    fn capabilities(&self) -> safe_cex_engine::Capabilities {
        self.port.capabilities()
    }
    fn emit(&self, op: &str, data: String) {
        self.port.emit(op, data);
    }
}

impl AccountPort for Port {
    fn store(&self) -> Ref<'_, AlgoStore> {
        self.store.borrow()
    }
    fn subscribe(&self) -> mpsc::UnboundedReceiver<Change> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.subscribers.borrow_mut().push(tx);
        rx
    }
    fn next_command_id(&self) -> CommandId {
        let id = self.next.get().wrapping_add(1).max(1);
        self.next.set(id);
        id
    }
    fn manages(&self, command: &Command) {
        self.handle.manage_orders(self.client.get(), command)
    }
    fn command(&self, command: Command) -> CommandFuture {
        self.dispatch_command(command, false, None, None)
    }
    fn command_with_authority(
        &self,
        command: Command,
        authority: safe_cex_engine::CommandAuthority,
    ) -> CommandFuture {
        self.dispatch_command(command, false, Some(authority), None)
    }
    fn emit(&self, op: &str, data: String) {
        self.running
            .algo_snapshots
            .lock()
            .unwrap()
            .observe(op, &data);
        if let Some(tap) = &self.tap {
            tap.observe(op, &data);
        }
        drop_superseded(&mut self.unheard.borrow_mut(), op, &data);
        if op == "error" {
            self.errors.set(self.errors.get() + 1);
            crate::state::Log::warn(&format!("algo error {}: {data}", self.name));
            let frame = algo_error(&self.name, &data);
            self.keep_unheard(Some(data), frame.clone(), frame, None, false);
            return;
        }
        let retrying = retrying_of(op, &data);
        if owed_on_rejoin(op) {
            // Every tab, as errors are: a non-signing tab that never hears a chase
            // end reports it as lost ("Hosted server stopped reporting it").
            let replay = algo_msg(&self.name, op, replayed(op, &data));
            let live = algo_msg(&self.name, op, data);
            self.keep_unheard(None, live, replay, retrying, is_algo_end(op));
            return;
        }
        // Every tab on the account, not only the one that signs.
        (self.broadcast)(Some(algo_msg(&self.name, op, data)));
    }
    fn capabilities(&self) -> safe_cex_engine::Capabilities {
        *self.handle.capabilities()
    }
}

/// Counts an automation as pending work from its first order's hand-off until its route is
/// answered, so a drain waits for it.
struct AutomationSent(Arc<Running>);

impl AutomationSent {
    fn new(running: &Arc<Running>) -> Self {
        running.automations.fetch_add(1, Ordering::AcqRel);
        Self(running.clone())
    }
}

impl Drop for AutomationSent {
    fn drop(&mut self) {
        self.0.automations.fetch_sub(1, Ordering::AcqRel);
        self.0
            .ended
            .send_modify(|revision| *revision = revision.wrapping_add(1));
    }
}

/// Why `may_start` said no.
fn not_started(deadline_ms: u64) -> crate::automation::Reason {
    if crate::accounts::now_ms() >= deadline_ms {
        crate::automation::Reason::Expired
    } else {
        crate::automation::Reason::NoSession
    }
}

/// `automation::Run`'s send gates, carried to its order legs.
struct AutomationGates {
    deadline_ms: u64,
    may_start: std::sync::Arc<dyn Fn() -> bool + Send + Sync>,
    authority: Option<safe_cex_engine::CommandAuthority>,
    started: Arc<AtomicBool>,
    running: Arc<Running>,
    /// The account's automation turn, let go when the last leg settles or the task is dropped.
    _turn: std::sync::Arc<crate::automation_lanes::Turn>,
}

/// An automation's placements (TEAL-656), each through the socket's own translator, typed
/// command and receipt builder. A `close longs` runs every leg under the one intent, so only a
/// single order carries the intent as its caller ID.
async fn run_automation_orders(
    port: Rc<Port>,
    venue: String,
    orders: Vec<Value>,
    intent_id: String,
    gates: AutomationGates,
    audit: serde_json::Map<String, Value>,
    reply: oneshot::Sender<crate::automation::RunResult>,
) {
    let AutomationGates {
        deadline_ms,
        may_start,
        authority,
        started,
        running,
        _turn,
    } = gates;
    let mut pending = None;
    let single = orders.len() == 1;
    let intent = Value::String(intent_id.clone());
    let mut receipts = Vec::with_capacity(orders.len());
    for mut order in orders {
        let not_sent =
            |message: &str| Err(serde_json::json!({"message": message, "outcome": "notSent"}));
        let Some(params) = order.as_object_mut() else {
            receipts.push(crate::session::delegated_intent_receipt(
                &intent,
                None,
                0,
                not_sent("not sent: invalid order"),
            ));
            continue;
        };
        let client_id = (single
            && !crate::order_contract::bybit_protection(&venue, params)
            && !crate::order_contract::trigger_refuses_caller_id(&venue, params))
        .then(|| crate::order_contract::client_order_id(&venue, &intent_id))
        .flatten();
        let method = match &client_id {
            Some(id) => {
                params.insert("clientOrderId".into(), id.clone().into());
                "placeOrderWithClientOrderId"
            }
            None => "placeOrder",
        };
        let capabilities = port.capabilities();
        let command = match crate::methods::translate_delegated(
            &venue,
            method,
            &[order],
            &capabilities,
            &[],
            false,
        ) {
            Ok(plans) if plans.len() == 1 => match plans.into_iter().next() {
                Some(
                    crate::methods::Plan::Command { command, .. }
                    | crate::methods::Plan::AfterLoad { command, .. },
                ) => Ok(command),
                _ => Err("not sent: this order shape is not available".to_owned()),
            },
            Ok(_) => Err("not sent: this order shape is not available".to_owned()),
            Err(refused) => Err(refused.message),
        };
        let mut command = match command {
            Ok(command) => command,
            Err(message) => {
                receipts.push(crate::session::delegated_intent_receipt(
                    &intent,
                    None,
                    0,
                    not_sent(&message),
                ));
                continue;
            }
        };
        let legs = crate::order_contract::bracket_protective_legs(&venue, &command);
        let id = port.next_command_id();
        command["command"] = id.into();
        // The resident's own write: a pre-dispatch refusal settles it, partial evidence is kept.
        port.resident_commands.borrow_mut().insert(id);
        let _unmark = Unmark(Rc::downgrade(&port), id);
        let Ok(typed) = safe_cex_engine::command::decode_command(&command.to_string()) else {
            receipts.push(crate::session::delegated_intent_receipt(
                &intent,
                None,
                0,
                not_sent("not sent: invalid order"),
            ));
            continue;
        };
        // Every check and the hand-off run under one admission.
        // A leg starting past the envelope's life, or once the resident key stopped signing,
        // is not sent; earlier legs keep their outcome.
        let sent = {
            let admission = running.user.get().map(|user| user.admit());
            if matches!(admission, Some(Err(_))) {
                Err(crate::automation::Reason::Draining)
            } else if !may_start() {
                Err(not_started(deadline_ms))
            } else {
                started.store(true, Ordering::Release);
                pending.get_or_insert_with(|| AutomationSent::new(&running));
                Ok(port.dispatch(
                    typed,
                    false,
                    authority.clone(),
                    None,
                    AUTOMATION_ORIGIN,
                    audit.clone(),
                ))
            }
        };
        let sent = match sent {
            Ok(sent) => sent,
            Err(reason) => {
                if receipts.is_empty() {
                    let _ = reply.send(crate::automation::RunResult::Refused(reason));
                    return;
                }
                receipts.push(crate::session::delegated_intent_receipt(
                    &intent,
                    None,
                    0,
                    not_sent(match reason {
                        crate::automation::Reason::Draining => {
                            "not sent: the cloud server is moving this account"
                        }
                        crate::automation::Reason::Expired => "not sent: the automation expired",
                        _ => "not sent: the account is no longer Delegated",
                    }),
                ));
                continue;
            }
        };
        let answer = match sent.await {
            Ok(text) => serde_json::from_str(&text).map_err(|_| {
                serde_json::json!({"message": "We couldn’t confirm this order. It may still be open. Check your open orders before trying again.", "outcome": "unknown"})
            }),
            Err(error) => Err(serde_json::to_value(&error)
                .unwrap_or_else(|_| serde_json::json!({"message": "Order outcome unknown", "outcome": "unknown"}))),
        };
        receipts.push(crate::session::delegated_intent_receipt(
            &intent,
            client_id.as_deref(),
            legs,
            answer,
        ));
    }
    let _ = reply.send(crate::automation::RunResult::Orders(receipts));
}

#[cfg(test)]
impl Port {
    /// The algo host's port on `account`, as `run` builds it, with no tab attached.
    pub(crate) fn on(account: &crate::accounts::Account) -> Self {
        Self {
            handle: account.handle.clone(),
            client: Cell::new(5),
            store: RefCell::default(),
            subscribers: RefCell::default(),
            next: Cell::new(0),
            pending: RefCell::default(),
            resident_commands: RefCell::default(),
            resident: Default::default(),
            name: "main".into(),
            who: crate::audit::Who {
                user: "A".into(),
                account: "main".into(),
                venue: "bybit".into(),
            },
            emit: Box::new(|_| {}),
            broadcast: Box::new(|_| Holding::default()),
            placed: account.placed.clone(),
            unheard: RefCell::default(),
            devices: RefCell::default(),
            errors: Cell::new(0),
            running: account.running.clone(),
            page_signs: false,
            tap: None,
            dispatched_authorities: RefCell::default(),
            own_orders: stop::OwnOrders::default(),
        }
    }

    pub(crate) fn is_waiting(&self) -> bool {
        !self.pending.borrow().is_empty()
    }

    /// The authorities commands were handed to the engine under, in order.
    pub(crate) fn dispatched_authorities(&self) -> Vec<safe_cex_engine::CommandAuthority> {
        self.dispatched_authorities.borrow().clone()
    }
}

impl Port {
    /// A feed that rejoined sent its commands' completions to the dropped client: each
    /// still awaited ends unknown.
    pub(crate) fn interrupt_pending(&self) {
        for (_, waiter) in self.pending.borrow_mut().drain() {
            let mut error = VenueError::new(
                "The account connection was interrupted. Check your open orders before trying again.",
            );
            error.outcome = Some(Outcome::Unknown);
            let _ = waiter.sender.send(Err(error));
        }
    }

    /// A command over the account handle; `authority` fences every request it owns (TEAL-872)
    /// and `fence` stops its unsent writes at the caller's deadline (TEAL-930).
    fn dispatch_command(
        &self,
        command: Command,
        keep_partial_effects: bool,
        authority: Option<safe_cex_engine::CommandAuthority>,
        fence: Option<safe_cex_native::CommandFence>,
    ) -> CommandFuture {
        let extra = serde_json::Map::new();
        self.dispatch(
            command,
            keep_partial_effects,
            authority,
            fence,
            ALGO_ORIGIN,
            extra,
        )
    }

    /// `dispatch_command` whose audit line names `origin` and carries `extra` beside the
    /// command's own fields (an automation's trigger, input and market, TEAL-656).
    fn dispatch(
        &self,
        command: Command,
        keep_partial_effects: bool,
        authority: Option<safe_cex_engine::CommandAuthority>,
        fence: Option<safe_cex_native::CommandFence>,
        origin: &'static str,
        extra: serde_json::Map<String, Value>,
    ) -> CommandFuture {
        if !self.running.io_allowed() {
            return Box::pin(async {
                Err(
                    VenueError::new("The server connection expired; no new orders were sent")
                        .kind(ErrorKind::VenueUnavailable)
                        .outcome(Outcome::NotSent),
                )
            });
        }
        if let Command::PlaceOrders { orders, .. } = &command {
            self.placed
                .record(orders.iter().map(|order| order.symbol.as_str()));
        }
        let audit = crate::audit::typed(&command).map(|mut fields| {
            fields.extend(extra);
            AuditLine {
                who: self.who.clone(),
                origin,
                fields,
                write: |line| println!("{line}"),
            }
        });
        // the resident's own writes carry an authority and are its own; an automation's are not
        let watch = match (&command, self.resident.get()) {
            (Command::PlaceOrders { orders, .. }, Some(resident))
                if authority.is_none() || origin == AUTOMATION_ORIGIN =>
            {
                let resident = resident.clone();
                crate::resident_auto_stop::watch_whole_orders(
                    &self.who.venue,
                    orders,
                    move |input| {
                        let _ = resident.send(input);
                    },
                )
            }
            _ => None,
        };
        #[cfg(test)]
        if let Some(authority) = &authority {
            self.dispatched_authorities
                .borrow_mut()
                .push(authority.clone());
        }
        let id = command.completion_id();
        let (tx, rx) = oneshot::channel();
        if let Some(id) = id {
            self.pending.borrow_mut().insert(
                id,
                PendingAlgoCommand {
                    sender: tx,
                    keep_partial_effects,
                },
            );
        }
        let sent = self.running.send_algo_command(|| {
            self.handle
                .command_guarded(self.client.get(), command, authority, fence)
        });
        if !sent && let Some(id) = id {
            self.pending.borrow_mut().remove(&id);
        }
        Box::pin(async move {
            let result = if !sent {
                let mut error = VenueError::new("account is busy; command not sent");
                error.outcome = Some(Outcome::NotSent);
                Err(error)
            } else {
                match id {
                    Some(_) => rx.await.unwrap_or_else(|_| {
                        let mut error = VenueError::new("account stopped");
                        error.outcome = Some(Outcome::Unknown);
                        Err(error)
                    }),
                    None => Ok("null".into()),
                }
            };
            if let Some(watch) = watch {
                match &result {
                    Ok(ids) => watch.answered(&serde_json::from_str(ids).unwrap_or_default()),
                    // `settle` drops a rejection's kept orders here, so only this proves nothing rests
                    Err(error) if error.outcome == Some(Outcome::NotSent) => watch.had_no_effect(),
                    Err(_) => {}
                }
            }
            if let Some(audit) = audit {
                audit.settled(crate::audit::venue_result(&result));
            }
            result
        })
    }
}

/// Removes restore rows the release stopped; returns their ids.
fn drop_released_restores(rows: &mut Vec<Value>, released: impl Fn(&str) -> bool) -> Vec<String> {
    let mut dropped = Vec::new();
    rows.retain(|row| match row.get("id").and_then(Value::as_str) {
        Some(id) if released(id) => {
            dropped.push(id.to_owned());
            false
        }
        _ => true,
    });
    dropped
}

/// A chase or TWAP start refused for its option symbol (TEAL-426): nothing
/// started. The whole refusal must match the requested symbol's, so an error
/// that merely echoes the refusal's words cannot settle a receipt notSent.
fn is_option_start_refusal(op: &str, data: &str, error: &str) -> bool {
    let (algo, path) = match op {
        "chaser:start" => ("Chase", "/symbol"),
        "twap:start" => ("TWAP", "/activeMarket/symbol"),
        _ => return false,
    };
    serde_json::from_str::<Value>(data)
        .ok()
        .as_ref()
        .and_then(|data| data.pointer(path))
        .and_then(Value::as_str)
        .is_some_and(|symbol| error == safe_cex_algos::option_refusal(algo, symbol))
}

/// An algo's reply as the worker posted it: `{op, data}` with `data` verbatim.
/// The web spreads an array `data` into listener arguments and wraps a lone
/// value, so wrapping here nested arrays and turned `twap:stateUpdate`'s
/// object into an array its handler discards.
fn algo_msg(account_name: &str, op: &str, data: String) -> String {
    let data: Value = serde_json::from_str(&data).unwrap_or(Value::String(data));
    crate::envelope::msg(account_name, op, data)
}

fn algo_error(account_name: &str, data: &str) -> String {
    let data: Value = serde_json::from_str(data).unwrap_or_else(|_| Value::String(data.to_owned()));
    crate::envelope::algo_error(account_name, data)
}

/// One notice per stopped algo, and with `may_rest` that its orders may still be
/// open: with no browser, a cancel cannot be signed.
fn fee_stop_output(
    chasers: &[ActiveChaser],
    twaps: &[Value],
    store: &AlgoStore,
    name: &str,
) -> Kept {
    Kept {
        notices: stop_notices(
            chasers,
            twaps,
            store,
            "its builder fee policy changed",
            true,
        ),
        ends: twaps
            .iter()
            .filter_map(|twap| {
                let id = twap["id"].as_str()?;
                Some(algo_msg(
                    name,
                    "twap:complete",
                    serde_json::json!({"id": id, "end": "stopped"}).to_string(),
                ))
            })
            .collect(),
    }
}

fn stop_notices(
    chasers: &[ActiveChaser],
    twaps: &[Value],
    store: &AlgoStore,
    reason: &str,
    may_rest: bool,
) -> Vec<Notice> {
    // A slice's stop is its TWAP's: one notice per user action.
    let told_by_twap = |chase: &&ActiveChaser| {
        chase.twap_id.as_deref().is_some_and(|twap_id| {
            twaps
                .iter()
                .any(|twap| twap["id"].as_str() == Some(twap_id))
        })
    };
    let chases = chasers
        .iter()
        .filter(|chase| !told_by_twap(chase))
        .map(|chase| {
            let resting = may_rest
                && chase.current_order_ids.iter().any(|id| {
                    store.order(id).is_none_or(|order| {
                        !matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled)
                    })
                });
            let check = if resting {
                " Its order may still be open. Check your open orders."
            } else {
                ""
            };
            Notice {
                text: format!("Chase on {} stopped: {reason}.{check}", chase.symbol),
                algo: Some(AlgoRef {
                    kind: "chase",
                    id: chase.id.clone(),
                }),
                code: None,
            }
        });
    let twaps = twaps.iter().map(|twap| {
        let market = twap["activeMarket"]["symbol"]
            .as_str()
            .unwrap_or("this account");
        let check = if may_rest {
            " Its orders may still be open. Check your open orders."
        } else {
            ""
        };
        Notice {
            text: format!("TWAP on {market} stopped: {reason}.{check}"),
            algo: Some(AlgoRef {
                kind: "twap",
                id: twap["id"].as_str().unwrap_or_default().to_owned(),
            }),
            code: None,
        }
    });
    chases.chain(twaps).collect()
}

/// Errors a page may have missed, as one notice the way they were always told.
fn errors_notice(errors: Vec<String>) -> Option<Notice> {
    (!errors.is_empty()).then(|| Notice {
        text: errors.join("\n"),
        algo: None,
        code: None,
    })
}

const ALGO_ORIGIN: &str = "algo";
const AUTOMATION_ORIGIN: &str = "automation";

/// A command's audit line, also written if its waiter gives up before the
/// result (a chaser's bounded cancel), whose answer nothing then hears.
struct AuditLine {
    who: crate::audit::Who,
    origin: &'static str,
    fields: serde_json::Map<String, Value>,
    write: fn(&Value),
}

impl AuditLine {
    fn settled(self, result: Value) {
        (self.write)(&crate::audit::line(
            &self.who,
            self.origin,
            &self.fields,
            result,
        ));
        std::mem::forget(self);
    }
}

impl Drop for AuditLine {
    fn drop(&mut self) {
        let result = serde_json::json!({
            "message": "no answer before the caller stopped waiting; the command may still complete",
            "outcome": "unknown",
        });
        (self.write)(&crate::audit::line(
            &self.who,
            self.origin,
            &self.fields,
            result,
        ));
    }
}

/// The terminateAll audit result: ok only when every cancel settled.
fn shutdown_result(deadline_passed: bool, errors_raised: bool) -> Value {
    if deadline_passed {
        serde_json::json!({"message": "cancels unsettled: shutdown deadline passed; orders may rest"})
    } else if errors_raised {
        serde_json::json!({"message": "cancels failed; orders may rest"})
    } else {
        "ok".into()
    }
}

impl Port {
    /// Drops what no device is owed any more.
    fn prune(&self, unheard: &mut VecDeque<Unheard>) {
        unheard.retain_mut(|kept| still_owed(kept, Sent::proved));
    }

    /// Marks the devices holding the account now as holding it.
    fn mark_held(&self) -> Vec<u64> {
        let live = (self.broadcast)(None).live;
        self.devices.borrow_mut().held(&live, Instant::now());
        live
    }

    /// Sends `live` to every live holder and keeps `replay` for each device that
    /// may have missed it: those told, until proved, and those known but away.
    fn keep_unheard(
        &self,
        error: Option<String>,
        live: String,
        replay: String,
        retrying: Option<String>,
        end: bool,
    ) {
        let holders: Vec<_> = self
            .mark_held()
            .into_iter()
            .map(|socket| {
                let (device, delivery) = self.devices.borrow().of(socket);
                let before = delivery.as_ref().map_or(0, |delivery| delivery.queued());
                (socket, device, delivery, before)
            })
            .collect();
        let holding = (self.broadcast)(Some(live));
        let mut owed: Vec<Owed> = Vec::new();
        for socket in &holding.live {
            let (device, delivery, before) = match holders.iter().find(|held| held.0 == *socket) {
                Some((_, device, delivery, before)) => (device.clone(), delivery.clone(), *before),
                // Joined between the two reads: its send cannot be bounded, so never proved.
                None => (self.devices.borrow().of(*socket).0, None, 0),
            };
            let after = delivery.as_ref().map_or(0, |delivery| delivery.queued());
            let sent = Sent {
                socket: *socket,
                delivery,
                before,
                after,
            };
            owe(&mut owed, device, Some(sent));
        }
        for device in self.devices.borrow().registrations() {
            owe(&mut owed, device.clone(), None);
        }
        let now = Instant::now();
        // A bare client that left before this end comes back unrecognised, and a cap
        // may have dropped a device the end is owed to: both hold it to expiry.
        let (bare_departed, overflowed) = {
            let devices = self.devices.borrow();
            (devices.bare_departed() > 0, devices.overflowed(now))
        };
        let mut unheard = self.unheard.borrow_mut();
        self.prune(&mut unheard);
        let entry = Unheard {
            at: now,
            unheld_waiting: usize::from(holding.live.is_empty() && !bare_departed),
            bare_held: bare_departed,
            evicted: overflowed,
            owed,
            heard: Vec::new(),
            error,
            frame: replay,
            retrying,
            end,
            counted: Counted::new(self.running.unheard_budget, now),
        };
        keep(&mut unheard, entry);
    }

    /// At a dispose or fence with no browser: the unheard errors as one notice,
    /// and the chase ends' frames.
    fn take_unheard_for_dispose(&self) -> (Option<Notice>, Vec<String>) {
        let mut errors = Vec::new();
        let mut ends = Vec::new();
        for mut kept in self.unheard.borrow_mut().drain(..) {
            if !still_owed(&mut kept, Sent::proved) {
                continue;
            }
            match kept.error {
                Some(error) => errors.push(serde_json::from_str(&error).unwrap_or(error)),
                None if kept.end => ends.push(kept.frame),
                None => {}
            }
        }
        (errors_notice(errors), ends)
    }

    /// Replays to a joining socket, through its own outbox, what its device was
    /// not yet sent there. Each stays kept until that socket's Pong proves it.
    fn replay_for_join(
        &self,
        socket: u64,
        device: Option<Arc<str>>,
        replaces: Option<Reinit>,
        outbox: &safe_cex_remote_signer::Outbox,
        delivery: Arc<crate::out::Delivery>,
    ) -> Vec<String> {
        let as_device =
            |id: Option<Arc<str>>| id.map_or(Device::Socket(socket), Device::Registration);
        let device = as_device(device);
        {
            let mut devices = self.devices.borrow_mut();
            if let Some(replaced) = replaces {
                devices.moved(&as_device(replaced.previous), &device, socket);
            }
            devices.joined(&device, socket, delivery.clone(), Instant::now());
        }
        let live = self.mark_held();
        let mut unheard = self.unheard.borrow_mut();
        self.prune(&mut unheard);
        let mut replay = Vec::new();
        for kept in unheard.iter_mut() {
            kept.forget_gone_sockets(&live);
            if kept.owed_on(&device, socket) {
                let frame = kept.frame.clone();
                let sent = Sent::send(socket, Some(delivery.clone()), || {
                    outbox(frame.clone());
                });
                kept.sent(device.clone(), sent);
                replay.push(frame);
            }
        }
        self.prune(&mut unheard);
        replay
    }

    /// What changed in the engine store since this port's last applied read.
    async fn read_engine(&self, handle: &AccountHandle) -> Option<Snapshot> {
        let since = self.store.borrow().engine_read;
        handle
            .read_with_minimum(move |store, minimum| projection::project(store, minimum, since))
            .await
    }

    fn apply(&self, snapshot: Snapshot, fills: Vec<Fill>, rejoined: bool) -> Change {
        // A rejoin's batch can carry fresh executions; a replayed one overwrites its own key.
        self.running
            .algo_snapshots
            .lock()
            .unwrap()
            .note_fills(&fills);
        let catalogue = snapshot.catalogue.is_some();
        let change = projection::apply(&mut self.store.borrow_mut(), snapshot, fills, rejoined);
        if catalogue {
            self.placed.sync_markets(self.store.borrow().markets.keys());
        }
        change
    }

    fn settle(&self, notice: &Value) {
        let Some(id) = notice["command"]
            .as_u64()
            .and_then(|id| u32::try_from(id).ok())
        else {
            return;
        };
        let resident = self.resident_commands.borrow().contains(&id);
        let typed_exec = self
            .pending
            .borrow()
            .get(&id)
            .is_some_and(|pending| pending.keep_partial_effects);
        let settled = match notice["type"].as_str() {
            Some("done") if resident || typed_exec => {
                completion_with_partial_effects(notice, typed_exec)
            }
            Some("done") => completion(notice),
            Some("error") if resident || typed_exec => match refused_before_dispatch(notice) {
                Some(refusal) => Err(refusal),
                None => return,
            },
            _ => return,
        };
        let Some(waiter) = self.pending.borrow_mut().remove(&id) else {
            return;
        };
        self.resident_commands.borrow_mut().remove(&id);
        let _ = waiter.sender.send(settled);
    }
}

/// Preserve partial-effect evidence for resident writes and typed EXEC. A
/// rejection that kept an order carries its ID without claiming no effect.
pub(super) fn completion_with_partial_effects(
    notice: &Value,
    typed_exec: bool,
) -> Result<String, VenueError> {
    completion(notice).map_err(|mut error| {
        let detail = &notice["detail"];
        if crate::session::order_frames::partial_effects(detail) {
            let ids = detail["partial"]["orderIds"]
                .as_array()
                .or(detail["partialOrderIds"].as_array())
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            error.partial = Some(Box::new(safe_cex_engine::error::Partial {
                order_ids: ids,
                total: None,
                failed_index: None,
            }));
            error.outcome = Some(Outcome::Unknown);
        } else if detail["partial"].is_object()
            && let Some(reason) = detail["message"].as_str()
        {
            // With counts attached, the `error` text is their JSON wrapper, not the reason.
            error.message = reason.to_owned();
        }
        if !typed_exec {
            return error;
        }
        use safe_cex_engine::write_plan::{
            AppliedEffect, Element, ElementOutcome, ElementOutcomes, ElementResult,
        };
        let elements: Vec<_> = detail["elements"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|row| {
                let index = usize::try_from(row["index"].as_u64()?).ok()?;
                let result = match row["status"].as_str()? {
                    "placed" => ElementResult::Placed {
                        order_ids: row["orderIds"]
                            .as_array()?
                            .iter()
                            .map(|id| id.as_str().map(str::to_owned))
                            .collect::<Option<Vec<_>>>()?,
                    },
                    "applied" => ElementResult::Applied {
                        effect: match row["effect"].as_str()? {
                            "cancel" => AppliedEffect::Cancel,
                            "amend" => AppliedEffect::Amend,
                            "tradingStop" => AppliedEffect::TradingStop,
                            "settings" => AppliedEffect::Settings,
                            "deferredChild" => AppliedEffect::DeferredChild,
                            "positionTrigger" => AppliedEffect::PositionTrigger,
                            _ => return None,
                        },
                        target_order_id: row["targetOrderId"].as_str().map(str::to_owned),
                        position_key: row["positionKey"].as_str().map(str::to_owned),
                    },
                    "notSent" => ElementResult::NotSent {
                        error: row["error"]["message"]
                            .as_str()
                            .map(|message| Box::new(VenueError::new(message))),
                    },
                    "unknown" => ElementResult::Unknown {
                        error: Box::new(
                            VenueError::new(
                                row["error"]["message"]
                                    .as_str()
                                    .unwrap_or("Order outcome unconfirmed"),
                            )
                            .outcome(Outcome::Unknown),
                        ),
                    },
                    _ => return None,
                };
                Some(ElementOutcome {
                    element: Element {
                        index,
                        client_order_id: None,
                        role: None,
                    },
                    result,
                })
            })
            .collect();
        if !elements.is_empty() {
            error.elements = Some(Box::new(ElementOutcomes(elements)));
        }
        error
    })
}

/// The native host's refusals of a command it never queued: nothing reached the venue. "command
/// ID already pending" is not one: it names an earlier command still in flight, whose own answer
/// settles it.
fn refused_before_dispatch(notice: &Value) -> Option<VenueError> {
    let message = notice["error"].as_str()?;
    matches!(
        message,
        "pending command limit reached" | "account command IDs exhausted"
    )
    .then(|| VenueError::new(message).outcome(Outcome::NotSent))
}

/// A rejoin batch starts from a snapshot: its fills are not reported as new.
fn live_fills(tap: &Option<Rc<crate::algo_notify::Tap>>, batch: &Batch) -> Option<Vec<Fill>> {
    (tap.is_some() && !batch.rejoined && !batch.fills.is_empty()).then(|| batch.fills.clone())
}

/// Algo clients are trusted and in-process: a deep queue keeps a burst from
/// dropping them (and the fills its frames carry) as slow peers.
pub const ALGO_QUEUE: usize = 4096;

/// IDs for rejoined algo clients, apart from the registry's sequential ones.
static REJOIN_IDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1 << 62);

/// Everything the account sent since the last batch, coalesced.
#[derive(Default)]
pub struct Batch {
    pub frames: usize,
    /// Every fill of every coalesced frame, in order.
    pub fills: Vec<Fill>,
    pub notices: Vec<Value>,
    /// The account had dropped this client; it rejoined with a fresh snapshot.
    pub rejoined: bool,
}

/// The algo host's subscription to its account.
pub struct Feed {
    handle: AccountHandle,
    link: safe_cex_native::ClientLink,
    client: u64,
    rejoins: std::collections::VecDeque<tokio::time::Instant>,
}

/// At most this many rejoins per window; past it the account is treated as gone.
pub const MAX_REJOINS: usize = 5;
pub const REJOIN_WINDOW: Duration = Duration::from_secs(60);

impl Feed {
    pub async fn join(handle: AccountHandle, client: u64) -> Result<Self, &'static str> {
        let link = handle.join_with_capacity(client, false, ALGO_QUEUE).await?;
        Ok(Self {
            handle,
            link,
            client,
            rejoins: Default::default(),
        })
    }

    pub fn client(&self) -> u64 {
        self.client
    }

    fn take(&self, batch: &mut Batch, item: Outgoing) {
        match item {
            Outgoing::Frame(frame) => {
                batch.frames += 1;
                // Fills ride only in their flush frame; the store keeps none.
                batch
                    .fills
                    .extend(safe_cex_engine::wire::fills(&frame).unwrap_or_default());
            }
            Outgoing::Text(text) => {
                if let Ok(notice) = serde_json::from_str(&text) {
                    batch.notices.push(notice);
                }
            }
        }
    }

    /// The next batch: one awaited item plus everything already queued. A
    /// dropped client rejoins; `None` only when the account itself is gone.
    pub async fn next(&mut self) -> Option<Batch> {
        let mut batch = Batch::default();
        match self.link.outgoing.recv().await {
            Some(item) => self.take(&mut batch, item),
            None => {
                let now = tokio::time::Instant::now();
                while self
                    .rejoins
                    .front()
                    .is_some_and(|at| now.duration_since(*at) > REJOIN_WINDOW)
                {
                    self.rejoins.pop_front();
                }
                if self.rejoins.len() >= MAX_REJOINS {
                    crate::state::Log::warn(
                        "algo feed dropped repeatedly; giving up on the account",
                    );
                    return None;
                }
                // Back off so a feed dropped right after its snapshot cannot spin.
                tokio::time::sleep(Duration::from_millis(100) * self.rejoins.len() as u32).await;
                self.rejoins.push_back(now);
                let client = REJOIN_IDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                self.link = self
                    .handle
                    .join_with_capacity(client, false, ALGO_QUEUE)
                    .await
                    .ok()?;
                self.client = client;
                batch.rejoined = true;
            }
        }
        while let Ok(item) = self.link.outgoing.try_recv() {
            self.take(&mut batch, item);
        }
        Some(batch)
    }
}

/// Runs one account's algos until `Dispose` (or the inbox closes), then
/// settles chases and disposes the engine. Call inside a `LocalSet`.
/// As `rust.exchange.ts` `syncBalanceInfo` (every 2 s) and the Lighter tier sync
/// (every 15 s): `balance.info` comes from reads frames do not carry.
const BALANCE_INFO_EVERY: Duration = Duration::from_secs(2);
const TIER_EVERY_TICKS: u32 = 15 / 2;
/// Resent unchanged this often, so a socket that took the account over since gets it.
const BALANCE_INFO_RESEND_TICKS: u32 = 15;

/// One read through the account port: its JSON result, or nothing on failure
/// (the engine reports read failures itself; the last payload stays).
async fn venue_read(port: &Port, action: VenueAction) -> Option<Value> {
    venue_answer(port, action, None).await.ok().flatten()
}

/// Marked so a refusal before dispatch settles it `NotSent` at once, and bounded past the
/// engine's own command wait, so a lost answer cannot hold the caller (or its signer hold) forever.
async fn venue_answer(
    port: &Port,
    action: VenueAction,
    authority: Option<safe_cex_engine::CommandAuthority>,
) -> Result<Option<Value>, VenueError> {
    let id = port.next_command_id();
    port.resident_commands.borrow_mut().insert(id);
    let _mark = ReadMark(port, id);
    let command = Command::Venue {
        command: id,
        action,
    };
    let command = match authority {
        Some(authority) => port.command_with_authority(command, authority),
        None => port.command(command),
    };
    let reply = tokio::time::timeout(VENUE_READ_LIMIT, command).await;
    let Ok(reply) = reply else {
        port.pending.borrow_mut().remove(&id);
        return Err(VenueError::new("the venue read was not answered").outcome(Outcome::Unknown));
    };
    Ok(serde_json::from_str::<Value>(&reply?)
        .ok()
        .filter(|value| !value.is_null()))
}

/// The engine answers every command it accepted within its own wait; this is only the backstop.
const VENUE_READ_LIMIT: Duration =
    Duration::from_millis(safe_cex_engine::DEFAULT_COMMAND_WAIT_MS as u64 + 10_000);

/// Unmarks a venue read once it is over, so its id never stays marked for a later command.
struct ReadMark<'a>(&'a Port, CommandId);

impl Drop for ReadMark<'_> {
    fn drop(&mut self) {
        self.0.resident_commands.borrow_mut().remove(&self.1);
    }
}

/// `balance.info` as the browser engine composes it: the venue payload, with
/// Lighter's tier at `lighterAccountLimits.user_tier_name`.
pub fn balance_info(payload: Option<&Value>, tier: Option<&Value>) -> Option<Value> {
    let mut info = payload.cloned();
    if let Some(tier) = tier {
        let mut object = match info {
            Some(Value::Object(object)) => object,
            _ => serde_json::Map::new(),
        };
        object.insert(
            "lighterAccountLimits".into(),
            serde_json::json!({ "user_tier_name": tier }),
        );
        info = Some(Value::Object(object));
    }
    info
}

/// How often, and for how many ticks in all, the referral code is asked for while the
/// venue answers `"pending"` (its read is out, or trading is not yet quiet).
#[cfg(not(test))]
const REFERRER_EVERY: Duration = Duration::from_secs(10);
#[cfg(test)]
const REFERRER_EVERY: Duration = Duration::from_millis(400);
const REFERRER_TRIES: u32 = 30;

/// DELEGATED only: each ask holds the resident signer until it settles, so a return to
/// COSIGNED waits for it, and is sent under the resident's authority (TEAL-872), so one
/// still outstanding after its answer was lost (a feed rejoin) signs and sends nothing once
/// the account returns. `None` while the browser signs.
pub(crate) async fn ask_referrer(port: &Port) -> Option<Result<Option<Value>, VenueError>> {
    let _hold = port.running.hold_resident_signer()?;
    let authority = port.running.resident_authority()?;
    Some(venue_answer(port, VenueAction::EnsureReferrer, Some(authority)).await)
}

/// Only asks count toward the tries, so a COSIGNED account upgraded in place later is
/// still asked. The venue sends at most one `setReferrer` per engine; nothing is reported.
async fn ensure_referrer(port: Rc<Port>) {
    let mut every = tokio::time::interval(REFERRER_EVERY);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut asked = 0;
    while asked < REFERRER_TRIES {
        every.tick().await;
        if !port.store().loaded.is_some_and(|loaded| loaded.balance) {
            continue;
        }
        let Some(answer) = ask_referrer(&port).await else {
            continue;
        };
        asked += 1;
        match answer {
            Ok(answer) if answer.as_ref().and_then(Value::as_str) == Some("pending") => {}
            // Proven never sent (the account was busy): ask again, within the same tries.
            Err(error) if error.outcome == Some(Outcome::NotSent) => {}
            _ => return,
        }
    }
    crate::state::Log::info(REFERRER_GAVE_UP);
}

/// Logged once when every ask answered `pending`; names no account, address or key.
const REFERRER_GAVE_UP: &str =
    "Hyperliquid referral code not set: the account was never quiet long enough to send it";

/// Engine cache reads (Bybit's last wallet poll, Lighter's last limits read): no
/// venue request, so no egress weight. Still skipped while no live socket holds
/// the account, since nobody would receive the result.
async fn sync_balance_info(
    port: Rc<Port>,
    _name: String,
    held: std::sync::Arc<std::sync::atomic::AtomicBool>,
    payload: bool,
    tier: bool,
) {
    let mut every = tokio::time::interval(BALANCE_INFO_EVERY);
    let (mut info_payload, mut tier_name) = (None, None);
    let mut sent = None::<Value>;
    let mut tick = 0u32;
    loop {
        every.tick().await;
        tick = tick.wrapping_add(1);
        // As TS: only once the account has started; and only for a live holder.
        if !port.store().loaded.is_some_and(|loaded| loaded.balance)
            || !held.load(std::sync::atomic::Ordering::Relaxed)
        {
            // A socket that comes back gets the current info at once.
            sent = None;
            continue;
        }
        if payload && let Some(read) = venue_read(&port, VenueAction::FetchBalanceInfo).await {
            info_payload = Some(read);
        }
        if tier
            && tick % TIER_EVERY_TICKS == 1
            && let Some(read) = venue_read(&port, VenueAction::FetchAccountTier).await
        {
            tier_name = Some(read);
        }
        let Some(info) = balance_info(info_payload.as_ref(), tier_name.as_ref()) else {
            continue;
        };
        if sent.as_ref() != Some(&info) || tick.is_multiple_of(BALANCE_INFO_RESEND_TICKS) {
            port.handle.store_balance_info(&info);
            sent = Some(info);
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run(
    handle: AccountHandle,
    client: u64,
    who: crate::audit::Who,
    emit: Emit,
    broadcast: Broadcast,
    link_signer: Option<Arc<safe_cex_remote_signer::SignerLink>>,
    placed: crate::accounts::PlacedSymbols,
    held: Arc<AtomicBool>,
    running: Arc<Running>,
    twap_owner: Arc<crate::twap_owner::Binding>,
    inbox: mpsc::UnboundedReceiver<AlgoInput>,
) {
    run_with_identity(
        handle,
        client,
        who,
        emit,
        broadcast,
        link_signer,
        placed,
        held,
        running,
        twap_owner,
        None,
        None,
        None,
        inbox,
    )
    .await;
}

fn take_queued_fee_disposal(
    inbox: &mut mpsc::UnboundedReceiver<AlgoInput>,
) -> Option<(String, Option<StopNotice>)> {
    inbox.close();
    while let Ok(message) = inbox.try_recv() {
        if let AlgoInput::DisposeKeepingOrders { reason, stopped } = message {
            return Some((reason, stopped));
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_with_identity(
    handle: AccountHandle,
    client: u64,
    who: crate::audit::Who,
    emit: Emit,
    broadcast: Broadcast,
    link_signer: Option<Arc<safe_cex_remote_signer::SignerLink>>,
    placed: crate::accounts::PlacedSymbols,
    held: Arc<AtomicBool>,
    running: Arc<Running>,
    twap_owner: Arc<crate::twap_owner::Binding>,
    identity: Option<String>,
    notify: Option<crate::algo_notify::AlgoNotify>,
    auto_stop: Option<crate::resident_auto_stop::Gate>,
    inbox: mpsc::UnboundedReceiver<AlgoInput>,
) -> impl std::future::Future<Output = ()> {
    let exit = AlgoHostExit {
        running: running.clone(),
        handle: Some(handle.clone()),
        link: link_signer.clone(),
        scope: None,
        final_chases: None,
        port: None,
        final_twaps: None,
        name: who.account.clone(),
    };
    run_algo_host(
        handle,
        client,
        who,
        emit,
        broadcast,
        link_signer,
        placed,
        held,
        running,
        twap_owner,
        identity,
        notify,
        auto_stop,
        inbox,
        exit,
    )
}

#[allow(clippy::too_many_arguments)]
async fn run_algo_host(
    handle: AccountHandle,
    client: u64,
    who: crate::audit::Who,
    emit: Emit,
    broadcast: Broadcast,
    link_signer: Option<Arc<safe_cex_remote_signer::SignerLink>>,
    placed: crate::accounts::PlacedSymbols,
    held: Arc<AtomicBool>,
    running: Arc<Running>,
    twap_owner: Arc<crate::twap_owner::Binding>,
    identity: Option<String>,
    notify: Option<crate::algo_notify::AlgoNotify>,
    auto_stop: Option<crate::resident_auto_stop::Gate>,
    mut inbox: mpsc::UnboundedReceiver<AlgoInput>,
    mut exit: AlgoHostExit,
) {
    if !running.start_algo_host() {
        return;
    }
    #[cfg(test)]
    running
        .test_auto_stop_gated
        .store(auto_stop.is_some(), Ordering::Release);
    // An algo host that cannot run never takes the account with it: the account's
    // own stop disposes the engine directly once this host is gone.
    let Ok(mut feed) = Feed::join(handle.clone(), client).await else {
        crate::state::Log::warn(&format!(
            "{}: algo host could not join its account; algos are unavailable",
            who.account
        ));
        if take_queued_fee_disposal(&mut inbox).is_some() || running.commands_fenced() {
            running.dispose_fee_engine(&handle, link_signer.as_deref());
        }
        return;
    };
    let name = who.account.clone();
    handle.configure_store_frames(&name, &who.venue);
    // TEAL-984: the resident's `risk.*` events go out in the same outbox as its notifications
    let risk_events = notify.clone();
    let tap =
        notify.map(|notify| Rc::new(crate::algo_notify::Tap::new(notify, handle.placements())));
    let port = Rc::new(Port {
        handle: handle.clone(),
        client: Cell::new(client),
        store: RefCell::new(AlgoStore {
            venue: who.venue.clone(),
            ..AlgoStore::default()
        }),
        subscribers: RefCell::default(),
        next: Cell::new(0),
        pending: RefCell::default(),
        resident_commands: RefCell::default(),
        resident: Default::default(),
        name: name.clone(),
        who: who.clone(),
        emit,
        broadcast,
        placed: placed.clone(),
        unheard: RefCell::default(),
        devices: RefCell::default(),
        errors: Cell::new(0),
        page_signs: link_signer.is_some(),
        running: running.clone(),
        tap: tap.clone(),
        #[cfg(test)]
        dispatched_authorities: RefCell::default(),
        own_orders: stop::OwnOrders::default(),
    });
    exit.port = Some(port.clone());
    let scope = Scope::new();
    exit.scope = Some(scope.clone());
    #[cfg(test)]
    {
        struct ObserveDrop(Arc<AtomicBool>);
        impl Drop for ObserveDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let observed = ObserveDrop(running.test_scope_child_dropped.clone());
        scope.child().spawn(async move {
            let _observed = observed;
            std::future::pending::<()>().await;
        });
    }
    let cx = AlgoCx::new(port.clone(), scope.clone());
    // Chase and TWAP placements are server-initiated; exec and nuke keep `cx`.
    let own_orders = Rc::new(stop::OwnOrdersPort(port.clone()));
    let tapped = |algo| {
        let port: Rc<dyn AccountPort> = match &tap {
            Some(tap) => Rc::new(crate::algo_notify::RejectTap {
                port: own_orders.clone(),
                tap: tap.clone(),
                algo,
            }),
            None => own_orders.clone(),
        };
        AlgoCx::new(port, scope.clone())
    };
    let chasers =
        safe_cex_chaser::ChaserFactory::new(tapped(tealstreet_events::v1::AlgoType::Chase));
    let book = chasers.book();
    exit.final_chases = Some(Box::new({
        let book = book.clone();
        move || book.active_chasers()
    }));
    if let Some(tap) = &tap {
        let book = Rc::downgrade(&book);
        tap.set_chases(Box::new(move || {
            book.upgrade()
                .map_or_else(Vec::new, |book| book.active_chasers())
        }));
        // On its own task, like the recount: `feed.next()` must not race a timer.
        let (tap, port) = (tap.clone(), port.clone());
        cx.spawn(async move {
            loop {
                match tap.next_fill_due() {
                    Some(due) => tokio::select! {
                        () = tokio::time::sleep_until(due) => {}
                        () = tap.wake.notified() => {}
                    },
                    None => tap.wake.notified().await,
                }
                tap.flush_fills(&port.store(), false);
            }
        });
    }
    let binding = twap_owner.clone();
    let factory = if identity.is_some() {
        safe_cex_algo_twap::factory::TwapFactory::new_with_owner(
            &name,
            tapped(tealstreet_events::v1::AlgoType::Twap),
            Rc::new(book.clone()),
            twap_owner.snapshot(),
        )
    } else {
        safe_cex_algo_twap::factory::TwapFactory::with_owner(
            &name,
            twap_owner.snapshot(),
            tapped(tealstreet_events::v1::AlgoType::Twap),
            Rc::new(book.clone()),
        )
    };
    let twap = Rc::new(factory.guard_owner(Rc::new(move || binding.snapshot())));
    exit.final_twaps = Some(Box::new({
        let twap = twap.clone();
        let name = name.clone();
        move || twap.active_twaps(&name)
    }));
    // Exec's chase/TWAP handoff shares this account's book and TWAP schedule,
    // under the server's trusted account name, never one from the payload.
    // A nuke ends with the venue's cancel-all, scoped as hosted `cancelAllOrders`.
    let sweep_handle = handle.clone();
    let exec = Rc::new(
        safe_cex_exec::native::ExecFactory::with_algos(name.clone(), book.clone(), (*twap).clone())
            .with_cancel_all(Rc::new(move || {
                use safe_cex_engine::CancelAll;
                use safe_cex_exec::native::CancelAllScope;
                match sweep_handle.capabilities().cancel_all {
                    CancelAll::Native => CancelAllScope::Native,
                    CancelAll::EachOpenSymbol | CancelAll::EachPlacedSymbol => {
                        CancelAllScope::Symbols(placed.symbols())
                    }
                }
            })),
    );
    let registry = Registry::new(vec![
        Box::new(chasers),
        Box::new(twap.clone()),
        Box::new(exec.clone()),
    ]);
    // On its own task, since `feed.next()` must not be cancelled by a timer. Stopped
    // chases count until their cleanup ends: it may still need a signature.
    {
        let (book, twap, exec, name) = (book.clone(), twap.clone(), exec.clone(), name.clone());
        let (running, tap) = (running.clone(), tap.clone());
        cx.spawn(async move {
            let mut every = tokio::time::interval(RECOUNT_EVERY);
            every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                every.tick().await;
                let (chasers, twaps) = (book.active_chasers(), twap.active_twaps(&name));
                running.refresh(
                    &chasers,
                    &twaps,
                    exec.pending_operations() + twap.pending_placements(),
                );
                // Starts the resident's epoch, and lists its jobs on every change (§7).
                if let Some(tap) = &tap {
                    tap.list(crate::algo_notify::epoch_jobs(&chasers, &twaps));
                }
            }
        });
    }
    // TEAL-835: the resident's Auto SL maintainer, on its own task like the recount. It stops
    // writing the moment disposal begins, not when the scope ends after the shutdown pump.
    let resident_stopped = Rc::new(Cell::new(false));
    let resident_auto_stop = auto_stop.map(|gate| {
        let (tx, rx) = mpsc::unbounded_channel();
        let (held, reach, last_word) = (port.clone(), port.clone(), port.clone());
        let sockets = handle.clone();
        let resident = crate::resident_auto_stop::Resident::new(
            port.clone(),
            &name,
            &who.user,
            gate,
            Box::new(move || {
                let holding = (held.broadcast)(None);
                crate::resident_auto_stop::Presence {
                    live: !holding.live.is_empty(),
                    writing: holding.client_writes_auto_stop,
                    maintaining_holds: holding.maintaining_holds,
                }
            }),
            Box::new(move || {
                let now = safe_cex_native::now_ms() as u64;
                let health = sockets.socket_health().summary(now);
                health.private_initialized && health.private_healthy
            }),
            Box::new(move |frame| {
                (reach.broadcast)(Some(frame));
            }),
            resident_stopped.clone(),
            resident_marker(&port),
            Box::new(move |body| {
                if let Some(notify) = &risk_events {
                    notify.push_risk(tealstreet_events::v1::Source::AutoStop, body);
                }
            }),
            {
                use safe_cex_enforced_risk::host::maintainer::Connection;
                let handle = handle.clone();
                Box::new(move || {
                    let now = crate::accounts::now_ms();
                    let summary = handle.socket_health().summary(now);
                    Connection {
                        connected: summary.private_initialized,
                        closes: summary.private.close_count_total.into(),
                    }
                })
            },
        );
        let _ = port.resident.set(tx.clone());
        let account = name.clone();
        cx.spawn(async move {
            use futures_util::FutureExt;
            let ended = std::panic::AssertUnwindSafe(resident.run(rx))
                .catch_unwind()
                .await;
            // a panicking resident never reached its own exits: pages standing down for it would
            // stay stood down until they reconnect, so it says `client` here (TEAL-838)
            if let Err(panic) = ended {
                let frame = crate::envelope::msg(
                    &account,
                    "auto-stop-writer",
                    serde_json::json!({ "autoStopWriter": "client" }),
                );
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    (last_word.broadcast)(Some(frame))
                }));
                std::panic::resume_unwind(panic);
            }
        });
        tx
    });
    let tell_resident = |input: crate::resident_auto_stop::Input| {
        if let Some(tx) = &resident_auto_stop {
            let _ = tx.send(input);
        }
    };
    // A device foregrounded for longer than the TTL is still owed what ends after it leaves.
    {
        let port = port.clone();
        cx.spawn(async move {
            let mut every = tokio::time::interval(HELD_EVERY);
            every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                every.tick().await;
                port.mark_held();
            }
        });
    }
    // The account actor emits native algo sections on the same ordered frame stream.
    let published_activities = RefCell::new(std::collections::HashMap::<String, Value>::new());
    let publish = || {
        // Listing TWAPs can emit (an owner change stops them), and every emit takes this lock.
        let chasers = serde_json::json!(book.live_activity_rows());
        let twaps = serde_json::json!(twap.active_twaps(&name));
        let rows = running.algo_snapshots.lock().unwrap().update(
            chasers,
            twaps,
            &port.store.borrow().orders,
        );
        let mut published = published_activities.borrow_mut();
        published.retain(|id, _| {
            rows.iter()
                .any(|row| row["jobId"].as_str() == Some(id.as_str()))
        });
        for row in rows {
            let id = row["jobId"].as_str().unwrap_or_default().to_owned();
            let mut fields = row.clone();
            if let Some(object) = fields.as_object_mut() {
                object.remove("updatedAt");
            }
            if published.get(&id) != Some(&fields) {
                published.insert(id, fields);
                (port.broadcast)(Some(algo_msg(&name, "algo:activity", row.to_string())));
            }
        }
        handle.store_algos(&book.active_chasers(), &twap.active_twaps(&name));
    };
    let capabilities = handle.capabilities();
    if capabilities.balance_info || capabilities.account_tier {
        cx.spawn(sync_balance_info(
            port.clone(),
            name.clone(),
            held,
            capabilities.balance_info,
            capabilities.account_tier,
        ));
    }
    if capabilities.referrer {
        cx.spawn(ensure_referrer(port.clone()));
    }
    // True only when the account itself is going away; a failed algo feed ends
    // the algos and leaves the account running.
    let ended = loop {
        tokio::select! {
            batch = feed.next() => {
                let Some(batch) = batch else { break None };
                for notice in &batch.notices {
                    port.settle(notice);
                }
                if batch.rejoined {
                    crate::state::Log::warn(&format!("{name}: algo feed was dropped; rejoined with a fresh snapshot"));
                    port.client.set(feed.client());
                    port.interrupt_pending();
                }
                // One store read per batch, carrying every coalesced frame's fills.
                if (batch.frames > 0 || batch.rejoined)
                    && let Some(snapshot) = port.read_engine(&handle).await
                {
                    let live_fills = live_fills(&tap, &batch);
                    let change = port.apply(snapshot, batch.fills, batch.rejoined);
                    if let (Some(tap), Some(fills)) = (&tap, live_fills) {
                        tap.record_fills(&fills, &port.store());
                    }
                    port.subscribers.borrow_mut().retain(|tx| tx.send(change.clone()).is_ok());
                    publish();
                }
            }
            input = inbox.recv() => match input {
                Some(AlgoInput::ActivitySnapshot { reply }) => {
                    if reply.is_closed() { continue; }
                    let answer = if running.io_allowed() {
                        let chasers = serde_json::json!(book.live_activity_rows());
                        let twaps = serde_json::json!(twap.active_twaps(&name));
                        let store = port.store.borrow();
                        running.algo_snapshots.lock().ok().and_then(|mut activities| {
                            activities.update(chasers, twaps, &store.orders);
                            crate::live_algos::rows(&activities, &store)
                        })
                    } else { None };
                    let _ = reply.send(answer);
                }
                Some(AlgoInput::RouterFence { stopped }) => {
                    // What the fence stops or pauses, read before it acts (§7).
                    let listed = crate::algo_notify::epoch_jobs(&book.active_chasers(), &twap.active_twaps(&name));
                    if let Some(tap) = &tap { tap.end(); tap.flush_fills(&port.store(), true); }
                    // The fence settles nothing: every live row's outcome is unknown from here.
                    running.algo_snapshots.lock().unwrap().invalidate();
                    // A user with no chases or TWAPs here has nothing this fence stopped to be told about.
                    let had_algos = !book.active_chasers().is_empty() || !twap.active_twaps(&name).is_empty();
                    for row in twap.active_twaps(&name) {
                        if let Some(id) = row["id"].as_str() {
                            let _ = registry.dispatch("twap:pause", &serde_json::to_string(id).unwrap(), &cx);
                        }
                    }
                    let paused = twap.active_twaps(&name);
                    running.finish_release_handover(&paused);
                    // No cancellation cleanup: already-dispatched orders may still rest or fill.
                    scope.dispose();
                    let mut kept = Kept::default();
                    if had_algos {
                        kept.notices.push(Notice {
                            text: "The server connection expired: chases stopped and TWAPs paused without cancelling existing orders. Check your open orders before restarting them.".into(),
                            algo: None,
                            code: Some(crate::envelope::NoticeCode::ServerFenceAlgosStopped),
                        });
                    }
                    for frame in kept.frames(&name) { (port.broadcast)(Some(frame)); }
                    // Outcomes from before the fence are still owed to the next init, as at a dispose.
                    let (errors, ends) = port.take_unheard_for_dispose();
                    kept.notices.extend(errors);
                    kept.ends = ends;
                    handle.store_algos(&Vec::<safe_cex_chaser::ActiveChaser>::new(), &paused);
                    handle.flush_store_frames().await;
                    stopped(kept);
                    running.refresh(&[], &paused, 0);
                    if let Some(tap) = &tap {
                        tap.epoch_end(tealstreet_events::v1::EpochEnd::Fence, listed);
                    }
                    handle.dispose();
                    if let Some(signer) = &link_signer { signer.mark_unavailable(); }
                    return;
                }
                Some(AlgoInput::Op { op, mut data, origin, twap_owner: captured_owner, action }) => {
                    let audit_refusal = |reason: &str| crate::audit::pre_dispatch_refused(Some(&who.venue), "algo", reason);
                    if (op.starts_with("twap:") || op == "exec") && captured_owner != twap_owner.snapshot() {
                        let message = "The automated-order request stopped because its account connection changed";
                        if action.is_some() { audit_refusal(message); }
                        port.emit("error", serde_json::json!(message).to_string());
                        if let Some(receipt) = action { receipt.finish(Err(serde_json::json!({"message":message,"outcome":"notSent"}))); }
                        continue;
                    }
                    if let Some(receipt) = action.as_ref() && let Err(message) = receipt.guard().check() {
                        audit_refusal(message);
                        if let Some(receipt) = action { receipt.finish(Err(serde_json::json!({"message":message,"outcome":"notSent"}))); }
                        continue;
                    }
                    if op == "twap:state" && !running.twap_restore_ready().await {
                        let message = "Account handover is still stopping TWAPs. Retry restore after reconnecting.";
                        if action.is_some() { audit_refusal("restore_handover"); }
                        port.emit("error", serde_json::json!(message).to_string());
                        if let Some(receipt) = action { receipt.finish(Err(serde_json::json!({"message":message,"outcome":"notSent"}))); }
                        continue;
                    }
                    if !running.io_allowed() {
                        if action.is_some() { audit_refusal("io_fenced"); }
                        port.emit("error", crate::user_drain::refusal().to_string());
                        continue;
                    }
                    // The page acted on frames this store may not have read yet (a chase
                    // started right after load found no market): read the engine first.
                    if let Some(snapshot) = port.read_engine(&handle).await {
                        let change = port.apply(snapshot, Vec::new(), false);
                        port.subscribers.borrow_mut().retain(|tx| tx.send(change.clone()).is_ok());
                    }
                    if !running.io_allowed() {
                        if action.is_some() { audit_refusal("io_fenced"); }
                        port.emit("error", crate::user_drain::refusal().to_string());
                        continue;
                    }
                    if (op.starts_with("twap:") || op == "exec") && captured_owner != twap_owner.snapshot() {
                        let message = "The automated-order request stopped because its account connection changed";
                        if action.is_some() { audit_refusal(message); }
                        port.emit("error", serde_json::json!(message).to_string());
                        if let Some(receipt) = action { receipt.finish(Err(serde_json::json!({"message":message,"outcome":"notSent"}))); }
                        continue;
                    }
                    if let Some(receipt) = action.as_ref() && let Err(message) = receipt.guard().check() {
                        audit_refusal(message);
                        if let Some(receipt) = action { receipt.finish(Err(serde_json::json!({"message":message,"outcome":"notSent"}))); }
                        continue;
                    }
                    let epoch = running.restore_epoch();
                    if op == "twap:state" && let Ok(mut rows) = serde_json::from_str::<Vec<Value>>(&data) {
                        // A client's saved copy of a TWAP the release stopped ends here, so
                        // every device forgets it rather than restarting it under Cosigned.
                        for id in drop_released_restores(&mut rows, |id| running.released_twap(id)) {
                            port.emit("twap:complete", serde_json::json!({"id": id, "end": "stopped"}).to_string());
                        }
                        for row in &mut rows {
                            let pause = row.get("id").and_then(Value::as_str).is_some_and(|id|
                                running.restores.get().is_some_and(|guard| guard.must_pause(id, epoch)));
                            if pause && let Some(state) = row.get_mut("state").and_then(Value::as_object_mut)
                                && state.get("status").and_then(Value::as_str) == Some("running") {
                                state.insert("status".into(), "paused".into());
                            }
                        }
                        data = serde_json::to_string(&rows).unwrap();
                    }
                    let resume = (op == "twap:resume").then(|| serde_json::from_str::<String>(&data).ok()).flatten()
                        .filter(|id| twap.active_twaps(&name).iter().any(|row| row["id"] == id.as_str() && row["status"] == "paused"));
                    if let Some(id) = &resume && let Some(guard) = running.restores.get()
                        && let Err(error) = guard.reserve_resume(id, epoch) {
                        if action.is_some() { audit_refusal("restore_refused"); }
                        port.emit("error", serde_json::to_string(error).unwrap());
                        continue;
                    }
                    let dispatch_and_refresh = || {
                        // Factory identity/counters belong to the resident account.
                        // Only this EXEC's adapter carries the action command port
                        // and rechecks its fence before deferred factory handoffs.
                        let result = if op == "exec" && let Some(receipt) = action.as_ref() {
                            let guard = receipt.guard();
                            let command_port = Rc::new(GuardedActionPort { port: port.clone(), guard: guard.clone(), keep_partial_effects: true });
                            Some(exec.handle_guarded(&data, &cx, command_port,
                                Rc::new(move || guard.exec_fence())))
                        } else { registry.dispatch(&op, &data, &cx) };
                        running.refresh(&book.active_chasers(), &twap.active_twaps(&name), exec.pending_operations() + twap.pending_placements());
                        result
                    };
                    let dispatch = || {
                        if op == "twap:state" {
                            running.with_twap_restore_admission(dispatch_and_refresh)
                        } else {
                            Some(dispatch_and_refresh())
                        }
                    };
                    let client_stop = tap.as_ref().filter(|_| matches!(op.as_str(), "twap:stop" | "twap:cleanup"))
                        .and_then(|tap| Some((tap, serde_json::from_str::<String>(&data).ok()?)));
                    if let Some((tap, id)) = &client_stop {
                        tap.client_stop(id);
                    }
                    let dispatched = if crate::user_drain::starts_job(&op) {
                        if let Some(user) = running.user.get() {
                            match user.admit() {
                                // Admission can wait: re-check the owner after it, right before dispatch.
                                Ok(_admission) if (op.starts_with("twap:") || op == "exec") && captured_owner != twap_owner.snapshot() => {
                                    let message = "The automated-order request stopped because its account connection changed";
                                    if action.is_some() { audit_refusal(message); }
                                    port.emit("error", serde_json::json!(message).to_string());
                                    if let Some(receipt) = action { receipt.finish(Err(serde_json::json!({"message":message,"outcome":"notSent"}))); }
                                    continue;
                                }
                                Ok(_admission) => dispatch(),
                                Err(error) => {
                                    if action.is_some() { audit_refusal("draining"); }
                                    port.emit("error", error.to_string());
                                    // A refused amendment changed nothing; starts keep the existing receipt.
                                    if matches!(op.as_str(), "chaser:amend" | "twap:amend") && let Some(receipt) = action {
                                        receipt.finish(Err(crate::user_drain::refusal()));
                                    }
                                    continue;
                                }
                            }
                        } else { dispatch() }
                    } else { dispatch() };
                    let Some(dispatched) = dispatched else {
                        let message = "The TWAP restore stopped because its account was retired";
                        if action.is_some() { audit_refusal("restore_retired"); }
                        port.emit("error", serde_json::json!(message).to_string());
                        if let Some(receipt) = action { receipt.finish(Err(serde_json::json!({"message":message,"outcome":"notSent"}))); }
                        continue;
                    };
                    if matches!(dispatched, Some(Ok(()))) && running.restore_epoch() == epoch
                        && let Some(id) = &resume && let Some(guard) = running.restores.get()
                        && twap.active_twaps(&name).iter().any(|row| row["id"] == id.as_str() && row["status"] == "running") {
                        guard.acknowledge_resume(id, epoch);
                    }
                    if let Some((tap, id)) = &client_stop && !matches!(dispatched, Some(Ok(()))) {
                        tap.client_stop_refused(id);
                    }
                    let result = match &dispatched {
                        Some(Ok(())) => Value::from("ok"),
                        Some(Err(error)) => {
                            crate::audit::algo_error(error)
                        }
                        None => serde_json::json!({"message": "unhandled op"}),
                    };
                    // An option refusal at start (TEAL-426) also started nothing.
                    let amend_refusal = match &dispatched {
                        Some(Err(error)) if matches!(op.as_str(), "chaser:amend" | "twap:amend")
                            || is_option_start_refusal(&op, &data, error) => Some(error.clone()),
                        _ => None,
                    };
                    // Only a job actually handed off counts as dispatched; a refusal or unhandled op stays unknown.
                    let handed_off = matches!(dispatched, Some(Ok(())));
                    crate::audit::log(&who, &origin, &crate::audit::algo_op(&op, &data), result);
                    if let Some(Err(error)) = dispatched {
                        port.emit("error", Value::String(error).to_string());
                    }
                    publish();
                    if let Some(receipt) = action {
                        if let Some(message) = amend_refusal {
                            // Shared amend validates synchronously before changing future settings.
                            receipt.finish(Err(serde_json::json!({"message":message,"outcome":"notSent"})));
                            continue;
                        }
                        // Dispatch admission is not proof that an asynchronous job or
                        // its venue writes completed. Ordinary algo events reconcile it.
                        // `dispatched` stays internal: /health counts this apart from real unknowns (TEAL-1265).
                        let mut reply = serde_json::json!({"message":"Your automated-order request was sent. Check its status before trying again.","outcome":"unknown"});
                        if handed_off { reply["dispatched"] = Value::Bool(true); }
                        receipt.finish(Err(reply));
                    }
                }
                Some(AlgoInput::Automation(run)) => {
                    use crate::automation::{Reason, RunResult, Work};
                    let crate::automation::Run { work, intent_id, deadline_ms, may_start, authority, started, audit, owner, turn, reply } = *run;
                    if !running.io_allowed() {
                        let _ = reply.send(RunResult::Refused(Reason::Fenced));
                        continue;
                    }
                    if crate::accounts::now_ms() >= deadline_ms {
                        let _ = reply.send(RunResult::Refused(Reason::Expired));
                        continue;
                    }
                    match work {
                        Work::Chase(options) => {
                            let admission = match running.user.get().map(|user| user.admit()) {
                                Some(Err(_)) => {
                                    let _ = reply.send(RunResult::Refused(Reason::Draining));
                                    continue;
                                }
                                admission => admission,
                            };
                            // Admission can wait: re-check the resident and its owner after it.
                            let changed = owner != twap_owner.snapshot();
                            if changed || !may_start() {
                                let reason = if changed { Reason::NoSession } else { not_started(deadline_ms) };
                                let _ = reply.send(RunResult::Refused(reason));
                                continue;
                            }
                            started.store(true, Ordering::Release);
                            let started = serde_json::from_value::<safe_cex_chaser::ChaserOptions>(options)
                                .map_err(|_| "The chase wasn't started".to_owned())
                                .and_then(|options| book.start(options));
                            drop(admission);
                            running.refresh(&book.active_chasers(), &twap.active_twaps(&name), exec.pending_operations() + twap.pending_placements());
                            let mut fields = audit;
                            fields.insert("op".into(), "chaser:start".into());
                            let result = match &started {
                                Ok(id) => serde_json::json!({"jobId": id}),
                                Err(error) => crate::audit::algo_error(error),
                            };
                            println!("{}", crate::audit::line(&who, AUTOMATION_ORIGIN, &fields, result));
                            let _ = reply.send(match started {
                                Ok(id) => RunResult::Started(id),
                                Err(error) => RunResult::AlgoRefused(error),
                            });
                        }
                        Work::Orders(orders) => {
                            cx.spawn(run_automation_orders(port.clone(), who.venue.clone(), orders, intent_id, AutomationGates { deadline_ms, may_start, authority, started, running: running.clone(), _turn: turn }, audit, reply));
                        }
                        Work::Nothing => {
                            let _ = reply.send(RunResult::Orders(Vec::new()));
                        }
                    }
                }
                Some(AlgoInput::Nuke { mode, request_id, action }) => {
                    let audit_refusal = |reason: &str| crate::audit::pre_dispatch_refused(Some(&who.venue), "nuke", reason);
                    if let Some(receipt) = action.as_ref() && let Err(message) = receipt.guard().check() {
                        audit_refusal(message);
                        if let Some(receipt) = action { receipt.finish(Err(serde_json::json!({"message":message,"outcome":"unknown"}))); }
                        continue;
                    }
                    let io_allowed = running.io_allowed();
                    if !io_allowed || action.as_ref().is_some_and(|receipt| !receipt.active()) {
                        audit_refusal(if io_allowed {"This action couldn’t start because the account connection changed"} else {"io_fenced"});
                        if let Some(receipt) = action { receipt.finish(Err(crate::user_drain::refusal())); }
                        else { (port.emit)(crate::envelope::msg(&name, "callMethod:done", serde_json::json!({
                            "requestId":request_id,"success":false,"result":crate::user_drain::refusal(),
                        }))); }
                        continue;
                    }
                    // The engine may have loaded ahead of this store's frames: read it
                    // now, so the nuke never acts on rows older than what was checked.
                    let seen = port.read_engine(&handle).await.map(|snapshot| {
                        let loaded = (snapshot.loaded.markets, snapshot.loaded.positions, snapshot.loaded.orders);
                        let change = port.apply(snapshot, Vec::new(), false);
                        port.subscribers.borrow_mut().retain(|tx| tx.send(change.clone()).is_ok());
                        loaded
                    });
                    #[cfg(all(test, feature = "delegated-order-frames"))]
                    {
                        let pause = running.nuke_read_pause.lock().unwrap().take();
                        if let Some((reached, resume)) = pause {
                            let _ = reached.send(());
                            let _ = resume.await;
                        }
                    }
                    let admission = running.user.get().map(|user| user.admit_cleanup());
                    let nuke_cx = match action.as_ref().map(|receipt| receipt.guard()) {
                        Some(guard) => AlgoCx::new(
                            Rc::new(GuardedActionPort { port: port.clone(), guard, keep_partial_effects: false }),
                            cx.scope.clone(),
                        ),
                        None => cx.clone(),
                    };
                    let action_refusal = action.as_ref().and_then(|receipt| receipt.guard().check().err());
                    let started = match (action_refusal, admission.as_ref()) {
                        (Some(message), _) => {
                            audit_refusal(message);
                            Err(serde_json::json!({"message":message,"outcome":"unknown"}))
                        }
                        _ if action.as_ref().is_some_and(|receipt| {
                            if !receipt.active() {
                                audit_refusal("This action couldn’t start because the account connection changed");
                                true
                            } else if !running.io_allowed() {
                                audit_refusal("io_fenced");
                                true
                            } else {
                                false
                            }
                        }) => {
                            // Keep the existing wire error; only the journal distinguishes IO.
                            Err(serde_json::json!({"message":"This action couldn’t start because the account connection changed","outcome":"notSent"}))
                        }
                        (_, Some(Err(error))) => {
                            audit_refusal("draining");
                            Err(error.clone())
                        }
                        _ => match seen {
                        Some((markets, positions, orders))
                            if crate::methods::nuke_can_see(mode, markets, positions, orders) =>
                        {
                            // A nuke is a client stop for every TWAP it ends.
                            if let Some(tap) = &tap {
                                for row in twap.active_twaps(&name) {
                                    if let Some(id) = row["id"].as_str() { tap.client_stop(id); }
                                }
                            }
                            exec.nuke(mode, &nuke_cx)
                        }
                        _ => {
                            audit_refusal(crate::methods::NUKE_NOT_LOADED);
                            Err(serde_json::json!({
                                "message": crate::methods::NUKE_NOT_LOADED,
                                "outcome": "notSent",
                            }))
                        }
                        },
                    };
                    running.refresh(&book.active_chasers(), &twap.active_twaps(&name), exec.pending_operations() + twap.pending_placements());
                    drop(admission);
                    let (port, name, who) = (port.clone(), name.clone(), who.clone());
                    let action_started = action.is_some();
                    let settle = move |outcome: Result<Value, Value>| {
                        // A typed receipt has no place for a warning, so algo orders that may
                        // still be open leave stopping the algos unconfirmed.
                        let outcome = match outcome {
                            Ok(done) if action.is_some() && mode == "algos" && done["warning"].is_string() =>
                                Err(serde_json::json!({"message": done["warning"], "outcome": "unknown"})),
                            outcome => outcome,
                        };
                        let audit = nuke_audit(mode, &outcome);
                        crate::audit::log(&who, "callMethod", &crate::audit::algo_op("nuke", &Value::from(mode).to_string()), audit);
                        if let Some(receipt) = action { receipt.finish(outcome); return; }
                        let data = match outcome {
                            // Every leg was accepted; the result names the algos stopped first.
                            Ok(done) => {
                                let mut result = serde_json::json!({"stoppedChasers": done["stoppedChasers"], "stoppedTwaps": done["stoppedTwaps"]});
                                for field in ["placedSymbols", "warning"] {
                                    if let Some(value) = done.get(field) {
                                        result[field] = value.clone();
                                    }
                                }
                                serde_json::json!({"requestId": request_id, "success": true, "result": result})
                            }
                            Err(mut error) => {
                                if error.get("name").is_none() {
                                    error["name"] = "Error".into();
                                }
                                serde_json::json!({"requestId": request_id, "success": false, "result": error})
                            }
                        };
                        (port.emit)(crate::envelope::msg(&name, "callMethod:done", data));
                    };
                    let reply = NukeReply(Some(Box::new(settle)));
                    match started {
                        Ok(nuke) => cx.spawn(async move {
                            let result = nuke.await.map_err(|mut error| {
                                // Once native nuke started, a failed later leg cannot
                                // prove the whole action was never sent.
                                if action_started { error["outcome"] = "unknown".into(); }
                                error
                            });
                            reply.settle(result)
                        }),
                        Err(error) => reply.settle(Err(error)),
                    }
                }
                // Chases and TWAPs run on through a socket drop, until the
                // resume window expires (Dispose) or the browser is back.
                Some(AlgoInput::RiskPolicy(delivery)) => {
                    tell_resident(crate::resident_auto_stop::Input::Deliver(delivery));
                }
                Some(AlgoInput::WholeOrders(input)) => tell_resident(input),
                Some(AlgoInput::AutoStopHolders) => {
                    tell_resident(crate::resident_auto_stop::Input::Joined);
                }
                Some(AlgoInput::AutoStopHolderLeft) => {
                    tell_resident(crate::resident_auto_stop::Input::Left);
                }
                Some(AlgoInput::Joined { socket, device, replaces, outbox, delivery }) => {
                    tell_resident(crate::resident_auto_stop::Input::Joined);
                    publish();
                    let execs = running.algo_snapshots.lock().unwrap().active_execs();
                    for row in execs {
                        outbox(algo_msg(&name, "algo:activity", row.to_string()));
                    }
                    // What it stopped for while the browser was gone, to the socket that joined.
                    for frame in port.replay_for_join(socket, device, replaces, &outbox, delivery) {
                        crate::state::Log::info(&format!("algo notice replayed {name}: {frame}"));
                    }
                }
                Some(AlgoInput::Dispose { reason, stopped, server_stopped, signer_failed }) => {
                    break Some((reason, stopped, server_stopped, signer_failed, false));
                }
                Some(AlgoInput::DisposeKeepingOrders { reason, stopped }) => {
                    break Some((reason, stopped, None, false, true));
                }
                None => break Some(("account disposed".to_owned(), None, None, false, false)),
            },
        }
    };
    resident_stopped.set(true);
    tell_resident(crate::resident_auto_stop::Input::Stop);
    if let Some(tap) = &tap {
        tap.end();
    }
    // Completions emitted while settling below still refine these rows; progress cannot revive them.
    running.algo_snapshots.lock().unwrap().invalidate();
    // Disposal contract: stop TWAPs, let chaser cancels settle, then the scope, then the engine.
    let (disposing, reason, stopped, server_stopped, signer_failed, leave_resting_orders) =
        match ended {
            Some((reason, stopped, server_stopped, signer_failed, leave_resting_orders)) => (
                true,
                reason,
                stopped,
                server_stopped,
                signer_failed,
                leave_resting_orders,
            ),
            None => match take_queued_fee_disposal(&mut inbox) {
                Some((reason, stopped)) => (true, reason, stopped, None, false, true),
                None => {
                    let fenced = running.commands_fenced();
                    (
                        fenced,
                        "algo feed ended".to_owned(),
                        None,
                        None,
                        false,
                        fenced,
                    )
                }
            },
        };
    let reason = reason.as_str();
    let (chasers, twaps) = (book.active_chasers(), twap.active_twaps(&name));
    // The epoch's end lists what was running where the host took the stop (§7).
    let epoch_end = (
        if server_stopped.is_some() {
            tealstreet_events::v1::EpochEnd::ServerStop
        } else if signer_failed {
            tealstreet_events::v1::EpochEnd::SignerFailure
        } else {
            tealstreet_events::v1::EpochEnd::Stop
        },
        crate::algo_notify::epoch_jobs(&chasers, &twaps),
    );
    running.finish_release_handover(&twaps);
    let leaving = disposing.then(|| running.take_leaving()).flatten();
    let page_leaves = leaving.is_some();
    if page_leaves {
        port.own_orders.begin_stop(&chasers, &twaps, &port.store());
    }
    let mut fee_output = fee_stop_output(&chasers, &twaps, &port.store(), &name);
    if leave_resting_orders {
        scope.dispose();
        let (notices, ends) = port.take_unheard_for_dispose();
        fee_output.notices.extend(notices);
        fee_output.ends.extend(ends);
    }
    running.publish_fee_stop(fee_output);
    if let Some(queued) = server_stopped {
        if let Some(tap) = &tap {
            tap.server_stopped(&chasers, &twaps);
        }
        let _ = queued.send(());
    }
    if !disposing && let Some(tap) = &tap {
        tap.feed_failed(&chasers, &twaps);
    }
    let stop_notices = |may_rest| stop_notices(&chasers, &twaps, &port.store(), reason, may_rest);
    let (stopped_notices, unsettled_notices) =
        (stop_notices(leave_resting_orders), stop_notices(true));
    // Kept for the next init only when no browser is there to be sent them.
    let unheard_notices = || port.take_unheard_for_dispose();
    let twap_ends = twaps.iter().filter_map(|twap| {
        let id = twap["id"].as_str()?;
        Some(algo_msg(
            &name,
            "twap:complete",
            serde_json::json!({"id": id, "end": "stopped"}).to_string(),
        ))
    });
    let mut kept = Kept::default();
    match &stopped {
        Some(stopped) => {
            let (errors, ends) = unheard_notices();
            kept.notices.extend(errors);
            kept.notices.extend(unsettled_notices.iter().cloned());
            kept.ends = ends;
            if leave_resting_orders {
                kept.ends.extend(twap_ends);
            }
            if kept != Kept::default() {
                stopped(kept.clone());
            }
        }
        None if leave_resting_orders => {}
        None => {
            for notice in &stopped_notices {
                (port.broadcast)(Some(notice.frame(&name)));
            }
            if leave_resting_orders {
                for frame in twap_ends {
                    (port.broadcast)(Some(frame));
                }
            }
        }
    }
    if !leave_resting_orders {
        twap.terminate_all();
    }
    let errors_before = port.errors.get();
    let settling = async {
        twap.placements_settled().await;
        book.shutdown(reason).await;
        if running.draining() {
            running.automations_settled().await;
        }
        if page_leaves {
            port.own_orders.cancels_answered().await;
        }
    };
    // The main loop has ended, so the cancels' answers and the rows they close
    // must still be read here, or every drain waits out its deadline.
    let deadline_passed = if leave_resting_orders {
        false
    } else {
        let pumped = async {
            tokio::pin!(settling);
            let mut feed_open = true;
            loop {
                tokio::select! {
                    biased;
                    () = &mut settling => break,
                    batch = feed.next(), if feed_open => {
                        let Some(batch) = batch else {
                            feed_open = false;
                            continue;
                        };
                        for notice in &batch.notices {
                            port.settle(notice);
                        }
                        if batch.rejoined {
                            port.client.set(feed.client());
                            port.interrupt_pending();
                        }
                        if (batch.frames > 0 || batch.rejoined)
                            && let Some(snapshot) = port.read_engine(&handle).await
                        {
                            let live_fills = live_fills(&tap, &batch);
                            let change = port.apply(snapshot, batch.fills, batch.rejoined);
                            if let (Some(tap), Some(fills)) = (&tap, live_fills) {
                                tap.record_fills(&fills, &port.store());
                            }
                            port.subscribers
                                .borrow_mut()
                                .retain(|tx| tx.send(change.clone()).is_ok());
                        }
                    }
                }
            }
        };
        tokio::time::timeout(SHUTDOWN_DEADLINE, pumped)
            .await
            .is_err()
    };
    // The debounce task dies with the scope: send what it was holding now,
    // then the epoch's end, which follows its last transitions.
    if let Some(tap) = &tap {
        tap.flush_fills(&port.store(), true);
        if disposing {
            let (end, jobs) = epoch_end;
            tap.epoch_end(end, jobs);
        }
    }
    if deadline_passed {
        crate::state::Log::error(
            &format!(
                "{name}: chaser shutdown passed its deadline; cancels may be unsettled and orders may rest"
            ),
            &crate::telemetry::Report {
                kind: "algos.shutdown_deadline_passed",
                summary: "chaser shutdown passed its deadline; cancels may be unsettled and orders may rest",
                user_id: Some(&who.user),
                user_tag: Some(crate::accounts::user_tag(&who.user)),
                venue: Some(&who.venue),
                ..Default::default()
            },
        );
        // A live browser was told they stopped; now it must check the orders.
        if stopped.is_none() {
            for notice in &unsettled_notices {
                (port.broadcast)(Some(notice.frame(&name)));
            }
        }
    }
    crate::audit::log(
        &who,
        reason,
        &crate::audit::algo_op("terminateAll", "{}"),
        if leave_resting_orders {
            serde_json::json!({"message": "venue cancels skipped; resting orders kept"})
        } else {
            shutdown_result(deadline_passed, port.errors.get() != errors_before)
        },
    );
    // Its cancels can fail too, with no browser to tell: a fuller notice replaces the first.
    if let Some(stopped) = &stopped {
        let (raised, ended) = unheard_notices();
        if raised.is_some() || !ended.is_empty() {
            kept.notices.extend(raised);
            kept.ends.extend(ended);
            stopped(kept);
        }
    }
    scope.dispose();
    handle.leave(feed.client());
    running.clear_work();
    if !disposing {
        crate::state::Log::warn(&format!(
            "{name}: algo feed ended; algos stopped, the account keeps running"
        ));
        return;
    }
    if leave_resting_orders {
        running.dispose_fee_engine(&handle, link_signer.as_deref());
    } else {
        handle.dispose();
        if let Some(signer) = &link_signer {
            signer.mark_unavailable();
        }
    }
    if let Some(page) = leaving {
        page.stopped(port.own_orders.left(&port.store()));
    }
}

/// Answers a hosted nuke exactly once. Disposing the account aborts the nuke's
/// task mid-leg; the client is then told the outcome is unknown instead of
/// waiting out its deadline with no answer.
type NukeSettle = Box<dyn FnOnce(Result<Value, Value>)>;
struct NukeReply(Option<NukeSettle>);
impl NukeReply {
    fn settle(mut self, outcome: Result<Value, Value>) {
        if let Some(settle) = self.0.take() {
            settle(outcome);
        }
    }
}
impl Drop for NukeReply {
    fn drop(&mut self) {
        if let Some(settle) = self.0.take() {
            settle(Err(serde_json::json!({
                "message": "Nuke interrupted: the account closed before every leg settled; check positions and open orders",
                "outcome": "unknown",
            })));
        }
    }
}

/// A command's completion as the chaser sees it. The Phemex capacity cause
/// distinguishes local saturation from venue throttling for retry decisions.
fn completion(notice: &Value) -> Result<String, VenueError> {
    match (notice["result"].as_str(), notice["error"].as_str()) {
        (Some(result), _) => Ok(result.to_owned()),
        (None, Some(message)) => {
            let mut error = VenueError::new(message);
            error.kind = notice["detail"]["kind"].as_str().and_then(error_kind);
            error.venue_code = notice["detail"]["venueCode"].as_str().map(str::to_owned);
            error.outcome = match notice["detail"]["outcome"].as_str() {
                Some("unknown") => Some(Outcome::Unknown),
                Some("rejected") => Some(Outcome::Rejected),
                Some("notSent") => Some(Outcome::NotSent),
                _ => None,
            };
            // `be` tells whether the old stop was put back.
            error.protection = match notice["detail"]["protection"].as_str() {
                Some("restored") => Some(Protection::Restored),
                Some("unprotected") => Some(Protection::Unprotected),
                _ => None,
            };
            if error.kind == Some(ErrorKind::RateLimited)
                && error.outcome == Some(Outcome::NotSent)
                && notice["detail"]["causeCode"].as_str() == Some("PHEMEX_TRADING_CAPACITY")
            {
                error.cause_code = Some(ErrorCause::PhemexTradingCapacity);
            }
            Err(error)
        }
        (None, None) => Ok("null".into()),
    }
}

/// A chase's end as replayed to a page that was away: marked, so the page tells it
/// once, since the fill toast it would have shown went with the page.
fn replayed(op: &str, data: &str) -> String {
    match serde_json::from_str::<Value>(data) {
        Ok(Value::Object(mut end)) if is_algo_end(op) => {
            end.insert("replayed".into(), Value::Bool(true));
            Value::Object(end).to_string()
        }
        _ => data.to_owned(),
    }
}

/// An algo's end and its outcome warnings are owed to a page that was away, as errors are.
fn owed_on_rejoin(op: &str) -> bool {
    op == "warning" || is_algo_end(op)
}

/// Marks a command as the resident's own on `port` (TEAL-835): `Port::settle` then reads the
/// account's pre-dispatch refusal of it and keeps its partial-effect evidence.
fn resident_marker(port: &Rc<Port>) -> Box<dyn Fn(CommandId) -> crate::resident_auto_stop::Mark> {
    let port = port.clone();
    Box::new(move |id| {
        port.resident_commands.borrow_mut().insert(id);
        Box::new(Unmark(Rc::downgrade(&port), id))
    })
}

/// A resident command's mark: dropped once its write is over (answered, refused before the port
/// queued it, timed out or drained on a rejoin), it unmarks the id, so none stays marked for a
/// later chaser, TWAP or exec command reusing it (TEAL-898).
struct Unmark(std::rc::Weak<Port>, CommandId);

impl Drop for Unmark {
    fn drop(&mut self) {
        if let Some(port) = self.0.upgrade() {
            port.resident_commands.borrow_mut().remove(&self.1);
        }
    }
}

/// What a nuke's audit line records: `ok`, or the scrubbed text of what went wrong.
fn nuke_audit(mode: &str, outcome: &Result<Value, Value>) -> Value {
    let text = match outcome {
        // The browser's own reply carries this as a warning.
        Ok(done) if mode == "algos" => &done["warning"],
        Ok(_) => &Value::Null,
        Err(error) => &error["message"],
    };
    match (text.as_str(), outcome) {
        (Some(text), _) => safe_cex_engine::diagnostic::scrub(text).into(),
        (None, Ok(_)) => "ok".into(),
        (None, Err(_)) => text.clone(),
    }
}

/// A chase's or TWAP's own end: without it a page reads the vanished row as lost.
fn is_algo_end(op: &str) -> bool {
    matches!(op, "chaser:complete" | "twap:complete")
}

fn error_kind(kind: &str) -> Option<ErrorKind> {
    Some(match kind {
        "rejected" => ErrorKind::Rejected,
        "invalidInput" => ErrorKind::InvalidInput,
        "insufficientBalance" => ErrorKind::InsufficientBalance,
        "authInvalid" => ErrorKind::AuthInvalid,
        "authExpired" => ErrorKind::AuthExpired,
        "authPermission" => ErrorKind::AuthPermission,
        "rateLimited" => ErrorKind::RateLimited,
        "network" => ErrorKind::Network,
        "timeout" => ErrorKind::Timeout,
        "venueUnavailable" => ErrorKind::VenueUnavailable,
        "unsupported" => ErrorKind::Unsupported,
        "internal" => ErrorKind::Internal,
        _ => return None,
    })
}

#[cfg(test)]
#[path = "nuke_cleanup_tests.rs"]
mod nuke_cleanup_tests;

// Rule 5 (Sam, 2026-11-20): display wording only; outcome and no-retry checks stay.
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn test_account() -> (
        Arc<crate::accounts::Account>,
        mpsc::UnboundedReceiver<AlgoInput>,
    ) {
        crate::accounts::testing::account_on(
            crate::accounts::testing::HeldLoad {
                placed: Arc::default(),
                load_after_ms: None,
                ticker: false,
            },
            ("A", "main", "bybit"),
            None,
            "fingerprint".into(),
            Arc::new(Running::new(Arc::new(tokio::sync::watch::channel(0).0))),
        )
    }

    /// The algo host's port on `account`, as `run` builds it, with no tab attached.
    fn test_port(account: &crate::accounts::Account) -> Port {
        Port::on(account)
    }

    /// Codex r5 5, Claude r5 (#4417): a resident write goes through the marker the algo host
    /// gives the resident, so the real port reads the account's answer as the resident's. A
    /// pre-dispatch refusal (its pending limit) settles it `notSent` and its side is free at once;
    /// a rejection that kept an order keeps its side held under the kept id. Unmarked, the port
    /// leaves the refusal to the 60 s answer timeout and drops the kept-order evidence.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn a_resident_write_is_answered_as_the_residents_through_the_port() {
        use crate::resident_auto_stop::{Gate, Holds, Input, Resident, WriteHold};
        let refused = |id: CommandId| json!({"type": "error", "command": id, "error": "pending command limit reached"});
        let kept = |id: CommandId| {
            json!({"type": "done", "command": id, "error": "refused", "detail": {
                "outcome": "rejected", "partial": {"orderIds": ["kept-1"]}}})
        };
        for (answer, held) in [
            (&refused as &dyn Fn(CommandId) -> Value, None),
            (&kept, Some(["kept-1".to_owned()].into())),
        ] {
            tokio::task::LocalSet::new()
                .run_until(async {
                    let (account, _inbox) = test_account();
                    let port = Rc::new(test_port(&account));
                    *port.store.borrow_mut() = crate::resident_auto_stop::tests::long_store();
                    let holds = Holds::default();
                    let gate = Gate {
                        may_write: Arc::new(|| true),
                        admit: Arc::new(|_, _, enqueue| {
                            enqueue();
                            Some(Box::new(()) as WriteHold)
                        }),
                        delivered: Arc::new(|| 0),
                        authority: crate::resident_auto_stop::authorizing(),
                        holds: holds.clone(),
                    };
                    let resident = Resident::new(
                        port.clone(),
                        "main",
                        "A",
                        gate,
                        Box::new(crate::resident_auto_stop::Presence::default),
                        Box::new(|| true),
                        Box::new(|_| {}),
                        Rc::new(Cell::new(false)),
                        resident_marker(&port),
                        Box::new(|_| {}),
                        Box::new(|| safe_cex_enforced_risk::host::maintainer::Connection {
                            connected: true,
                            closes: 0,
                        }),
                    );
                    // the orders read a first stop waits on (TEAL-1002) is the port's first command
                    let cover = resident.first_read_cover();
                    let (tx, rx) = mpsc::unbounded_channel();
                    tokio::task::spawn_local(resident.run(rx));
                    tx.send(Input::Deliver(Box::new(
                        crate::resident_auto_stop::tests::delivery(1, true),
                    )))
                    .unwrap();
                    let mut id = None;
                    for _ in 0..10_000 {
                        tokio::task::yield_now().await;
                        let next = port.pending.borrow().keys().next().copied();
                        match next {
                            Some(1) => {
                                // a read refused before dispatch settles too, leaving nothing pending
                                port.settle(&answer(1));
                                assert!(port.pending.borrow().is_empty());
                                port.store
                                    .borrow_mut()
                                    .orders_read_covers
                                    .push(cover.clone());
                                let read = Change {
                                    orders_read: true,
                                    ..Change::default()
                                };
                                for tx in port.subscribers.borrow().iter() {
                                    tx.send(read.clone()).unwrap();
                                }
                            }
                            Some(_) => {
                                id = next;
                                break;
                            }
                            None => {}
                        }
                    }
                    let id = id.expect("the stop reaches the port");
                    assert_eq!(holds.lock().unwrap().len(), 1, "held while it is queued");
                    port.settle(&answer(id));
                    for _ in 0..8 {
                        tokio::task::yield_now().await;
                    }
                    let ids: Vec<Option<std::collections::BTreeSet<String>>> = holds
                        .lock()
                        .unwrap()
                        .values()
                        .map(|hold| Some(hold.ids().clone()))
                        .collect();
                    match &held {
                        None => assert!(ids.is_empty(), "refused before dispatch: side free"),
                        Some(_) => {
                            assert_eq!(ids, std::slice::from_ref(&held), "held under the kept id")
                        }
                    }
                })
                .await;
        }
    }

    /// Review of #4501 (CodeRabbit r5037905122): the host's own venue reads (the referral ask,
    /// balance info) are refused before dispatch when the account is at its pending limit. The
    /// read settles `NotSent` at once, never waits forever holding the resident signer, and an
    /// unanswered read ends at its limit with its pending entry gone.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn a_venue_read_refused_before_dispatch_or_never_answered_ends() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (account, _inbox) = test_account();
                let port = Rc::new(test_port(&account));
                let asked = |port: &Rc<Port>| {
                    let port = port.clone();
                    tokio::task::spawn_local(async move {
                        venue_answer(&port, VenueAction::EnsureReferrer, None).await
                    })
                };
                let sent = |port: &Rc<Port>| loop {
                    if let Some(id) = port.pending.borrow().keys().next().copied() {
                        break id;
                    }
                };
                let read = asked(&port);
                tokio::task::yield_now().await;
                let id = sent(&port);
                port.settle(&json!({"type": "error", "command": id, "error": "pending command limit reached"}));
                let refused = tokio::time::timeout(Duration::from_secs(1), read)
                    .await
                    .expect("a refused read settles at once")
                    .unwrap()
                    .unwrap_err();
                assert_eq!(refused.outcome, Some(Outcome::NotSent));
                assert!(port.resident_commands.borrow().is_empty());
                let read = asked(&port);
                tokio::task::yield_now().await;
                sent(&port);
                let unanswered = read.await.unwrap().unwrap_err();
                assert_ne!(unanswered.outcome, Some(Outcome::NotSent), "never proven unsent");
                assert!(port.pending.borrow().is_empty(), "no pending entry is left behind");
                assert!(port.resident_commands.borrow().is_empty());
            })
            .await;
    }

    /// TEAL-898 (round-6 review of #4417): a resident command's mark lasts only as long as the
    /// write the resident awaits: answered, refused before the port queued it, timed out or
    /// drained on a rejoin, it is unmarked, so the id never stays marked for a later chaser, TWAP
    /// or exec command to reuse. The control is a mark still held.
    #[tokio::test(flavor = "current_thread")]
    async fn a_resident_mark_ends_with_its_write() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (account, _inbox) = test_account();
                let port = Rc::new(test_port(&account));
                let mark = resident_marker(&port);
                let held = mark(5);
                let ended = mark(6);
                drop(ended);
                let marked = port.resident_commands.borrow().clone();
                assert!(marked.contains(&5), "control: its write is still awaited");
                assert!(!marked.contains(&6), "{marked:?}");
                drop(held);
                assert!(port.resident_commands.borrow().is_empty());
            })
            .await;
    }

    /// CodeRabbit (#4417): the native host refuses a command it never queued (its pending limit,
    /// its command IDs exhausted) with an `error` notice naming it. The port settles a resident
    /// write's `NotSent`, not after a 60 s wait as an unknown. A duplicate ID names an earlier
    /// command still in flight, so it settles nothing. Only resident writes read these refusals.
    /// Resident writes and typed EXEC retain partial effects and settle them as unknown.
    #[tokio::test(flavor = "current_thread")]
    async fn the_port_settles_a_refusal_before_dispatch_as_not_sent() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (account, _inbox) = test_account();
                let port = test_port(&account);
                let waiting = |id, resident: bool| {
                    let (tx, rx) = oneshot::channel();
                    port.pending.borrow_mut().insert(
                        id,
                        PendingAlgoCommand {
                            sender: tx,
                            keep_partial_effects: false,
                        },
                    );
                    if resident {
                        port.resident_commands.borrow_mut().insert(id);
                    }
                    rx
                };
                let refused = |id, error| json!({"type": "error", "command": id, "error": error});
                let mut other = waiting(1, false);
                port.settle(&refused(1, "pending command limit reached"));
                assert!(
                    other.try_recv().is_err(),
                    "another algo's command keeps the account's existing answers"
                );
                for (id, error) in [
                    (2, "pending command limit reached"),
                    (3, "account command IDs exhausted"),
                ] {
                    let mut rx = waiting(id, true);
                    port.settle(&refused(id, error));
                    let settled = rx.try_recv().expect("settled").unwrap_err();
                    assert_eq!(settled.outcome, Some(Outcome::NotSent), "{error}");
                    assert_eq!(settled.message, error);
                }
                let mut rx = waiting(4, true);
                port.settle(&refused(4, "command ID already pending"));
                assert!(rx.try_recv().is_err(), "the earlier command settles it");
                port.settle(&json!({"type": "error", "command": 4, "error": "invalid command"}));
                assert!(rx.try_recv().is_err(), "an unknown error proves nothing");
                port.settle(&json!({"type": "done", "command": 4, "result": "null"}));
                assert_eq!(rx.try_recv().unwrap().unwrap(), "null", "control");

                let mut duplicate = waiting(7, true);
                port.settle(
                    &json!({"type":"done","command":7,"error":"Position stop already set",
                    "detail":{"kind":"rejected","outcome":"rejected","venueCode":"102114"}}),
                );
                let settled = duplicate.try_recv().unwrap().unwrap_err();
                assert_eq!(settled.kind, Some(ErrorKind::Rejected));
                assert_eq!(settled.outcome, Some(Outcome::Rejected));
                assert_eq!(settled.venue_code.as_deref(), Some("102114"));

                let kept = |id| {
                    json!({"type": "done", "command": id, "error": "refused", "detail": {
                        "outcome": "rejected", "partial": {"orderIds": ["kept-1"]}}})
                };
                let mut resident = waiting(5, true);
                port.settle(&kept(5));
                let settled = resident.try_recv().unwrap().unwrap_err();
                assert_eq!(settled.outcome, Some(Outcome::Unknown));
                assert_eq!(settled.partial.unwrap().order_ids, ["kept-1"]);
                let mut refused_exec = waiting(8, false);
                port.pending
                    .borrow_mut()
                    .get_mut(&8)
                    .unwrap()
                    .keep_partial_effects = true;
                port.settle(&refused(8, "pending command limit reached"));
                assert_eq!(
                    refused_exec.try_recv().unwrap().unwrap_err().outcome,
                    Some(Outcome::NotSent)
                );

                let mut exec = waiting(7, false);
                port.pending
                    .borrow_mut()
                    .get_mut(&7)
                    .unwrap()
                    .keep_partial_effects = true;
                port.settle(&kept(7));
                let settled = exec.try_recv().unwrap().unwrap_err();
                assert_eq!(settled.outcome, Some(Outcome::Unknown));
                assert_eq!(settled.partial.unwrap().order_ids, ["kept-1"]);
                // TEAL-1015: counts that name no order do not undo a proven `notSent`.
                for (id, detail, expected) in [
                    (9, json!({"outcome": "notSent"}), Outcome::NotSent),
                    (10, json!({"outcome": "rejected"}), Outcome::Unknown),
                    (11, json!({"outcome": "unknown"}), Outcome::Unknown),
                ] {
                    let mut unsent = waiting(id, false);
                    port.pending
                        .borrow_mut()
                        .get_mut(&id)
                        .unwrap()
                        .keep_partial_effects = true;
                    let mut detail = detail;
                    detail["message"] = "refused before send".into();
                    detail["partial"] = json!({"orderIds": [], "total": 1, "failedIndex": 0});
                    detail["elements"] = json!([{"index": 0, "status": "notSent",
                        "error": {"message": "refused before send"}}]);
                    port.settle(&json!({"type": "done", "command": id, "detail": detail,
                        "error": r#"{"message":"refused before send","partialOrderIds":[]}"#}));
                    let settled = unsent.try_recv().unwrap().unwrap_err();
                    assert_eq!(settled.outcome, Some(expected), "{id}");
                    if expected == Outcome::NotSent {
                        assert_eq!(settled.message, "refused before send");
                        assert!(settled.partial.is_none());
                    }
                }
                let mut other = waiting(6, false);
                port.settle(&kept(6));
                let settled = other.try_recv().unwrap().unwrap_err();
                assert_eq!(
                    (settled.outcome, settled.partial.is_none()),
                    (Some(Outcome::Rejected), true),
                    "another algo's decoding is unchanged"
                );
                account.handle.dispose();
            })
            .await;
    }

    /// TEAL-571: once a fee change retires the account, no algo command is queued on it, whichever
    /// way it reaches the port. The control is the same command before the fence.
    #[tokio::test(flavor = "current_thread")]
    async fn a_fee_retired_ports_commands_are_not_sent() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (account, _inbox) = test_account();
                let port = test_port(&account);
                let cancel = |command| Command::CancelOrders {
                    command,
                    ids: vec!["o-1".into()],
                };
                drop(port.command(cancel(1)));
                assert!(port.pending.borrow().contains_key(&1), "control: queued");
                account.running.fence_algo_commands();
                let holds: safe_cex_engine::CommandAuthority =
                    Arc::new(|| Some(Box::new(()) as safe_cex_engine::AuthorityGuard));
                let fence: safe_cex_native::CommandFence = Arc::new(|| Ok(()));
                for sent in [
                    port.command(cancel(2)),
                    port.command_with_authority(cancel(3), holds),
                    port.dispatch_command(cancel(4), true, None, Some(fence)),
                ] {
                    assert_eq!(sent.await.unwrap_err().outcome, Some(Outcome::NotSent));
                }
                assert_eq!(port.pending.borrow().len(), 1);
                account.handle.dispose();
            })
            .await;
    }

    /// TEAL-1060: a script's whole take profit on WOO is told to the resident before it goes out,
    /// then the ids its answer names, or none when it failed. The resident's own writes are not.
    #[tokio::test(flavor = "current_thread")]
    async fn the_port_tells_the_resident_of_a_take_profit_and_its_answer() {
        use crate::resident_auto_stop::{Input, WholeOrdersAnswer};
        tokio::task::LocalSet::new()
            .run_until(async {
                let (account, _inbox) = test_account();
                let mut port = test_port(&account);
                port.who.venue = "woo".into();
                let (tell, mut told) = mpsc::unbounded_channel();
                port.resident.set(tell).unwrap();
                let place = |command| Command::PlaceOrders {
                    command,
                    orders: vec![
                        serde_json::from_value(json!({"symbol":"BTCUSDT","type":"take_profit_market","side":"sell","amount":0.0,"price":70000.0}))
                            .unwrap(),
                    ],
                };
                let placed = WholeOrdersAnswer::Placed(vec!["88".into(), "89".into()]);
                for (id, outcome, expected) in [
                    (1, json!({"result":"[\"88\",\"89\"]"}), placed),
                    (2, json!({"error":"refused","detail":{"outcome":"notSent"}}), WholeOrdersAnswer::NoEffect),
                    (3, json!({"error":"refused","detail":{"outcome":"rejected"}}), WholeOrdersAnswer::Unknown),
                ] {
                    let sent = port.dispatch_command(place(id), false, None, None);
                    let Input::WholeOrdersSent(key, orders) = told.try_recv().unwrap() else {
                        panic!("told before it is sent");
                    };
                    assert_eq!(orders[0].symbol, "BTCUSDT");
                    let mut answer = outcome;
                    answer["type"] = "done".into();
                    answer["command"] = id.into();
                    port.settle(&answer);
                    let _ = sent.await;
                    let Input::WholeOrdersAnswered(answered, heard) = told.try_recv().unwrap()
                    else {
                        panic!("told of the answer");
                    };
                    assert_eq!((answered, heard), (key, expected));
                }
                let own: safe_cex_engine::CommandAuthority =
                    Arc::new(|| Some(Box::new(()) as safe_cex_engine::AuthorityGuard));
                drop(port.dispatch_command(place(4), false, Some(own), None));
                assert!(told.try_recv().is_err(), "the resident's own write");
                account.handle.dispose();
            })
            .await;
    }

    /// TEAL-1102: EXEC trades through the plain port, whose cancels can name the user's orders.
    #[tokio::test(flavor = "current_thread")]
    async fn only_a_chase_or_twap_command_counts_as_its_own_order() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (account, _inbox) = test_account();
                let port = Rc::new(test_port(&account));
                let place = || Command::PlaceOrders {
                    command: 1,
                    orders: vec![
                        serde_json::from_value(json!({"symbol":"BTCUSDT","type":"limit","side":"sell","amount":0.001,"price":70000.0}))
                            .unwrap(),
                    ],
                };
                let exec = port.command(place());
                assert!(port.own_orders.left(&port.store()).is_empty());
                let chase = stop::OwnOrdersPort(port.clone()).command(place());
                assert_eq!(port.own_orders.left(&port.store()).len(), 1);
                drop((exec, chase));
                account.handle.dispose();
            })
            .await;
    }

    /// TEAL-872 (Claude r1): the algo port hands a command's host authority to the account with
    /// it, so a placement whose authority already ended is never handled; its control is.
    #[tokio::test(flavor = "current_thread")]
    async fn the_port_sends_a_command_with_its_authority() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let placed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let (account, _inbox) = crate::accounts::testing::account_on(
                    crate::accounts::testing::HeldLoad {
                        placed: placed.clone(),
                        load_after_ms: Some(0.),
                        ticker: false,
                    },
                    ("A", "main", "bybit"),
                    None,
                    "fingerprint".into(),
                    Arc::new(Running::new(Arc::new(tokio::sync::watch::channel(0).0))),
                );
                let mut link = account.handle.join(5, false).await.unwrap();
                tokio::time::sleep(Duration::from_millis(200)).await;
                let port = Port {
                    handle: account.handle.clone(),
                    client: Cell::new(5),
                    store: RefCell::default(),
                    subscribers: RefCell::default(),
                    next: Cell::new(0),
                    pending: RefCell::default(),
                    resident_commands: RefCell::default(),
                    resident: Default::default(),
                    name: "main".into(),
                    who: crate::audit::Who {
                        user: "A".into(),
                        account: "main".into(),
                        venue: "bybit".into(),
                    },
                    emit: Box::new(|_| {}),
                    broadcast: Box::new(|_| Holding::default()),
                    placed: account.placed.clone(),
                    unheard: RefCell::default(),
                    devices: RefCell::default(),
                    errors: Cell::new(0),
                    page_signs: false,
                    running: account.running.clone(),
                    tap: None,
                    dispatched_authorities: RefCell::default(),
                    own_orders: stop::OwnOrders::default(),
                };
                let place = |command| Command::PlaceOrders {
                    command,
                    orders: vec![
                        serde_json::from_value(json!({"symbol":"BTCUSDT","type":"limit","side":"sell","amount":0.001,"price":70000.0}))
                            .unwrap(),
                    ],
                };
                let ended: safe_cex_engine::CommandAuthority = Arc::new(|| None);
                let holds: safe_cex_engine::CommandAuthority =
                    Arc::new(|| Some(Box::new(()) as safe_cex_engine::AuthorityGuard));
                drop(port.command_with_authority(place(1), ended));
                drop(port.command_with_authority(place(2), holds));
                let handled = tokio::time::timeout(Duration::from_secs(5), async {
                    while placed.load(std::sync::atomic::Ordering::SeqCst) == 0 {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await;
                assert!(handled.is_ok(), "control: the held one is handled");
                tokio::time::sleep(Duration::from_millis(50)).await;
                assert_eq!(
                    placed.load(std::sync::atomic::Ordering::SeqCst),
                    1,
                    "the ended one never reaches the venue"
                );
                while link.outgoing.try_recv().is_ok() {}
                account.handle.dispose();
            })
            .await;
    }

    #[test]
    fn only_a_start_refused_for_its_own_option_symbol_settles_not_sent() {
        let chase = json!({"symbol":"BTC-27DEC26-100000-C"}).to_string();
        let twap = json!({"activeMarket":{"symbol":"BTC-27DEC26-100000-C"}}).to_string();
        let chase_refusal = safe_cex_algos::option_refusal("Chase", "BTC-27DEC26-100000-C");
        let twap_refusal = safe_cex_algos::option_refusal("TWAP", "BTC-27DEC26-100000-C");
        assert!(is_option_start_refusal(
            "chaser:start",
            &chase,
            &chase_refusal
        ));
        assert!(is_option_start_refusal("twap:start", &twap, &twap_refusal));
        // Any other op, even with the same words, keeps the unknown receipt.
        assert!(!is_option_start_refusal(
            "chaser:amend",
            &chase,
            &chase_refusal
        ));
        assert!(!is_option_start_refusal("exec", &chase, &chase_refusal));
        assert!(!is_option_start_refusal(
            "twap:start",
            &twap,
            &chase_refusal
        ));
        // A symbol echoing the refusal's words cannot pass for one.
        let echo = "X isn’t available for options: BTCUSDT is an option market. Place a limit order instead.";
        let spoof = json!({"symbol": echo}).to_string();
        assert!(!is_option_start_refusal(
            "chaser:start",
            &spoof,
            &format!("Order for {echo} was refused")
        ));
        assert!(!is_option_start_refusal(
            "chaser:start",
            &chase,
            &format!("{chase_refusal} (venue said)")
        ));
        assert!(!is_option_start_refusal(
            "chaser:start",
            "not json",
            &chase_refusal
        ));
    }

    #[test]
    fn a_retrying_warning_is_not_replayed_once_its_cancel_ended() {
        let kept = |op: &str, message: &str| {
            let data = serde_json::to_string(message).unwrap();
            Unheard {
                retrying: retrying_of(op, &data),
                end: false,
                ..kept_in(&UNHEARD, Duration::ZERO, &data)
            }
        };
        // The chaser's own retry warning (book.rs), so the prefix parser is pinned to real copy.
        let retry = "Chaser stopped, but BTCUSDT order 71b464ec is still open: Signing provider is unavailable. It can still fill until it is cancelled. Cancellation is being retried. Cancel it from your open orders.";
        let mut unheard = VecDeque::from([
            kept("warning", retry),
            kept("warning", &retry.replace("71b464ec", "other")),
            kept("chaser:complete", r#"{"id":"c1"}"#),
        ]);
        let ended =
            serde_json::to_string("Chaser stopped: BTCUSDT order 71b464ec is now cancelled")
                .unwrap();
        drop_superseded(&mut unheard, "log", &ended);
        assert_eq!(unheard.len(), 3, "only a warning or error ends a cancel");
        drop_superseded(&mut unheard, "warning", &ended);
        assert_eq!(unheard.len(), 2);
        assert!(
            unheard
                .iter()
                .all(|kept| kept.retrying.as_deref() != Some("71b464ec"))
        );
        let failed = serde_json::to_string(
            "Chase couldn’t confirm cancellation of BTCUSDT order a1, other: refused. Cancel it from your open orders.",
        )
        .unwrap();
        drop_superseded(&mut unheard, "error", &failed);
        assert_eq!(unheard.len(), 1, "the chase's end stays");
    }

    // Review B on #3844 (round 3): a TWAP started before the host reads a release's Dispose is
    // missing from the release's snapshot, so the host records its final list too.
    #[tokio::test]
    async fn only_a_release_records_the_twaps_its_dispose_stops() {
        let key = ("alice".to_owned(), "acct".to_owned());
        let released: crate::accounts::ReleasedTwaps = Default::default();
        let until = tokio::time::Instant::now() + std::time::Duration::from_secs(60);

        let running = Running::new(Arc::new(tokio::sync::watch::channel(0).0));
        running.attach_released(crate::accounts::ReleasedTwapGuard::for_test(released, key));
        assert!(
            !running.released_twap("plain-dispose"),
            "only a release records"
        );
        running.mark_released(until);
        running.finish_release_handover(&[serde_json::json!({"id": "started-late"})]);
        assert!(running.released_twap("started-late"));
    }
    #[tokio::test]
    async fn builder_fee_successor_waits_for_the_final_stopped_twap_list() {
        let key = ("alice".to_owned(), "acct".to_owned());
        let released: crate::accounts::ReleasedTwaps = Default::default();
        let old = Arc::new(Running::new(Arc::new(tokio::sync::watch::channel(0).0)));
        assert!(old.start_algo_host());
        let successor = Running::new(Arc::new(tokio::sync::watch::channel(0).0));
        old.attach_released(crate::accounts::ReleasedTwapGuard::for_test(
            released.clone(),
            key.clone(),
        ));
        successor.attach_released(crate::accounts::ReleasedTwapGuard::for_test(released, key));
        old.fence_stopped_twaps(tokio::time::Instant::now() + std::time::Duration::from_secs(60));
        let restore = successor.twap_restore_ready();
        tokio::pin!(restore);
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(
                std::future::Future::poll(restore.as_mut(), cx).is_pending()
            ))
            .await
        );
        drop(AlgoHostExit {
            running: old.clone(),
            handle: None,
            link: None,
            scope: None,
            final_chases: None,
            port: None,
            name: "acct".into(),
            final_twaps: Some(Box::new(|| vec![serde_json::json!({"id": "started-late"})])),
        });
        assert!(restore.await);
        assert!(successor.released_twap("started-late"));
    }

    #[test]
    fn builder_fee_clear_pending_only_work_notifies_drain() {
        let (ended, ended_rx) = tokio::sync::watch::channel(0);
        let running = Running::new(Arc::new(ended));
        running.refresh(&[], &[], 1);
        running.clear_work();
        assert_eq!(running.jobs().1, 0);
        assert!(ended_rx.has_changed().unwrap());
    }

    #[tokio::test]
    async fn builder_fee_restore_wait_does_not_capture_its_own_later_retirement() {
        let key = ("alice".to_owned(), "acct".to_owned());
        let released: crate::accounts::ReleasedTwaps = Default::default();
        let predecessor = Running::new(Arc::new(tokio::sync::watch::channel(0).0));
        let current = Running::new(Arc::new(tokio::sync::watch::channel(0).0));
        predecessor.attach_released(crate::accounts::ReleasedTwapGuard::for_test(
            released.clone(),
            key.clone(),
        ));
        current.attach_released(crate::accounts::ReleasedTwapGuard::for_test(
            released.clone(),
            key.clone(),
        ));
        let until = tokio::time::Instant::now() + Duration::from_secs(60);
        predecessor.fence_stopped_twaps(until);
        let restore = current.twap_restore_ready();
        tokio::pin!(restore);
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(
                std::future::Future::poll(restore.as_mut(), cx).is_pending()
            ))
            .await
        );
        current.fence_stopped_twaps(until);
        predecessor.finish_release_handover(&[]);
        assert!(
            !tokio::time::timeout(Duration::from_secs(1), restore)
                .await
                .unwrap()
        );
        let saved = serde_json::json!({"id": "saved"});
        assert!(
            current
                .with_twap_restore_admission(|| {
                    current.refresh(&[], std::slice::from_ref(&saved), 0);
                })
                .is_none()
        );
        assert!(current.jobs().0.is_empty());
        current.finish_release_handover(&[]);
        let successor = Running::new(Arc::new(tokio::sync::watch::channel(0).0));
        successor.attach_released(crate::accounts::ReleasedTwapGuard::for_test(released, key));
        assert!(successor.twap_restore_ready().await);
        assert!(!successor.released_twap("saved"));
        assert!(
            successor
                .with_twap_restore_admission(|| {
                    successor.refresh(&[], &[saved], 0);
                })
                .is_some()
        );
        assert_eq!(successor.jobs().0[0].id, "saved");
    }

    #[tokio::test]
    async fn builder_fee_handover_after_algo_host_exit_keeps_final_twap_ids() {
        let key = ("alice".to_owned(), "acct".to_owned());
        let released: crate::accounts::ReleasedTwaps = Default::default();
        let old = Arc::new(Running::new(Arc::new(tokio::sync::watch::channel(0).0)));
        assert!(old.start_algo_host());
        let successor = Running::new(Arc::new(tokio::sync::watch::channel(0).0));
        old.attach_released(crate::accounts::ReleasedTwapGuard::for_test(
            released.clone(),
            key.clone(),
        ));
        successor.attach_released(crate::accounts::ReleasedTwapGuard::for_test(released, key));
        drop(AlgoHostExit {
            running: old.clone(),
            handle: None,
            link: None,
            scope: None,
            final_chases: None,
            port: None,
            name: "acct".into(),
            final_twaps: Some(Box::new(|| {
                vec![serde_json::json!({"id": "stopped-before-release"})]
            })),
        });
        old.fence_stopped_twaps(tokio::time::Instant::now() + std::time::Duration::from_secs(60));
        assert!(old.release_handover.lock().unwrap().sender.is_none());
        assert!(successor.twap_restore_ready().await);
        assert!(successor.released_twap("stopped-before-release"));
    }

    #[tokio::test]
    async fn builder_fee_callback_and_final_twaps_survive_a_closed_inbox() {
        let key = ("alice".to_owned(), "acct".to_owned());
        let released: crate::accounts::ReleasedTwaps = Default::default();
        let old = Arc::new(Running::new(Arc::new(tokio::sync::watch::channel(0).0)));
        let successor = Running::new(Arc::new(tokio::sync::watch::channel(0).0));
        old.attach_released(crate::accounts::ReleasedTwapGuard::for_test(
            released.clone(),
            key.clone(),
        ));
        successor.attach_released(crate::accounts::ReleasedTwapGuard::for_test(released, key));
        assert!(old.start_algo_host());
        old.fence_stopped_twaps(tokio::time::Instant::now() + std::time::Duration::from_secs(60));
        let (sender, mut inbox) = mpsc::unbounded_channel();
        inbox.close();
        let delivered = Arc::new(Mutex::new(Vec::new()));
        let output = delivered.clone();
        old.register_fee_stop(Box::new(move |kept| output.lock().unwrap().push(kept)));
        assert!(
            sender
                .send(AlgoInput::DisposeKeepingOrders {
                    reason: "fee policy changed".into(),
                    stopped: None,
                })
                .is_err()
        );
        old.finish_release_without_algo_host();
        assert!(delivered.lock().unwrap().is_empty());
        drop(AlgoHostExit {
            running: old.clone(),
            handle: None,
            link: None,
            scope: None,
            final_chases: None,
            port: None,
            name: "acct".into(),
            final_twaps: Some(Box::new(|| vec![serde_json::json!({"id": "late-twap"})])),
        });
        assert!(successor.twap_restore_ready().await);
        assert!(successor.released_twap("late-twap"));
        let delivered = delivered.lock().unwrap();
        assert_eq!(delivered.len(), 1);
        assert!(
            delivered[0]
                .ends
                .iter()
                .any(|frame| frame.contains("late-twap"))
        );
    }

    #[tokio::test]
    async fn builder_fee_retirement_lifecycle_delivers_once_for_each_inbox_ordering() {
        for started in [false, true] {
            for closed in [false, true] {
                for exit_before_fence in [false, true] {
                    if !started && exit_before_fence {
                        continue; // An unstarted host has no feed that can exit.
                    }
                    let key = ("alice".to_owned(), "acct".to_owned());
                    let released: crate::accounts::ReleasedTwaps = Default::default();
                    let old = Arc::new(Running::new(Arc::new(tokio::sync::watch::channel(0).0)));
                    let successor = Running::new(Arc::new(tokio::sync::watch::channel(0).0));
                    old.attach_released(crate::accounts::ReleasedTwapGuard::for_test(
                        released.clone(),
                        key.clone(),
                    ));
                    successor.attach_released(crate::accounts::ReleasedTwapGuard::for_test(
                        released, key,
                    ));
                    let mut exit = started.then(|| {
                        assert!(old.start_algo_host());
                        AlgoHostExit {
                            running: old.clone(),
                            handle: None,
                            link: None,
                            scope: None,
                            final_chases: None,
                            port: None,
                            name: "acct".into(),
                            final_twaps: Some(Box::new(|| {
                                vec![serde_json::json!({"id": "retiring"})]
                            })),
                        }
                    });
                    if exit_before_fence {
                        drop(exit.take());
                        assert!(!successor.released_twap("retiring"));
                    }
                    let (sender, mut inbox) = mpsc::unbounded_channel();
                    if closed {
                        inbox.close();
                    }
                    old.fence_algo_commands();
                    old.fence_stopped_twaps(
                        tokio::time::Instant::now() + std::time::Duration::from_secs(60),
                    );
                    let delivered = Arc::new(Mutex::new(Vec::new()));
                    let output = delivered.clone();
                    old.register_fee_stop(Box::new(move |kept| output.lock().unwrap().push(kept)));
                    let accepted = sender
                        .send(AlgoInput::DisposeKeepingOrders {
                            reason: "fee policy changed".into(),
                            stopped: None,
                        })
                        .is_ok();
                    assert_eq!(accepted, !closed);
                    if !accepted {
                        old.finish_release_without_algo_host();
                    }
                    // Drop without consuming the message, including a send that was accepted
                    // before the host task was ever polled.
                    if !started && accepted {
                        exit = Some(AlgoHostExit {
                            running: old.clone(),
                            handle: None,
                            link: None,
                            scope: None,
                            final_chases: None,
                            port: None,
                            name: "acct".into(),
                            final_twaps: None,
                        });
                    }
                    drop(exit.take());
                    old.register_fee_stop(Box::new(|_| panic!("stop output delivered twice")));
                    assert!(successor.twap_restore_ready().await);
                    assert_eq!(successor.released_twap("retiring"), started);
                    assert_eq!(delivered.lock().unwrap().len(), 1);
                    assert!(!old.start_algo_host());
                    assert!(!old.send_algo_command(|| panic!("retired algo command")));
                }
            }
        }
    }

    #[test]
    fn builder_fee_disposal_survives_feed_exit_before_inbox_dispatch() {
        let (sender, mut inbox) = mpsc::unbounded_channel();
        let delivered = Arc::new(AtomicBool::new(false));
        let observed = delivered.clone();
        assert!(
            sender
                .send(AlgoInput::DisposeKeepingOrders {
                    reason: "fee policy changed".into(),
                    stopped: Some(Box::new(move |_| observed.store(true, Ordering::Release))),
                })
                .is_ok()
        );

        let (reason, stopped) = take_queued_fee_disposal(&mut inbox).unwrap();
        assert_eq!(reason, "fee policy changed");
        stopped.unwrap()(Kept::from("chaser stopped"));
        assert!(delivered.load(Ordering::Acquire));
        assert!(sender.is_closed());
    }

    #[tokio::test]
    async fn builder_fee_cancelled_host_disposes_and_retires_signer_with_chaser_output() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let link = safe_cex_remote_signer::SignerLink::new(7, Arc::new(|_| true));
                let (account, _inbox) =
                    crate::accounts::tests::held_account_with(Some(link.clone()), String::new());
                assert!(account.running.start_algo_host());
                let notices = Arc::new(Mutex::new(Vec::new()));
                let output = notices.clone();
                account.running.register_fee_stop(Box::new(move |kept| {
                    output.lock().unwrap().extend(kept.notices)
                }));
                account
                    .handle
                    .begin_disposal(safe_cex_native::DisposalCause::Replaced);
                account.running.fence_algo_commands();
                let chaser = ActiveChaser {
                    id: "retiring-chase".into(),
                    symbol: "BTCUSDT".into(),
                    size: 1.0,
                    side: safe_cex_engine::model::OrderSide::Buy,
                    max_attempts: 10.0,
                    reduce_only: false,
                    attempts: 1,
                    is_stopped: false,
                    stop_reason: String::new(),
                    current_order_ids: vec!["resting-child".into()],
                    origin: None,
                    twap_id: None,
                };
                let exit = AlgoHostExit {
                    running: account.running.clone(),
                    handle: Some(account.handle.clone()),
                    link: Some(link.clone()),
                    name: account.name.clone(),
                    final_twaps: None,
                    scope: None,
                    final_chases: Some(Box::new(move || vec![chaser.clone()])),
                    port: None,
                };
                assert!(link.is_available());
                drop(exit);

                assert!(!link.is_available());
                assert_eq!(
                    account.handle.disposal_cause(),
                    Some(safe_cex_native::DisposalCause::Replaced)
                );
                tokio::time::timeout(Duration::from_secs(2), async {
                    while account.handle.read(|_| ()).await.is_some() {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
                let notices = notices.lock().unwrap();
                assert_eq!(notices.len(), 1);
                assert_eq!(notices[0].algo.as_ref().unwrap().id, "retiring-chase");
                assert!(notices[0].text.contains("may still be open"));
            })
            .await;
    }

    #[test]
    fn builder_fee_replacement_fences_algo_commands_before_cleanup() {
        let running = Running::new(Arc::new(tokio::sync::watch::channel(0).0));
        assert!(running.send_algo_command(|| true));
        running.fence_algo_commands();
        assert!(!running.send_algo_command(|| panic!("retired actor must not enqueue a command")));
    }

    #[test]
    fn a_released_twap_is_dropped_from_a_restore_and_reported() {
        let mut rows = vec![
            serde_json::json!({"id": "released", "state": {"status": "running"}}),
            serde_json::json!({"id": "kept", "state": {"status": "running"}}),
        ];
        let dropped = drop_released_restores(&mut rows, |id| id == "released");
        assert_eq!(dropped, ["released"]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["id"], "kept");
    }

    fn kept_in(budget: &'static UnheardBudget, age: Duration, frame: &str) -> Unheard {
        let at = Instant::now().checked_sub(age).expect("uptime");
        Unheard {
            at,
            unheld_waiting: 1,
            bare_held: false,
            evicted: false,
            owed: Vec::new(),
            heard: Vec::new(),
            error: None,
            frame: frame.into(),
            retrying: None,
            end: true,
            counted: Counted::new(budget, at),
        }
    }

    fn kept_for(age: Duration) -> Unheard {
        kept_in(&UNHEARD, age, r#"{"t":"msg"}"#)
    }

    fn budget(cap: usize) -> &'static UnheardBudget {
        Box::leak(Box::new(UnheardBudget::new(cap)))
    }

    fn device(name: &str) -> Device {
        Device::Registration(name.into())
    }

    fn sent_on(socket: u64) -> Sent {
        Sent {
            socket,
            delivery: None,
            before: 0,
            after: 1,
        }
    }

    fn owed(name: &str, sent: Vec<Sent>) -> Owed {
        Owed {
            device: device(name),
            sent,
        }
    }

    const UNPROVED: fn(&Sent) -> bool = |_| false;

    /// iOS suspends a backgrounded app for minutes: a chase filled during a
    /// 4-minute suspension, and the woken app read it as lost.
    #[test]
    fn an_outcome_kept_through_a_minutes_long_suspension_is_still_owed() {
        assert!(still_owed(
            &mut kept_for(Duration::from_secs(4 * 60)),
            UNPROVED
        ));
        assert!(still_owed(
            &mut kept_for(Duration::from_secs(25 * 60)),
            UNPROVED
        ));
        assert!(!still_owed(
            &mut kept_for(UNHEARD_TTL + Duration::from_secs(1)),
            UNPROVED
        ));
    }

    #[test]
    fn a_replay_does_not_extend_an_outcome_past_its_ttl() {
        let mut replayed = kept_for(UNHEARD_TTL + Duration::from_secs(1));
        replayed.sent(device("phone"), sent_on(2));
        assert!(!still_owed(&mut replayed, UNPROVED));
    }

    /// The tab heard the end; the phone, asleep, was only known to the account.
    #[test]
    fn one_device_proving_an_outcome_leaves_it_owed_to_the_others() {
        let mut kept = Unheard {
            unheld_waiting: 0,
            owed: vec![owed("tab", vec![sent_on(1)]), owed("phone", Vec::new())],
            ..kept_for(Duration::ZERO)
        };
        let tab_proved = |sent: &Sent| sent.socket == 1;
        assert!(still_owed(&mut kept, tab_proved));
        assert_eq!(kept.heard, [device("tab")]);
        assert!(
            !kept.owed_on(&device("tab"), 3),
            "the tab is never told again"
        );
        assert!(kept.owed_on(&device("phone"), 4));
        kept.sent(device("phone"), sent_on(4));
        assert!(
            !kept.owed_on(&device("phone"), 4),
            "nor the same socket twice"
        );
        assert!(
            kept.owed_on(&device("phone"), 5),
            "a new socket of an unproved device"
        );
        assert!(still_owed(&mut kept, tab_proved));
        assert!(!still_owed(&mut kept, |sent: &Sent| sent.socket == 4));
    }

    /// Nobody held the account: a device it never knew is owed it, until one proves it.
    #[test]
    fn with_nobody_there_any_device_is_owed_it_until_one_proves_it() {
        let mut kept = kept_for(Duration::ZERO);
        assert!(still_owed(&mut kept, UNPROVED));
        assert!(kept.owed_on(&device("new"), 1));
        kept.sent(device("new"), sent_on(1));
        assert!(
            still_owed(&mut kept, UNPROVED),
            "a send alone proves nothing"
        );
        assert!(!still_owed(&mut kept, |_| true));
    }

    #[test]
    fn an_account_keeps_its_newest_outcomes_up_to_its_cap() {
        let budget = budget(usize::MAX);
        let mut unheard = VecDeque::new();
        for i in 0..UNHEARD_PER_ACCOUNT + 3 {
            keep(
                &mut unheard,
                kept_in(budget, Duration::ZERO, &i.to_string()),
            );
        }
        assert_eq!(unheard.len(), UNHEARD_PER_ACCOUNT);
        assert_eq!(unheard.front().unwrap().frame, "3", "the oldest went first");
        assert_eq!(
            budget.kept(),
            UNHEARD_PER_ACCOUNT,
            "each dropped one is freed"
        );
        drop(unheard);
        assert_eq!(budget.kept(), 0);
    }

    #[test]
    fn at_the_box_cap_an_account_replaces_its_oldest_instead_of_growing() {
        let budget = budget(3);
        let (mut a, mut b, mut c) = (VecDeque::new(), VecDeque::new(), VecDeque::new());
        for frame in ["a1", "a2", "a3"] {
            keep(&mut a, kept_in(budget, Duration::ZERO, frame));
        }
        keep(&mut a, kept_in(budget, Duration::ZERO, "a4"));
        let frames = |log: &VecDeque<Unheard>| {
            log.iter()
                .map(|kept| kept.frame.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(frames(&a), ["a2", "a3", "a4"]);
        assert_eq!(budget.kept(), 3);
        // An account holding none still keeps its newest: past the cap by one per account.
        keep(&mut b, kept_in(budget, Duration::ZERO, "b1"));
        keep(&mut b, kept_in(budget, Duration::ZERO, "b2"));
        assert_eq!(frames(&b), ["b2"]);
        assert_eq!(budget.kept(), 4);
        drop(a);
        keep(&mut c, kept_in(budget, Duration::ZERO, "c1"));
        keep(&mut c, kept_in(budget, Duration::ZERO, "c2"));
        assert_eq!(
            frames(&c),
            ["c1", "c2"],
            "under the cap again, an account grows"
        );
    }

    /// A phone foregrounded past the TTL, then backgrounded, is still
    /// remembered; a tab's reconnects are one record and never push it out.
    #[test]
    fn a_device_is_remembered_from_when_it_last_held_the_account() {
        let start = Instant::now()
            .checked_sub(UNHEARD_TTL + Duration::from_secs(120))
            .expect("uptime");
        let at = |minutes: u64| start + Duration::from_secs(minutes * 60);
        let mut devices = Devices::default();
        devices.joined(&device("phone"), 1, Arc::default(), at(0));
        devices.held(&[1], at(31));
        for socket in 10..40 {
            devices.joined(&device("tab"), socket, Arc::default(), at(31));
        }
        devices.held(&[39], at(32));
        let registrations: Vec<_> = devices.registrations().cloned().collect();
        assert_eq!(registrations, [device("phone"), device("tab")]);
        assert_eq!(devices.of(39).0, device("tab"));
        assert_eq!(
            devices.of(10).0,
            Device::Socket(10),
            "only its latest sockets"
        );
        devices.held(&[39], at(31 + 30));
        let registrations: Vec<_> = devices.registrations().cloned().collect();
        assert_eq!(registrations, [device("tab")], "30 min after it last held");
    }

    /// A same-socket re-init under a new `instanceId` (#3864) moves the socket: a
    /// registration it leaves with no socket was replaced, so it is forgotten at once.
    #[test]
    fn a_socket_reinit_as_another_registration_replaces_the_old_record() {
        let now = Instant::now();
        let mut devices = Devices::default();
        devices.joined(&device("tab1"), 7, Arc::default(), now);
        devices.moved(&device("tab1"), &device("tab2"), 7);
        devices.joined(&device("tab2"), 7, Arc::default(), now);
        assert_eq!(devices.of(7).0, device("tab2"));
        let registrations: Vec<_> = devices.registrations().cloned().collect();
        assert_eq!(registrations, [device("tab2")]);
        devices.held(&[7], now);
        assert_eq!(devices.bare_departed(), 0);
        assert!(!devices.overflowed(now));
    }

    /// A registration with another socket still holding keeps its record when one
    /// of its sockets re-inits as someone else.
    #[test]
    fn a_reinit_keeps_the_old_registration_while_its_other_socket_holds() {
        let now = Instant::now();
        let mut devices = Devices::default();
        devices.joined(&device("tab1"), 7, Arc::default(), now);
        devices.joined(&device("tab1"), 8, Arc::default(), now);
        devices.moved(&device("tab1"), &device("tab2"), 7);
        devices.joined(&device("tab2"), 7, Arc::default(), now);
        devices.held(&[7, 8], now);
        assert_eq!(devices.of(8).0, device("tab1"));
        let registrations: Vec<_> = devices.registrations().cloned().collect();
        assert_eq!(registrations, [device("tab1"), device("tab2")]);
    }

    /// Review B @ed54d3ec: a COSIGNED resume joins bare, then its re-init names the
    /// device on the same socket. That bare client did not leave.
    #[test]
    fn review_b_a_bare_socket_named_by_its_reinit_is_not_a_departure() {
        let now = Instant::now();
        let mut devices = Devices::default();
        devices.joined(&Device::Socket(7), 7, Arc::default(), now);
        devices.held(&[7], now);
        devices.moved(&Device::Socket(7), &device("phone"), 7);
        devices.joined(&device("phone"), 7, Arc::default(), now);
        devices.held(&[7], now);
        assert_eq!(devices.bare_departed(), 0);
        assert!(!devices.overflowed(now));
    }

    /// Review B @ed54d3ec: at `KNOWN_DEVICES`, the record a re-init emptied is the
    /// one evicted, recorded as a cap drop and a bare departure.
    #[test]
    fn review_b_a_moved_bare_socket_at_the_cap_is_not_an_overflow() {
        let now = Instant::now();
        let mut devices = Devices::default();
        for tab in 0..KNOWN_DEVICES - 1 {
            devices.joined(
                &device(&format!("tab-{tab}")),
                100 + tab as u64,
                Arc::default(),
                now,
            );
        }
        devices.joined(&Device::Socket(7), 7, Arc::default(), now);
        devices.moved(&Device::Socket(7), &device("phone"), 7);
        devices.joined(&device("phone"), 7, Arc::default(), now);
        assert!(
            !devices.overflowed(now),
            "nothing the account knew was dropped"
        );
        assert_eq!(devices.bare_departed(), 0);
    }

    /// Review A (#3868): two labels of one identity-keyed account (same Bybit key)
    /// share one algo host and, in NX, one socket, each joining with its own
    /// `instanceId`. The second label's join is not a re-init of the first: "label1"
    /// still holds through socket 7 and must stay remembered while it does.
    #[test]
    fn review_a_an_alias_joining_on_the_same_socket_keeps_the_other_alias_held() {
        let start = Instant::now()
            .checked_sub(Duration::from_secs(45 * 60))
            .expect("uptime");
        let at = |minutes: u64| start + Duration::from_secs(minutes * 60);
        let mut devices = Devices::default();
        devices.joined(&device("label1"), 7, Arc::default(), at(0));
        devices.joined(&device("label2"), 7, Arc::default(), at(0));
        for minute in 1..=40 {
            devices.held(&[7], at(minute));
        }
        let registrations: Vec<_> = devices.registrations().cloned().collect();
        assert!(
            registrations.contains(&device("label1")),
            "label1 held via 7 for 40 min yet is forgotten: {registrations:?}"
        );
    }

    /// A bare socket (no `instanceId`) that left can never be owed anything again,
    /// so its record must not take the sleeping phone's place.
    #[test]
    fn bare_socket_reconnects_never_push_out_the_sleeping_phone() {
        let start = Instant::now()
            .checked_sub(Duration::from_secs(10 * 60))
            .expect("uptime");
        let at = |minutes: u64| start + Duration::from_secs(minutes * 60);
        let mut devices = Devices::default();
        devices.joined(&device("phone"), 1, Arc::default(), at(0));
        devices.held(&[], at(1));
        for socket in 10..10 + KNOWN_DEVICES as u64 {
            devices.joined(&Device::Socket(socket), socket, Arc::default(), at(2));
            devices.held(&[socket], at(2));
        }
        let registrations: Vec<_> = devices.registrations().cloned().collect();
        assert_eq!(registrations, [device("phone")]);
    }

    #[test]
    fn bare_sockets_are_evicted_before_any_registration() {
        let start = Instant::now()
            .checked_sub(Duration::from_secs(60))
            .expect("uptime");
        let mut devices = Devices::default();
        devices.joined(&device("phone"), 1, Arc::default(), start);
        for socket in 2..KNOWN_DEVICES as u64 + 10 {
            let later = start + Duration::from_millis(socket);
            devices.joined(&Device::Socket(socket), socket, Arc::default(), later);
        }
        assert_eq!(devices.known.len(), KNOWN_DEVICES);
        assert_eq!(
            devices.registrations().cloned().collect::<Vec<_>>(),
            [device("phone")]
        );
    }

    #[test]
    fn a_gone_bare_socket_is_forgotten_at_once() {
        let now = Instant::now();
        let mut devices = Devices::default();
        devices.joined(&Device::Socket(5), 5, Arc::default(), now);
        devices.held(&[5], now);
        assert_eq!(devices.known.len(), 1, "kept while it holds");
        devices.held(&[], now);
        assert_eq!(devices.known.len(), 0, "forgotten once gone");
        assert_eq!(devices.bare_departed(), 1, "but when it left is kept");
        devices.held(&[], now + UNHEARD_TTL);
        assert_eq!(devices.bare_departed(), 0, "for the TTL");
    }

    /// a named device leaving is no bare departure.
    #[test]
    fn review_b_a_named_leave_is_not_a_bare_departure() {
        let now = Instant::now();
        let mut devices = Devices::default();
        devices.joined(&device("tab"), 5, Arc::default(), now);
        devices.held(&[5], now);
        devices.held(&[], now);
        assert_eq!(devices.bare_departed(), 0);
    }

    /// a flapping bare client's departures stay bounded.
    #[test]
    fn review_b_bare_departures_stay_bounded() {
        let now = Instant::now();
        let mut devices = Devices::default();
        for socket in 0..10_000 {
            devices.joined(&Device::Socket(socket), socket, Arc::default(), now);
            devices.held(&[socket], now);
            devices.held(&[], now);
        }
        assert_eq!(devices.bare_departed(), KNOWN_DEVICES);
        assert!(devices.known.is_empty());
    }

    /// 64 bare sockets hold, and a 65th joining evicts the
    /// oldest one's record while it still holds. That socket leaving later is
    /// still a bare departure: it only returns as a new bare socket.
    #[test]
    fn review_b_a_bare_socket_evicted_while_holding_still_departs() {
        let now = Instant::now();
        let mut devices = Devices::default();
        let live: Vec<u64> = (1..=KNOWN_DEVICES as u64 + 1).collect();
        for (at, socket) in live.iter().enumerate() {
            let at = now + Duration::from_millis(at as u64);
            devices.joined(&Device::Socket(*socket), *socket, Arc::default(), at);
        }
        let later = now + Duration::from_secs(1);
        devices.held(&live[1..], later);
        assert_eq!(devices.bare_departed(), 1, "socket 1 left");
    }

    /// 65 bare sockets hold, so socket 1's record is evicted while it holds.
    /// It keeps holding for 40 min, then leaves: an end a minute later must still
    /// be held for it, not timed from its eviction 40 min earlier.
    #[test]
    fn review_b_a_bare_socket_evicted_while_holding_departs_when_it_leaves() {
        let start = Instant::now()
            .checked_sub(Duration::from_secs(45 * 60))
            .expect("uptime");
        let at = |minutes: u64| start + Duration::from_secs(minutes * 60);
        let mut devices = Devices::default();
        let live: Vec<u64> = (1..=KNOWN_DEVICES as u64 + 1).collect();
        for socket in &live {
            devices.joined(&Device::Socket(*socket), *socket, Arc::default(), at(0));
        }
        for minute in 1..=40 {
            devices.held(&live, at(minute));
        }
        devices.held(&live[1..], at(41));
        assert!(
            devices.bare_departed() > 0 || devices.overflowed(at(42)),
            "socket 1 left at 41 min; an end at 42 min reaches no one owed to it"
        );
    }

    /// 65 registrations hold, so the phone's record is evicted while it holds.
    /// It keeps holding for 40 min, then sleeps: an end a minute later must still
    /// be owed to it, or held, not timed from its eviction 40 min earlier.
    #[test]
    fn review_b_a_registration_evicted_while_holding_is_owed_when_it_leaves() {
        let start = Instant::now()
            .checked_sub(Duration::from_secs(45 * 60))
            .expect("uptime");
        let at = |minutes: u64| start + Duration::from_secs(minutes * 60);
        let mut devices = Devices::default();
        let live: Vec<u64> = (1..=KNOWN_DEVICES as u64 + 1).collect();
        devices.joined(&device("phone"), 1, Arc::default(), at(0));
        for socket in &live[1..] {
            let name = format!("tab-{socket}");
            devices.joined(&device(&name), *socket, Arc::default(), at(0));
        }
        for minute in 1..=40 {
            devices.held(&live, at(minute));
        }
        devices.held(&live[1..], at(41));
        assert!(
            devices
                .registrations()
                .any(|known| *known == device("phone"))
                || devices.overflowed(at(42)),
            "the phone slept at 41 min; an end at 42 min is owed to no one for it"
        );
    }

    /// A bare socket evicted at the cap while it holds, connected past the TTL,
    /// then gone: an end after it left must still be held for it.
    #[test]
    fn review_a_a_bare_socket_evicted_long_before_it_leaves_is_still_a_departure() {
        let now = Instant::now();
        let mut devices = Devices::default();
        devices.joined(&Device::Socket(0), 0, Arc::default(), now);
        let mut live = vec![0];
        for socket in 1..=KNOWN_DEVICES as u64 {
            devices.joined(
                &device(&format!("tab{socket}")),
                socket,
                Arc::default(),
                now,
            );
            live.push(socket);
        }
        devices.held(&live, now);
        assert!(
            devices
                .known
                .iter()
                .all(|known| known.device != Device::Socket(0))
        );
        let mut at = now;
        for _ in 0..31 {
            at += Duration::from_secs(60);
            devices.held(&live, at);
        }
        live.retain(|socket| *socket != 0);
        at += Duration::from_secs(60);
        devices.held(&live, at);
        let end = at + Duration::from_secs(1);
        assert!(devices.bare_departed() > 0 || devices.overflowed(end));
    }

    /// A holder whose join has not been read yet is in no record, but no cap
    /// dropped it: it must not hold every end for 30 min after the account starts.
    #[test]
    fn a_holder_not_yet_joined_is_no_overflow() {
        let now = Instant::now();
        let mut devices = Devices::default();
        devices.held(&[5], now);
        assert!(!devices.overflowed(now));
    }

    /// The same for a registration evicted while it holds: once it leaves it is in
    /// no record, so `registrations()` cannot owe it the end.
    #[test]
    fn a_registration_evicted_long_before_it_leaves_still_holds_a_later_end() {
        let now = Instant::now();
        let mut devices = Devices::default();
        devices.joined(&device("phone"), 0, Arc::default(), now);
        let mut live = vec![0];
        for socket in 1..=KNOWN_DEVICES as u64 {
            let joined = now + Duration::from_millis(socket);
            devices.joined(
                &device(&format!("tab{socket}")),
                socket,
                Arc::default(),
                joined,
            );
            live.push(socket);
        }
        assert!(
            devices
                .known
                .iter()
                .all(|known| known.device != device("phone"))
        );
        let mut at = now + Duration::from_secs(1);
        for _ in 0..31 {
            at += Duration::from_secs(60);
            devices.held(&live, at);
        }
        live.retain(|socket| *socket != 0);
        at += Duration::from_secs(60);
        devices.held(&live, at);
        let end = at + Duration::from_secs(1);
        assert!(
            devices.overflowed(end)
                || devices
                    .registrations()
                    .any(|known| *known == device("phone"))
        );
    }

    /// a registration remembers only its latest
    /// `DEVICE_SOCKETS` sockets, so a fifth live socket pops the first from its
    /// record with no cap eviction. That socket holds on alone past the TTL and
    /// leaves unseen: an end a minute later is owed to no one for the phone.
    #[test]
    fn review_b_a_socket_popped_from_its_devices_record_still_holds_a_later_end() {
        let start = Instant::now()
            .checked_sub(Duration::from_secs(50 * 60))
            .expect("uptime");
        let at = |minutes: u64| start + Duration::from_secs(minutes * 60);
        let mut devices = Devices::default();
        let sockets: Vec<u64> = (1..=DEVICE_SOCKETS as u64 + 1).collect();
        for socket in &sockets {
            devices.joined(&device("phone"), *socket, Arc::default(), at(0));
        }
        devices.held(&sockets, at(0));
        for minute in 1..=40 {
            devices.held(&[1], at(minute));
        }
        devices.held(&[], at(41));
        assert!(
            devices
                .registrations()
                .any(|known| *known == device("phone"))
                || devices.overflowed(at(42)),
            "socket 1 held the phone's account to 40 min; an end at 42 min is owed to no one for it"
        );
    }

    /// the phone's record, holding three live
    /// sockets, is evicted. Two leave at 41 min, the last at 42: an end at 43 is held.
    #[test]
    fn review_b_an_evicted_record_with_several_sockets_holds_until_its_last_leaves() {
        let start = Instant::now()
            .checked_sub(Duration::from_secs(50 * 60))
            .expect("uptime");
        let at = |minutes: u64| start + Duration::from_secs(minutes * 60);
        let mut devices = Devices::default();
        for socket in 1..=3 {
            devices.joined(&device("phone"), socket, Arc::default(), at(0));
        }
        let mut live: Vec<u64> = vec![1, 2, 3];
        for socket in 10..10 + KNOWN_DEVICES as u64 {
            devices.joined(
                &device(&format!("tab-{socket}")),
                socket,
                Arc::default(),
                at(0),
            );
            live.push(socket);
        }
        assert!(
            devices
                .known
                .iter()
                .all(|known| known.device != device("phone"))
        );
        for minute in 1..=40 {
            devices.held(&live, at(minute));
        }
        live.retain(|socket| *socket != 1 && *socket != 2);
        devices.held(&live, at(41));
        live.retain(|socket| *socket != 3);
        devices.held(&live, at(42));
        assert!(devices.overflowed(at(43)), "socket 3 left at 42 min");
    }

    /// an evicted bare socket that
    /// re-inits gets its record back; leaving after that is an ordinary departure.
    #[test]
    fn review_b_an_evicted_bare_socket_rejoins_then_leaves() {
        let start = Instant::now()
            .checked_sub(Duration::from_secs(50 * 60))
            .expect("uptime");
        let at = |minutes: u64| start + Duration::from_secs(minutes * 60);
        let mut devices = Devices::default();
        let live: Vec<u64> = (1..=KNOWN_DEVICES as u64 + 1).collect();
        for socket in &live {
            devices.joined(&Device::Socket(*socket), *socket, Arc::default(), at(0));
        }
        for minute in 1..=40 {
            devices.held(&live, at(minute));
        }
        devices.joined(&Device::Socket(1), 1, Arc::default(), at(40));
        devices.held(&live, at(40));
        assert!(
            !devices.unrecorded.contains(&1),
            "its rejoin records it again"
        );
        devices.held(&live[1..], at(41));
        assert!(devices.bare_departed() > 0, "socket 1 left at 41 min");
    }

    /// the same for the phone.
    #[test]
    fn review_b_an_evicted_phone_rejoins_then_sleeps() {
        let start = Instant::now()
            .checked_sub(Duration::from_secs(50 * 60))
            .expect("uptime");
        let at = |minutes: u64| start + Duration::from_secs(minutes * 60);
        let mut devices = Devices::default();
        devices.joined(&device("phone"), 1, Arc::default(), at(0));
        let mut live = vec![1];
        for socket in 2..=KNOWN_DEVICES as u64 + 1 {
            devices.joined(
                &device(&format!("tab-{socket}")),
                socket,
                Arc::default(),
                at(0),
            );
            live.push(socket);
        }
        for minute in 1..=40 {
            devices.held(&live, at(minute));
        }
        devices.joined(&device("phone"), 1, Arc::default(), at(40));
        devices.held(&live, at(40));
        devices.held(&live[1..], at(41));
        assert!(
            devices
                .registrations()
                .any(|known| *known == device("phone"))
                || devices.overflowed(at(42))
        );
    }

    /// 64 + 257 bare sockets hold, so socket
    /// 1's place in `unrecorded` is popped. The other unrecorded ones leave at 20
    /// min; socket 1 holds to 40 min and leaves: an end at 42 min is held.
    #[test]
    fn review_b_a_socket_popped_past_the_unrecorded_cap_still_holds_a_later_end() {
        let start = Instant::now()
            .checked_sub(Duration::from_secs(80 * 60))
            .expect("uptime");
        let at = |minutes: u64| start + Duration::from_secs(minutes * 60);
        let mut devices = Devices::default();
        let total = KNOWN_DEVICES + UNRECORDED_SOCKETS + 1;
        let mut live: Vec<u64> = (1..=total as u64).collect();
        for socket in &live {
            devices.joined(&Device::Socket(*socket), *socket, Arc::default(), at(0));
        }
        assert!(devices.unrecorded_overflow);
        assert!(!devices.unrecorded.contains(&1), "socket 1 was popped");
        for minute in 1..=19 {
            devices.held(&live, at(minute));
        }
        let recorded: Vec<u64> = live[total - KNOWN_DEVICES..].to_vec();
        live = [vec![1], recorded.clone()].concat();
        devices.held(&live, at(20));
        assert!(devices.unrecorded.is_empty());
        for minute in 21..=40 {
            devices.held(&live, at(minute));
        }
        devices.held(&recorded, at(41));
        assert!(devices.overflowed(at(42)), "socket 1 left at 41 min");
        assert!(
            !devices.unrecorded_overflow,
            "nothing unrecorded holds any more"
        );
        assert!(
            !devices.overflowed(at(72)),
            "held only to 30 min after it was seen"
        );
    }

    /// once the evicted socket has
    /// left, the hold ends 30 min after it was last seen, not later.
    #[test]
    fn review_b_the_hold_ends_thirty_minutes_after_the_evicted_socket_left() {
        let start = Instant::now()
            .checked_sub(Duration::from_secs(90 * 60))
            .expect("uptime");
        let at = |minutes: u64| start + Duration::from_secs(minutes * 60);
        let mut devices = Devices::default();
        let live: Vec<u64> = (1..=KNOWN_DEVICES as u64 + 1).collect();
        for socket in &live {
            devices.joined(&Device::Socket(*socket), *socket, Arc::default(), at(0));
        }
        for minute in 1..=40 {
            devices.held(&live, at(minute));
        }
        for minute in 41..=80 {
            devices.held(&live[1..], at(minute));
        }
        assert!(devices.unrecorded.is_empty());
        assert!(!devices.overflowed(at(80)), "last seen at 40 min");
    }

    #[test]
    fn review_a_c_a_live_socket_popped_from_its_registration_still_holds_a_later_end() {
        let now = Instant::now();
        let mut devices = Devices::default();
        for socket in 0..=DEVICE_SOCKETS as u64 {
            devices.joined(&device("phone"), socket, Arc::default(), now);
        }
        let mut at = now;
        for _ in 0..31 {
            at += Duration::from_secs(60);
            devices.held(&[0], at);
        }
        at += Duration::from_secs(60);
        devices.held(&[], at);
        let end = at + Duration::from_secs(1);
        assert!(
            devices.overflowed(end)
                || devices
                    .registrations()
                    .any(|known| *known == device("phone")),
            "socket 0 left a minute before the end; nobody holds it for the phone"
        );
    }

    #[test]
    fn review_a_c_an_evicted_socket_past_the_unrecorded_cap_still_holds_a_later_end() {
        let now = Instant::now();
        let mut devices = Devices::default();
        let mut live = Vec::new();
        let mut socket = 0;
        for registration in 0..(KNOWN_DEVICES + UNRECORDED_SOCKETS / DEVICE_SOCKETS + 1) {
            let joined = now + Duration::from_millis(registration as u64);
            for _ in 0..DEVICE_SOCKETS {
                devices.joined(
                    &device(&format!("reg{registration}")),
                    socket,
                    Arc::default(),
                    joined,
                );
                live.push(socket);
                socket += 1;
            }
            devices.held(&live, joined);
        }
        assert!(devices.unrecorded.len() == UNRECORDED_SOCKETS && !devices.unrecorded.contains(&0));
        // Every other evicted socket goes: only the fallback still sees socket 0.
        live.retain(|socket| {
            *socket == 0
                || devices
                    .known
                    .iter()
                    .any(|known| known.sockets.iter().any(|(held, _)| held == socket))
        });
        let mut at = now + Duration::from_secs(1);
        for _ in 0..31 {
            at += Duration::from_secs(60);
            devices.held(&live, at);
        }
        live.retain(|socket| *socket != 0);
        at += Duration::from_secs(60);
        devices.held(&live, at);
        assert!(devices.overflowed(at + Duration::from_secs(1)));
    }

    /// Each NX reload is a new registration: 64 of them proving an end must not
    /// push out the phone's earlier proof and replay it the end again.
    #[test]
    fn a_proved_phone_stays_heard_past_sixty_four_later_proofs() {
        let mut kept = kept_for(Duration::ZERO);
        kept.sent(device("phone"), sent_on(1));
        kept.settle(|sent| sent.socket == 1);
        for reload in 0..KNOWN_DEVICES {
            kept.sent(device(&format!("tab-{reload}")), sent_on(100));
        }
        kept.settle(|sent| sent.socket == 100);
        assert!(!kept.owed_on(&device("phone"), 2));
    }

    /// A crash-looping client minting a new `instanceId`
    /// per socket, never answering a Ping, must not grow each kept outcome's debts
    /// without bound for 30 min (32 per account, 4096 per box).
    #[test]
    fn unproved_devices_owed_an_outcome_stay_bounded() {
        let mut kept = kept_for(Duration::ZERO);
        for reload in 0..10_000u64 {
            kept.sent(device(&format!("worker-{reload}")), sent_on(reload));
        }
        assert!(kept.owed.len() <= HEARD_DEVICES, "{}", kept.owed.len());
    }

    /// Past the cap no debt is dropped: an eviction holds the entry to its expiry,
    /// and the phone that was never sent it keeps its own name.
    #[test]
    fn overflowing_debts_wait_as_a_count_and_keep_the_sleeping_phone() {
        let mut kept = Unheard {
            unheld_waiting: 0,
            owed: vec![owed("phone", Vec::new())],
            ..kept_for(Duration::ZERO)
        };
        for reload in 0..OWED_DEVICES as u64 + 9 {
            kept.sent(device(&format!("worker-{reload}")), sent_on(reload));
        }
        assert_eq!(kept.owed.len(), OWED_DEVICES);
        assert!(kept.evicted, "an evicted debt holds the entry");
        assert!(kept.owed.iter().any(|owed| owed.device == device("phone")));
        assert!(
            still_owed(&mut kept, |_| true),
            "every named proof leaves it kept"
        );
    }

    /// The phone was sent the end live and slept before its Pong. 256 reloads
    /// evict its name; they prove, then one fresh tab takes the anonymous debt and
    /// proves it. The phone, never proved, must still be replayed it on waking.
    #[test]
    fn an_evicted_phones_debt_is_not_settled_by_another_devices_proof() {
        let mut kept = Unheard {
            unheld_waiting: 0,
            owed: vec![owed("phone", vec![sent_on(0)])],
            ..kept_for(Duration::ZERO)
        };
        for reload in 1..=OWED_DEVICES as u64 {
            kept.sent(device(&format!("worker-{reload}")), sent_on(reload));
        }
        assert!(!kept.owed.iter().any(|owed| owed.device == device("phone")));
        let reloads_proved = |sent: &Sent| (1..=OWED_DEVICES as u64).contains(&sent.socket);
        assert!(still_owed(&mut kept, reloads_proved));
        kept.sent(device("fresh-tab"), sent_on(1000));
        assert!(
            still_owed(&mut kept, |sent: &Sent| sent.socket >= 1),
            "only the fresh tab proved it; the phone never did"
        );
        assert!(kept.owed_on(&device("phone"), 2000));
    }

    /// an eviction holds the entry only to its expiry.
    #[test]
    fn review_b_an_evicted_entry_does_not_outlive_the_ttl() {
        let mut fresh = Unheard {
            unheld_waiting: 0,
            evicted: true,
            ..kept_for(UNHEARD_TTL - Duration::from_secs(1))
        };
        assert!(still_owed(&mut fresh, |_| true));
        for age in [UNHEARD_TTL, UNHEARD_TTL + Duration::from_secs(1)] {
            let mut expired = Unheard {
                unheld_waiting: 0,
                bare_held: true,
                evicted: true,
                owed: vec![owed("phone", Vec::new())],
                ..kept_for(age)
            };
            assert!(!still_owed(&mut expired, UNPROVED), "{age:?}");
        }
        let budget = budget(usize::MAX);
        let mut account = VecDeque::from([Unheard {
            evicted: true,
            ..kept_in(budget, UNHEARD_TTL, "expired")
        }]);
        account.retain_mut(|kept| still_owed(kept, UNPROVED));
        assert!(account.is_empty());
        assert_eq!(budget.kept(), 0);
    }

    /// a reload storm evicting on every kept outcome stays
    /// within the per-account cap and each entry's device caps.
    #[test]
    fn review_b_a_reload_storm_keeps_evicted_entries_bounded() {
        let budget = budget(UNHEARD_TOTAL);
        let mut unheard = VecDeque::new();
        for outcome in 0..UNHEARD_PER_ACCOUNT * 2 {
            keep(
                &mut unheard,
                kept_in(budget, Duration::ZERO, &outcome.to_string()),
            );
        }
        for reload in 1..(OWED_DEVICES + HEARD_DEVICES) as u64 * 2 {
            for kept in unheard.iter_mut() {
                kept.sent(device(&format!("worker-{reload}")), sent_on(reload));
            }
            unheard.retain_mut(|kept| still_owed(kept, |sent| sent.socket % 2 == 0));
        }
        assert_eq!(unheard.len(), UNHEARD_PER_ACCOUNT);
        assert_eq!(budget.kept(), UNHEARD_PER_ACCOUNT);
        for kept in &unheard {
            assert!(kept.evicted);
            assert!(kept.owed.len() <= OWED_DEVICES);
            assert!(kept.heard.len() <= HEARD_DEVICES);
            assert!(
                kept.owed
                    .iter()
                    .all(|owed| owed.sent.len() <= DEVICE_SOCKETS)
            );
        }
    }

    #[test]
    fn a_device_keeps_only_its_latest_sends_and_proofs_stay_bounded() {
        let mut kept = kept_for(Duration::ZERO);
        for socket in 0..10 {
            kept.sent(device("phone"), sent_on(socket));
        }
        assert_eq!(kept.owed[0].sent.len(), DEVICE_SOCKETS);
        assert_eq!(kept.owed[0].sent[0].socket, 10 - DEVICE_SOCKETS as u64);
        for name in 0..HEARD_DEVICES + 10 {
            kept.sent(device(&name.to_string()), sent_on(100));
        }
        kept.settle(|sent| sent.socket == 100);
        assert_eq!(kept.heard.len(), HEARD_DEVICES);
    }

    #[test]
    fn given_back_places_do_not_pile_up_behind_a_long_kept_one() {
        let budget = budget(usize::MAX);
        let held = Counted::new(budget, Instant::now());
        for _ in 0..10_000 {
            drop(Counted::new(budget, Instant::now()));
        }
        assert!(budget.state.lock().unwrap().by_age.len() < 200);
        assert_eq!(budget.kept(), 1);
        drop(held);
    }

    /// An idle account's expired outcomes must not hold the box's places.
    #[test]
    fn any_insert_gives_back_the_places_of_expired_outcomes_on_the_box() {
        let budget = budget(1);
        let mut idle = VecDeque::from([kept_in(budget, UNHEARD_TTL, "expired")]);
        assert_eq!(budget.kept(), 1);
        let mut busy = VecDeque::new();
        keep(&mut busy, kept_in(budget, Duration::ZERO, "b1"));
        assert_eq!(budget.kept(), 1, "the expired one's place went back");
        keep(&mut busy, kept_in(budget, Duration::ZERO, "b2"));
        assert_eq!(busy.len(), 1, "at the cap");
        idle.clear();
        assert_eq!(budget.kept(), 1, "a place is given back once");
    }

    #[test]
    fn a_chase_end_replayed_to_a_page_that_was_away_says_so() {
        let end = r#"{"id":"c1","symbol":"BTCUSDT","size":0.001,"filled":0.001,"stopReason":"Completed"}"#;
        let replay: Value = serde_json::from_str(&replayed("chaser:complete", end)).unwrap();
        assert_eq!(replay["replayed"], true);
        assert_eq!(replay["filled"], 0.001);
        let twap: Value = serde_json::from_str(&replayed(
            "twap:complete",
            r#"{"id":"t1","end":"completed"}"#,
        ))
        .unwrap();
        assert_eq!(twap["replayed"], true);
        assert_eq!(
            replayed("warning", "\"Chaser stopped: x\""),
            "\"Chaser stopped: x\""
        );
    }

    #[test]
    fn a_chase_end_and_its_warnings_are_replayed_to_a_page_that_was_away() {
        assert!(owed_on_rejoin("chaser:complete"));
        assert!(owed_on_rejoin("twap:complete"));
        assert!(owed_on_rejoin("warning"));
        assert!(!owed_on_rejoin("log"));
        assert!(!owed_on_rejoin("twap:stateUpdate"));
    }

    #[test]
    fn a_failed_command_keeps_its_kind_for_the_chaser() {
        let notice = json!({"type":"done","command":7,"error":"HTTP transport request failed",
            "detail":{"kind":"network","outcome":"unknown"}});
        let error = completion(&notice).unwrap_err();
        assert_eq!(error.kind, Some(ErrorKind::Network));
        assert_eq!(error.outcome, Some(Outcome::Unknown));
        for kind in [
            ErrorKind::Rejected,
            ErrorKind::InvalidInput,
            ErrorKind::InsufficientBalance,
            ErrorKind::AuthInvalid,
            ErrorKind::AuthExpired,
            ErrorKind::AuthPermission,
            ErrorKind::RateLimited,
            ErrorKind::Network,
            ErrorKind::Timeout,
            ErrorKind::VenueUnavailable,
            ErrorKind::Unsupported,
            ErrorKind::Internal,
        ] {
            assert_eq!(error_kind(kind.as_str()), Some(kind));
        }
    }

    #[test]
    fn a_refused_stop_edit_keeps_whether_the_old_stop_was_put_back() {
        for (sent, kept) in [
            (json!("restored"), Some(Protection::Restored)),
            (json!("unprotected"), Some(Protection::Unprotected)),
            (Value::Null, None),
        ] {
            let notice = json!({"type":"done","command":7,"error":"refused",
                "detail":{"outcome":"rejected","protection":sent}});
            assert_eq!(completion(&notice).unwrap_err().protection, kept);
        }
    }

    #[test]
    fn phemex_trading_capacity_keeps_its_cause_for_hosted_algos() {
        let mut notice = json!({
            "type": "done", "command": 7, "error": "Phemex trading is busy",
            "detail": {
                "kind": "rateLimited", "outcome": "notSent", "causeCode": "PHEMEX_TRADING_CAPACITY"
            }
        });
        assert_eq!(
            completion(&notice).unwrap_err().cause_code,
            Some(ErrorCause::PhemexTradingCapacity)
        );
        notice["detail"]["outcome"] = json!("unknown");
        assert_eq!(completion(&notice).unwrap_err().cause_code, None);
    }

    #[test]
    fn an_abandoned_command_still_writes_its_audit_line_once() {
        thread_local! {
            static LINES: std::cell::RefCell<Vec<Value>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        let audit = || AuditLine {
            who: crate::audit::Who {
                user: "u".into(),
                account: "acct".into(),
                venue: "bybit".into(),
            },
            origin: "algo",
            fields: serde_json::Map::new(),
            write: |line| LINES.with(|lines| lines.borrow_mut().push(line.clone())),
        };
        drop(audit());
        audit().settled("ok".into());
        LINES.with(|lines| {
            let lines = lines.borrow();
            assert_eq!(lines.len(), 2);
            assert_eq!(lines[0]["result"]["outcome"], "unknown");
            assert_eq!(lines[1]["result"], "ok");
        });
    }

    #[test]
    fn the_chaser_waits_out_a_sign_before_calling_a_cancel_unanswered() {
        assert!(
            std::time::Duration::from_millis(safe_cex_chaser::ANSWER_BOUND_MS)
                > safe_cex_remote_signer::SIGN_TIMEOUT
        );
    }

    #[test]
    fn the_audit_reads_ok_only_when_every_cancel_settled() {
        assert_eq!(shutdown_result(false, false), Value::from("ok"));
        assert!(
            shutdown_result(true, false)["message"]
                .as_str()
                .unwrap()
                .contains("unsettled")
        );
        assert!(
            shutdown_result(false, true)["message"]
                .as_str()
                .unwrap()
                .contains("failed")
        );
    }

    /// What `exchangeAccountController` hands its listeners for an algo op.
    fn web_listener_args(frame: &str) -> (String, Vec<Value>) {
        let frame: Value = serde_json::from_str(frame).unwrap();
        let op = frame["d"]["op"].as_str().unwrap().to_owned();
        let data = frame["d"]["data"].clone();
        let args = match op.as_str() {
            // `emit(op, ...(Array.isArray(data) ? data : [data]))`
            "error" | "warning" | "log" | "exec-log" | "exec-result" => match data {
                Value::Array(items) => items,
                other => vec![other],
            },
            // `const [event] = Array.isArray(data) ? data : [data]`
            "chaser:complete" => match data {
                Value::Array(items) => items.into_iter().take(1).collect(),
                other => vec![other],
            },
            // Persisted only when `data` is a non-array object.
            "twap:stateUpdate" => match data {
                Value::Object(_) => vec![data],
                _ => vec![json!({})],
            },
            other => panic!("unexpected algo op {other}"),
        };
        (op, args)
    }

    fn emitted(op: &str, data: Value) -> Vec<Value> {
        let (seen, args) = web_listener_args(&algo_msg("acct", op, data.to_string()));
        assert_eq!(seen, op);
        args
    }

    #[test]
    fn algo_messages_carry_data_verbatim() {
        let frame: Value = serde_json::from_str(&algo_msg(
            "acct",
            "twap:stateUpdate",
            json!({"t": 1}).to_string(),
        ))
        .unwrap();
        assert_eq!(
            frame["d"],
            json!({"op": "twap:stateUpdate", "accountName": "acct", "data": {"t": 1}})
        );
    }

    #[test]
    fn every_algo_op_reaches_web_listeners_in_the_worker_shape() {
        // TWAP: the state object clients persist, and errors as one message.
        let state =
            json!({"twap-1": {"options": {"accountName": "acct"}, "state": {"status": "running"}}});
        assert_eq!(emitted("twap:stateUpdate", state.clone()), [state]);
        assert_eq!(
            emitted("error", json!("TWAP BTCUSDT rejected: x")),
            [json!("TWAP BTCUSDT rejected: x")]
        );
        // Chaser: warning, error and log messages, and the completion event.
        for op in ["warning", "error", "log"] {
            assert_eq!(
                emitted(op, json!("[CHASERc1] m")),
                [json!("[CHASERc1] m")],
                "{op}"
            );
        }
        let complete = json!({"id": "c1", "symbol": "BTCUSDT", "filled": 1.0});
        assert_eq!(emitted("chaser:complete", complete.clone()), [complete]);
        // Exec: the result and log objects.
        let result = json!({"reqId": "r1", "handled": true, "success": true});
        assert_eq!(emitted("exec-result", result.clone()), [result]);
        let log = json!({"message": "m", "reqId": "r1"});
        assert_eq!(emitted("exec-log", log.clone()), [log]);
        // The server's own refusal of an algo op.
        assert_eq!(
            emitted("error", Value::String("unhandled op".into())),
            [json!("unhandled op")]
        );
    }

    #[test]
    fn balance_info_is_the_payload_with_the_lighter_tier_merged_in() {
        let wallet = serde_json::json!({"accountType": "UNIFIED", "coin": []});
        assert_eq!(balance_info(Some(&wallet), None), Some(wallet.clone()));
        let assets = serde_json::json!([{"asset": "USDT"}]);
        assert_eq!(balance_info(Some(&assets), None), Some(assets));
        assert_eq!(
            balance_info(None, Some(&Value::from("premium"))),
            Some(serde_json::json!({"lighterAccountLimits": {"user_tier_name": "premium"}}))
        );
        assert_eq!(
            balance_info(Some(&wallet), Some(&Value::from("plus"))).unwrap()["accountType"],
            "UNIFIED"
        );
        assert_eq!(balance_info(None, None), None);
    }
}
