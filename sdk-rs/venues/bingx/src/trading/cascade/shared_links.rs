//! The bracket links every tab of an account keeps in one record (TEAL-501).
//! Each engine merges the stored record in before writing it back, so the record
//! is a union: brackets by their stem, removals as tombstones that outlive a late
//! writer, and a pending leg by the higher revision. Output is sorted, so tabs
//! that know the same links write the same bytes.
use super::*;

/// Tombstones kept; past this the oldest go. A tab that then writes such a
/// bracket back removes it again itself, once its own order list shows it closed.
const REMOVED_CAP: usize = 1024;

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(in crate::trading) struct Record {
    pub(in crate::trading) links: LinkState,
    /// When each bracket (stem) or unlinked order was first known, for its age.
    at: Vec<(String, f64)>,
    /// How often each leg client became or stopped being pending.
    revisions: Vec<(String, u32)>,
    /// Brackets no longer kept: when first known, and whether one was dropped
    /// for room without being known closed.
    removed: Vec<(String, f64, bool)>,
}

impl Record {
    /// A record from before tabs shared one: links alone.
    pub(in crate::trading) fn from_links(links: LinkState) -> Self {
        Self {
            links,
            ..Self::default()
        }
    }
    pub(in crate::trading) fn bounded(&self) -> bool {
        self.links.bounded()
            && self.at.len() <= 2 * Links::CAP
            && self.revisions.len() <= 2 * Links::CAP
            && self.removed.len() <= REMOVED_CAP
    }
    pub(in crate::trading) fn valid(&self) -> bool {
        self.bounded()
            && self.links.valid()
            && self.revisions.iter().all(|(client, _)| leg_link(client))
            && self
                .at
                .iter()
                .map(|(key, at)| (key, at))
                .chain(self.removed.iter().map(|(key, at, _)| (key, at)))
                .all(|(key, at)| !key.is_empty() && at.is_finite())
    }
}

/// What one engine knows about the shared record beside its live links.
#[derive(Default)]
pub(super) struct Shared {
    /// The last frame that listed each placed order, or the first after it was known.
    marks: HashMap<String, f64>,
    /// Placed orders known filled, cancelled or no longer at BingX.
    closed: HashSet<String>,
    at: HashMap<String, f64>,
    revisions: HashMap<String, u32>,
    /// The pending clients the last export or merge left, to revise on a change.
    pending: HashSet<String>,
    removed: HashMap<String, (f64, bool)>,
}

/// The bracket a placed row belongs to: its stem, or the order alone once its link is unknown.
fn bracket<'a>(id: &'a str, client: Option<&'a str>) -> &'a str {
    client.map_or(id, |client| &client[..STEM_LEN])
}

impl Links {
    /// Note which placed orders the store shows open or closed. An order missing
    /// from it is left as it was: only [`Links::observe`] may call it closed.
    fn note_statuses(&mut self, store: &safe_cex_engine::Store) {
        let ids: HashSet<&str> = self.placed.iter().map(|(id, _)| id.as_str()).collect();
        self.shared.marks.retain(|id, _| ids.contains(id.as_str()));
        self.shared.closed.retain(|id| ids.contains(id.as_str()));
        for (id, client) in &self.placed {
            self.shared
                .at
                .entry(bracket(id, client.as_deref()).to_owned())
                .or_insert(store.clock());
            match store.order(id).map(|order| order.status) {
                Some(OrderStatus::Closed | OrderStatus::Canceled) => {
                    self.shared.closed.insert(id.clone());
                }
                Some(_) => {
                    self.shared.closed.remove(id);
                }
                None => {}
            }
        }
    }

    /// As a source frame is applied: an order missing from the store is closed
    /// once `listed`, the send time of a complete account order read, is after a
    /// frame that found this engine knowing the order. Only here, since the
    /// store's clock lags between frames (an HTTP reply does not move it).
    pub(in crate::trading) fn observe(
        &mut self,
        store: &safe_cex_engine::Store,
        listed: Option<f64>,
    ) {
        self.note_statuses(store);
        let now = store.clock();
        let loaded = store.loaded();
        for (id, _) in &self.placed {
            if store.order(id).is_some() {
                self.shared.marks.insert(id.clone(), now);
                continue;
            }
            let mark = *self.shared.marks.entry(id.clone()).or_insert(now);
            if loaded.orders && !loaded.orders_stale && listed.is_some_and(|at| at > mark) {
                self.shared.closed.insert(id.clone());
            }
        }
    }

    /// Whether a bracket's entry and every leg its entry names are known closed.
    /// An order whose link is unknown stands alone.
    fn bracket_closed(&self, key: &str, pending: &HashSet<String>) -> bool {
        let rows: Vec<_> = self
            .placed
            .iter()
            .filter(|(id, client)| bracket(id, client.as_deref()) == key)
            .collect();
        if rows.is_empty() || rows.iter().any(|(id, _)| !self.shared.closed.contains(id)) {
            return false;
        }
        if rows.iter().all(|(_, client)| client.is_none()) {
            return true;
        }
        let legs = rows
            .iter()
            .find_map(|(_, client)| entry_link(client.as_deref()));
        legs.is_some_and(|(stem, legs)| {
            legs.iter().all(|leg| {
                let mark = if *leg == OrderType::StopLoss {
                    's'
                } else {
                    't'
                };
                let client = format!("{stem}{mark}");
                !pending.contains(&client)
                    && rows
                        .iter()
                        .any(|(_, known)| known.as_deref() == Some(client.as_str()))
            })
        })
    }

    /// Make room for one more placed row: a closed bracket, else a row of the
    /// oldest, whose bracket the shared record then names as dropped while open.
    pub(super) fn evict_one(&mut self) {
        let mut judged: HashMap<&str, bool> = HashMap::new();
        let closed = self.placed.iter().find_map(|(id, client)| {
            let key = bracket(id, client.as_deref());
            let closed = *judged
                .entry(key)
                .or_insert_with(|| self.bracket_closed(key, &self.pending));
            closed.then(|| key.to_owned())
        });
        // Whole: one row of it left behind would no longer read as closed.
        if let Some(key) = closed {
            self.drop_closed(&key);
            self.placed
                .retain(|(id, client)| bracket(id, client.as_deref()) != key);
            return;
        }
        let at = |(id, client): &(String, Option<String>)| {
            let known = self.shared.at.get(bracket(id, client.as_deref()));
            known.copied().unwrap_or(f64::INFINITY)
        };
        let oldest = (0..self.placed.len())
            .min_by(|a, b| at(&self.placed[*a]).total_cmp(&at(&self.placed[*b])));
        if let Some((id, client)) = oldest.and_then(|index| self.placed.remove(index)) {
            self.incomplete = true;
            self.drop_open(bracket(&id, client.as_deref()));
        }
    }

    fn drop_closed(&mut self, key: &str) {
        let at = self.shared.at.get(key).copied().unwrap_or_default();
        self.shared
            .removed
            .entry(key.to_owned())
            .or_insert((at, false));
    }

    fn drop_open(&mut self, key: &str) {
        let at = self.shared.at.get(key).copied().unwrap_or_default();
        self.shared
            .removed
            .entry(key.to_owned())
            .or_insert((at, true));
    }

    /// Brackets dropped for room that were not known closed.
    pub(in crate::trading) fn dropped_open(&self) -> u32 {
        self.shared
            .removed
            .values()
            .filter(|(_, open)| *open)
            .count() as u32
    }

    /// The record this account's engines share (`Engine::export_restart_state`).
    /// A bracket leaves it only once its entry and its legs are known closed.
    /// `None` for a session that lost pending evidence: it writes nothing.
    pub(in crate::trading) fn export_shared(
        &mut self,
        jobs: &HashMap<CommandId, Run>,
        store: &safe_cex_engine::Store,
    ) -> Option<Record> {
        self.note_statuses(store);
        let mut links = self.snapshot(jobs);
        if links.pending_incomplete {
            return None;
        }
        links.incomplete = false;
        let pending: HashSet<String> = links.pending.iter().cloned().collect();
        let keys: HashSet<&str> = links
            .placed
            .iter()
            .map(|(id, client)| bracket(id, client.as_deref()))
            .collect();
        for key in keys {
            if !self.shared.removed.contains_key(key) && self.bracket_closed(key, &pending) {
                self.drop_closed(key);
            }
        }
        for client in pending.symmetric_difference(&self.shared.pending) {
            let revision = self.shared.revisions.entry(client.clone()).or_default();
            *revision = revision.saturating_add(1);
        }
        self.shared.pending = pending;
        let mut removed: Vec<_> = self
            .shared
            .removed
            .iter()
            .map(|(key, (at, open))| (key.clone(), *at, *open))
            .collect();
        removed.sort_unstable_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        // An evicted tombstone's own bracket still stays out of this record.
        self.drop_removed(&mut links);
        removed.drain(..removed.len().saturating_sub(REMOVED_CAP));

        let kept: HashSet<&str> = links
            .placed
            .iter()
            .map(|(id, client)| bracket(id, client.as_deref()))
            .chain(links.pending.iter().map(|client| &client[..STEM_LEN]))
            .collect();
        self.shared.revisions.retain(|client, _| {
            kept.contains(&client[..STEM_LEN]) || self.shared.pending.contains(client)
        });
        let mut at: Vec<_> = self
            .shared
            .at
            .iter()
            .filter(|(key, _)| kept.contains(key.as_str()))
            .map(|(key, at)| (key.clone(), *at))
            .collect();
        at.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let mut revisions: Vec<_> = self
            .shared
            .revisions
            .iter()
            .filter(|(client, _)| kept.contains(&client[..STEM_LEN]))
            .map(|(client, revision)| (client.clone(), *revision))
            .collect();
        revisions.sort_unstable();
        let age = |row: &(String, Option<String>)| {
            let key = bracket(&row.0, row.1.as_deref());
            self.shared.at.get(key).copied().unwrap_or_default()
        };
        links
            .placed
            .sort_unstable_by(|a, b| age(a).total_cmp(&age(b)).then_with(|| a.0.cmp(&b.0)));
        let live: HashSet<&str> = self
            .placed
            .iter()
            .map(|(id, client)| bracket(id, client.as_deref()))
            .chain(self.shared.removed.keys().map(String::as_str))
            .chain(self.shared.pending.iter().map(|client| &client[..STEM_LEN]))
            .collect();
        self.shared.at.retain(|key, _| live.contains(key.as_str()));
        Some(Record {
            links,
            at,
            revisions,
            removed,
        })
    }

    /// Keep removed brackets, and what only they used, out of `links`.
    fn drop_removed(&self, links: &mut LinkState) {
        let kept = |key: &str| !self.shared.removed.contains_key(key);
        links
            .placed
            .retain(|(id, client)| kept(bracket(id, client.as_deref())));
        links.pending.retain(|client| kept(&client[..STEM_LEN]));
        let active: HashSet<&str> = links
            .placed
            .iter()
            .filter_map(|(_, client)| client.as_deref())
            .chain(links.pending.iter().map(String::as_str))
            .collect();
        links
            .superseded
            .retain(|(_, _, client)| active.contains(client.as_str()));
        links
            .scopes
            .retain(|(client, _)| active.contains(client.as_str()));
    }

    /// Take in the record other engines of this account wrote, through the merge
    /// a handoff uses. What was removed there stays removed; live links here stay.
    pub(in crate::trading) fn merge_shared(&mut self, record: Record) -> Result<(), Refusal> {
        if record.links.pending_incomplete {
            return Err(Refusal::LostEvidence);
        }
        let Record {
            mut links,
            at,
            revisions,
            removed,
        } = record;
        links.incomplete = false;
        for (key, at, open) in removed {
            let known = self.shared.removed.entry(key).or_insert((at, open));
            *known = (known.0.min(at), known.1 && open);
        }
        for (key, at) in at {
            let known = self.shared.at.entry(key).or_insert(at);
            *known = known.min(at);
        }
        self.drop_removed(&mut links);

        // A pending leg settles, or becomes pending, by the later revision; a tie keeps it.
        let theirs: HashMap<String, u32> = revisions.into_iter().collect();
        let clients: HashSet<String> = theirs.keys().chain(&links.pending).cloned().collect();
        for client in clients {
            let own = self
                .shared
                .revisions
                .get(&client)
                .copied()
                .unwrap_or_default();
            let their = theirs.get(&client).copied().unwrap_or_default();
            let pending = links.pending.contains(&client);
            if their < own {
                links.pending.retain(|known| *known != client);
                continue;
            }
            if pending {
                self.shared.pending.insert(client.clone());
            } else if their > own {
                self.pending.remove(&client);
                self.shared.pending.remove(&client);
            }
            if their > 0 {
                self.shared.revisions.insert(client, their);
            }
        }
        self.fit(&mut links);
        self.import(links);
        Ok(())
    }

    /// Bound the union of both sides to the cap: closed brackets go first, then the oldest.
    fn fit(&mut self, links: &mut LinkState) {
        loop {
            let own: HashSet<&str> = self.placed.iter().map(|(id, _)| id.as_str()).collect();
            let extra = links
                .placed
                .iter()
                .filter(|(id, _)| !own.contains(id.as_str()))
                .count();
            if self.placed.len() + extra <= Self::CAP {
                return;
            }
            let keys: HashSet<&str> = self
                .placed
                .iter()
                .chain(&links.placed)
                .map(|(id, client)| bracket(id, client.as_deref()))
                .collect();
            let gone = |key: &str| {
                self.shared.removed.contains_key(key) || self.bracket_closed(key, &self.pending)
            };
            let at = |key: &str| self.shared.at.get(key).copied().unwrap_or(f64::INFINITY);
            let Some(victim) = keys
                .into_iter()
                .min_by(|a, b| {
                    gone(b)
                        .cmp(&gone(a))
                        .then_with(|| at(a).total_cmp(&at(b)))
                        .then_with(|| a.cmp(b))
                })
                .map(str::to_owned)
            else {
                return;
            };
            if gone(&victim) {
                self.drop_closed(&victim);
            } else {
                self.drop_open(&victim);
                self.incomplete |= self
                    .placed
                    .iter()
                    .any(|(id, client)| bracket(id, client.as_deref()) == victim);
            }
            let kept =
                |(id, client): &(String, Option<String>)| bracket(id, client.as_deref()) != victim;
            self.placed.retain(kept);
            links.placed.retain(kept);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(index: usize) -> String {
        format!("tslk{index:032x}es")
    }
    fn leg(index: usize) -> String {
        format!("tslk{index:032x}s")
    }
    /// `count` one-leg brackets, each first known a millisecond after the last.
    fn filled(count: usize) -> Links {
        let mut links = Links::default();
        for index in 0..count {
            links.remember(&format!("e{index}"), Some(&entry(index)));
            links.remember(&format!("s{index}"), Some(&leg(index)));
            let stem = entry(index)[..STEM_LEN].to_owned();
            links.shared.at.insert(stem, index as f64);
        }
        links
    }

    #[test]
    fn room_is_made_from_closed_brackets_before_the_oldest_open_one() {
        let count = Links::CAP / 2;
        let mut links = filled(count);
        links
            .shared
            .closed
            .extend(["e5".to_owned(), "s5".to_owned()]);
        // Only its entry closed: still a bracket with a leg that may be open.
        links.shared.closed.insert("e0".to_owned());
        links.remember("new-entry", Some(&entry(count)));
        links.remember("new-leg", Some(&leg(count)));
        assert_eq!((links.get("e5"), links.get("s5")), (None, None));
        assert!(links.get("e0").is_some() && links.get("s0").is_some());
        assert!(!links.incomplete);
        assert_eq!(links.dropped_open(), 0);
        assert!(!links.may_have_legs("e5"));

        links.remember("newer-entry", Some(&entry(count + 1)));
        assert_eq!(links.get("e0"), None);
        assert!(links.incomplete);
        assert_eq!(links.dropped_open(), 1);
        links.remember("newer-leg", Some(&leg(count + 1)));
        assert_eq!(links.dropped_open(), 1, "one bracket, counted once");
    }

    #[test]
    fn a_full_merge_keeps_the_newest_brackets_of_both_tabs() {
        let count = Links::CAP / 2;
        let store = safe_cex_engine::Store::default();
        let jobs = HashMap::new();
        let mut old = filled(count);
        let mut new = Links::default();
        for index in [count, count + 1] {
            new.remember(&format!("e{index}"), Some(&entry(index)));
            new.remember(&format!("s{index}"), Some(&leg(index)));
            let stem = entry(index)[..STEM_LEN].to_owned();
            new.shared.at.insert(stem, index as f64);
        }
        old.merge_shared(new.export_shared(&jobs, &store).unwrap())
            .unwrap();
        assert!(old.get(&format!("s{count}")).is_some());
        assert_eq!((old.get("s0"), old.get("s1")), (None, None));
        assert!(old.get("s2").is_some());
        assert_eq!(old.dropped_open(), 2);
        // The other tab drops the same two, and both then write the same record.
        let merged = old.export_shared(&jobs, &store).unwrap();
        assert!(merged.valid());
        let bytes = serde_json::to_vec(&merged).unwrap();
        new.merge_shared(merged).unwrap();
        assert_eq!(new.dropped_open(), 2);
        // Its own record never held them, yet an order may still have their TP/SL.
        assert!(!new.incomplete && new.may_have_legs("e0"));
        let again = new.export_shared(&jobs, &store).unwrap();
        assert_eq!(serde_json::to_vec(&again).unwrap(), bytes);
    }

    #[test]
    fn tombstones_stay_bounded() {
        let mut links = Links::default();
        for index in 0..REMOVED_CAP + 5 {
            links
                .shared
                .removed
                .insert(format!("order-{index}"), (index as f64, false));
        }
        let store = safe_cex_engine::Store::default();
        let record = links.export_shared(&HashMap::new(), &store).unwrap();
        assert!(record.valid());
        assert_eq!(record.removed.len(), REMOVED_CAP);
        assert_eq!(record.removed[0].0, "order-5");
    }
}
