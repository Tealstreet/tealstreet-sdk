//! TEAL-875: the resident's held placements in the TEAL-648 ownership record
//! (`trade.enforcedRiskAutoStopOwned`), so a resident built after a box restart or a move restores
//! them from the policy a client delivers rather than placing a second stop beside one that may
//! rest. Two maps join the record's, merged like them (account -> key -> epoch ms, later time
//! wins): `held` and `unheld`. A key is held while its `held` time is later than its `unheld` one.
//! Only the symbol, side and venue ids are recorded, never key material.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Deref;

use serde_json::{Value, json};

use super::{Unresolved, engine, side_key};

/// The record's cap per account and map (TS `MAX_RECORDED_PER_ACCOUNT`).
const MAX_RECORDED: usize = 200;

/// The account's held sides, by `side_key`, with the record of them the box keeps and publishes.
#[derive(Default)]
pub struct HeldSides {
    sides: BTreeMap<String, Unresolved>,
    held: BTreeMap<String, f64>,
    unheld: BTreeMap<String, f64>,
    /// Bumped on every change of `held` or `unheld`, so the resident republishes.
    changes: u64,
}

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

/// A hold's record key: `[symbol, side, [ids]]` as JSON, so symbols and ids need no escaping.
pub(super) fn record_key(symbol: &str, side: engine::OrderSide, ids: &BTreeSet<String>) -> String {
    serde_json::to_string(&(symbol, side_word(side), ids)).unwrap_or_default()
}

fn parse_key(key: &str) -> Option<(String, engine::OrderSide, BTreeSet<String>)> {
    let (symbol, side, ids): (String, String, BTreeSet<String>) = serde_json::from_str(key).ok()?;
    let side = match side.as_str() {
        "buy" => engine::OrderSide::Buy,
        "sell" => engine::OrderSide::Sell,
        _ => return None,
    };
    Some((symbol, side, ids))
}

/// One account's times from a stored map member; anything unreadable is empty.
fn account_times(record: &Value, map: &str, account: &str) -> BTreeMap<String, f64> {
    record[map][account]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(key, at)| Some((key.clone(), at.as_f64().filter(|at| at.is_finite())?)))
        .collect()
}

fn merge_into(into: &mut BTreeMap<String, f64>, from: BTreeMap<String, f64>) {
    for (key, at) in from {
        let kept = into.entry(key).or_insert(at);
        *kept = kept.max(at);
    }
}

/// The newest `MAX_RECORDED`, as the record's other maps keep them.
fn newest(times: &BTreeMap<String, f64>) -> BTreeMap<String, f64> {
    let mut entries: Vec<(&String, &f64)> = times.iter().collect();
    entries.sort_by(|(a, x), (b, y)| y.total_cmp(x).then_with(|| a.cmp(b)));
    entries
        .into_iter()
        .take(MAX_RECORDED)
        .map(|(key, at)| (key.clone(), *at))
        .collect()
}

impl HeldSides {
    fn is_held(&self, key: &str) -> bool {
        self.held
            .get(key)
            .is_some_and(|at| self.unheld.get(key).is_none_or(|released| at > released))
    }

    /// Records `key` held, strictly after any release of it, so the record never reads a hold
    /// and its release at one time.
    fn mark_held(&mut self, key: String, now: f64) {
        if self.is_held(&key) {
            return;
        }
        let at = self
            .unheld
            .get(&key)
            .map_or(now, |released| now.max(released + 1.0));
        self.held.insert(key, at);
        self.changed();
    }

    fn mark_released(&mut self, key: &str, now: f64) {
        let at = self.held.get(key).map_or(now, |held| now.max(held + 1.0));
        self.unheld.insert(key.to_owned(), at);
        self.changed();
    }

    fn changed(&mut self) {
        self.changes += 1;
        self.prune();
    }

    /// Keeps the box's record to the newest released entries: a held key is never dropped.
    fn prune(&mut self) {
        if self.held.len() <= MAX_RECORDED {
            return;
        }
        let mut released: Vec<(String, f64)> = self
            .held
            .iter()
            .filter(|(key, _)| !self.is_held(key))
            .map(|(key, at)| (key.clone(), *at))
            .collect();
        released.sort_by(|(_, x), (_, y)| x.total_cmp(y));
        let excess = self.held.len() - MAX_RECORDED;
        for (key, _) in released.into_iter().take(excess) {
            self.held.remove(&key);
            self.unheld.remove(&key);
        }
    }

    /// Holds `side` for `placement`; a different placement it replaces (a provisional hold
    /// answered with ids) is released in the record.
    pub(super) fn hold(&mut self, side: String, placement: Unresolved, now: f64) {
        let key = placement.record_key();
        if let Some(previous) = self.sides.get(&side).map(Unresolved::record_key)
            && previous != key
        {
            self.mark_released(&previous, now);
        }
        self.mark_held(key, now);
        self.sides.insert(side, placement);
    }

    /// Ends `side`'s hold, and every recorded hold of its symbol and side: a restore keeps only
    /// one of several.
    pub(super) fn release(&mut self, side: &str, now: f64) -> Option<Unresolved> {
        let placement = self.sides.remove(side)?;
        let live: Vec<String> = self
            .held
            .keys()
            .filter(|key| {
                self.is_held(key)
                    && parse_key(key).is_some_and(|(symbol, side, _)| {
                        symbol == placement.symbol && side == placement.side
                    })
            })
            .cloned()
            .collect();
        for key in live {
            self.mark_released(&key, now);
        }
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

    pub(super) fn values_mut(&mut self) -> impl Iterator<Item = &mut Unresolved> {
        self.sides.values_mut()
    }

    /// Merges a delivered ownership record's holds of `account` into the box's, then holds each
    /// side it records held that this box does not. The box's own releases are merged first, so
    /// a record saved before one never revives it.
    pub(super) fn restore(&mut self, owned: &Value, account: &str) {
        merge_into(&mut self.held, account_times(owned, "held", account));
        merge_into(&mut self.unheld, account_times(owned, "unheld", account));
        self.prune();
        let live: Vec<(String, f64)> = self
            .held
            .iter()
            .filter(|(key, _)| self.is_held(key))
            .map(|(key, at)| (key.clone(), *at))
            .collect();
        for (key, at) in live {
            let Some((symbol, side, ids)) = parse_key(&key) else {
                continue;
            };
            self.sides
                .entry(side_key(&symbol, side))
                .or_insert_with(|| Unresolved::restored(&symbol, side, ids, at));
        }
    }

    /// The record's change count, read to republish on a change.
    pub(super) fn changes(&self) -> u64 {
        self.changes
    }

    /// The record of `account`'s holds as the ownership record stores it, or None while empty.
    pub(super) fn record(&self, account: &str) -> Option<Value> {
        if self.held.is_empty() && self.unheld.is_empty() {
            return None;
        }
        Some(json!({
            "held": { account: newest(&self.held) },
            "unheld": { account: newest(&self.unheld) },
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(ids: &[&str]) -> BTreeSet<String> {
        ids.iter().map(|id| (*id).to_owned()).collect()
    }

    #[test]
    fn a_record_key_reads_back_whatever_its_symbol_and_ids_hold() {
        let key = record_key("A|B\",[]", engine::OrderSide::Sell, &ids(&["x,y", "]"]));
        assert_eq!(
            parse_key(&key),
            Some((
                "A|B\",[]".into(),
                engine::OrderSide::Sell,
                ids(&["x,y", "]"])
            ))
        );
        assert_eq!(parse_key("[\"A\",\"up\",[]]"), None, "an unknown side");
        assert_eq!(parse_key("nonsense"), None);
    }

    // a hold and its release in one millisecond still read in order, both ways round
    #[test]
    fn a_hold_and_its_release_in_one_millisecond_keep_their_order() {
        let mut sides = HeldSides::default();
        let placement = || Unresolved::new("BTCUSDT", engine::OrderSide::Sell, BTreeSet::new());
        sides.hold("s".into(), placement(), 5.0);
        sides.release("s", 5.0);
        let record = sides.record("main").unwrap();
        let mut restored = HeldSides::default();
        restored.restore(&record, "main");
        assert!(restored.is_empty(), "released after it was held: {record}");
        sides.hold("s".into(), placement(), 5.0);
        let record = sides.record("main").unwrap();
        let mut restored = HeldSides::default();
        restored.restore(&record, "main");
        assert_eq!(restored.len(), 1, "held again after its release: {record}");
    }

    #[test]
    fn another_accounts_holds_are_not_restored() {
        let mut sides = HeldSides::default();
        let placement = Unresolved::new("BTCUSDT", engine::OrderSide::Sell, ids(&["1"]));
        sides.hold("s".into(), placement, 1.0);
        let record = sides.record("main").unwrap();
        let mut other = HeldSides::default();
        other.restore(&record, "other");
        assert!(other.is_empty());
        let mut same = HeldSides::default();
        same.restore(&record, "main");
        assert_eq!(same.len(), 1, "control");
    }

    #[test]
    fn the_box_record_keeps_every_live_hold_past_its_cap() {
        let mut sides = HeldSides::default();
        let placement =
            |symbol: &str| Unresolved::new(symbol, engine::OrderSide::Sell, ids(&["1"]));
        sides.hold("live".into(), placement("LIVE"), 0.0);
        for n in 0..(MAX_RECORDED + 20) {
            let side = format!("s{n}");
            sides.hold(side.clone(), placement(&side), 1.0 + n as f64);
            sides.release(&side, 1.0 + n as f64);
        }
        assert!(sides.held.len() <= MAX_RECORDED);
        let mut restored = HeldSides::default();
        restored.restore(&sides.record("main").unwrap(), "main");
        assert_eq!(
            restored.keys().collect::<Vec<_>>(),
            [&side_key("LIVE", engine::OrderSide::Sell)]
        );
    }
}
