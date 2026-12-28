//! Entry-cancel TP/SL cascade (TEAL-19 option c, TEAL-179). BingX places attached
//! legs as standalone TRIGGER_MARKET orders, so a single-lot bracket shares one
//! client ID stem and cancelling its unfilled entry cancels them in the same command.
//! BingX keeps `clientOrderId` on LIMIT and MARKET orders only (ET2), so a leg is
//! found by the order ID it was placed with, or else by the symbol's open orders.
use super::*;
use safe_cex_engine::gone_order::OrderEnd;
use safe_cex_engine::restart_state::Refusal;

/// Every link starts here, and so can a plain `ts…` ID by chance (TEAL-1272): only
/// a full stem marks a link. Generated plain IDs are at most 23 characters.
const LINK_PREFIX: &str = "tslk";
/// `tslk` and 32 lowercase hex digits.
const STEM_LEN: usize = 36;
/// Current All Open Orders, conditional orders included.
const OPEN_ORDERS: &str = "/openApi/swap/v2/trade/openOrders";
/// Terminal text is budgeted (about 4 KB); past this the entries are listed instead.
const NOTE_BUDGET: usize = 3_500;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Link {
    /// A linked entry's own cancel or read-back.
    Entry(usize),
    /// One leg's read by its linked client ID, or its cancel.
    Leg(usize, OrderType),
    /// One symbol's open-orders read for entries with no known client ID (TEAL-196).
    Probe(usize),
}

/// A new bracket's stem; the entry appends `e` and its mark, each leg its own mark.
pub(super) fn bracket_stem(cx: &Cx<'_, Pending>) -> Result<String, String> {
    let mut bytes = [0u8; 16];
    cx.fill_entropy(&mut bytes)?;
    let mut stem = String::from(LINK_PREFIX);
    for byte in bytes {
        stem.push_str(&format!("{byte:02x}"));
    }
    Ok(stem)
}
/// The entry's last character names the legs it was placed with.
pub(super) fn entry_id(stem: &str, legs: &[OrderType]) -> String {
    let mark = match legs {
        [OrderType::StopLoss] => 's',
        [OrderType::TakeProfit] => 't',
        _ => 'b',
    };
    format!("{stem}e{mark}")
}
pub(super) fn leg_id(stem: &str, kind: OrderType) -> String {
    format!(
        "{stem}{}",
        if kind == OrderType::StopLoss {
            's'
        } else {
            't'
        }
    )
}
fn leg_name(kind: OrderType) -> &'static str {
    if kind == OrderType::StopLoss {
        "stop-loss"
    } else {
        "take-profit"
    }
}
pub(super) const RESERVED_TEXT: &str =
    "BingX client order ids starting with tslk and 32 hex digits are reserved for TP/SL links";
/// The stem and what follows it.
fn split_stem(id: &str) -> Option<(&str, &str)> {
    let (stem, tail) = id.split_at_checked(STEM_LEN)?;
    stem.strip_prefix(LINK_PREFIX)?
        .bytes()
        .all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
        .then_some((stem, tail))
}
/// A full stem, whatever follows: a link with a damaged mark is still no plain ID.
pub(super) fn reserved(id: &str) -> bool {
    split_stem(id).is_some()
}
/// A leg's link: the stem and its own mark.
fn leg_link(id: &str) -> bool {
    matches!(split_stem(id), Some((_, "s" | "t")))
}
/// A linked entry's stem and the legs it names.
fn entry_link(client: Option<&str>) -> Option<(&str, &'static [OrderType])> {
    let (stem, mark) = split_stem(client?)?;
    let legs: &'static [OrderType] = match mark {
        "es" => &[OrderType::StopLoss],
        "et" => &[OrderType::TakeProfit],
        "eb" => &[OrderType::StopLoss, OrderType::TakeProfit],
        _ => return None,
    };
    Some((stem, legs))
}
/// The links this client placed, by native ID: a store row whose update omitted
/// the client ID still finds its legs, and each leg is found by its native ID,
/// since BingX drops a TRIGGER_MARKET order's client ID. Bounded to the last 256
/// brackets (an entry and two legs each); old ones age out.
#[derive(Default)]
pub(super) struct Links {
    placed: VecDeque<(String, Option<String>)>,
    pending: HashSet<String>,
    incomplete: bool,
    pending_incomplete: bool,
    pending_generation: u64,
    market_generations: HashMap<String, u64>,
    scopes: HashMap<String, Option<String>>,
    superseded: Vec<(String, String, String)>,
    /// Placed native IDs this engine has seen open in its store, so a later
    /// reconciled absence proves the order closed (restart state pruning).
    seen_open: HashSet<String>,
}
#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct LinkState {
    placed: Vec<(String, Option<String>)>,
    pending: Vec<String>,
    #[serde(default)]
    incomplete: bool,
    #[serde(default = "pending_unknown")]
    pub(super) pending_incomplete: bool,
    #[serde(default)]
    scopes: Vec<(String, Option<String>)>,
    #[serde(default)]
    superseded: Vec<(String, String, String)>,
}
fn pending_unknown() -> bool {
    true
}
impl LinkState {
    pub(super) fn legacy(&mut self) {
        self.scopes.clear();
        self.superseded.clear();
    }
    pub(super) fn bounded(&self) -> bool {
        self.placed.len() <= Links::CAP
            && self.pending.len() <= Links::CAP
            && self.scopes.len() <= Links::CAP
            && self.superseded.len() <= Links::CAP
    }
    pub(super) fn valid(&self) -> bool {
        self.bounded()
            && self.scopes.iter().all(|(client, market)| {
                leg_link(client)
                    && market.as_deref().is_none_or(|market| {
                        !market.is_empty()
                            && market
                                .bytes()
                                .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
                    })
            })
            && self
                .scopes
                .iter()
                .map(|(client, _)| client)
                .collect::<HashSet<_>>()
                .len()
                == self.scopes.len()
            && self.superseded.iter().all(|(old, new, client)| {
                !old.is_empty() && !new.is_empty() && old != new && leg_link(client)
            })
            && self.placed.iter().all(|(id, client)| {
                !id.is_empty()
                    && client
                        .as_deref()
                        .is_none_or(|client| entry_link(Some(client)).is_some() || leg_link(client))
            })
            && self.pending.iter().all(|client| leg_link(client))
            && self
                .placed
                .iter()
                .map(|row| &row.0)
                .collect::<HashSet<_>>()
                .len()
                == self.placed.len()
    }
}
fn merge_scope(scopes: &mut HashMap<String, Option<String>>, client: &str, market: Option<&str>) {
    let market = market.filter(|market| !market.is_empty()).map(move_key);
    if let Some(known) = scopes.get_mut(client) {
        if *known != market {
            *known = None;
        }
    } else if scopes.len() < Links::CAP {
        scopes.insert(client.to_owned(), market);
    }
}
impl Links {
    const CAP: usize = 3 * 256;
    fn scope(&mut self, client: &str, market: Option<&str>) {
        if !leg_link(client) {
            return;
        }
        merge_scope(&mut self.scopes, client, market);
    }
    fn advance(&mut self, client: &str) {
        if let Some(Some(market)) = self.scopes.get(client)
            && (self.market_generations.contains_key(market)
                || self.market_generations.len() < Self::CAP)
        {
            let generation = self.market_generations.entry(market.clone()).or_default();
            *generation = generation.wrapping_add(1);
        } else {
            self.pending_generation = self.pending_generation.wrapping_add(1);
        }
    }
    pub(super) fn remember_on(&mut self, id: &str, client: Option<&str>, market: Option<&str>) {
        if let Some(client) = client {
            self.scope(client, market);
        }
        self.remember(id, client);
    }
    pub(super) fn remember(&mut self, id: &str, client: Option<&str>) {
        let Some(client) =
            client.filter(|client| entry_link(Some(client)).is_some() || leg_link(client))
        else {
            return;
        };
        if let Some((_, known)) = self.placed.iter().find(|(known, _)| known == id)
            && known.as_deref() != Some(client)
        {
            if let Some(old) = known
                .as_deref()
                .filter(|old| leg_link(old))
                .map(str::to_owned)
            {
                self.mark_pending(old);
            }
            if leg_link(client) {
                self.mark_pending(client.to_owned());
            }
            self.record(id, None);
            self.prune_proofs();
            return;
        }
        let newly_known = self.pending.contains(client)
            && self.native(client).is_none()
            && !self.placed.iter().any(|(known, _)| known == id);
        self.record(id, Some(client));
        if leg_link(client) && self.native(client).is_none() {
            self.mark_pending(client.to_owned());
        } else if newly_known && self.native(client) == Some(id) {
            self.pending.remove(client);
        }
        self.prune_proofs();
    }
    fn record(&mut self, id: &str, client: Option<&str>) {
        if client.is_some_and(leg_link)
            && !self
                .placed
                .iter()
                .any(|(known, stored)| known == id && stored.as_deref() == client)
        {
            self.advance(client.expect("linked leg"));
        }
        self.placed.retain(|(known, _)| known != id);
        if self.placed.len() == Self::CAP {
            self.placed.pop_front();
            self.incomplete = true;
        }
        self.placed
            .push_back((id.to_owned(), client.map(str::to_owned)));
    }
    fn get(&self, id: &str) -> Option<&str> {
        self.placed
            .iter()
            .find(|(known, _)| known == id)
            .and_then(|(_, client)| client.as_deref())
    }
    fn unknown(&self, id: &str) -> bool {
        self.placed
            .iter()
            .find(|(known, _)| known == id)
            .map_or(self.incomplete, |(_, client)| client.is_none())
    }
    fn unknown_entry(&self, id: &str, client: Option<&str>) -> bool {
        let client = client.map(|client| client.trim().to_ascii_lowercase());
        match self.placed.iter().find(|(known, _)| known == id) {
            Some((_, Some(known))) => client
                .as_deref()
                .is_some_and(|client| reserved(client) && client != known),
            Some((_, None)) => true,
            None => self.incomplete && entry_link(client.as_deref()).is_none(),
        }
    }
    pub(super) fn retain_entry(&mut self, order: &Order) {
        if let Some((stem, legs)) = linked_entry(order, self) {
            self.record(&order.id, Some(&entry_id(&stem, legs)));
        }
    }
    fn mark_pending(&mut self, client: String) {
        if !self.pending.contains(&client) {
            self.advance(&client);
            if self.pending.len() < Self::CAP {
                self.pending.insert(client);
            } else {
                self.incomplete = true;
                self.pending_incomplete = true;
            }
        }
    }
    pub(super) fn retired(&mut self, run: &Run) {
        for client in run
            .writes
            .unresolved_clients()
            .filter(|client| leg_link(client))
        {
            self.scope(&client, run.writes.market(&client));
            self.mark_pending(client);
        }
        if run.job.replaces_cancelled.is_some()
            && run.writes.any_unresolved()
            && let Some(client) = run
                .job
                .guard
                .as_ref()
                .and_then(|guard| self.get(&guard.order.id))
                .filter(|client| leg_link(client))
                .map(str::to_owned)
        {
            self.scope(
                &client,
                run.job
                    .guard
                    .as_ref()
                    .map(|guard| guard.order.symbol.as_str()),
            );
            self.mark_pending(client);
        }
    }
    pub(super) fn replace(&mut self, old: &str, new: &str, restricted: bool) -> bool {
        if let Some(known) = self.placed.iter_mut().find(|(known, _)| known == old) {
            known.0 = new.to_owned();
            if !restricted {
                known.1 = None;
            }
            return known.1.is_none();
        }
        if self.incomplete {
            self.record(new, None);
        }
        self.prune_proofs();
        self.incomplete && !restricted
    }
    /// A moved order's replacement takes over its link.
    pub(super) fn rekey(&mut self, old: &str, new: &str) {
        if let Some(client) = self
            .get(old)
            .filter(|client| leg_link(client))
            .map(str::to_owned)
        {
            if old == new
                || self
                    .placed
                    .iter()
                    .any(|(id, known)| id == new && known.as_deref() != Some(client.as_str()))
            {
                self.mark_pending(client);
                return;
            }
            self.prune_proofs();
            self.proof((old.to_owned(), new.to_owned(), client.clone()));
            self.placed.retain(|(id, _)| id != old);
            self.record(new, Some(&client));
            if self.native(&client) == Some(new) {
                self.pending.remove(&client);
            }
            self.prune_proofs();
            self.bound_proofs();
        }
    }
    fn prune_proofs(&mut self) {
        let active: HashSet<_> = self
            .placed
            .iter()
            .filter_map(|(_, client)| client.as_deref())
            .chain(self.pending.iter().map(String::as_str))
            .collect();
        self.superseded
            .retain(|(_, _, client)| active.contains(client.as_str()));
    }
    fn compact_proofs(&mut self) {
        let mut counts = HashMap::new();
        for (_, _, client) in &self.superseded {
            *counts.entry(client.as_str()).or_insert(0usize) += 1;
        }
        let settled: HashMap<_, _> = counts
            .into_iter()
            .filter(|(_, count)| *count > 1)
            .filter_map(|(client, _)| {
                self.native(client)
                    .map(|target| (client.to_owned(), target.to_owned()))
            })
            .collect();
        // Forget only older edges of a resolved chain. A replay of an aged ID
        // becomes a competing candidate for that client, never new authority.
        self.superseded
            .retain(|(_, new, client)| settled.get(client).is_none_or(|target| target == new));
    }
    fn proof(&mut self, proof: (String, String, String)) {
        if self.superseded.contains(&proof) {
            return;
        }
        self.advance(&proof.2);
        self.superseded.push(proof);
    }
    fn bound_proofs(&mut self) {
        // Judge the completed transition, including its new native link.
        if self.superseded.len() > Self::CAP {
            self.compact_proofs();
            if self.superseded.len() > Self::CAP {
                self.superseded.truncate(Self::CAP);
                self.pending_incomplete = true;
            }
        }
    }
    // Each client's proof must be one directed chain, with no forks or cycles.
    fn target(&self, client: &str) -> Option<&str> {
        let edges: Vec<_> = self
            .superseded
            .iter()
            .filter(|(_, _, known)| known == client)
            .collect();
        if edges.is_empty() {
            return None;
        }
        let mut next = HashMap::new();
        let mut destinations = HashSet::new();
        for (old, new, _) in &edges {
            if next.insert(old.as_str(), new.as_str()).is_some()
                || !destinations.insert(new.as_str())
            {
                return None;
            }
        }
        let mut roots = next.keys().filter(|old| !destinations.contains(**old));
        let mut target = *roots.next()?;
        if roots.next().is_some() {
            return None;
        }
        let mut visited = 0;
        while let Some(new) = next.get(target) {
            visited += 1;
            if visited > edges.len() {
                return None;
            }
            target = new;
        }
        if visited != edges.len() {
            return None;
        }
        // Shared native IDs across clients cannot prove either relationship.
        if self.superseded.iter().any(|(old, new, known)| {
            known != client
                && (next.contains_key(old.as_str())
                    || destinations.contains(old.as_str())
                    || next.contains_key(new.as_str())
                    || destinations.contains(new.as_str()))
        }) {
            return None;
        }
        Some(target)
    }
    /// The native ID a leg this client placed was given.
    fn native(&self, client: &str) -> Option<&str> {
        let predecessors: HashSet<_> = self
            .superseded
            .iter()
            .filter(|(_, _, known)| known == client)
            .map(|(old, _, _)| old.as_str())
            .collect();
        if !predecessors.is_empty() {
            let target = self.target(client)?;
            if self.placed.iter().any(|(id, known)| {
                let member = id == target || predecessors.contains(id.as_str());
                member && known.as_deref() != Some(client)
                    || known.as_deref() == Some(client) && id != target
            }) {
                return None;
            }
        }
        let mut matches = self
            .placed
            .iter()
            .filter(|(_, known)| known.as_deref() == Some(client))
            .map(|(id, _)| id.as_str());
        let id = matches.next()?;
        matches.all(|other| other == id).then_some(id)
    }
    pub(super) fn snapshot(&self, jobs: &HashMap<CommandId, Run>) -> LinkState {
        let mut scopes = self.scopes.clone();
        let mut pending = self.pending.clone();
        let mut incomplete = self.incomplete;
        let mut pending_incomplete = self.pending_incomplete;
        for run in jobs.values() {
            for client in run
                .writes
                .unresolved_clients()
                .filter(|client| leg_link(client))
            {
                merge_scope(&mut scopes, &client, run.writes.market(&client));
                if pending.contains(&client) || pending.len() < Self::CAP {
                    pending.insert(client);
                } else {
                    incomplete = true;
                    pending_incomplete = true;
                }
            }
            if run.job.replaces_cancelled.is_some()
                && (run
                    .job
                    .steps
                    .iter()
                    .any(|step| matches!(step.call, Call::Place))
                    || run.writes.any_unresolved())
                && let Some(client) = run
                    .job
                    .guard
                    .as_ref()
                    .and_then(|guard| self.get(&guard.order.id))
                && leg_link(client)
            {
                merge_scope(
                    &mut scopes,
                    client,
                    run.job
                        .guard
                        .as_ref()
                        .map(|guard| guard.order.symbol.as_str()),
                );
                if pending.contains(client) || pending.len() < Self::CAP {
                    pending.insert(client.to_owned());
                } else {
                    incomplete = true;
                    pending_incomplete = true;
                }
            }
        }
        let mut pending: Vec<_> = pending.into_iter().collect();
        pending.sort();
        let mut scopes: Vec<_> = scopes.into_iter().collect();
        scopes.sort();
        let mut superseded = self.superseded.clone();
        superseded.sort();
        LinkState {
            scopes,
            superseded,
            placed: self.placed.iter().cloned().collect(),
            pending,
            incomplete,
            pending_incomplete,
        }
    }
    /// The links a restarted engine for this account restores
    /// (`Engine::export_restart_state`, TEAL-501). Bounded like the handoff
    /// snapshot, and smaller: once the store's orders are loaded, an order this
    /// engine saw open and the store no longer holds open is dropped, and a
    /// closed linked entry takes its whole bracket (legs, pending placements,
    /// scopes and proofs) with it, since only cancelling an open entry cascades.
    /// The incomplete-lineage marker stays with this session; a session that
    /// lost pending evidence exports no links at all.
    pub(super) fn restart_snapshot(
        &mut self,
        jobs: &HashMap<CommandId, Run>,
        store: &safe_cex_engine::Store,
    ) -> LinkState {
        let open = |id: &str| {
            store
                .order(id)
                .is_some_and(|order| order.status == OrderStatus::Open)
        };
        for (id, _) in &self.placed {
            if open(id) {
                self.seen_open.insert(id.clone());
            }
        }
        let placed: HashSet<&str> = self.placed.iter().map(|(id, _)| id.as_str()).collect();
        self.seen_open.retain(|id| placed.contains(id.as_str()));
        // Lost pending evidence must keep fencing exact IDs; with no way to carry
        // that without fencing every later session, this session keeps no links.
        if self.pending_incomplete {
            return LinkState {
                pending_incomplete: false,
                ..LinkState::default()
            };
        }
        let mut state = self.snapshot(jobs);
        state.incomplete = false;
        if state.pending_incomplete {
            return LinkState {
                pending_incomplete: false,
                ..LinkState::default()
            };
        }
        if !store.loaded().orders {
            return state;
        }
        // Closed only when the store says so, or no longer holds even a lost copy
        // (and evicted none): an omitted row, or one mid-create, -amend or
        // -cancel, is not proof.
        let closed = |id: &str| {
            self.seen_open.contains(id)
                && store.order(id).map_or_else(
                    || store.lost_order(id).is_none() && !store.lost_order_copies_evicted(),
                    |order| matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled),
                )
        };
        let closed_stems: HashSet<String> = state
            .placed
            .iter()
            .filter(|(id, _)| closed(id))
            .filter_map(|(_, client)| entry_link(client.as_deref()))
            .map(|(stem, _)| stem.to_owned())
            .collect();
        let live = |client: &str| !closed_stems.contains(&client[..STEM_LEN]);
        state
            .placed
            .retain(|(id, client)| !closed(id) && client.as_deref().is_none_or(live));
        state.pending.retain(|client| live(client));
        let active: HashSet<&str> = state
            .placed
            .iter()
            .filter_map(|(_, client)| client.as_deref())
            .chain(state.pending.iter().map(String::as_str))
            .collect();
        state
            .superseded
            .retain(|(_, _, client)| active.contains(client.as_str()));
        state
            .scopes
            .retain(|(client, _)| active.contains(client.as_str()));
        state
    }
    /// A restarted engine restores the links its predecessor for this same
    /// account exported, through the same merge a handoff uses. A record
    /// claiming lost pending evidence is never exported, so it is refused.
    pub(super) fn restore(&mut self, mut state: LinkState) -> Result<(), Refusal> {
        if state.pending_incomplete {
            return Err(Refusal::LostEvidence);
        }
        state.incomplete = false;
        self.import(state);
        Ok(())
    }
    pub(super) fn leg_count(&self) -> u32 {
        self.placed
            .iter()
            .filter(|(_, client)| client.as_deref().is_some_and(leg_link))
            .count() as u32
    }
    pub(super) fn import(&mut self, state: LinkState) {
        self.incomplete |= state.incomplete;
        self.pending_incomplete |= state.pending_incomplete;
        self.prune_proofs();
        for (client, market) in &state.scopes {
            self.scope(client, market.as_deref());
        }
        for client in &state.pending {
            if !state.scopes.iter().any(|(known, _)| known == client) {
                self.scope(client, None);
            }
        }
        // Both decoded sets are bounded; judge their complete union before
        // compacting, so a partial incoming chain cannot latch overflow.
        for proof in state.superseded {
            self.proof(proof);
        }
        let mut pending: HashSet<_> = state.pending.into_iter().collect();
        let mut resolved = Vec::new();
        let clients: HashSet<_> = self
            .superseded
            .iter()
            .map(|(_, _, client)| client.clone())
            .collect();
        for client in clients {
            let target = self.target(&client).map(str::to_owned);
            let Some(target) = target else {
                pending.insert(client);
                continue;
            };
            let olds: HashSet<_> = self
                .superseded
                .iter()
                .filter(|(_, _, known)| known == &client)
                .map(|(old, _, _)| old.clone())
                .collect();
            let compatible = self
                .placed
                .iter()
                .chain(state.placed.iter())
                .all(|(id, known)| {
                    if olds.contains(id) || id == &target {
                        known.as_deref() == Some(client.as_str())
                    } else {
                        known.as_deref() != Some(client.as_str())
                    }
                });
            if !compatible {
                pending.insert(client);
                continue;
            }
            let confirmed = state
                .placed
                .iter()
                .any(|(id, known)| id == &target && known.as_deref() == Some(client.as_str()));
            if !confirmed && self.native(&client) != Some(target.as_str()) {
                pending.insert(client.clone());
            }
            if confirmed {
                if self.placed.iter().any(|(id, _)| olds.contains(id)) && !pending.contains(&client)
                {
                    resolved.push((target, client.clone()));
                }
                self.placed.retain(|(id, _)| !olds.contains(id));
            }
        }
        let newly_known: Vec<_> = state
            .placed
            .iter()
            .filter_map(|(id, client)| {
                let client = client.as_deref()?;
                (self.pending.contains(client)
                    && !pending.contains(client)
                    && self.native(client).is_none()
                    && !self.placed.iter().any(|(known, _)| known == id))
                .then(|| (id.clone(), client.to_owned()))
            })
            .collect();
        for (id, client) in state.placed {
            if let Some(client) = client.as_deref()
                && !pending.contains(client)
                && self.target(client).is_some_and(|target| target != id)
                && self
                    .superseded
                    .iter()
                    .any(|(old, _, known)| old == &id && known == client)
            {
                continue;
            }
            let existing = self.placed.iter().any(|(known, _)| known == &id);
            if existing
                && (client.is_none()
                    || self
                        .get(&id)
                        .is_some_and(|known| client.as_deref() != Some(known)))
            {
                for client in [self.get(&id), client.as_deref()]
                    .into_iter()
                    .flatten()
                    .filter(|client| leg_link(client))
                {
                    pending.insert(client.to_owned());
                }
                self.record(&id, None);
            } else if !existing && self.placed.len() < Self::CAP {
                self.record(&id, client.as_deref());
            } else if !existing {
                self.incomplete = true;
                if let Some(client) = client.filter(|client| {
                    leg_link(client)
                        && self.placed.iter().any(|(known, stored)| {
                            known != &id && stored.as_deref() == Some(client.as_str())
                        })
                }) {
                    pending.insert(client);
                }
            }
        }
        for (_, client) in &self.placed {
            if let Some(client) = client.as_deref().filter(|client| leg_link(client))
                && self.native(client).is_none()
            {
                pending.insert(client.to_owned());
            }
        }
        for (id, client) in newly_known.into_iter().chain(resolved) {
            if !pending.contains(&client) && self.native(&client) == Some(id.as_str()) {
                self.pending.remove(&client);
            }
        }
        for client in pending {
            self.mark_pending(client);
        }
        self.prune_proofs();
        self.bound_proofs();
    }
}

#[cfg(test)]
mod link_state_tests {
    use super::*;

    #[test]
    fn review_import_resolves_pending_before_admitting_new_ids_at_capacity() {
        let mut receiver = Links::default();
        for index in 0..Links::CAP {
            receiver.mark_pending(format!("tslk{index:032x}s"));
        }
        let resolved = "tslk00000000000000000000000000000000s";
        let incoming = format!("tslk{:032x}s", Links::CAP);
        receiver.import(LinkState {
            placed: vec![("701".into(), Some(resolved.into()))],
            pending: vec![incoming.clone()],
            ..Default::default()
        });
        assert!(!receiver.pending.contains(resolved));
        assert!(receiver.pending.contains(&incoming));
        assert_eq!(receiver.pending.len(), Links::CAP);
        assert!(!receiver.pending_incomplete);
    }

    #[test]
    fn review_a_full_import_keeps_conflicting_leg_identity_pending() {
        let client = "tslkffffffffffffffffffffffffffffffffs";
        let mut receiver = Links::default();
        receiver.remember("701", Some(client));
        for index in 0..Links::CAP - 1 {
            receiver.remember(
                &(10000 + index).to_string(),
                Some(&format!("tslk{index:032x}es")),
            );
        }
        receiver.import(LinkState {
            placed: vec![("702".into(), Some(client.into()))],
            ..Default::default()
        });
        assert_eq!(receiver.get("701"), Some(client));
        assert_eq!(receiver.placed.len(), Links::CAP);
        assert!(receiver.pending.contains(client));
        let mut next = Links::default();
        next.import(receiver.snapshot(&HashMap::new()));
        assert!(next.pending.contains(client));
    }

    #[test]
    fn review_an_aged_entry_uses_its_valid_client_id_but_unknown_or_conflicting_rows_do_not() {
        let client = "tslkffffffffffffffffffffffffffffffffes";
        let mut links = Links::default();
        links.remember("entry", Some(client));
        links.remember("701", Some("tslkffffffffffffffffffffffffffffffffs"));
        for index in 0..Links::CAP - 1 {
            links.remember(
                &(10000 + index).to_string(),
                Some(&format!("tslk{index:032x}es")),
            );
        }
        assert_eq!(links.get("entry"), None);
        let mut order = Order {
            id: "entry".into(),
            client_order_id: Some(format!(" {client} ").to_ascii_uppercase()),
            kind: OrderType::Limit,
            parent_id: None,
            status: OrderStatus::Open,
            symbol: "BTCUSDT".into(),
            side: OrderSide::Buy,
            price: 95.0,
            amount: 1.0,
            filled: 0.0,
            remaining: 1.0,
            reduce_only: false,
            close: Some(false),
            time_in_force: None,
            last_update: 1000.0,
            trigger_type: None,
            take_profit: None,
            stop_loss: None,
            extra: None,
        };
        assert!(linked_entry(&order, &links).is_some());
        for client in [None, Some("plain".into())] {
            order.client_order_id = client;
            assert!(linked_entry(&order, &links).is_none());
        }
        order.client_order_id = Some(client.into());
        links.record("entry", None);
        assert!(linked_entry(&order, &links).is_none());
        links.remember("entry", Some("tslk0123456789abcdef0123456789abcdefes"));
        assert!(linked_entry(&order, &links).is_none());
    }

    #[test]
    fn review_ambiguous_import_keeps_pending_through_a_later_empty_probe() {
        let client = "tslk0123456789abcdef0123456789abcdefs";
        let mut source = Links::default();
        source.remember("701", Some(client));
        let mut other = Links::default();
        other.remember("702", Some(client));
        source.import(other.snapshot(&HashMap::new()));
        let state = source.snapshot(&HashMap::new());
        assert!(state.valid());
        assert!(state.pending.contains(&client.to_owned()));
        let mut receiver = Links::default();
        receiver.mark_pending(client.into());
        receiver.import(state);
        for handoff in [false, true] {
            if handoff {
                let mut next = Links::default();
                next.import(receiver.snapshot(&HashMap::new()));
                receiver = next;
            }
            assert!(receiver.native(client).is_none());
            let facts = LegFacts::gather(0, &HashMap::new(), &receiver, &HashMap::new());
            let mut cascade = Cascade::default();
            cascade.join_probe("entry", "BTC-USDT", UNREPORTED, &facts);
            assert!(
                cascade
                    .after_read(Link::Probe(0), 200, r#"{"code":0,"data":[]}"#, &facts)
                    .is_empty()
            );
            assert!(
                cascade
                    .detail()
                    .is_some_and(|note| note.contains("may still be open"))
            );
            assert!(receiver.pending.contains(client));
        }
    }

    #[test]
    fn review_aged_restricted_replacement_cannot_be_ruled_out_by_its_plain_client_id() {
        let mut links = Links::default();
        links.remember("old", Some("tslkffffffffffffffffffffffffffffffffes"));
        assert!(!links.replace("old", "replacement", true));
        for index in 0..Links::CAP {
            links.remember(&index.to_string(), Some(&format!("tslk{index:032x}es")));
        }
        assert!(links.unknown("replacement"));
        let mut receiver = Links::default();
        receiver.import(links.snapshot(&HashMap::new()));
        assert!(receiver.unknown("replacement"));
    }

    #[test]
    fn review_new_local_native_confirmation_resolves_pending_but_stale_or_conflicting_ids_do_not() {
        let client = "tslk0123456789abcdef0123456789abcdefs";
        let mut links = Links::default();
        links.mark_pending(client.into());
        links.remember("701", Some(client));
        assert!(!links.pending.contains(client));
        links.mark_pending(client.into());
        links.remember("701", Some(client));
        assert!(links.pending.contains(client));
        links.remember("702", Some(client));
        assert!(links.pending.contains(client));
        assert!(links.native(client).is_none());
    }

    #[test]
    fn review_full_import_keeps_unknown_lineage_conservative() {
        let mut receiver = Links::default();
        for index in 0..Links::CAP {
            receiver.remember(&index.to_string(), Some(&format!("tslk{index:032x}es")));
        }
        let mut source = Links::default();
        source.remember("source", Some("tslkffffffffffffffffffffffffffffffffes"));
        source.replace("source", "replacement", false);
        receiver.import(source.snapshot(&HashMap::new()));
        assert!(receiver.unknown("replacement"));
        assert_eq!(
            receiver.get("0"),
            Some("tslk00000000000000000000000000000000es")
        );
        let mut next = Links::default();
        next.import(receiver.snapshot(&HashMap::new()));
        assert!(next.unknown("replacement"));
    }

    #[test]
    fn review_aged_unknown_lineage_stays_conservative() {
        let mut links = Links::default();
        links.remember("source", Some("tslkffffffffffffffffffffffffffffffffes"));
        links.replace("source", "replacement", false);
        for index in 0..Links::CAP {
            links.remember(&index.to_string(), Some(&format!("tslk{index:032x}es")));
        }
        assert!(links.unknown("replacement"));
        let mut receiver = Links::default();
        receiver.import(links.snapshot(&HashMap::new()));
        assert!(receiver.unknown("replacement"));
    }

    #[test]
    fn review_decoded_pending_is_bounded() {
        let state = LinkState {
            pending: (0..=Links::CAP)
                .map(|index| format!("tslk{index:032x}s"))
                .collect(),
            ..Default::default()
        };
        assert!(!state.valid());
    }

    #[test]
    fn review_repeated_pending_imports_stay_bounded_and_warn_on_overflow() {
        let mut links = Links::default();
        for offset in [0, Links::CAP] {
            let state = LinkState {
                pending: (offset..offset + Links::CAP)
                    .map(|index| format!("tslk{index:032x}s"))
                    .collect(),
                ..Default::default()
            };
            assert!(state.valid());
            links.import(state);
        }
        let state = links.snapshot(&HashMap::new());
        assert!(state.pending.len() <= Links::CAP);
        assert!(state.pending_incomplete);
        assert!(state.valid());
        assert!(links.unknown("unretained-entry"));
        let mut receiver = Links::default();
        receiver.import(state);
        assert!(receiver.pending_incomplete);
    }

    #[test]
    fn review_a_native_leg_confirmation_mid_probe_still_warns() {
        let mut links = Links::default();
        let jobs = HashMap::new();
        let moves = HashMap::new();
        let mut cascade = Cascade::default();
        let facts = LegFacts::gather(0, &jobs, &links, &moves);
        cascade.join_probe("entry", "BTC-USDT", UNREPORTED, &facts);
        links.remember("701", Some("tslk0123456789abcdef0123456789abcdefs"));
        let facts = LegFacts::gather(0, &jobs, &links, &moves);
        assert!(
            cascade
                .after_read(Link::Probe(0), 200, r#"{"code":0,"data":[]}"#, &facts)
                .is_empty()
        );
        assert!(
            cascade
                .detail()
                .is_some_and(|note| note.contains("may still be open"))
        );
    }

    #[test]
    fn review_a_pending_import_that_settles_mid_probe_still_warns() {
        let mut links = Links::default();
        let jobs = HashMap::new();
        let moves = HashMap::new();
        let mut cascade = Cascade::default();
        let facts = LegFacts::gather(0, &jobs, &links, &moves);
        assert!(
            cascade
                .join_probe("entry", "BTC-USDT", UNREPORTED, &facts)
                .is_some()
        );
        let client = "tslk0123456789abcdef0123456789abcdefs";
        let mut pending = LinkState::default();
        pending.pending.push(client.into());
        links.import(pending);
        let mut confirmed = LinkState::default();
        confirmed.placed.push(("701".into(), Some(client.into())));
        links.import(confirmed);
        assert!(links.pending.is_empty());
        let facts = LegFacts::gather(0, &jobs, &links, &moves);
        assert!(
            cascade
                .after_read(Link::Probe(0), 200, r#"{"code":0,"data":[]}"#, &facts)
                .is_empty()
        );
        assert!(
            cascade
                .detail()
                .is_some_and(|note| note.contains("may still be open"))
        );
    }

    #[test]
    fn teal374_confirmed_supersession_resolves_to_the_moved_leg() {
        let client = "tslk0123456789abcdef0123456789abcdefs";
        let mut source = Links::default();
        source.remember("701", Some(client));
        source.pending.insert(client.into());
        let mut receiver = Links::default();
        receiver.import(source.snapshot(&HashMap::new()));
        source.rekey("701", "702");
        source.pending.clear();
        receiver.import(source.snapshot(&HashMap::new()));
        assert_eq!(receiver.native(client), Some("702"));
        assert!(!receiver.pending.contains(client));
        receiver.import(source.snapshot(&HashMap::new()));
        let mut next = Links::default();
        next.import(receiver.snapshot(&HashMap::new()));
        assert_eq!(next.native(client), Some("702"));
        assert!(!next.pending.contains(client));
    }

    #[test]
    fn teal374_imported_eth_pending_does_not_warn_on_an_empty_btc_probe() {
        let client = "tslk0123456789abcdef0123456789abcdefs";
        let state = serde_json::from_value(serde_json::json!({
            "placed": [], "pending": [client], "pending_incomplete": false,
            "scopes": [[client, "ETHUSDT"]]
        }))
        .unwrap();
        let mut links = Links::default();
        links.import(state);
        let facts = LegFacts::gather(0, &HashMap::new(), &links, &HashMap::new());
        let mut cascade = Cascade::default();
        cascade.join_probe("btc-entry", "BTC-USDT", UNREPORTED, &facts);
        assert!(
            cascade
                .after_read(Link::Probe(0), 200, r#"{"code":0,"data":[]}"#, &facts)
                .is_empty()
        );
        assert!(cascade.detail().is_none());
    }

    #[test]
    fn supersession_chain_survives_stale_frames_and_additional_handoffs() {
        let client = "tslk0123456789abcdef0123456789abcdefs";
        let mut source = Links::default();
        source.remember_on("701", Some(client), Some("BTC-USDT"));
        let stale = source.snapshot(&HashMap::new());
        source.rekey("701", "702");
        source.rekey("702", "703");
        let mut receiver = Links::default();
        receiver.import(source.snapshot(&HashMap::new()));
        receiver.import(stale);
        assert_eq!(receiver.native(client), Some("703"));
        assert_eq!(receiver.placed.len(), 1);
        let mut next = Links::default();
        next.import(receiver.snapshot(&HashMap::new()));
        assert_eq!(next.native(client), Some("703"));
    }

    #[test]
    fn incomplete_forked_cyclic_or_conflicting_supersession_stays_pending() {
        let client = "tslk0123456789abcdef0123456789abcdefs";
        for (proofs, placed) in [
            (
                vec![("701", "702"), ("701", "703")],
                vec![("702", Some(client)), ("703", Some(client))],
            ),
            (
                vec![("701", "702"), ("702", "701")],
                vec![("702", Some(client))],
            ),
            (vec![("701", "702")], vec![]),
            (
                vec![("701", "702")],
                vec![("702", Some(client)), ("999", Some(client))],
            ),
            (
                vec![("701", "702")],
                vec![("701", None), ("702", Some(client))],
            ),
        ] {
            let mut receiver = Links::default();
            receiver.remember("701", Some(client));
            receiver.mark_pending(client.into());
            receiver.import(LinkState {
                placed: placed
                    .into_iter()
                    .map(|(id, client)| (id.into(), client.map(str::to_owned)))
                    .collect(),
                superseded: proofs
                    .into_iter()
                    .map(|(old, new)| (old.into(), new.into(), client.into()))
                    .collect(),
                ..Default::default()
            });
            assert!(receiver.pending.contains(client));
            let mut next = Links::default();
            next.import(receiver.snapshot(&HashMap::new()));
            assert!(next.pending.contains(client));
        }
    }

    #[test]
    fn supersession_at_capacity_reuses_only_its_proven_predecessor_slot() {
        let client = "tslkffffffffffffffffffffffffffffffffs";
        let mut receiver = Links::default();
        receiver.remember("701", Some(client));
        receiver.mark_pending(client.into());
        for index in 0..Links::CAP - 1 {
            receiver.remember(
                &(10000 + index).to_string(),
                Some(&format!("tslk{index:032x}es")),
            );
        }
        receiver.import(LinkState {
            placed: vec![("702".into(), Some(client.into()))],
            superseded: vec![("701".into(), "702".into(), client.into())],
            ..Default::default()
        });
        assert_eq!(receiver.native(client), Some("702"));
        assert!(!receiver.pending.contains(client));
        assert_eq!(receiver.placed.len(), Links::CAP);
        assert!(!receiver.incomplete);
        assert!(!receiver.pending_incomplete);
    }

    #[test]
    fn pending_scope_and_generation_only_affect_their_market() {
        let client = "tslk0123456789abcdef0123456789abcdefs";
        for market in [Some("ETH-USDT"), Some("BTCUSDT"), None] {
            let mut links = Links::default();
            let mut cascade = Cascade::default();
            let facts = LegFacts::gather(0, &HashMap::new(), &links, &HashMap::new());
            cascade.join_probe("entry", "BTC-USDT", UNREPORTED, &facts);
            links.scope(client, market);
            links.mark_pending(client.into());
            let pending_facts = LegFacts::gather(0, &HashMap::new(), &links, &HashMap::new());
            assert_eq!(
                pending_facts.pending_on("BTC-USDT"),
                market != Some("ETH-USDT")
            );
            links.remember("701", Some(client));
            assert!(!links.pending.contains(client));
            let facts = LegFacts::gather(0, &HashMap::new(), &links, &HashMap::new());
            cascade.after_read(Link::Probe(0), 200, r#"{"code":0,"data":[]}"#, &facts);
            assert_eq!(cascade.detail().is_some(), market != Some("ETH-USDT"));
        }
    }

    #[test]
    fn conflicting_and_legacy_pending_scopes_remain_unknown() {
        let client = "tslk0123456789abcdef0123456789abcdefs";
        let mut links = Links::default();
        links.scope(client, Some("ETH-USDT"));
        links.mark_pending(client.into());
        links.import(LinkState {
            pending: vec![client.into()],
            ..Default::default()
        });
        let facts = LegFacts::gather(0, &HashMap::new(), &links, &HashMap::new());
        assert!(facts.pending_on("BTC-USDT"));
        links.scope(client, Some("ETH-USDT"));
        assert_eq!(links.scopes[client], None);
    }

    #[test]
    fn new_provenance_is_bounded_and_unknown_market_identity_is_retained() {
        let client = "tslk0123456789abcdef0123456789abcdefs";
        for market in ["", "btcUSDT", "BTC/USDT", "BTC-USDT", " "] {
            assert!(
                !LinkState {
                    scopes: vec![(client.into(), Some(market.into()))],
                    ..Default::default()
                }
                .valid()
            );
        }
        assert!(
            !LinkState {
                scopes: vec![(client.into(), None); Links::CAP + 1],
                ..Default::default()
            }
            .valid()
        );
        assert!(
            !LinkState {
                superseded: vec![("701".into(), "702".into(), client.into()); Links::CAP + 1],
                ..Default::default()
            }
            .valid()
        );
        let mut links = Links::default();
        for index in 0..=Links::CAP {
            links.proof((
                format!("old-{index}"),
                format!("new-{index}"),
                format!("tslk{index:032x}s"),
            ));
            links.bound_proofs();
            links.scope(&format!("tslk{index:032x}s"), Some("ETH-USDT"));
        }
        assert_eq!(links.scopes.len(), Links::CAP);
        assert_eq!(links.superseded.len(), Links::CAP);
        let mut next = Links::default();
        next.import(links.snapshot(&HashMap::new()));
        assert!(next.pending_incomplete);
    }

    #[test]
    fn contradictory_local_confirmations_never_authorize_a_leg() {
        let client = "tslk0123456789abcdef0123456789abcdefs";
        let other = "tslkffffffffffffffffffffffffffffffffs";
        for (id, link) in [("702", client), ("701", other)] {
            let mut links = Links::default();
            links.remember("701", Some(client));
            links.remember(id, Some(link));
            assert!(links.pending.contains(client));
            assert!(links.native(client).is_none());
        }
    }

    #[test]
    fn competing_native_leg_ids_warn_without_needing_prior_pending_evidence() {
        let client = "tslk0123456789abcdef0123456789abcdefs";
        for placed in [
            vec![("701", Some(client)), ("702", Some(client))],
            vec![("701", None)],
        ] {
            let mut receiver = Links::default();
            receiver.remember("701", Some(client));
            receiver.import(LinkState {
                placed: placed
                    .into_iter()
                    .map(|(id, client)| (id.into(), client.map(str::to_owned)))
                    .collect(),
                ..Default::default()
            });
            assert!(receiver.pending.contains(client));
            let facts = LegFacts::gather(0, &HashMap::new(), &receiver, &HashMap::new());
            let mut cascade = Cascade::default();
            cascade.join_probe("entry", "BTC-USDT", UNREPORTED, &facts);
            cascade.after_read(Link::Probe(0), 200, r#"{"code":0,"data":[]}"#, &facts);
            assert!(
                cascade
                    .detail()
                    .is_some_and(|note| note.contains("may still be open"))
            );
        }
    }

    #[test]
    fn a_full_set_of_resolved_clients_can_move_again_without_global_overflow() {
        let mut links = Links::default();
        links.import(LinkState {
            placed: (0..Links::CAP)
                .map(|index| (format!("new-{index}"), Some(format!("tslk{index:032x}s"))))
                .collect(),
            superseded: (0..Links::CAP)
                .map(|index| {
                    (
                        format!("old-{index}"),
                        format!("new-{index}"),
                        format!("tslk{index:032x}s"),
                    )
                })
                .collect(),
            ..Default::default()
        });
        links.rekey("new-0", "newest-0");
        assert!(!links.pending_incomplete);
        assert_eq!(links.superseded.len(), Links::CAP);
        let mut receiver = Links::default();
        receiver.import(links.snapshot(&HashMap::new()));
        assert!(!receiver.pending_incomplete);
        for index in 0..Links::CAP {
            let id = if index == 0 {
                "newest-0".to_owned()
            } else {
                format!("new-{index}")
            };
            assert_eq!(
                receiver.native(&format!("tslk{index:032x}s")),
                Some(id.as_str())
            );
        }
    }

    #[test]
    fn repeated_confirmed_moves_never_disable_unrelated_bracket_cleanup() {
        let client = "tslk0123456789abcdef0123456789abcdefs";
        let fresh = "tslkffffffffffffffffffffffffffffffffs";
        let mut links = Links::default();
        links.remember_on("0", Some(client), Some("ETH-USDT"));
        let stale = links.snapshot(&HashMap::new());
        for index in 0..Links::CAP + 2 {
            links.rekey(&index.to_string(), &(index + 1).to_string());
        }
        links.remember_on("fresh-leg", Some(fresh), Some("BTC-USDT"));
        assert!(!links.pending_incomplete);
        assert_eq!(
            links.native(client),
            Some((Links::CAP + 2).to_string().as_str())
        );
        let mut receiver = Links::default();
        receiver.import(links.snapshot(&HashMap::new()));
        assert!(!receiver.pending_incomplete);
        assert_eq!(receiver.native(fresh), Some("fresh-leg"));
        receiver.import(stale);
        assert!(receiver.pending.contains(client));
        assert!(!receiver.pending_incomplete);
        assert!(receiver.native(client).is_none());
        assert_eq!(receiver.native(fresh), Some("fresh-leg"));
        let mut next = Links::default();
        next.import(receiver.snapshot(&HashMap::new()));
        assert!(next.pending.contains(client));
        assert!(!next.pending_incomplete);
        assert_eq!(next.native(fresh), Some("fresh-leg"));
        let facts = LegFacts::gather(0, &HashMap::new(), &receiver, &HashMap::new());
        assert!(!facts.pending_on("BTC-USDT"));
    }

    #[test]
    fn replaying_a_full_older_chain_after_compaction_does_not_latch_overflow() {
        let client = "tslk0123456789abcdef0123456789abcdefs";
        let mut source = Links::default();
        source.remember_on("0", Some(client), Some("ETH-USDT"));
        for index in 0..Links::CAP {
            source.rekey(&index.to_string(), &(index + 1).to_string());
        }
        let stale = source.snapshot(&HashMap::new());
        for index in Links::CAP..Links::CAP + 2 {
            source.rekey(&index.to_string(), &(index + 1).to_string());
        }
        let mut receiver = Links::default();
        receiver.import(source.snapshot(&HashMap::new()));
        receiver.import(stale);
        assert!(!receiver.pending_incomplete);
        assert_eq!(
            receiver.native(client),
            Some((Links::CAP + 2).to_string().as_str())
        );
        assert!(!receiver.pending.contains(client));
        assert!(receiver.superseded.len() <= Links::CAP);
    }

    #[test]
    fn proof_compaction_never_erases_a_fork_or_its_pending_fence() {
        let client = "tslk0123456789abcdef0123456789abcdefs";
        let other = "tslkffffffffffffffffffffffffffffffffs";
        let mut links = Links::default();
        links.import(LinkState {
            placed: vec![("fork-2".into(), Some(client.into()))],
            superseded: vec![
                ("fork-0".into(), "fork-1".into(), client.into()),
                ("fork-0".into(), "fork-2".into(), client.into()),
            ],
            ..Default::default()
        });
        links.remember_on("0", Some(other), Some("ETH-USDT"));
        for index in 0..Links::CAP {
            links.rekey(&index.to_string(), &(index + 1).to_string());
        }
        assert!(!links.pending_incomplete);
        assert_eq!(
            links
                .superseded
                .iter()
                .filter(|(_, _, known)| known == client)
                .count(),
            2
        );
        links.rekey("fork-2", "fork-3");
        assert!(links.pending.contains(client));
        assert!(links.native(client).is_none());
        let mut receiver = Links::default();
        receiver.import(links.snapshot(&HashMap::new()));
        assert!(receiver.pending.contains(client));
        assert!(receiver.native(client).is_none());
    }

    #[test]
    fn retired_bracket_proofs_age_with_their_native_links() {
        let mut links = Links::default();
        for index in 0..Links::CAP + 2 {
            let client = format!("tslk{index:032x}s");
            let old = format!("old-{index}");
            let new = format!("new-{index}");
            links.remember_on(&old, Some(&client), Some("ETH-USDT"));
            links.rekey(&old, &new);
        }
        assert!(!links.pending_incomplete);
        assert!(links.superseded.len() <= Links::CAP);
        assert_eq!(
            links.native(&format!("tslk{:032x}s", Links::CAP + 1)),
            Some(format!("new-{}", Links::CAP + 1).as_str())
        );
    }

    #[test]
    fn incoming_state_keeps_local_links_and_never_selects_a_conflicting_leg_id() {
        let client = leg_id("tslk0123456789abcdef0123456789abcdef", OrderType::StopLoss);
        let mut local = Links::default();
        local.remember("701", Some(&client));
        local.import(LinkState::default());
        assert_eq!(local.native(&client), Some("701"));
        let mut source = Links::default();
        source.remember("702", Some(&client));
        local.import(source.snapshot(&HashMap::new()));
        assert_eq!(local.native(&client), None);
    }

    #[test]
    fn review_conflicting_native_id_links_become_unknown() {
        let mut receiver = Links::default();
        receiver.remember("1", Some("tslk00000000000000000000000000000000es"));
        let mut source = Links::default();
        source.remember("1", Some("tslkffffffffffffffffffffffffffffffffes"));
        receiver.import(source.snapshot(&HashMap::new()));
        assert!(receiver.unknown("1"));
    }

    #[test]
    fn review_empty_probe_cannot_settle_a_pending_leg() {
        let client = leg_id("tslk0123456789abcdef0123456789abcdef", OrderType::StopLoss);
        let facts = LegFacts {
            legs: vec![(client, Placement::Pending)],
            ..Default::default()
        };
        let mut cascade = Cascade::default();
        assert!(
            cascade
                .join_probe("1", "BTC-USDT", UNREPORTED, &facts)
                .is_some()
        );
        cascade.after_read(Link::Probe(0), 200, r#"{"code":0,"data":[]}"#, &facts);
        assert!(
            cascade
                .detail()
                .is_some_and(|note| note.contains("may still be open"))
        );
    }

    #[test]
    fn review_import_preserves_local_links_at_capacity() {
        let mut receiver = Links::default();
        for index in 0..Links::CAP {
            receiver.remember(&index.to_string(), Some(&format!("tslk{index:032x}es")));
        }
        let first = receiver.get("0").unwrap().to_owned();
        let mut source = Links::default();
        source.remember("90000", Some("tslkffffffffffffffffffffffffffffffffes"));
        receiver.import(source.snapshot(&HashMap::new()));
        assert_eq!(receiver.get("0"), Some(first.as_str()));
        assert_eq!(receiver.placed.len(), Links::CAP);
    }

    #[test]
    fn review_import_preserves_pending_until_a_new_native_id_is_confirmed() {
        let client = leg_id("tslk0123456789abcdef0123456789abcdef", OrderType::StopLoss);
        let mut source = Links::default();
        source.pending.insert(client.clone());
        let mut receiver = Links::default();
        receiver.import(source.snapshot(&HashMap::new()));
        receiver.import(LinkState::default());
        assert!(receiver.pending.contains(&client));
        source.pending.clear();
        source.remember("701", Some(&client));
        receiver.import(source.snapshot(&HashMap::new()));
        assert_eq!(receiver.native(&client), Some("701"));
        assert!(!receiver.pending.contains(&client));
        source.pending.insert(client.clone());
        receiver.import(source.snapshot(&HashMap::new()));
        source.pending.clear();
        receiver.import(source.snapshot(&HashMap::new()));
        assert!(receiver.pending.contains(&client));
    }

    #[test]
    fn unknown_replacement_lineage_survives_handoff_and_stale_known_links() {
        let client = entry_id(
            "tslk0123456789abcdef0123456789abcdef",
            &[OrderType::StopLoss],
        );
        let mut source = Links::default();
        source.remember("1", Some(&client));
        assert!(source.replace("1", "2", false));
        assert!(source.snapshot(&HashMap::new()).valid());
        let mut receiver = Links::default();
        receiver.remember("2", Some(&client));
        receiver.import(source.snapshot(&HashMap::new()));
        assert!(receiver.unknown("2"));
        assert_eq!(receiver.get("2"), None);
        let mut stale = Links::default();
        stale.remember("2", Some(&client));
        receiver.import(stale.snapshot(&HashMap::new()));
        assert!(receiver.unknown("2"));
        assert!(receiver.replace("2", "3", true));
        assert!(receiver.unknown("3"));
        assert_eq!(receiver.get("3"), None);
    }

    #[test]
    fn invalid_or_duplicate_native_links_are_refused_before_import() {
        for placed in [
            vec![("701".into(), Some("plain".into()))],
            vec![(
                String::new(),
                Some(leg_id(
                    "tslk0123456789abcdef0123456789abcdef",
                    OrderType::StopLoss,
                )),
            )],
            vec![
                (
                    "701".into(),
                    Some(leg_id(
                        "tslk0123456789abcdef0123456789abcdef",
                        OrderType::StopLoss
                    ))
                );
                2
            ],
        ] {
            assert!(
                !LinkState {
                    placed,
                    pending: Vec::new(),
                    ..Default::default()
                }
                .valid()
            );
        }
    }
}
/// What this client knows of a leg's placement once its entry's cancel is proven.
#[derive(Clone, PartialEq)]
pub(super) enum Placement {
    /// BingX gave it this order ID (or its move's replacement's).
    Placed(String),
    /// Its placement is still queued, in flight or unconfirmed: it may yet exist.
    Pending,
    /// Not placed by this client, refused, or long forgotten.
    Unplaced,
}
/// Every cascaded leg's placement, and this client's stop moves still in
/// progress, gathered afresh for each cascade callback.
#[derive(Default)]
pub(super) struct LegFacts {
    legs: Vec<(String, Placement)>,
    pending: bool,
    pending_generation: u64,
    market_generations: HashMap<String, u64>,
    pending_markets: HashSet<String>,
    leg_markets: HashMap<String, String>,
    /// Moved orders (native ID, symbol) whose replacement isn't settled yet.
    moving: Vec<(String, String)>,
    /// Stop moves this client has admitted, by market.
    moves: HashMap<String, u64>,
}
/// A market or symbol as `moves` keys it.
pub(super) fn move_key(market: &str) -> String {
    market.replace('-', "")
}
impl LegFacts {
    pub(super) fn gather(
        command: CommandId,
        jobs: &HashMap<CommandId, Run>,
        links: &Links,
        moves: &HashMap<String, u64>,
    ) -> Self {
        let mut gathered = Self {
            pending: links.incomplete || links.pending_incomplete,
            market_generations: links.market_generations.clone(),
            pending_generation: links.pending_generation,
            moves: moves.clone(),
            ..Default::default()
        };
        for client in &links.pending {
            gathered.add_pending(
                links
                    .scopes
                    .get(client)
                    .and_then(|market| market.as_deref()),
            );
        }
        for run in jobs.values() {
            for client in run
                .writes
                .unresolved_clients()
                .filter(|client| leg_link(client))
            {
                gathered.add_pending(run.writes.market(&client));
            }
        }
        let Some(cascade) = jobs.get(&command).and_then(|run| run.job.cascade.as_ref()) else {
            return gathered;
        };
        for entry in &cascade.entries {
            for &kind in entry.legs {
                gathered
                    .leg_markets
                    .insert(leg_id(&entry.stem, kind), move_key(&entry.market));
            }
        }
        let facts = cascade
            .entries
            .iter()
            .flat_map(|entry| {
                entry
                    .legs
                    .iter()
                    .map(move |&kind| (entry, leg_id(&entry.stem, kind)))
            })
            .map(|(entry, client)| {
                let linked = !links.unknown_entry(&entry.id, entry.client.as_deref())
                    && links.get(&entry.id).is_none_or(|known| {
                        entry_link(Some(known))
                            .is_some_and(|(stem, legs)| stem == entry.stem && legs == entry.legs)
                    });
                let placement =
                    if !linked || links.pending_incomplete || links.pending.contains(&client) {
                        Placement::Pending
                    } else if let Some(id) = links.native(&client) {
                        Placement::Placed(id.to_owned())
                    } else if links.incomplete
                        || jobs.values().any(|run| {
                            run.job.steps.iter().any(|step| {
                                matches!(step.call, Call::Place)
                                    && step.params.text_value("clientOrderId")
                                        == Some(client.as_str())
                            }) || run.writes.unresolved(&client)
                        })
                    {
                        Placement::Pending
                    } else {
                        Placement::Unplaced
                    };
                (client, placement)
            })
            .collect();
        let moving = jobs
            .values()
            .filter(|run| run.job.replaces_cancelled.is_some())
            .filter(|run| {
                run.job
                    .steps
                    .iter()
                    .any(|step| matches!(step.call, Call::Place))
                    || run.writes.any_unresolved()
            })
            .filter_map(|run| run.job.guard.as_ref())
            .map(|guard| (guard.order.id.clone(), guard.order.symbol.clone()))
            .collect();
        gathered.legs = facts;
        gathered.moving = moving;
        gathered
    }
    fn moves_on(&self, market: &str) -> u64 {
        self.moves.get(&move_key(market)).copied().unwrap_or(0)
    }
    fn add_pending(&mut self, market: Option<&str>) {
        if let Some(market) = market {
            self.pending_markets.insert(move_key(market));
        } else {
            self.pending = true;
        }
    }
    fn generation(&self, market: &str) -> (u64, u64) {
        (
            self.pending_generation,
            self.market_generations
                .get(&move_key(market))
                .copied()
                .unwrap_or(0),
        )
    }
    fn pending_on(&self, market: &str) -> bool {
        self.pending
            || self.pending_markets.contains(&move_key(market))
            || self.legs.iter().any(|(client, placement)| {
                *placement == Placement::Pending
                    && self
                        .leg_markets
                        .get(client)
                        .is_none_or(|known| *known == move_key(market))
            })
    }
    /// The order this client is moving: its replacement may land later.
    fn moving(&self, id: &str) -> bool {
        self.moving.iter().any(|(moving, _)| moving == id)
    }
    /// Some stop on this market is being moved; an open-orders read can't see
    /// a replacement that hasn't landed.
    fn moving_on(&self, market: &str) -> bool {
        self.moving
            .iter()
            .any(|(_, symbol)| symbol.replace('-', "") == market.replace('-', ""))
    }
    fn get(&self, client: &str) -> Placement {
        self.legs
            .iter()
            .find(|(known, _)| known == client)
            .map_or(Placement::Unplaced, |(_, placement)| placement.clone())
    }
}
/// Case is folded, as for reply rows: BingX lower-cases client IDs, so a
/// re-cased stored link is still this entry's link.
fn linked_entry(order: &Order, links: &Links) -> Option<(String, &'static [OrderType])> {
    if !matches!(order.kind, OrderType::Limit | OrderType::Market)
        || order.filled != 0.0
        || links.unknown_entry(&order.id, order.client_order_id.as_deref())
    {
        return None;
    }
    [order.client_order_id.as_deref(), links.get(&order.id)]
        .into_iter()
        .flatten()
        .map(|id| id.trim().to_ascii_lowercase())
        .find_map(|id| entry_link(Some(&id)).map(|(stem, legs)| (stem.to_owned(), legs)))
}
/// A client ID that rules a link out: non-blank and outside the reserved
/// namespace. A full stem with a damaged mark (caller ids there are refused) proves nothing.
fn plain_id(id: &str) -> bool {
    let id = id.trim().to_ascii_lowercase();
    !id.is_empty() && !reserved(&id)
}
/// Unfilled entries whose client ID the store never knew, decided at admission
/// so a snapshot dropping the row mid-cancel can't hide one.
pub(super) fn unidentified(cx: &Cx<'_, Pending>, links: &Links, ids: &[String]) -> Vec<String> {
    ids.iter()
        .filter(|id| {
            cx.store.order(id).is_some_and(|order| {
                matches!(order.kind, OrderType::Limit | OrderType::Market)
                    && order.filled == 0.0
                    && (links.unknown_entry(id, order.client_order_id.as_deref())
                        || (order
                            .client_order_id
                            .as_deref()
                            .is_none_or(|id| !plain_id(id))
                            && links.get(id).is_none()))
            })
        })
        .cloned()
        .collect()
}
/// Decided before admission: a cascade's reads need the preflight's read role.
pub(super) fn any_linked(store: &safe_cex_engine::Store, links: &Links, ids: &[String]) -> bool {
    ids.iter().any(|id| {
        store
            .order(id)
            .is_some_and(|o| linked_entry(o, links).is_some())
    })
}

#[derive(PartialEq)]
enum State {
    /// Its cancel is queued or in flight.
    Cancelling,
    /// Its read-back is queued or in flight.
    Reading,
    /// Resolved: legs owed, or nothing more to do.
    Settled,
}
struct Linked {
    id: String,
    client: Option<String>,
    symbol: String,
    market: String,
    stem: String,
    legs: &'static [OrderType],
    /// The entry's native side; its legs close it from the other side.
    side: &'static str,
    sent: bool,
    state: State,
    /// Legs whose read or cancel is outstanding, with their native ID once read.
    owed: Vec<(OrderType, Option<String>)>,
}
impl Linked {
    fn unconfirmed(&self, reason: &str) -> String {
        format!(
            "BingX couldn’t confirm entry {} was cancelled unfilled ({reason}), so any stop-loss or take-profit placed with it may still be open. Cancel them if you no longer want them",
            self.id
        )
    }
    fn leg(&self, kind: OrderType, id: Option<&str>) -> String {
        match id {
            Some(id) => format!("{} {id} of cancelled entry {}", leg_name(kind), self.id),
            None => format!("{} of cancelled entry {}", leg_name(kind), self.id),
        }
    }
    fn leg_unknown(&self, kind: OrderType, id: Option<&str>, reason: &str) -> String {
        format!(
            "The {} may still be open ({reason}). Check your open orders and cancel it if it’s still there",
            self.leg(kind, id)
        )
    }
    fn settle_leg(&mut self, kind: OrderType) {
        self.owed.retain(|(owed, _)| *owed != kind);
    }
    fn hedge_side(&self) -> &'static str {
        if self.side == "BUY" { "LONG" } else { "SHORT" }
    }
}

/// An entry whose client ID the store never knew, with where its legs would be.
struct Unidentified {
    id: String,
    market: String,
    cause: &'static str,
}
/// One read of a symbol's open orders, deciding the confirmed cancels of its
/// unidentified entries, or the legs of linked entries this client has no order
/// ID for: no conditional order open means no leg can be left.
struct Probe {
    market: String,
    /// Why these entries' legs can't be read one by one.
    cause: &'static str,
    entries: Vec<String>,
    /// Queued or in flight; once read, any warning is in `notes`.
    reading: bool,
    warned: bool,
    pending: bool,
    pending_generation: (u64, u64),
    /// A stop move on the market was unsettled when this read was queued.
    moving: bool,
    /// Stop moves admitted on the market when this read was queued: a move
    /// admitted since may have landed its replacement after the snapshot.
    moves: u64,
}
impl Probe {
    fn note(&self, reason: &str) -> String {
        missed_note(&self.entries, reason)
    }
}

#[derive(Default)]
pub(super) struct Cascade {
    entries: Vec<Linked>,
    unidentified: Vec<Unidentified>,
    probes: Vec<Probe>,
    /// Native IDs this command cancels anyway.
    cancelling: Vec<String>,
    /// Legs read by their native ID, reported on their own path.
    placed: Vec<String>,
    /// Probes, queued after every cancel already in the command.
    deferred: Vec<Step>,
    notes: Vec<String>,
}

/// Links each unfilled linked entry's cancel to its legs, and notes each
/// unidentified one for its symbol's open-orders read. The command then runs as
/// one serial Plan, so the cascade's reads and cancels can follow each entry.
pub(super) fn attach(
    cx: &Cx<'_, Pending>,
    links: &Links,
    job: &mut Job,
    ids: &[String],
    unidentified: &[String],
) {
    let mut cascade = Cascade {
        cancelling: ids.to_vec(),
        unidentified: unidentified
            .iter()
            .filter_map(|id| {
                let order = cx.store.order(id)?;
                Some(Unidentified {
                    id: id.clone(),
                    market: cx.store.market(&order.symbol)?.id.clone(),
                    cause: if links.unknown_entry(id, order.client_order_id.as_deref()) {
                        "BingX didn’t confirm the replacement’s protection relationship"
                    } else {
                        UNREPORTED
                    },
                })
            })
            .collect(),
        ..Cascade::default()
    };
    for step in &mut job.steps {
        let Call::Cancel { ids, link, .. } = &mut step.call else {
            continue;
        };
        let Some(order) = ids.first().and_then(|id| cx.store.order(id)) else {
            continue;
        };
        let (Some((stem, legs)), Some(market)) =
            (linked_entry(order, links), cx.store.market(&order.symbol))
        else {
            continue;
        };
        if cascade.entries.iter().any(|e| e.id == order.id) {
            continue;
        }
        *link = Some(Link::Entry(cascade.entries.len()));
        cascade.entries.push(Linked {
            id: order.id.clone(),
            client: order
                .client_order_id
                .as_ref()
                .map(|client| client.trim().to_ascii_lowercase())
                .filter(|client| !client.is_empty()),
            symbol: order.symbol.clone(),
            market: market.id.clone(),
            stem: stem.to_owned(),
            legs,
            side: side(order.side),
            sent: false,
            state: State::Cancelling,
            owed: Vec::new(),
        });
    }
    if !cascade.entries.is_empty() || !cascade.unidentified.is_empty() {
        job.continue_on_error = false;
        job.continue_after_refusal = true;
        job.cascade = Some(cascade);
    }
}

/// One order row, read field by field: a field of an unexpected type or null
/// reads as absent, so an unverified reply shape never drops the whole row and
/// with it a check that fails closed. Only a missing order id does.
struct Row {
    order_id: String,
    symbol: String,
    side: String,
    position_side: String,
    kind: String,
    status: String,
    executed_qty: Option<f64>,
    client_order_id: String,
    reduce_only: bool,
}
/// Any JSON value, so no field of an unexpected type fails the row.
#[derive(Deserialize)]
#[serde(untagged)]
enum Scalar {
    Text(String),
    Number(serde_json::Number),
    Bool(bool),
    Other(serde::de::IgnoredAny),
}
impl Scalar {
    fn text(field: &Option<Self>) -> String {
        match field {
            Some(Self::Text(text)) => text.clone(),
            _ => String::new(),
        }
    }
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawRow {
    #[serde(default)]
    order_id: Option<Scalar>,
    #[serde(default, rename = "orderID")]
    order_id_alias: Option<Scalar>,
    #[serde(default)]
    symbol: Option<Scalar>,
    #[serde(default)]
    side: Option<Scalar>,
    #[serde(default)]
    position_side: Option<Scalar>,
    #[serde(default, rename = "type")]
    kind: Option<Scalar>,
    #[serde(default)]
    status: Option<Scalar>,
    #[serde(default)]
    executed_qty: Option<Scalar>,
    #[serde(default)]
    client_order_id: Option<Scalar>,
    #[serde(default)]
    reduce_only: Option<Scalar>,
}
#[derive(Deserialize)]
struct Nested<'a> {
    /// Present at all, even `null`, it alone decides the row.
    #[serde(default, borrow, deserialize_with = "present")]
    order: Option<&'a serde_json::value::RawValue>,
}
/// Keeps a present `null` as a value rather than reading it as absent.
fn present<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<&'de serde_json::value::RawValue>, D::Error> {
    <&serde_json::value::RawValue>::deserialize(deserializer).map(Some)
}
impl Row {
    fn read(raw: RawRow) -> Option<Self> {
        // The acknowledgement decoder also accepts the legacy `orderID` alias.
        let order_id = [&raw.order_id, &raw.order_id_alias]
            .into_iter()
            .find_map(|field| match field {
                Some(Scalar::Text(id)) if !id.trim().is_empty() => Some(id.clone()),
                Some(Scalar::Number(id)) if id.is_u64() => Some(id.to_string()),
                _ => None,
            })?;
        let executed_qty = match &raw.executed_qty {
            Some(Scalar::Text(n)) => n.parse().ok(),
            Some(Scalar::Number(n)) => n.as_f64(),
            _ => None,
        };
        let reduce_only = match &raw.reduce_only {
            Some(Scalar::Bool(flag)) => *flag,
            Some(Scalar::Text(flag)) => flag.eq_ignore_ascii_case("true"),
            Some(Scalar::Number(flag)) => flag.as_f64() == Some(1.0),
            _ => false,
        };
        Some(Self {
            order_id,
            symbol: Scalar::text(&raw.symbol),
            side: Scalar::text(&raw.side),
            position_side: Scalar::text(&raw.position_side),
            kind: Scalar::text(&raw.kind),
            status: Scalar::text(&raw.status),
            executed_qty,
            // Blank reads as absent; case is folded so a re-cased link still reads
            // as a link and never as a plain id that rules one out.
            client_order_id: Scalar::text(&raw.client_order_id)
                .trim()
                .to_ascii_lowercase(),
            reduce_only,
        })
    }
    fn id(&self) -> String {
        self.order_id.clone()
    }
    fn filled(&self) -> Option<f64> {
        self.executed_qty.filter(|n| n.is_finite() && *n >= 0.0)
    }
    fn cancelled(&self) -> bool {
        matches!(self.status.as_str(), "CANCELED" | "CANCELLED" | "EXPIRED")
    }
    fn reduce_only(&self) -> bool {
        self.reduce_only
    }
}
#[derive(Deserialize)]
struct Reply<'a> {
    code: i64,
    #[serde(default, borrow)]
    msg: Cow<'a, str>,
    #[serde(default, borrow)]
    data: Option<&'a serde_json::value::RawValue>,
}
/// The order row of a cancel or query reply: `data.order`, or `data` itself.
/// A present `data.order` alone decides: an unreadable one yields no row (which
/// fails closed), never the outer object's fields.
fn row(data: Option<&serde_json::value::RawValue>) -> Option<Row> {
    // Serde reads a derived struct from a JSON array positionally; only an
    // object is an order row.
    let object = |json: &str| json.trim_start().starts_with('{');
    let data = data?.get();
    if !object(data) {
        return None;
    }
    let read = |json: &str| {
        object(json)
            .then(|| serde_json::from_str::<RawRow>(json).ok())
            .flatten()
            .and_then(Row::read)
    };
    match serde_json::from_str::<Nested<'_>>(data) {
        Ok(Nested { order: Some(order) }) => read(order.get()),
        Ok(_) => read(data),
        Err(_) => None,
    }
}
fn reply(status: u16, body: &str) -> Result<Reply<'_>, String> {
    if !(200..300).contains(&status) {
        return Err(format!("HTTP {status}"));
    }
    serde_json::from_str::<Reply<'_>>(body).map_err(|_| "unreadable reply".to_owned())
}
fn absent(reply: &Reply<'_>) -> bool {
    reply.code == 80016 || context::missing_order(reply.code, &reply.msg)
}
/// How the order in this one-order reply ended (TEAL-1262); `None` while it is live or
/// not the one asked for.
pub(crate) fn order_end(body: &str, id: &str) -> Option<OrderEnd> {
    let reply = serde_json::from_str::<Reply<'_>>(body).ok()?;
    let row = (reply.code == 0).then(|| row(reply.data))??;
    if row.id() != id {
        return None;
    }
    match row.status.as_str() {
        "FILLED" => Some(OrderEnd::Filled(None)),
        "FAILED" | "REJECTED" => Some(OrderEnd::Cancelled),
        _ => row.cancelled().then_some(OrderEnd::Cancelled),
    }
}
fn read_step(link: Link, params: Params) -> Step {
    Step {
        receipts: Vec::new(),
        method: Method::Get,
        path: if matches!(link, Link::Probe(_)) {
            OPEN_ORDERS
        } else {
            ORDER
        },
        params,
        call: Call::Read { link },
        role: None,
    }
}
/// The rows of an open-orders reply: `data.orders`, or `data` itself. Any row
/// this reader can't identify fails the whole read, so none is silently skipped.
fn open_rows(data: Option<&serde_json::value::RawValue>) -> Result<Vec<Row>, String> {
    #[derive(Deserialize)]
    struct Orders<'a> {
        #[serde(borrow)]
        orders: Vec<&'a serde_json::value::RawValue>,
    }
    let data = data.map(|data| data.get()).unwrap_or_default();
    let rows = if data.trim_start().starts_with('[') {
        serde_json::from_str::<Vec<&serde_json::value::RawValue>>(data).ok()
    } else {
        serde_json::from_str::<Orders<'_>>(data)
            .ok()
            .map(|orders| orders.orders)
    }
    .ok_or("unreadable open orders")?;
    rows.into_iter()
        .map(|raw| {
            raw.get()
                .trim_start()
                .starts_with('{')
                .then(|| serde_json::from_str::<RawRow>(raw.get()).ok())
                .flatten()
                .and_then(Row::read)
                .ok_or_else(|| "unreadable open order".to_owned())
        })
        .collect()
}

impl Cascade {
    pub(super) fn confirms_leg(
        &self,
        index: usize,
        kind: OrderType,
        id: &str,
        facts: &LegFacts,
    ) -> bool {
        self.entries.get(index).is_some_and(|entry| {
            matches!(facts.get(&leg_id(&entry.stem, kind)), Placement::Placed(known) if known == id)
        })
    }

    /// A confirmed cancel of an unidentified entry joins its symbol's one
    /// open-orders read, queued after every cancel when it is the first.
    pub(super) fn probe(&mut self, id: &str, facts: &LegFacts) -> Option<Step> {
        let Some((market, cause)) = self
            .unidentified
            .iter()
            .find(|entry| entry.id == id)
            .map(|entry| (entry.market.clone(), entry.cause))
        else {
            // Never noted at admission: fail closed.
            self.notes.push(unreported(id));
            return None;
        };
        self.join_probe(id, &market, cause, facts)
    }

    /// One open-orders read per symbol and cause; later entries join it.
    fn join_probe(
        &mut self,
        id: &str,
        market: &str,
        cause: &'static str,
        facts: &LegFacts,
    ) -> Option<Step> {
        if let Some(probe) = self
            .probes
            .iter_mut()
            .find(|probe| probe.reading && probe.market == market && probe.cause == cause)
        {
            probe.entries.push(id.to_owned());
            return None;
        }
        let index = self.probes.len();
        self.probes.push(Probe {
            market: market.to_owned(),
            cause,
            entries: vec![id.to_owned()],
            reading: true,
            warned: false,
            pending: facts.pending_on(market),
            pending_generation: facts.generation(market),
            moving: facts.moving_on(market),
            moves: facts.moves_on(market),
        });
        Some(read_step(
            Link::Probe(index),
            Params::new().str("symbol", market),
        ))
    }

    /// Probes a linked entry's cancel queued, to follow every cancel in the command.
    pub(super) fn deferred(&mut self) -> Vec<Step> {
        std::mem::take(&mut self.deferred)
    }

    pub(super) fn sent(&mut self, link: Link) {
        if let Link::Entry(index) = link {
            self.entries[index].sent = true;
        }
    }

    /// A cancel that never left: the entry stays open, or the leg does, by name.
    pub(super) fn not_sent(&mut self, link: Link, reason: &str) {
        match link {
            Link::Entry(index) => self.entries[index].state = State::Settled,
            // Reads never come here; a probe left reading is named by `pending`.
            Link::Probe(_) => {}
            Link::Leg(index, kind) => {
                let entry = &mut self.entries[index];
                let id = entry
                    .owed
                    .iter()
                    .find(|(owed, _)| *owed == kind)
                    .and_then(|(_, id)| id.clone());
                let note = entry.leg_unknown(kind, id.as_deref(), reason);
                entry.settle_leg(kind);
                self.notes.push(note);
            }
        }
    }

    /// Decides from the entry's proven row: only a cancel with zero fill reads its legs.
    fn decide(
        &mut self,
        index: usize,
        row: &Row,
        steps: &mut Vec<Step>,
        facts: &LegFacts,
    ) -> Result<(), String> {
        let entry = &mut self.entries[index];
        entry.state = State::Settled;
        if row.id() != entry.id {
            return Err("BingX answered for another order".into());
        }
        if !row.client_order_id.is_empty()
            && (entry
                .client
                .as_ref()
                .is_some_and(|client| *client != row.client_order_id)
                || (entry.client.is_none()
                    && reserved(&row.client_order_id)
                    && entry_link(Some(&row.client_order_id))
                        .is_none_or(|(stem, _)| stem != entry.stem)))
        {
            return Err("its client ID doesn’t match".into());
        }
        let filled = row.filled().ok_or("its fill is unreadable")?;
        if filled > 0.0 {
            // A partly filled entry keeps its legs unchanged.
            return Ok(());
        }
        if !row.cancelled() {
            return Err(format!("its status is {}", row.status));
        }
        let mut unplaced = false;
        for &kind in entry.legs {
            match facts.get(&leg_id(&entry.stem, kind)) {
                Placement::Placed(id) => {
                    steps.push(read_step(
                        Link::Leg(index, kind),
                        Params::new()
                            .str("symbol", &entry.market)
                            .str("orderId", &id),
                    ));
                    self.placed.push(id.clone());
                    entry.owed.push((kind, Some(id)));
                }
                // An open-orders read can't see a leg that isn't placed yet.
                Placement::Pending => self.notes.push(entry.leg_unknown(
                    kind,
                    None,
                    "its placement hasn’t been confirmed yet",
                )),
                Placement::Unplaced => unplaced = true,
            }
        }
        if unplaced {
            let (id, market) = (entry.id.clone(), entry.market.clone());
            let probe = self.join_probe(&id, &market, UNPLACED, facts);
            self.deferred.extend(probe);
        }
        Ok(())
    }

    /// After a linked entry's cancel: its own reply proves zero fill, or it is read back.
    pub(super) fn after_entry_cancel(
        &mut self,
        index: usize,
        body: &str,
        result: &Result<Vec<String>, VenueError>,
        facts: &LegFacts,
    ) -> Vec<Step> {
        let mut steps = Vec::new();
        match result {
            Ok(_) => {
                let parsed = serde_json::from_str::<Reply<'_>>(body).ok();
                // Proof is the entry's row, terminal or partly filled, with a readable fill.
                let proof = parsed
                    .as_ref()
                    .and_then(|reply| row(reply.data))
                    .filter(|row| {
                        row.id() == self.entries[index].id
                            && row
                                .filled()
                                .is_some_and(|filled| filled > 0.0 || row.cancelled())
                    });
                match proof {
                    Some(row) => {
                        if let Err(reason) = self.decide(index, &row, &mut steps, facts) {
                            let note = self.entries[index].unconfirmed(&reason);
                            self.notes.push(note);
                        }
                    }
                    // Already gone, or a reply without its row: what happened decides.
                    None => {
                        let entry = &mut self.entries[index];
                        entry.state = State::Reading;
                        steps.push(read_step(
                            Link::Entry(index),
                            Params::new()
                                .str("symbol", &entry.market)
                                .str("orderId", &entry.id),
                        ));
                    }
                }
            }
            // A refused cancel left the entry open; an unknown one is named at the end.
            Err(error) if error.outcome != Some(Outcome::Unknown) => {
                self.entries[index].state = State::Settled;
            }
            Err(_) => {}
        }
        steps
    }

    /// After a leg's cancel. A refusal names the leg; an unknown one stays owed.
    pub(super) fn after_leg_cancel(
        &mut self,
        index: usize,
        kind: OrderType,
        result: &Result<Vec<String>, VenueError>,
    ) {
        let entry = &mut self.entries[index];
        match result {
            Ok(_) => entry.settle_leg(kind),
            Err(error) if error.outcome != Some(Outcome::Unknown) => {
                let id = entry
                    .owed
                    .iter()
                    .find(|(owed, _)| *owed == kind)
                    .and_then(|(_, id)| id.clone());
                let note = format!(
                    "The {} may still be open: {}",
                    entry.leg(kind, id.as_deref()),
                    error.message
                );
                entry.settle_leg(kind);
                self.notes.push(note);
            }
            Err(_) => {}
        }
    }

    /// The caller's order a linked entry's link names.
    pub(super) fn entry_id(&self, link: Link) -> Option<&str> {
        match link {
            Link::Entry(index) => Some(&self.entries[index].id),
            _ => None,
        }
    }
    /// A cascade read's reply: the entry's own row, or one leg's.
    pub(super) fn after_read(
        &mut self,
        link: Link,
        status: u16,
        body: &str,
        facts: &LegFacts,
    ) -> Vec<Step> {
        let mut steps = Vec::new();
        let parsed = reply(status, body);
        match link {
            Link::Probe(index) => {
                let candidates = parsed.and_then(|reply| {
                    if reply.code != 0 {
                        return Err(format!("BingX {}: {}", reply.code, reply.msg));
                    }
                    open_rows(reply.data)
                });
                // Any order that isn't plain may be a leg; this command's own cancels aren't.
                let candidates = candidates.map(|rows| {
                    rows.into_iter()
                        .filter(|row| {
                            !matches!(row.kind.as_str(), "LIMIT" | "MARKET")
                                && !self.cancelling.contains(&row.id())
                                && !self.placed.contains(&row.id())
                        })
                        .map(|row| format!("{} ({} {})", row.id(), row.kind, row.side))
                        .collect::<Vec<_>>()
                });
                let probe = &mut self.probes[index];
                probe.reading = false;
                let cause = probe.cause;
                // Any move overlapping this read may land a replacement it can't see.
                let moving = probe.moving
                    || facts.moving_on(&probe.market)
                    || facts.moves_on(&probe.market) != probe.moves;
                let pending = probe.pending
                    || facts.pending_on(&probe.market)
                    || probe.pending_generation != facts.generation(&probe.market);
                let note = match candidates {
                    Ok(candidates) if candidates.is_empty() && !moving && !pending => None,
                    Ok(candidates) if candidates.is_empty() && pending => Some(probe.note(&format!(
                        "{cause}, and an unconfirmed stop-loss or take-profit placement may still complete after the check"
                    ))),
                    Ok(candidates) if candidates.is_empty() => Some(probe.note(&format!(
                        "{cause}, and a stop-loss or take-profit on the symbol was being moved during the check"
                    ))),
                    Ok(candidates) => Some(probe.note(&format!(
                        "{cause}, and BingX reports these conditional orders open on the symbol: {}",
                        listed(&candidates)
                    ))),
                    Err(reason) => Some(probe.note(&format!(
                        "{cause}, and its open orders couldn’t be checked ({reason})"
                    ))),
                };
                if let Some(note) = note {
                    probe.warned = true;
                    self.notes.push(note);
                }
            }
            Link::Entry(index) => {
                let decided = parsed.and_then(|reply| {
                    if reply.code != 0 {
                        return Err(format!("BingX {}: {}", reply.code, reply.msg));
                    }
                    row(reply.data).ok_or_else(|| "unreadable order row".to_owned())
                });
                let decided = decided.and_then(|row| self.decide(index, &row, &mut steps, facts));
                self.entries[index].state = State::Settled;
                if let Err(reason) = decided {
                    let note = self.entries[index].unconfirmed(&reason);
                    self.notes.push(note);
                }
            }
            Link::Leg(index, kind) => {
                let entry = &self.entries[index];
                let expected = leg_id(&entry.stem, kind);
                let placed = entry
                    .owed
                    .iter()
                    .find(|(owed, _)| *owed == kind)
                    .and_then(|(_, id)| id.clone());
                let live = parsed.and_then(|reply| {
                    if absent(&reply) {
                        // BingX gave this leg its ID, so an absence never proves it gone.
                        return Err("BingX has no record of it".to_owned());
                    }
                    if reply.code != 0 {
                        return Err(format!("BingX {}: {}", reply.code, reply.msg));
                    }
                    let row = row(reply.data).ok_or("unreadable order row")?;
                    // BingX drops a TRIGGER_MARKET order's client ID; any it keeps must match.
                    if placed.as_ref() != Some(&row.order_id)
                        || !(row.client_order_id.is_empty() || row.client_order_id == expected)
                        || row.symbol.replace('-', "") != entry.market.replace('-', "")
                        // A leg this client moved is placed as placement picks today.
                        || !matches!(
                            row.kind.as_str(),
                            "TRIGGER_MARKET" | "STOP_MARKET" | "TAKE_PROFIT_MARKET"
                        )
                        || row.side.is_empty()
                        || row.side == entry.side
                        // Hedge mode closes through the entry's own position side instead.
                        || !(row.reduce_only() || row.position_side == entry.hedge_side())
                    {
                        return Err("its row doesn’t match the entry".to_owned());
                    }
                    match row.status.as_str() {
                        "NEW" | "PENDING" | "WORKING" | "PARTIALLY_FILLED" | "PARTIALLYFILLED" => {
                            Ok(Leg::Open(row.id()))
                        }
                        "FILLED" | "FAILED" => Ok(Leg::Gone),
                        "CANCELED" | "CANCELLED" | "EXPIRED" => Ok(Leg::Cancelled(row.id())),
                        status => Err(format!("its status is {status}")),
                    }
                });
                let entry = &mut self.entries[index];
                match live {
                    Ok(Leg::Open(id)) if !matches!(facts.get(&expected), Placement::Placed(now) if now == id) =>
                    {
                        let note = entry.leg_unknown(
                            kind,
                            Some(&id),
                            "its placement or entry link changed during the check",
                        );
                        entry.settle_leg(kind);
                        self.notes.push(note);
                    }
                    Ok(Leg::Open(id)) if !self.cancelling.contains(&id) => {
                        if let Some(owed) = entry.owed.iter_mut().find(|(owed, _)| *owed == kind) {
                            owed.1 = Some(id.clone());
                        }
                        steps.push(Step {
                            receipts: Vec::new(),
                            method: Method::Delete,
                            path: ORDER,
                            params: Params::new()
                                .str("symbol", &entry.market)
                                .str("orderId", &id),
                            call: Call::Cancel {
                                ids: vec![id],
                                symbol: entry.symbol.clone(),
                                // Just read open, so "order not exist" proves nothing.
                                absent_ok: false,
                                link: Some(link),
                            },
                            role: None,
                        });
                    }
                    // Cancelled elsewhere, perhaps moved: whatever replaced it is unknown here.
                    // Moved by this client: its replacement is open or still landing.
                    Ok(Leg::Cancelled(id))
                        if facts.moving(&id)
                            || matches!(facts.get(&expected), Placement::Placed(now) if now != id) =>
                    {
                        let note = entry.leg_unknown(kind, Some(&id), "it is being moved");
                        entry.settle_leg(kind);
                        self.notes.push(note);
                    }
                    Ok(Leg::Cancelled(id)) if !self.cancelling.contains(&id) => {
                        entry.settle_leg(kind);
                        let (id, market) = (entry.id.clone(), entry.market.clone());
                        let probe = self.join_probe(&id, &market, UNPLACED, facts);
                        self.deferred.extend(probe);
                    }
                    // Gone, or this command's own cancel of it reports it.
                    Ok(_) => entry.settle_leg(kind),
                    Err(reason) => {
                        let note = entry.leg_unknown(kind, placed.as_deref(), &reason);
                        entry.settle_leg(kind);
                        self.notes.push(note);
                    }
                }
            }
        }
        steps
    }

    /// Every unresolved leg, and every cascade call left unsent or unproven, by name.
    fn pending(&self) -> Vec<String> {
        let mut notes = self.notes.clone();
        for entry in &self.entries {
            match entry.state {
                State::Cancelling if entry.sent => notes.push(entry.unconfirmed("not confirmed")),
                State::Reading => notes.push(entry.unconfirmed("not checked")),
                _ => {}
            }
            for (kind, id) in &entry.owed {
                notes.push(entry.leg_unknown(*kind, id.as_deref(), "not confirmed"));
            }
        }
        for probe in self.probes.iter().filter(|probe| probe.reading) {
            notes.push(probe.note(&format!(
                "{}, and its open orders weren’t checked",
                probe.cause
            )));
        }
        notes
    }

    /// The terminal detail, compacted to the entries when it would overflow.
    pub(super) fn detail(&self) -> Option<String> {
        let notes = self.pending();
        if notes.is_empty() {
            return None;
        }
        let detailed = notes.join(". ");
        if detailed.len() <= NOTE_BUDGET {
            return Some(detailed);
        }
        let mut text = "BingX couldn’t confirm every order this cancel covered was cancelled; \
            stop-loss and take-profit orders may still be open. Check your open orders, \
            including those of entries"
            .to_owned();
        let ids: Vec<&str> = self
            .entries
            .iter()
            .map(|entry| entry.id.as_str())
            .chain(
                self.probes
                    .iter()
                    .filter(|probe| probe.reading || probe.warned)
                    .flat_map(|probe| probe.entries.iter().map(String::as_str))
                    // A linked entry's own probe names it once, with the entries.
                    .filter(|id| !self.entries.iter().any(|entry| entry.id == *id)),
            )
            .collect();
        let mut listed = 0;
        for id in &ids {
            if text.len() + id.len() + 24 > NOTE_BUDGET {
                break;
            }
            text.push_str(if listed == 0 { " " } else { ", " });
            text.push_str(id);
            listed += 1;
        }
        if listed < ids.len() {
            text.push_str(&format!(" and {} more", ids.len() - listed));
        }
        Some(text)
    }
}

/// One of the user's own cancels, not a cascade's leg cancel.
fn user_cancel(step: &&Step) -> bool {
    matches!(
        step.call,
        Call::Cancel {
            link: None | Some(Link::Entry(_)),
            ..
        }
    )
}
/// The user's own cancels a cascade's serial Plan has not attempted yet.
fn unattempted(job: &Job) -> Vec<&Step> {
    if job.cascade.is_none() {
        return Vec::new();
    }
    job.steps.iter().filter(user_cancel).collect()
}
fn not_attempted(cause: &str) -> VenueError {
    not_sent(format!(
        "Not attempted after an earlier cancel failed: {cause}"
    ))
}
fn skipped_note(steps: &[&Step], cause: &str, budget: usize) -> Option<String> {
    let ids: Vec<&str> = steps
        .iter()
        .flat_map(|step| match &step.call {
            Call::Cancel { ids, .. } => ids.iter().map(String::as_str).collect(),
            _ => Vec::new(),
        })
        .collect();
    if ids.is_empty() {
        return None;
    }
    let mut text = format!("Not cancelled, because an earlier cancel failed ({cause}):");
    let mut listed = 0;
    for id in &ids {
        if text.len() + id.len() + 24 > budget {
            break;
        }
        text.push_str(if listed == 0 { " " } else { ", " });
        text.push_str(id);
        listed += 1;
    }
    if listed < ids.len() {
        text.push_str(&format!(" and {} more", ids.len() - listed));
    }
    Some(text)
}
const UNREPORTED: &str = "BingX didn’t report its client ID";
/// A linked entry's leg this client has no current order ID for; BingX can't
/// find a TRIGGER_MARKET order by its client ID.
const UNPLACED: &str = "their order IDs aren’t known here";
/// A placed leg's row, as Query Order reports it.
enum Leg {
    Open(String),
    Gone,
    Cancelled(String),
}
/// Candidate orders, named up to a bound and then counted.
fn listed(names: &[String]) -> String {
    const SHOWN: usize = 12;
    let mut text = names
        .iter()
        .take(SHOWN)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if names.len() > SHOWN {
        text.push_str(&format!(" and {} more", names.len() - SHOWN));
    }
    text
}
fn missed_note(ids: &[String], reason: &str) -> String {
    let (entries, were, it) = match ids {
        [id] => (format!("Entry {id}"), "was", "it"),
        ids => (format!("Entries {}", ids.join(", ")), "were", "them"),
    };
    format!(
        "{entries} {were} cancelled, but any stop-loss or take-profit placed with {it} may still be open: {reason}. Check your open orders and cancel them if you no longer want them"
    )
}
/// An unidentified entry with no open-orders read to decide it: fail closed.
pub(super) fn unreported(id: &str) -> String {
    missed_note(&[id.to_owned()], UNREPORTED)
}
/// A confirmed cancel whose legs this command can't follow.
pub(super) enum Missed {
    /// Its reply revealed a link the store didn't hold: its legs are named.
    Revealed(String),
    /// Its client ID is unknown: its symbol's open orders decide (TEAL-196).
    Unidentified,
}
/// A cancelled entry the command can't follow: its reply reveals a link, or the
/// store never knew its client ID. The latter succeeds only when its own reply
/// row rules the link out with a plain client ID or a proven fill, or when its
/// symbol's open-orders read finds no conditional order. An already-gone reply
/// is ruling 5.
pub(super) fn missed_link(
    store: &safe_cex_engine::Store,
    links: &Links,
    body: &str,
    ids: &[String],
    absent: bool,
    unidentified: &[String],
) -> Option<Missed> {
    let [id] = ids else { return None };
    let own = serde_json::from_str::<Reply<'_>>(body)
        .ok()
        .and_then(|reply| row(reply.data))
        .filter(|row| row.id() == *id);
    // A fill keeps the legs; an unreadable one can't rule a link out.
    let filled = own
        .as_ref()
        .is_some_and(|row| row.filled().is_some_and(|filled| filled > 0.0));
    // The cancel already succeeded, so a row without its status still counts, and
    // so does a link the store learnt while the cancel was in flight.
    let revealed = own
        .as_ref()
        .is_some_and(|row| entry_link(Some(&row.client_order_id)).is_some())
        || store
            .order(id)
            .is_some_and(|order| linked_entry(order, links).is_some());
    let unknown = unidentified.iter().any(|known| known == id);
    let ruled_out = own
        .as_ref()
        .is_some_and(|row| plain_id(&row.client_order_id))
        && !links.unknown(id);
    if filled {
        None
    } else if revealed {
        Some(Missed::Revealed(missed_note(
            ids,
            "BingX hadn’t reported its link yet",
        )))
    } else if unknown && !absent && !ruled_out {
        Some(Missed::Unidentified)
    } else {
        None
    }
}

/// Room the skipped list always keeps to name its cause and count.
const SKIPPED_FLOOR: usize = 240;

/// The engine seals a 408/5xx itself, with no later venue callback.
const SEALED_CAUSE: &str = "BingX didn’t confirm it";

impl Run {
    /// What the terminal must still name: the cascade's unresolved legs, and the
    /// legs of entries whose link the store never knew.
    pub(super) fn cascade_detail(&self) -> Option<String> {
        let notes: Vec<String> = self
            .job
            .cascade
            .as_ref()
            .and_then(Cascade::detail)
            .into_iter()
            .chain(self.job.missed.iter().cloned())
            .collect();
        (!notes.is_empty()).then(|| notes.join(". "))
    }
    /// A command whose own calls all completed still fails while a leg is unresolved.
    pub(super) fn cascade_refusal(&self) -> Option<VenueError> {
        self.cascade_detail().map(|_| {
            VenueError::new(
                "BingX cancelled the entry, but not every stop-loss or take-profit placed with it",
            )
            .kind(ErrorKind::Rejected)
            .outcome(Outcome::Rejected)
        })
    }
    /// A cascade's serial Plan ending early: every cancel it never attempted is
    /// reported not cancelled, with the cause, in its row and in the terminal text.
    pub(super) fn abandon(&mut self, cause: &VenueError) {
        if self.job.cascade.is_none() {
            return;
        }
        let steps = std::mem::take(&mut self.job.steps);
        let skipped: Vec<&Step> = steps.iter().filter(user_cancel).collect();
        for step in &skipped {
            let write = self.writes.begin(step);
            self.writes
                .record_failure(write, &step.call, not_attempted(&cause.message));
        }
        if let (Some(note), Some(cascade)) = (
            skipped_note(&skipped, &cause.message, NOTE_BUDGET),
            self.job.cascade.as_mut(),
        ) {
            cascade.notes.push(note);
        }
    }

    /// An engine-sealed terminal carries the same report: rows, legs and skipped cancels.
    /// What an engine-sealed failure of the call now in flight must name.
    pub(super) fn sealed_detail(&self) -> Option<String> {
        // One budget for both parts: the engine's note field cuts past ~4 KB with
        // no count, so the skipped list takes what the leg report leaves.
        let skipped = unattempted(&self.job);
        let legs = self.cascade_detail();
        let room = NOTE_BUDGET
            .saturating_sub(legs.as_ref().map_or(0, String::len))
            .max(SKIPPED_FLOOR);
        let detail: Vec<String> = legs
            .into_iter()
            .chain(skipped_note(&skipped, SEALED_CAUSE, room))
            .collect();
        (!detail.is_empty()).then(|| detail.join(". "))
    }

    /// An engine-sealed terminal's rows: every cancel not attempted, with the cause.
    pub(super) fn sealed_evidence(
        &self,
        proof: &mut safe_cex_engine::request_context::UnprovenEvidence,
    ) {
        let skipped = unattempted(&self.job);
        if skipped.is_empty() {
            self.writes.evidence(proof);
        } else {
            let error = not_attempted(SEALED_CAUSE);
            proof.write_plan(&self.writes.with_unsent(&skipped, &error));
        }
        if let Some(detail) = self.sealed_detail() {
            proof.note(&detail);
        }
    }
}

impl Job {
    /// A cascade read is a Read call; a cascade's cancels keep their proven-refusal
    /// resend, as when they ran as independent calls.
    pub(super) fn next_call(&self) -> safe_cex_engine::request_context::plan::SerialCall {
        use safe_cex_engine::request_context::{Operation, plan::SerialCall};
        match self.steps.front().map(|step| &step.call) {
            Some(Call::Read { .. }) => SerialCall {
                operation: Operation::Read,
                attempts: 1,
                ..SERIAL
            },
            // A late confirmation keeps the warning, so its bound is short.
            Some(Call::Reprove { .. }) => SerialCall {
                operation: Operation::Read,
                attempts: 1,
                timeout_ms: 5_000,
                ..SERIAL
            },
            Some(Call::Cancel { .. }) if self.cascade.is_some() => SERIAL,
            _ => SerialCall {
                attempts: 1,
                ..SERIAL
            },
        }
    }
}
