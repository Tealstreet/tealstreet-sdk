//! TEAL-182 (TEAL-19 option c): cancelling an entry that has not filled at all
//! also cancels the positional TP/SL placed with it. Every decision is read from
//! WOO, never the store, and anything not proven ends the command naming it.
use super::{Pending, Step, answer_failure};
use crate::Woo;
use crate::wire::{Envelope, id, optional_number};
use safe_cex_engine::model::OrderSide;
use safe_cex_engine::text::JoinWith;
use safe_cex_engine::{Cx, Method, Outcome, Response};
use serde::Deserialize;

/// Link IDs are the 16-digit numbers starting with 8: a 15-digit stem plus a mark.
/// The highest, 8_999_999_999_999_992, stays inside JavaScript's safe-integer range.
const FLOOR: u64 = 8_000_000_000_000_000;
const CEILING: u64 = 9_000_000_000_000_000;
const STEMS: u64 = 100_000_000_000_000;
const ENTRY_MARK: u64 = 1;
const LEG_MARK: u64 = 2;
pub(super) const RESERVED: &str =
    "WOO client order IDs from 8000000000000000 to 8999999999999999 are reserved for TP/SL links";
/// Entry read-backs before an entry still pending cancel counts as unconfirmed.
const ENTRY_READS: u8 = 3;
const REREAD_MS: f64 = 300.0;
/// Terminal text is budgeted (about 4 KB), so past this the entries are listed.
const NOTE_BUDGET: usize = 3_500;

pub(super) fn reserved(id: &str) -> bool {
    id.parse::<u64>()
        .is_ok_and(|n| (FLOOR..CEILING).contains(&n))
}
pub(super) fn mint(cx: &Cx<'_, Pending>) -> Result<u64, String> {
    let mut bytes = [0u8; 8];
    cx.fill_entropy(&mut bytes)?;
    Ok(FLOOR / 10 + u64::from_le_bytes(bytes) % STEMS)
}
pub(super) fn entry_id(stem: u64) -> u64 {
    stem * 10 + ENTRY_MARK
}
pub(super) fn leg_id(stem: u64) -> u64 {
    stem * 10 + LEG_MARK
}
/// The stem of a linked entry's or leg's client ID.
pub(super) fn stem(id: &str) -> Option<u64> {
    (id.len() == 16 && reserved(id)).then(|| id.parse::<u64>().ok().map(|n| n / 10))?
}
/// The stem of a linked entry's client ID.
pub(super) fn entry_link(id: &str) -> Option<u64> {
    let n = id.parse::<u64>().ok()?;
    (id.len() == 16 && reserved(id) && n % 10 == ENTRY_MARK).then_some(n / 10)
}

#[derive(Clone)]
pub(super) struct Cascade {
    pub entry: String,
    pub symbol: String,
    pub native: String,
    /// `None` for an entry never seen with its client ID, until the read-back says.
    pub stem: Option<u64>,
    pub side: OrderSide,
    pub hedged: bool,
    /// Algo parents this command cancels itself.
    pub cancelling: Vec<String>,
}
/// The calls after an unfilled linked entry's cancel, each carrying its cascade.
#[derive(Clone)]
pub(super) enum Call {
    /// The entry's own row: its link, its status and its fill.
    Entry(Box<Cascade>, u8),
    /// Whether a position on the entry's side is open, which the TP/SL protects.
    Positions(Box<Cascade>),
    /// The entry's positional TP/SL, found by its linked client ID.
    Legs(Box<Cascade>),
    /// The cancel of that algo, by its root ID.
    Cancel(Box<Cascade>, String),
}
impl Cascade {
    fn closing(&self) -> &'static str {
        if self.side == OrderSide::Buy {
            "SELL"
        } else {
            "BUY"
        }
    }
    fn position_side(&self) -> &'static str {
        match (self.hedged, self.side) {
            (false, _) => "BOTH",
            (true, OrderSide::Buy) => "LONG",
            (true, OrderSide::Sell) => "SHORT",
        }
    }
    fn unconfirmed(&self, reason: &str) -> String {
        format!(
            "WOO couldn’t confirm entry {} was cancelled unfilled ({reason}), so the stop-loss and take-profit placed with it may still be open. Cancel them if you no longer want them",
            self.entry
        )
    }
    fn leg_unknown(&self, reason: &str) -> String {
        format!(
            "WOO couldn’t confirm the stop-loss and take-profit of cancelled entry {} were cancelled ({reason}), so they may still be open. Check your open orders and cancel them if they’re still there",
            self.entry
        )
    }
}
impl Call {
    pub(super) fn cascade_mut(&mut self) -> &mut Cascade {
        match self {
            Call::Entry(c, _) | Call::Positions(c) | Call::Legs(c) | Call::Cancel(c, _) => c,
        }
    }
    fn cascade(&self) -> &Cascade {
        match self {
            Call::Entry(c, _) | Call::Positions(c) | Call::Legs(c) | Call::Cancel(c, _) => c,
        }
    }
    pub(super) fn write(&self) -> bool {
        matches!(self, Call::Cancel(..))
    }
    pub(super) fn http(&self) -> (Method, String, Vec<(String, String)>) {
        match self {
            Call::Entry(c, _) => (Method::Get, format!("/v1/order/{}", c.entry), vec![]),
            Call::Positions(_) => (Method::Get, "/v3/positions".into(), vec![]),
            Call::Legs(c) => (
                Method::Get,
                "/v3/algo/orders".into(),
                vec![
                    ("symbol".into(), c.native.clone()),
                    ("algoType".into(), "POSITIONAL_TP_SL".into()),
                    ("status".into(), "INCOMPLETE".into()),
                ],
            ),
            Call::Cancel(_, root) => (Method::Delete, format!("/v3/algo/order/{root}"), vec![]),
        }
    }
    /// What this call, never sent, leaves open.
    pub(super) fn unsent(&self, error: &str) -> String {
        let c = self.cascade();
        match self {
            Call::Entry(..) => c.unconfirmed(&format!("not checked: {error}")),
            _ => c.leg_unknown(&format!("not sent: {error}")),
        }
    }
    /// What this call, still queued when the command stopped, leaves open.
    /// An entry not yet known to be linked names nothing; its own failure shows.
    pub(super) fn pending(&self) -> Option<(String, bool)> {
        let c = self.cascade();
        let note = match self {
            Call::Entry(..) => c.unconfirmed("not checked"),
            _ => c.leg_unknown("not checked"),
        };
        c.stem.is_some().then_some((note, false))
    }
}

/// The detail of every note, or past the budget, every entry named compactly.
pub(super) fn bounded(notes: &[(String, bool)]) -> String {
    let detailed = notes
        .iter()
        .map(|(n, _)| n.as_str())
        .collect::<Vec<_>>()
        .join_with(". ");
    if detailed.len() <= NOTE_BUDGET {
        return detailed;
    }
    let mut entries: Vec<&str> = notes
        .iter()
        .filter_map(|(n, _)| n.split("entry ").nth(1)?.split(&[' ', ',', ':'][..]).next())
        .collect();
    entries.dedup();
    let mut text = "WOO couldn’t confirm the stop-loss and take-profit of every cancelled entry \
        were cancelled. Check your open orders, including the stop-loss and take-profit of entries"
        .to_owned();
    let mut listed = 0;
    for entry in &entries {
        if text.len() + entry.len() + 24 > NOTE_BUDGET {
            break;
        }
        text.push_str(if listed == 0 { " " } else { ", " });
        text.push_str(entry);
        listed += 1;
    }
    if listed < entries.len() {
        text.push_str(&format!(" and {} more", entries.len() - listed));
    }
    text
}
pub(super) fn with_notes(message: String, notes: &[(String, bool)]) -> String {
    if notes.is_empty() {
        message
    } else {
        format!("{message}; {}", bounded(notes))
    }
}

/// `GET /v1/order/{id}`.
#[derive(Deserialize, Default)]
#[serde(default)]
struct EntryRow {
    #[serde(deserialize_with = "id")]
    order_id: String,
    symbol: String,
    status: String,
    #[serde(deserialize_with = "optional_number")]
    executed: Option<f64>,
    /// `None` when the row omits the field; WOO reports a plain order as null or 0.
    #[serde(deserialize_with = "present_id")]
    client_order_id: Option<String>,
}
fn present_id<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    id(d).map(Some)
}
/// `GET /v3/positions` data.
#[derive(Deserialize)]
struct Positions {
    positions: Vec<PositionRow>,
}
#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct PositionRow {
    symbol: String,
    #[serde(deserialize_with = "optional_number")]
    holding: Option<f64>,
    position_side: String,
}
/// `GET /v3/algo/orders` data.
#[derive(Deserialize)]
struct Algos {
    rows: Vec<AlgoRow>,
    meta: Meta,
}
#[derive(Deserialize)]
struct Meta {
    total: u64,
}
#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct AlgoRow {
    #[serde(deserialize_with = "id")]
    algo_order_id: String,
    #[serde(deserialize_with = "id")]
    client_order_id: String,
    #[serde(deserialize_with = "id")]
    root_algo_order_id: String,
    symbol: String,
    algo_type: String,
    algo_status: String,
    side: String,
    position_side: String,
    reduce_only: Option<bool>,
    #[serde(rename = "type")]
    kind: String,
    child_orders: Vec<AlgoRow>,
}
fn parsed<'a, T: Deserialize<'a>>(body: &'a str) -> Result<T, String> {
    serde_json::from_str(body).map_err(|e| e.to_string())
}

enum Next {
    Call(Call),
    Reread(Call),
    Note(String, bool),
    Done,
}

impl Woo {
    pub(super) fn cascade_answer(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        call: Call,
        answer: Result<&Response<'_>, &str>,
    ) {
        let next = match answer {
            Err(lost) => {
                let c = call.cascade();
                let reason = format!("the call was lost: {lost}");
                Next::Note(
                    match call {
                        Call::Entry(..) => c.unconfirmed(&reason),
                        _ => c.leg_unknown(&reason),
                    },
                    true,
                )
            }
            Ok(response) => self.cascade_decide(cx, call, response),
        };
        let Some(job) = self.trading.active.as_mut() else {
            return;
        };
        // The entry cancel succeeded; a lost cascade call is the unknown operation.
        if let Next::Note(_, true) = next
            && job.telemetry_unknown.is_none()
        {
            job.telemetry_unknown = job
                .cascade_request
                .map(|request| (request, answer.ok().map(|response| response.status)));
        }
        match next {
            Next::Call(call) => job.steps.push_front(Step::Cascade(call)),
            Next::Reread(call) => {
                job.steps.push_front(Step::Cascade(call));
                self.trading.timer = Some(cx.set_timer(REREAD_MS));
            }
            Next::Note(note, lost) => job.notes.push((note, lost)),
            Next::Done => (),
        }
    }
    fn cascade_decide(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        call: Call,
        response: &Response<'_>,
    ) -> Next {
        let body = Envelope::checked(response.body).and_then(|envelope| {
            if response.status >= 400 {
                Err(format!("WOO HTTP {}", response.status))
            } else {
                Ok(envelope)
            }
        });
        match call {
            Call::Entry(mut c, attempt) => {
                let row = match body.and_then(|_| parsed::<EntryRow>(response.body)) {
                    Ok(row) => row,
                    Err(error) => return Next::Note(c.unconfirmed(&error), false),
                };
                if row.order_id != c.entry || row.symbol != c.native {
                    return Next::Note(c.unconfirmed("its read-back is another order"), false);
                }
                let client = row.client_order_id.as_deref();
                let stem = match (c.stem, client) {
                    (Some(stem), _) => stem,
                    // WOO's row names its link, or proves it plain with null, 0 or a
                    // caller ID outside the link range; an omitted field proves nothing.
                    (None, Some(client)) => match entry_link(client) {
                        Some(stem) => *c.stem.insert(stem),
                        None if client.is_empty()
                            || client == "0"
                            || client.bytes().all(|b| b.is_ascii_digit()) && !reserved(client) =>
                        {
                            return Next::Done;
                        }
                        None => {
                            return Next::Note(
                                c.unconfirmed("its read-back doesn’t say whether it was linked"),
                                false,
                            );
                        }
                    },
                    (None, None) => {
                        return Next::Note(
                            c.unconfirmed("its read-back doesn’t say whether it was linked"),
                            false,
                        );
                    }
                };
                if client != Some(entry_id(stem).to_string().as_str()) {
                    return Next::Note(c.unconfirmed("its read-back carries another link"), false);
                }
                let Some(executed) = row.executed.filter(|n| n.is_finite() && *n >= 0.0) else {
                    return Next::Note(c.unconfirmed("its fill is unreadable"), false);
                };
                if executed > 0.0 {
                    // A partly filled entry keeps its TP/SL for the filled part.
                    return Next::Done;
                }
                match Some(row.status.as_str()).filter(|s| !s.is_empty()) {
                    Some("CANCELLED") => {
                        self.trading.forget_link(&c.entry);
                        Next::Call(Call::Positions(c))
                    }
                    Some("NEW" | "CANCEL_SENT" | "CANCEL_ALL_SENT" | "REPLACED")
                        if attempt + 1 < ENTRY_READS =>
                    {
                        Next::Reread(Call::Entry(c, attempt + 1))
                    }
                    status => Next::Note(
                        c.unconfirmed(&format!(
                            "WOO reports it {}",
                            status.unwrap_or("unreadable")
                        )),
                        false,
                    ),
                }
            }
            Call::Positions(c) => {
                let kept = |reason: &str| {
                    format!(
                        "WOO couldn’t read your positions ({reason}), so the stop-loss and take-profit placed with cancelled entry {} were kept and may still be open. Cancel them if you no longer want them",
                        c.entry
                    )
                };
                let rows = match body
                    .and_then(|envelope| envelope.payload())
                    .and_then(parsed::<Positions>)
                {
                    Ok(data) => data.positions,
                    Err(error) => return Next::Note(kept(&error), false),
                };
                if rows.iter().any(|r| r.symbol.is_empty()) {
                    return Next::Note(kept("a position row has no symbol"), false);
                }
                for row in rows.iter().filter(|r| r.symbol == c.native) {
                    let Some(holding) = row.holding.filter(|n| n.is_finite()) else {
                        return Next::Note(kept("a holding is unreadable"), false);
                    };
                    // WOO's positional TP/SL closes the whole position, so one on
                    // this side protects it too and stays (ruling 6(b)).
                    // Hedged, only a row whose side and sign both say "the other leg"
                    // lets the cascade go on.
                    let other_leg = c.hedged
                        && match c.side {
                            OrderSide::Buy => row.position_side == "SHORT" && holding < 0.0,
                            OrderSide::Sell => row.position_side == "LONG" && holding > 0.0,
                        };
                    let protects = holding != 0.0 && !other_leg;
                    if protects {
                        return Next::Note(
                            format!(
                                "Kept the stop-loss and take-profit placed with cancelled entry {}, because WOO applies them to the whole position and it protects your open {} position",
                                c.entry, c.symbol
                            ),
                            false,
                        );
                    }
                }
                Next::Call(Call::Legs(c))
            }
            Call::Legs(c) => {
                let data = match body
                    .and_then(|envelope| envelope.payload())
                    .and_then(parsed::<Algos>)
                {
                    Ok(data) => data,
                    Err(error) => return Next::Note(c.leg_unknown(&error), false),
                };
                if data.meta.total != data.rows.len() as u64 {
                    return Next::Note(c.leg_unknown("the algo list is incomplete"), false);
                }
                let Some(stem) = c.stem else {
                    return Next::Note(c.leg_unknown("its link is unknown"), false);
                };
                let link = leg_id(stem).to_string();
                let linked: Vec<&AlgoRow> = data
                    .rows
                    .iter()
                    .filter(|r| r.client_order_id == link)
                    .collect();
                let [row] = linked[..] else {
                    return Next::Note(
                        c.leg_unknown(if linked.is_empty() {
                            "WOO lists no open TP/SL with its link"
                        } else {
                            "WOO lists more than one TP/SL with its link"
                        }),
                        false,
                    );
                };
                match self.cascade_own_leg(&c, row) {
                    Some(root) if c.cancelling.contains(&root) => Next::Done,
                    Some(root) => Next::Call(Call::Cancel(c, root)),
                    None => Next::Note(c.leg_unknown("its TP/SL doesn’t match the entry"), false),
                }
            }
            Call::Cancel(c, root) => match body.and_then(|envelope| {
                #[derive(Deserialize)]
                struct Ack {
                    success: Option<bool>,
                }
                // As the ordinary mutation path, a nested `success: false` is a refusal;
                // a nested result that doesn't parse proves nothing either way.
                match envelope
                    .data
                    .map(|data| (data.get(), parsed::<Ack>(data.get())))
                {
                    None | Some(("null", _)) => Ok(envelope),
                    Some((_, Ok(Ack { success }))) if success != Some(false) => Ok(envelope),
                    Some((_, Ok(_))) => Err("WOO mutation was not accepted".to_owned()),
                    Some((_, Err(_))) => Err("WOO's reply to the cancel is unreadable".to_owned()),
                }
            }) {
                Ok(_) => {
                    cx.store.invalidate_order_snapshots();
                    self.account_refresh(cx);
                    Next::Done
                }
                Err(message) => {
                    let error = answer_failure(response, message);
                    Next::Note(
                        format!(
                            "WOO didn’t cancel TP/SL {root} of cancelled entry {}: {}, so it may still be open",
                            c.entry, error.message
                        ),
                        error.outcome == Some(Outcome::Unknown),
                    )
                }
            },
        }
    }
    /// The root ID of the entry's own positional TP/SL, only if every field says so.
    fn cascade_own_leg(&self, c: &Cascade, row: &AlgoRow) -> Option<String> {
        let root = &row.algo_order_id;
        let own = super::canonical_id(root)
            && row.symbol == c.native
            && row.algo_type == "POSITIONAL_TP_SL"
            && row.algo_status == "NEW"
            && row.side == c.closing()
            && row.position_side == c.position_side()
            && row.reduce_only == Some(true)
            && row.root_algo_order_id == *root;
        let legs_own = !row.child_orders.is_empty()
            && row.child_orders.iter().all(|leg| {
                leg.symbol == c.native
                    && matches!(leg.algo_type.as_str(), "STOP_LOSS" | "TAKE_PROFIT")
                    && leg.kind == "CLOSE_POSITION"
                    && leg.side == c.closing()
                    && leg.position_side == c.position_side()
                    && leg.reduce_only == Some(true)
                    && leg.root_algo_order_id == *root
            });
        (own && legs_own).then(|| root.clone())
    }
}
