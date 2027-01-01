//! The grids that have ended, as the router remembers them for the server (contract, section 9;
//! lead, 2027-01-01). The server itself forgets them when it restarts.
//!
//! The host sends what [`GridFactory::ended_reports`] gives until the router has confirmed it, and
//! brings the router's list when the user connects. Before that list is here nothing is taken up
//! from a saved copy, as it could be a grid that has ended.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{GridFactory, Inner, Restore};
use crate::book::{GridBook, Saved};
use crate::outcome::StopReason;
use crate::pack::pack;

/// A server's clock may be this far ahead of the router's, which refuses a report from later than
/// five minutes from now. So is the time in a copy that another server saved.
const CLOCKS_APART_MS: f64 = 4.0 * 60_000.0;
/// The most copies that wait for the list. A client sends one for each grid.
const HELD_MAX: usize = 100;
/// The most ended grids kept for the router, which keeps as many for a user. Otherwise they would
/// pile up if the router never took them.
pub const ENDED_WAITING_MAX: usize = 1_000;
pub(super) const STILL_CHECKING: &str =
    "We’re still checking which of your grids have ended. Try again in a moment.";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StopDone {
    /// The exchange has proven its end.
    Gone,
    /// It rests, the trader was told, and it is theirs.
    Left,
}

/// One stop of an ended grid that was missing. The names are the router's.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum EndedStop {
    #[serde(rename_all = "camelCase")]
    Settled { client_id: String, done: StopDone },
    #[serde(rename_all = "camelCase")]
    Open {
        client_id: String,
        order_id: Option<String>,
        symbol: String,
        side: safe_cex_engine::model::OrderSide,
        /// `None` for the whole position.
        size: Option<f64>,
        trigger: f64,
        /// By the exchange's clock.
        expires_at: Option<u64>,
        /// The exchange has answered its placement, so it can't arrive any more.
        answered: bool,
        /// The trader knows that it isn't confirmed.
        told: bool,
    },
}

impl EndedStop {
    pub(crate) fn client_id(&self) -> &str {
        match self {
            Self::Settled { client_id, .. } | Self::Open { client_id, .. } => client_id,
        }
    }

    fn is_open(&self) -> bool {
        matches!(self, Self::Open { .. })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EndedGrid {
    pub id: String,
    pub ended_at: u64,
    pub stops: Vec<EndedStop>,
}

/// An ended grid that isn't settled yet, or that the router doesn't know of.
pub(super) struct Record {
    grid: EndedGrid,
    /// The router has it as it is now.
    stored: bool,
    /// The last state, shown until the router has stored the end. Only then may a device forget its
    /// copy.
    state: Option<Value>,
}

/// What an ID must look like to be stored.
pub(super) fn valid_id(id: &str) -> bool {
    let allowed = |byte: u8| byte.is_ascii_alphanumeric() || b"-_".contains(&byte);
    (1..=64).contains(&id.len()) && id.bytes().all(allowed)
}

impl GridFactory {
    /// The router remembers this account's ended grids from here on. Called before the first op.
    pub fn use_ended_list(&self) {
        self.0.lists.set(true);
    }

    /// The ended grids that the router doesn't have as they are now.
    pub fn ended_reports(&self) -> Vec<EndedGrid> {
        let records = self.0.records.borrow();
        let due = records.iter().filter(|record| !record.stored);
        due.map(|record| record.grid.clone()).collect()
    }

    /// Returns when [`Self::ended_reports`] may have more than before.
    pub async fn ended_changed(&self) {
        self.0.reports.notified().await;
    }

    /// The router has stored these. What has changed since is reported again.
    pub fn ended_stored(&self, stored: &[EndedGrid]) {
        let mut over = Vec::new();
        for record in self.0.records.borrow_mut().iter_mut() {
            let Some(grid) = stored.iter().find(|grid| grid.id == record.grid.id) else {
                continue;
            };
            record.stored = *grid == record.grid;
            // Its end is stored in any case.
            over.extend(record.state.take());
        }
        self.0.publish();
        for state in over {
            self.0.cx.port.emit("grid:complete", state.to_string());
        }
    }

    /// The router says that this server no longer has the account. What it already stored is the
    /// next owner's to follow up. The rest waits here, in case the account comes back: no other
    /// server knows of it. The router never opens a settled stop again, so a late report is safe.
    pub fn let_go_of_ended(&self) {
        self.0.records.borrow_mut().retain(|record| !record.stored);
    }

    /// Another server may have had the account since the list was read, so it is asked for again.
    pub fn forget_ended_list(&self) {
        self.0.known.set(false);
        self.0.told_late.set(false);
    }

    /// The router's whole list for this account. Takes up the copies that waited for it. No copy
    /// saved at `refuse_until` or before is taken up, because older grids have been forgotten.
    pub fn ended_list(&self, grids: Vec<EndedGrid>, refuse_until: f64) {
        let inner = &self.0;
        if inner.closing.get() || inner.cx.scope.is_disposed() {
            return;
        }
        for grid in grids {
            inner.remember_ended(&grid.id);
            for other in inner.grids.borrow_mut().iter_mut() {
                if other.id == grid.id {
                    other.refuse_stopped();
                }
            }
            let here = |record: &Record| record.grid.id == grid.id;
            if !inner.records.borrow().iter().any(here) && grid.stops.iter().any(EndedStop::is_open)
            {
                inner.records.borrow_mut().push(Record {
                    grid,
                    stored: true,
                    state: None,
                });
            }
        }
        inner.refuse_until.set(refuse_until);
        inner.known.set(true);
        inner.ensure_driver();
        inner.advance(|_, _| {});
        let held = inner.held.take();
        if !held.is_empty()
            && let Err(error) = inner.restore(held)
        {
            inner.cx.port.emit("error", json!(error).to_string());
        }
    }

    /// The list takes long. Says so once if a grid waits for it.
    pub fn ended_list_late(&self) {
        let inner = &self.0;
        let waits = !inner.known.get() && !inner.held.borrow().is_empty();
        if waits && !inner.told_late.replace(true) {
            inner.cx.port.emit("error", json!("We can’t check yet which of your grids have ended, so your grids stay paused and we keep trying. Until then, check your open orders and positions: a part-filled order may have no stop").to_string());
        }
    }
}

impl Inner {
    /// The copies wait for the router's list. One that is newer takes the place of an older one.
    pub(super) fn hold(&self, rows: Vec<Restore>) -> Result<(), String> {
        let mut held = self.held.borrow_mut();
        for row in rows {
            let Some(at) = held.iter().position(|other| other.id == row.id) else {
                if held.len() == HELD_MAX {
                    return Err("Too many saved grids".into());
                }
                held.push(row);
                continue;
            };
            let newer = row.status == "stopped" || super::is_newer_row(&row, &held[at]);
            if held[at].status != "stopped" && newer {
                held[at] = row;
            }
        }
        Ok(())
    }

    /// Whether a copy is so old that the router may have forgotten that its grid ended.
    pub(super) fn is_forgotten(&self, saved: Option<&Saved>) -> bool {
        self.lists.get() && saved.is_none_or(|saved| saved.saved_at <= self.refuse_until.get())
    }

    /// A time in a saved copy, which a device brought: never later than another server's clock
    /// could have been.
    pub(super) fn copy_time(&self, saved: &Saved) -> f64 {
        saved.saved_at.min(self.cx.now_ms() + CLOCKS_APART_MS)
    }

    /// Takes the grids that have just ended out of the running ones.
    pub(super) fn record_ended(&self, ended: &[GridBook], states: &[Value]) {
        let now = self.cx.now_ms();
        for grid in ended {
            let state = states.iter().find(|state| state["id"] == grid.id.as_str());
            self.keep(Record {
                grid: EndedGrid {
                    id: grid.id.clone(),
                    ended_at: grid.ended_at(now),
                    stops: grid.missing_stops(),
                },
                stored: false,
                state: state.cloned(),
            });
        }
        if !ended.is_empty() {
            self.reports.notify_one();
        }
    }

    /// Another device says that the trader stopped this grid, which no router knows yet. Its copy
    /// has the stops that were missing.
    pub(super) fn record_stopped(&self, row: &Restore) {
        let here = |record: &Record| record.grid.id == row.id;
        if !valid_id(&row.id) || self.records.borrow().iter().any(here) {
            return;
        }
        let now = self.cx.now_ms();
        let saved = row.saved.as_ref();
        let at = saved.map_or(now, |saved| self.copy_time(saved).max(now));
        self.keep(Record {
            grid: EndedGrid {
                id: row.id.clone(),
                ended_at: at.ceil() as u64,
                stops: saved.map_or(Vec::new(), |saved| saved.missing_stops(&row.symbol)),
            },
            stored: false,
            state: Some(json!({"id": row.id, "symbol": row.symbol, "status": "stopped", "reason": StopReason::User, "saved": saved.map(|saved| pack(&json!(saved)))})),
        });
        self.reports.notify_one();
    }

    /// Keeps one more for the router. Over the limit the oldest without an open stop goes, as in the
    /// router's own list, and only then the oldest of all.
    fn keep(&self, record: Record) {
        let mut records = self.records.borrow_mut();
        if records.len() >= ENDED_WAITING_MAX {
            let open = |record: &Record| record.grid.stops.iter().any(EndedStop::is_open);
            let oldest = (0..records.len())
                .min_by_key(|&at| (open(&records[at]), records[at].grid.ended_at));
            records.remove(oldest.expect("it is full"));
        }
        records.push(record);
    }

    /// The states of ended grids that the router hasn't stored yet.
    pub(super) fn unstored(&self) -> Vec<Value> {
        let records = self.records.borrow();
        records
            .iter()
            .filter_map(|record| record.state.clone())
            .collect()
    }

    /// Brings the records up to date with what became of the stops, and lets go of settled ones.
    pub(super) fn follow_ended(&self) {
        let mut records = self.records.borrow_mut();
        if records.is_empty() {
            return;
        }
        let mut leaving = self.leaving.borrow_mut();
        let mut changed = false;
        for record in records.iter_mut() {
            if !record.grid.stops.iter().any(EndedStop::is_open) {
                continue;
            }
            let id = &record.grid.id;
            let Some(book) = leaving.iter().find(|book| book.id == *id) else {
                // Its market may still be loading.
                let built = (!self.frozen.get()).then(|| self.leftover(&record.grid));
                leaving.extend(built.flatten());
                continue;
            };
            let stops: Vec<EndedStop> = record
                .grid
                .stops
                .iter()
                .map(|stop| book.now(stop))
                .collect();
            if stops != record.grid.stops {
                record.grid.stops = stops;
                record.stored = false;
                if let Some(state) = &mut record.state {
                    state["saved"] = pack(&book.saved(self.cx.now_ms()));
                }
                changed = true;
            }
        }
        records.retain(|record| {
            let open = record.grid.stops.iter().any(EndedStop::is_open);
            open || !record.stored || record.state.is_some()
        });
        if changed {
            self.reports.notify_one();
        }
    }

    /// What is left of a grid that ended on another server: its open stops and nothing else.
    fn leftover(&self, grid: &EndedGrid) -> Option<GridBook> {
        let EndedStop::Open { symbol, .. } = grid.stops.iter().find(|stop| stop.is_open())? else {
            return None;
        };
        let store = self.cx.port.store();
        let market = store.markets.get(symbol)?;
        let (tick, step) = (market.precision.price, market.precision.amount);
        drop(store);
        self.epochs.set(self.epochs.get() + 1);
        let now = self.cx.now_ms();
        let mut book = GridBook::leftover(grid, symbol, tick, step, now)?;
        book.epoch = self.epochs.get();
        Some(book)
    }
}
