//! Entry-cancel TP/SL cascade (TEAL-19 option c, TEAL-180). Backpack places a
//! limit entry's legs as standalone reduce-only trigger orders, so a single-lot
//! bracket shares one client ID stem and cancelling its unfilled entry cancels
//! them in the same command. The design follows OKX's and BingX's.
use super::*;
use std::collections::VecDeque;

/// The link namespace: client IDs whose top byte is this. Caller IDs there are
/// refused and generated plain IDs skip it, so only bracket links carry it.
const LINK_TAG: u32 = 0xF5;
/// Below the tag, a 21-bit stem and a 3-bit mark naming the order's part.
const STEM_MASK: u32 = (1 << 21) - 1;
/// Terminal text is budgeted (about 4 KB); past this the entries are listed instead.
const NOTE_BUDGET: usize = 3_500;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Link {
    /// A linked entry's own cancel or read-back.
    Entry(usize),
    /// One leg's read by its linked client ID, or its cancel.
    Leg(usize, OrderType),
}

pub(super) fn reserved(id: u32) -> bool {
    id >> 24 == LINK_TAG
}
pub(super) const RESERVED_TEXT: &str =
    "Backpack clientOrderId values from 4110417920 to 4127195135 are reserved";
fn compose(stem: u32, mark: u32) -> u32 {
    (LINK_TAG << 24) | (stem << 3) | mark
}
fn leg_mark(kind: OrderType) -> u32 {
    if kind == OrderType::StopLoss { 4 } else { 5 }
}
/// The entry's mark names the legs it was placed with.
pub(super) fn entry_id(stem: u32, legs: &[OrderType]) -> u32 {
    compose(
        stem,
        match legs {
            [OrderType::StopLoss] => 2,
            [OrderType::TakeProfit] => 3,
            _ => 1,
        },
    )
}
pub(super) fn leg_id(stem: u32, kind: OrderType) -> u32 {
    compose(stem, leg_mark(kind))
}
/// A new bracket's stem, sharing no linked ID with an order the store knows.
pub(super) fn bracket_stem(cx: &Cx<'_, Pending>) -> Result<u32, String> {
    let taken: HashSet<u32> = cx
        .store
        .orders()
        .iter()
        .filter_map(|o| o.client_order_id.as_deref()?.parse::<u32>().ok())
        .filter(|id| reserved(*id))
        .map(|id| (id >> 3) & STEM_MASK)
        .collect();
    for _ in 0..64 {
        let mut bytes = [0u8; 4];
        cx.fill_entropy(&mut bytes)?;
        let stem = u32::from_le_bytes(bytes) & STEM_MASK;
        if !taken.contains(&stem) {
            return Ok(stem);
        }
    }
    Err("Backpack cannot mint a bracket link".into())
}
fn leg_name(kind: OrderType) -> &'static str {
    if kind == OrderType::StopLoss {
        "stop-loss"
    } else {
        "take-profit"
    }
}
/// A linked entry's stem and the legs it names.
fn entry_link(client: u32) -> Option<(u32, &'static [OrderType])> {
    if !reserved(client) {
        return None;
    }
    let legs: &'static [OrderType] = match client & 7 {
        1 => &[OrderType::StopLoss, OrderType::TakeProfit],
        2 => &[OrderType::StopLoss],
        3 => &[OrderType::TakeProfit],
        _ => return None,
    };
    Some(((client >> 3) & STEM_MASK, legs))
}
fn parse_client(text: Option<&str>) -> Option<u32> {
    text?.trim().parse().ok()
}
/// The links this client placed, by native ID: a store row that has not
/// carried its client ID yet still finds its legs. Bounded; old ones age out.
#[derive(Default)]
pub(super) struct Links(VecDeque<(String, u32)>);
impl Links {
    const CAP: usize = 256;
    pub(super) fn remember(&mut self, id: &str, client: Option<u32>) {
        let Some(client) = client.filter(|client| entry_link(*client).is_some()) else {
            return;
        };
        self.0.retain(|(known, _)| known != id);
        if self.0.len() == Self::CAP {
            self.0.pop_front();
        }
        self.0.push_back((id.to_owned(), client));
    }
    fn get(&self, id: &str) -> Option<u32> {
        self.0
            .iter()
            .find(|(known, _)| known == id)
            .map(|(_, client)| *client)
    }
}
fn linked_entry(order: &Order, links: &Links) -> Option<(u32, u32, &'static [OrderType])> {
    if order.kind != OrderType::Limit || order.filled != 0.0 {
        return None;
    }
    [
        parse_client(order.client_order_id.as_deref()),
        links.get(&order.id),
    ]
    .into_iter()
    .flatten()
    .find_map(|client| entry_link(client).map(|(stem, legs)| (client, stem, legs)))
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
    symbol: String,
    market: String,
    client: u32,
    stem: u32,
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
            "Backpack couldn’t confirm entry {} was cancelled unfilled ({reason}), so any stop-loss or take-profit placed with it may still be open. Cancel them if you no longer want them",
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
    fn owed_id(&self, kind: OrderType) -> Option<String> {
        self.owed
            .iter()
            .find(|(owed, _)| *owed == kind)
            .and_then(|(_, id)| id.clone())
    }
    fn settle_leg(&mut self, kind: OrderType) {
        self.owed.retain(|(owed, _)| *owed != kind);
    }
}

#[derive(Default)]
pub(super) struct Cascade {
    entries: Vec<Linked>,
    /// Native IDs this command cancels anyway.
    cancelling: Vec<String>,
    notes: Vec<String>,
}

/// Links each unfilled linked entry's cancel to its legs. The command then runs
/// as one serial Plan, so the cascade's reads and cancels can follow each entry.
pub(super) fn attach(
    cx: &Cx<'_, Pending>,
    links: &Links,
    steps: &mut [Step],
    ids: &[String],
) -> Option<Cascade> {
    let mut cascade = Cascade {
        cancelling: ids.to_vec(),
        ..Cascade::default()
    };
    for step in steps {
        let Step::Cancel { id, link, .. } = step else {
            continue;
        };
        let Some(order) = cx.store.order(id) else {
            continue;
        };
        let (Some((client, stem, legs)), Some(market)) =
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
            symbol: order.symbol.clone(),
            market: market.id.clone(),
            client,
            stem,
            legs,
            side: if order.side == OrderSide::Buy {
                "Bid"
            } else {
                "Ask"
            },
            sent: false,
            state: State::Cancelling,
            owed: Vec::new(),
        });
    }
    (!cascade.entries.is_empty()).then_some(cascade)
}

/// One order row, read field by field: a field of an unexpected type or null
/// reads as absent, so an unverified reply shape never drops the whole row and
/// with it a check that fails closed. Only a missing order ID does.
struct Row {
    id: String,
    client: Option<u32>,
    symbol: String,
    side: String,
    status: String,
    executed: Option<f64>,
    trigger: bool,
    reduce_only: bool,
}
impl Row {
    fn read(value: &serde_json::Value) -> Option<Self> {
        let text = |key: &str| {
            value
                .get(key)
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_owned()
        };
        let id = match value.get("id")? {
            serde_json::Value::String(id) if !id.trim().is_empty() => id.clone(),
            serde_json::Value::Number(id) if id.is_u64() => id.to_string(),
            _ => return None,
        };
        let client = match value.get("clientId") {
            Some(serde_json::Value::Number(n)) => n.as_u64().and_then(|n| u32::try_from(n).ok()),
            Some(serde_json::Value::String(n)) => n.trim().parse().ok(),
            _ => None,
        };
        let executed = match value.get("executedQuantity") {
            Some(serde_json::Value::String(n)) => n.parse().ok(),
            Some(serde_json::Value::Number(n)) => n.as_f64(),
            _ => None,
        };
        let trigger = match value.get("triggerPrice") {
            Some(serde_json::Value::String(n)) => n.parse::<f64>().is_ok_and(|n| n > 0.0),
            Some(serde_json::Value::Number(n)) => n.as_f64().is_some_and(|n| n > 0.0),
            _ => false,
        };
        Some(Self {
            id,
            client,
            symbol: text("symbol"),
            side: text("side"),
            status: text("status"),
            executed,
            trigger,
            reduce_only: value.get("reduceOnly") == Some(&serde_json::Value::Bool(true)),
        })
    }
    fn filled(&self) -> Option<f64> {
        self.executed.filter(|n| n.is_finite() && *n >= 0.0)
    }
    fn cancelled(&self) -> bool {
        matches!(self.status.as_str(), "Cancelled" | "Expired")
    }
}
fn object(body: &str) -> Option<Row> {
    Row::read(&serde_json::from_str(body).ok()?)
}
fn read_step(link: Link) -> Step {
    Step::Read { link }
}

impl Cascade {
    /// The signed read a cascade step sends: the entry's history row, or a leg by client ID.
    pub(super) fn read_request(&self, link: Link) -> (&'static str, Params) {
        match link {
            Link::Entry(index) => {
                let entry = &self.entries[index];
                (
                    "/wapi/v1/history/orders",
                    [
                        ("orderId".into(), entry.id.clone()),
                        ("symbol".into(), entry.market.clone()),
                    ]
                    .into(),
                )
            }
            Link::Leg(index, kind) => {
                let entry = &self.entries[index];
                (
                    "/api/v1/order",
                    [
                        ("clientId".into(), leg_id(entry.stem, kind).to_string()),
                        ("symbol".into(), entry.market.clone()),
                    ]
                    .into(),
                )
            }
        }
    }

    pub(super) fn sent(&mut self, link: Link) {
        if let Link::Entry(index) = link {
            self.entries[index].sent = true;
        }
    }

    /// A cascade call that never left: the entry stays open, or the leg is named.
    pub(super) fn not_sent(&mut self, link: Link, reason: &str) {
        match link {
            Link::Entry(index) => self.entries[index].state = State::Settled,
            Link::Leg(index, kind) => {
                let entry = &mut self.entries[index];
                let note = entry.leg_unknown(kind, entry.owed_id(kind).as_deref(), reason);
                entry.settle_leg(kind);
                self.notes.push(note);
            }
        }
    }

    /// Decides from the entry's proven row: only a cancel with zero fill reads its legs.
    fn decide(&mut self, index: usize, row: &Row, steps: &mut Vec<Step>) -> Result<(), String> {
        let entry = &mut self.entries[index];
        entry.state = State::Settled;
        if row.id != entry.id {
            return Err("Backpack answered for another order".into());
        }
        if row.client.is_some_and(|client| client != entry.client) {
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
        for &kind in entry.legs {
            entry.owed.push((kind, None));
            steps.push(read_step(Link::Leg(index, kind)));
        }
        Ok(())
    }

    /// After a linked entry's accepted cancel: its reply proves zero fill, or it is read back.
    pub(super) fn after_entry_cancel(&mut self, index: usize, body: &str) -> Vec<Step> {
        let mut steps = Vec::new();
        let proof = object(body).filter(|row| {
            row.id == self.entries[index].id
                && row
                    .filled()
                    .is_some_and(|filled| filled > 0.0 || row.cancelled())
        });
        match proof {
            Some(row) => {
                if let Err(reason) = self.decide(index, &row, &mut steps) {
                    let note = self.entries[index].unconfirmed(&reason);
                    self.notes.push(note);
                }
            }
            // A reply without the entry's terminal row: its history decides.
            None => {
                self.entries[index].state = State::Reading;
                steps.push(read_step(Link::Entry(index)));
            }
        }
        steps
    }

    /// A linked entry's cancel that Backpack refused: the entry stays open with its legs.
    pub(super) fn entry_refused(&mut self, index: usize) {
        self.entries[index].state = State::Settled;
    }

    /// After a leg's cancel. A refusal names the leg; an unknown one stays owed.
    pub(super) fn after_leg_cancel(
        &mut self,
        index: usize,
        kind: OrderType,
        refusal: Option<&VenueError>,
    ) {
        let entry = &mut self.entries[index];
        match refusal {
            None => entry.settle_leg(kind),
            Some(error) if error.outcome != Some(Outcome::Unknown) => {
                let note = format!(
                    "The {} may still be open: {}",
                    entry.leg(kind, entry.owed_id(kind).as_deref()),
                    error.message
                );
                entry.settle_leg(kind);
                self.notes.push(note);
            }
            Some(_) => {}
        }
    }

    /// A cascade read's reply: the entry's history row, or one leg's row.
    pub(super) fn after_read(&mut self, link: Link, status: u16, body: &str) -> Vec<Step> {
        let mut steps = Vec::new();
        match link {
            Link::Entry(index) => {
                let decided = if (200..300).contains(&status) {
                    serde_json::from_str::<Vec<serde_json::Value>>(body)
                        .ok()
                        .and_then(|rows| {
                            rows.iter()
                                .filter_map(Row::read)
                                .find(|row| row.id == self.entries[index].id)
                        })
                        .ok_or_else(|| "its order history row is unreadable".to_owned())
                } else {
                    Err(format!("Backpack HTTP {status}"))
                };
                let decided = decided.and_then(|row| self.decide(index, &row, &mut steps));
                self.entries[index].state = State::Settled;
                if let Err(reason) = decided {
                    let note = self.entries[index].unconfirmed(&reason);
                    self.notes.push(note);
                }
            }
            Link::Leg(index, kind) => {
                let entry = &self.entries[index];
                let expected = leg_id(entry.stem, kind);
                let live = if status == 404 {
                    // The entry names this leg, so it was placed or its placement may
                    // still be in flight: an absence never proves it gone.
                    Err("Backpack has no open order with its ID".to_owned())
                } else if !(200..300).contains(&status) {
                    Err(format!("Backpack HTTP {status}"))
                } else {
                    object(body)
                        .ok_or_else(|| "its order row is unreadable".to_owned())
                        .and_then(|row| {
                            if row.client != Some(expected)
                                || row.symbol != entry.market
                                || row.side.is_empty()
                                || row.side == entry.side
                                || !row.reduce_only
                                || !row.trigger
                            {
                                return Err("its row doesn’t match the entry".to_owned());
                            }
                            match row.status.as_str() {
                                "New" | "TriggerPending" | "PartiallyFilled" => Ok(Some(row.id)),
                                "Filled" | "Cancelled" | "Expired" | "TriggerFailed" => Ok(None),
                                status => Err(format!("its status is {status}")),
                            }
                        })
                };
                let entry = &mut self.entries[index];
                match live {
                    Ok(Some(id)) if !self.cancelling.contains(&id) => {
                        if let Some(owed) = entry.owed.iter_mut().find(|(owed, _)| *owed == kind) {
                            owed.1 = Some(id.clone());
                        }
                        steps.push(Step::Cancel {
                            symbol: entry.symbol.clone(),
                            id,
                            optional: true,
                            link: Some(link),
                        });
                    }
                    // Gone, or this command's own cancel of it reports it.
                    Ok(_) => entry.settle_leg(kind),
                    Err(reason) => {
                        let note = entry.leg_unknown(kind, None, &reason);
                        entry.settle_leg(kind);
                        self.notes.push(note);
                    }
                }
            }
        }
        steps
    }

    /// A lost cascade read: what it was deciding stays unresolved and is named.
    pub(super) fn read_lost(&mut self, link: Link, reason: &str) {
        match link {
            Link::Entry(index) => {
                let entry = &mut self.entries[index];
                entry.state = State::Settled;
                let note = entry.unconfirmed(reason);
                self.notes.push(note);
            }
            Link::Leg(index, kind) => {
                let entry = &mut self.entries[index];
                let note = entry.leg_unknown(kind, None, reason);
                entry.settle_leg(kind);
                self.notes.push(note);
            }
        }
    }

    pub(super) fn note(&mut self, note: String) {
        self.notes.push(note);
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
        let mut text = "Backpack couldn’t confirm every order this cancel covered was cancelled; \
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

/// A cancelled entry whose link only its reply revealed: the store never knew
/// it, so its legs were not followed. A fill rules it out.
pub(super) fn missed_link(
    store: &safe_cex_engine::Store,
    links: &Links,
    id: &str,
    body: &str,
) -> Option<String> {
    let own = object(body).filter(|row| row.id == id);
    if own
        .as_ref()
        .is_some_and(|row| row.filled().is_some_and(|filled| filled > 0.0))
    {
        return None;
    }
    let revealed = own
        .as_ref()
        .and_then(|row| row.client)
        .is_some_and(|client| entry_link(client).is_some())
        || store
            .order(id)
            .is_some_and(|order| linked_entry(order, links).is_some());
    revealed.then(|| format!(
        "Entry {id} was cancelled, but any stop-loss or take-profit placed with it may still be open: Backpack hadn’t reported its link yet. Check your open orders and cancel them if you no longer want them"
    ))
}

pub(super) fn not_attempted(cause: &str) -> VenueError {
    VenueError::new(format!(
        "Not attempted after an earlier cancel failed: {cause}"
    ))
    .outcome(Outcome::NotSent)
}
pub(super) fn skipped_note(ids: &[&str], cause: &str, budget: usize) -> Option<String> {
    if ids.is_empty() {
        return None;
    }
    let mut text = format!("Not cancelled, because an earlier cancel failed ({cause}):");
    let mut listed = 0;
    for id in ids {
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
pub(super) const SKIPPED_BUDGET: usize = NOTE_BUDGET;
