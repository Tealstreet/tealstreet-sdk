//! BloFin has no working stop for a partly filled entry, and cancelling the rest drops the stop it
//! was placed with (live, TEAL-1292). The engine's `cover` decides what a cancel does about it;
//! these are the reads and writes it needs here, one after another on the cancel's own Plan.
use super::*;
use crate::wire::{OrderRow, PositionRow};
use safe_cex_engine::cover::{
    self as engine_cover, Attached, Closed, End, Failed, Guard, Looked, Next, Past, Proof, Rules,
};

pub(super) use safe_cex_engine::cover::{Purpose, Stage, Stops};

const RULES: Rules = Rules {
    venue: "BloFin",
    least: |_| 0.,
    last_resort: 0.,
    keep: BROKER.len(),
};

/// Reads of one answer, [`VERIFY_PAUSE_MS`] apart, before it counts as never given.
const READS: u8 = 10;
/// The most rows BloFin puts on one page.
pub(super) const PAGE: usize = 100;

/// What a cancel reads before and after it is sent.
#[derive(Clone, PartialEq)]
pub(super) enum CoverRead {
    /// One instrument's open entries, then each one that list leaves out.
    Entries(String),
    Entry(String, String),
    /// The same instrument's stops, then its positions.
    Stops(String),
    /// Its past stops too, so none that ended is put back.
    History(String),
    Position(String),
    /// The separate stop, by its own ID.
    Placed(String, String),
    /// The ended entry.
    Final(String, String),
    /// The filled entry's own stop.
    Own(String),
}
impl CoverRead {
    pub(super) fn path(&self) -> String {
        match self {
            Self::Entries(inst) => {
                format!("/api/v1/trade/orders-pending?instId={inst}&limit={PAGE}")
            }
            Self::Entry(inst, id) | Self::Final(inst, id) => {
                format!("/api/v1/trade/order-detail?instId={inst}&orderId={id}")
            }
            Self::Stops(inst) | Self::Own(inst) => {
                format!("{TPSL_PENDING}?instId={inst}&limit={PAGE}")
            }
            Self::History(inst) => format!("{TPSL_HISTORY}?instId={inst}&limit={PAGE}"),
            Self::Position(inst) => format!("/api/v1/account/positions?instId={inst}"),
            Self::Placed(inst, id) => format!("{TPSL_PENDING}?instId={inst}&tpslId={id}"),
        }
    }
}

/// An open stop as BloFin lists it, and the entry it came with.
struct Stop {
    row: Order,
    from: String,
    margin_mode: String,
}

/// BloFin holds cross and isolated apart (TEAL-1603). A row that names no mode could be either's.
pub(super) fn same_mode(one: &str, other: &str) -> bool {
    one.is_empty() || other.is_empty() || one == other
}
/// Whether a resting stop or take profit belongs to the position in `mode`. One that names no mode
/// does only while that is the one position.
pub(super) fn protects(
    store: &safe_cex_engine::Store,
    stop: &Order,
    source: Option<&account::Source>,
    mode: &str,
) -> bool {
    match source.map(|source| source.margin_mode.as_str()) {
        None | Some("") => !has_second(store, &stop.symbol),
        Some(of) => same_mode(of, mode),
    }
}
fn has_second(store: &safe_cex_engine::Store, symbol: &str) -> bool {
    store.second_positions().iter().any(|p| p.symbol == symbol)
}
fn mode_of(mode: &str) -> Option<MarginType> {
    match mode {
        "isolated" => Some(MarginType::Isolated),
        "cross" => Some(MarginType::Cross),
        _ => None,
    }
}

pub(super) struct Cover {
    plan: engine_cover::Cover,
    /// The entries' native cancels, by order ID.
    targets: HashMap<String, Target>,
    /// Reads still to make before anything is judged.
    reads: VecDeque<CoverRead>,
    /// Each entry's own row, once read: the order and what its stop is placed from.
    rows: Vec<(Order, account::Source)>,
    sources: HashMap<String, account::Source>,
    /// Re-reads of the answer being waited for.
    tries: u8,
    /// The separate stop's native ID.
    tpsl: Option<String>,
    /// When the judging read now out was first asked for.
    asked: f64,
}
impl Cover {
    pub(super) fn new(purpose: Purpose, entries: Vec<(Order, Target)>, owed: &Owed) -> Self {
        let mut reads = VecDeque::new();
        for (_, target) in &entries {
            let read = CoverRead::Entries(target.inst_id.clone());
            if !reads.contains(&read) {
                reads.push_back(read);
            }
        }
        let (orders, targets): (Vec<_>, Vec<_>) = entries.into_iter().unzip();
        let named = owed.named.iter().map(|id| (id.clone(), None)).collect();
        let mut plan = engine_cover::Cover::new(RULES, purpose, orders, named);
        for (new, old) in &owed.successors {
            plan.stands_for(new.clone(), old.clone());
        }
        Self {
            plan,
            targets: targets.into_iter().map(|t| (t.id.clone(), t)).collect(),
            reads,
            rows: Vec::new(),
            sources: HashMap::new(),
            tries: 0,
            tpsl: None,
            asked: 0.,
        }
    }
    pub(super) fn cancels(&self) -> bool {
        self.plan.cancels()
    }
    /// It can end with nothing to place.
    pub(super) fn keeps(&self) -> bool {
        self.plan.keeps()
    }
    pub(super) fn placing(&self) -> bool {
        self.plan.placing()
    }
    /// Whether the write going out is this cover's own.
    pub(super) fn writing(&self) -> bool {
        self.plan.now.is_some()
    }
    /// The cancel out now, or the one that takes the separate stop back, found its order gone.
    pub(super) fn note_gone(&mut self) -> bool {
        self.plan.note_gone();
        self.plan.ends_entry()
    }
    /// One result for each order the command names, then what is unproven besides. A leg that goes
    /// with its own entry has no result of its own, or the engine would try it again.
    pub(super) fn outcomes(
        &self,
        named: &[String],
        rows: Vec<ElementOutcome>,
    ) -> Vec<ElementOutcome> {
        let (own, beside): (Vec<_>, Vec<_>) =
            (rows.into_iter()).partition(|row| row.element.index < named.len());
        let sent = own
            .into_iter()
            .map(|row| (named[row.element.index].clone(), row.result))
            .collect();
        let stop_unproven = beside
            .iter()
            .any(|row| matches!(row.result, ElementResult::Unknown { .. }));
        let mut rows = self.plan.outcomes(&sent, stop_unproven);
        rows.retain(|row| {
            let id = named.get(row.element.index);
            let entry = id
                .and_then(|id| id.split_once("__"))
                .map(|(entry, _)| entry);
            !(matches!(row.result, ElementResult::NotSent { error: None })
                && entry.is_some_and(|entry| named.iter().any(|id| id == entry)))
        });
        rows
    }
    pub(super) fn if_lost(&self) -> Option<String> {
        self.plan.if_lost()
    }
    fn inst(&self) -> Option<(String, String)> {
        let id = &self.plan.now.as_ref()?.entry.id;
        let target = self.targets.get(id)?;
        Some((target.inst_id.clone(), id.clone()))
    }
}

pub(super) fn read_step(read: CoverRead) -> Step {
    Step {
        write_index: None,
        placement: None,
        receipts: Vec::new(),
        orders: Vec::new(),
        path: TPSL_PENDING,
        body: String::new(),
        effect: Effect::Cover(read),
        delay: 0.0,
    }
}
pub(super) fn rows<'a, T: Deserialize<'a>>(response: &Response<'a>) -> Option<Vec<T>> {
    if check(response).is_err() {
        return None;
    }
    let reply = serde_json::from_str::<Data<OneOrMany<T>>>(response.body).ok()?;
    Some(match reply.data {
        OneOrMany::One(row) => vec![row],
        OneOrMany::Many(rows) => rows,
    })
}

/// Whether the read shows this TP/SL order with its stop.
fn lists_stop(response: &Response<'_>, id: &str) -> bool {
    rows::<OrderRow<'_>>(response).is_some_and(|rows| {
        let mut rows = rows.iter();
        rows.any(|row| row.tpsl_id == id && row.sl_trigger_price.0 > 0.)
    })
}

impl Blofin {
    /// Whether an entry's cancel could take a stop from a filled part, as far as this client knows.
    /// A trader who names the attached stop gave it up.
    pub(super) fn may_need_cover(
        &self,
        cx: &Cx<'_, Pending>,
        target: &Target,
        ids: &[String],
    ) -> Option<Order> {
        if target.family != 0 || ids.contains(&format!("{}__stop_loss", target.id)) {
            return None;
        }
        let store = &*cx.store;
        let known = store.loaded().orders && !store.loaded().orders_stale;
        let Some(order) = store
            .order(&target.id)
            .or_else(|| store.lost_order(&target.id))
        else {
            // Only its own acknowledgement names it: it remembers a stop it was placed with.
            return target.bracket.as_deref().cloned();
        };
        let source = self.account.sources.get(&target.id);
        (order.kind == OrderType::Limit
            && !order.reduce_only
            && (!known || source.is_none_or(|source| source.sl > 0.0)))
        .then(|| order.clone())
    }

    /// What gives a resting entry's filled part its stop. An entry no longer stored counts while
    /// separate stops for it still rest. `None` when neither can be.
    pub(super) fn keep_cover(
        &self,
        cx: &Cx<'_, Pending>,
        id: &str,
    ) -> Result<Option<Box<Cover>>, String> {
        let store = &*cx.store;
        let entry = match store.order(id).or_else(|| store.lost_order(id)) {
            Some(order) => {
                (order.kind == OrderType::Limit && !order.reduce_only).then(|| order.clone())
            }
            None => store
                .orders()
                .iter()
                .find(|stop| RULES.marks(stop.client_order_id.as_deref(), id))
                .map(|stop| {
                    let symbol = stop.symbol.clone();
                    let id = id.to_owned();
                    safe_cex_engine::model::CancelOrderRef { id, symbol }.limit_stand_in()
                }),
        };
        entry
            .map(|entry| {
                let target = entry_target(cx, &entry)?;
                Ok(Box::new(Cover::new(
                    Purpose::Keep,
                    vec![(entry, target)],
                    &Owed::default(),
                )))
            })
            .transpose()
    }
    /// An attached leg's edit re-places its entry, and the filled part's stop would go with the
    /// old one: that part first gets a separate stop at the edited price.
    pub(super) fn edit_cover(
        &self,
        cx: &Cx<'_, Pending>,
        leg: &Order,
        price: Option<f64>,
    ) -> Result<Option<Box<Cover>>, String> {
        let source = self.account.sources.get(&leg.id);
        let Some(entry) = source
            .and_then(|source| cx.store.order(&source.order_id))
            .filter(|entry| {
                entry.kind == OrderType::Limit && entry.filled > 0. && !entry.reduce_only
            })
        else {
            return Ok(None);
        };
        let stop = match (leg.kind, price) {
            (OrderType::StopLoss, Some(price)) => {
                let market = cx.store.market(&leg.symbol).ok_or("Unknown amend market")?;
                num::adjust(price, market.precision.price)
            }
            _ => source.map_or(0., |source| source.sl),
        };
        if stop <= 0. {
            return Ok(None);
        }
        let entries = vec![(entry.clone(), entry_target(cx, entry)?)];
        Ok(Some(Box::new(Cover::new(
            Purpose::Edit(stop),
            entries,
            &Owed::default(),
        ))))
    }

    /// The next calls of a cancel whose last one is answered. `Err` ends the command.
    pub(super) fn cover_next(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        job: &mut Job,
    ) -> Result<(), VenueError> {
        while job.steps.is_empty() {
            let Some(cover) = job.cover.as_mut() else {
                return Ok(());
            };
            let step = match cover.plan.stage {
                Stage::Judging => match cover.reads.front().cloned() {
                    Some(read) => {
                        cover.asked = cx.now;
                        read_step(read)
                    }
                    None => {
                        // The cancels before this were the replaced and unneeded orders' own.
                        if cover.plan.cancels() {
                            job.replacement_targets.clear();
                        }
                        let plain = cover.plan.end_judging();
                        tell(cx, &mut cover.plan);
                        let targets = plain
                            .iter()
                            .filter_map(|order| cover.targets.get(&order.id).cloned())
                            .collect::<Vec<_>>();
                        let start = job.steps.len();
                        Self::add_cancels(job, targets);
                        job.enrol_from(start);
                        continue;
                    }
                },
                Stage::Placing => match (cover.inst(), cover.tpsl.clone()) {
                    (Some((inst, _)), Some(id)) => read_step(CoverRead::Placed(inst, id)),
                    _ => return Err(cover.plan.unconfirmed()),
                },
                Stage::Clearing | Stage::Closing => match cover.inst() {
                    Some((inst, id)) => {
                        cover.plan.stage = Stage::Closing;
                        read_step(CoverRead::Final(inst, id))
                    }
                    None => return Err(cover.plan.unconfirmed()),
                },
                Stage::Next
                | Stage::Topping
                | Stage::Dropping
                | Stage::Retiring
                | Stage::Moving => {
                    cover.tpsl = None;
                    cover.tries = 0;
                    let stops = &mut self.trading.separate_stops;
                    let next = cover.plan.next(cx.store, stops, cx.now, |_| minted(cx));
                    tell(cx, &mut cover.plan);
                    match next {
                        Next::Done => {
                            // An edit goes on now that its filled part is protected.
                            if !job.after_cover.is_empty() {
                                job.steps = std::mem::take(&mut job.after_cover);
                                job.cover = None;
                                // A separate stop it moved is no order of the edit's own.
                                job.ids.clear();
                            }
                            return Ok(());
                        }
                        Next::Drop(ids) => {
                            let inst = cover.targets.values().next().map(|t| t.inst_id.clone());
                            let inst = inst.unwrap_or_default();
                            let stop = |id: String| separate_target(id, inst.clone());
                            let start = job.steps.len();
                            Self::add_cancels(job, ids.into_iter().map(stop).collect());
                            job.enrol_from(start);
                            continue;
                        }
                        Next::Move(ids, price) => {
                            self.move_separate_stops(cx, job, &ids, price)?;
                            continue;
                        }
                        Next::Held(error) => return Err(error),
                        Next::Clear(entry) => {
                            let target = cover.targets.get(&entry.id).cloned();
                            self.cancel_entry(job, target);
                            continue;
                        }
                        Next::Place(stop) => {
                            self.place_separate_stop(cx, job, *stop)?;
                            continue;
                        }
                    }
                }
            };
            job.steps.push_back(step);
        }
        Ok(())
    }
    fn move_separate_stops(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        job: &mut Job,
        ids: &[String],
        price: f64,
    ) -> Result<(), VenueError> {
        let start = job.steps.len();
        for id in ids {
            let steps = match cx.store.order(id) {
                Some(stop) => self.native_amend(cx, stop, Some(price), None),
                None => Ok(None),
            };
            match steps {
                Ok(Some(steps)) => job.steps.extend(steps),
                other => {
                    job.steps.truncate(start);
                    let words = other.err().unwrap_or_else(|| {
                        "the filled part’s separate stop has not loaded yet, so try again".into()
                    });
                    return self.cover_failed(cx, job, not_sent(words), true);
                }
            }
        }
        job.enrol_from(start);
        Ok(())
    }
    /// The separate stop keeps the attached one's margin mode, position side, trigger source and
    /// execution price.
    fn place_separate_stop(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        job: &mut Job,
        mut stop: PlaceOrderOpts,
    ) -> Result<(), VenueError> {
        let Some(cover) = job.cover.as_mut() else {
            return Ok(());
        };
        let contract = self.contract(cx, &stop.symbol);
        let source = cover
            .plan
            .now
            .as_ref()
            .and_then(|part| cover.sources.get(&part.entry.id));
        let id = stop.client_order_id.take();
        stop.amount /= contract;
        let planned = self
            .placement(cx, &stop, source, true)
            .and_then(|mut rows| {
                for (_, payload, order) in &mut rows {
                    if let Some(id) = &id {
                        payload.client_order_id.clone_from(id);
                        order.id = format!("creating:{id}");
                        order.client_order_id = Some(id.clone());
                    }
                    order.price = stop.price.unwrap_or_default();
                }
                let start = job.steps.len();
                Self::push_placements(job, rows)?;
                job.enrol_from(start);
                Ok(())
            });
        match planned {
            Ok(()) => Ok(()),
            Err(error) => self.cover_failed(cx, job, not_sent(error), true),
        }
    }
    fn contract(&self, cx: &Cx<'_, Pending>, symbol: &str) -> f64 {
        cx.store
            .market(symbol)
            .and_then(|market| market.contract_size)
            .unwrap_or(1.0)
    }
    fn lot(&self, cx: &Cx<'_, Pending>, symbol: &str) -> f64 {
        let step = cx
            .store
            .market(symbol)
            .map_or(0., |market| market.precision.amount);
        step * self.contract(cx, symbol)
    }

    /// A failed call of a covered cancel. `Err` ends the command with everything the trader is owed.
    pub(super) fn cover_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        job: &mut Job,
        error: VenueError,
        definite: bool,
    ) -> Result<(), VenueError> {
        let unconfirmed = job.has_unknown();
        let Some(cover) = job.cover.as_mut() else {
            return Err(error);
        };
        let proof = Proof {
            definite,
            too_small: false,
            unconfirmed,
        };
        let failed = cover.plan.failed(
            error,
            proof,
            Some(cx.store),
            &mut self.trading.separate_stops,
        );
        tell(cx, &mut cover.plan);
        match failed {
            Failed::End(error) => Err(error),
            Failed::Cancel(entry) => {
                let target = cover.targets.get(&entry.id).cloned();
                self.cancel_entry(job, target);
                Ok(())
            }
            Failed::GoOn => Ok(()),
        }
    }
    fn cancel_entry(&self, job: &mut Job, target: Option<Target>) {
        let start = job.steps.len();
        Self::add_cancels(job, target.into_iter().collect());
        job.enrol_from(start);
    }

    /// A write of the covered cancel is answered; its journal row says what was proved.
    pub(super) fn cover_written(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        job: &mut Job,
        request: &Request,
        answer: Result<(), VenueError>,
    ) -> Result<(), VenueError> {
        if let Err(error) = &answer {
            job.settle_pending(error);
        }
        // The cover tells the trader itself.
        job.owed.tpsl_refused = None;
        let row = job.writes.as_ref().and_then(|writes| {
            let mut rows = writes.outcomes().into_iter();
            rows.find(|row| Some(row.element.index) == request.write_index)
        });
        let result = row.map(|row| row.result);
        let Some(cover) = job.cover.as_mut() else {
            return answer;
        };
        match result {
            Some(ElementResult::Placed { order_ids }) => {
                // Only `Keep` answers the stops it placed.
                if !cover.plan.keeps() {
                    job.ids.retain(|id| !order_ids.contains(id));
                }
                if cover.plan.stage == Stage::Placing {
                    cover.tpsl = order_ids.into_iter().next();
                }
                Ok(())
            }
            Some(ElementResult::Applied { .. }) => {
                self.note_cancels(cx, job, request);
                Ok(())
            }
            Some(ElementResult::NotSent { error }) => {
                let error = error.map_or_else(|| not_sent("BloFin refused it"), |error| *error);
                self.cover_failed(cx, job, error, true)
            }
            _ => {
                let error = answer.err().unwrap_or_else(|| unknown(UNKNOWN_WRITE));
                self.cover_failed(cx, job, error, false)
            }
        }
    }

    /// The orders this command cancelled are named beside a held one.
    pub(super) fn note_cancels(&self, cx: &Cx<'_, Pending>, job: &mut Job, request: &Request) {
        let (Effect::Cancel(targets), Some(cover)) = (&request.step.effect, job.cover.as_mut())
        else {
            return;
        };
        for target in targets {
            let order = target
                .store_ids
                .iter()
                .find_map(|id| cx.store.order(id))
                .filter(|order| order.status == OrderStatus::Canceled);
            if let Some(order) = order {
                cover.plan.note_cancelled(order);
            }
        }
    }

    /// One read's answer, `None` for a failed call. `Ok(true)` asks for the same read again after a pause.
    pub(super) fn cover_answer(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        job: &mut Job,
        read: &CoverRead,
        response: Option<&Response<'_>>,
    ) -> Result<bool, VenueError> {
        let settled = response.is_some_and(|response| match read {
            CoverRead::Entries(_) | CoverRead::Entry(..) => self.cover_entries(cx, job, response),
            CoverRead::Stops(inst) => self.cover_stops(cx, job, inst, response),
            CoverRead::History(_) => self.cover_history(cx, job, response),
            CoverRead::Position(inst) => self.cover_position(cx, job, inst, response),
            CoverRead::Placed(_, id) => lists_stop(response, id) && self.clear_entry(cx, job),
            CoverRead::Final(inst, id) => self.cover_final(cx, job, (inst, id), response),
            CoverRead::Own(_) => self.cover_own(job, response),
        });
        let Some(cover) = job.cover.as_mut() else {
            return Ok(false);
        };
        if settled {
            cover.tries = 0;
        } else if cover.tries + 1 < READS {
            cover.tries += 1;
            return Ok(true);
        } else {
            cover.tries = 0;
            match read {
                CoverRead::Placed(_, id) => {
                    return Err(cover
                        .plan
                        .unconfirmed()
                        .partial_ids(std::slice::from_ref(id)));
                }
                CoverRead::Final(..) => cover.plan.end_unread(false, GONE_ORDER_TEXT),
                CoverRead::Own(_) => cover.plan.end_unread(true, GONE_ORDER_TEXT),
                _ => {
                    cover.reads.clear();
                    cover.plan.unread();
                }
            }
        }
        tell(cx, &mut cover.plan);
        Ok(false)
    }
    /// Which entries have filled in part, from BloFin's own rows.
    fn cover_entries(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        job: &mut Job,
        response: &Response<'_>,
    ) -> bool {
        let Some(read) = rows::<OrderRow<'_>>(response) else {
            return false;
        };
        let Some(cover) = job.cover.as_mut() else {
            return true;
        };
        let Some(asked) = cover.reads.pop_front() else {
            return true;
        };
        for row in &read {
            let entry = self.map_orders(cx, row).into_iter().next();
            if let Some(mut entry) = entry.filter(|entry| cover.targets.contains_key(&entry.id)) {
                // The stream can be ahead of a read.
                if let Some(seen) = cx.store.order(&entry.id) {
                    entry.filled = entry.filled.max(seen.filled);
                }
                cover.rows.push((entry, Self::source(row)));
            }
        }
        if let CoverRead::Entry(_, id) = &asked
            && !cover.rows.iter().any(|(entry, _)| &entry.id == id)
        {
            cover.reads.push_front(asked);
            return false;
        }
        let (inst, listed) = match asked {
            CoverRead::Entries(inst) => (inst, true),
            CoverRead::Entry(inst, _) => (inst, false),
            _ => return true,
        };
        // An open entry can be missing for a moment (live 2026-12-27), or past a full page: only
        // its own row says it has ended.
        for target in cover.targets.values().filter(|_| listed) {
            if target.inst_id == inst && !cover.rows.iter().any(|(entry, _)| entry.id == target.id)
            {
                let read = CoverRead::Entry(inst.clone(), target.id.clone());
                cover.reads.push_front(read);
            }
        }
        if matches!(cover.reads.front(), Some(CoverRead::Entry(..))) {
            return true;
        }
        if cover.rows.iter().any(|(entry, source)| match entry.status {
            OrderStatus::Open => entry.filled > 0. && source.sl > 0.,
            OrderStatus::Closed => cover.plan.keeps(),
            _ => cover.plan.keeps() && entry.filled > 0.,
        }) {
            cover.reads.push_front(CoverRead::Stops(inst));
        } else {
            self.judge_entries(cover, &inst, Vec::new());
        }
        true
    }
    fn cover_stops(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        job: &mut Job,
        inst: &str,
        response: &Response<'_>,
    ) -> bool {
        let Some(read) = rows::<OrderRow<'_>>(response) else {
            return false;
        };
        let Some(cover) = job.cover.as_mut() else {
            return true;
        };
        let mut stops = Vec::new();
        for row in &read {
            let listed = self.map_orders(cx, row).into_iter();
            let listed = listed.filter(|stop| {
                stop.kind == OrderType::StopLoss && stop.status == OrderStatus::Open
            });
            // With two positions open, one that names no margin mode may protect the other.
            let listed = listed
                .filter(|stop| !row.margin_mode.is_empty() || !has_second(cx.store, &stop.symbol));
            stops.extend(listed.map(|stop| Stop {
                row: stop,
                from: row.source_order_id.to_string(),
                margin_mode: row.margin_mode.to_string(),
            }));
        }
        cover.reads.pop_front();
        cover.plan.list = Looked::list(cover.asked, read.len() >= PAGE);
        self.judge_entries(cover, inst, stops);
        if !cover.plan.judged.is_empty() {
            cover.reads.push_front(CoverRead::Position(inst.into()));
        }
        if cover
            .plan
            .wants_history(&self.trading.separate_stops, cx.now)
        {
            cover.reads.push_front(CoverRead::History(inst.into()));
        }
        true
    }
    fn cover_history(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        job: &mut Job,
        response: &Response<'_>,
    ) -> bool {
        let Some(read) = rows::<OrderRow<'_>>(response) else {
            return false;
        };
        let Some(cover) = job.cover.as_mut() else {
            return true;
        };
        cover.reads.pop_front();
        let stops: Vec<_> = read
            .iter()
            .flat_map(|row| {
                let end = match &*row.state {
                    "canceled" | "partially_canceled" => Some(End::Cancelled),
                    // The market order it became has a row of its own, so this one names no fill.
                    "effective" => Some(End::Fired { closed: None }),
                    "order_failed" => Some(End::Fired { closed: Some(0.) }),
                    _ => None,
                };
                (self.map_orders(cx, row).into_iter()).map(move |stop| (stop, end))
            })
            .filter(|(stop, _)| stop.kind == OrderType::StopLoss)
            .filter_map(|(stop, end)| {
                Some(Past {
                    tag: stop.client_order_id?,
                    size: stop.amount,
                    end,
                })
            })
            .collect();
        #[derive(Deserialize)]
        struct Dated {
            #[serde(default, rename = "createTime")]
            created: crate::wire::Number,
        }
        let dated = rows::<Dated>(response).unwrap_or_default();
        let times = dated.iter().map(|row| row.created.0);
        let looked = Looked::past(cover.asked, read.len() >= PAGE, times);
        let known = &mut self.trading.separate_stops;
        cover.plan.history(&stops, looked, known, cx.now);
        true
    }
    fn judge_entries(&mut self, cover: &mut Cover, inst: &str, stops: Vec<Stop>) {
        let entries = std::mem::take(&mut cover.plan.entries);
        for entry in entries {
            if cover
                .targets
                .get(&entry.id)
                .is_none_or(|t| t.inst_id != inst)
            {
                cover.plan.entries.push(entry);
                continue;
            }
            let row = cover.rows.iter().position(|(row, _)| row.id == entry.id);
            let Some((live, source)) = row.map(|index| cover.rows.swap_remove(index)) else {
                cover.plan.plain(entry);
                continue;
            };
            let guards: Vec<_> = stops
                .iter()
                .filter(|stop| stop.row.symbol == live.symbol && stop.row.side != live.side)
                // A stop in the other margin mode protects another position.
                .filter(|stop| same_mode(&stop.margin_mode, &source.margin_mode))
                .map(|stop| Guard {
                    id: stop.row.id.clone(),
                    tag: stop.row.client_order_id.clone(),
                    price: Some(stop.row.price),
                    size: stop.row.amount,
                    auto: true,
                    from: Some(stop.from.clone()),
                })
                .collect();
            if live.status != OrderStatus::Open {
                cover.sources.insert(live.id.clone(), source);
                if cover.plan.keeps() && live.status == OrderStatus::Closed {
                    let known = &mut self.trading.separate_stops;
                    cover.plan.filled_whole(live, guards, known);
                } else if cover.plan.keeps() {
                    let filled = live.filled;
                    cover.plan.ended(live, filled, guards);
                } else {
                    cover.plan.plain(entry);
                }
                continue;
            }
            let attached = (source.sl > 0.).then(|| Attached {
                id: format!("{}__stop_loss", live.id),
                price: source.sl,
                tag: None,
                // BloFin's whole stops carry no owner, so any of them may be auto stop loss's.
                auto: true,
                take_profit: source.tp > 0.,
            });
            cover.sources.insert(live.id.clone(), source);
            let filled = (live.filled, live.amount);
            cover.plan.judge(live, filled, attached, guards);
        }
    }
    /// How much of each filled part is still held.
    fn cover_position(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        job: &mut Job,
        inst: &str,
        response: &Response<'_>,
    ) -> bool {
        let Some(read) = rows::<PositionRow<'_>>(response) else {
            return false;
        };
        let Some(cover) = job.cover.as_mut() else {
            return true;
        };
        cover.reads.pop_front();
        let positions: Vec<(Position, String)> = read
            .iter()
            .filter(|row| row.inst_id == inst)
            .filter_map(|row| Some((self.map_position(cx, row)?, row.margin_mode.to_string())))
            .collect();
        for part in std::mem::take(&mut cover.plan.judged) {
            let long = part.entry.side == OrderSide::Buy;
            let source = cover.sources.get(&part.entry.id);
            let mode = source.and_then(|s| mode_of(&s.margin_mode));
            let held = positions
                .iter()
                .filter(|(position, _)| (position.side == PositionSide::Long) == long)
                .filter(|(_, mode)| source.is_none_or(|s| same_mode(mode, &s.margin_mode)))
                .map(|(position, _)| position.contracts)
                .sum();
            let step = self.lot(cx, &part.entry.symbol);
            let known = &mut self.trading.separate_stops;
            cover
                .plan
                .measure_in(part, (held, mode), cx.store, step, known);
        }
        true
    }
    /// The separate stop is listed, so its entry can go.
    fn clear_entry(&mut self, cx: &mut Cx<'_, Pending>, job: &mut Job) -> bool {
        let Some(cover) = job.cover.as_mut() else {
            return true;
        };
        let entry = cover.plan.shown(cx.store, &mut self.trading.separate_stops);
        self.trading
            .told_cut
            .extend(entry.iter().map(|entry| entry.id.clone()));
        let target = entry.and_then(|entry| cover.targets.get(&entry.id).cloned());
        self.cancel_entry(job, target);
        true
    }
    /// How much the entry had filled when it ended.
    fn cover_final(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        job: &mut Job,
        (inst, id): (&String, &String),
        response: &Response<'_>,
    ) -> bool {
        let Some(row) = rows::<OrderRow<'_>>(response)
            .and_then(|rows| rows.into_iter().find(|row| &row.order_id == id))
        else {
            return false;
        };
        let Some(ended) = self
            .map_orders(cx, &row)
            .into_iter()
            .next()
            .filter(|order| matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled))
        else {
            return false;
        };
        let step = self.lot(cx, &ended.symbol);
        let Some(cover) = job.cover.as_mut() else {
            return true;
        };
        let total = match ended.status {
            OrderStatus::Closed => f64::INFINITY,
            _ => ended.filled,
        };
        let known = &mut self.trading.separate_stops;
        match cover
            .plan
            .closed(total, step, known, cx.now, |_| minted(cx))
        {
            Closed::Whole => job.steps.push_back(read_step(CoverRead::Own(inst.clone()))),
            Closed::Next => {}
            Closed::Place(stop) => {
                // A stop that cannot be made has told the trader and leaves the cancel standing.
                if let Err(error) = self.place_separate_stop(cx, job, *stop) {
                    job.owed.stopped = Some(error);
                }
            }
        }
        true
    }
    /// The entry filled whole: the separate stop goes once BloFin lists the entry's own.
    fn cover_own(&mut self, job: &mut Job, response: &Response<'_>) -> bool {
        let Some(read) = rows::<OrderRow<'_>>(response) else {
            return false;
        };
        let Some(cover) = job.cover.as_mut() else {
            return true;
        };
        let (Some((inst, entry)), Some(id)) = (cover.inst(), cover.tpsl.clone()) else {
            return false;
        };
        if !read.iter().any(|row| {
            row.source_order_id == entry && !row.tpsl_id.is_empty() && row.sl_trigger_price.0 > 0.
        }) {
            return false;
        }
        cover.plan.whole(true);
        self.cancel_entry(job, Some(separate_target(id, inst)));
        true
    }

    /// An entry cancelled after a part fill, by anyone, took its stop along: say so once, unless a
    /// cancel here protects the filled part or the trader gave the stop up.
    pub(crate) fn note_cut_entry(&mut self, cx: &mut Cx<'_, Pending>, row: &OrderRow<'_>) {
        if !matches!(row.state.as_ref(), "canceled" | "partially_canceled")
            || !row.tpsl_id.is_empty()
            || row.filled_size.0 <= 0.
            || Self::source(row).sl <= 0.
        {
            return;
        }
        let Some(order) = self.map_orders(cx, row).into_iter().next() else {
            return;
        };
        if order.kind != OrderType::Limit
            || order.reduce_only
            || !self.trading.told_cut.insert(order.id.clone())
        {
            return;
        }
        let sources = &self.account.sources;
        if let Some(text) = engine_cover::bare_after_cut_in(
            cx.store,
            &order.id,
            &order.symbol,
            order.side,
            (order.filled, order.amount),
            mode_of(&row.margin_mode),
            |stop| protects(cx.store, stop, sources.get(&stop.id), &row.margin_mode),
        ) {
            cx.notice(Level::Warn, code::ORDER_PARTIALLY_FILLED, text);
        }
    }
}

/// A separate stop's cancel, by its store or native ID.
fn separate_target(id: String, inst_id: String) -> Target {
    let id = id.split("__").next().unwrap_or(&id).to_owned();
    Target {
        store_ids: vec![format!("{id}__stop_loss")],
        named: vec![],
        id,
        inst_id,
        family: 1,
        filled: 0.0,
        filled_native: 0.0,
        bracket: None,
    }
}
fn entry_target(cx: &Cx<'_, Pending>, entry: &Order) -> Result<Target, String> {
    let market = cx.store.market(&entry.symbol);
    Ok(Target {
        store_ids: vec![entry.id.clone()],
        named: vec![],
        id: entry.id.clone(),
        inst_id: market.ok_or("Unknown market")?.id.clone(),
        family: 0,
        filled: entry.filled,
        filled_native: 0.0,
        bracket: None,
    })
}

fn tell(cx: &mut Cx<'_, Pending>, plan: &mut engine_cover::Cover) {
    for (level, text) in plan.take_said() {
        cx.notice(level, code::ORDER_PARTIALLY_FILLED, text);
    }
}
