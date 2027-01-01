//! One automation dispatch at a time per account, in arrival order (TEAL-656). The router stops
//! waiting for a dispatch after 60 s and sends the next, so the box keeps the order itself.
//! Only automation dispatches take a turn: hand-placed orders and running algos never wait here.
use crate::accounts::now_ms;
use crate::automation::{Dispatch, Reason, deadline_ms, live};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::{OwnedMutexGuard, watch};

/// The longest an account's turn is held. Each venue request ends by its own limit (20 s, a
/// signature 5 s); this bounds an order that chains several, or one that never answers.
pub const TURN_MAX: Duration = Duration::from_secs(120);
/// Dispatches waiting for one account's turn; the router normally has none waiting.
pub const WAITING_MAX: usize = 8;
/// How long an answer is kept for a repeat after its dispatch ended: the router's own wait.
const ANSWER_KEPT_MS: u64 = 60_000;
/// Intents remembered per account: more than `RATE` admits while an answer is kept, so only
/// refusals past the rate can fill it. The oldest finished one then makes room.
const SEEN_MAX: usize = 8192;
/// Each owner's own dispatches: the router's 300 triggers a minute with 16 actions each, as
/// `(burst, per second)`. The burst fits every action that waits for one account at a bar close.
const RATE: (f64, f64) = (320., 80.);
/// Owners whose rate is tracked at once.
const OWNERS_MAX: usize = 65_536;

pub type Answer = (u16, Value);
type Key = (String, String);

struct Seen {
    fingerprint: String,
    answer: watch::Receiver<Option<Answer>>,
    deadline_ms: u64,
    ended_ms: Option<u64>,
}

#[derive(Default)]
struct Lane {
    turn: Arc<tokio::sync::Mutex<()>>,
    waiting: usize,
    seen: HashMap<String, Seen>,
}

/// Every account's lane, by owner and account digest, so a rebuilt account keeps its turn.
pub struct Lanes {
    lanes: Mutex<HashMap<Key, Lane>>,
    rate: crate::access::Limiter<String>,
}

impl Default for Lanes {
    fn default() -> Self {
        Self {
            lanes: Mutex::default(),
            rate: crate::access::Limiter::keyed(RATE.0, RATE.1),
        }
    }
}

pub enum Entry {
    /// First sight of this intent: it waits for its turn with the ticket.
    Mine(Ticket),
    /// The same dispatch again: its first copy's answer, never a second run.
    Repeat(Repeat),
    /// The intent already belongs to another action. Nothing here says what became of it.
    Conflict,
    /// Not seen before and already past its life.
    Expired,
}

impl Lanes {
    fn lock(&self) -> MutexGuard<'_, HashMap<Key, Lane>> {
        self.lanes.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Repeats are matched before expiry: one arriving late must hear what its first copy did,
    /// not that it was never sent.
    pub fn enter(self: &Arc<Self>, dispatch: &Dispatch, now: u64) -> Entry {
        let key = (dispatch.owner.clone(), dispatch.account_digest.clone());
        let mut lanes = self.lock();
        lanes.retain(|_, lane| {
            lane.seen.retain(|_, seen| {
                seen.ended_ms.is_none_or(|ended| {
                    now < seen.deadline_ms.max(ended.saturating_add(ANSWER_KEPT_MS))
                })
            });
            lane.waiting > 0 || !lane.seen.is_empty() || Arc::strong_count(&lane.turn) > 1
        });
        if let Some(seen) = lanes
            .get(&key)
            .and_then(|lane| lane.seen.get(&dispatch.intent_id))
        {
            return if seen.fingerprint == dispatch.fingerprint {
                Entry::Repeat(Repeat(seen.answer.clone()))
            } else {
                Entry::Conflict
            };
        }
        if live(dispatch, now).is_err() {
            return Entry::Expired;
        }
        let lane = lanes.entry(key.clone()).or_default();
        let (answer, heard) = watch::channel(None);
        let admitted =
            self.rate.take(dispatch.owner.clone(), OWNERS_MAX) && lane.waiting < WAITING_MAX;
        lane.waiting += usize::from(admitted);
        let intent = dispatch.intent_id.clone();
        if lane.seen.len() >= SEEN_MAX {
            let oldest = lane
                .seen
                .iter()
                .filter_map(|(intent, seen)| Some((seen.ended_ms?, intent)))
                .min()
                .map(|(_, intent)| intent.clone());
            if let Some(oldest) = oldest {
                lane.seen.remove(&oldest);
            }
        }
        // A refusal is remembered too: the router settles it, so a repeat must not run.
        lane.seen.insert(
            intent.clone(),
            Seen {
                fingerprint: dispatch.fingerprint.clone(),
                answer: heard,
                deadline_ms: deadline_ms(dispatch),
                ended_ms: None,
            },
        );
        Entry::Mine(Ticket {
            turn: lane.turn.clone(),
            deadline_ms: deadline_ms(dispatch),
            waiting: admitted.then(|| Waiting {
                lanes: self.clone(),
                key: key.clone(),
            }),
            answer: Answering {
                lanes: self.clone(),
                key,
                intent,
                answer,
            },
        })
    }
}

/// One waiting place, given back when the turn comes or the wait ends.
struct Waiting {
    lanes: Arc<Lanes>,
    key: Key,
}

impl Drop for Waiting {
    fn drop(&mut self) {
        if let Some(lane) = self.lanes.lock().get_mut(&self.key) {
            lane.waiting -= 1;
        }
    }
}

/// The dispatch's own answer. Dropped without one, its repeats hear that nothing is proven.
pub struct Answering {
    lanes: Arc<Lanes>,
    key: Key,
    intent: String,
    answer: watch::Sender<Option<Answer>>,
}

impl Answering {
    pub fn answered(self, answer: Answer) -> Answer {
        self.answer.send_replace(Some(answer.clone()));
        answer
    }
}

impl Drop for Answering {
    fn drop(&mut self) {
        if let Some(seen) = self
            .lanes
            .lock()
            .get_mut(&self.key)
            .and_then(|lane| lane.seen.get_mut(&self.intent))
        {
            seen.ended_ms = Some(now_ms());
        }
    }
}

pub struct Ticket {
    turn: Arc<tokio::sync::Mutex<()>>,
    deadline_ms: u64,
    waiting: Option<Waiting>,
    answer: Answering,
}

impl Ticket {
    /// Waits for the account's turn, never past the dispatch's own life. An `Err` sent nothing.
    pub async fn turn(self) -> (Answering, Result<Arc<Turn>, Reason>) {
        let Self {
            turn,
            deadline_ms,
            waiting,
            answer,
        } = self;
        let Some(_waiting) = waiting else {
            return (answer, Err(Reason::Busy));
        };
        let left = Duration::from_millis(deadline_ms.saturating_sub(now_ms()));
        let held = tokio::time::timeout(left, turn.lock_owned()).await;
        let turn = match held {
            Ok(held) if now_ms() < deadline_ms => Ok(Turn::new(held)),
            _ => Err(Reason::Expired),
        };
        (answer, turn)
    }
}

pub struct Repeat(watch::Receiver<Option<Answer>>);

impl Repeat {
    /// The first copy's answer, or `None` when it ended without one.
    pub async fn answer(mut self) -> Option<Answer> {
        let answer = self.0.wait_for(Option::is_some).await.ok()?;
        answer.clone()
    }
}

/// An account's turn, shared by the route and the algo host's work: it ends when both let go,
/// however they end, or at `TURN_MAX`.
pub struct Turn {
    held: Arc<Mutex<Option<OwnedMutexGuard<()>>>>,
    ends: tokio::time::Instant,
    limit: tokio::task::AbortHandle,
}

impl Turn {
    fn new(held: OwnedMutexGuard<()>) -> Arc<Self> {
        let held = Arc::new(Mutex::new(Some(held)));
        let ends = tokio::time::Instant::now() + TURN_MAX;
        let late = held.clone();
        let limit = tokio::spawn(async move {
            tokio::time::sleep_until(ends).await;
            late.lock().unwrap_or_else(PoisonError::into_inner).take();
        })
        .abort_handle();
        Arc::new(Self { held, ends, limit })
    }

    /// A turn of no account's lane.
    #[cfg(test)]
    pub(crate) fn unshared() -> Arc<Self> {
        let lane = Arc::new(tokio::sync::Mutex::new(()));
        Self::new(lane.try_lock_owned().unwrap())
    }

    /// When the turn ends whatever is still unanswered.
    pub fn ends(&self) -> tokio::time::Instant {
        self.ends
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        self.limit.abort();
        self.held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
    }
}

#[cfg(test)]
#[path = "automation_lanes_tests.rs"]
mod tests;
