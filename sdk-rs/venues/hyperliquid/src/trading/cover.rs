//! An entry's attached stop works only once the entry has filled whole, and Hyperliquid cancels it
//! with a part-filled entry (live, TEAL-1267). The engine's `cover` decides; these are the reads,
//! writes and waits it needs here.
use super::*;
use crate::wire::OrderRow;
use safe_cex_engine::cover::{
    self as engine_cover, Attached, Closed, Failed, Guard, Looked, Next, Past, Proof, Purpose,
    Rules, Stops,
};
use safe_cex_engine::error::CANCEL_HELD;
use safe_cex_engine::order_minimum::HYPERLIQUID_PARTIAL_STOP;
use safe_cex_engine::stop_move::SHOWN_WAIT_MS;
use safe_cex_engine::write_plan::{ElementOutcome, ElementResult};

pub(super) use safe_cex_engine::cover::{CANCEL_UNCONFIRMED, Stage};

const LOOK_MS: f64 = 250.0;
/// Looks between two order reads.
const READ_EVERY: u32 = 10;
/// The most orders `historicalOrders` returns, the most recent first.
const PAST_ORDERS: usize = 2_000;
/// A cancelled order can still read `open` for seconds (live 2026-12-27).
const FINAL_RETRY_MS: f64 = 200.0;
/// How often a price is asked for before it counts as missing.
const PRICE_READS: u8 = 3;
/// Auto stop loss's own client ID namespace.
const AUTO_STOP_TAG: &str = "0x74736173";
/// Hyperliquid lists a stop under $10 and rejects it when it fires (`minTradeNtlRejected`, live
/// 2026-12-27) unless it closes the whole position. It is worth what the market pays then, so it needs
/// more at its trigger (TEAL-1424).
const RULES: Rules = Rules {
    venue: "Hyperliquid",
    least: |entry| HYPERLIQUID_PARTIAL_STOP.at_trigger(matches!(entry, OrderSide::Buy)),
    last_resort: MIN_ORDER_VALUE,
    keep: 10,
};
/// A separate stop for a filled part, by its client ID. Whoever keeps the account's stops replaces it.
pub(super) fn is_separate_id(client_order_id: Option<&str>) -> bool {
    client_order_id
        .and_then(|id| id.get(RULES.keep..))
        .is_some_and(|rest| rest.starts_with("f9"))
}
const TOO_SMALL: &str = "Order must have minimum value of $10.";

/// What a cancel reads before and after it is sent.
#[derive(Clone, Debug, PartialEq)]
pub enum CoverRead {
    /// A frame-fed page never read which account its key trades for.
    Role,
    /// One market group's open orders.
    Orders(String),
    /// The same group's positions, read after its orders.
    State(String),
    /// Every recent order, for separate stops that have ended.
    History,
    /// A symbol's mark price, before a stop is placed again after one that fired.
    Price(String),
    /// The ended entry's own final status.
    Final,
}

struct Wait {
    timer: TimerId,
    until: f64,
    looks: u32,
}

pub(super) struct Cover {
    plan: engine_cover::Cover,
    dexes: VecDeque<String>,
    /// An entry no list shows any more while its separate stops still rest, and what rests.
    gone: Option<(Order, Vec<Guard>)>,
    /// The entry's end as its own stream row told it: its ID and what filled.
    ended: Option<(String, f64)>,
    /// The entry's cancel found nothing under its order ID, which an edit may have changed.
    unsure: bool,
    /// That entry, to look for among the open orders once its filled part has its stop.
    look_for: Option<Order>,
    /// The entry the open orders are being read for.
    looking: Option<Order>,
    /// Entries that were listed with fills under another order ID, which no one has judged.
    edited: Vec<String>,
    wait: Option<Wait>,
    reading: Option<CoverRead>,
    /// When that read was asked for.
    asked: f64,
    /// Price reads that failed.
    price_failures: u8,
}

/// An end that comes before the entry was looked for says that it may still be open.
fn unlooked(job: &mut Job, mut error: VenueError) -> VenueError {
    let entry = job.cover.as_mut().and_then(|cover| cover.look_for.take());
    let Some(entry) = entry else {
        return error;
    };
    let open = cancel_check::maybe_open(&entry.symbol, false);
    error.message = format!("{} {}", error.message, open.message);
    error.outcome = Some(Outcome::Unknown);
    error.presents = true;
    let own = Box::new(open);
    (job.journal).revise_cancel(&entry.id, ElementResult::Unknown { error: own });
    error
}
fn is_stop(row: &OrderRow<'_>) -> bool {
    row.order_type.starts_with("Stop")
}
fn tagged(cloid: Option<&str>) -> bool {
    cloid.is_some_and(|cloid| cloid.starts_with(AUTO_STOP_TAG))
}
impl Cover {
    pub(super) fn waiting(&self) -> bool {
        self.wait.is_some()
    }
    pub(super) fn end_wait(&mut self) -> Option<TimerId> {
        self.wait.take().map(|wait| wait.timer)
    }
    pub(super) fn placing(&self) -> bool {
        self.plan.placing()
    }
    pub(super) fn is_reading(&self) -> bool {
        self.reading.is_some()
    }
    pub(super) fn names(&self, id: &str) -> bool {
        self.plan.names(id)
    }
    /// The markets it may still write to.
    pub(super) fn symbols(&self) -> impl Iterator<Item = &str> {
        self.plan.symbols()
    }
    pub(super) fn note_cancelled(&mut self, order: &Order) {
        self.plan.note_cancelled(order);
    }
    pub(super) fn note_gone(&mut self) {
        self.unsure = true;
        self.plan.note_gone();
    }
    pub(super) fn ended_first(&mut self, error: VenueError) {
        self.plan.ended_first(error);
    }
    pub(super) fn ends_entry(&self) -> bool {
        self.plan.ends_entry()
    }
    /// Whether these orders go by order ID, so that only what was read is cancelled.
    pub(super) fn cancels_as_read(&self, orders: &[Order]) -> bool {
        self.ends_entry() || orders.iter().any(|order| self.edited.contains(&order.id))
    }
    pub(super) fn finishing(&self) -> bool {
        self.plan.finishing()
    }
    /// One result for each order the command names, in its order, then what is unproven besides.
    pub(super) fn outcomes(&self, journal: &write_plan::Journal) -> Vec<ElementOutcome> {
        // Only a cancel names orders; a resting entry's stop is the journal's own.
        if !self.plan.cancels() {
            return journal.outcomes();
        }
        let stop_unproven = journal.sending_stop(|id| self.names(id));
        self.plan.outcomes(&journal.cancelled(), stop_unproven)
    }
    fn reading_whole(&self) -> bool {
        self.plan.stage == Stage::Closing && matches!(self.reading, Some(CoverRead::Orders(_)))
    }
    /// Whether `older` is still placing a stop this one has to count.
    pub(super) fn follows(&self, older: &Self) -> bool {
        let now = older.plan.now.as_ref();
        now.is_some_and(|now| self.plan.entries.iter().any(|e| e.id == now.entry.id))
    }
    /// It answers the stops it placed; a cancel answers none.
    pub(super) fn keeps(&self) -> bool {
        self.plan.keeps()
    }
    fn covers(&self, id: &str) -> bool {
        self.plan.now.as_ref().is_some_and(|now| now.entry.id == id)
    }
}
fn tell(cx: &mut Cx<'_, Pending>, plan: &mut engine_cover::Cover) {
    for (level, text) in plan.take_said() {
        cx.notice(level, code::ORDER_PARTIALLY_FILLED, text);
    }
}
/// The separate stop's client ID, in the attached stop's namespace.
fn mint(cx: &Cx<'_, Pending>, tag: Option<&str>) -> Result<String, String> {
    mint_cloid(cx).map(|minted| keep_namespace(tag, minted))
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
        let cover = (!entries.is_empty()).then(|| {
            Box::new(Cover {
                plan: engine_cover::Cover::new(RULES, Purpose::Cancel, entries, targets),
                dexes,
                gone: None,
                ended: None,
                unsure: false,
                look_for: None,
                looking: None,
                edited: Vec::new(),
                wait: None,
                reading: None,
                asked: 0.,
                price_failures: 0,
            })
        });
        (steps, cover)
    }
    /// What gives a resting entry's filled part its stop. An entry no longer stored counts while
    /// separate stops for it still rest. `None` when neither can be.
    pub(super) fn keep_cover(&self, cx: &Cx<'_, Pending>, id: &str) -> Option<Box<Cover>> {
        let store = &*cx.store;
        let entry = match store.order(id).or_else(|| store.lost_order(id)) {
            Some(order) => (order.kind == OrderType::Limit
                && !order.reduce_only
                && !self.spot_market(cx, &order.symbol)
                && !self.sent_bare(order))
            .then(|| order.clone()),
            None => store
                .orders()
                .iter()
                .find(|stop| RULES.marks(stop.client_order_id.as_deref(), id))
                .map(|stop| {
                    let symbol = stop.symbol.clone();
                    let mut entry = stand_in(id.to_owned(), symbol);
                    entry.side = stop.side.opposite();
                    entry
                }),
        }?;
        Some(Box::new(Cover {
            dexes: VecDeque::from([self.dex_of(cx, &entry.symbol).to_owned()]),
            plan: engine_cover::Cover::new(RULES, Purpose::Keep, vec![entry], Vec::new()),
            gone: None,
            ended: None,
            unsure: false,
            look_for: None,
            looking: None,
            edited: Vec::new(),
            wait: None,
            reading: None,
            asked: 0.,
            price_failures: 0,
        }))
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
    fn cover_and_stops(&mut self) -> Option<(&mut Cover, &mut Stops)> {
        let trading = &mut self.trading;
        let cover = trading.active.as_mut()?.cover.as_deref_mut()?;
        Some((cover, &mut trading.separate_stops))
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
        match cover.plan.stage {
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
            _ => {
                if let Some(entry) = cover.look_for.take() {
                    self.look_for_entry(cx, entry);
                    return true;
                }
                let gone = job.gone.as_mut();
                if let Some(error) = gone.and_then(cancel_check::GoneCheck::take_error) {
                    cover.plan.ended_first(error);
                }
                let symbol = cover.plan.symbols().next().map(str::to_owned);
                let stops = &mut self.trading.separate_stops;
                let next = cover
                    .plan
                    .next(cx.store, stops, cx.now, |tag| mint(cx, tag));
                tell(cx, &mut cover.plan);
                match next {
                    // Only a venue that re-places an edited entry moves its stops first.
                    Next::Done | Next::Move(..) => false,
                    Next::Drop(ids) => {
                        let order = |id: String| {
                            let listed = cx.store.order(&id).cloned();
                            listed
                                .unwrap_or_else(|| stand_in(id, symbol.clone().unwrap_or_default()))
                        };
                        let orders = ids.into_iter().map(order).collect();
                        job.steps.push_back(Step::Cancel(orders));
                        false
                    }
                    Next::Clear(entry) => {
                        job.steps.push_back(Step::Cancel(vec![*entry]));
                        false
                    }
                    Next::Place(stop) => {
                        job.steps.push_back(Step::Place(*stop));
                        false
                    }
                    Next::Held(error) => {
                        self.finish_trade(cx, Err(error));
                        true
                    }
                }
            }
        }
    }

    fn read_judgement(&mut self, cx: &mut Cx<'_, Pending>) {
        let next = if self.user().is_none() {
            Some(CoverRead::Role)
        } else {
            self.cover_and_stops().and_then(|(cover, stops)| {
                if cover.gone.is_some() {
                    return Some(CoverRead::Final);
                }
                cover.dexes.front().cloned().map(|dex| {
                    if cover.plan.judged.is_empty() {
                        CoverRead::Orders(dex)
                    } else if cover.plan.wants_history(stops, cx.now) {
                        CoverRead::History
                    } else if let Some(symbol) = cover.plan.wants_price(stops, cx.store, cx.now) {
                        CoverRead::Price(symbol)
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
                    let plain = cover.plan.end_judging();
                    tell(cx, &mut cover.plan);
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
        cover.asked = cx.now;
        let gone = cover.gone.as_ref().map(|(entry, _)| entry);
        let entry = cover.plan.now.as_ref().map(|part| &part.entry).or(gone);
        let entry = entry.map(|entry| entry.id.clone());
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
        // Looked for once.
        if !self.trading.amend_issuing && self.cover_look_unread(cx) {
            return;
        }
        if !self.trading.amend_issuing
            && let Some(cover) = self.cover()
            && matches!(cover.reading, Some(CoverRead::Price(_)))
        {
            cover.price_failures += 1;
            if cover.price_failures >= PRICE_READS {
                return self.cover_price_read(cx, None);
            }
        }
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
        if self.cover_look_unread(cx) {
            return;
        }
        self.end_cover_read(cx);
        let Some(cover) = self.cover() else {
            return;
        };
        if cover.plan.stage == Stage::Judging {
            cover.dexes.clear();
            cover.gone = None;
            cover.plan.unread();
            self.read_judgement(cx);
            return;
        }
        let whole = cover.reading_whole();
        // Nothing was read of an entry its cancel did not find.
        let unsure = std::mem::take(&mut cover.unsure);
        let entry = cover.plan.now.as_ref().map(|part| part.entry.clone());
        cover.plan.end_unread(whole, cancel_check::SAID);
        if let Some(entry) = entry.filter(|_| unsure && !whole) {
            let error = cancel_check::maybe_open(&entry.symbol, false);
            cover.plan.retell_last(error);
        }
        let Some(cover) = self.cover() else {
            return;
        };
        tell(cx, &mut cover.plan);
        self.release_trade_builder(cx);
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
        if let Some(entry) = self.cover().and_then(|cover| cover.looking.take()) {
            if self.lists_entry(cx, &entry, &rows) {
                self.tell_maybe_open(&entry, true);
            }
            self.end_cover_read(cx);
            self.release_trade_builder(cx);
            return;
        }
        if self
            .cover()
            .is_some_and(|cover| cover.plan.stage == Stage::Closing)
        {
            self.drop_separate_stop(cx, &rows);
            return;
        }
        #[derive(Deserialize)]
        struct Child {
            oid: u64,
        }
        if let Some(cover) = self.cover() {
            cover.plan.list = Looked::list(cover.asked, false);
        }
        let dormant: HashSet<u64> = rows
            .iter()
            .flat_map(|row| row.children.iter().flatten())
            .filter_map(|child| serde_json::from_str::<Child>(child.get()).ok())
            .map(|child| child.oid)
            .collect();
        let entries = self
            .cover()
            .map(|cover| std::mem::take(&mut cover.plan.entries))
            .unwrap_or_default();
        let mut later = Vec::new();
        for entry in entries {
            if self.dex_of(cx, &entry.symbol) != dex {
                later.push(entry);
                continue;
            }
            let coin = self.coin(cx, &entry.symbol).map(str::to_owned);
            let Some(cover) = self.cover() else {
                return;
            };
            let guards = |side: OrderSide| {
                let closing = match side {
                    OrderSide::Buy => "A",
                    OrderSide::Sell => "B",
                };
                let coin = coin.as_deref();
                rows.iter()
                    .filter(move |other| {
                        Some(other.coin.as_ref()) == coin
                            && other.side == closing
                            && other.reduce_only == Some(true)
                            && is_stop(other)
                    })
                    .filter(|other| !dormant.contains(&other.oid))
                    .map(|guard| Guard {
                        id: guard.oid.to_string(),
                        tag: guard.cloid.as_deref().map(str::to_owned),
                        price: guard.trigger_px,
                        size: match guard.is_position_tpsl == Some(true) || guard.orig_sz == 0. {
                            true => 0.,
                            false => guard.sz,
                        },
                        auto: tagged(guard.cloid.as_deref()),
                        from: None,
                    })
            };
            let Some(row) = rows.iter().find(|row| row.oid.to_string() == entry.id) else {
                let filled_since = |row: &&OrderRow<'_>| {
                    row.cloid.is_some()
                        && row.cloid.as_deref() == entry.client_order_id.as_deref()
                        && row.orig_sz > row.sz
                };
                if rows.iter().any(|row| filled_since(&row)) {
                    cover.edited.push(entry.id.clone());
                }
                let resting: Vec<_> = guards(entry.side).collect();
                let ours = |guard: &Guard| RULES.marks(guard.tag.as_deref(), &entry.id);
                if cover.plan.keeps() && resting.iter().any(ours) {
                    cover.gone = Some((entry, resting));
                } else {
                    cover.plan.plain(entry);
                }
                continue;
            };
            let legs: Vec<_> = row
                .children
                .iter()
                .flatten()
                .filter_map(|child| serde_json::from_str::<OrderRow<'_>>(child.get()).ok())
                .collect();
            let stop = legs.iter().find_map(|leg| {
                let price = leg.trigger_px.filter(|px| is_stop(leg) && *px > 0.)?;
                Some(Attached {
                    id: leg.oid.to_string(),
                    price,
                    tag: leg.cloid.as_deref().map(str::to_owned),
                    auto: tagged(leg.cloid.as_deref()),
                    take_profit: legs
                        .iter()
                        .any(|leg| leg.order_type.starts_with("Take Profit")),
                })
            });
            let near = guards(entry.side);
            cover
                .plan
                .judge(entry, (row.orig_sz - row.sz, row.orig_sz), stop, near);
        }
        if let Some(cover) = self.cover() {
            cover.plan.entries = later;
            if cover.plan.judged.is_empty() {
                cover.dexes.pop_front();
            }
        }
        self.read_judgement(cx);
    }
    /// The separate stops that have ended count too, so none is put back.
    pub(crate) fn cover_history_read(&mut self, cx: &mut Cx<'_, Pending>, raw: &str) {
        let Ok(rows) = serde_json::from_str::<Vec<crate::wire::OrderUpdate<'_>>>(raw) else {
            self.cover_read_failed(cx, "the order history read was unreadable");
            return;
        };
        let stops: Vec<_> = rows
            .iter()
            .filter_map(|row| {
                Some(Past {
                    tag: row.order.cloid.as_deref()?.to_owned(),
                    size: row.order.orig_sz,
                    end: stop_end(&row.status, row.order.orig_sz, row.order.sz),
                })
            })
            .collect();
        let times = rows.iter().map(|row| row.status_timestamp);
        if let Some((cover, known)) = self.cover_and_stops() {
            let looked = Looked::past(cover.asked, rows.len() >= PAST_ORDERS, times);
            cover.plan.history(&stops, looked, known, cx.now);
        }
        self.read_judgement(cx);
    }
    pub(crate) fn cover_price_read(&mut self, cx: &mut Cx<'_, Pending>, price: Option<f64>) {
        if let Some(cover) = self.cover() {
            cover.plan.price(price, cover.asked);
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
            .map(|cover| std::mem::take(&mut cover.plan.judged))
            .unwrap_or_default();
        for part in judged {
            let coin = self.coin(cx, &part.entry.symbol).unwrap_or_default();
            let read = state
                .asset_positions
                .iter()
                .filter(|asset| asset.position.coin == coin)
                .map(|asset| match part.entry.side {
                    OrderSide::Buy => asset.position.szi,
                    OrderSide::Sell => -asset.position.szi,
                })
                .fold(0., f64::max);
            let step = lot(cx, &part.entry);
            if let Some((cover, stops)) = self.cover_and_stops() {
                cover
                    .plan
                    .measure(part, read, cx.store, step, stops, cx.now);
            }
        }
        if let Some(cover) = self.cover() {
            cover.dexes.pop_front();
        }
        self.read_judgement(cx);
    }

    /// The separate stop was accepted, which proves nothing rests (TEAL-1087): step aside until a
    /// list shows it, so other trades go on meanwhile.
    fn await_cover(&mut self, cx: &mut Cx<'_, Pending>) {
        let job = self.trading.active.as_ref().unwrap();
        let keeping = job.cover.as_ref().is_some_and(|cover| cover.keeps());
        let context = job.custody.as_ref().and_then(custody::Custody::answered);
        // A cancel always has its entry to send next; a resting entry's stop may be the end.
        let parked = match context.filter(|_| keeping) {
            Some(context) => self.settle_trade_write(cx, &context, SHOWN_WAIT_MS),
            None => self.park_trade_builder(cx),
        };
        if let Err(error) = parked {
            let error = self.active_unlooked(error);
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
        let part = cover.plan.now.as_ref().unwrap();
        if part.listed(cx.store).is_some() {
            job.steps.extend(
                cover
                    .plan
                    .shown(cx.store, &mut self.trading.separate_stops)
                    .map(|entry| Step::Cancel(vec![entry])),
            );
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
        let error = cover.plan.unconfirmed().partial_ids(&job.ids);
        let error = unlooked(&mut job, error);
        self.finish_trade_owner(cx, &job, Err(error), UnknownReporter::Venue);
        self.pump_trades(cx);
    }

    /// The entry's cancel was accepted: hold the job until Hyperliquid says how much had filled.
    pub(super) fn cover_cancelled(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        context: &safe_cex_engine::request_context::Context,
    ) -> bool {
        let Some(cover) = self
            .cover()
            .filter(|cover| cover.plan.stage == Stage::Clearing)
        else {
            return false;
        };
        cover.plan.stage = Stage::Closing;
        if let Err(error) = self.settle_trade_write(cx, context, AMEND_READ_MS) {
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
        for job in self.trading.jobs_mut() {
            if let Some(cover) = job.cover.as_mut()
                && cover.covers(id)
            {
                cover.ended = Some((id.to_owned(), filled));
            }
        }
    }
    /// Whether a running cancel is looking after this separate stop itself.
    pub(super) fn handles_stop(&self, stop: &Order) -> bool {
        self.trading
            .jobs()
            .filter_map(|job| job.cover.as_ref())
            .any(|cover| cover.plan.handles(stop))
    }
    /// Whether a running cancel is protecting this entry's filled part itself.
    pub(crate) fn covers(&self, id: &str) -> bool {
        self.trading
            .jobs()
            .filter_map(|job| job.cover.as_ref())
            .any(|cover| cover.covers(id))
    }
    fn settle_streamed_end(&mut self, cx: &mut Cx<'_, Pending>) -> bool {
        let ended = self.cover().and_then(|cover| cover.ended.take());
        // An end that arrived late belongs to an entry dealt with before.
        let own = ended.filter(|(id, _)| self.cover().is_some_and(|cover| cover.covers(id)));
        let Some((_, filled)) = own else {
            return false;
        };
        self.cover_closed(cx, filled);
        true
    }
    /// The ended entry's own status: `(status, price, original size, unfilled size)`.
    pub(crate) fn cover_final_read(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        read: Result<(&str, f64, f64, f64), &str>,
    ) {
        match read {
            // An order still called open keeps its placement size, so only an ended one counts.
            Ok((status, price, orig, open))
                if crate::account::terminal(status)
                    && orig.is_finite()
                    && (0. ..=orig).contains(&open) =>
            {
                let Some((cover, stops)) = self.cover_and_stops() else {
                    return;
                };
                let Some((mut entry, resting)) = cover.gone.take() else {
                    self.cover_closed(cx, orig - open);
                    return;
                };
                (entry.price, entry.amount) = (price, orig);
                let symbol = entry.symbol.clone();
                if status == "filled" {
                    cover.plan.filled_whole(entry, resting, stops);
                } else {
                    cover.plan.ended(entry, orig - open, resting);
                }
                // What it leaves of its separate stops takes the position to judge.
                if !cover.plan.judged.is_empty() {
                    let dex = self.dex_of(cx, &symbol).to_owned();
                    if let Some(cover) = self.cover() {
                        cover.dexes.push_front(dex);
                    }
                }
                self.read_judgement(cx);
            }
            Ok(_) => self.retry_cover_read(cx, FINAL_RETRY_MS),
            Err(error) => self.cover_read_failed(cx, error),
        }
    }
    /// Once, for at most `LIST_MS`. The filled part has its stop by now, so this only adds a warning.
    fn look_for_entry(&mut self, cx: &mut Cx<'_, Pending>, entry: Order) {
        let Some(job) = self.trading.active.as_ref() else {
            return;
        };
        // Held since the entry's cancel; else since its stop was accepted. That may be the end, and
        // a settled plan can still go on.
        if !job.custody.as_ref().is_some_and(custody::Custody::parked) {
            let context = job.custody.as_ref().and_then(custody::Custody::answered);
            let held = match context {
                Some(context) => self.settle_trade_write(cx, &context, cancel_check::LIST_MS),
                None => self.park_trade_builder(cx),
            };
            if let Err(error) = held {
                if let Some(cover) = self.cover() {
                    cover.look_for = Some(entry);
                }
                let error = self.active_unlooked(error);
                self.finish_trade(cx, Err(error));
                return;
            }
        }
        let dex = self.dex_of(cx, &entry.symbol).to_owned();
        let Some(job) = self.trading.active.as_mut() else {
            return;
        };
        if let Some(cover) = job.cover.as_mut() {
            cover.looking = Some(entry);
        }
        job.amend_deadline = Some(cx.now + cancel_check::LIST_MS);
        let amend = job.amend_owner().unwrap();
        self.trading.amend_wait = Some((cx.set_timer(cancel_check::LIST_MS), amend));
        self.read_cover(cx, CoverRead::Orders(dex));
    }
    /// Whether the entry still rests, or an edit elsewhere rests it under a new, higher order ID.
    fn lists_entry(&self, cx: &Cx<'_, Pending>, entry: &Order, rows: &[OrderRow<'_>]) -> bool {
        let (coin, oid) = (self.coin(cx, &entry.symbol), entry.id.parse::<u64>().ok());
        let own = match entry.side {
            OrderSide::Buy => "B",
            OrderSide::Sell => "A",
        };
        rows.iter().any(|row| {
            let edited =
                row.cloid.is_none() || row.cloid.as_deref() == entry.client_order_id.as_deref();
            Some(row.oid) == oid
                || (Some(row.oid) > oid
                    && edited
                    && row.reduce_only != Some(true)
                    && Some(row.coin.as_ref()) == coin
                    && row.side == own)
        })
    }
    /// The open orders did not answer. `false` when they were read for something else.
    fn cover_look_unread(&mut self, cx: &mut Cx<'_, Pending>) -> bool {
        let Some(entry) = self.cover().and_then(|cover| cover.looking.take()) else {
            return false;
        };
        self.tell_maybe_open(&entry, false);
        self.end_cover_read(cx);
        self.release_trade_builder(cx);
        true
    }
    fn active_unlooked(&mut self, error: VenueError) -> VenueError {
        match self.trading.active.as_mut() {
            Some(job) => unlooked(job, error),
            None => error,
        }
    }
    fn tell_maybe_open(&mut self, entry: &Order, edited: bool) {
        if let Some(job) = self.trading.active.as_mut() {
            let error = cancel_check::maybe_open(&entry.symbol, edited);
            let own = Box::new(error.clone());
            (job.journal).revise_cancel(&entry.id, ElementResult::Unknown { error: own });
            if let Some(cover) = job.cover.as_mut() {
                cover.plan.ended_first(error);
            }
        }
    }
    fn cover_closed(&mut self, cx: &mut Cx<'_, Pending>, total: f64) {
        let Some((cover, stops)) = self.cover_and_stops() else {
            return;
        };
        let Some(entry) = cover.plan.now.as_ref().map(|part| part.entry.clone()) else {
            return;
        };
        if std::mem::take(&mut cover.unsure) && total < entry.amount {
            cover.look_for = Some(entry.clone());
        }
        let next = cover
            .plan
            .closed(total, lot(cx, &entry), stops, cx.now, |tag| mint(cx, tag));
        if matches!(next, Closed::Whole) {
            let dex = self.dex_of(cx, &entry.symbol).to_owned();
            self.read_cover(cx, CoverRead::Orders(dex));
            return;
        }
        self.end_cover_read(cx);
        let job = self.trading.active.as_mut().unwrap();
        if let Closed::Place(stop) = next {
            job.steps.push_back(Step::Place(*stop));
        }
        let cover = job.cover.as_mut().unwrap();
        tell(cx, &mut cover.plan);
        // No stop goes out first, so the entry is looked for while the plan is still held.
        if job.steps.is_empty()
            && let Some(entry) = cover.look_for.take()
        {
            self.look_for_entry(cx, entry);
            return;
        }
        self.release_trade_builder(cx);
    }
    /// The entry filled whole. Its own stop still listed is the one that stays.
    fn drop_separate_stop(&mut self, cx: &mut Cx<'_, Pending>, rows: &[OrderRow<'_>]) {
        self.end_cover_read(cx);
        let job = self.trading.active.as_mut().unwrap();
        let plan = &mut job.cover.as_mut().unwrap().plan;
        let part = plan.now.as_ref().unwrap();
        let has = |id: &str| rows.iter().any(|row| row.oid.to_string() == id);
        let own = !has(&part.entry.id) && has(&part.stop_id);
        let separate = part.listed(cx.store).filter(|_| own).cloned();
        if plan.whole(separate.is_some()) {
            job.steps
                .extend(separate.map(|stop| Step::Cancel(vec![stop])));
        }
        tell(cx, plan);
        self.release_trade_builder(cx);
    }

    /// A failed write inside a cancel. `None` when the job goes on by itself.
    pub(super) fn cover_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        error: VenueError,
    ) -> Option<VenueError> {
        // Its stop failed first, so the entry is not looked for any more.
        if let Some(entry) = self.cover().and_then(|cover| cover.look_for.take()) {
            self.tell_maybe_open(&entry, false);
        }
        let Some(job) = self.trading.active.as_mut() else {
            return Some(error);
        };
        let Some(cover) = job.cover.as_mut() else {
            return Some(error);
        };
        // Already told in full.
        if error.presents && error.message.ends_with(CANCEL_HELD) {
            return Some(error);
        }
        let words = &error.message;
        let proof = Proof {
            definite: error.kind != Some(ErrorKind::RateLimited)
                && match error.outcome {
                    Some(Outcome::NotSent) => error.kind != Some(ErrorKind::Timeout),
                    Some(Outcome::Rejected) => {
                        custody::known_protective_refusal(words)
                            || words == safe_cex_engine::error::REDUCE_ONLY_REFUSED
                    }
                    _ => false,
                },
            too_small: custody::table_message(words) == TOO_SMALL,
            unconfirmed: job
                .journal
                .row_outcomes()
                .iter()
                .any(|row| matches!(row.result, ElementResult::Unknown { .. })),
        };
        let failed = cover.plan.failed(
            error,
            proof,
            Some(cx.store),
            &mut self.trading.separate_stops,
        );
        tell(cx, &mut cover.plan);
        match failed {
            Failed::End(error) => return Some(error),
            Failed::Cancel(entry) => job.steps.push_back(Step::Cancel(vec![*entry])),
            Failed::GoOn => {}
        }
        self.pump_trades(cx);
        None
    }
}

/// `triggered` is still working. A stop the trader or a closed position took back is no fired one.
fn stop_end(status: &str, size: f64, open: f64) -> Option<engine_cover::End> {
    match status {
        "canceled" | "scheduledCancel" | "reduceOnlyCanceled" | "reduceOnlyRejected" => {
            Some(engine_cover::End::Cancelled)
        }
        _ if crate::account::terminal(status) => Some(engine_cover::End::Fired {
            closed: Some((size - open).max(0.)),
        }),
        _ => None,
    }
}
fn stand_in(id: String, symbol: String) -> Order {
    safe_cex_engine::model::CancelOrderRef { id, symbol }.limit_stand_in()
}
fn lot(cx: &Cx<'_, Pending>, order: &Order) -> f64 {
    cx.store
        .market(&order.symbol)
        .map_or(0., |market| market.precision.amount)
}
