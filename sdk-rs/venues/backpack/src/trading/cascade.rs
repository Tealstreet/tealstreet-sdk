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
pub(super) const NOTE_BUDGET: usize = 3_500;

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
/// Stems this client minted lately: a bracket prepared in the same command, or
/// still in flight, never shares one even before its rows reach the store.
#[derive(Default)]
pub(super) struct Stems(VecDeque<u32>);
impl Stems {
    const CAP: usize = 4096;
    /// A new bracket's stem, sharing no linked ID with an order the store knows
    /// or a bracket this client minted lately.
    pub(super) fn mint(&mut self, cx: &Cx<'_, Pending>) -> Result<u32, String> {
        let stored = cx
            .store
            .orders()
            .iter()
            .filter_map(|o| o.client_order_id.as_deref()?.parse::<u32>().ok())
            .collect::<Vec<_>>();
        self.mint_from(&stored, |bytes| cx.fill_entropy(bytes))
    }
    fn mint_from(
        &mut self,
        stored: &[u32],
        mut fill: impl FnMut(&mut [u8]) -> Result<(), String>,
    ) -> Result<u32, String> {
        let taken: HashSet<u32> = stored
            .iter()
            .filter(|id| reserved(**id))
            .map(|id| (id >> 3) & STEM_MASK)
            .chain(self.0.iter().copied())
            .collect();
        for _ in 0..64 {
            let mut bytes = [0u8; 4];
            fill(&mut bytes)?;
            let stem = u32::from_le_bytes(bytes) & STEM_MASK;
            if !taken.contains(&stem) {
                if self.0.len() == Self::CAP {
                    self.0.pop_front();
                }
                self.0.push_back(stem);
                return Ok(stem);
            }
        }
        Err("Backpack cannot mint a bracket link".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_repeated_draw_never_reuses_a_stem_minted_or_stored() {
        let draws = [7u32, 7, 7, 9, 9, 11];
        let mut next = draws.iter();
        let mut fill = |bytes: &mut [u8]| {
            bytes.copy_from_slice(&next.next().unwrap().to_le_bytes());
            Ok(())
        };
        let mut stems = Stems::default();
        let stored = [leg_id(9, OrderType::StopLoss), 9 << 3];
        assert_eq!(stems.mint_from(&stored, &mut fill), Ok(7));
        // 7 was minted and 9 is stored as a link: both are skipped.
        assert_eq!(stems.mint_from(&stored, &mut fill), Ok(11));
    }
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
/// What a linked entry's client ID shares with its legs'.
pub(super) fn stem(order: &Order, links: &Links) -> Option<String> {
    let client = parse_client(order.client_order_id.as_deref()).or_else(|| links.get(&order.id))?;
    reserved(client).then(|| (client >> 3).to_string())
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
/// Unfilled limit entries whose client ID the store never knew, decided at
/// admission so a snapshot dropping the row mid-cancel can't hide one.
pub(super) fn unidentified(
    store: &safe_cex_engine::Store,
    links: &Links,
    ids: &[String],
) -> Vec<String> {
    ids.iter()
        .filter(|id| {
            store.order(id).is_some_and(|order| {
                order.kind == OrderType::Limit
                    && order.filled == 0.0
                    && parse_client(order.client_order_id.as_deref()).is_none()
                    && links.get(id).is_none()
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
    /// The user's cancels an early stop left unattempted; kept through compaction.
    skipped: Option<String>,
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
    for step in steps.iter_mut() {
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
    // Linked entries go first, so their legs are read before any of the user's
    // own cancels of them; the order of independent cancels is not significant.
    steps.sort_by_key(|step| {
        !matches!(
            step,
            Step::Cancel {
                link: Some(Link::Entry(_)),
                ..
            }
        )
    });
    (!cascade.entries.is_empty()).then_some(cascade)
}

/// One reply field of whatever JSON type Backpack sent; an unexpected type
/// reads as absent, so an unverified shape never drops a row and with it a
/// check that fails closed.
#[derive(Deserialize)]
#[serde(untagged)]
enum Field {
    Text(String),
    Whole(u64),
    Number(f64),
    Flag(bool),
    Other(serde::de::IgnoredAny),
}
impl Field {
    fn text(&self) -> Option<String> {
        match self {
            Self::Text(text) => Some(text.clone()),
            Self::Whole(n) => Some(n.to_string()),
            _ => None,
        }
    }
    fn number(&self) -> Option<f64> {
        match self {
            Self::Text(text) => text.trim().parse().ok(),
            Self::Whole(n) => Some(*n as f64),
            Self::Number(n) => Some(*n),
            _ => None,
        }
    }
}
/// `Some(None)` for an explicit `null`, `None` for a missing key.
fn present<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Option<Field>>, D::Error> {
    Option::<Field>::deserialize(d).map(Some)
}
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct Wire {
    id: Option<Field>,
    #[serde(deserialize_with = "present")]
    client_id: Option<Option<Field>>,
    symbol: Option<Field>,
    side: Option<Field>,
    status: Option<Field>,
    executed_quantity: Option<Field>,
    trigger_price: Option<Field>,
    reduce_only: Option<Field>,
}
/// One order row. Only a missing order ID drops it.
struct Row {
    id: String,
    client: Option<u32>,
    /// The reply carried `clientId`, even as `null`: it says whether one exists.
    client_reported: bool,
    symbol: String,
    side: String,
    status: String,
    executed: Option<f64>,
    trigger: bool,
    reduce_only: bool,
}
impl Row {
    fn read(wire: Wire) -> Option<Self> {
        let text = |field: &Option<Field>| field.as_ref().and_then(Field::text).unwrap_or_default();
        let id = wire
            .id
            .as_ref()
            .and_then(Field::text)
            .filter(|id| !id.trim().is_empty())?;
        let client = wire
            .client_id
            .as_ref()
            .and_then(|field| field.as_ref()?.text()?.trim().parse::<u32>().ok());
        // Only an explicit null or a valid uint32 says whether a link exists.
        let client_reported = matches!(wire.client_id, Some(None)) || client.is_some();
        Some(Self {
            id,
            client,
            client_reported,
            symbol: text(&wire.symbol),
            side: text(&wire.side),
            status: text(&wire.status),
            executed: wire.executed_quantity.as_ref().and_then(Field::number),
            trigger: wire
                .trigger_price
                .as_ref()
                .and_then(Field::number)
                .is_some_and(|n| n > 0.0),
            reduce_only: matches!(wire.reduce_only, Some(Field::Flag(true))),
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
    Row::read(serde_json::from_str(body).ok()?)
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

    /// After a leg's accepted cancel: only its own terminal row settles it.
    pub(super) fn after_leg_reply(&mut self, index: usize, kind: OrderType, body: &str) {
        let entry = &mut self.entries[index];
        let id = entry.owed_id(kind);
        let proven = object(body).is_some_and(|row| {
            Some(&row.id) == id.as_ref()
                && matches!(
                    row.status.as_str(),
                    "Cancelled" | "Expired" | "Filled" | "TriggerFailed"
                )
        });
        if !proven {
            let note = entry.leg_unknown(kind, id.as_deref(), "Backpack didn’t confirm its cancel");
            self.notes.push(note);
        }
        self.entries[index].settle_leg(kind);
    }

    /// After one of the user's own cancels: a live leg this command left to it
    /// settles only on that leg's own terminal row.
    pub(super) fn after_user_cancel(&mut self, id: &str, body: &str) {
        let owed: Vec<(usize, OrderType)> = self
            .entries
            .iter()
            .enumerate()
            .flat_map(|(index, entry)| {
                entry
                    .owed
                    .iter()
                    .filter(|(_, owed)| owed.as_deref() == Some(id))
                    .map(move |(kind, _)| (index, *kind))
            })
            .collect();
        for (index, kind) in owed {
            self.after_leg_reply(index, kind, body);
        }
    }

    /// After a leg's failed cancel. A refusal names the leg; an unknown one stays owed.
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
                    serde_json::from_str::<Vec<Wire>>(body)
                        .ok()
                        .and_then(|rows| {
                            rows.into_iter()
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
                    // The user's own cancel of it must prove it, as a cascade cancel would.
                    Ok(Some(id)) => {
                        if let Some(owed) = entry.owed.iter_mut().find(|(owed, _)| *owed == kind) {
                            owed.1 = Some(id);
                        }
                    }
                    Ok(None) => entry.settle_leg(kind),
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

    pub(super) fn skipped(&mut self, note: String) {
        self.skipped = Some(note);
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
        let legs = self.legs_detail(NOTE_BUDGET - self.skipped.as_ref().map_or(0, String::len));
        let detail: Vec<String> = legs.into_iter().chain(self.skipped.clone()).collect();
        (!detail.is_empty()).then(|| detail.join(". "))
    }

    pub(super) fn legs_detail(&self, budget: usize) -> Option<String> {
        let notes = self.pending();
        if notes.is_empty() {
            return None;
        }
        let detailed = notes.join(". ");
        if detailed.len() <= budget {
            return Some(detailed);
        }
        let mut text = "Backpack couldn’t confirm every order this cancel covered was cancelled; \
            stop-loss and take-profit orders may still be open. Check your open orders, \
            including those of entries"
            .to_owned();
        let mut listed = 0;
        for entry in &self.entries {
            if text.len() + entry.id.len() + 24 > budget {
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

/// A cancelled entry the command can't follow: its reply reveals a link the
/// store never knew, or the store never knew its client ID and the reply
/// doesn't report one either. A fill, or a reported plain client ID, rules it out.
pub(super) fn missed_link(
    store: &safe_cex_engine::Store,
    links: &Links,
    id: &str,
    body: &str,
    unidentified: &[String],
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
    let unreported = unidentified.iter().any(|known| known == id)
        && !own.as_ref().is_some_and(|row| row.client_reported);
    let reason = if revealed {
        "Backpack hadn’t reported its link yet"
    } else if unreported {
        "Backpack didn’t report its client ID"
    } else {
        return None;
    };
    Some(format!(
        "Entry {id} was cancelled, but any stop-loss or take-profit placed with it may still be open: {reason}. Check your open orders and cancel them if you no longer want them"
    ))
}

pub(super) fn not_attempted(cause: &str) -> VenueError {
    VenueError::new(format!("Not attempted, because {cause}")).outcome(Outcome::NotSent)
}
pub(super) fn skipped_note(ids: &[&str], cause: &str, budget: usize) -> Option<String> {
    if ids.is_empty() {
        return None;
    }
    let mut text = format!("Not cancelled, because {cause}:");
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
/// The unattempted list's share of the terminal budget; the rest names legs.
pub(super) const SKIPPED_BUDGET: usize = 1_000;
