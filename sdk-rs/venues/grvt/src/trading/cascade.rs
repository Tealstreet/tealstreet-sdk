//! Entry-cancel TP/SL cascade (TEAL-19 option c, TEAL-183). GRVT keeps a
//! bracket's legs as standalone reduce-only trigger orders and leaves them open
//! when only the entry is cancelled, so a bracket shares one client ID stem and
//! cancelling its unfilled entry cancels the legs in the same command.
use super::*;

/// Every link starts here and is exactly `LINK_LEN` digits. Generated plain IDs
/// are at most 10 digits and caller IDs of this shape are refused.
const LINK_PREFIX: &str = "71";
const LINK_LEN: usize = 19;
/// `71` and a 15-digit stem; the entry then adds `1` and its mark, each leg `20` or `30`.
const STEM_LEN: usize = 17;
/// Terminal text is budgeted (about 4 KB); past this the entries are listed instead.
const NOTE_BUDGET: usize = 3_500;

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
    (valid_client(id) && !reserved(id)) || leg_link(id)
}
/// A leg's own client ID: it is no entry, so it names no legs.
fn leg_link(id: &str) -> bool {
    reserved(id) && id.bytes().all(|b| b.is_ascii_digit()) && matches!(&id[STEM_LEN..], "20" | "30")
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
    /// Legs whose read or cancel is outstanding, with their native ID once read.
    owed: Vec<(OrderType, Option<String>)>,
}
impl Linked {
    fn unconfirmed(&self, reason: &str) -> String {
        format!(
            "GRVT couldn’t confirm entry {} was cancelled unfilled ({reason}), so any stop-loss or take-profit placed with it may still be open. Cancel them if you no longer want them",
            self.id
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
        format!(
            "The {} may still be open ({reason}). Check your open orders and cancel it if it’s still there",
            self.leg(kind, read)
        )
    }
    fn settle_leg(&mut self, kind: OrderType) {
        self.owed.retain(|(owed, _)| *owed != kind);
    }
}

#[derive(Default)]
pub(super) struct Cascade {
    entries: Vec<Linked>,
    /// IDs, client and native, this command cancels anyway.
    cancelling: HashSet<String>,
    notes: Vec<String>,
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
        cascade.cancelling.insert(id.clone());
        let order = cx.store.order(id).or_else(|| cx.store.lost_order(id));
        if let Some(order) = order {
            if let Some(client) = &order.client_order_id {
                cascade.cancelling.insert(client.clone());
            }
            if let Some(native) = grvt.account.native_ids.get(id) {
                cascade.cancelling.insert(native.clone());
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
                let note = entry.unconfirmed(&error.to_string());
                entry.state = State::Settled;
                self.notes.push(note);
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
        let decided = self.decide(cx, index, body);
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
                let note = entry.unconfirmed(&reason);
                entry.state = State::Settled;
                self.notes.push(note);
                None
            }
        }
    }
    /// `Ok(true)`: cancelled unfilled with legs owed. `Ok(false)`: nothing to do.
    fn decide(&mut self, cx: &Cx<'_, Pending>, index: usize, body: &str) -> Result<bool, String> {
        let entry = &mut self.entries[index];
        let raw: Reply<'_> =
            serde_json::from_str(body).map_err(|_| "its details couldn’t be read")?;
        let decoded = decode_order(raw.result.get(), cx.store, cx.now)?;
        let state: CancelState<'_> =
            serde_json::from_str(raw.result.get()).map_err(|_| "its status is missing")?;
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
        if order.filled > 0. {
            // A partly filled entry keeps its legs for the filled part.
            return Ok(false);
        }
        if state.state.status != "CANCELLED" {
            return Err(format!("its status is {}", state.state.status));
        }
        let (_, legs) = entry_link(entry.link.as_deref().unwrap_or_default())
            .ok_or("its client ID doesn’t match")?;
        entry.owed = legs.iter().map(|&kind| (kind, None)).collect();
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
        let Ok(snapshot) = serde_json::from_str::<Snapshot<'_>>(body) else {
            self.legs_unknown(index, "GRVT’s open orders couldn’t be read");
            return Vec::new();
        };
        let account = grvt.trade_account().ok();
        let mut steps = Vec::new();
        let owed: Vec<OrderType> = entry.owed.iter().map(|(kind, _)| *kind).collect();
        for kind in owed {
            let entry = &self.entries[index];
            let expected = entry.leg_client(kind).unwrap_or_default();
            if self.cancelling.contains(&expected) {
                // The user's own cancel of it, earlier or later, reports it.
                self.entries[index].settle_leg(kind);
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
            let entry = &mut self.entries[index];
            match checked {
                Ok(Some(native))
                    if !self.cancelling.contains(&native)
                        && !self.cancelling.contains(&expected) =>
                {
                    if let Some(owed) = entry.owed.iter_mut().find(|(owed, _)| *owed == kind) {
                        owed.1 = Some(native.clone());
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
                            let note = entry.leg_unknown(kind, true, &error.to_string());
                            entry.settle_leg(kind);
                            self.notes.push(note);
                        }
                    }
                }
                // Already terminal, or this command's own cancel of it reports it.
                Ok(_) => entry.settle_leg(kind),
                Err(reason) => {
                    let note = entry.leg_unknown(kind, false, &reason);
                    entry.settle_leg(kind);
                    self.notes.push(note);
                }
            }
        }
        steps
    }
    fn legs_unknown(&mut self, index: usize, reason: &str) {
        let entry = &mut self.entries[index];
        for (kind, id) in std::mem::take(&mut entry.owed) {
            let note = entry.leg_unknown(kind, id.is_some(), reason);
            self.notes.push(note);
        }
    }
    /// A leg's cancel was acknowledged.
    pub(super) fn after_leg_cancel(&mut self, index: usize, kind: OrderType, body: &str) {
        let entry = &mut self.entries[index];
        match require_ack(body) {
            Ok(()) => entry.settle_leg(kind),
            Err(reason) => {
                let id = entry
                    .owed
                    .iter()
                    .find(|(owed, _)| *owed == kind)
                    .and_then(|(_, id)| id.clone());
                let note = format!(
                    "The {} may still be open: {reason}",
                    entry.leg(kind, id.is_some())
                );
                entry.settle_leg(kind);
                self.notes.push(note);
            }
        }
    }
    /// A cascade call failed. A refused leg cancel is named; an unknown one stays owed.
    pub(super) fn failed(&mut self, link: Link, error: &VenueError, outcome: Outcome) {
        match link {
            Link::Entry(index) => {
                let note = self.entries[index].unconfirmed(&error.message);
                self.entries[index].state = State::Settled;
                self.notes.push(note);
            }
            Link::Legs(index) => {
                self.entries[index].state = State::Settled;
                self.legs_unknown(index, &error.message);
            }
            // Stays owed, so the terminal names it as not confirmed.
            Link::Cancel(..) if outcome == Outcome::Unknown => self.unknown = true,
            Link::Cancel(index, kind) => {
                let entry = &mut self.entries[index];
                let id = entry
                    .owed
                    .iter()
                    .find(|(owed, _)| *owed == kind)
                    .and_then(|(_, id)| id.clone());
                let note = format!(
                    "The {} may still be open: {}",
                    entry.leg(kind, id.is_some()),
                    error.message
                );
                entry.settle_leg(kind);
                self.notes.push(note);
            }
        }
    }
    /// Its cancel was acknowledged, so the store must not restore it as open.
    pub(super) fn cancelled(&self, id: &str) -> bool {
        self.entries.iter().any(|e| e.id == id && e.acked)
    }
    /// Every unresolved leg, and every cascade call left unsent or unproven, by name.
    fn pending(&self) -> Vec<String> {
        let mut notes = self.notes.clone();
        for entry in &self.entries {
            match entry.state {
                State::Cancelling if entry.sent => notes.push(entry.unconfirmed("not confirmed")),
                State::Reading | State::Legs => notes.push(entry.unconfirmed("not checked")),
                _ => {}
            }
            for (kind, id) in &entry.owed {
                notes.push(entry.leg_unknown(*kind, id.is_some(), "not confirmed"));
            }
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
        let mut text = "GRVT couldn’t confirm every order this cancel covered was cancelled; \
            stop-loss and take-profit orders may still be open. Check your open orders, \
            including those of entries"
            .to_owned();
        let mut listed = 0;
        for entry in &self.entries {
            if text.len() + entry.id.len() + 24 > NOTE_BUDGET {
                break;
            }
            text.push_str(if listed == 0 { " " } else { ", " });
            text.push_str(&entry.id);
            listed += 1;
        }
        if listed < self.entries.len() {
            text.push_str(&format!(" and {} more", self.entries.len() - listed));
        }
        Some(text)
    }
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
    let mut text = format!("Not cancelled, because an earlier cancel failed ({cause}):");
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
