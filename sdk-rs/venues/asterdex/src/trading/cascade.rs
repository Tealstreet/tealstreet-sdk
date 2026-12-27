//! Entry-cancel TP/SL cascade (TEAL-19 option c, TEAL-181). Aster places attached
//! legs as standalone reduce-only conditional orders, so a single-lot bracket
//! shares one client ID stem and cancelling its unfilled entry cancels them in the
//! same command. The design follows OKX's and BingX's.
use super::*;
use safe_cex_engine::gone_order::OrderEnd;

/// Every link starts here. This venue refuses caller client IDs and sends none of
/// its own otherwise, and Aster's generated IDs are 22 characters.
const LINK_PREFIX: &str = "tslk";
/// `tslk` and 24 lowercase hex digits.
const STEM_LEN: usize = 28;
/// Terminal text is budgeted (about 4 KB); past this the entries are listed instead.
const NOTE_BUDGET: usize = 3_500;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Link {
    /// A linked entry's own cancel or read-back.
    Entry(usize),
    /// One leg's read by its linked client ID, or its cancel.
    Leg(usize, OrderType),
}

/// A new bracket's stem; the entry appends `e` and its mark, each leg its own mark.
pub(super) fn bracket_stem(cx: &Cx<'_, Pending>) -> Result<String, String> {
    let mut bytes = [0u8; 12];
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
fn stem_of(id: &str, len: usize) -> Option<&str> {
    (id.len() == len
        && id.starts_with(LINK_PREFIX)
        && id.as_bytes()[LINK_PREFIX.len()..STEM_LEN]
            .iter()
            .all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')))
    .then(|| &id[..STEM_LEN])
}
/// A linked entry's stem and the legs it names.
pub(super) fn entry_link(client: Option<&str>) -> Option<(&str, &'static [OrderType])> {
    let id = client?;
    let stem = stem_of(id, STEM_LEN + 2)?;
    if id.as_bytes()[STEM_LEN] != b'e' {
        return None;
    }
    let legs: &'static [OrderType] = match id.as_bytes()[STEM_LEN + 1] {
        b's' => &[OrderType::StopLoss],
        b't' => &[OrderType::TakeProfit],
        b'b' => &[OrderType::StopLoss, OrderType::TakeProfit],
        _ => return None,
    };
    Some((stem, legs))
}
/// A linked leg's client ID: an edited leg's replacement keeps it.
pub(super) fn is_leg_link(client: Option<&str>) -> bool {
    client.is_some_and(|id| {
        stem_of(id, STEM_LEN + 1).is_some() && matches!(id.as_bytes()[STEM_LEN], b's' | b't')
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
    stem: String,
    legs: &'static [OrderType],
    /// The entry's native side; its legs close it from the other side. An entry
    /// known only from its acknowledgement takes it from its proven row.
    side: Option<&'static str>,
    sent: bool,
    state: State,
    /// Legs whose read or cancel is outstanding, with their native ID once read.
    owed: Vec<(OrderType, Option<String>)>,
    /// Legs read again after their cancel found them already gone.
    reread: Vec<OrderType>,
}
impl Linked {
    fn unconfirmed(&self, reason: &str) -> String {
        format!(
            "Aster couldn’t confirm entry {} was cancelled unfilled ({reason}), so any stop-loss or take-profit placed with it may still be open. Check your open orders and cancel them if you no longer want them",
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
    fn hedge_side(&self) -> &'static str {
        if self.side == Some("BUY") {
            "LONG"
        } else {
            "SHORT"
        }
    }
}

/// One of the caller's own accepted cancels in this command.
struct Own {
    id: String,
    /// Its client ID, when this client knows it: a leg's link.
    client: Option<String>,
    /// Its reply was the order's own row in a terminal state.
    ended: bool,
    /// Its `elements` row.
    write: Option<usize>,
}

#[derive(Default)]
pub(super) struct Cascade {
    entries: Vec<Linked>,
    notes: Vec<String>,
    /// The caller's accepted cancels, at most one per caller step.
    own: Vec<Own>,
}

/// An unfilled limit or market entry's link, from its row or, before the store
/// sees it, from the placement acknowledgement (`placed`: native ID to linked
/// client ID, empty for an unlinked placement).
fn linked_entry(
    order: Option<&Order>,
    id: &str,
    placed: &HashMap<String, String>,
) -> Option<(String, &'static [OrderType])> {
    if order
        .is_some_and(|o| !matches!(o.kind, OrderType::Limit | OrderType::Market) || o.filled != 0.0)
    {
        return None;
    }
    [
        order.and_then(|o| o.client_order_id.as_deref()),
        placed.get(id).map(String::as_str),
    ]
    .into_iter()
    .flatten()
    .find_map(|client| entry_link(Some(client)).map(|(stem, legs)| (stem.to_owned(), legs)))
}

/// Links each unfilled linked entry's cancel to its legs. Aster cancels already run
/// as one serial Plan; the cascade's reads and cancels follow the caller's own
/// cancels, so a cascade call that fails ends only cascade work.
pub(super) fn attach(cx: &Cx<'_, Pending>, placed: &HashMap<String, String>, job: &mut Job) {
    let mut cascade = Cascade::default();
    for step in &mut job.steps {
        let Call::Cancel {
            id,
            filled_at_amend: None,
            link,
        } = &mut step.call
        else {
            continue;
        };
        let order = cx.store.order(id);
        let Some((stem, legs)) = linked_entry(order, id, placed) else {
            continue;
        };
        if cascade.entries.iter().any(|e| e.id == *id) {
            continue;
        }
        let Some(symbol) = step.query.value("symbol").map(str::to_owned) else {
            continue;
        };
        *link = Some(Link::Entry(cascade.entries.len()));
        cascade.entries.push(Linked {
            id: id.clone(),
            symbol,
            stem,
            legs,
            side: order.map(|o| {
                if o.side == OrderSide::Buy {
                    "BUY"
                } else {
                    "SELL"
                }
            }),
            sent: false,
            state: State::Cancelling,
            owed: Vec::new(),
            reread: Vec::new(),
        });
    }
    if !cascade.entries.is_empty() {
        job.cascade = Some(cascade);
    }
}

/// One order row, read field by field: a field of an unexpected type or null reads
/// as absent, so an unexpected reply shape never drops a check that fails closed.
pub(super) struct Row {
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
impl Row {
    /// Through the account's order-row decoder, so the cascade adds no JSON
    /// decoder of its own. A missing `status` proves no state at all.
    pub(super) fn read(body: &str) -> Option<Self> {
        let row: crate::account::OrderRow<'_> = serde_json::from_str(body).ok()?;
        let order = &row.row;
        Some(Self {
            order_id: order.order_id.to_string(),
            symbol: order.symbol.to_string(),
            side: order.side.to_string(),
            position_side: row
                .position_side
                .as_deref()
                .or(order.position_side.as_deref())
                .unwrap_or("")
                .to_owned(),
            kind: order.kind.to_string(),
            status: row.status.as_deref().unwrap_or("unreported").to_owned(),
            executed_qty: order.executed_qty.parse().ok(),
            client_order_id: order.client_order_id.as_deref().unwrap_or("").to_owned(),
            reduce_only: order.reduce_only,
        })
    }
    fn filled(&self) -> Option<f64> {
        self.executed_qty.filter(|n| n.is_finite() && *n >= 0.0)
    }
    fn cancelled(&self) -> bool {
        matches!(self.status.as_str(), "CANCELED" | "EXPIRED")
    }
}
/// How the order in this one-order reply ended (TEAL-1262); `None` while it is live or
/// not the one asked for.
pub(crate) fn order_end(body: &str, id: &str) -> Option<OrderEnd> {
    let row = Row::read(body).filter(|row| row.order_id == id)?;
    match row.status.as_str() {
        "FILLED" => Some(OrderEnd::Filled(None)),
        "REJECTED" => Some(OrderEnd::Cancelled),
        _ => row.cancelled().then_some(OrderEnd::Cancelled),
    }
}
fn read_step(entry: &Linked, link: Link) -> Planned {
    let query = Query::new().str("symbol", &entry.symbol);
    let query = match link {
        Link::Entry(_) => query.str("orderId", &entry.id),
        Link::Leg(_, kind) => query.str("origClientOrderId", &leg_id(&entry.stem, kind)),
    };
    Planned {
        method: Method::Get,
        endpoint: "order",
        query,
        call: Call::Read { link },
        role: None,
    }
}
/// How a cascade read ended: Aster's row, or why it proves nothing.
pub(super) enum ReadReply<'a> {
    Body(&'a str),
    Absent,
    Failed(String),
}

impl Cascade {
    /// The caller's own accepted cancel: a leg it proved ended is not named when
    /// the cascade finds it cancelled.
    pub(super) fn own_cancel(
        &mut self,
        id: &str,
        client: Option<&str>,
        ended: bool,
        write: Option<usize>,
    ) {
        self.own.push(Own {
            id: id.to_owned(),
            client: client.map(str::to_owned),
            ended,
            write,
        });
    }
    /// A leg the caller's own cancel reported applied, read live after it: that
    /// cancel's `elements` row.
    pub(super) fn own_write(&self, id: &str) -> Option<usize> {
        self.own
            .iter()
            .find(|own| own.id == id)
            .and_then(|own| own.write)
    }
    /// The caller's order a linked entry's link names.
    pub(super) fn entry_id(&self, link: Link) -> Option<&str> {
        match link {
            Link::Entry(index) => Some(&self.entries[index].id),
            _ => None,
        }
    }
    /// The client ID a leg read's link names; every order it reopens carries it.
    pub(super) fn leg_link(&self, link: Link) -> Option<String> {
        match link {
            Link::Leg(index, kind) => Some(leg_id(&self.entries[index].stem, kind)),
            Link::Entry(_) => None,
        }
    }
    fn ended_here(&self, id: &str) -> bool {
        self.own.iter().any(|own| own.ended && own.id == id)
    }
    pub(super) fn sent(&mut self, link: Link) {
        if let Link::Entry(index) = link {
            self.entries[index].sent = true;
        }
    }
    /// Decides from the entry's proven row: only a cancel with zero fill reads its legs.
    fn decide(&mut self, index: usize, row: &Row, steps: &mut Vec<Planned>) -> Result<(), String> {
        let entry = &mut self.entries[index];
        entry.state = State::Settled;
        if row.order_id != entry.id || row.symbol != entry.symbol {
            return Err("Aster answered for another order".into());
        }
        if row.client_order_id != entry_id(&entry.stem, entry.legs) {
            return Err("its client ID doesn’t match".into());
        }
        let side = match row.side.as_str() {
            "BUY" => "BUY",
            "SELL" => "SELL",
            _ => return Err("its side is unreadable".into()),
        };
        if entry.side.is_some_and(|known| known != side) {
            return Err("Aster answered for another order".into());
        }
        entry.side = Some(side);
        let filled = row.filled().ok_or("its fill is unreadable")?;
        if filled > 0.0 {
            // A partly filled entry keeps its legs unchanged, but a live one wasn't cancelled.
            return match row.status.as_str() {
                "CANCELED" | "EXPIRED" | "FILLED" => Ok(()),
                status => Err(format!("its status is {status}")),
            };
        }
        if !row.cancelled() {
            return Err(format!("its status is {}", row.status));
        }
        for &kind in entry.legs {
            entry.owed.push((kind, None));
            steps.push(read_step(entry, Link::Leg(index, kind)));
        }
        Ok(())
    }

    /// After a linked entry's cancel: its own reply row proves zero fill, or the
    /// entry is read back. `body` is the accepted reply; `None` a refused cancel.
    pub(super) fn after_entry_cancel(&mut self, index: usize, body: Option<&str>) -> Vec<Planned> {
        let mut steps = Vec::new();
        let Some(body) = body else {
            // A refused cancel left the entry open, with its legs.
            self.entries[index].state = State::Settled;
            return steps;
        };
        let id = self.entries[index].id.clone();
        let proof = Row::read(body).filter(|row| {
            row.order_id == id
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
            // Already gone (-2011), or a reply without its row: what happened decides.
            None => {
                let entry = &mut self.entries[index];
                entry.state = State::Reading;
                steps.push(read_step(entry, Link::Entry(index)));
            }
        }
        steps
    }

    /// After a leg's cancel: a refusal names the leg; an unknown one stays owed.
    pub(super) fn after_leg_cancel(
        &mut self,
        index: usize,
        kind: OrderType,
        result: Result<(), Option<&str>>,
    ) {
        let entry = &mut self.entries[index];
        match result {
            Ok(()) => entry.settle_leg(kind),
            Err(Some(refusal)) => {
                let id = entry.owed_id(kind);
                let note = format!(
                    "The {} may still be open: {refusal}",
                    entry.leg(kind, id.as_deref())
                );
                entry.settle_leg(kind);
                self.notes.push(note);
            }
            Err(None) => {}
        }
    }

    /// A leg cancel answered `-2011`: the leg ended, or another client's edit
    /// replaced it under the same linked ID. One more read decides; a second
    /// `-2011` names the leg.
    pub(super) fn after_leg_gone(&mut self, index: usize, kind: OrderType) -> Vec<Planned> {
        let entry = &mut self.entries[index];
        if entry.reread.contains(&kind) {
            let id = entry.owed_id(kind);
            let note =
                entry.leg_unknown(kind, id.as_deref(), "it was replaced while being cancelled");
            entry.settle_leg(kind);
            self.notes.push(note);
            return Vec::new();
        }
        entry.reread.push(kind);
        vec![read_step(entry, Link::Leg(index, kind))]
    }

    /// A cascade read's reply: the entry's own row, or one leg's. Also returns the
    /// orders this client marked cancelled that the read leaves possibly open: a
    /// leg read live, or the caller's unproven cancel of a leg the read didn't
    /// prove ended.
    pub(super) fn after_read(
        &mut self,
        link: Link,
        reply: ReadReply<'_>,
    ) -> (Vec<Planned>, Vec<String>) {
        let mut steps = Vec::new();
        let mut reopened = Vec::new();
        match link {
            Link::Entry(index) => {
                let decided = match reply {
                    ReadReply::Body(body) => {
                        Row::read(body).ok_or_else(|| "unreadable order row".to_owned())
                    }
                    ReadReply::Absent => Err("Aster has no record of it".to_owned()),
                    ReadReply::Failed(reason) => Err(reason),
                }
                .and_then(|row| self.decide(index, &row, &mut steps));
                self.entries[index].state = State::Settled;
                if let Err(reason) = decided {
                    let note = self.entries[index].unconfirmed(&reason);
                    self.notes.push(note);
                }
            }
            Link::Leg(index, kind) => {
                let entry = &self.entries[index];
                let expected = leg_id(&entry.stem, kind);
                let native_type = if kind == OrderType::StopLoss {
                    "STOP_MARKET"
                } else {
                    "TAKE_PROFIT_MARKET"
                };
                // The order ID the read proved no longer open, if any.
                let mut ended = None;
                let live = match reply {
                    // The entry names this leg, so it was placed or may still be in
                    // flight: an absence never proves it gone.
                    ReadReply::Absent => Err("Aster has no record of it".to_owned()),
                    ReadReply::Failed(reason) => Err(reason),
                    ReadReply::Body(body) => (|| {
                        let row = Row::read(body).ok_or("unreadable order row")?;
                        if row.client_order_id != expected
                            || row.symbol != entry.symbol
                            || row.kind != native_type
                            || entry.side.is_none_or(|side| {
                                row.side != if side == "BUY" { "SELL" } else { "BUY" }
                            })
                            // Hedge mode closes through the entry's own position side instead.
                            || !(row.reduce_only || row.position_side == entry.hedge_side())
                        {
                            return Err("its row doesn’t match the entry".to_owned());
                        }
                        if matches!(
                            row.status.as_str(),
                            "FILLED" | "CANCELED" | "EXPIRED" | "REJECTED"
                        ) {
                            ended = Some(row.order_id.clone());
                        }
                        match row.status.as_str() {
                            "NEW" | "PARTIALLY_FILLED" => Ok(Some(row.order_id)),
                            // An edit, from this client or another, cancels first and
                            // may not have placed its replacement yet: only this
                            // command's own proven cancel rules that out.
                            "CANCELED"
                                if entry.reread.contains(&kind)
                                    || !self.ended_here(&row.order_id) =>
                            {
                                Err("it was cancelled elsewhere first, and an edit may still be replacing it"
                                    .to_owned())
                            }
                            "FILLED" | "CANCELED" | "EXPIRED" | "REJECTED" => Ok(None),
                            status => Err(format!("its status is {status}")),
                        }
                    })(),
                };
                let entry = &mut self.entries[index];
                if let Ok(Some(id)) = &live
                    && let Some(owed) = entry.owed.iter_mut().find(|(owed, _)| *owed == kind)
                {
                    owed.1 = Some(id.clone());
                }
                if live.is_err() {
                    reopened.extend(
                        (self.own.iter())
                            .filter(|own| {
                                !own.ended
                                    && own.client.as_deref() == Some(expected.as_str())
                                    && ended.as_deref() != Some(own.id.as_str())
                            })
                            .map(|own| own.id.clone()),
                    );
                }
                match live {
                    Ok(Some(id)) => {
                        reopened.push(id.clone());
                        steps.push(Planned {
                            method: Method::Delete,
                            endpoint: "order",
                            query: Query::new()
                                .str("symbol", &entry.symbol)
                                .str("orderId", &id),
                            call: Call::Cancel {
                                id,
                                filled_at_amend: None,
                                link: Some(link),
                            },
                            role: None,
                        });
                    }
                    Ok(None) => entry.settle_leg(kind),
                    Err(reason) => {
                        let id = entry.owed_id(kind);
                        let note = entry.leg_unknown(kind, id.as_deref(), &reason);
                        entry.settle_leg(kind);
                        self.notes.push(note);
                    }
                }
            }
        }
        (steps, reopened)
    }

    /// The terminal detail: every unresolved leg, every cascade call left unsent
    /// or unproven (a call is marked sent when issued, so an engine-sealed one is
    /// named too), and `missed`; compacted to the entries, `missed`'s included,
    /// when it would overflow.
    pub(super) fn detail(&self, missed: &[(String, String)]) -> Option<String> {
        let mut text = String::new();
        let mut add = |note: &str| {
            if !text.is_empty() {
                text.push_str(". ");
            }
            text.push_str(note);
        };
        for note in &self.notes {
            add(note);
        }
        for entry in &self.entries {
            match entry.state {
                State::Cancelling if entry.sent => add(&entry.unconfirmed("not confirmed")),
                State::Reading => add(&entry.unconfirmed("not checked")),
                _ => {}
            }
            for (kind, id) in &entry.owed {
                add(&entry.leg_unknown(*kind, id.as_deref(), "not confirmed"));
            }
        }
        for (_, note) in missed {
            add(note);
        }
        if text.is_empty() {
            return None;
        }
        if text.len() <= NOTE_BUDGET {
            return Some(text);
        }
        let mut text = "Aster couldn’t confirm every order this cancel covered was cancelled; \
            stop-loss and take-profit orders may still be open. Check your open orders, \
            including those of entries"
            .to_owned();
        let ids: Vec<&str> = (self.entries.iter().map(|entry| entry.id.as_str()))
            .chain(missed.iter().map(|(id, _)| id.as_str()))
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

/// Aster's answer for an order it no longer knows (`-2011`): that order is not open.
pub(super) fn unknown_order(body: &str) -> bool {
    serde_json::from_str::<safe_cex_venue_binance::wire::ErrorBody<'_>>(body)
        .is_ok_and(|error| error.code == -2011)
}
/// A leg cancel's reply proves the leg ended only with its own row in a terminal
/// state. Anything else leaves it possibly open, and its row live; `-2011` is
/// read again first.
pub(super) fn leg_ended(id: &str, body: &str) -> bool {
    Row::read(body).is_some_and(|row| {
        row.order_id == id
            && matches!(
                row.status.as_str(),
                "CANCELED" | "EXPIRED" | "FILLED" | "REJECTED"
            )
    })
}
/// Unfilled entries whose client ID neither the store nor this client's memory
/// knows, decided at admission: only their cancel reply can rule a link out.
pub(super) fn unidentified(
    cx: &Cx<'_, Pending>,
    placed: &HashMap<String, String>,
    job: &Job,
) -> Vec<String> {
    job.steps
        .iter()
        .filter_map(|step| match &step.call {
            Call::Cancel {
                id,
                filled_at_amend: None,
                link: None,
            } => Some(id),
            _ => None,
        })
        .filter(|id| {
            !placed.contains_key(*id)
                && match cx.store.order(id) {
                    Some(order) => {
                        matches!(order.kind, OrderType::Limit | OrderType::Market)
                            && order.filled == 0.0
                            && order.client_order_id.as_deref().is_none_or(str::is_empty)
                    }
                    // Not in the store, and not placed by this client.
                    None => true,
                }
        })
        .cloned()
        .collect()
}
/// A cancelled entry the command didn't follow: its reply reveals a link, or the
/// store never knew its client ID and the reply doesn't rule a link out with a
/// plain client ID or a fill. Its legs are named, never guessed at. An
/// already-gone reply (`-2011`) is ruling 5's residual.
pub(super) fn missed_link(id: &str, body: &str, unidentified: bool) -> Option<String> {
    let reason = match Row::read(body).filter(|row| row.order_id == id) {
        Some(row) if row.filled().is_some_and(|filled| filled > 0.0) => return None,
        Some(row) if entry_link(Some(&row.client_order_id)).is_some() => {
            "Aster hadn’t reported its link yet"
        }
        Some(row) if !row.client_order_id.is_empty() => return None,
        _ if unidentified && !unknown_order(body) => "Aster didn’t report its client ID",
        _ => return None,
    };
    Some(format!(
        "Entry {id} was cancelled, but any stop-loss or take-profit placed with it may still be open: {reason}. Check your open orders and cancel them if you no longer want them"
    ))
}
