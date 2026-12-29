//! An entry's attached stop works only once the entry has filled whole, and Hyperliquid cancels it
//! with a part-filled entry (live, TEAL-1267). So a cancel first gives the filled part a stop of
//! its own, and is sent only once a list shows that stop.
use super::*;
use crate::wire::OrderRow;
use safe_cex_engine::error::{CANCEL_HELD, ErrorCause, already_filled, closed_unconfirmed};
use safe_cex_engine::stop_move::{SHOWN_WAIT_MS, names};
use safe_cex_engine::write_plan::{Element, ElementOutcome, ElementResult};

const LOOK_MS: f64 = 250.0;
/// Looks between two order reads.
const READ_EVERY: u32 = 10;
/// A cancelled order can still read `open` for seconds (live 2026-12-27).
const FINAL_RETRY_MS: f64 = 200.0;
/// Auto stop loss's own client ID namespace.
const AUTO_STOP_TAG: &str = "0x74736173";
const TOO_SMALL: &str = "Order must have minimum value of $10.";

/// Starts the text of an entry's own unconfirmed cancel, which also says what its filled part has.
pub(super) const CANCEL_UNCONFIRMED: &str = "Cancelling your ";

/// What a cancel reads before and after it is sent.
#[derive(Clone, Debug, PartialEq)]
pub enum CoverRead {
    /// A frame-fed page never read which account its key trades for.
    Role,
    /// One market group's open orders.
    Orders(String),
    /// The same group's positions, read after its orders.
    State(String),
    /// The cancelled entry's own final status.
    Final,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Stage {
    /// Reading what each entry has filled.
    Judging,
    /// Between entries.
    Next,
    /// The separate stop is being placed, then looked for.
    Placing,
    /// The entry is being cancelled.
    Clearing,
    /// Its final fills are being read.
    Closing,
    /// A stop for what filled during the cancel is being placed.
    Topping,
    /// The entry filled whole, so the separate stop is being cancelled.
    Dropping,
}

struct Wait {
    timer: TimerId,
    until: f64,
    looks: u32,
}

/// A part-filled entry whose stop goes with it.
struct Filled {
    entry: Order,
    /// The attached stop: its ID, price and client ID.
    stop_id: String,
    stop: f64,
    tag: Option<String>,
    take_profit: bool,
    filled: f64,
    /// Sized stops at least as near that already stand on this side.
    standing: f64,
    size: f64,
    /// The separate stop's client ID, once it is sent. `None` after that when the part was too
    /// small for one.
    placed: Option<String>,
    /// What had filled when it ended, as its own stream row told it.
    ended: Option<f64>,
    /// Hyperliquid called it already gone when its cancel arrived (TEAL-1262).
    gone: bool,
}
impl Filled {
    fn side(&self) -> OrderSide {
        opposite(self.entry.side)
    }
    fn named(&self) -> String {
        entry_text(&self.entry)
    }
    fn how_it_ended(&self) -> &'static str {
        if self.gone {
            "was already closed"
        } else {
            "was cancelled"
        }
    }
    /// Another stop already covers the rest of what filled.
    fn is_partly_covered(&self) -> bool {
        self.size < self.filled * (1. - 1e-9)
    }
}

/// An order left open, and why, in the words the user reads.
struct Kept {
    id: String,
    text: String,
}

pub(super) struct Cover {
    stage: Stage,
    /// Entries not judged yet.
    entries: Vec<Order>,
    /// Every order this command names: a stop it cancels itself is not replaced.
    named: HashSet<String>,
    /// The same orders as the command lists them: their IDs and client IDs.
    targets: Vec<(String, Option<String>)>,
    dexes: VecDeque<String>,
    judged: Vec<Filled>,
    /// Entries that need no stop of their own.
    plain: Vec<Order>,
    filled: VecDeque<Filled>,
    now: Option<Filled>,
    /// Orders that had ended by themselves: filled, or not proven cancelled.
    ended_first: Vec<VenueError>,
    /// The final error names every order already.
    told_all: bool,
    kept: Vec<Kept>,
    /// What a lost answer leaves open besides the named orders.
    unproven: Option<String>,
    /// Entries whose own turn began, and why the command ended before their cancel. Another try
    /// could place a second stop, so the engine gets a reason and makes none.
    begun: HashSet<String>,
    ended_by: String,
    /// Orders this command did cancel, named beside a held one.
    cancelled: Vec<String>,
    wait: Option<Wait>,
    reading: Option<CoverRead>,
}

fn opposite(side: OrderSide) -> OrderSide {
    match side {
        OrderSide::Buy => OrderSide::Sell,
        OrderSide::Sell => OrderSide::Buy,
    }
}
fn entry_text(order: &Order) -> String {
    let side = match order.side {
        OrderSide::Buy => "buy",
        OrderSide::Sell => "sell",
    };
    format!("{} {side} at {}", order.symbol, order.price)
}
fn is_stop(row: &OrderRow<'_>) -> bool {
    row.order_type.starts_with("Stop")
}
fn tagged(cloid: Option<&str>) -> bool {
    cloid.is_some_and(|cloid| cloid.starts_with(AUTO_STOP_TAG))
}
/// Contracts the store shows on the side `entry` opens.
fn stored_position(store: &safe_cex_engine::Store, entry: &Order) -> f64 {
    let side = match entry.side {
        OrderSide::Buy => PositionSide::Long,
        OrderSide::Sell => PositionSide::Short,
    };
    store
        .positions()
        .iter()
        .filter(|p| p.symbol == entry.symbol && p.side == side)
        .map(|p| p.contracts.abs())
        .sum()
}

impl Cover {
    fn new(
        entries: Vec<Order>,
        named: HashSet<String>,
        targets: Vec<(String, Option<String>)>,
        dexes: VecDeque<String>,
    ) -> Self {
        Self {
            stage: Stage::Judging,
            entries,
            named,
            targets,
            dexes,
            judged: Vec::new(),
            plain: Vec::new(),
            filled: VecDeque::new(),
            now: None,
            ended_first: Vec::new(),
            told_all: false,
            kept: Vec::new(),
            unproven: None,
            begun: HashSet::new(),
            ended_by: String::new(),
            cancelled: Vec::new(),
            wait: None,
            reading: None,
        }
    }
    pub(super) fn waiting(&self) -> bool {
        self.wait.is_some()
    }
    pub(super) fn end_wait(&mut self) -> Option<TimerId> {
        self.wait.take().map(|wait| wait.timer)
    }
    pub(super) fn placing(&self) -> bool {
        matches!(self.stage, Stage::Placing | Stage::Topping)
    }
    pub(super) fn is_reading(&self) -> bool {
        self.reading.is_some()
    }
    pub(super) fn names(&self, id: &str) -> bool {
        self.named.contains(id)
    }
    /// The markets it may still write to.
    pub(super) fn symbols(&self) -> impl Iterator<Item = &str> {
        let part = self.judged.iter().chain(&self.filled).chain(&self.now);
        let entries = self.entries.iter().chain(&self.plain);
        entries
            .chain(part.map(|filled| &filled.entry))
            .map(|order| order.symbol.as_str())
    }
    fn keep(&mut self, filled: &Filled, reason: &str) {
        self.hold(&filled.entry, held(filled, reason));
    }
    fn hold(&mut self, order: &Order, text: String) {
        self.kept.push(Kept {
            id: order.id.clone(),
            text,
        });
    }
    /// One result for each order the command names, in its order, then what is unproven besides.
    /// The journal has one row per write, and a stop's comes before its entry's.
    pub(super) fn outcomes(&self, journal: &write_plan::Journal) -> Vec<ElementOutcome> {
        let sent = journal.cancelled();
        let own = self.targets.iter().map(|(id, client)| {
            let result = (sent.get(id.as_str()).cloned()).unwrap_or_else(|| self.unsent(id));
            (client.clone(), result)
        });
        let waiting = (self.now.as_ref()).filter(|_| journal.sending_stop(|id| self.names(id)));
        let besides = (self.unproven.clone()).or_else(|| Some(self.lost_stop(waiting?)));
        let besides = besides.map(|text| {
            let mut error = VenueError::new(text).outcome(Outcome::Unknown);
            error.presents = true;
            let error = Box::new(error);
            (None, ElementResult::Unknown { error })
        });
        own.chain(besides)
            .enumerate()
            .map(|(index, (client_order_id, result))| ElementOutcome {
                element: Element {
                    index,
                    client_order_id,
                    role: None,
                },
                result,
            })
            .collect()
    }
    /// Why no cancel went out for this order. One never reached has no reason of its own, so
    /// the engine still gives it its turn.
    fn unsent(&self, id: &str) -> ElementResult {
        let kept = self.kept.iter().find(|kept| kept.id == id);
        let waiting = (self.now.as_ref())
            .filter(|now| self.stage == Stage::Placing && now.entry.id == id)
            .map(|filled| held(filled, &unconfirmed_reason(filled)));
        let text = kept.map(|kept| kept.text.clone()).or(waiting);
        let error = text.map(|text| {
            let mut error = VenueError::new(text)
                .kind(ErrorKind::Rejected)
                .outcome(Outcome::Rejected);
            error.presents = true;
            Box::new(error)
        });
        let error = error.or_else(|| {
            let ended = VenueError::new(self.ended_by.clone()).outcome(Outcome::NotSent);
            (self.begun.contains(id)).then(|| Box::new(ended))
        });
        ElementResult::NotSent { error }
    }
    /// What an unanswered write about the separate stop leaves open.
    fn lost_stop(&self, filled: &Filled) -> String {
        match self.stage {
            Stage::Topping => late_fill_bare(filled, filled.size, "was not confirmed"),
            Stage::Dropping => both_stops(filled),
            _ => format!(
                "A separate stop at {} may still be open. Check your open orders.",
                filled.stop
            ),
        }
    }
    pub(super) fn note_cancelled(&mut self, order: &Order) {
        // The separate stop it takes back is not an order the user named.
        if self.stage != Stage::Dropping {
            self.cancelled.push(entry_text(order));
        }
    }
    /// The write out now cancels the entry, or takes the separate stop back.
    pub(super) fn ends_entry(&self) -> bool {
        matches!(self.stage, Stage::Clearing | Stage::Dropping)
    }
    /// Nothing is left to protect, so no write follows the one out now.
    pub(super) fn finishing(&self) -> bool {
        self.stage == Stage::Next && self.entries.is_empty() && self.filled.is_empty()
    }
    pub(super) fn note_gone(&mut self) {
        if self.stage == Stage::Clearing
            && let Some(now) = &mut self.now
        {
            now.gone = true;
        }
    }
    pub(super) fn ended_first(&mut self, error: VenueError) {
        self.ended_first.push(error);
    }
    fn has_told(&self) -> bool {
        !self.kept.is_empty() || !self.ended_first.is_empty()
    }
    /// What went and what stayed. Held orders come last, so the text ends with their reason.
    fn told(&self) -> String {
        let went = match self.cancelled.as_slice() {
            [] => String::new(),
            few @ ([_] | [_, _] | [_, _, _]) => format!("Cancelled: {}. ", few.join(", ")),
            many => format!("{} other orders were cancelled. ", many.len()),
        };
        let ended = self.ended_first.iter().map(|error| error.message.as_str());
        let stayed: Vec<_> = ended
            .chain(self.kept.iter().map(|kept| kept.text.as_str()))
            .collect();
        format!("{went}{}", stayed.join(" "))
    }
    /// No write may follow this command's end: the entries never reached are the engine's to
    /// try again.
    fn leave_rest(&mut self) {
        self.entries.clear();
        self.filled.clear();
    }
    fn kept_error(&self) -> VenueError {
        let unproven = |error: &VenueError| error.outcome == Some(Outcome::Unknown);
        let unknown = self.ended_first.iter().any(unproven);
        let mut error = VenueError::new(self.told())
            .kind(ErrorKind::Rejected)
            .outcome(if unknown {
                Outcome::Unknown
            } else {
                Outcome::Rejected
            });
        if self.kept.is_empty() && !unknown {
            error.cause_code = Some(ErrorCause::OrderGone);
        }
        error.presents = true;
        error
    }
}

fn held(filled: &Filled, reason: &str) -> String {
    format!(
        "Your {} was not cancelled. {} of it has filled, and {reason}: {CANCEL_HELD}",
        filled.named(),
        filled.filled
    )
}
fn unconfirmed_reason(filled: &Filled) -> String {
    format!(
        "a separate stop at {} for that part wasn’t confirmed, so it may still be open. Check your open orders",
        filled.stop
    )
}
fn unread(order: &Order) -> String {
    format!(
        "Your {} was not cancelled, because Hyperliquid did not say how much of it has filled: {CANCEL_HELD}",
        entry_text(order)
    )
}

impl Hyperliquid {
    /// The orders a cancel can send at once, and what the rest need first. Only an opening perp
    /// limit with a stop resting on its other side can have one attached.
    pub(super) fn split_cover(
        &self,
        cx: &Cx<'_, Pending>,
        orders: Vec<Order>,
    ) -> (VecDeque<Step>, Option<Box<Cover>>) {
        let named: HashSet<String> = orders.iter().map(|order| order.id.clone()).collect();
        let targets = (orders.iter())
            .map(|order| (order.id.clone(), order.client_order_id.clone()))
            .collect();
        let known = cx.store.loaded().orders && !cx.store.loaded().orders_stale;
        let (entries, plain): (Vec<_>, Vec<_>) = orders.into_iter().partition(|order| {
            order.kind == OrderType::Limit
                && !order.reduce_only
                && !self.spot_market(cx, &order.symbol)
                && !self.sent_bare(order)
                && (!known
                    || cx.store.orders().iter().any(|stop| {
                        stop.kind == OrderType::StopLoss
                            && stop.symbol == order.symbol
                            && stop.side != order.side
                            && stop.amount > 0.
                            && !named.contains(&stop.id)
                    }))
        });
        let mut steps = VecDeque::new();
        // An empty cancel ends at once, as before.
        if !plain.is_empty() || entries.is_empty() {
            steps.push_back(Step::Cancel(plain));
        }
        let mut dexes = VecDeque::new();
        for entry in &entries {
            let dex = self.dex_of(cx, &entry.symbol).to_owned();
            if !dexes.contains(&dex) {
                dexes.push_back(dex);
            }
        }
        let cover =
            (!entries.is_empty()).then(|| Box::new(Cover::new(entries, named, targets, dexes)));
        (steps, cover)
    }

    /// This engine sent the order itself, with no stop attached.
    fn sent_bare(&self, order: &Order) -> bool {
        order
            .client_order_id
            .as_ref()
            .and_then(|cloid| self.account.records.get(cloid))
            .is_some_and(|record| !record.with_legs)
    }

    fn cover(&mut self) -> Option<&mut Cover> {
        self.trading.active.as_mut()?.cover.as_deref_mut()
    }
    pub(super) fn placing_cover(&self) -> bool {
        self.trading
            .active
            .as_ref()
            .and_then(|job| job.cover.as_ref())
            .is_some_and(|cover| cover.placing())
    }

    /// The next part of a cancel once its last write is answered. `false` leaves it to the driver.
    pub(super) fn cover_next(&mut self, cx: &mut Cx<'_, Pending>) -> bool {
        let Some(job) = self.trading.active.as_mut() else {
            return false;
        };
        if !job.steps.is_empty() {
            return false;
        }
        let Some(cover) = job.cover.as_mut() else {
            return false;
        };
        match cover.stage {
            Stage::Judging => {
                if let Err(error) = self.park_trade_builder(cx) {
                    self.finish_trade(cx, Err(error));
                    return true;
                }
                self.read_judgement(cx);
                true
            }
            Stage::Placing => {
                self.await_cover(cx);
                true
            }
            // The stop for the late fills was accepted.
            Stage::Topping | Stage::Next | Stage::Dropping | Stage::Clearing | Stage::Closing => {
                if let Some(filled) = cover.now.take()
                    && cover.stage == Stage::Topping
                    && filled.placed.is_none()
                {
                    let text = cancelled_text(&filled, &covered(&filled));
                    cx.notice(Level::Info, code::ORDER_PARTIALLY_FILLED, text);
                }
                cover.stage = Stage::Next;
                let Some(mut filled) = cover.filled.pop_front() else {
                    let gone = job.gone.as_mut();
                    if let Some(error) = gone.and_then(cancel_check::GoneCheck::take_error) {
                        cover.ended_first(error);
                    }
                    if !cover.has_told() {
                        return false;
                    }
                    cover.told_all = true;
                    let error = cover.kept_error();
                    self.finish_trade(cx, Err(error));
                    return true;
                };
                if too_small(cx.store, &filled, filled.size) {
                    job.steps.push_back(cover.clear_bare(cx.store, filled));
                    return false;
                }
                match mint_cloid(cx) {
                    Ok(minted) => {
                        let cloid = keep_namespace(filled.tag.as_deref(), minted);
                        filled.placed = Some(cloid.clone());
                        job.steps.push_back(Step::Place(separate_stop(
                            &filled,
                            filled.size,
                            cloid,
                        )));
                        cover.begun.insert(filled.entry.id.clone());
                        cover.now = Some(filled);
                        cover.stage = Stage::Placing;
                        false
                    }
                    Err(error) => {
                        cover.keep(
                            &filled,
                            &format!("a separate stop for that part could not be made ({error})"),
                        );
                        self.cover_next(cx)
                    }
                }
            }
        }
    }

    fn read_judgement(&mut self, cx: &mut Cx<'_, Pending>) {
        let next = if self.user().is_none() {
            Some(CoverRead::Role)
        } else {
            self.cover().and_then(|cover| {
                cover.dexes.front().cloned().map(|dex| {
                    if cover.judged.is_empty() {
                        CoverRead::Orders(dex)
                    } else {
                        CoverRead::State(dex)
                    }
                })
            })
        };
        match next {
            Some(read) => self.read_cover(cx, read),
            None => {
                self.end_cover_read(cx);
                if let Some(job) = self.trading.active.as_mut()
                    && let Some(cover) = job.cover.as_mut()
                {
                    cover.stage = Stage::Next;
                    let plain = std::mem::take(&mut cover.plain);
                    if !plain.is_empty() {
                        job.steps.push_back(Step::Cancel(plain));
                    }
                }
                self.release_trade_builder(cx);
            }
        }
    }

    /// Issue one read under the job's own bound, which the first read of a stretch starts.
    fn read_cover(&mut self, cx: &mut Cx<'_, Pending>, read: CoverRead) {
        let Some(job) = self.trading.active.as_mut() else {
            return;
        };
        if self.trading.amend_wait.is_none() {
            let custody = job.custody.as_ref().unwrap();
            job.amend_deadline = Some(if job.effective {
                cx.now + AMEND_READ_MS
            } else {
                custody.amend_deadline(cx.now)
            });
            let amend = job.amend_owner().unwrap();
            self.trading.amend_wait = Some((cx.set_timer(amend.deadline - cx.now), amend));
        }
        let amend = job.amend_owner().unwrap();
        let Some(cover) = job.cover.as_mut() else {
            return;
        };
        cover.reading = Some(read.clone());
        let entry = cover.now.as_ref().map(|filled| filled.entry.id.clone());
        self.trading.amend_issuing = true;
        self.issue_cover_read(cx, read, amend, entry.as_deref());
        self.trading.amend_issuing = false;
    }
    fn end_cover_read(&mut self, cx: &mut Cx<'_, Pending>) {
        if let Some((timer, _)) = self.trading.amend_wait.take() {
            cx.clear_timer(timer);
        }
        if let Some((timer, _, _)) = self.trading.amend_retry.take() {
            cx.clear_timer(timer);
        }
        if let Some(job) = self.trading.active.as_mut() {
            job.amend_deadline = None;
            if let Some(cover) = job.cover.as_mut() {
                cover.reading = None;
            }
        }
    }
    pub(super) fn cover_reading(&self) -> bool {
        self.trading
            .active
            .as_ref()
            .and_then(|job| job.cover.as_ref())
            .is_some_and(|cover| cover.is_reading())
    }
    fn retry_cover_read(&mut self, cx: &mut Cx<'_, Pending>, wait: f64) {
        if let Some((_, amend)) = self.trading.amend_wait {
            self.trading.amend_retry = Some((cx.set_timer(wait), String::new(), amend));
        }
    }
    pub(super) fn read_cover_again(&mut self, cx: &mut Cx<'_, Pending>) {
        if let Some(read) = self.cover().and_then(|cover| cover.reading.clone()) {
            // The stream may have told the end meanwhile.
            if read == CoverRead::Final && self.settle_streamed_end(cx) {
                return;
            }
            self.read_cover(cx, read);
        }
    }
    pub(crate) fn cover_read_failed(&mut self, cx: &mut Cx<'_, Pending>, error: &str) {
        // A read refused inside another's callback can be asked again once that returns.
        let wait = if std::mem::take(&mut self.trading.amend_issuing) {
            1.0
        } else if error.contains("HTTP 429") {
            AMEND_RETRY_MS
        } else {
            FINAL_RETRY_MS
        };
        self.retry_cover_read(cx, wait);
    }
    /// The bound passed with no answer. Before the cancel, nothing unread is cancelled; after it,
    /// the trader is told what could not be checked.
    pub(super) fn cover_unread(&mut self, cx: &mut Cx<'_, Pending>) {
        self.end_cover_read(cx);
        let Some(cover) = self.cover() else {
            return;
        };
        if cover.stage == Stage::Judging {
            cover.dexes.clear();
            for filled in std::mem::take(&mut cover.judged) {
                cover.hold(&filled.entry, unread(&filled.entry));
            }
            for order in std::mem::take(&mut cover.entries) {
                cover.hold(&order, unread(&order));
            }
            self.read_judgement(cx);
            return;
        }
        let whole = cover.reading_whole();
        if let Some(filled) = cover.now.take() {
            let text = if whole {
                both_stops(&filled)
            } else {
                format!(
                    "Your {} {}. {}, but Hyperliquid did not confirm whether more filled. Check your position and its stop.",
                    filled.named(),
                    filled.how_it_ended(),
                    so_far(&filled)
                )
            };
            cover.stage = Stage::Next;
            warn(cx, text);
            if !whole && filled.gone {
                let symbol = &filled.entry.symbol;
                self.entry_ended_first(closed_unconfirmed(symbol, cancel_check::SAID, false));
            }
        }
        self.release_trade_builder(cx);
    }
    /// For an entry that was `gone` when its cancel arrived: never reported cancelled.
    fn entry_ended_first(&mut self, error: VenueError) {
        let Some(job) = self.trading.active.as_mut() else {
            return;
        };
        let Some(cover) = job.cover.as_mut() else {
            return;
        };
        let told = Box::new(error.clone());
        let result = if error.outcome == Some(Outcome::Unknown) {
            ElementResult::Unknown { error: told }
        } else {
            ElementResult::NotSent { error: Some(told) }
        };
        job.journal.revise_last(0, result);
        cover.ended_first(error);
    }

    pub(crate) fn cover_role_read(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.user().is_some() {
            self.read_judgement(cx);
        } else {
            self.cover_unread(cx);
        }
    }
    /// Which entries have filled in part, from the venue's own list.
    pub(crate) fn cover_orders_read(&mut self, cx: &mut Cx<'_, Pending>, dex: &str, raw: &str) {
        let Ok(rows) = serde_json::from_str::<Vec<OrderRow<'_>>>(raw) else {
            self.cover_read_failed(cx, "the open orders read was unreadable");
            return;
        };
        if self
            .cover()
            .is_some_and(|cover| cover.stage == Stage::Closing)
        {
            self.drop_separate_stop(cx, &rows);
            return;
        }
        #[derive(Deserialize)]
        struct Child {
            oid: u64,
        }
        let dormant: HashSet<u64> = rows
            .iter()
            .flat_map(|row| row.children.iter().flatten())
            .filter_map(|child| serde_json::from_str::<Child>(child.get()).ok())
            .map(|child| child.oid)
            .collect();
        let entries = self
            .cover()
            .map(|cover| std::mem::take(&mut cover.entries))
            .unwrap_or_default();
        let (mut later, mut plain, mut judged) = (Vec::new(), Vec::new(), Vec::new());
        for entry in entries {
            if self.dex_of(cx, &entry.symbol) != dex {
                later.push(entry);
                continue;
            }
            let Some(row) = rows.iter().find(|row| row.oid.to_string() == entry.id) else {
                plain.push(entry);
                continue;
            };
            let filled = row.orig_sz - row.sz;
            let legs: Vec<_> = row
                .children
                .iter()
                .flatten()
                .filter_map(|child| serde_json::from_str::<OrderRow<'_>>(child.get()).ok())
                .collect();
            let stop = legs
                .iter()
                .find(|leg| is_stop(leg) && leg.trigger_px.is_some_and(|px| px > 0.));
            let named = |oid: u64| {
                self.trading
                    .active
                    .as_ref()
                    .and_then(|job| job.cover.as_ref())
                    .is_some_and(|cover| cover.named.contains(&oid.to_string()))
            };
            let Some(stop) = stop.filter(|stop| filled > row.orig_sz * 1e-9 && !named(stop.oid))
            else {
                plain.push(entry);
                continue;
            };
            let price = stop.trigger_px.unwrap_or(0.);
            let guards = rows.iter().filter(|other| {
                other.coin == row.coin
                    && other.side != row.side
                    && other.reduce_only == Some(true)
                    && is_stop(other)
                    && !dormant.contains(&other.oid)
            });
            let mut standing = 0.;
            for guard in guards {
                let near = guard.trigger_px.is_some_and(|px| match entry.side {
                    OrderSide::Buy => px >= price,
                    OrderSide::Sell => px <= price,
                });
                let whole = guard.is_position_tpsl == Some(true) || guard.orig_sz == 0.;
                // Auto stop loss keeps its whole stop itself, wherever it stands.
                if whole
                    && (near || (tagged(stop.cloid.as_deref()) && tagged(guard.cloid.as_deref())))
                {
                    standing = f64::INFINITY;
                } else if near {
                    standing += guard.sz;
                }
            }
            if standing.is_infinite() {
                plain.push(entry);
                continue;
            }
            judged.push(Filled {
                stop_id: stop.oid.to_string(),
                stop: price,
                tag: stop.cloid.as_deref().map(str::to_owned),
                take_profit: legs
                    .iter()
                    .any(|leg| leg.order_type.starts_with("Take Profit")),
                entry,
                filled,
                standing,
                size: 0.,
                placed: None,
                ended: None,
                gone: false,
            });
        }
        if let Some(cover) = self.cover() {
            cover.entries = later;
            cover.plain.append(&mut plain);
            if judged.is_empty() {
                cover.dexes.pop_front();
            }
            cover.judged = judged;
        }
        self.read_judgement(cx);
    }
    /// How much of each filled part is still held, so no stop is larger than what it protects.
    pub(crate) fn cover_state_read(&mut self, cx: &mut Cx<'_, Pending>, raw: &str) {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct State {
            asset_positions: Vec<Asset>,
        }
        #[derive(Deserialize)]
        struct Asset {
            position: Held,
        }
        #[derive(Deserialize)]
        struct Held {
            coin: String,
            #[serde(deserialize_with = "crate::wire::number")]
            szi: f64,
        }
        let Ok(state) = serde_json::from_str::<State>(raw) else {
            self.cover_read_failed(cx, "the position read was unreadable");
            return;
        };
        let judged = self
            .cover()
            .map(|cover| std::mem::take(&mut cover.judged))
            .unwrap_or_default();
        let (mut plain, mut part) = (Vec::new(), VecDeque::new());
        for mut filled in judged {
            let coin = self.coin(cx, &filled.entry.symbol).unwrap_or_default();
            let read = state
                .asset_positions
                .iter()
                .filter(|asset| asset.position.coin == coin)
                .map(|asset| match filled.entry.side {
                    OrderSide::Buy => asset.position.szi,
                    OrderSide::Sell => -asset.position.szi,
                })
                .fold(0., f64::max);
            // Either view may trail the fill: a position one of them shows is one to protect.
            let held = read.max(stored_position(cx.store, &filled.entry));
            let step = cx
                .store
                .market(&filled.entry.symbol)
                .map_or(0., |market| market.precision.amount);
            filled.size =
                partial_fill::lot_floor(filled.filled.min(held - filled.standing).max(0.), step);
            if filled.size > 0. {
                part.push_back(filled);
            } else {
                plain.push(filled.entry);
            }
        }
        if let Some(cover) = self.cover() {
            cover.dexes.pop_front();
            cover.plain.append(&mut plain);
            cover.filled.append(&mut part);
        }
        self.read_judgement(cx);
    }

    /// The separate stop was accepted, which proves nothing rests (TEAL-1087): step aside until a
    /// list shows it, so other trades go on meanwhile.
    fn await_cover(&mut self, cx: &mut Cx<'_, Pending>) {
        if let Err(error) = self.park_trade_builder(cx) {
            self.finish_trade(cx, Err(error));
            return;
        }
        let mut job = self.trading.active.take().unwrap();
        job.cover.as_mut().unwrap().wait = Some(Wait {
            timer: cx.set_timer(LOOK_MS),
            until: cx.now + SHOWN_WAIT_MS,
            looks: 0,
        });
        self.trading.queue.push_front(job);
        self.schedule_orders(cx);
        self.pump_trades(cx);
    }
    pub(super) fn look_for_cover(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) {
        let Some(index) = self.trading.queue.iter().position(|job| {
            job.cover
                .as_ref()
                .and_then(|cover| cover.wait.as_ref())
                .is_some_and(|wait| wait.timer == timer)
        }) else {
            return;
        };
        let mut job = self.trading.queue.remove(index).unwrap();
        let cover = job.cover.as_mut().unwrap();
        let mut wait = cover.wait.take().unwrap();
        wait.looks += 1;
        let filled = cover.now.as_ref().unwrap();
        if listed(cx.store, filled).is_some() {
            let entry = cx
                .store
                .order(&filled.entry.id)
                .unwrap_or(&filled.entry)
                .clone();
            cover.stage = Stage::Clearing;
            job.steps.push_back(Step::Cancel(vec![entry]));
            self.trading.queue.push_front(job);
            self.pump_trades(cx);
            return;
        }
        if cx.now < wait.until {
            wait.timer = cx.set_timer(LOOK_MS);
            if wait.looks.is_multiple_of(READ_EVERY) {
                self.schedule_orders(cx);
            }
            cover.wait = Some(wait);
            self.trading.queue.insert(index, job);
            return;
        }
        let error = unconfirmed(cover).partial_ids(&job.ids);
        self.finish_trade_owner(cx, &job, Err(error), UnknownReporter::Venue);
        self.pump_trades(cx);
    }

    /// The entry's cancel was accepted: hold the job until Hyperliquid says how much had filled.
    pub(super) fn cover_cancelled(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        context: &safe_cex_engine::request_context::Context,
    ) -> bool {
        let Some(cover) = self.cover().filter(|cover| cover.stage == Stage::Clearing) else {
            return false;
        };
        cover.stage = Stage::Closing;
        if let Err(error) = self.settle_trade_write(cx, context) {
            self.finish_trade(cx, Err(error));
            return true;
        }
        if !self.settle_streamed_end(cx) {
            self.read_cover(cx, CoverRead::Final);
        }
        true
    }
    /// The private stream ended an entry: that row is final.
    pub(crate) fn cover_entry_ended(&mut self, id: &str, filled: f64) {
        for job in self
            .trading
            .active
            .iter_mut()
            .chain(self.trading.queue.iter_mut())
        {
            if let Some(now) = job.cover.as_mut().and_then(|cover| cover.now.as_mut())
                && now.entry.id == id
            {
                now.ended = Some(filled);
            }
        }
    }
    /// Whether a running cancel is protecting this entry's filled part itself.
    pub(crate) fn covers(&self, id: &str) -> bool {
        self.trading
            .active
            .iter()
            .chain(&self.trading.queue)
            .filter_map(|job| job.cover.as_ref())
            .any(|cover| cover.now.as_ref().is_some_and(|now| now.entry.id == id))
    }
    fn settle_streamed_end(&mut self, cx: &mut Cx<'_, Pending>) -> bool {
        let now = self.cover().and_then(|cover| cover.now.as_mut());
        let Some(filled) = now.and_then(|now| now.ended.take()) else {
            return false;
        };
        self.cover_closed(cx, filled);
        true
    }
    /// The ended entry's own status: `(status, original size, unfilled size)`.
    pub(crate) fn cover_final_read(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        read: Result<(&str, f64, f64), &str>,
    ) {
        match read {
            // An order still called open keeps its placement size, so only an ended one counts.
            Ok((status, orig, open))
                if crate::account::terminal(status)
                    && orig.is_finite()
                    && (0. ..=orig).contains(&open) =>
            {
                self.cover_closed(cx, orig - open);
            }
            Ok(_) => self.retry_cover_read(cx, FINAL_RETRY_MS),
            Err(error) => self.cover_read_failed(cx, error),
        }
    }
    fn cover_closed(&mut self, cx: &mut Cx<'_, Pending>, total: f64) {
        let entry = self.cover().and_then(|cover| cover.now.as_ref());
        let Some((entry, gone)) = entry.map(|filled| (filled.entry.clone(), filled.gone)) else {
            return;
        };
        // Filled whole: its own stop works now, so the separate one goes once that shows.
        if total >= entry.amount * (1. - 1e-9) {
            let dex = self.dex_of(cx, &entry.symbol).to_owned();
            let sizes = Some((total, entry.amount));
            if gone {
                self.entry_ended_first(already_filled(&entry.symbol, sizes));
            }
            if self.cover().is_some_and(|cover| cover.is_bare()) {
                self.end_cover_read(cx);
                self.release_trade_builder(cx);
            } else {
                self.read_cover(cx, CoverRead::Orders(dex));
            }
            return;
        }
        self.end_cover_read(cx);
        let job = self.trading.active.as_mut().unwrap();
        let cover = job.cover.as_mut().unwrap();
        let filled = cover.now.as_mut().unwrap();
        let step = cx
            .store
            .market(&filled.entry.symbol)
            .map_or(0., |market| market.precision.amount);
        let mut missed = partial_fill::lot_floor((total - filled.filled).max(0.), step);
        cover.stage = Stage::Next;
        let bare = filled.placed.is_none();
        // With nothing more filled, what made the part too small still stands.
        let same = missed <= 0.;
        if bare {
            // Nothing covers the first part either, so one stop is for both.
            missed = partial_fill::lot_floor(filled.size + missed, step);
            filled.filled = partial_fill::lot_floor(total, step);
            filled.size = missed;
        }
        let mut covers = "the filled part".to_owned();
        if bare && (same || too_small(cx.store, filled, missed)) {
            let what = if filled.is_partly_covered() {
                format!("{missed} of it")
            } else {
                "That".into()
            };
            let none = format!("{what} is too small for a stop on Hyperliquid, so it has no stop.");
            warn(cx, cancelled_text(filled, &none));
        } else if missed > 0. && too_small(cx.store, filled, missed) {
            covers = format!("{} of it", filled.size);
            warn(
                cx,
                format!(
                    "Your {} filled {missed} more while it was being cancelled. That is too small for a stop on Hyperliquid, so it has no stop.",
                    filled.named()
                ),
            );
        } else if missed > 0. {
            match mint_cloid(cx) {
                Ok(minted) => {
                    let cloid = keep_namespace(filled.tag.as_deref(), minted);
                    job.steps
                        .push_back(Step::Place(separate_stop(filled, missed, cloid)));
                    filled.size = missed;
                    cover.stage = Stage::Topping;
                }
                Err(_) => warn(cx, late_fill_bare(filled, missed, NOT_SENT)),
            }
        }
        // Told already, or once its stop is answered.
        if bare {
            self.release_trade_builder(cx);
            return;
        }
        let mut text = format!(
            "Your {} {} after {total} filled. A separate stop at {} covers {covers}.",
            filled.named(),
            filled.how_it_ended(),
            filled.stop
        );
        if filled.take_profit {
            text.push_str(TAKE_PROFIT_GONE);
        }
        cx.notice(Level::Info, code::ORDER_PARTIALLY_FILLED, text);
        self.release_trade_builder(cx);
    }
    /// The entry filled whole. Its own stop still listed is the one that stays.
    fn drop_separate_stop(&mut self, cx: &mut Cx<'_, Pending>, rows: &[OrderRow<'_>]) {
        self.end_cover_read(cx);
        let job = self.trading.active.as_mut().unwrap();
        let cover = job.cover.as_mut().unwrap();
        let filled = cover.now.as_ref().unwrap();
        let has = |id: &str| rows.iter().any(|row| row.oid.to_string() == id);
        let own = !has(&filled.entry.id) && has(&filled.stop_id);
        match listed(cx.store, filled).filter(|_| own).cloned() {
            Some(separate) => {
                job.steps.push_back(Step::Cancel(vec![separate]));
                cover.stage = Stage::Dropping;
            }
            None => {
                let text = both_stops(filled);
                cover.stage = Stage::Next;
                warn(cx, text);
            }
        }
        self.release_trade_builder(cx);
    }

    /// A failed write inside a cancel. `None` when the job goes on by itself.
    pub(super) fn cover_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        mut error: VenueError,
    ) -> Option<VenueError> {
        let Some(job) = self.trading.active.as_mut() else {
            return Some(error);
        };
        let Some(cover) = job.cover.as_mut() else {
            return Some(error);
        };
        // Already told in full.
        if cover.told_all || (error.presents && error.message.ends_with(CANCEL_HELD)) {
            return Some(error);
        }
        let words = error.message.clone();
        cover.ended_by.clone_from(&words);
        let definite = error.kind != Some(ErrorKind::RateLimited)
            && match error.outcome {
                Some(Outcome::NotSent) => error.kind != Some(ErrorKind::Timeout),
                Some(Outcome::Rejected) => {
                    custody::known_protective_refusal(&words)
                        || words == safe_cex_engine::error::REDUCE_ONLY_REFUSED
                }
                _ => false,
            };
        match cover.stage {
            // The orders that needed no stop failed: the rest are still judged and told.
            Stage::Judging | Stage::Next | Stage::Clearing | Stage::Closing => {
                if let Some(filled) = cover.now.take() {
                    let covered = format!("{}.", so_far(&filled));
                    error.message = format!(
                        "{CANCEL_UNCONFIRMED}{} wasn’t confirmed, so it may still be open. {covered} {words}",
                        filled.named(),
                    );
                    cover.unproven = Some(covered);
                    error.outcome = Some(Outcome::Unknown);
                    error.presents = true;
                }
                cover.leave_rest();
                if cover.has_told() {
                    // Kept text replaces the engine's own, so it says the unconfirmed part itself.
                    if !error.presents {
                        let unconfirmed = job
                            .journal
                            .row_outcomes()
                            .iter()
                            .any(|row| matches!(row.result, ElementResult::Unknown { .. }));
                        error.message = if unconfirmed || error.outcome == Some(Outcome::Unknown) {
                            ENGINE_UNKNOWN_TEXT.into()
                        } else {
                            format!("{}.", words.trim_end_matches('.'))
                        };
                    }
                    error.message = format!("{} {}", error.message, cover.told());
                    error.presents = true;
                }
                Some(error)
            }
            Stage::Placing if definite => {
                let filled = cover.now.take()?;
                if custody::table_message(&words) == TOO_SMALL {
                    job.steps.push_back(cover.clear_bare(cx.store, filled));
                } else {
                    let reason = if error.outcome == Some(Outcome::NotSent) {
                        format!("a separate stop for that part could not be sent ({words})")
                    } else {
                        format!("Hyperliquid refused a separate stop for that part ({words})")
                    };
                    cover.keep(&filled, &reason);
                    cover.stage = Stage::Next;
                }
                self.pump_trades(cx);
                None
            }
            // Its time ran out before it was sent, so no stop rests.
            Stage::Placing if error.outcome == Some(Outcome::NotSent) => {
                if let Some(filled) = cover.now.take() {
                    let reason =
                        format!("a separate stop for that part could not be sent ({words})");
                    cover.keep(&filled, &reason);
                }
                cover.leave_rest();
                let mut told = cover.kept_error();
                told.kind = error.kind;
                Some(told)
            }
            Stage::Placing => {
                let mut told = unconfirmed(cover);
                told.kind = error.kind;
                Some(told)
            }
            Stage::Topping => {
                if let Some(filled) = cover.now.take() {
                    let why = match error.outcome {
                        Some(Outcome::NotSent) => NOT_SENT,
                        _ if definite => "was refused by Hyperliquid",
                        _ => "was not confirmed",
                    };
                    let late = late_fill_bare(&filled, filled.size, why);
                    if definite {
                        warn(cx, late);
                        cover.stage = Stage::Next;
                        self.pump_trades(cx);
                        return None;
                    }
                    cover.unproven = Some(late.clone());
                    error.message = late;
                    error.presents = true;
                }
                cover.leave_rest();
                if cover.has_told() {
                    error.message = format!("{} {}", error.message, cover.told());
                }
                Some(error)
            }
            Stage::Dropping => {
                if let Some(filled) = cover.now.take() {
                    warn(cx, both_stops(&filled));
                    if definite {
                        cover.stage = Stage::Next;
                        self.pump_trades(cx);
                        return None;
                    }
                    cover.unproven = Some(both_stops(&filled));
                }
                cover.leave_rest();
                if cover.has_told() {
                    error.message = format!("{} {}", error.message, cover.told());
                    error.presents = true;
                }
                Some(error)
            }
        }
    }
}

impl Cover {
    /// Cancels an entry whose filled part is too small for a stop. Its end is still read: with
    /// what fills meanwhile, that part can be large enough for one.
    fn clear_bare(&mut self, store: &safe_cex_engine::Store, mut filled: Filled) -> Step {
        filled.placed = None;
        self.begun.insert(filled.entry.id.clone());
        let entry = store.order(&filled.entry.id).unwrap_or(&filled.entry);
        let entry = entry.clone();
        self.now = Some(filled);
        self.stage = Stage::Clearing;
        Step::Cancel(vec![entry])
    }
    fn is_bare(&self) -> bool {
        self.now.as_ref().is_some_and(|now| now.placed.is_none())
    }
    fn reading_whole(&self) -> bool {
        self.stage == Stage::Closing && matches!(self.reading, Some(CoverRead::Orders(_)))
    }
}

/// The separate stop as the store lists it.
fn listed<'a>(store: &'a safe_cex_engine::Store, filled: &Filled) -> Option<&'a Order> {
    let placed = filled.placed.as_ref()?;
    store.orders().iter().find(|order| {
        names(
            std::slice::from_ref(placed),
            &order.id,
            order.client_order_id.as_deref(),
        ) && order.id != *placed
            && order.symbol == filled.entry.symbol
            && order.side == filled.side()
            && order.kind == OrderType::StopLoss
            && order.status == OrderStatus::Open
    })
}

/// Nobody can say whether the separate stop rests, so it counts as missing and is not sent again.
fn unconfirmed(cover: &mut Cover) -> VenueError {
    if let Some(filled) = cover.now.take() {
        cover.unproven = Some(cover.lost_stop(&filled));
        cover.keep(&filled, &unconfirmed_reason(&filled));
    }
    cover.leave_rest();
    let mut error = cover.kept_error();
    error.outcome = Some(Outcome::Unknown);
    error
}
fn both_stops(filled: &Filled) -> String {
    format!(
        "Your {} filled completely before it could be cancelled, so its own stop is working. The separate stop at {} may still be open too. Check your open orders.",
        filled.named(),
        filled.stop
    )
}
const TAKE_PROFIT_GONE: &str =
    " Its take profit was cancelled with the order, so add one if you still want it.";
fn cancelled_text(filled: &Filled, stop: &str) -> String {
    format!(
        "Your {} {} after {} filled. {stop}{}",
        filled.named(),
        filled.how_it_ended(),
        filled.filled,
        if filled.take_profit {
            TAKE_PROFIT_GONE
        } else {
            ""
        }
    )
}
/// What the one stop for a part that was too small at first covers.
fn covered(filled: &Filled) -> String {
    if filled.is_partly_covered() {
        format!(
            "A separate stop at {} covers {} of it.",
            filled.stop, filled.size
        )
    } else {
        format!("A separate stop at {} covers the filled part.", filled.stop)
    }
}
/// What stands behind the part that had filled when the entry's cancel was sent.
fn so_far(filled: &Filled) -> String {
    if filled.placed.is_some() {
        return format!(
            "A separate stop at {} covers the {} that had filled",
            filled.stop, filled.filled
        );
    }
    let part = if filled.is_partly_covered() {
        format!("{} of what had filled", filled.size)
    } else {
        format!("The {} that had filled", filled.size)
    };
    format!("{part} is too small for a stop on Hyperliquid, so it has no stop")
}
const NOT_SENT: &str = "could not be sent";
fn late_fill_bare(filled: &Filled, size: f64, why: &str) -> String {
    if filled.placed.is_none() {
        let none = format!("A stop for {size} of it {why}. Check your position and its stop.");
        return cancelled_text(filled, &none);
    }
    format!(
        "Your {} filled {size} more while it was being cancelled, and a stop for that part {why}. Check your position and its stop.",
        filled.named()
    )
}
/// Hyperliquid accepts a sized stop worth under $10 and refuses it only when it fires (TEAL-1298).
fn too_small(store: &safe_cex_engine::Store, filled: &Filled, size: f64) -> bool {
    store.market(&filled.entry.symbol).is_some_and(|market| {
        small_stop::worth_too_little(size, filled.stop, market.precision.amount).is_some()
    })
}
fn warn(cx: &mut Cx<'_, Pending>, text: String) {
    cx.notice(Level::Warn, code::ORDER_PARTIALLY_FILLED, text);
}

/// A sized, reduce-only stop at the attached stop's own price.
fn separate_stop(filled: &Filled, amount: f64, cloid: String) -> PlaceOrderOpts {
    PlaceOrderOpts {
        symbol: filled.entry.symbol.clone(),
        kind: OrderType::StopLoss,
        side: filled.side(),
        price: Some(filled.stop),
        amount,
        reduce_only: Some(true),
        client_order_id: Some(cloid),
        time_in_force: None,
        trigger_price: None,
        stop_loss: None,
        take_profit: None,
        trigger_type: None,
        tp_trigger_type: None,
        sl_trigger_type: None,
        close: None,
        stp_mode: None,
        max_slippage_pct: None,
        bybit_bbo: None,
        bybit_slippage_tolerance_ticks: None,
        implied_volatility: None,
        // It never grows with the position.
        attached_stop_scope: Some(AttachedStopScope::Order),
        replaces_order_id: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// No cancel of it was even begun, and its separate stop may rest: without a reason of its
    /// own the engine would try the entry again and could place a second stop.
    #[test]
    fn an_entry_with_a_separate_stop_never_asks_for_another_try() {
        let targets = ["9", "20"].map(|id| (id.to_owned(), None));
        let (named, dexes) = (HashSet::new(), VecDeque::new());
        let mut cover = Cover::new(Vec::new(), named, targets.into(), dexes);
        cover.begun.insert("9".into());
        cover.ended_by = "why".into();
        let rows = cover.outcomes(&write_plan::Journal::default());
        let reasons: Vec<_> = (rows.iter())
            .map(|row| match &row.result {
                ElementResult::NotSent { error } => error.as_ref().map(|own| &*own.message),
                _ => panic!("nothing was sent"),
            })
            .collect();
        assert_eq!(reasons, [Some("why"), None]);
    }
}
