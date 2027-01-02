//! The part of a waiting order that has filled gets a stop of its own, and a cancel waits for it (TEAL-1431,
//! TEAL-1292). The engine's `cover` holds every decision and word; these are the reads and writes ApeX needs for
//! it, one after another on the command's own Plan. README "A stop for the filled part".
use super::*;
use crate::private_wire::{OrderRow, Rows};
use safe_cex_engine::cover::{
    Attached, Closed, Cover, End, Failed, Guard, Looked, Next, Past, Proof, Purpose, Rules, Stage,
    Stops,
};
use safe_cex_engine::error::GONE_ORDER_TEXT;
use std::collections::HashMap;

const NAMESPACE: &str = "apexomni-";
/// Every size from the market's minimum works, also when it fires.
const RULES: Rules = Rules {
    venue: "ApeX",
    least: |_| 0.0,
    last_resort: 0.0,
    keep: NAMESPACE.len(),
};
const READ_MS: u32 = 500;
/// ApeX carries out one command at a time, so a cancel or a close may wait behind these reads: no single one,
/// and no phase of them, may take long.
pub(super) const READ_TIMEOUT_MS: u32 = 5_000;
const PHASE_MS: f64 = 15_000.0;
/// The most rows one page of the order history holds.
const PAGE: usize = 100;
/// Orders remembered as settled.
const SETTLED_KEPT: usize = 1024;

/// One call of a command that looks after filled parts.
#[derive(Clone, PartialEq)]
pub(super) enum Call {
    /// Every open order, then the own row of one that is not among them.
    Orders,
    Entry(String),
    /// The stop ApeX makes of an order that filled whole, by its client ID.
    Own(String),
    /// One market's past stops, then all positions.
    History(String),
    /// A symbol's price, before a stop is placed again after one that fired.
    Price(String),
    Positions,
    Place,
    /// A separate stop: ApeX's `PENDING` answer does not prove that it rests.
    Placed(String),
    /// A separate stop's cancel and its proof.
    Drop(String),
    Dropped(String),
    /// The entry's cancel, then how it ended.
    Clear(String),
    Ended(String),
    /// After a read that never answered only another read may follow.
    Reach(String),
}
impl Call {
    pub(super) fn reads(&self) -> bool {
        !matches!(self, Self::Place | Self::Drop(_) | Self::Clear(_))
    }
    pub(super) fn cancels(&self) -> Option<&String> {
        match self {
            Self::Drop(id) | Self::Clear(id) => Some(id),
            _ => None,
        }
    }
    /// The read that proves a cancel.
    fn proof(&self) -> Option<Self> {
        match self {
            Self::Drop(id) => Some(Self::Dropped(id.clone())),
            Self::Clear(id) => Some(Self::Ended(id.clone())),
            _ => None,
        }
    }
    /// How often it is read before it counts as unanswered, and the pause between.
    fn patience(&self) -> (u32, u32) {
        match self {
            Self::Placed(_) | Self::Dropped(_) | Self::Ended(_) | Self::Own(..) => {
                (CONFIRM_POLLS, CONFIRM_MS)
            }
            Self::Price(_) => (3, READ_MS),
            _ => (10, READ_MS),
        }
    }
    fn step(self) -> Step {
        let request = match &self {
            Self::Orders => sign::Request::get("/v3/open-orders", vec![]),
            Self::Positions => sign::Request::get("/v3/account", vec![]),
            Self::History(market) => sign::Request::get(
                "/v3/history-orders",
                vec![
                    pair("symbol", market.clone()),
                    pair("limit", PAGE.to_string()),
                ],
            ),
            // The one call here that takes the symbol without its dash.
            Self::Price(symbol) => {
                sign::Request::get("/v3/ticker", vec![pair("symbol", symbol.clone())])
            }
            Self::Own(client) => sign::Request::get(
                "/v3/order-by-client-order-id",
                vec![pair("id", client.clone())],
            ),
            Self::Drop(id) | Self::Clear(id) => {
                sign::Request::form("/v3/delete-order", vec![pair("id", id.clone())])
            }
            Self::Entry(id)
            | Self::Placed(id)
            | Self::Dropped(id)
            | Self::Ended(id)
            | Self::Reach(id) => sign::Request::get("/v3/order", vec![pair("id", id.clone())]),
            Self::Place => unreachable!("a placement brings its own request"),
        };
        Step::Write(request, Accepted::Part(self), vec![], vec![])
    }
}

/// What a command still has to do about filled parts.
pub(super) struct FilledPart {
    plan: Cover,
    /// Reads to make before anything is decided.
    reads: VecDeque<Call>,
    judged: bool,
    /// Every open order as just listed, with attached legs as rows of their own.
    listed: Vec<Order>,
    /// Entries that list lacks and that have ended, and whether each filled whole.
    over: Vec<(Order, bool)>,
    /// The stops ApeX made of them, and the client ID each order's has once it filled whole.
    own: Vec<Guard>,
    own_ids: HashMap<String, String>,
    /// The attached stops' trigger sources, by entry.
    sources: HashMap<String, Option<StopTriggerType>>,
    /// When the read now out was first asked for, and how often it was.
    asked: f64,
    tries: u32,
    /// When the present phase began: judging, placing or cancelling.
    began: f64,
    /// The stop going out now. Inside a cancel the engine lets nothing else be placed.
    pub(super) sends: Option<Order>,
    placed: Option<String>,
    dropping: VecDeque<String>,
    /// ApeX refused the entry's cancel: the order is read once before this is told.
    refused: Option<VenueError>,
}
impl FilledPart {
    fn new(purpose: Purpose, entries: Vec<Order>, named: &[String]) -> Box<Self> {
        let targets = named.iter().map(|id| (id.clone(), None)).collect();
        Box::new(Self {
            plan: Cover::new(RULES, purpose, entries, targets),
            reads: VecDeque::from([Call::Orders]),
            judged: false,
            listed: vec![],
            over: vec![],
            own: vec![],
            own_ids: HashMap::new(),
            sources: HashMap::new(),
            asked: 0.0,
            tries: 0,
            began: f64::INFINITY,
            sends: None,
            placed: None,
            dropping: VecDeque::new(),
            refused: None,
        })
    }
    pub(super) fn names(&self, entry: &str) -> bool {
        self.plan.names(entry)
            || (self.plan.now.as_ref()).is_some_and(|part| part.entry.id == entry)
            || self.plan.entries.iter().any(|order| order.id == entry)
            || self.plan.judged.iter().any(|part| part.entry.id == entry)
    }
    /// What the trader is told if the call going out now is lost.
    pub(super) fn if_lost(&self) -> Option<String> {
        self.plan.if_lost()
    }
    pub(super) fn note_cancelled(&mut self, order: &Order) {
        self.plan.note_cancelled(order);
    }
    fn read_orders(&mut self, cx: &Cx<'_, Pending>, body: &str) -> bool {
        #[derive(Deserialize)]
        struct Listed<'a> {
            #[serde(borrow)]
            data: Rows<OrderRow<'a>>,
        }
        let Ok(list) = serde_json::from_str::<Listed<'_>>(body) else {
            return false;
        };
        let mut whole = list.data.skipped.is_empty();
        for row in list.data.iter() {
            self.note_own(row);
            match crate::account::map_order(cx.store, row, cx.now) {
                Ok(rows) => self.listed.extend(rows),
                Err(_) => whole = false,
            }
        }
        self.plan.list = Looked::list(self.asked, !whole);
        // An order can be missing for a moment: only its own row says that it has ended.
        for entry in &self.plan.entries {
            if !self.listed.iter().any(|order| order.id == entry.id) {
                self.reads.push_back(Call::Entry(entry.id.clone()));
            }
        }
        true
    }
    fn read_price(&mut self, symbol: &str, body: &str) -> bool {
        use safe_cex_engine::de::optional_number_or_blank as number;
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Ticker<'a> {
            #[serde(borrow)]
            symbol: std::borrow::Cow<'a, str>,
            #[serde(default, deserialize_with = "number")]
            mark_price: Option<f64>,
            #[serde(default, deserialize_with = "number")]
            last_price: Option<f64>,
        }
        #[derive(Deserialize)]
        struct Answer<'a> {
            #[serde(borrow)]
            data: Vec<Ticker<'a>>,
        }
        let rows = serde_json::from_str::<Answer<'_>>(body).map(|answer| answer.data);
        let rows = rows.unwrap_or_default();
        let price = (rows.iter().find(|row| row.symbol == symbol)).and_then(|row| {
            let prices = [row.mark_price, row.last_price];
            prices.into_iter().flatten().find(|price| *price > 0.0)
        });
        if price.is_some() {
            self.plan.price(price, self.asked);
        }
        price.is_some()
    }
    fn read_entry(&mut self, cx: &Cx<'_, Pending>, id: &str, body: &str) -> bool {
        let Some(row) = one(body).filter(|row| row.id == id) else {
            return false;
        };
        let Ok(mut rows) = crate::account::map_order(cx.store, &row, cx.now) else {
            return false;
        };
        if rows.is_empty() {
            return false;
        }
        self.note_own(&row);
        let whole = row.status == "FILLED";
        if whole || matches!(row.status.as_ref(), "CANCELED" | "EXPIRED") {
            self.over.push((rows.swap_remove(0), whole));
            if let Some(client) = self.own_ids.get(id).filter(|_| whole && self.plan.keeps()) {
                (self.reads).push_back(Call::Own(client.clone()));
            }
        } else {
            self.listed.extend(rows);
        }
        true
    }
    fn note_own(&mut self, row: &OrderRow<'_>) {
        if let [Some(client), _] = crate::account::row_leg_clients(row) {
            self.own_ids.insert(row.id.clone(), client);
        }
    }
    fn entry_id(&self) -> String {
        let part = self.plan.now.as_ref().map(|part| part.entry.id.clone());
        part.unwrap_or_default()
    }
}

/// What is remembered between commands.
#[derive(Default)]
pub(super) struct Memory {
    stops: Stops,
    /// Orders whose filled part a command looked after, or the trader gave up, or was told about.
    settled: HashSet<String>,
    /// The last `Keep` stepped aside for another command; the next one goes through.
    yielded: bool,
}
impl Memory {
    /// Whether this is the first time.
    pub(super) fn settle(&mut self, entry: &str) -> bool {
        if self.settled.len() >= SETTLED_KEPT {
            self.settled.clear();
        }
        self.settled.insert(entry.to_owned())
    }
}

/// A new client ID that ties a separate stop to its entry, for every client that reads it.
pub(super) fn tied_id(
    cx: &Cx<'_, Pending>,
    entry: &str,
    issued: &mut HashSet<String>,
) -> Result<String, String> {
    let id = RULES.tied(untied_id(cx, issued)?, entry);
    issued.insert(id.clone());
    Ok(id)
}
/// Its account part is room for the entry's mark.
fn untied_id(cx: &Cx<'_, Pending>, issued: &mut HashSet<String>) -> Result<String, String> {
    generated_id(cx, "0000000000", cx.now, issued)
}
/// Whether `order` is a resting separate stop for this entry.
pub(super) fn is_separate_stop(order: &Order, entry: &str) -> bool {
    order.kind == OrderType::StopLoss
        && order.status == OrderStatus::Open
        && RULES.marks(order.client_order_id.as_deref(), entry)
}
pub(super) fn rests(row: &OrderRow<'_>) -> bool {
    matches!(row.status.as_ref(), "OPEN" | "UNTRIGGERED")
}
/// ApeX's answer about one order; an unknown one has an empty ID.
pub(super) fn one(body: &str) -> Option<OrderRow<'_>> {
    let envelope = serde_json::from_str::<OrderEnvelope<'_>>(body).ok()?;
    envelope.data.filter(|row| !row.id.is_empty())
}
fn tell(cx: &mut Cx<'_, Pending>, plan: &mut Cover) {
    for (level, text) in plan.take_said() {
        cx.notice(level, code::ORDER_PARTIALLY_FILLED, text);
    }
}
/// How a stop ended; `None` while it has not.
pub(super) fn end(row: &OrderRow<'_>) -> Option<End> {
    let filled = row.cum_success_fill_size.unwrap_or(0.0);
    let fired = Some(End::Fired {
        closed: Some(filled),
    });
    match row.status.as_ref() {
        // One nobody took back: it ran out, or fired and found nobody to trade with.
        "FILLED" | "EXPIRED" => fired,
        "CANCELED" if filled > 0.0 || row.cancel_reason == "COULD_NOT_FILL" => fired,
        "CANCELED" => Some(End::Cancelled),
        _ => None,
    }
}
fn past(row: &OrderRow<'_>) -> Option<Past> {
    let tag = match row.client_order_id.as_ref() {
        "" => row.client_id.as_ref(),
        client => client,
    };
    Some(Past {
        tag: (!tag.is_empty()).then(|| tag.to_owned())?,
        size: row.size?,
        end: end(row),
    })
}

impl Trading {
    /// Separate stops placed for this entry outside an edit, as the edit's own. Returns how many found no room.
    pub(super) fn adopt(&mut self, store: &safe_cex_engine::Store, entry: &str) -> usize {
        let mut left_out = 0;
        for stop in store
            .orders()
            .iter()
            .filter(|stop| is_separate_stop(stop, entry))
        {
            let base = store.market(&stop.symbol).map(|market| market.base.clone());
            let adopted = self.adopt_stop(stop, entry, base.unwrap_or_default());
            left_out += usize::from(!adopted);
        }
        left_out
    }
    /// Whether the command being carried out looks after this order's filled part.
    pub(crate) fn is_covering(&self, entry: &str) -> bool {
        let part = self.active.as_ref().and_then(|job| job.part.as_ref());
        part.is_some_and(|part| part.names(entry))
    }
}

impl ApexOmni {
    /// What gives a waiting order's filled part its stop. An order no longer stored counts while
    /// separate stops for it still rest. `None` when neither can be.
    pub(super) fn keep_part(&self, cx: &Cx<'_, Pending>, id: &str) -> Option<Box<FilledPart>> {
        let store = &*cx.store;
        let entry = match store.order(id) {
            Some(order) => {
                (order.kind == OrderType::Limit && !order.reduce_only).then(|| order.clone())
            }
            None => (store.orders().iter())
                .find(|stop| is_separate_stop(stop, id))
                .map(|stop| {
                    let (id, symbol) = (id.to_owned(), stop.symbol.clone());
                    CancelOrderRef { id, symbol }.limit_stand_in()
                }),
        }?;
        Some(FilledPart::new(Purpose::Keep, vec![entry], &[]))
    }

    /// Whether cancelling this order could leave a filled part without its stop. A trader who names the attached
    /// stop gave it up.
    fn needs_part(cx: &Cx<'_, Pending>, id: &str, named: &[String]) -> Option<Order> {
        let store = &*cx.store;
        let leg = format!("{id}__stop_loss");
        let entry = store.order(id)?;
        let loaded = store.loaded();
        (entry.kind == OrderType::Limit
            && !entry.reduce_only
            && store.order(&leg).is_some()
            && !named.contains(&leg)
            && (entry.filled > 0.0 || !loaded.orders || loaded.orders_stale))
            .then(|| entry.clone())
    }

    /// The cancels of `named`, those that can go at once first.
    pub(super) fn plan_cancels(
        &mut self,
        cx: &Cx<'_, Pending>,
        named: &[String],
        without_stop: bool,
    ) -> (Vec<Step>, Option<Box<FilledPart>>) {
        let mut unique = HashSet::new();
        let (mut plain, mut entries) = (vec![], vec![]);
        for id in named.iter().map(|id| parent_id(id)) {
            if unique.insert(id) {
                if without_stop || named.contains(&format!("{id}__stop_loss")) {
                    self.trading.memory.settle(id);
                }
                match Self::needs_part(cx, id, named).filter(|_| !without_stop) {
                    Some(entry) => entries.push(entry),
                    None => plain.push(id),
                }
            }
        }
        let part = (!entries.is_empty()).then(|| FilledPart::new(Purpose::Cancel, entries, named));
        let mut steps = vec![];
        for (at, id) in plain.into_iter().enumerate() {
            if part.is_none() && at > 0 && at % 10 == 0 {
                steps.push(Step::Delay);
            }
            steps.push(cancel_step(id));
        }
        (steps, part)
    }

    /// The next calls of a command whose last one is settled; none when it is done.
    pub(super) fn part_steps(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        job: &mut Job,
    ) -> Result<(), VenueError> {
        while job.steps.is_empty() {
            let Some(part) = job.part.as_mut() else {
                return Ok(());
            };
            (part.tries, part.asked) = (0, cx.now);
            if part.plan.stage != Stage::Judging || part.began > cx.now {
                part.began = cx.now;
            }
            if let Some(id) = part.dropping.pop_front() {
                job.steps.push_back(Call::Drop(id).step());
                return Ok(());
            }
            if part.plan.stage == Stage::Judging {
                let stops = &self.trading.memory.stops;
                if part.reads.front() == Some(&Call::Positions)
                    && let Some(symbol) = part.plan.wants_price(stops, cx.store, cx.now)
                {
                    part.reads.push_front(Call::Price(symbol));
                }
                if let Some(call) = part.reads.front().cloned() {
                    job.steps.push_back(call.step());
                    return Ok(());
                }
                let plain = part.plan.end_judging();
                tell(cx, &mut part.plan);
                job.steps
                    .extend(plain.iter().map(|order| cancel_step(&order.id)));
                continue;
            }
            let stops = &mut self.trading.memory.stops;
            let next = part.plan.next(cx.store, stops, cx.now, |_| {
                untied_id(cx, &mut HashSet::new())
            });
            tell(cx, &mut part.plan);
            match next {
                Next::Done | Next::Move(..) => return Ok(()),
                Next::Held(error) => return Err(error),
                Next::Drop(ids) => part.dropping.extend(ids),
                Next::Clear(entry) => job.steps.push_back(Call::Clear(entry.id).step()),
                Next::Place(stop) => self.place_part(cx, job, *stop)?,
            }
        }
        Ok(())
    }

    fn place_part(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        job: &mut Job,
        stop: PlaceOrderOpts,
    ) -> Result<(), VenueError> {
        let market = cx.store.market(&stop.symbol);
        let too_small = market.is_some_and(|market| stop.amount < market.limits.amount.min);
        let (id, symbol) = (String::new(), stop.symbol.clone());
        let sends = Order {
            kind: stop.kind,
            side: stop.side,
            amount: stop.amount,
            reduce_only: stop.reduce_only == Some(true),
            ..CancelOrderRef { id, symbol }.limit_stand_in()
        };
        match self.stop_step(cx, job, stop) {
            Ok(step) => {
                job.part
                    .iter_mut()
                    .for_each(|part| part.sends = Some(sends.clone()));
                job.steps.push_back(step);
                Ok(())
            }
            Err(error) => {
                let proof = Proof {
                    definite: true,
                    too_small,
                    unconfirmed: false,
                };
                self.part_failed(cx, job, not_sent(error), proof)
            }
        }
    }
    /// The separate stop keeps the attached one's trigger source, and fills through a gap as the stop ApeX makes
    /// of a whole fill does.
    fn stop_step(
        &self,
        cx: &Cx<'_, Pending>,
        job: &Job,
        mut stop: PlaceOrderOpts,
    ) -> Result<Step, String> {
        let market = (cx.store.market(&stop.symbol)).ok_or("ApeX Omni market not found")?;
        let client = stop.client_order_id.take();
        let part = job.part.as_ref().and_then(|part| {
            let entry = &part.plan.now.as_ref()?.entry;
            part.sources.get(&entry.id).copied()
        });
        stop.sl_trigger_type = part.flatten();
        stop.trigger_price = stop.price;
        stop.time_in_force = Some(TimeInForce::ImmediateOrCancel);
        validate(std::slice::from_ref(&stop), cx)?;
        if lots(&stop, market)?.len() > 1 {
            return Err("it is larger than one ApeX order can be".into());
        }
        stop.client_order_id = client;
        let mut steps = self.prepare_order(cx, &stop, &mut HashSet::new(), true)?;
        match steps.pop() {
            Some(Step::Write(request, _, receipts, contracts)) => Ok(Step::Write(
                request,
                Accepted::Part(Call::Place),
                receipts,
                contracts,
            )),
            _ => Err("ApeX Omni could not prepare the stop".into()),
        }
    }

    /// A call of this command failed. `Err` ends it with everything the trader is owed.
    fn part_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        job: &mut Job,
        error: VenueError,
        proof: Proof,
    ) -> Result<(), VenueError> {
        let Some(part) = job.part.as_mut() else {
            return Err(error);
        };
        let stops = &mut self.trading.memory.stops;
        let failed = part.plan.failed(error, proof, Some(cx.store), stops);
        tell(cx, &mut part.plan);
        match failed {
            Failed::End(error) => Err(error),
            Failed::Cancel(entry) => {
                job.steps.push_back(Call::Clear(entry.id).step());
                Ok(())
            }
            Failed::GoOn => Ok(()),
        }
    }
    /// A write failed. What is unknown is never sent again.
    pub(super) fn part_write_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        delivery: &Request,
        error: VenueError,
        unknown: bool,
    ) {
        if unknown {
            self.emit_native_unknown(cx, delivery, &error, false);
        }
        // Without an answer the engine has settled the call itself.
        let answered = !unknown && error.outcome != Some(Outcome::NotSent);
        let Some(mut job) = self.trading.active.take() else {
            return;
        };
        let proof = Proof {
            definite: !unknown,
            ..Proof::default()
        };
        let went = self.part_failed(cx, &mut job, error, proof);
        self.part_go_on(cx, delivery, job, went, answered, None);
    }
    /// ApeX refused to cancel the entry or a separate stop, which can mean that it has just ended.
    pub(super) fn part_cancel_refused(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        delivery: &Request,
        call: &Call,
        error: &VenueError,
    ) {
        let Some(mut job) = self.trading.active.take() else {
            return;
        };
        if let Some(part) = job.part.as_mut() {
            part.refused = Some(error.clone());
            part.tries = 0;
        }
        job.steps.extend(call.proof().map(Call::step));
        self.part_go_on(cx, delivery, job, Ok(()), true, None);
    }

    /// ApeX took a write of this command; `placed` is a new stop's ID.
    pub(super) fn part_written(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        delivery: &Request,
        call: &Call,
        placed: Option<String>,
    ) {
        if let Some(id) = call.cancels() {
            self.note_cancel(cx, std::slice::from_ref(id));
        }
        let Some(mut job) = self.trading.active.take() else {
            return;
        };
        if let Some(part) = job.part.as_mut() {
            part.tries = 0;
            if let Some(id) = &placed {
                part.placed = Some(id.clone());
                if part.plan.keeps() {
                    job.ids.push(id.clone());
                }
            }
            if let Call::Clear(id) = call {
                if let Some(entry) = part.plan.now.as_ref().map(|now| now.entry.clone()) {
                    part.plan.note_cancelled(&entry);
                }
                part.plan.stage = Stage::Closing;
                self.trading.memory.settle(id);
            }
            let proof = placed.map(Call::Placed).or_else(|| call.proof());
            job.steps.extend(proof.map(Call::step));
        }
        self.part_go_on(cx, delivery, job, Ok(()), true, None);
    }

    /// An order that needed no stop is cancelled.
    pub(super) fn part_continue(&mut self, cx: &mut Cx<'_, Pending>, delivery: &Request) {
        if let Some(job) = self.trading.active.take() {
            self.part_go_on(cx, delivery, job, Ok(()), true, None);
        }
    }

    /// The answer to a read; `None` when none came.
    pub(super) fn part_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        delivery: &Request,
        call: &Call,
        response: Option<Response<'_>>,
    ) {
        let Some(mut job) = self.trading.active.take() else {
            return;
        };
        let answered = response.is_some();
        let body = (response.as_ref())
            .filter(|response| (200..300).contains(&response.status))
            .map(|response| response.body);
        let (limit, pause) = call.patience();
        if let Some(part) = job.part.as_mut() {
            // A call that fails outright can take its whole time limit.
            part.tries += if answered { 1 } else { limit.div_ceil(3) };
        }
        let last = (job.part.as_ref())
            .is_none_or(|part| part.tries >= limit || cx.now - part.began > PHASE_MS);
        let read = match body {
            Some(body) => self.part_read(cx, &mut job, call, body, last),
            None => Ok(false),
        };
        let (went, again) = match read {
            Ok(true) => {
                job.part.iter_mut().for_each(|part| part.tries = 0);
                (Ok(()), None)
            }
            Ok(false) if !last => {
                // A price is as old as the try that brought it.
                if let (Call::Price(_), Some(part)) = (call, job.part.as_mut()) {
                    part.asked = cx.now;
                }
                job.steps.push_front(call.clone().step());
                (Ok(()), Some(pause))
            }
            Ok(false) => (self.part_unread(cx, &mut job, call), None),
            Err(error) => (Err(error), None),
        };
        if let Some(part) = job.part.as_mut() {
            tell(cx, &mut part.plan);
        }
        let (went, again) = match self.steps_aside(&job) {
            true => (Err(not_sent("Another command went first")), None),
            false => (went, again),
        };
        self.part_go_on(cx, delivery, job, went, answered, again);
    }

    /// Nobody waits for a `Keep`, which is asked for again, so while nothing is written yet what the trader sends
    /// goes first. Not twice in a row, or a busy account would never get its stop.
    fn steps_aside(&mut self, job: &Job) -> bool {
        let part = job.part.as_ref();
        let waits = part.is_some_and(|p| p.plan.keeps() && p.plan.stage == Stage::Judging);
        if !waits || self.trading.queue.is_empty() {
            return false;
        }
        self.trading.memory.yielded = !self.trading.memory.yielded;
        self.trading.memory.yielded
    }

    /// Takes one answer in. `Ok(false)` asks again, unless this was the `last` try.
    fn part_read(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        job: &mut Job,
        call: &Call,
        body: &str,
        last: bool,
    ) -> Result<bool, VenueError> {
        let Some(part) = job.part.as_mut() else {
            return Ok(true);
        };
        let judging = part.plan.stage == Stage::Judging;
        let settled = match call {
            Call::Orders => part.read_orders(cx, body),
            Call::Entry(id) => part.read_entry(cx, id, body),
            Call::Own(client) if judging => {
                let entry = part.own_ids.iter().find(|(_, own)| *own == client);
                let own = entry.and_then(|(entry, _)| own_guard(entry, body));
                part.own.extend(own);
                true
            }
            Call::History(_) => self.read_history(cx, part, body),
            Call::Price(symbol) => part.read_price(symbol, body),
            Call::Positions => self.read_held(cx, part, body, last),
            Call::Own(..) => {
                let Some(id) = own_guard("", body).and(part.placed.clone()) else {
                    return Ok(false);
                };
                part.plan.whole(true);
                part.dropping.push_back(id);
                return Ok(true);
            }
            Call::Placed(_) => return self.read_placed(cx, job, body),
            Call::Dropped(_) => {
                let gone = one(body).is_some_and(|row| {
                    matches!(row.status.as_ref(), "CANCELED" | "EXPIRED" | "FILLED")
                });
                part.refused = part.refused.take().filter(|_| !gone);
                return Ok(gone);
            }
            Call::Ended(_) => return self.read_ended(cx, job, body),
            Call::Reach(_) => return Ok(true),
            Call::Place | Call::Drop(_) | Call::Clear(_) => return Ok(true),
        };
        if settled {
            part.reads.retain(|read| read != call);
            self.judge_parts(cx, part);
        }
        Ok(settled)
    }
    /// A read was never answered.
    fn part_unread(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        job: &mut Job,
        call: &Call,
    ) -> Result<(), VenueError> {
        let Some(part) = job.part.as_mut() else {
            return Ok(());
        };
        match call {
            // Without it a stop placed before a restart can be doubled, which beats none.
            Call::History(_) => part.reads.retain(|read| read != call),
            Call::Price(_) => {
                part.reads.retain(|read| read != call);
                part.plan.price(None, part.asked);
            }
            Call::Own(..) if part.plan.stage == Stage::Judging => {
                part.reads.retain(|read| read != call);
                self.judge_parts(cx, part);
            }
            Call::Own(..) => part.plan.end_unread(true, GONE_ORDER_TEXT),
            Call::Placed(id) => {
                return Err(part
                    .plan
                    .unconfirmed()
                    .partial_ids(std::slice::from_ref(id)));
            }
            Call::Ended(_) => match part.refused.take() {
                Some(error) => {
                    let proof = Proof {
                        definite: true,
                        ..Proof::default()
                    };
                    return self.part_failed(cx, job, error, proof);
                }
                None => part.plan.end_unread(false, GONE_ORDER_TEXT),
            },
            Call::Dropped(_) => {
                let refused = part.refused.take();
                let proof = Proof {
                    definite: refused.is_some(),
                    ..Proof::default()
                };
                let lost = || unknown(safe_cex_engine::UNKNOWN_OUTCOME_TEXT);
                return self.part_failed(cx, job, refused.unwrap_or_else(lost), proof);
            }
            Call::Reach(_) => {
                let mut error = not_sent("ApeX couldn’t be reached").kind(ErrorKind::Network);
                error.presents = true;
                // The write that waited for it was never sent.
                job.steps.clear();
                let proof = Proof {
                    definite: true,
                    ..Proof::default()
                };
                return self.part_failed(cx, job, error, proof);
            }
            _ => {
                part.reads.clear();
                part.plan.unread();
            }
        }
        Ok(())
    }

    /// How one of ours that is gone ended, so none the trader took back is put back.
    fn read_history(&mut self, cx: &Cx<'_, Pending>, part: &mut FilledPart, body: &str) -> bool {
        #[derive(Deserialize)]
        struct Page<'a> {
            #[serde(borrow)]
            orders: Rows<OrderRow<'a>>,
        }
        let Ok(envelope) = serde_json::from_str::<crate::private_wire::Envelope<'_>>(body) else {
            return false;
        };
        let data = envelope.data.get();
        let rows = serde_json::from_str::<Page<'_>>(data).map(|page| page.orders);
        let Ok(rows) = rows.or_else(|_| serde_json::from_str::<Rows<OrderRow<'_>>>(data)) else {
            return false;
        };
        let stops = rows.iter().filter(|row| row.kind.starts_with("STOP_"));
        let over: Vec<_> = stops.filter_map(past).collect();
        let times = rows
            .iter()
            .map(|row| (row.created_at).map_or(0.0, crate::account::execution_milliseconds));
        let full = rows.len() + rows.skipped.len() >= PAGE || !rows.skipped.is_empty();
        let looked = Looked::past(part.asked, full, times);
        let stops = &mut self.trading.memory.stops;
        part.plan.history(&over, looked, stops, cx.now);
        true
    }
    /// How much of each filled part is still held. A position can trail a fill the stream has just told.
    fn read_held(
        &mut self,
        cx: &Cx<'_, Pending>,
        part: &mut FilledPart,
        body: &str,
        last: bool,
    ) -> bool {
        let mut held = vec![];
        for judged in &part.plan.judged {
            let entry = &judged.entry;
            let Some(market) = cx.store.market(&entry.symbol) else {
                return false;
            };
            let (side, opens) = match entry.side {
                OrderSide::Buy => ("LONG", PositionSide::Long),
                OrderSide::Sell => ("SHORT", PositionSide::Short),
            };
            let Some(read) = separate::held_of(body, &market.id, side) else {
                return false;
            };
            let shown = cx.store.positions().iter();
            let shown = shown
                .filter(|p| p.symbol == entry.symbol && p.side == opens)
                .fold(0.0, |sum, p| sum + p.contracts.abs());
            let behind = read.max(shown) < judged.filled;
            if behind && !last && self.account.changed_lately(&entry.id, cx.now) {
                return false;
            }
            held.push((read, market.precision.amount));
        }
        for (judged, (read, step)) in std::mem::take(&mut part.plan.judged).into_iter().zip(held) {
            let stops = &mut self.trading.memory.stops;
            part.plan
                .measure(judged, read, cx.store, step, stops, cx.now);
        }
        true
    }

    /// The working reduce-only stops that close `entry`'s side. The stream alone shows those ApeX made itself.
    fn guards(&self, cx: &Cx<'_, Pending>, part: &FilledPart, entry: &Order) -> Vec<Guard> {
        let made = cx.store.orders().iter();
        let made = made.filter(|order| {
            self.account.is_position_leg(&order.id)
                && !part.listed.iter().any(|listed| listed.id == order.id)
        });
        let working = part.listed.iter().chain(made).filter(|stop| {
            stop.kind == OrderType::StopLoss
                && stop.status == OrderStatus::Open
                && stop.parent_id.is_none()
                && stop.reduce_only
                && stop.symbol == entry.symbol
                && stop.side != entry.side
        });
        let mut guards: Vec<_> = working
            .map(|stop| Guard {
                id: stop.id.clone(),
                tag: stop.client_order_id.clone(),
                price: Some(stop.price),
                size: stop.remaining,
                auto: true,
                from: None,
            })
            .collect();
        for own in part
            .own
            .iter()
            .filter(|own| own.from.as_ref() == Some(&entry.id))
        {
            guards.retain(|guard| guard.id != own.id);
            guards.push(Guard {
                id: own.id.clone(),
                tag: None,
                price: own.price,
                size: own.size,
                auto: true,
                from: own.from.clone(),
            });
        }
        guards
    }
    /// Once every order is read: which of them have a filled part to look after.
    fn judge_parts(&mut self, cx: &Cx<'_, Pending>, part: &mut FilledPart) {
        if part.judged || !part.reads.is_empty() {
            return;
        }
        part.judged = true;
        for entry in std::mem::take(&mut part.plan.entries) {
            let over = part.over.iter().position(|(order, _)| order.id == entry.id);
            if let Some((ended, whole)) = over.map(|at| part.over.swap_remove(at)) {
                let guards = self.guards(cx, part, &ended);
                if !part.plan.keeps() {
                    part.plan.plain(entry);
                } else if whole {
                    let stops = &mut self.trading.memory.stops;
                    part.plan.filled_whole(ended, guards, stops);
                } else {
                    let filled = ended.filled;
                    part.plan.ended(ended, filled, guards);
                }
                continue;
            }
            let listed = |id: &str| part.listed.iter().find(|order| order.id == id);
            let Some(mut live) = listed(&entry.id).cloned() else {
                part.plan.plain(entry);
                continue;
            };
            // The stream can be ahead of a read.
            if let Some(seen) = cx.store.order(&live.id) {
                live.filled = live.filled.max(seen.filled);
            }
            let stop = listed(&format!("{}__stop_loss", live.id)).cloned();
            let attached = stop.map(|stop| {
                part.sources.insert(live.id.clone(), stop.trigger_type);
                Attached {
                    id: stop.id,
                    price: stop.price,
                    tag: None,
                    auto: true,
                    take_profit: listed(&format!("{}__take_profit", live.id)).is_some(),
                }
            });
            let guards = self.guards(cx, part, &live);
            let filled = (live.filled, live.amount);
            part.plan.judge(live, filled, attached, guards);
        }
        let Some(judged) = part.plan.judged.first() else {
            return;
        };
        let market = (cx.store.market(&judged.entry.symbol)).map(|market| market.id.clone());
        if part.plan.wants_history(&self.trading.memory.stops, cx.now) {
            part.reads.extend(market.map(Call::History));
        }
        part.reads.push_back(Call::Positions);
    }

    fn read_placed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        job: &mut Job,
        body: &str,
    ) -> Result<bool, VenueError> {
        let (Some(row), Some(part)) = (one(body), job.part.as_mut()) else {
            return Ok(false);
        };
        match row.status.as_ref() {
            // One that fired at once has closed its part.
            "OPEN" | "UNTRIGGERED" | "FILLED" => {
                if part.plan.stage == Stage::Placing {
                    let stops = &mut self.trading.memory.stops;
                    let entry = part.plan.shown(cx.store, stops);
                    (job.steps).extend(entry.map(|entry| Call::Clear(entry.id).step()));
                }
                Ok(true)
            }
            "CANCELED" | "EXPIRED" => {
                let reason = match row.cancel_reason.as_ref() {
                    "" | "UNKNOWN_ORDER_CANCEL_REASON" => "no reason given",
                    reason => reason,
                };
                let error = VenueError::new(reason)
                    .kind(ErrorKind::Rejected)
                    .outcome(Outcome::Rejected);
                let proof = Proof {
                    definite: true,
                    ..Proof::default()
                };
                let placed = part.placed.take();
                job.ids.retain(|id| Some(id) != placed.as_ref());
                self.part_failed(cx, job, error, proof).map(|()| true)
            }
            _ => Ok(false),
        }
    }
    /// How much the entry had filled when it ended.
    fn read_ended(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        job: &mut Job,
        body: &str,
    ) -> Result<bool, VenueError> {
        let (Some(row), Some(part)) = (one(body), job.part.as_mut()) else {
            return Ok(false);
        };
        let total = match row.status.as_ref() {
            "FILLED" => f64::INFINITY,
            "CANCELED" | "EXPIRED" => row.cum_success_fill_size.unwrap_or(0.0),
            // Refused, and the order stands as before.
            "OPEN" if part.refused.is_some() => {
                self.part_unread(cx, job, &Call::Ended(row.id.clone()))?;
                return Ok(true);
            }
            _ => return Ok(false),
        };
        if part.refused.take().is_some() {
            part.plan.note_gone();
        }
        part.note_own(&row);
        let entry = part.entry_id();
        let symbol = (part.plan.now.as_ref()).map(|now| now.entry.symbol.clone());
        let market = symbol.and_then(|symbol| cx.store.market(&symbol));
        let step = market.map_or(0.0, |market| market.precision.amount);
        let stops = &mut self.trading.memory.stops;
        let closed = part.plan.closed(total, step, stops, cx.now, |_| {
            untied_id(cx, &mut HashSet::new())
        });
        match closed {
            Closed::Whole => match part.own_ids.get(&entry) {
                Some(client) => (job.steps).push_back(Call::Own(client.clone()).step()),
                None => {
                    part.plan.whole(false);
                }
            },
            Closed::Next => {}
            Closed::Place(stop) => self.place_part(cx, job, *stop)?,
        }
        Ok(true)
    }

    /// Sends what follows a settled call, or ends the command.
    pub(super) fn part_go_on(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        delivery: &Request,
        mut job: Job,
        went: Result<(), VenueError>,
        answered: bool,
        again: Option<u32>,
    ) {
        self.trading.waiting = false;
        let went = went.and_then(|()| self.part_steps(cx, &mut job));
        // After a read that never answered only another read may follow.
        let writes = job.steps.is_empty() || job.next_call().operation != Operation::Read;
        let failed_read = !answered && matches!(&delivery.accepted, Accepted::Part(c) if c.reads());
        if went.is_ok() && failed_read && writes {
            if let Some(part) = job.part.as_mut() {
                part.tries = 0;
            }
            let id = job.part.as_ref().map(|part| part.entry_id());
            let id = id.filter(|id| !id.is_empty());
            let id = id.unwrap_or_default();
            job.steps.push_front(Call::Reach(id).step());
        }
        let next = job.next_call();
        let done = job.steps.is_empty();
        let keeps = job.part.as_ref().is_some_and(|part| part.plan.keeps());
        let ids = job.ids.clone();
        self.trading.active = Some(job);
        let (plan, slot, context) = (&delivery.plan, &delivery.slot, &delivery.context);
        let error = match went {
            Err(error) => error,
            Ok(()) if done => {
                let _ = cx.finish_plan_call(plan, slot, context);
                let ids = serde_json::to_string(&ids).unwrap();
                // Every part can have its stop already; a cancel always writes.
                let ended = match keeps {
                    true => cx.done_unwritten_plan(plan, ids),
                    false => cx.done_plan(plan, ids),
                };
                match ended {
                    Ok(()) => return,
                    Err(error) => error.venue_error(),
                }
            }
            Ok(()) => {
                let pause = again.or(failed_read.then_some(CONFIRM_MS));
                let sent = match pause {
                    Some(pause) => cx.continue_serial_plan_after(plan, slot, context, pause, next),
                    None => cx.continue_serial_plan(plan, slot, context, next).map(drop),
                };
                match sent {
                    Ok(()) if pause.is_some() => return,
                    Ok(()) => return self.drive_trading(cx),
                    Err(error) => error.venue_error(),
                }
            }
        };
        if error.outcome == Some(Outcome::Unknown) {
            let _ = cx.inherit_plan_uncertainty(plan);
        }
        if answered {
            let _ = cx.finish_plan_call(plan, slot, context);
        }
        let _ = cx.fail_plan(plan, error);
    }
}

fn cancel_step(id: &str) -> Step {
    Step::Write(
        sign::Request::form("/v3/delete-order", vec![pair("id", id)]),
        Accepted::Cancel(vec![id.to_owned()]),
        vec![],
        vec![],
    )
}
impl ApexOmni {
    /// An order ended after a part fill and took its stop along, and no command of ours looked after
    /// it.
    pub(crate) fn note_cut_order(&mut self, cx: &mut Cx<'_, Pending>, rows: &[Order]) {
        let Some(order) = rows.first() else {
            return;
        };
        let stop = rows.iter().any(|leg| {
            leg.kind == OrderType::StopLoss && leg.parent_id.as_ref() == Some(&order.id)
        });
        if !stop || order.filled <= 0.0 || order.kind != OrderType::Limit || order.reduce_only {
            return;
        }
        if self.trading.is_covering(&order.id) || self.trading.is_editing(&order.id) {
            self.trading.memory.settle(&order.id);
        } else if self.trading.memory.settle(&order.id)
            && let Some(text) = safe_cex_engine::cover::bare_after_cut(
                cx.store,
                &order.id,
                &order.symbol,
                order.side,
                (order.filled, order.amount),
            )
        {
            cx.notice(Level::Warn, code::ORDER_PARTIALLY_FILLED, text);
        }
    }
}
/// The stop ApeX made of `entry`, once it works.
fn own_guard(entry: &str, body: &str) -> Option<Guard> {
    let row = one(body).filter(rests)?;
    Some(Guard {
        id: row.id,
        tag: None,
        price: Some(row.trigger_price?),
        size: row.size?,
        auto: true,
        from: Some(entry.to_owned()),
    })
}
