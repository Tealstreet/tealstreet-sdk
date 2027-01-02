//! An unattended DELEGATED account the server has no job for ends after ten minutes and its key is
//! erased (TEAL-1581). Two separate parts: which jobs an account has (`Registry::jobs`), and how
//! an unattended one is ended for a given reason (`Registry::end_retained`).
use super::retention::Ending;
use super::*;
use safe_cex_engine::model::OrderStatus;
use std::collections::BTreeSet;
use std::sync::Weak;
use tokio::time::Instant;

/// How long an account nobody is connected to must have had no job.
pub(super) const SLEEP_AFTER: Duration = Duration::from_secs(10 * 60);
pub(super) const LOOK_EVERY: Duration = Duration::from_secs(30);

/// Why the server keeps an account nobody is connected to. An open position or a resting order
/// alone is none: a stop rests at the exchange, and the server does nothing with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Job {
    /// A running, paused or pending chase, TWAP or grid.
    Algo,
    /// Auto SL is on, or a stop it placed still rests.
    AutoStop,
    /// An open entry whose filled part the server gives its stop (`attachedStopStartsWhenWhole`), or
    /// such a stop that outlived its entry.
    FilledPart,
    /// An order out or of unknown outcome, or a stop still owed.
    OpenWrite,
    /// The user has a webhook or an alert command.
    Automation,
    /// An order or position whose fills the user may be told of.
    FillNotice,
    /// Something above could not be read.
    Unread,
}

impl Job {
    pub const ALL: [Self; 7] = [
        Self::Algo,
        Self::AutoStop,
        Self::FilledPart,
        Self::OpenWrite,
        Self::Automation,
        Self::FillNotice,
        Self::Unread,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Algo => "algo",
            Self::AutoStop => "autoStop",
            Self::FilledPart => "filledPart",
            Self::OpenWrite => "openWrite",
            Self::Automation => "automation",
            Self::FillNotice => "fillNotice",
            Self::Unread => "unread",
        }
    }
}

pub type Jobs = BTreeSet<Job>;

/// The jobs the account's own lists show; `None` while one is not loaded or out of date. `covers`:
/// the server gives filled parts their stop on this venue.
fn jobs_in(store: &safe_cex_engine::Store, covers: bool) -> Option<Jobs> {
    let loaded = store.loaded();
    if !(loaded.orders && loaded.positions) || loaded.orders_stale || loaded.positions_stale {
        return None;
    }
    let working = |status| matches!(status, OrderStatus::Open | OrderStatus::Updating);
    let exposed = store.orders().iter().any(|order| working(order.status))
        || (store.positions().iter())
            .any(|position| position.contracts != 0.0 || position.notional != 0.0);
    let mut jobs = Jobs::new();
    jobs.extend(exposed.then_some(Job::FillNotice));
    jobs.extend((covers && safe_cex_engine::may_need_cover(store)).then_some(Job::FilledPart));
    Some(jobs)
}

/// Whether a user gets messages of their fills while no page is open, as the gateway says it. An
/// answer that is missing or has run out means yes.
#[derive(Default)]
pub struct FillNotices(Mutex<HashMap<String, (bool, Instant)>>);

impl FillNotices {
    pub fn heard(&self, user: &str, wanted: bool, lease: Duration) {
        let now = Instant::now();
        let mut users = self.0.lock().unwrap();
        users.retain(|_, (_, until)| *until > now);
        users.insert(user.to_owned(), (wanted, now + lease));
    }

    pub(crate) fn wanted(&self, user: &str) -> bool {
        let users = self.0.lock().unwrap();
        users
            .get(user)
            .is_none_or(|(wanted, until)| *wanted || *until <= Instant::now())
    }
}

impl Registry {
    /// Every job the server has for this account now.
    pub async fn jobs(&self, account: &Account) -> Jobs {
        let mut jobs = self.jobs_known_here(account);
        let covers = account
            .handle
            .capabilities()
            .attached_stop_starts_when_whole;
        let read = account.handle.read(move |store| jobs_in(store, covers));
        match read.await.flatten() {
            Some(listed) => jobs.extend(listed),
            None => {
                jobs.insert(Job::Unread);
            }
        }
        if !self.fill_notices.wanted(&account.user) {
            jobs.remove(&Job::FillNotice);
        }
        match account.handle.open_writes().await {
            Some(open) => {
                jobs.extend((open.in_flight || open.unknown).then_some(Job::OpenWrite));
                jobs.extend(open.filled_part.then_some(Job::FilledPart));
            }
            None => {
                jobs.insert(Job::Unread);
            }
        }
        jobs
    }

    /// The jobs that need no question to the account's engine, so they can be read under locks.
    fn jobs_known_here(&self, account: &Account) -> Jobs {
        let mut jobs = Jobs::new();
        let (algos, pending) = account.running.jobs();
        jobs.extend((!algos.is_empty() || pending > 0).then_some(Job::Algo));
        match account.running.auto_stop() {
            Some(on) => jobs.extend(on.then_some(Job::AutoStop)),
            // No client has said what the user's settings are.
            None => {
                jobs.insert(Job::Unread);
            }
        }
        let holds = self.resident_holds(&account.user, account.registry_name());
        // Taken by a round right now, it may be about to owe one. Never waited for: the caller may
        // hold the account locks.
        let (owed, placed) =
            (holds.try_lock()).map_or((true, false), |holds| (holds.owes(), holds.has_confirmed()));
        jobs.extend(placed.then_some(Job::AutoStop));
        jobs.extend((owed || account.running.has_sent_orders()).then_some(Job::OpenWrite));
        let automation = self.user_automations.present(&account.user);
        jobs.extend(automation.then_some(Job::Automation));
        jobs
    }

    /// Looks at the account until it has had no job for `SLEEP_AFTER`, then ends it. The retention
    /// clock that started it stops it when a client comes back.
    pub(super) async fn sleep_when_idle(registry: Weak<Self>, account: Weak<Account>, clock: u64) {
        let mut idle_since = Some(Instant::now());
        loop {
            // On time for the end of the ten minutes, and never without a pause once they are over.
            let idle = idle_since.map_or(Duration::ZERO, |since| since.elapsed());
            let left = SLEEP_AFTER.saturating_sub(idle);
            let pause = if left.is_zero() {
                LOOK_EVERY
            } else {
                left.min(LOOK_EVERY)
            };
            tokio::time::sleep(pause).await;
            let (Some(registry), Some(account)) = (registry.upgrade(), account.upgrade()) else {
                return;
            };
            let jobs = registry.jobs(&account).await;
            if !account.note_jobs(clock, &jobs) {
                return;
            }
            if !jobs.is_empty() {
                idle_since = None;
                continue;
            }
            let since = *idle_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= SLEEP_AFTER
                && registry.sleeping.on
                && registry.fall_asleep(&account, clock)
            {
                return;
            }
        }
    }

    /// Ends an account whose jobs were just read as none. Nothing may have started since: an
    /// automation's order is handed off under the user's own guard, and a client joins under the
    /// account locks, so each comes wholly before or after this. So does a write of the resident
    /// Auto SL: it is admitted under the holders' lock and holds the signer until it has settled.
    fn fall_asleep(&self, account: &Arc<Account>, clock: u64) -> bool {
        let Some(user) = account.running.user() else {
            return false;
        };
        // A drain ends the account its own way.
        let Ok(_admission) = user.admit() else {
            return false;
        };
        let asleep = self.end_retained(account, clock, |_| {
            let idle = self.jobs_known_here(account).is_empty() && !account.signing.busy();
            idle.then_some(Ending {
                disposal: Disposal::Asleep,
                reason: "nothing to do for 10 minutes",
                // Nothing of the user's ended, so nobody is told.
                told: None,
            })
        });
        if asleep {
            self.sleeping.slept.fetch_add(1, Ordering::Relaxed);
        }
        asleep
    }

    /// For `/health`: counts only.
    pub fn sleep_counts(&self) -> Value {
        let accounts: Vec<_> = self.accounts.lock().unwrap().values().cloned().collect();
        let (mut unattended, mut idle) = (0, 0);
        let mut awake = [0_usize; Job::ALL.len()];
        for account in accounts {
            let holders = account.holders.lock().unwrap();
            let Some(retention) = &holders.retention else {
                continue;
            };
            unattended += 1;
            let Some(jobs) = &retention.jobs else {
                continue;
            };
            idle += usize::from(jobs.is_empty());
            for (count, job) in awake.iter_mut().zip(Job::ALL) {
                *count += usize::from(jobs.contains(&job));
            }
        }
        let awake: Map<_, _> = (Job::ALL.iter())
            .zip(awake)
            .map(|(job, count)| (job.as_str().to_owned(), count.into()))
            .collect();
        json!({
            "on": self.sleeping.on,
            "slept": self.sleeping.slept.load(Ordering::Relaxed),
            "unattended": unattended,
            // An account can have several jobs, and is counted for each.
            "jobs": awake,
            "idle": idle,
        })
    }
}

impl Account {
    /// Keeps the last look for `/health`. False once that retention clock is over.
    fn note_jobs(&self, clock: u64, jobs: &Jobs) -> bool {
        let mut holders = self.holders.lock().unwrap();
        let retention = holders
            .retention
            .as_mut()
            .filter(|held| held.generation == clock);
        retention.is_some_and(|retention| {
            retention.jobs = Some(jobs.clone());
            true
        })
    }
}

/// Whether accounts fall asleep on this box, and how many have since it started.
#[derive(Default)]
pub struct Sleeping {
    pub(super) on: bool,
    pub(super) slept: AtomicU64,
}

impl Sleeping {
    pub fn new(on: bool) -> Self {
        Self {
            on,
            ..Self::default()
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
#[path = "sleep_tests.rs"]
mod tests;
