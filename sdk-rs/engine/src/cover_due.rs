//! Which partly filled entries are due the separate stop of `Command::CoverFilledPart` (TEAL-1292).
//! The one device or server that keeps the account's stops asks this and sends the commands; the
//! command itself reads the venue again and decides what, if anything, is placed.
use crate::model::{Order, OrderSide, OrderStatus, OrderType};
use crate::{CommandId, Outcome, Store, VenueError};

/// Fills arrive in bursts, and Auto SL places its own stop first.
const SETTLE_MS: f64 = 1_000.0;
/// After a definite failure, doubled for each one in a row.
const RETRY_MS: f64 = 5_000.0;
const RETRY_DOUBLINGS: u32 = 6;
/// Once the entry has ended, how long until each look whether its own stop took over from ours.
const ENDED_MS: [f64; 3] = [1_000.0, 5_000.0, 30_000.0];

/// How long after the entry has ended a separate stop of ours can still turn up.
const LATE_MS: f64 = 600_000.0;

#[derive(Default)]
pub(crate) struct CoverDue(Vec<Watched>);

struct Watched {
    entry: String,
    /// The fill last seen; NaN while a stop on the whole position covers it.
    filled: f64,
    due: Option<f64>,
    asked: Option<CommandId>,
    /// Failures in a row.
    failed: u32,
    /// How often it was asked for since the entry ended.
    ended: Option<usize>,
    ended_at: f64,
    symbol: String,
    side: OrderSide,
    /// Our separate stops that rest for it. One that is gone may have fired without closing its
    /// part, and one that turned up late may be extra, so the entry is looked at again.
    ours: Resting,
    /// Its position is closed, so ours have nothing left to close.
    flat: bool,
}
#[derive(Clone, Copy, Default)]
struct Resting {
    count: usize,
    size: f64,
}

/// Whether an entry rests whose filled part the host may have to cover: one with a stop attached,
/// filled in part or not yet.
#[cfg(not(target_arch = "wasm32"))]
pub fn may_need_cover(store: &Store) -> bool {
    store.orders().iter().any(|order| {
        order.kind == OrderType::Limit
            && !order.reduce_only
            && matches!(order.status, OrderStatus::Open | OrderStatus::Updating)
            && attached_stop(store, order).is_some()
    })
}

/// The entry's own attached stop: its price.
fn attached_stop(store: &Store, entry: &Order) -> Option<f64> {
    entry.stop_loss.filter(|price| *price > 0.0).or_else(|| {
        let leg = |row: &&Order| {
            row.parent_id.as_ref() == Some(&entry.id)
                && row.kind == OrderType::StopLoss
                && row.side != entry.side
        };
        store.orders().iter().find(leg).map(|leg| leg.price)
    })
}

/// A resting stop on the whole position, at least as near as `price`.
fn whole_stop(store: &Store, entry: &Order, price: f64) -> bool {
    store.orders().iter().any(|row| {
        row.symbol == entry.symbol
            && row.side != entry.side
            && row.kind == OrderType::StopLoss
            && row.status == OrderStatus::Open
            && row.parent_id.is_none()
            && (row.close == Some(true) || row.amount == 0.0)
            && match entry.side {
                OrderSide::Buy => row.price >= price,
                OrderSide::Sell => row.price <= price,
            }
    })
}

impl CoverDue {
    /// `{"due":[{"id","again"}],"next":ms|null}`: what to send now, and when to ask again if no
    /// order changes before. `again` marks a retry, whose failure the trader has already seen.
    pub(crate) fn answer(&mut self, store: &Store, now: f64) -> String {
        let loaded = store.loaded();
        // An out-of-date list proves neither a fill without a stop nor an entry's end.
        if !loaded.orders || loaded.orders_stale {
            return format!(r#"{{"due":[],"next":{}}}"#, now + SETTLE_MS);
        }
        self.look(store, now);
        let mut due = Vec::new();
        let mut next: Option<f64> = None;
        for watched in self.0.iter().filter(|watched| watched.asked.is_none()) {
            match watched.due {
                Some(at) if at <= now => {
                    let id = serde_json::to_string(&watched.entry).expect("a string");
                    due.push(format!(r#"{{"id":{id},"again":{}}}"#, watched.failed > 0));
                }
                Some(at) => next = Some(next.map_or(at, |next| next.min(at))),
                None => {}
            }
        }
        let next = next.map_or_else(|| "null".to_owned(), |at| at.to_string());
        format!(r#"{{"due":[{}],"next":{next}}}"#, due.join(","))
    }

    fn look(&mut self, store: &Store, now: f64) {
        for entry in store
            .orders()
            .iter()
            .filter(|order| rests_part_filled(order))
        {
            let known = self.0.iter().position(|watched| watched.entry == entry.id);
            let Some(price) = attached_stop(store, entry) else {
                continue;
            };
            let filled = match whole_stop(store, entry, price) {
                true => f64::NAN,
                false => entry.filled,
            };
            let index = known.unwrap_or_else(|| {
                self.0.push(Watched {
                    symbol: entry.symbol.clone(),
                    side: entry.side,
                    ended_at: 0.0,
                    flat: false,
                    entry: entry.id.clone(),
                    filled: f64::NAN,
                    due: None,
                    asked: None,
                    failed: 0,
                    ended: None,
                    ours: Resting::default(),
                });
                self.0.len() - 1
            });
            let watched = &mut self.0[index];
            watched.ended = None;
            let ours = resting_of_ours(store, &entry.id);
            let before = std::mem::replace(&mut watched.ours, ours);
            let fewer = ours.count < before.count;
            if filled.is_nan() {
                if !watched.filled.is_nan() {
                    (watched.filled, watched.due, watched.failed) = (filled, None, 0);
                }
            } else if watched.filled != filled {
                watched.filled = filled;
                // A further fill does not put off one already waiting, only a retry.
                if watched.due.is_none() || watched.failed > 0 {
                    watched.due = Some(now + SETTLE_MS);
                }
                watched.failed = 0;
            } else if fewer && watched.due.is_none() {
                watched.due = Some(now + SETTLE_MS);
            }
            let extra = ours.size > entry.filled * (1.0 + 1e-9) && ours.size != before.size;
            if (watched.closes(store) || extra) && watched.due.is_none() {
                watched.due = Some(now + SETTLE_MS);
            }
        }
        self.0.retain_mut(|watched| {
            if store.order(&watched.entry).is_some_and(rests_part_filled) {
                return true;
            }
            // Ended: only a separate stop of ours that rests, or turns up late, leaves anything to do.
            let ours = resting_of_ours(store, &watched.entry);
            let before = std::mem::replace(&mut watched.ours, ours);
            let first = watched.ended.is_none();
            if first {
                watched.ended_at = now;
                watched.failed = 0;
            }
            if first || ours.size > before.size || watched.closes(store) {
                watched.ended = Some(0);
                watched.due = Some(now + ENDED_MS[0]);
            }
            if ours.count == 0 {
                watched.due = None;
            }
            watched.asked.is_some() || ours.count > 0 || now - watched.ended_at < LATE_MS
        });
    }

    /// Whether an entry, or a separate stop of ours that outlived it, still has to be looked after:
    /// only the host takes such a stop back once its position closes.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn watches(&self, store: &Store, now: f64) -> bool {
        self.0.iter().any(|watched| {
            watched.asked.is_some()
                || watched.ended.is_none()
                || now - watched.ended_at < LATE_MS
                || resting_of_ours(store, &watched.entry).count > 0
        })
    }

    /// The command for `entry` is being carried out.
    pub(crate) fn asked(&mut self, command: CommandId, entry: &str) {
        if let Some(watched) = self.0.iter_mut().find(|watched| watched.entry == entry) {
            watched.asked = Some(command);
            watched.due = None;
            watched.ended = watched.ended.map(|times| times + 1);
        }
    }

    pub(crate) fn finished(&mut self, command: CommandId, error: Option<&VenueError>, now: f64) {
        let asked = |watched: &&mut Watched| watched.asked == Some(command);
        let Some(watched) = self.0.iter_mut().find(asked) else {
            return;
        };
        watched.asked = None;
        let definite = error.is_some_and(|error| {
            matches!(error.outcome, Some(Outcome::NotSent | Outcome::Rejected))
        });
        // An unknown one is asked about again too: the command sends no second stop while the first
        // may still land, and a part whose stop never landed must not stay without one.
        if error.is_some() && watched.ended.is_none() {
            // What came meanwhile, such as a further fill, is due by itself and no retry.
            if watched.due.is_none() {
                let wait = RETRY_MS * f64::from(1u32 << watched.failed.min(RETRY_DOUBLINGS));
                watched.failed += 1;
                watched.due = Some(now + wait);
            }
        } else if (error.is_none() || definite)
            && let Some(wait) = watched.ended.and_then(|times| ENDED_MS.get(times))
        {
            watched.due = Some(now + wait);
        }
    }
}

impl Watched {
    /// Whether its position has just closed while separate stops of ours still rest.
    fn closes(&mut self, store: &Store) -> bool {
        let flat = store.loaded().positions
            && self.ours.count > 0
            && crate::cover::stored_position(store, &self.symbol, self.side) <= 0.0;
        let was = std::mem::replace(&mut self.flat, flat);
        flat && !was
    }
}

/// The separate stops for this entry's filled part that rest.
fn resting_of_ours(store: &Store, entry: &str) -> Resting {
    let mark = crate::cover::mark(entry);
    let is_ours = |row: &&Order| {
        row.kind == OrderType::StopLoss
            && row.status == OrderStatus::Open
            && (row.client_order_id.as_deref()).is_some_and(|tag| tag.contains(&mark))
    };
    let mut ours = Resting::default();
    for row in store.orders().iter().filter(is_ours) {
        ours.count += 1;
        ours.size += row.remaining;
    }
    ours
}

/// A resting limit that opens or grows a position and has filled in part.
fn rests_part_filled(order: &Order) -> bool {
    order.kind == OrderType::Limit
        && !order.reduce_only
        && matches!(order.status, OrderStatus::Open | OrderStatus::Updating)
        && order.filled > 0.0
        && order.remaining > 0.0
}

#[cfg(test)]
#[path = "cover_due_tests.rs"]
mod tests;
