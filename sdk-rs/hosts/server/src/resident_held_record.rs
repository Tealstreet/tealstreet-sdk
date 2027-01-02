//! TEAL-875: the resident's held placements in the TEAL-648 ownership record
//! (`trade.enforcedRiskAutoStopOwned`), so a resident built after a box restart or a move restores
//! them from the policy a client delivers rather than placing a second stop beside one that may
//! rest. One map joins the record, `holds`: account -> `["symbol","buy"|"sell"]` -> `{at, held, ids}`.
//! Copies merge per side, the later `at` whole (held wins a tie), so a hold and its release are one
//! entry and no cap can part them. Only symbol, side and venue ids are recorded, never key material.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Deref;

use serde_json::{Value, json};

use safe_cex_enforced_risk::host::closed_trade::TradeMemory;

use super::{PositionSide, ScopedStop, Unresolved, engine, side_key};

/// Sides kept per account. Only released ones are ever dropped to keep to it.
const MAX_SIDES: usize = 200;
/// Bounds on the ids a client's copy may carry. A held side whose ids break them is held without
/// ids: a stop split into many lots returns more, and its side must not read as free.
const MAX_IDS: usize = 16;
const MAX_TEXT: usize = 128;

/// A side's symbol and the order side of the stop held on it.
type Side = (String, &'static str);

/// Whether a side was held or released at `at`, the venue ids its placement returned, and whether
/// the trader was told Auto SL paused on it and not yet that it resumed (TEAL-935). The mark has
/// its own time, `paused_at`, and merges by it alone: marking or clearing it never moves `at`, which
/// a successor reads as when the stop was held (review of c8f98082).
#[derive(Clone, Debug, PartialEq)]
struct Entry {
    at: f64,
    held: bool,
    ids: BTreeSet<String>,
    paused: bool,
    /// When the mark was last set or cleared; 0 when it never was.
    paused_at: f64,
}

impl Entry {
    /// Whether `self` replaces `other` in a merge.
    fn beats(&self, other: &Entry) -> bool {
        self.at > other.at || self.at == other.at && self.held && !other.held
    }
}

/// The account's held sides, by `side_key`, with the record of them the box keeps and publishes.
#[derive(Default)]
pub struct HeldSides {
    sides: BTreeMap<String, Unresolved>,
    record: BTreeMap<Side, Entry>,
    /// Bumped on every change of `record` and every newly confirmed stop, so the resident republishes.
    changes: u64,
    /// The resident's confirmed stops by id, symbol and side, for a rebuilt account's resident on this box
    /// (TEAL-871). Published as the record's `ids` (TEAL-656), and kept in memory only.
    confirmed: BTreeMap<(String, String, &'static str), ScopedStop>,
    /// What a resident knows of the account's open trades, for a rebuilt account's too (TEAL-1071). Memory only.
    trades: TradeMemory,
    /// When a resident last kept `confirmed` or `trades` (epoch ms): the entry outlives its accounts until
    /// `DELEGATED_RETENTION` past it.
    kept_at: f64,
    /// How many placements of a side in a row were taken and never listed, by `side_key`.
    unlisted: BTreeMap<String, usize>,
    /// What the trader was told of each side's stop and not yet that it is over, by `side_key` (TEAL-1080).
    /// Memory only: after a restart or a move, news-gateway knows what was told (`still_open`).
    past_loss: BTreeMap<String, BTreeSet<&'static str>>,
}

/// How long an entry with confirmed stops or open trades and nothing held is kept with no account using it: a
/// retained DELEGATED account lasts as long (`accounts::retention::DELEGATED_RETENTION`).
const CONFIRMED_FOR_MS: f64 = 48.0 * 60.0 * 60.0 * 1000.0;

impl Deref for HeldSides {
    type Target = BTreeMap<String, Unresolved>;

    fn deref(&self) -> &Self::Target {
        &self.sides
    }
}

fn side_word(side: engine::OrderSide) -> &'static str {
    match side {
        engine::OrderSide::Buy => "buy",
        engine::OrderSide::Sell => "sell",
    }
}

fn order_side(word: &str) -> engine::OrderSide {
    if word == "buy" {
        engine::OrderSide::Buy
    } else {
        engine::OrderSide::Sell
    }
}

fn parse_side(key: &str) -> Option<Side> {
    if key.len() > 2 * MAX_TEXT {
        return None;
    }
    let (symbol, side): (String, String) = serde_json::from_str(key).ok()?;
    let side = match side.as_str() {
        "buy" => "buy",
        "sell" => "sell",
        _ => return None,
    };
    (!symbol.is_empty() && symbol.len() <= MAX_TEXT).then_some((symbol, side))
}

/// A stored entry. A time ahead of `now` (a skewed or hostile copy) counts as now, so it can
/// neither outlast `restored_gone` nor outrank every later write. Ids over the bounds, or
/// unreadable, read as none.
fn parse_entry(value: &Value, now: f64) -> Option<Entry> {
    let at = value["at"].as_f64().filter(|at| at.is_finite())?;
    let held = value["held"].as_bool()?;
    let ids = value["ids"]
        .as_array()
        .filter(|ids| ids.len() <= MAX_IDS)
        .into_iter()
        .flatten()
        .map(|id| {
            id.as_str()
                .filter(|id| id.len() <= MAX_TEXT)
                .map(str::to_owned)
        })
        .collect::<Option<BTreeSet<_>>>()
        .unwrap_or_default();
    Some(Entry {
        at: at.min(now),
        held,
        ids,
        paused: value["paused"].as_bool().unwrap_or(false),
        paused_at: value["pausedAt"]
            .as_f64()
            .filter(|at| at.is_finite() && *at >= 0.0)
            .map_or(0.0, |at| at.min(now)),
    })
}

/// Meets this box's own hold, recorded at `held_at`, with another box's later `entry` of its side.
/// The hold stays, marked restored so it can end on `restored_gone`'s evidence, and `entry`
/// becomes the state to record. Returns whether that differs from what the client holds.
fn join(own: &mut Unresolved, entry: &mut Entry, held_at: f64) -> bool {
    if entry.held && entry.ids == own.ids {
        if own.ids.is_empty() {
            // nothing tells the two apart, so it waits from the later: nor its tag, since the
            // other may be another placement and a row of this one alone does not free the side
            own.tag = None;
            own.restored = Some(entry.at);
        } else {
            // the same placement: its original write determines the answer window
            own.restored.get_or_insert(held_at);
        }
        return false;
    }
    if entry.held {
        // two placements may rest: no id or tag of either proves the side free, so it waits for a
        // side with no live stop at all. Nor does a fill of the old one, nor a cancel or amend of
        // it: one that lost its targets would read as settled while the stop is still live
        own.ids.clear();
        own.tag = None;
        own.write = super::Pending::Place { filled: false };
        own.restored = Some(entry.at);
    } else {
        own.restored.get_or_insert(held_at);
    }
    // Keep the hold past `entry` without passing its old IDs to a box that may not yet
    // have the trader's claim.
    *entry = Entry {
        at: entry.at + 1.0,
        held: true,
        ids: BTreeSet::new(),
        paused: entry.paused,
        paused_at: entry.paused_at,
    };
    true
}

impl HeldSides {
    /// Writes a side's new state strictly after its last one, so the two never tie. Its pause mark
    /// and that mark's time are kept as they are.
    fn write(&mut self, side: Side, held: bool, ids: BTreeSet<String>, now: f64) {
        let (at, paused, paused_at) = self.record.get(&side).map_or((now, false, 0.0), |last| {
            (now.max(last.at + 1.0), last.paused, last.paused_at)
        });
        self.record.insert(
            side,
            Entry {
                at,
                held,
                ids,
                paused,
                paused_at,
            },
        );
        self.changes += 1;
        self.prune();
    }

    /// Marks or unmarks a pause told on the side a stop of `stop` guards on `symbol` (TEAL-935).
    /// The mark rides the side's entry, so a successor on this box, or on another that restores a
    /// client's saved copy, sends the all-clear. Only the mark and its time change: a side with no
    /// entry gets a released one at time 0, which any recorded hold outranks.
    pub(super) fn set_paused(
        &mut self,
        symbol: &str,
        stop: engine::OrderSide,
        paused: bool,
        now: f64,
    ) {
        let side = (symbol.to_owned(), side_word(stop));
        let entry = match self.record.get_mut(&side) {
            Some(entry) if entry.paused == paused => return,
            Some(entry) => entry,
            None if !paused => return,
            None => self.record.entry(side).or_insert(Entry {
                at: 0.0,
                held: false,
                ids: BTreeSet::new(),
                paused: false,
                paused_at: 0.0,
            }),
        };
        entry.paused = paused;
        entry.paused_at = now.max(entry.paused_at + 1.0);
        self.changes += 1;
        self.prune();
    }

    /// The sides told a pause and not yet its all-clear: symbol and the side of the stop guarding it.
    pub(super) fn paused(&self) -> Vec<(String, engine::OrderSide)> {
        self.record
            .iter()
            .filter(|(_, entry)| entry.paused)
            .map(|((symbol, side), _)| (symbol.clone(), order_side(side)))
            .collect()
    }

    /// Clears every pause mark on a symbol `of` admits and returns the sides it was on, in one step,
    /// so two residents sharing the entry (a predecessor not yet disposed) never both answer one mark.
    pub(super) fn take_paused(
        &mut self,
        now: f64,
        of: impl Fn(&str) -> bool,
    ) -> Vec<(String, engine::OrderSide)> {
        let mut paused = self.paused();
        paused.retain(|(symbol, _)| of(symbol));
        for (symbol, stop) in &paused {
            self.set_paused(symbol, *stop, false, now);
        }
        paused
    }

    /// Notes that `reason` was told of `side`; false when it was already, by a predecessor too.
    pub(super) fn tell_past_loss(&mut self, side: &str, reason: &'static str) -> bool {
        self.past_loss
            .entry(side.to_owned())
            .or_default()
            .insert(reason)
    }

    /// Ends what was told of `side`; false when there was nothing.
    pub(super) fn end_past_loss(&mut self, side: &str) -> bool {
        self.past_loss.remove(side).is_some()
    }

    /// Ends what was told of every side.
    pub(super) fn end_all_past_loss(&mut self) {
        self.past_loss.clear();
    }

    /// The sides, by `side_key`, something was told of that is not over yet.
    pub(super) fn past_loss_sides(&self) -> impl Iterator<Item = &String> {
        self.past_loss.keys()
    }

    /// Drops the oldest released sides over the cap. A held side, or one told a pause, is never
    /// dropped.
    fn prune(&mut self) {
        while self.record.len() > MAX_SIDES {
            let oldest = self
                .record
                .iter()
                .filter(|(_, entry)| !entry.held && !entry.paused)
                .min_by(|(_, a), (_, b)| a.at.total_cmp(&b.at))
                .map(|(side, _)| side.clone());
            let Some(side) = oldest else { return };
            self.record.remove(&side);
        }
    }

    /// Holds `side` for `placement`, in place of any placement it held before (a provisional hold
    /// answered with ids).
    pub(super) fn hold(&mut self, side: String, placement: Unresolved, now: f64) {
        let key = (placement.symbol.clone(), side_word(placement.side));
        let same = self
            .record
            .get(&key)
            .is_some_and(|entry| entry.held && entry.ids == placement.ids);
        if !same {
            self.write(key, true, placement.ids.clone(), now);
        }
        self.sides.insert(side, placement);
    }

    /// Settles the write that took `side`'s hold under `token` into `placement`: kept as it is when
    /// another write holds the side now (#4464 review J1).
    pub(super) fn hold_for(&mut self, side: String, token: u64, placement: Unresolved, now: f64) {
        if self.sides.get(&side).is_none_or(|held| held.token == token) {
            self.hold(side, placement, now);
        }
    }

    /// Ends `side`'s hold if the write that took it under `token` still holds it.
    pub(super) fn release_for(&mut self, side: &str, token: u64, now: f64) {
        if self.sides.get(side).is_some_and(|held| held.token == token) {
            self.release(side, now);
        }
    }

    /// Ends `side`'s hold.
    pub(super) fn release(&mut self, side: &str, now: f64) -> Option<Unresolved> {
        let placement = self.sides.remove(side)?;
        let key = (placement.symbol.clone(), side_word(placement.side));
        self.write(key, false, BTreeSet::new(), now);
        Some(placement)
    }

    /// Ends every hold `keep` refuses.
    pub(super) fn retain(&mut self, now: f64, mut keep: impl FnMut(&mut Unresolved) -> bool) {
        let ended: Vec<String> = self
            .sides
            .iter_mut()
            .filter_map(|(side, placement)| (!keep(placement)).then(|| side.clone()))
            .collect();
        for side in ended {
            self.release(&side, now);
        }
    }

    /// Ends each hold whose stop a later read proves absent, so its side may be tried again. The last of
    /// `MAX_UNSEEN_REPLACEMENTS` in a row stays held until the side is flat, and so does the first
    /// where a second stop could open a position. Returns the holds it ended.
    pub(super) fn end_unlisted(&mut self, now: f64, store: &super::AlgoStore) -> Vec<Unresolved> {
        let absent: Vec<(String, bool, bool)> = self
            .sides
            .iter()
            .filter(|(_, held)| held.did_not_land(store))
            .map(|(side, held)| {
                // `did_not_land` read a loaded, current list, so it is covered either way
                let flat = held.guards_nothing(
                    store,
                    super::guarded(held.side),
                    super::OrderCoverage::Current,
                );
                let harmless = super::enforces_reduce_only(&store.venue, &held.symbol);
                (side.clone(), flat, harmless)
            })
            .collect();
        let mut ended = Vec::new();
        for (side, flat, harmless) in absent {
            let before = self.unlisted.get(&side).copied().unwrap_or(0);
            if flat {
                self.unlisted.remove(&side);
            } else if harmless && before + 1 < super::MAX_UNSEEN_REPLACEMENTS {
                self.unlisted.insert(side.clone(), before + 1);
            } else {
                continue;
            }
            ended.extend(self.release(&side, now));
        }
        ended
    }

    /// Whether the last placement on `side` was taken and never listed.
    pub(super) fn was_unlisted(&self, side: &str) -> bool {
        self.unlisted.contains_key(side)
    }

    /// These sides show a placed stop: the next unlisted one there is the first again.
    pub(super) fn forget_unlisted(&mut self, sides: &[String]) {
        for side in sides {
            self.unlisted.remove(side);
        }
    }

    pub(super) fn values_mut(&mut self) -> impl Iterator<Item = &mut Unresolved> {
        self.sides.values_mut()
    }

    /// Merges a delivered ownership record's holds of `account` into the box's, then holds each
    /// side it records held that this box does not. The box's own later release wins, so a record
    /// saved before one never revives it. A side this box already holds stays held (`join`).
    /// Returns whether it left a side newly held with no ids, for the caller to report.
    pub(super) fn restore(&mut self, owned: &Value, account: &str, now: f64) -> bool {
        let mut incoming: Vec<(Side, Entry)> = owned["holds"][account]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(key, value)| Some((parse_side(key)?, parse_entry(value, now)?)))
            .collect();
        // held sides first, then the latest: what a client sends over the cap is not read
        incoming.sort_by(|(_, a), (_, b)| b.held.cmp(&a.held).then(b.at.total_cmp(&a.at)));
        incoming.truncate(MAX_SIDES);
        let mut idless = false;
        for (side, mut entry) in incoming {
            let key = side_key(&side.0, order_side(side.1));
            let known = self.record.get(&side);
            // the pause mark merges by its own time, apart from the hold's
            let pause = match known {
                Some(known) if known.paused_at >= entry.paused_at => {
                    (known.paused, known.paused_at)
                }
                _ => (entry.paused, entry.paused_at),
            };
            (entry.paused, entry.paused_at) = pause;
            if known.is_some_and(|known| !entry.beats(known)) {
                if let Some(known) = self.record.get_mut(&side)
                    && (known.paused, known.paused_at) != pause
                {
                    (known.paused, known.paused_at) = pause;
                    self.changes += 1;
                }
                continue;
            }
            if let Some(own) = self.sides.get_mut(&key) {
                let held_at = known.map_or(entry.at, |known| known.at);
                let correlated = !own.ids.is_empty();
                self.changes += u64::from(join(own, &mut entry, held_at));
                idless |= correlated && own.ids.is_empty();
                self.record.insert(side, entry);
                continue;
            }
            if entry.held {
                // the cap is the account's, not one copy's: held sides are never dropped later
                if self.sides.len() >= MAX_SIDES {
                    continue;
                }
                idless |= entry.ids.is_empty();
                self.sides.insert(
                    key,
                    Unresolved::restored(&side.0, order_side(side.1), entry.ids.clone(), entry.at),
                );
            }
            self.record.insert(side, entry);
            self.changes += 1;
        }
        self.prune();
        idless
    }

    /// The resident's confirmed stops (`Resident::keep_confirmed`).
    pub(super) fn confirmed(&self) -> Vec<ScopedStop> {
        self.confirmed.values().cloned().collect()
    }

    /// Merges a resident's confirmed stops into the entry's: another resident sharing it (a
    /// predecessor not yet disposed) keeps its own. With `listed`, an authoritative orders read,
    /// only stops it still lists are kept. At most `MAX_SIDES` stops, the latest confirmed.
    pub(crate) fn keep_confirmed(
        &mut self,
        confirmed: impl IntoIterator<Item = ScopedStop>,
        listed: Option<&BTreeSet<&str>>,
        now: f64,
    ) {
        let named: BTreeSet<_> = self.confirmed.keys().cloned().collect();
        for stop in confirmed {
            let key = stop.key();
            let later = self
                .confirmed
                .get(&key)
                .is_none_or(|known| known.at <= stop.at);
            if later {
                self.confirmed.insert(key, stop);
            }
        }
        if let Some(listed) = listed {
            self.confirmed
                .retain(|(id, ..), _| listed.contains(id.as_str()));
        }
        while self.confirmed.len() > MAX_SIDES {
            let oldest = self
                .confirmed
                .values()
                .min_by(|a, b| a.at.total_cmp(&b.at))
                .map(ScopedStop::key);
            oldest.map(|key| self.confirmed.remove(&key));
        }
        // a stop gone needs no frame: a client's record of an id no order has names nothing
        if self.confirmed.keys().any(|key| !named.contains(key)) {
            self.changes += 1;
        }
        if !self.confirmed.is_empty() {
            self.kept_at = now;
        }
    }

    pub(super) fn trades(&self) -> &TradeMemory {
        &self.trades
    }

    pub(super) fn keep_trades(&mut self, trades: TradeMemory, now: f64) {
        if !trades.is_empty() {
            self.kept_at = now;
        }
        self.trades = trades;
    }

    /// Drops a confirmed stop the trader's own replaced: a venue may list theirs under its id.
    pub(crate) fn forget_confirmed(&mut self, id: &str, symbol: &str, side: PositionSide) {
        self.confirmed.retain(|_, stop| {
            (stop.id.as_str(), stop.symbol.as_str(), stop.side) != (id, symbol, side)
        });
    }

    /// Whether the entry carries nothing a later account needs: no hold, and no confirmed stop
    /// or open trade kept within `CONFIRMED_FOR_MS`.
    pub(crate) fn idle(&self, now: f64) -> bool {
        self.sides.is_empty()
            // a told pause keeps the entry, or a same-box rebuild would lose its all-clear
            && !self.record.values().any(|entry| entry.paused)
            && self.past_loss.is_empty()
            && (self.confirmed.is_empty() && self.trades.is_empty()
                || now - self.kept_at > CONFIRMED_FOR_MS)
    }

    /// The record's change count, read to republish on a change.
    pub(super) fn changes(&self) -> u64 {
        self.changes
    }

    /// The record of `account`'s holds and of the stops confirmed the resident's (`ids`, each at the
    /// time it became so), as the ownership record stores them, or None while empty.
    pub(super) fn record(&self, account: &str) -> Option<Value> {
        let mut record = serde_json::Map::new();
        if !self.confirmed.is_empty() {
            let mut ids: BTreeMap<&str, f64> = BTreeMap::new();
            for stop in self.confirmed.values() {
                let at = ids.entry(&stop.id).or_insert(stop.at);
                *at = at.max(stop.at);
            }
            record.insert("ids".into(), json!({ account: ids }));
        }
        if self.record.is_empty() {
            return (!record.is_empty()).then_some(Value::Object(record));
        }
        let sides: serde_json::Map<String, Value> = self
            .record
            .iter()
            .map(|(side, entry)| {
                (json!(side).to_string(), {
                    let mut value = json!({ "at": entry.at, "held": entry.held, "ids": entry.ids });
                    if entry.paused {
                        value["paused"] = json!(true);
                    }
                    // a cleared mark keeps its time, so an older marked copy cannot bring it back
                    if entry.paused_at > 0.0 {
                        value["pausedAt"] = json!(entry.paused_at);
                    }
                    value
                })
            })
            .collect();
        record.insert("holds".into(), json!({ account: sides }));
        Some(Value::Object(record))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SELL: engine::OrderSide = engine::OrderSide::Sell;
    const NOW: f64 = 1_000_000.0;

    fn ids(ids: &[&str]) -> BTreeSet<String> {
        ids.iter().map(|id| (*id).to_owned()).collect()
    }

    fn held(sides: &mut HeldSides, symbol: &str, with: &[&str], at: f64) {
        let placement = Unresolved::new(symbol, SELL, ids(with));
        sides.hold(side_key(symbol, SELL), placement, at);
    }

    fn released(sides: &mut HeldSides, symbol: &str, at: f64) {
        sides.release(&side_key(symbol, SELL), at).unwrap();
    }

    /// What a resident built after a restart holds from `record`.
    fn restarted(record: &Value) -> HeldSides {
        let mut sides = HeldSides::default();
        sides.restore(record, "main", NOW);
        sides
    }

    /// A client's copy with one entry on BTCUSDT's sell side.
    fn copy(entry: Value) -> Value {
        json!({ "holds": { "main": { "[\"BTCUSDT\",\"sell\"]": entry } } })
    }

    // TEAL-935 review B: a told pause survives the side's later writes and a restart's read-back,
    // and its all-clear clears it there too
    #[test]
    fn a_told_pause_rides_the_record_until_its_all_clear() {
        let mut sides = HeldSides::default();
        sides.set_paused("BTCUSDT", SELL, true, 1.0);
        held(&mut sides, "BTCUSDT", &["7"], 2.0);
        released(&mut sides, "BTCUSDT", 3.0);
        let record = sides.record("main").unwrap();
        assert_eq!(
            record["holds"]["main"]["[\"BTCUSDT\",\"sell\"]"]["paused"],
            true
        );
        let mut restored = restarted(&record);
        assert_eq!(restored.paused(), [("BTCUSDT".to_owned(), SELL)]);
        restored.set_paused("BTCUSDT", SELL, false, NOW);
        assert!(restored.paused().is_empty());
        let cleared = restored.record("main").unwrap();
        assert!(
            cleared["holds"]["main"]["[\"BTCUSDT\",\"sell\"]"]
                .get("paused")
                .is_none()
        );
        assert!(restarted(&cleared).paused().is_empty());
        let mut stale = restarted(&cleared);
        stale.restore(&record, "main", NOW);
        assert!(
            stale.paused().is_empty(),
            "an older copy never revives a cleared pause"
        );
    }

    // review of c8f98082: a pause mark keeps its own time, so marking or clearing it never moves
    // the hold's `at`, which a successor reads as when the stop was held
    #[test]
    fn a_pause_mark_never_moves_the_holds_time() {
        let mut sides = HeldSides::default();
        held(&mut sides, "BTCUSDT", &["7"], 1.0);
        let at = |sides: &HeldSides| {
            sides.record("main").unwrap()["holds"]["main"]["[\"BTCUSDT\",\"sell\"]"]["at"].clone()
        };
        sides.set_paused("BTCUSDT", SELL, true, 50.0);
        assert_eq!(at(&sides), 1.0);
        assert_eq!(
            restarted(&sides.record("main").unwrap())[&side_key("BTCUSDT", SELL)].restored,
            Some(1.0)
        );
        sides.set_paused("BTCUSDT", SELL, false, 60.0);
        assert_eq!(at(&sides), 1.0);
        // a copy marked later, though its hold is older, still brings the mark, and only the mark
        let marked = json!({ "holds": { "main": { "[\"BTCUSDT\",\"sell\"]":
            { "at": 0.0, "held": false, "ids": [], "paused": true, "pausedAt": 70.0 } } } });
        sides.restore(&marked, "main", NOW);
        assert_eq!(sides.paused(), [("BTCUSDT".to_owned(), SELL)]);
        assert_eq!(at(&sides), 1.0);
        assert!(sides.contains_key(&side_key("BTCUSDT", SELL)), "still held");
    }

    // review of c8f98082: a same-box rebuild keeps an entry that holds only a told pause
    #[test]
    fn an_entry_holding_only_a_told_pause_is_not_idle() {
        let mut sides = HeldSides::default();
        assert!(sides.idle(NOW));
        sides.set_paused("BTCUSDT", SELL, true, NOW);
        assert!(!sides.idle(NOW));
        sides.set_paused("BTCUSDT", SELL, false, NOW + 1.0);
        assert!(sides.idle(NOW + 1.0));
    }

    #[test]
    fn a_record_reads_back_whatever_its_symbol_and_ids_hold() {
        let mut sides = HeldSides::default();
        held(&mut sides, "A|B\",[]", &["x,y", "]"], 1.0);
        let restored = restarted(&sides.record("main").unwrap());
        let placement = &restored[&side_key("A|B\",[]", SELL)];
        assert_eq!(placement.ids, ids(&["x,y", "]"]));
        assert_eq!(parse_side("[\"A\",\"up\"]"), None, "an unknown side");
        assert_eq!(parse_side("nonsense"), None);
    }

    // a hold and its release in one millisecond still read in order, both ways round
    #[test]
    fn a_hold_and_its_release_in_one_millisecond_keep_their_order() {
        let mut sides = HeldSides::default();
        held(&mut sides, "BTCUSDT", &[], 5.0);
        let before = sides.record("main").unwrap();
        released(&mut sides, "BTCUSDT", 5.0);
        let after = sides.record("main").unwrap();
        let mut both = restarted(&before);
        assert_eq!(both.len(), 1, "control");
        both = restarted(&after);
        both.restore(&before, "main", NOW);
        assert!(both.is_empty(), "released after it was held: {after}");
        held(&mut sides, "BTCUSDT", &[], 5.0);
        both.restore(&sides.record("main").unwrap(), "main", NOW);
        assert_eq!(both.len(), 1, "held again after its release");
    }

    #[test]
    fn another_accounts_holds_are_not_restored() {
        let mut sides = HeldSides::default();
        held(&mut sides, "BTCUSDT", &["1"], 1.0);
        let record = sides.record("main").unwrap();
        let mut other = HeldSides::default();
        other.restore(&record, "other", NOW);
        assert!(other.is_empty());
        assert_eq!(restarted(&record).len(), 1, "control");
    }

    // a side that trades all day is one entry, so it can never push another side's hold out
    #[test]
    fn many_placements_on_one_side_stay_one_entry() {
        let mut sides = HeldSides::default();
        held(&mut sides, "LIVE", &["1"], 0.0);
        for n in 0..1_000 {
            held(&mut sides, "BUSY", &[&format!("id{n}")], f64::from(n));
            released(&mut sides, "BUSY", f64::from(n));
        }
        assert_eq!(sides.record.len(), 2);
        let restored = restarted(&sides.record("main").unwrap());
        assert_eq!(
            restored.keys().collect::<Vec<_>>(),
            [&side_key("LIVE", SELL)]
        );
    }

    #[test]
    fn the_cap_drops_released_sides_and_never_a_held_one() {
        let mut sides = HeldSides::default();
        held(&mut sides, "LIVE", &["1"], 0.0);
        for n in 0..(MAX_SIDES + 20) {
            let symbol = format!("S{n}");
            held(&mut sides, &symbol, &["1"], 1.0 + n as f64);
            released(&mut sides, &symbol, 1.0 + n as f64);
        }
        assert_eq!(sides.record.len(), MAX_SIDES);
        let restored = restarted(&sides.record("main").unwrap());
        assert_eq!(
            restored.keys().collect::<Vec<_>>(),
            [&side_key("LIVE", SELL)]
        );
    }

    #[test]
    fn a_placement_answered_with_ids_replaces_its_provisional_hold() {
        let mut sides = HeldSides::default();
        held(&mut sides, "BTCUSDT", &[], 1.0);
        let changes = sides.changes();
        held(&mut sides, "BTCUSDT", &[], 2.0);
        assert_eq!(sides.changes(), changes, "the same hold is not republished");
        held(&mut sides, "BTCUSDT", &["1"], 2.0);
        assert!(sides.changes() > changes);
        let restored = restarted(&sides.record("main").unwrap());
        assert_eq!(restored[&side_key("BTCUSDT", SELL)].ids, ids(&["1"]));
    }

    #[test]
    fn a_client_copy_never_ends_a_hold_of_the_boxs_own() {
        let mut sides = HeldSides::default();
        held(&mut sides, "BTCUSDT", &["1"], 1.0);
        sides.restore(
            &copy(json!({ "at": NOW, "held": false, "ids": [] })),
            "main",
            NOW,
        );
        assert_eq!(
            sides[&side_key("BTCUSDT", SELL)].restored,
            Some(1.0),
            "but it may now end once nothing of it can rest"
        );
        let restored = restarted(&sides.record("main").unwrap());
        assert_eq!(restored.len(), 1, "nor its record");
        // storage keeps the later of the two, so the hold must be the later one
        let mut storage = restarted(&copy(json!({ "at": NOW, "held": false, "ids": [] })));
        storage.restore(&sides.record("main").unwrap(), "main", NOW + 1.0);
        assert_eq!(storage.len(), 1, "a saved copy keeps the hold");
    }

    // a copy dated ahead counts as now: it cannot outlast the answer bound or outrank the box
    #[test]
    fn a_copy_dated_ahead_counts_as_now() {
        let ahead = |held: bool| copy(json!({ "at": 9e15, "held": held, "ids": [] }));
        let mut sides = restarted(&ahead(true));
        assert_eq!(sides[&side_key("BTCUSDT", SELL)].restored, Some(NOW));
        released(&mut sides, "BTCUSDT", NOW + 5.0);
        let mut gone = restarted(&sides.record("main").unwrap());
        assert!(gone.is_empty());
        gone = restarted(&ahead(false));
        held(&mut gone, "BTCUSDT", &["1"], NOW + 5.0);
        let mut later = HeldSides::default();
        later.restore(&gone.record("main").unwrap(), "main", NOW + 10.0);
        assert_eq!(later.len(), 1, "a later hold is still recorded");
    }

    #[test]
    fn a_client_copy_is_bounded_and_malformed_entries_are_skipped() {
        let entry = json!({ "at": 1, "held": true, "ids": [] });
        let many: serde_json::Map<String, Value> = (0..5_000)
            .map(|n| (json!([format!("S{n}"), "sell"]).to_string(), entry.clone()))
            .collect();
        let sides = restarted(&json!({ "holds": { "main": many } }));
        assert_eq!((sides.len(), sides.record.len()), (MAX_SIDES, MAX_SIDES));
        for bad in [
            json!(1),
            json!({ "at": "1", "held": true, "ids": [] }),
            json!({ "at": 1, "held": "yes", "ids": [] }),
        ] {
            assert!(restarted(&copy(bad.clone())).is_empty(), "{bad}");
        }
        assert_eq!(restarted(&copy(entry)).len(), 1, "control");
    }

    // a stop split into many lots returns more ids than a copy may carry: its side stays held
    #[test]
    fn a_hold_whose_ids_break_the_bounds_is_restored_without_them() {
        let lots: Vec<String> = (0..=MAX_IDS).map(|n| n.to_string()).collect();
        let lots: Vec<&str> = lots.iter().map(String::as_str).collect();
        let mut sides = HeldSides::default();
        held(&mut sides, "BTCUSDT", &lots, 1.0);
        let mut records = vec![sides.record("main").unwrap()];
        for ids in [json!(null), json!([1]), json!(["x".repeat(MAX_TEXT + 1)])] {
            records.push(copy(json!({ "at": 1, "held": true, "ids": ids })));
        }
        for record in records {
            let restored = restarted(&record);
            assert_eq!(restored.len(), 1, "{record}");
            assert!(restored[&side_key("BTCUSDT", SELL)].ids.is_empty());
        }
    }

    /// One entry on BTCUSDT's sell side, as another box wrote it.
    fn other_box(at: f64, held: bool, ids: &[&str]) -> Value {
        copy(json!({ "at": at, "held": held, "ids": ids }))
    }

    // two boxes each hold a placement of one side: neither's ids may end the other's hold
    #[test]
    fn a_later_hold_of_another_placement_leaves_the_side_held_without_ids() {
        let key = side_key("BTCUSDT", SELL);
        for own in [&["old"][..], &[]] {
            let mut sides = HeldSides::default();
            held(&mut sides, "BTCUSDT", own, 1_000.0);
            sides
                .values_mut()
                .for_each(|hold| hold.write = super::super::Pending::Place { filled: true });
            let changes = sides.changes();
            let idless = sides.restore(&other_box(3_000.0, true, &["new"]), "main", NOW);
            assert_eq!(idless, !own.is_empty(), "reported once it loses its ids");
            assert!(sides[&key].ids.is_empty(), "{own:?}");
            assert!(
                matches!(
                    sides[&key].write,
                    super::super::Pending::Place { filled: false }
                ),
                "the old placement's fill proves nothing now"
            );
            assert_eq!(sides[&key].restored, Some(3_000.0));
            assert!(sides.changes() > changes, "clients hear it");
            let saved = sides.record("main").unwrap();
            let mut storage = restarted(&other_box(3_000.0, true, &["new"]));
            storage.restore(&saved, "main", NOW);
            assert!(storage[&key].ids.is_empty(), "{saved}");

            // the two boxes settle on one state rather than answering each other for ever
            let answer = storage.record("main").unwrap();
            sides.restore(&answer, "main", NOW);
            let settled = (sides.changes(), storage.changes());
            for _ in 0..3 {
                storage.restore(&sides.record("main").unwrap(), "main", NOW);
                sides.restore(&storage.record("main").unwrap(), "main", NOW);
            }
            assert_eq!((sides.changes(), storage.changes()), settled);
        }
    }

    #[test]
    fn a_later_copy_of_the_same_placement_keeps_its_ids_and_first_time() {
        let mut sides = HeldSides::default();
        held(&mut sides, "BTCUSDT", &["1"], 1_000.0);
        let changes = sides.changes();
        sides.restore(&other_box(3_000.0, true, &["1"]), "main", NOW);
        let hold = &sides[&side_key("BTCUSDT", SELL)];
        assert_eq!((&hold.ids, hold.restored), (&ids(&["1"]), Some(1_000.0)));
        assert_eq!(sides.changes(), changes);
        sides.restore(&other_box(4_000.0, true, &["1"]), "main", NOW);
        let hold = &sides[&side_key("BTCUSDT", SELL)];
        assert_eq!(hold.restored, Some(1_000.0), "however often it comes back");
    }

    // #4464 CodeRabbit: a pending cancel or amend that meets another box's later placement keeps
    // the side held while the cancelled stop is still live, rather than settling with no targets,
    // and a tag of the old placement no longer settles the side. The control is the same hold with
    // no conflicting placement, whose cancel settles once its stop is gone.
    #[test]
    fn a_conflicting_placement_turns_a_pending_change_into_an_uncorrelated_hold() {
        let key = side_key("BTCUSDT", SELL);
        let mut store = super::super::tests::long_store();
        store.orders.push(super::super::tests::resting_stop("old"));
        let writes = [
            super::super::Pending::Cancel,
            super::super::Pending::Amend {
                price: Some(58_000.0),
                amount: None,
            },
        ];
        for write in writes {
            let mut sides = HeldSides::default();
            let mut hold = Unresolved::of("BTCUSDT", SELL, ids(&["old"]), write);
            hold.tag = Some("tsasltagged".into());
            sides.hold(key.clone(), hold, 1_000.0);
            assert!(
                sides[&key]
                    .reconciled(&store, crate::resident_auto_stop::OrderCoverage::Current)
                    .is_none(),
                "control: its stop is still live"
            );
            sides.restore(&other_box(3_000.0, true, &["new"]), "main", NOW);
            let merged = &sides[&key];
            assert!(merged.ids.is_empty() && merged.tag.is_none());
            assert!(matches!(
                merged.write,
                super::super::Pending::Place { filled: false }
            ));
            assert!(
                merged
                    .reconciled(&store, crate::resident_auto_stop::OrderCoverage::Current)
                    .is_none(),
                "the cancelled stop is still live: the side stays held"
            );
        }
        let mut control = HeldSides::default();
        control.hold(
            key.clone(),
            Unresolved::of(
                "BTCUSDT",
                SELL,
                ids(&["old"]),
                super::super::Pending::Cancel,
            ),
            1_000.0,
        );
        let mut gone = super::super::tests::long_store();
        gone.orders.clear();
        assert!(matches!(
            control[&key].reconciled(&gone, crate::resident_auto_stop::OrderCoverage::Current),
            Some(super::super::Reconciled::Ended)
        ));
    }

    // #4464 CodeRabbit: two id-less holds of one side may be different placements, so a tagged
    // local placement's row alone no longer settles the side once another box's later id-less
    // hold meets it
    #[test]
    fn a_later_idless_hold_drops_a_local_placements_tag() {
        let key = side_key("BTCUSDT", SELL);
        let mut sides = HeldSides::default();
        sides.hold(
            key.clone(),
            Unresolved::placed(
                "BTCUSDT",
                SELL,
                BTreeSet::new(),
                Some("tsasltagged".into()),
                1.0,
            ),
            1_000.0,
        );
        sides.restore(&other_box(3_000.0, true, &[]), "main", NOW);
        let merged = &sides[&key];
        assert!(merged.tag.is_none());
        assert_eq!(merged.restored, Some(3_000.0));
    }

    // TEAL-1087: a second stop may open a position on Coinbase US futures, so there a read that does not
    // show the first never frees the side; only the side being flat does
    #[test]
    fn an_unlisted_stop_frees_its_side_only_where_reduce_only_is_enforced() {
        for (venue, symbol, frees) in [
            ("hyperliquid", "BTC", true),
            ("bitrue", "BTCUSDT", true),
            ("coinbase", "BTC-PERP-INTX", true),
            ("coinbase", "BIT-26DEC26-CDE", false),
        ] {
            let mut store = super::super::tests::long_store();
            store.venue = venue.into();
            store.orders.clear();
            store.positions[0].symbol = symbol.into();
            let key = side_key(symbol, SELL);
            let mut sides = HeldSides::default();
            let mut placed = Unresolved::placed(symbol, SELL, ids(&["new"]), None, 1.0);
            placed.since = 1_000.0;
            sides.hold(key.clone(), placed, 1_000.0);
            store.account_orders_read_at = Some(10_999.0);
            sides.end_unlisted(11_000.0, &store);
            assert!(sides.contains_key(&key), "{venue} {symbol}: asked too soon");
            store.account_orders_read_at = Some(11_000.0);
            sides.end_unlisted(11_000.0, &store);
            assert_eq!(sides.contains_key(&key), !frees, "{venue} {symbol}");
            store.positions[0].contracts = 0.0;
            store.positions[0].notional = 0.0;
            sides.end_unlisted(12_000.0, &store);
            assert!(!sides.contains_key(&key), "{venue} {symbol}: flat");
        }
    }

    // re-dated past the release, ids could claim a stop the trader took before it
    #[test]
    fn a_hold_kept_past_another_boxs_release_is_recorded_without_ids() {
        let mut sides = HeldSides::default();
        held(&mut sides, "BTCUSDT", &["1"], 1_000.0);
        let changes = sides.changes();
        sides.restore(&other_box(3_000.0, false, &[]), "main", NOW);
        assert!(sides.changes() > changes, "clients hear it");
        assert_eq!(sides[&side_key("BTCUSDT", SELL)].ids, ids(&["1"]));
        let elsewhere = restarted(&sides.record("main").unwrap());
        assert!(elsewhere[&side_key("BTCUSDT", SELL)].ids.is_empty());
    }

    #[test]
    fn an_oversized_copy_keeps_its_held_sides_over_later_released_ones() {
        let mut many: serde_json::Map<String, Value> = (0..2 * MAX_SIDES)
            .map(|n| {
                let key = json!([format!("S{n}"), "sell"]).to_string();
                (key, json!({ "at": 10 + n, "held": false, "ids": [] }))
            })
            .collect();
        let live = json!(["LIVE", "sell"]).to_string();
        many.insert(live, json!({ "at": 1, "held": true, "ids": ["1"] }));
        let sides = restarted(&json!({ "holds": { "main": many } }));
        assert_eq!(sides.len(), 1);
        assert_eq!(sides[&side_key("LIVE", SELL)].ids, ids(&["1"]));
        assert_eq!(sides.record.len(), MAX_SIDES);
        assert!(
            sides
                .record
                .contains_key(&(format!("S{}", 2 * MAX_SIDES - 1), "sell"))
        );
        assert!(!sides.record.contains_key(&("S0".into(), "sell")));
    }

    // many small copies cannot add up past the cap, and the box's own placements still hold
    #[test]
    fn repeated_copies_never_hold_more_sides_than_the_cap() {
        let mut sides = HeldSides::default();
        for n in 0..(2 * MAX_SIDES) {
            let key = json!([format!("S{n}"), "sell"]).to_string();
            let entry = json!({ "at": n, "held": true, "ids": [] });
            sides.restore(&json!({ "holds": { "main": { key: entry } } }), "main", NOW);
        }
        assert_eq!((sides.len(), sides.record.len()), (MAX_SIDES, MAX_SIDES));
        held(&mut sides, "OWN", &["1"], NOW);
        assert!(sides.contains_key(&side_key("OWN", SELL)));
        assert!(sides.record.contains_key(&("OWN".to_owned(), "sell")));
    }

    #[test]
    fn a_restore_says_when_it_held_a_side_with_no_ids() {
        let mut sides = HeldSides::default();
        let with = |ids: Value| copy(json!({ "at": 1, "held": true, "ids": ids }));
        assert!(!sides.restore(&with(json!(["1"])), "main", NOW));
        let mut sides = HeldSides::default();
        assert!(sides.restore(&with(json!([])), "main", NOW));
        assert!(
            !sides.restore(&with(json!([])), "main", NOW),
            "once: the side is already held"
        );
    }

    // TEAL-1071: what is known of the open trades is wanted as long.
    #[test]
    fn open_trades_outlive_their_accounts_for_a_retention_period() {
        let mut state = safe_cex_enforced_risk::host::state::AutoStopState::new(
            safe_cex_enforced_risk::settings::with_enforced_risk_defaults(&json!({})),
            &json!(null),
            &json!({ "main": { "BTCUSDT": { "long": {
                "value": 25.0, "from": { "kind": "amount", "value": 100 },
            } } } }),
            &json!({}),
        );
        let view = safe_cex_enforced_risk::host::closed_trade::TradesView {
            positions: &[],
            positions_loaded: true,
            positions_cover: &|_| false,
            positions_stale: false,
            balance_loaded: true,
            live: true,
            positions_requested_at: None,
            positions_undated: 0,
            has_market: &|_| true,
        };
        state.follow_closed_trades("main", None, &view, NOW);
        let mut sides = HeldSides::default();
        sides.keep_trades(state.trade_memory(), NOW);
        assert!(!sides.idle(NOW + CONFIRMED_FOR_MS));
        assert!(sides.idle(NOW + CONFIRMED_FOR_MS + 1.0));
        sides.keep_trades(TradeMemory::default(), NOW);
        assert!(sides.idle(NOW), "none is left");
    }

    fn scoped(id: &str, at: f64) -> ScopedStop {
        ScopedStop {
            id: id.into(),
            symbol: "BTCUSDT".into(),
            side: super::super::PositionSide::Long,
            at,
        }
    }

    // #4464 review A3/A5: two residents sharing an entry merge their confirmed stops (neither
    // drops the other's), an authoritative read keeps only the stops it lists, and the entry
    // stays wanted for a retention period after its last confirmation.
    #[test]
    fn confirmed_stops_merge_and_outlive_their_accounts_for_a_retention_period() {
        let mut sides = HeldSides::default();
        assert!(sides.idle(NOW), "control: nothing held or confirmed");
        sides.keep_confirmed([scoped("a", 1.0)], None, NOW);
        sides.keep_confirmed([scoped("b", 2.0)], None, NOW);
        let ids = |sides: &HeldSides| -> Vec<String> {
            sides.confirmed().into_iter().map(|stop| stop.id).collect()
        };
        assert_eq!(ids(&sides), ["a", "b"]);
        sides.keep_confirmed([], Some(&BTreeSet::from(["b"])), NOW);
        assert_eq!(ids(&sides), ["b"], "a is no longer listed");
        assert!(!sides.idle(NOW + CONFIRMED_FOR_MS));
        assert!(sides.idle(NOW + CONFIRMED_FOR_MS + 1.0));
    }

    // TEAL-656: a newly confirmed stop is a change to publish, its removal or a repeat is not, and
    // the record names it with or without a hold beside it.
    #[test]
    fn the_record_names_confirmed_stops_and_counts_each_new_one_once() {
        let mut sides = HeldSides::default();
        assert_eq!(sides.record("main"), None);
        sides.keep_confirmed([scoped("a", 1.0)], None, NOW);
        assert_eq!(
            sides.record("main"),
            Some(json!({ "ids": { "main": { "a": 1.0 } } }))
        );
        let once = sides.changes();
        assert_ne!(once, 0);
        sides.keep_confirmed([scoped("a", 2.0)], None, NOW);
        assert_eq!(sides.changes(), once, "the same stop");
        held(&mut sides, "BTCUSDT", &["b"], NOW);
        let with_hold = sides.record("main").unwrap();
        assert_eq!(with_hold["ids"]["main"], json!({ "a": 2.0 }));
        assert_eq!(with_hold["holds"]["main"].as_object().unwrap().len(), 1);
        let before = sides.changes();
        sides.keep_confirmed([], Some(&BTreeSet::new()), NOW);
        assert_eq!(sides.changes(), before, "none is left to name");
        assert!(sides.record("main").unwrap().get("ids").is_none());
    }

    // #4464 CodeRabbit: one id confirmed on two symbols is two stops, so a rebuilt account's
    // resident takes on both; the same stop confirmed again is still one
    #[test]
    fn confirmed_stops_sharing_an_id_on_two_symbols_are_both_kept() {
        let mut sides = HeldSides::default();
        let elsewhere = ScopedStop {
            symbol: "ETHUSDT".into(),
            ..scoped("77", 2.0)
        };
        sides.keep_confirmed([scoped("77", 1.0), elsewhere], None, NOW);
        sides.keep_confirmed([scoped("77", 3.0)], None, NOW);
        let kept: Vec<(String, f64)> = sides
            .confirmed()
            .into_iter()
            .map(|stop| (stop.symbol, stop.at))
            .collect();
        assert_eq!(kept, [("BTCUSDT".into(), 3.0), ("ETHUSDT".into(), 2.0)]);
    }
}
