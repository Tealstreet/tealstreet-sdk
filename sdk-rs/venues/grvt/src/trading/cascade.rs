//! Entry-cancel TP/SL cascade (TEAL-19 option c, TEAL-183). GRVT keeps a
//! bracket's legs as standalone reduce-only trigger orders and leaves them open
//! when only the entry is cancelled, so a bracket shares one client ID stem and
//! cancelling its unfilled entry cancels the legs in the same command.
use super::*;
use crate::account::{Row, Sighting};

/// Every link starts here and is exactly `LINK_LEN` digits. Generated plain IDs
/// are at most 10 digits and caller IDs of this shape are refused.
const LINK_PREFIX: &str = "71";
const LINK_LEN: usize = 19;
/// `71` and a 15-digit stem; the entry then adds `1` and its mark, each leg `20` or `30`.
const STEM_LEN: usize = 17;
/// Terminal text is budgeted (about 4 KB); past this the entries are listed instead.
const NOTE_BUDGET: usize = 3_500;
/// A failure's cause is cut to this many characters before it joins a note.
const CAUSE_BUDGET: usize = 500;

/// A new bracket's stem.
pub(super) fn bracket_stem(cx: &Cx<'_, Pending>) -> Result<String, String> {
    let mut bytes = [0u8; 8];
    cx.fill_entropy(&mut bytes)?;
    Ok(format!(
        "{LINK_PREFIX}{:015}",
        u64::from_be_bytes(bytes) % 1_000_000_000_000_000
    ))
}
/// The entry's last digit names the legs it was placed with.
pub(super) fn entry_id(stem: &str, legs: &[OrderType]) -> String {
    let mark = match legs {
        [OrderType::StopLoss] => '1',
        [OrderType::TakeProfit] => '2',
        _ => '3',
    };
    format!("{stem}1{mark}")
}
pub(super) fn leg_id(stem: &str, kind: OrderType) -> String {
    format!(
        "{stem}{}0",
        if kind == OrderType::StopLoss {
            '2'
        } else {
            '3'
        }
    )
}
/// The whole shape belongs to links, so a caller ID never reads as one.
pub(super) fn reserved(id: &str) -> bool {
    id.len() == LINK_LEN && id.starts_with(LINK_PREFIX)
}
fn leg_name(kind: OrderType) -> &'static str {
    if kind == OrderType::StopLoss {
        "stop-loss"
    } else {
        "take-profit"
    }
}
/// A linked entry's stem and the legs it names.
fn entry_link(id: &str) -> Option<(&str, &'static [OrderType])> {
    if !reserved(id) || !id.bytes().all(|b| b.is_ascii_digit()) || id.as_bytes()[STEM_LEN] != b'1' {
        return None;
    }
    let legs: &'static [OrderType] = match id.as_bytes()[STEM_LEN + 1] {
        b'1' => &[OrderType::StopLoss],
        b'2' => &[OrderType::TakeProfit],
        b'3' => &[OrderType::StopLoss, OrderType::TakeProfit],
        _ => return None,
    };
    Some((&id[..STEM_LEN], legs))
}
/// A client ID that rules a bracket out: a canonical GRVT client ID outside the
/// link namespace, or a leg's own ID. Blank or malformed IDs prove nothing.
fn rules_out(id: &str) -> bool {
    (venue_client(id) && !reserved(id)) || leg_link(id)
}
/// Any canonical client ID GRVT accepts (unsigned 64-bit), including ones
/// outside the range this SDK places, as an order placed elsewhere may carry.
fn venue_client(id: &str) -> bool {
    !id.starts_with('0')
        && id.bytes().all(|b| b.is_ascii_digit())
        && id.parse::<u64>().is_ok_and(|n| n > 0)
}
/// A leg's own client ID: it is no entry, so it names no legs.
fn leg_link(id: &str) -> bool {
    reserved(id) && id.bytes().all(|b| b.is_ascii_digit()) && matches!(&id[STEM_LEN..], "20" | "30")
}
/// A fill on this client ID can keep a cascade's legs: a linked entry's, or one
/// with no readable client ID. A fill that rules a bracket out never can.
pub(crate) fn entry_fill(client: &str) -> bool {
    !rules_out(client)
}
/// `id` names an order `held` holds, or is an entry's link with a held leg.
pub(crate) fn names_held(id: &str, held: impl Fn(&str) -> bool) -> bool {
    !id.is_empty()
        && (held(id)
            || entry_link(id)
                .is_some_and(|(stem, legs)| legs.iter().any(|&kind| held(&leg_id(stem, kind)))))
}

/// Opens every unprotected note: an entry read back cancelled unfilled that
/// filled, or may have, has no confirmed outcome. NX keeps this exact text on
/// screen (`UNKNOWN_ORDER_OUTCOME_MESSAGE`), as it does "may still be open".
pub(crate) const UNCONFIRMED_ORDER: &str =
    "We couldn’t confirm this order. Check Open Orders and Positions before trying again.";

/// Why a running cascade can't rule a fill out once its watch is full.
const DOUBT: &str = "too many fills arrived during the cancel to rule one out";
/// Why it can't once the private stream dropped frames GRVT never replays.
pub(crate) const BLIND: &str = "GRVT’s private stream dropped updates";
/// Why it can't when the private stream wasn't live as the cancel began.
pub(crate) const OFFLINE: &str = "GRVT’s private stream wasn’t live";
/// Why it can't once an execution report couldn't be read.
pub(crate) const UNREADABLE: &str = "GRVT sent an execution update that couldn’t be read";
/// Why it can't when a report names the entry but isn't proven to be its fill.
const AMBIGUOUS: &str = "GRVT reported a fill that couldn’t be matched to it for certain";

/// An execution GRVT reported for an order that could be an entry, read before any gate.
#[derive(Clone)]
pub(crate) struct Evidence {
    pub(crate) client: String,
    pub(crate) native: String,
    /// Read in full and proven this account's; anything less only raises doubt.
    pub(crate) proven: bool,
    /// Its GRVT time, which only dates evidence lost later; `u64::MAX` when
    /// unreadable, since it may be as late as any.
    pub(crate) at: u64,
}
impl PartialEq for Evidence {
    fn eq(&self, other: &Self) -> bool {
        (&self.client, &self.native, self.proven) == (&other.client, &other.native, other.proven)
    }
}

/// The IDs a cascade's entries are known by, and those of entries whose
/// native ID is still unknown, so that any unattributed fill may be theirs.
pub(crate) struct Scope {
    pub(crate) ids: HashSet<String>,
    pub(crate) unknown: HashSet<String>,
}

/// A running cascade's execution evidence: the retained entry executions and
/// doubted IDs at its start, every ID of its entries doubted since, then every
/// reported one that could be one of its entries'. Nothing prunes it. Past its
/// cap, a report it drops doubts only the entries that report may name; once
/// the stream drops frames, `doubt` refuses every leg cancel.
pub(crate) struct Watch {
    records: Vec<Evidence>,
    /// IDs whose fill can't be ruled out, and why: doubted at its start, or,
    /// within its scope, while it runs. No prune undoes them.
    doubted: HashMap<String, &'static str>,
    cap: usize,
    scope: Scope,
    doubt: Option<&'static str>,
}
impl Watch {
    pub(crate) fn new(
        records: Vec<Evidence>,
        doubted: impl IntoIterator<Item = String>,
        scope: Scope,
        doubt: Option<&'static str>,
    ) -> Self {
        let cap = records.len() + RECENT_EXECUTIONS;
        Self {
            records,
            doubted: doubted.into_iter().map(|id| (id, AMBIGUOUS)).collect(),
            cap,
            scope,
            doubt,
        }
    }
    /// A read-back named an entry's native ID.
    pub(crate) fn rescope(&mut self, scope: Scope) {
        self.scope = scope;
    }
    fn in_scope(&self, id: &str) -> bool {
        !id.is_empty() && self.scope.ids.contains(id)
    }
    fn open(&self) -> bool {
        !self.scope.unknown.is_empty()
    }
    pub(crate) fn observe(&mut self, evidence: &Evidence) {
        if !(self.open() || self.in_scope(&evidence.client) || self.in_scope(&evidence.native)) {
            return;
        }
        if self.records.contains(evidence) {
            return;
        }
        if self.records.len() < self.cap {
            self.records.push(evidence.clone());
            return;
        }
        // Dropped: only the entries it may name can no longer rule it out. One
        // whose native ID no entry is known by may be an unknown entry's.
        let mut doubted: Vec<String> = [&evidence.client, &evidence.native]
            .into_iter()
            .filter(|id| self.in_scope(id))
            .cloned()
            .collect();
        if !self.in_scope(&evidence.native) {
            doubted.extend(self.scope.unknown.iter().cloned());
        }
        for id in doubted {
            self.doubted.entry(id).or_insert(DOUBT);
        }
    }
    /// A report whose client ID rules a bracket out counts only where its
    /// native ID may be an entry's.
    pub(crate) fn observe_native(&mut self, evidence: &Evidence) {
        if self.open() || self.in_scope(&evidence.native) {
            self.observe(evidence);
        }
    }
    pub(crate) fn doubt(&mut self, reason: &'static str) {
        self.doubt.get_or_insert(reason);
    }
    #[cfg(test)]
    pub(crate) fn doubted(&self) -> &HashMap<String, &'static str> {
        &self.doubted
    }
    /// Doubt raised while it runs counts for its own entries only, so the
    /// record stays bounded by its scope.
    pub(crate) fn doubt_id(&mut self, id: &str) {
        if self.in_scope(id) {
            self.doubted.entry(id.to_owned()).or_insert(AMBIGUOUS);
        }
    }
    /// What the evidence says of `entry`. Only a proven report whose IDs agree
    /// with every ID the entry is known by is its fill: GRVT client IDs recur
    /// across lifecycles, so a different native ID under its link only raises doubt.
    fn sighted(&self, entry: &Linked) -> Option<Execution> {
        let link = entry.link.as_deref();
        let native = entry.native.as_deref();
        let mut doubt = false;
        for evidence in &self.records {
            let (client, id) = (evidence.client.as_str(), evidence.native.as_str());
            let named = (!client.is_empty() && (client == entry.id || link == Some(client)))
                || (!id.is_empty() && (id == entry.id || native == Some(id)));
            if !named {
                continue;
            }
            let contradicted = (!id.is_empty() && native.is_some_and(|known| known != id))
                || (!client.is_empty() && link.is_some_and(|known| known != client));
            if evidence.proven && !contradicted {
                return Some(Execution::Filled);
            }
            doubt = true;
        }
        if doubt {
            return Some(Execution::Doubt(AMBIGUOUS));
        }
        [Some(entry.id.as_str()), link, native]
            .into_iter()
            .flatten()
            .find_map(|id| self.doubted.get(id).copied())
            .map(Execution::Doubt)
    }
}
/// Distinct executions a cascade keeps beyond those retained at its start.
const RECENT_EXECUTIONS: usize = 1_000;

#[derive(Clone, Copy, PartialEq)]
enum Hazard {
    /// A leg may still be open.
    Open,
    /// A leg was cancelled, but its entry filled or may have.
    Unprotected,
}
#[derive(Clone)]
struct Note {
    entry: usize,
    hazard: Hazard,
    text: String,
}

#[derive(PartialEq)]
enum State {
    /// Its cancel is queued or in flight.
    Cancelling,
    /// Its read-back is queued or in flight.
    Reading,
    /// Its legs' read is queued or in flight.
    Legs,
    /// Resolved: legs owed, or nothing more to do.
    Settled,
}
struct Linked {
    /// The ID the user cancelled.
    id: String,
    /// The entry's linked client ID; unknown for an entry known only by native ID.
    link: Option<String>,
    native: Option<String>,
    /// From the store, held against the read-back.
    symbol: Option<String>,
    side: Option<OrderSide>,
    sent: bool,
    /// GRVT acknowledged its cancel, so the store must not restore it as open.
    acked: bool,
    state: State,
    /// Legs whose read or cancel is outstanding.
    owed: Vec<Owed>,
    /// Legs the cascade itself cancelled.
    cut: Vec<OrderType>,
    /// Legs whose cascade cancel has an unknown outcome: they may be gone.
    unsure: Vec<OrderType>,
    /// A fill was seen, or couldn't be ruled out: its warnings then never tell
    /// the user to cancel a leg, only to check the entry first.
    fill_possible: bool,
}
struct Owed {
    kind: OrderType,
    /// Its native ID once read.
    native: Option<String>,
    /// The user's own cancel of it in this command, which reports it.
    own: Option<String>,
}
impl Linked {
    fn unconfirmed(&self, reason: &str) -> String {
        // Known only by native ID, it may be a leg or a plain order, not an entry.
        let (order, bracket) = if self.link.is_some() {
            ("entry", "")
        } else {
            ("order", "if it was a bracket entry, ")
        };
        let advice = if self.fill_possible {
            "It may have filled, so check its fills and your position before changing them"
        } else {
            "Cancel them if you no longer want them"
        };
        format!(
            "GRVT couldn’t confirm {order} {} was cancelled unfilled ({reason}), so {bracket}any stop-loss or take-profit placed with it may still be open. {advice}",
            self.id
        )
    }
    /// The entry filled after the cascade cancelled `cut`, or may have when
    /// `doubt` names why it can't be ruled out; `kept` is the leg it then kept.
    fn cut_note(&mut self, kept: Option<OrderType>, doubt: Option<&str>) -> String {
        let cut: Vec<&str> = self.cut.drain(..).map(leg_name).collect();
        let (were, them) = if cut.len() > 1 {
            ("were", "them")
        } else {
            ("was", "it")
        };
        let kept = kept.map_or(String::new(), |kind| {
            format!(", so its {} was kept", leg_name(kind))
        });
        let (filled, so) = match doubt {
            None => ("filled".to_owned(), "so"),
            Some(reason) => (format!("may have filled ({reason})"), "so if it filled"),
        };
        format!(
            "{UNCONFIRMED_ORDER} Entry {} {filled} during the cancel{kept}, but its {} {were} already cancelled, {so} that position may be unprotected. Place {them} again if you still want {them}",
            self.id,
            cut.join(" and ")
        )
    }
    /// The entry filled, or may have, while GRVT left the outcome of the
    /// cascade's cancel of each `unsure` leg unknown.
    fn unsure_note(&mut self, doubt: Option<&str>) -> String {
        let unsure: Vec<&str> = self.unsure.drain(..).map(leg_name).collect();
        let (was, exist, them) = if unsure.len() > 1 {
            ("were", "they still exist", "them")
        } else {
            ("was", "it still exists", "it")
        };
        let filled = match doubt {
            None => "filled".to_owned(),
            Some(reason) => format!("may have filled ({reason})"),
        };
        format!(
            "{UNCONFIRMED_ORDER} Entry {} {filled} during the cancel, and GRVT didn’t confirm whether its {} {was} cancelled, so that position may be unprotected. Check whether {exist} and place {them} again if not",
            self.id,
            unsure.join(" and ")
        )
    }
    /// A leg read from GRVT is named by its client ID, the ID the store shows.
    fn leg(&self, kind: OrderType, read: bool) -> String {
        match read.then(|| self.leg_client(kind)).flatten() {
            Some(id) => format!("{} {id} of cancelled entry {}", leg_name(kind), self.id),
            None => format!("{} of cancelled entry {}", leg_name(kind), self.id),
        }
    }
    fn leg_client(&self, kind: OrderType) -> Option<String> {
        let (stem, _) = entry_link(self.link.as_deref()?)?;
        Some(leg_id(stem, kind))
    }
    fn leg_unknown(&self, kind: OrderType, read: bool, reason: &str) -> String {
        let advice = if self.fill_possible {
            "The entry may have filled, so check the entry’s fills and your position before changing it"
        } else {
            "Check your open orders and cancel it if it’s still there"
        };
        format!(
            "The {} may still be open ({reason}). {advice}",
            self.leg(kind, read)
        )
    }
    /// A leg kept because the entry may have filled: removing it may leave a
    /// position unprotected, so the user checks the entry before changing it.
    fn leg_kept(&self, kind: OrderType, reason: &str) -> String {
        format!(
            "The {} wasn’t cancelled, so it may still be open: the entry may have filled ({reason}). Check the entry’s fills and your position before changing it",
            self.leg(kind, true)
        )
    }
    fn settle_leg(&mut self, kind: OrderType) {
        self.owed.retain(|owed| owed.kind != kind);
    }
    fn owed_native(&self, kind: OrderType) -> Option<&str> {
        self.owed
            .iter()
            .find(|owed| owed.kind == kind)
            .and_then(|owed| owed.native.as_deref())
    }
}

/// What the session knows of an entry's execution. Every decision reads this.
enum Execution {
    /// A fill was seen, so its legs are kept, whatever a read-back says.
    Filled,
    /// A fill can't be ruled out, for this reason.
    Doubt(&'static str),
    None,
}
fn execution(grvt: &Grvt, cx: &Cx<'_, Pending>, entry: &Linked) -> Execution {
    if fill_stored(grvt, cx, entry) {
        return Execution::Filled;
    }
    let Some(watch) = grvt.account.watch.as_ref() else {
        return Execution::None;
    };
    watch
        .sighted(entry)
        .or(watch.doubt.map(Execution::Doubt))
        .unwrap_or(Execution::None)
}
/// Any fill the session accepted for the entry: its row or lost copy, or its progress.
fn fill_stored(grvt: &Grvt, cx: &Cx<'_, Pending>, entry: &Linked) -> bool {
    let native = entry.native.as_deref();
    let mut ids: Vec<&str> = vec![&entry.id];
    ids.extend(entry.link.as_deref());
    ids.extend(native);
    if let Some(native) = native {
        ids.extend(
            grvt.account
                .native_ids
                .iter()
                .filter(|(_, known)| known.as_str() == native)
                .map(|(id, _)| id.as_str()),
        );
    }
    ids.iter().any(|id| {
        cx.store
            .order(id)
            .into_iter()
            .chain(cx.store.lost_order(id))
            .any(|order| order.filled != 0.)
            || grvt.account.order_progress(id).is_some_and(|progress| {
                progress.filled != 0.
                    && (native.is_none()
                        || progress.native_id.is_none()
                        || progress.native_id.as_deref() == native)
            })
    })
}
/// What a cascade read reports of any entry's execution: the read-back's row
/// or each open-orders row, read as the account census reads them.
pub(super) fn sightings(grvt: &Grvt, cx: &Cx<'_, Pending>, body: &str) -> Vec<Sighting> {
    let Ok(reply) = serde_json::from_str::<Reply<'_>>(body) else {
        return vec![Sighting::Unreadable];
    };
    let rows = serde_json::from_str::<Vec<&RawValue>>(reply.result.get())
        .unwrap_or_else(|_| vec![reply.result]);
    rows.iter()
        .map(|row| {
            let valid = || decode_order(row.get(), cx.store, cx.now).is_ok();
            grvt.sight(row.get(), Row::Order, valid, None, true)
        })
        .collect()
}

#[derive(Default)]
pub(super) struct Cascade {
    entries: Vec<Linked>,
    /// IDs, client and native, this command cancels anyway, to the ID of the
    /// user's cancel that covers them.
    own: HashMap<String, String>,
    /// The user's cancels GRVT acknowledged.
    own_acked: HashSet<String>,
    notes: Vec<Note>,
    /// A leg cancel's outcome is unknown, so the command's is too.
    pub(super) unknown: bool,
}

/// Unfilled entries this command cancels, linked or known only by native ID.
/// The command is already one serial Plan, so the cascade follows each entry.
pub(super) fn attach(grvt: &Grvt, cx: &Cx<'_, Pending>, plan: &mut Plan) {
    let mut cascade = Cascade::default();
    for step in &plan.steps {
        let Effect::Cancel(id) = &step.effect else {
            continue;
        };
        cascade.own.insert(id.clone(), id.clone());
        let order = cx.store.order(id).or_else(|| cx.store.lost_order(id));
        if let Some(order) = order {
            if let Some(client) = &order.client_order_id {
                cascade.own.insert(client.clone(), id.clone());
            }
            if let Some(native) = grvt.account.native_ids.get(id) {
                cascade.own.insert(native.clone(), id.clone());
            }
            if !matches!(order.kind, OrderType::Limit | OrderType::Market) || order.filled != 0. {
                continue;
            }
        }
        let client = order
            .and_then(|o| o.client_order_id.clone())
            .or_else(|| valid_client(id).then(|| id.clone()));
        let native = grvt
            .account
            .native_ids
            .get(id)
            .cloned()
            .or_else(|| grvt.account.associated_native(id).map(str::to_owned))
            .or_else(|| id.starts_with("0x").then(|| id.clone()));
        let link = match client {
            Some(client) if entry_link(&client).is_some() => Some(client),
            Some(client) if rules_out(&client) => continue,
            // No readable client ID: its read-back decides, or it is named.
            _ if native.is_some() => None,
            _ => continue,
        };
        if cascade.entries.iter().any(|e| e.id == *id) {
            continue;
        }
        cascade.entries.push(Linked {
            id: id.clone(),
            link,
            native,
            symbol: order.map(|o| o.symbol.clone()),
            side: order.map(|o| o.side),
            sent: false,
            acked: false,
            state: State::Cancelling,
            owed: Vec::new(),
            cut: Vec::new(),
            unsure: Vec::new(),
            fill_possible: false,
        });
    }
    if !cascade.entries.is_empty() {
        plan.cascade = Some(Box::new(cascade));
    }
}

/// A cascade's own read or leg cancel; `None` for the user's own cancels.
#[derive(Clone, Copy)]
pub(super) enum Link {
    Entry(usize),
    Legs(usize),
    Cancel(usize, OrderType),
}

impl Cascade {
    fn index(&self, id: &str) -> Option<usize> {
        self.entries
            .iter()
            .position(|e| e.id == id && e.state == State::Cancelling)
    }
    /// The user's cancel of `id` is being sent.
    pub(super) fn sent(&mut self, id: &str) {
        if let Some(index) = self.index(id) {
            self.entries[index].sent = true;
        }
    }
    /// The user's cancel of `id` was acknowledged, so any leg it covers is gone.
    pub(super) fn own_cancel_acked(&mut self, id: &str) {
        self.own_acked.insert(id.to_owned());
        for entry in &mut self.entries {
            entry.owed.retain(|owed| owed.own.as_deref() != Some(id));
        }
    }
    /// The user's cancel of `id` failed: any leg it covers is named.
    pub(super) fn own_cancel_failed(&mut self, id: &str, reason: &str, outcome: Outcome) {
        for (index, entry) in self.entries.iter_mut().enumerate() {
            let failed: Vec<OrderType> = entry
                .owed
                .iter()
                .filter(|owed| owed.own.as_deref() == Some(id))
                .map(|owed| owed.kind)
                .collect();
            for kind in failed {
                let text = entry.leg_unknown(kind, true, reason);
                entry.settle_leg(kind);
                self.notes.push(Note {
                    entry: index,
                    hazard: Hazard::Open,
                    text,
                });
                self.unknown |= outcome == Outcome::Unknown;
            }
        }
    }
    /// A cascade leg cancel that didn't succeed: the leg is named as possibly
    /// open, and a missing or ambiguous acknowledgement makes the command Unknown.
    fn leg_open(&mut self, index: usize, kind: OrderType, reason: &str, outcome: Outcome) {
        let entry = &mut self.entries[index];
        let text = format!(
            "The {} may still be open: {reason}",
            entry.leg(kind, entry.owed_native(kind).is_some())
        );
        entry.settle_leg(kind);
        if outcome == Outcome::Unknown {
            entry.unsure.push(kind);
        }
        self.note(index, Hazard::Open, text);
        self.unknown |= outcome == Outcome::Unknown;
    }
    /// A leg covered by the user's cancel `own` is that cancel's to resolve.
    fn claim(&mut self, index: usize, kind: OrderType, own: String) {
        let entry = &mut self.entries[index];
        if self.own_acked.contains(&own) {
            entry.settle_leg(kind);
        } else if let Some(owed) = entry.owed.iter_mut().find(|owed| owed.kind == kind) {
            owed.own = Some(own);
        }
    }
    fn note(&mut self, entry: usize, hazard: Hazard, text: String) {
        self.notes.push(Note {
            entry,
            hazard,
            text,
        });
    }
    /// A leg cancel is about to be sent: a fill seen since the read-back keeps the
    /// leg, and so does a fill the watch can no longer rule out (named NotSent).
    pub(super) fn leg_cancel_allowed(
        &mut self,
        grvt: &Grvt,
        cx: &Cx<'_, Pending>,
        index: usize,
        kind: OrderType,
    ) -> bool {
        let entry = &mut self.entries[index];
        let reason = match execution(grvt, cx, entry) {
            Execution::None => return true,
            Execution::Filled => {
                entry.settle_leg(kind);
                if !entry.cut.is_empty() {
                    let text = entry.cut_note(Some(kind), None);
                    self.note(index, Hazard::Unprotected, text);
                }
                return false;
            }
            Execution::Doubt(reason) => reason,
        };
        entry.settle_leg(kind);
        let open = entry.leg_kept(kind, reason);
        let cut = (!entry.cut.is_empty()).then(|| entry.cut_note(None, Some(reason)));
        self.note(index, Hazard::Open, open);
        if let Some(text) = cut {
            self.note(index, Hazard::Unprotected, text);
        }
        false
    }
    /// The command is ending: a fill seen, or not ruled out, for an entry after
    /// the cascade cancelled its legs is named, even when no leg cancel followed it.
    pub(super) fn finish(&mut self, grvt: &Grvt, cx: &Cx<'_, Pending>) {
        // The notes for anything left unresolved are worded from here.
        for index in 0..self.entries.len() {
            let entry = &mut self.entries[index];
            entry.fill_possible |= !matches!(execution(grvt, cx, entry), Execution::None);
        }
        for index in 0..self.entries.len() {
            let entry = &self.entries[index];
            if entry.cut.is_empty() && entry.unsure.is_empty() {
                continue;
            }
            let doubt = match execution(grvt, cx, entry) {
                Execution::Filled => None,
                Execution::Doubt(reason) => Some(reason),
                Execution::None => continue,
            };
            let entry = &mut self.entries[index];
            let cut = (!entry.cut.is_empty()).then(|| entry.cut_note(None, doubt));
            let unsure = (!entry.unsure.is_empty()).then(|| entry.unsure_note(doubt));
            for text in cut.into_iter().chain(unsure) {
                self.note(index, Hazard::Unprotected, text);
            }
        }
    }
    /// Every ID of its entries, and whether one's native ID is still unknown, so
    /// that any unattributed fill may be its.
    pub(super) fn scope(&self) -> Scope {
        let ids = self
            .entries
            .iter()
            .flat_map(|e| std::iter::once(&e.id).chain(&e.link).chain(&e.native))
            .cloned()
            .collect();
        let unknown = self
            .entries
            .iter()
            .filter(|e| {
                e.native.is_none()
                    && (e.state != State::Settled || !e.owed.is_empty() || !e.cut.is_empty())
            })
            .flat_map(|e| std::iter::once(&e.id).chain(&e.link))
            .cloned()
            .collect();
        Scope { ids, unknown }
    }
    /// The entry's cancel was acknowledged: read it back.
    pub(super) fn after_entry_cancel(&mut self, grvt: &Grvt, id: &str) -> Option<Step> {
        let index = self.index(id)?;
        let entry = &mut self.entries[index];
        entry.acked = true;
        entry.state = State::Reading;
        let identity = Identity {
            sa: grvt.trade_account().ok()?,
            oi: entry.native.as_deref(),
            co: if entry.native.is_none() {
                entry.link.as_deref()
            } else {
                None
            },
        };
        let body = match serde_json::to_string(&identity) {
            Ok(body) => body,
            Err(error) => {
                let text = entry.unconfirmed(&error.to_string());
                entry.state = State::Settled;
                self.note(index, Hazard::Open, text);
                return None;
            }
        };
        Some(Step {
            signing: None,
            path: GET,
            body,
            effect: Effect::Cascade(Link::Entry(index)),
        })
    }
    /// The entry's cancel was refused, so it stays open with its legs.
    pub(super) fn entry_cancel_refused(&mut self, id: &str) {
        if let Some(index) = self.index(id) {
            self.entries[index].state = State::Settled;
        }
    }
    /// The entry's read-back: only a cancel with zero fill reads its legs.
    pub(super) fn after_entry_read(
        &mut self,
        grvt: &Grvt,
        cx: &Cx<'_, Pending>,
        index: usize,
        body: &str,
    ) -> Option<Step> {
        let decided = self.decide(grvt, cx, index, body);
        let entry = &mut self.entries[index];
        match decided {
            Ok(true) => {
                let account = grvt.trade_account().ok()?;
                entry.state = State::Legs;
                #[derive(Serialize)]
                struct Account<'a> {
                    sa: &'a str,
                }
                Some(Step {
                    signing: None,
                    path: OPEN,
                    body: serde_json::to_string(&Account { sa: account }).ok()?,
                    effect: Effect::Cascade(Link::Legs(index)),
                })
            }
            Ok(false) => {
                entry.state = State::Settled;
                None
            }
            Err(reason) => {
                entry.fill_possible |= !matches!(execution(grvt, cx, entry), Execution::None);
                let text = entry.unconfirmed(&reason);
                entry.state = State::Settled;
                self.note(index, Hazard::Open, text);
                None
            }
        }
    }
    /// `Ok(true)`: cancelled unfilled with legs owed. `Ok(false)`: nothing to do.
    fn decide(
        &mut self,
        grvt: &Grvt,
        cx: &Cx<'_, Pending>,
        index: usize,
        body: &str,
    ) -> Result<bool, String> {
        let entry = &mut self.entries[index];
        // A fill already seen outranks a read-back reporting none, once the
        // entry's native ID tells this lifecycle's fill from an earlier one's.
        if entry.native.is_some() && matches!(execution(grvt, cx, entry), Execution::Filled) {
            return Ok(false);
        }
        let raw: Reply<'_> =
            serde_json::from_str(body).map_err(|_| "its details couldn’t be read")?;
        let decoded = decode_order(raw.result.get(), cx.store, cx.now)?;
        let state: CancelState<'_> =
            serde_json::from_str(raw.result.get()).map_err(|_| "its status is missing")?;
        // GRVT client IDs are scoped to a subaccount: another's row proves nothing.
        let owner: Owner<'_> =
            serde_json::from_str(raw.result.get()).map_err(|_| "its details couldn’t be read")?;
        if !owner.account.is_empty() && Some(&*owner.account) != grvt.trade_account().ok() {
            return Err("GRVT answered for another subaccount".into());
        }
        let order = &decoded.order;
        if let Some(native) = &entry.native
            && decoded.native_id.as_deref() != Some(native.as_str())
        {
            return Err("GRVT answered for another order".into());
        }
        let client = order.client_order_id.as_deref();
        match &entry.link {
            Some(link) if client != Some(link.as_str()) => {
                return Err("its client ID doesn’t match".into());
            }
            Some(_) => {}
            // Only an explicit client ID rules a bracket out (ruling 6).
            None => match client {
                Some(client) if entry_link(client).is_some() => {
                    entry.link = Some(client.to_owned());
                }
                Some(client) if rules_out(client) => return Ok(false),
                Some(_) => return Err("its client ID can’t be read as a link".into()),
                None => return Err("GRVT didn’t report its client ID".into()),
            },
        }
        if entry.symbol.as_ref().is_some_and(|s| *s != order.symbol)
            || entry.side.is_some_and(|side| side != order.side)
            || !matches!(order.kind, OrderType::Limit | OrderType::Market)
        {
            return Err("GRVT answered for another order".into());
        }
        entry.symbol = Some(order.symbol.clone());
        entry.side = Some(order.side);
        if entry.native.is_none() {
            entry.native = decoded.native_id.clone();
        }
        let execution = match (execution(grvt, cx, entry), &entry.link, &entry.native) {
            // Evidence lost before the session associated them may be its fill.
            (Execution::None, Some(link), Some(native))
                if grvt.account.lost_for(link, native, decoded.created_ns) =>
            {
                Execution::Doubt(AMBIGUOUS)
            }
            (execution, ..) => execution,
        };
        entry.fill_possible |= !matches!(execution, Execution::None);
        if order.filled > 0. || matches!(execution, Execution::Filled) {
            // A partly filled entry keeps its legs for the filled part.
            return Ok(false);
        }
        // Without its native ID a fill reported only by that ID can't be ruled out.
        if entry.native.is_none() {
            return Err("GRVT didn’t report its order ID".into());
        }
        if state.state.status != "CANCELLED" {
            return Err(format!("its status is {}", state.state.status));
        }
        if let Execution::Doubt(reason) = execution {
            return Err(reason.into());
        }
        let (_, legs) = entry_link(entry.link.as_deref().unwrap_or_default())
            .ok_or("its client ID doesn’t match")?;
        entry.owed = legs
            .iter()
            .map(|&kind| Owed {
                kind,
                native: None,
                own: None,
            })
            .collect();
        Ok(true)
    }
    /// The open-orders snapshot: each named leg is cancelled only when its row
    /// passes every identity check; anything else is named.
    pub(super) fn after_legs_read(
        &mut self,
        grvt: &Grvt,
        cx: &Cx<'_, Pending>,
        index: usize,
        body: &str,
    ) -> Vec<Step> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Snapshot<'a> {
            #[serde(borrow, rename = "r", alias = "result")]
            rows: Vec<&'a RawValue>,
            #[serde(borrow, rename = "ri", alias = "request_id", default)]
            _request_id: Option<Text<'a>>,
        }
        let entry = &mut self.entries[index];
        entry.state = State::Settled;
        // The reply's own executions reached the watch first (`executions`).
        let seen = execution(grvt, cx, entry);
        let filled = matches!(seen, Execution::Filled);
        entry.fill_possible |= !matches!(seen, Execution::None);
        let Ok(snapshot) = serde_json::from_str::<Snapshot<'_>>(body) else {
            self.legs_unknown(index, "GRVT’s open orders couldn’t be read");
            return Vec::new();
        };
        let account = grvt.trade_account().ok();
        let mut steps = Vec::new();
        let owed: Vec<OrderType> = entry.owed.iter().map(|owed| owed.kind).collect();
        for kind in owed {
            let entry = &self.entries[index];
            let expected = entry.leg_client(kind).unwrap_or_default();
            if let Some(own) = self.own.get(&expected) {
                self.claim(index, kind, own.clone());
                continue;
            }
            let mut rows = snapshot.rows.iter().filter(|row| {
                serde_json::from_str::<ScopedOrder<'_>>(row.get()).is_ok_and(|scoped| {
                    scoped
                        .metadata
                        .and_then(|m| m.client)
                        .is_some_and(|client| *client == expected)
                })
            });
            let checked = match (rows.next(), rows.next()) {
                (None, _) => Err("GRVT doesn’t list it among your open orders".to_owned()),
                (Some(_), Some(_)) => {
                    Err("GRVT lists more than one order with its client ID".to_owned())
                }
                (Some(row), None) => leg_row(cx, entry, kind, &expected, account, row.get()),
            };
            if let Ok(Some(native)) = &checked
                && let Some(own) = self.own.get(native)
            {
                self.claim(index, kind, own.clone());
                continue;
            }
            let entry = &mut self.entries[index];
            match checked {
                // A fill seen since the read-back keeps the leg.
                Ok(Some(_)) if filled => entry.settle_leg(kind),
                Ok(Some(native)) => {
                    if let Some(owed) = entry.owed.iter_mut().find(|owed| owed.kind == kind) {
                        owed.native = Some(native.clone());
                    }
                    let identity = Identity {
                        sa: account.unwrap_or_default(),
                        oi: Some(&native),
                        co: None,
                    };
                    match serde_json::to_string(&identity) {
                        Ok(body) => steps.push(Step {
                            signing: None,
                            path: CANCEL,
                            body,
                            effect: Effect::Cascade(Link::Cancel(index, kind)),
                        }),
                        Err(error) => {
                            let text = entry.leg_unknown(kind, true, &error.to_string());
                            entry.settle_leg(kind);
                            self.note(index, Hazard::Open, text);
                        }
                    }
                }
                // Already terminal, or kept by a fill: no cancel to warn about.
                Ok(None) => entry.settle_leg(kind),
                Err(_) if filled => entry.settle_leg(kind),
                Err(reason) => {
                    let text = entry.leg_unknown(kind, false, &reason);
                    entry.settle_leg(kind);
                    self.note(index, Hazard::Open, text);
                }
            }
        }
        steps
    }
    fn legs_unknown(&mut self, index: usize, reason: &str) {
        for owed in std::mem::take(&mut self.entries[index].owed) {
            let text = self.entries[index].leg_unknown(owed.kind, owed.native.is_some(), reason);
            self.note(index, Hazard::Open, text);
        }
    }
    /// A leg cancel's reply: only an acknowledgement cancels it; anything else is unknown.
    pub(super) fn after_leg_cancel(&mut self, index: usize, kind: OrderType, body: &str) {
        match require_ack(body) {
            Ok(()) => {
                let entry = &mut self.entries[index];
                entry.settle_leg(kind);
                entry.cut.push(kind);
            }
            Err(reason) => self.leg_open(index, kind, &reason, Outcome::Unknown),
        }
    }
    /// A cascade call failed. A leg cancel is named, and keeps an unknown outcome.
    pub(super) fn failed(
        &mut self,
        grvt: &Grvt,
        cx: &Cx<'_, Pending>,
        link: Link,
        error: &VenueError,
        outcome: Outcome,
    ) {
        let (Link::Entry(index) | Link::Legs(index) | Link::Cancel(index, _)) = link;
        let entry = &mut self.entries[index];
        entry.fill_possible |= !matches!(execution(grvt, cx, entry), Execution::None);
        match link {
            Link::Entry(index) => {
                let text = self.entries[index].unconfirmed(&error.message);
                self.entries[index].state = State::Settled;
                self.note(index, Hazard::Open, text);
            }
            Link::Legs(index) => {
                self.entries[index].state = State::Settled;
                self.legs_unknown(index, &error.message);
            }
            Link::Cancel(index, kind) => self.leg_open(index, kind, &error.message, outcome),
        }
    }
    /// Its cancel was acknowledged, so the store must not restore it as open.
    pub(super) fn cancelled(&self, id: &str) -> bool {
        self.entries.iter().any(|e| e.id == id && e.acked)
    }
    /// Every unresolved leg, and every cascade call left unsent or unproven, by name.
    fn pending(&self) -> Vec<Note> {
        let mut notes = self.notes.clone();
        for (index, entry) in self.entries.iter().enumerate() {
            let mut open = |text| {
                notes.push(Note {
                    entry: index,
                    hazard: Hazard::Open,
                    text,
                })
            };
            match entry.state {
                State::Cancelling if entry.sent => open(entry.unconfirmed("not confirmed")),
                State::Reading | State::Legs => open(entry.unconfirmed("not checked")),
                _ => {}
            }
            for owed in &entry.owed {
                open(entry.leg_unknown(
                    owed.kind,
                    owed.native.is_some() || owed.own.is_some(),
                    "not confirmed",
                ));
            }
        }
        notes
    }
    pub(super) fn queued_note(&self) -> String {
        let entries: Vec<_> = self.entries.iter().map(|entry| entry.id.as_str()).collect();
        format!(
            "Entries {} were not cancelled before the cleanup deadline. Their linked stop-loss and take-profit may still be open; check the entries’ fills and your open orders before changing them",
            listed(&entries, NOTE_BUDGET - 300)
        )
    }

    /// The terminal's opening clause and detail. Past the budget each hazard
    /// keeps its own warning and the entries it covers are listed.
    pub(super) fn detail(&self) -> Option<(&'static str, String)> {
        let notes = self.pending();
        if notes.is_empty() {
            return None;
        }
        let entries = |hazard| {
            let mut ids: Vec<&str> = Vec::new();
            for note in notes.iter().filter(|note| note.hazard == hazard) {
                let id = self.entries[note.entry].id.as_str();
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
            ids
        };
        let (open, unprotected) = (entries(Hazard::Open), entries(Hazard::Unprotected));
        let headline = if open.is_empty() {
            "GRVT cancelled the entry, but a fill during the cancel may have left its position unprotected"
        } else {
            "GRVT cancelled the entry, but not every stop-loss or take-profit placed with it"
        };
        let texts: Vec<&str> = notes.iter().map(|note| note.text.as_str()).collect();
        let detailed = texts.join(". ");
        if detailed.len() <= NOTE_BUDGET {
            return Some((headline, detailed));
        }
        let budget = NOTE_BUDGET / 2 - 300;
        let mut parts = Vec::new();
        if !unprotected.is_empty() {
            parts.push(format!(
                "{UNCONFIRMED_ORDER} Entries {} filled or may have filled during the cancel after their stop-loss or take-profit was cancelled, or may have been, so those positions may be unprotected. Check which of their stop-loss and take-profit orders remain, and place again only those that are gone",
                listed(&unprotected, budget)
            ));
        }
        if !open.is_empty() {
            parts.push(format!(
                "Stop-loss and take-profit orders placed with {} may still be open. Check those entries’ fills and your open orders before cancelling any",
                listed(&open, budget)
            ));
        }
        Some((headline, parts.join(". ")))
    }
}

/// The subaccount an order row names; blank when it names none.
#[derive(Deserialize)]
struct Owner<'a> {
    #[serde(borrow, rename = "sa", alias = "sub_account_id", default)]
    account: Text<'a>,
}
/// `ids` joined within `budget` bytes, ending in "and N more" past it (ruling 3).
fn listed(ids: &[&str], budget: usize) -> String {
    let mut text = String::new();
    let mut count = 0;
    for id in ids {
        if text.len() + id.len() + 24 > budget {
            break;
        }
        if count > 0 {
            text.push_str(", ");
        }
        text.push_str(id);
        count += 1;
    }
    if count < ids.len() {
        text.push_str(&format!(" and {} more", ids.len() - count));
    }
    text
}

/// One leg row: `Ok(Some(native))` when it passes every check and is open,
/// `Ok(None)` when it is already terminal.
fn leg_row(
    cx: &Cx<'_, Pending>,
    entry: &Linked,
    kind: OrderType,
    expected: &str,
    account: Option<&str>,
    row: &str,
) -> Result<Option<String>, String> {
    let mismatch = || "its order doesn’t match the entry".to_owned();
    let scoped: ScopedOrder<'_> = serde_json::from_str(row).map_err(|_| mismatch())?;
    if account != Some(&*scoped.account) {
        return Err(mismatch());
    }
    let decoded = decode_order(row, cx.store, cx.now).map_err(|_| mismatch())?;
    let order = &decoded.order;
    if order.client_order_id.as_deref() != Some(expected)
        || entry.symbol.as_deref() != Some(order.symbol.as_str())
        || order.kind != kind
        || !order.reduce_only
        || entry.side.is_none_or(|side| side == order.side)
    {
        return Err(mismatch());
    }
    if terminal(order.status) {
        return Ok(None);
    }
    decoded
        .native_id
        .map(Some)
        .ok_or_else(|| "GRVT didn’t give its order ID".to_owned())
}

/// The user's own cancels a failed serial Plan never attempted, with the cause.
pub(super) fn skipped_note(steps: &VecDeque<Step>, cause: &str) -> Option<String> {
    let ids: Vec<&str> = steps
        .iter()
        .filter_map(|step| match &step.effect {
            Effect::Cancel(id) => Some(id.as_str()),
            _ => None,
        })
        .collect();
    if ids.is_empty() {
        return None;
    }
    let cause: String = cause.chars().take(CAUSE_BUDGET).collect();
    let text = format!("Not cancelled, because an earlier cancel failed ({cause}):");
    let budget = NOTE_BUDGET.saturating_sub(text.len());
    Some(format!("{text} {}", listed(&ids, budget)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// CodeRabbit #3989: a cause longer than the note budget never underflows
    /// it; the cause is cut, so the note still lists the skipped cancels.
    #[test]
    fn a_long_failure_cause_keeps_the_skipped_note_within_budget() {
        let steps: VecDeque<Step> = (0..3)
            .map(|n| Step {
                signing: None,
                path: CANCEL,
                body: String::new(),
                effect: Effect::Cancel(format!("{n}")),
            })
            .collect();
        let note = skipped_note(&steps, &"x".repeat(10_000)).expect("cancels skipped");
        assert!(note.len() <= NOTE_BUDGET, "{}", note.len());
        assert!(note.ends_with(": 0, 1, 2"), "{note}");
    }
}
