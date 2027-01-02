use super::{
    KrakenSpot, Pending,
    account::{Kind, order_kind},
};
use safe_cex_engine::beside::{self, Work};
use safe_cex_engine::history::{Completion, HistoryRows};
use safe_cex_engine::request_context::Operation;
use safe_cex_engine::{
    Command, CommandId, Cx, ErrorKind, OrderTurn, Outcome, Query, TimerId, VenueError, model::*,
    num,
};
use serde::Deserialize;
use std::collections::VecDeque;

#[derive(Clone)]
pub enum Step {
    Place {
        params: Vec<(&'static str, String)>,
        receipt: OrderIdentityReceipt,
    },
    Amend {
        id: String,
        native_kind: String,
        params: Vec<(&'static str, String)>,
        /// The row's (price, amount) when sent, and the price and total the amend sets.
        observed: (f64, f64),
        target: (Option<f64>, Option<f64>),
    },
    Cancel {
        id: String,
    },
    /// Every open order on the account; only a nuke asks for it.
    CancelAll,
}
/// A step that was sent, and the command it belongs to.
#[derive(Clone)]
pub struct Write {
    pub command: CommandId,
    pub step: Step,
}
#[derive(Default)]
pub struct Trading {
    queue: VecDeque<Job>,
    /// The jobs under way. A long placement stays here between two of its orders.
    jobs: Vec<Job>,
    /// The next order of a long placement waits for its turn (`order_limit`).
    turn: Option<TimerId>,
    /// The accepted orders' (symbol, id)s whose rows can still be on their way.
    placed: Vec<(String, String)>,
}
impl Trading {
    fn job(&mut self, command: CommandId) -> Option<&mut Job> {
        self.jobs.iter_mut().find(|job| job.command == command)
    }
}
struct Job {
    command: CommandId,
    work: Work,
    /// Its last request has no answer yet.
    waiting: bool,
    steps: VecDeque<Step>,
    ids: Vec<String>,
    cancel: bool,
    /// A cancel of a whole symbol: an order that is already gone is no failure.
    sweep: bool,
    ladder: bool,
    orders: usize,
    /// How many orders were not sent, and why.
    unsent: Option<(usize, &'static str)>,
    deadline: Option<f64>,
    /// A write took effect, so a later failure cannot mean nothing happened.
    effective: bool,
    telemetry_request: Option<safe_cex_engine::RequestId>,
    telemetry_status: Option<u16>,
}
impl Job {
    /// Never sends the steps left.
    fn stop(&mut self, reason: &'static str) {
        if !self.steps.is_empty() {
            self.unsent = Some((self.steps.len(), reason));
            self.steps.clear();
        }
    }
}
#[derive(Deserialize)]
struct Placed {
    txid: Vec<String>,
}
#[derive(Deserialize)]
struct Amended {
    amend_id: String,
}
#[derive(Deserialize)]
struct Canceled {
    count: u32,
}
impl KrakenSpot {
    fn prepare(&self, cx: &Cx<'_, Pending>, o: &PlaceOrderOpts) -> Result<Step, String> {
        if o.client_order_id.is_some() {
            return Err("Kraken Spot does not support caller client order IDs".into());
        }
        if o.trigger_price.is_some() && !o.redundant_protective_trigger() {
            return Err("Kraken Spot triggerPrice must match the stop price".into());
        }
        let m = cx
            .store
            .market(&o.symbol)
            .ok_or("Kraken Spot unknown market")?;
        let pair = self
            .pairs
            .get(&o.symbol)
            .ok_or("Kraken Spot missing REST pair identity")?;
        let amount = num::adjust(o.amount, m.precision.amount);
        if !amount.is_finite() || amount <= 0. || amount < m.limits.amount.min {
            return Err("Kraken Spot invalid quantity".into());
        }
        let kind = match o.kind {
            OrderType::Limit => "limit",
            OrderType::Market => "market",
            OrderType::StopLoss => "stop-loss",
            OrderType::TakeProfit => "take-profit",
            OrderType::TrailingStopLoss => "trailing-stop",
            _ => return Err("Kraken Spot unsupported order type".into()),
        };
        let mut entropy = [0; 16];
        cx.fill_entropy(&mut entropy)
            .map_err(|_| "Kraken Spot client ID entropy unavailable")?;
        let client_id = safe_cex_crypto::hex(&entropy);
        let mut params = vec![
            ("pair", pair.clone()),
            (
                "type",
                if o.side == OrderSide::Buy {
                    "buy"
                } else {
                    "sell"
                }
                .into(),
            ),
            ("ordertype", kind.into()),
            ("volume", num::format(amount)),
            ("cl_ord_id", client_id.clone()),
        ];
        if o.kind != OrderType::Market {
            let input_price = o.price.ok_or("Kraken Spot order requires price")?;
            let price = if o.kind == OrderType::TrailingStopLoss {
                input_price
            } else {
                num::adjust(input_price, m.precision.price)
            };
            if !price.is_finite() || price <= 0. {
                return Err("Kraken Spot invalid price".into());
            }
            let value = if o.kind == OrderType::TrailingStopLoss {
                let ticker = cx
                    .store
                    .ticker(&o.symbol)
                    .ok_or("Kraken Spot trailing stop requires ticker")?;
                if !ticker.last.is_finite() || ticker.last <= 0. {
                    return Err("Kraken Spot trailing stop requires ticker".into());
                }
                let deviation = num::adjust((ticker.last - price).abs(), m.precision.price);
                if !deviation.is_finite() || deviation <= 0. {
                    return Err("Kraken Spot trailing price must differ from last".into());
                }
                format!("+{}", num::format(deviation))
            } else {
                num::format(price)
            };
            params.push(("price", value));
        }
        if o.time_in_force == Some(TimeInForce::PostOnly) {
            params.push(("oflags", "post".into()));
        }
        if o.time_in_force == Some(TimeInForce::ImmediateOrCancel) {
            params.push(("timeinforce", "IOC".into()));
        }
        Ok(Step::Place {
            params,
            receipt: OrderIdentityReceipt {
                symbol: o.symbol.clone(),
                kind: OrderIdentityKind::ClientOrderId,
                identity: client_id,
            },
        })
    }
    fn prepare_batch(
        &self,
        cx: &Cx<'_, Pending>,
        orders: &[PlaceOrderOpts],
    ) -> Result<VecDeque<Step>, String> {
        if orders.iter().any(|o| o.client_order_id.is_some()) {
            return Err("Kraken Spot does not support caller client order IDs".into());
        }
        let mut steps = VecDeque::new();
        for o in orders {
            steps.push_back(self.prepare(cx, o)?);
            // The engine has already refused a limit with legs (`refuses_resting_entry_legs`).
            if o.has_attached_legs() {
                return Err(
                    "Kraken Spot does not support take-profit/stop-loss legs on a market entry; place TP/SL separately"
                        .into(),
                );
            }
        }
        Ok(steps)
    }
    fn amend(
        &self,
        cx: &Cx<'_, Pending>,
        id: &str,
        price: Option<f64>,
        amount: Option<f64>,
    ) -> Result<Step, String> {
        let order = cx
            .store
            .order(id)
            .filter(|o| o.status == OrderStatus::Open)
            .ok_or("Kraken Spot amend requires reconciled open order")?;
        let raw = self
            .account
            .provenance
            .get(id)
            .ok_or("Kraken Spot amend requires reconciled native order type")?;
        if !matches!(&**raw, "limit" | "stop-loss" | "take-profit")
            || order_kind(raw) != Some(order.kind)
            || order.time_in_force == Some(TimeInForce::ImmediateOrCancel)
        {
            return Err("Kraken Spot cannot safely amend this order type".into());
        }
        let m = cx
            .store
            .market(&order.symbol)
            .ok_or("Kraken Spot unknown amend market")?;
        let mut params = vec![("txid", id.into())];
        let mut target = (None, None);
        if let Some(a) = amount {
            let a = num::adjust(a, m.precision.amount);
            if !a.is_finite() || a <= 0. {
                return Err("Kraken Spot amend quantity must be positive".into());
            }
            target.1 = Some(a);
            params.push(("order_qty", num::format(a)));
        }
        if let Some(p) = price {
            let p = num::adjust(p, m.precision.price);
            if !p.is_finite() || p <= 0. {
                return Err("Kraken Spot amend price must be positive".into());
            }
            target.0 = Some(p);
            params.push((
                if raw == "limit" {
                    "limit_price"
                } else {
                    "trigger_price"
                },
                num::format(p),
            ));
            if raw == "limit" && order.time_in_force == Some(TimeInForce::PostOnly) {
                params.push(("post_only", "true".into()));
            }
        }
        if params.len() == 1 {
            return Err("Kraken Spot amend requires quantity or price".into());
        }
        Ok(Step::Amend {
            id: id.into(),
            native_kind: raw.clone(),
            params,
            observed: (order.price, order.amount),
            target,
        })
    }
    fn enqueue(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        work: Work,
        steps: VecDeque<Step>,
        sweep: bool,
    ) {
        self.trading.queue.push_back(Job {
            command,
            waiting: false,
            orders: steps.len(),
            steps,
            ids: vec![],
            cancel: matches!(work.kind, beside::Kind::Cancels | beside::Kind::CancelsAll),
            work,
            sweep,
            ladder: cx.is_ladder(command),
            unsent: None,
            deadline: cx.command_deadline(command),
            effective: false,
            telemetry_request: None,
            telemetry_status: None,
        });
        self.trade_next(cx)
    }
    /// Refuses the queued jobs whose caller stopped waiting, and the long placements a cancel
    /// covers.
    fn refuse_ended(&mut self, cx: &mut Cx<'_, Pending>) {
        self.trading.queue.retain(|job| {
            let error = if job.deadline.is_some_and(|at| cx.now >= at) {
                not_sent("This wasn’t sent because time ran out.").kind(ErrorKind::Timeout)
            } else if let Some(reason) = cx.placement_over(job.command) {
                safe_cex_engine::stopped_early(0, job.orders, job.orders, reason)
            } else {
                return true;
            };
            fail_job(cx, job, error);
            false
        });
    }
    /// The job to send the next request of. What may pass the writes without an answer goes at
    /// once (`beside`); a long placement goes on only when nothing else waits.
    fn next_job(&mut self, cx: &Cx<'_, Pending>) -> Option<usize> {
        let Trading {
            jobs, queue, turn, ..
        } = &mut self.trading;
        if let Some(index) = jobs.iter().position(|job| !job.waiting && !job.ladder) {
            return Some(index);
        }
        for job in jobs.iter_mut() {
            job.work.more = !job.steps.is_empty() && cx.placement_over(job.command).is_none();
        }
        let under_way: Vec<_> = (jobs.iter().filter(|job| job.waiting))
            .map(|job| &job.work)
            .collect();
        let (places, queued): (Vec<_>, Vec<_>) = (queue.iter().enumerate())
            .filter(|(_, job)| !job.ladder)
            .map(|(place, job)| (place, &job.work))
            .unzip();
        let place = match beside::next(&under_way, &queued, cx.store, true) {
            Some(index) => places[index],
            None if !under_way.is_empty() => return None,
            None => match jobs.iter().position(|job| job.ladder) {
                Some(index) => return turn.is_none().then_some(index),
                None => 0,
            },
        };
        jobs.push(queue.remove(place)?);
        Some(jobs.len() - 1)
    }
    fn trade_next(&mut self, cx: &mut Cx<'_, Pending>) {
        loop {
            self.refuse_ended(cx);
            let Some(index) = self.next_job(cx) else {
                return;
            };
            let job = &mut self.trading.jobs[index];
            let command = job.command;
            if !job.steps.is_empty() {
                match cx.order_turn(command) {
                    OrderTurn::Go => {}
                    OrderTurn::Wait(timer) => {
                        self.trading.turn = Some(timer);
                        return;
                    }
                    OrderTurn::Stop(reason) => job.stop(reason),
                }
            }
            let Some(mut step) = job.steps.pop_front() else {
                let job = self.trading.jobs.swap_remove(index);
                if let Some((unsent, reason)) = job.unsent {
                    // Every order it did send was answered.
                    cx.placement_resolved(command);
                    let placed = job.ids.len();
                    let error = safe_cex_engine::stopped_early(placed, job.orders, unsent, reason);
                    fail_job(cx, &job, error.partial_ids(&job.ids));
                } else {
                    cx.done(
                        job.command,
                        if job.cancel {
                            "null".into()
                        } else {
                            serde_json::to_string(&job.ids).unwrap()
                        },
                    );
                }
                continue;
            };
            // A queued edit can become terminal before it is sent.
            if let Step::Amend {
                id, native_kind, ..
            } = &step
                && (self.account.terminal.contains(id)
                    || self.account.provenance.get(id) != Some(native_kind)
                    || !cx.store.order(id).is_some_and(|o| {
                        o.status == OrderStatus::Open
                            && Some(o.kind) == order_kind(native_kind)
                            && o.time_in_force != Some(TimeInForce::ImmediateOrCancel)
                    }))
            {
                self.end_job(
                    cx,
                    command,
                    not_sent("Kraken Spot order closed before amend"),
                );
                continue;
            }
            // A frame landing while the amend waited is older than the amend sent now.
            if let Step::Amend { id, observed, .. } = &mut step
                && let Some(row) = cx.store.order(id)
            {
                *observed = (row.price, row.amount);
            }
            let (path, params) = match &step {
                Step::Place { params, .. } => ("/0/private/AddOrder", params.clone()),
                Step::Amend { params, .. } => ("/0/private/AmendOrder", params.clone()),
                Step::Cancel { id } => ("/0/private/CancelOrder", vec![("txid", id.clone())]),
                Step::CancelAll => ("/0/private/CancelAll", vec![]),
            };
            job.waiting = true;
            if let Step::Place { receipt, .. } = &step {
                cx.command_progress(command, vec![receipt.clone()]);
            }
            self.request_private(cx, path, params, Kind::Trade(Write { command, step }));
        }
    }
    pub(super) fn trade_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) -> bool {
        let due = self.trading.turn == Some(timer);
        if due {
            self.trading.turn = None;
            self.trade_next(cx);
        }
        due
    }
    pub(super) fn trade_response(&mut self, cx: &mut Cx<'_, Pending>, write: Write, text: &str) {
        let Write { command, step } = write;
        let proven = match &step {
            Step::Amend {
                id,
                observed,
                target,
                ..
            } => Some((id.clone(), *observed, *target)),
            _ => None,
        };
        let r = (|| {
            let Some(job) = (self.trading.jobs.iter_mut()).find(|job| job.command == command)
            else {
                return Err(unproven("Kraken Spot unexpected trade reply"));
            };
            job.waiting = false;
            match step {
                Step::Place { receipt, .. } => {
                    let r: Placed = serde_json::from_str(text)
                        .map_err(|_| unproven("Kraken Spot missing placement txids"))?;
                    if r.txid.is_empty() || r.txid.iter().any(String::is_empty) {
                        return Err(unproven("Kraken Spot empty placement txid"));
                    }
                    self.trading.placed.retain(|(_, id)| {
                        cx.store.order(id).is_none() && !self.account.terminal.contains(id)
                    });
                    let own = |id: &String| (receipt.symbol.clone(), id.clone());
                    self.trading.placed.extend(r.txid.iter().map(own));
                    job.ids.extend(r.txid);
                }
                Step::Amend { id, .. } => {
                    let r: Amended = serde_json::from_str(text)
                        .map_err(|_| unproven("Kraken Spot missing amend_id"))?;
                    if r.amend_id.is_empty() {
                        return Err(unproven("Kraken Spot missing amend_id"));
                    }
                    job.ids.push(id);
                }
                Step::Cancel { id } => {
                    let r: Canceled = serde_json::from_str(text)
                        .map_err(|_| unproven("Kraken Spot missing cancel count"))?;
                    if r.count == 0 && !job.sweep {
                        // An explicit answer that nothing was cancelled.
                        return Err(VenueError::new("Kraken Spot order was not canceled")
                            .outcome(Outcome::Rejected));
                    }
                    job.ids.push(id);
                }
                // A count of zero is an answer too: nothing was open.
                Step::CancelAll => {
                    serde_json::from_str::<Canceled>(text)
                        .map_err(|_| unproven("Kraken Spot missing cancel-all count"))?;
                }
            }
            job.effective = true;
            Ok::<_, VenueError>(())
        })();
        match r {
            Ok(()) => {
                if let Some((id, observed, target)) = proven {
                    self.apply_proven_amend(cx, &id, observed, target);
                }
                self.account.revision += 1;
                self.trade_next(cx)
            }
            Err(e) => self.trade_failed(cx, command, e),
        }
    }
    pub(super) fn note_trade_request(
        &mut self,
        command: CommandId,
        request: safe_cex_engine::RequestId,
    ) {
        if let Some(job) = self.trading.job(command) {
            job.telemetry_request = Some(request);
            job.telemetry_status = None;
        }
    }
    pub(super) fn note_trade_status(&mut self, command: CommandId, status: u16) {
        if let Some(job) = self.trading.job(command) {
            job.telemetry_status = Some(status);
        }
    }
    pub(super) fn trade_refused(&mut self, cx: &mut Cx<'_, Pending>, command: CommandId) {
        if self.trading.job(command).is_some_and(|job| !job.effective) {
            cx.placement_resolved(command);
        }
    }
    /// Whether a write that Kraken refused for its signature or nonce is signed and sent once more.
    /// Writes sent close together can arrive in another order than their nonces. An opening is not
    /// sent again for that, nor after the trader cancelled everything.
    pub(super) fn signs_again(
        &mut self,
        cx: &Cx<'_, Pending>,
        command: CommandId,
        code: Option<&str>,
    ) -> bool {
        let closes =
            (self.trading.job(command)).is_some_and(|job| job.work.kind != beside::Kind::Ordinary);
        match code {
            Some("EAPI:Invalid signature") => cx.placement_dropped(command).is_none(),
            Some("EAPI:Invalid nonce") => closes && cx.placement_dropped(command).is_none(),
            _ => false,
        }
    }
    /// A symbol's cancel goes on past an order Kraken says is already gone.
    pub(super) fn sweep_goes_on(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        error: &VenueError,
    ) -> bool {
        let gone = error.outcome == Some(Outcome::Rejected)
            && error.venue_code.as_deref() == Some("EOrder:Unknown order");
        let Some(job) = self.trading.job(command).filter(|job| gone && job.sweep) else {
            return false;
        };
        job.waiting = false;
        self.trade_next(cx);
        true
    }
    /// A cancel of one of a long placement's orders ends it.
    fn stop_cancelled_ladder(&mut self, ids: &[&String]) {
        let ladder = (self.trading.jobs.iter_mut())
            .find(|job| job.ladder && job.ids.iter().any(|id| ids.contains(&id)));
        if let Some(job) = ladder {
            job.stop("you cancelled the orders");
        }
    }
    pub(super) fn trade_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        error: VenueError,
    ) {
        self.end_job(cx, command, error);
        self.trade_next(cx);
    }
    fn end_job(&mut self, cx: &mut Cx<'_, Pending>, command: CommandId, mut error: VenueError) {
        let index = (self.trading.jobs.iter()).position(|job| job.command == command);
        if let Some(job) = index.map(|index| self.trading.jobs.swap_remove(index)) {
            error = error.partial_ids(&job.ids);
            if job.effective || !job.ids.is_empty() {
                error.outcome = Some(Outcome::Unknown);
            }
            let unknown = error.outcome == Some(Outcome::Unknown);
            // Spot writes are unmanaged, so every Unknown reports here.
            if unknown && let Some(request) = job.telemetry_request {
                let event = crate::unknown_outcome::native(
                    job.command,
                    request,
                    job.telemetry_status,
                    &job.ids,
                );
                cx.event(event.level, event.code, event.message, event.fields);
            }
            fail_job(cx, &job, error);
            if unknown {
                // Queued mutations were admitted before this uncertainty.
                // Refuse them without replay; cancels, closes and stops can still proceed.
                self.trading.queue.retain(|queued| {
                    if queued.cancel
                        || queued.work.kind == beside::Kind::Closes
                        || (queued.work).may_pass(std::iter::once(&job.work), cx.store, true)
                    {
                        return true;
                    }
                    fail_job(
                        cx,
                        queued,
                        not_sent("This Kraken Spot change wasn’t sent because an earlier change hasn’t been confirmed. Check your open orders before trying again."),
                    );
                    false
                });
            }
        }
    }
    /// A nuke's account-wide cancel. It waits only for a job that would still place after it.
    pub(super) fn cancel_account_orders(&mut self, cx: &mut Cx<'_, Pending>, command: CommandId) {
        let mut work = Work::new(beside::Kind::CancelsAll);
        work.every_market = true;
        self.enqueue(cx, command, work, VecDeque::from([Step::CancelAll]), false)
    }
    pub(super) fn trade_command(&mut self, cx: &mut Cx<'_, Pending>, command: &Command) -> bool {
        // Kraken Spot has no reduce-only order; `Work` holds a sell to the coins on the account.
        let work = Work::of(command, cx.store, &|_| false);
        match command {
            Command::PlaceOrders { command, orders } => match self.prepare_batch(cx, orders) {
                Ok(steps) => self.enqueue(cx, *command, work, steps, false),
                Err(e) => crate::public_context::local(cx, Operation::Mutation, Err(not_sent(e))),
            },
            Command::AmendOrder {
                command,
                id,
                price,
                amount,
            } => match self.amend(cx, id, *price, *amount) {
                Ok(s) => self.enqueue(cx, *command, work, VecDeque::from([s]), false),
                Err(e) => crate::public_context::local(cx, Operation::Mutation, Err(not_sent(e))),
            },
            Command::CancelOrders { command, ids } => {
                if ids.iter().any(String::is_empty) {
                    crate::public_context::local(
                        cx,
                        Operation::Mutation,
                        Err(not_sent("Kraken Spot empty cancel identity")),
                    )
                } else {
                    self.stop_cancelled_ladder(&ids.iter().collect::<Vec<_>>());
                    self.enqueue(
                        cx,
                        *command,
                        work,
                        ids.iter()
                            .map(|id| Step::Cancel { id: id.clone() })
                            .collect(),
                        false,
                    )
                }
            }
            // Cancelling by txid still requires a row unless an algo names its own
            // lost order (TEAL-25). Validate the whole batch before enqueueing it.
            Command::CancelOrdersWithSymbols {
                command,
                orders,
                own_orders,
            } => {
                if orders.iter().any(|o| o.id.is_empty()) {
                    crate::public_context::local(
                        cx,
                        Operation::Mutation,
                        Err(not_sent("Kraken Spot empty cancel identity")),
                    )
                } else if let Some(named) = orders
                    .iter()
                    .find(|o| !*own_orders && cx.store.order(&o.id).is_none())
                {
                    crate::public_context::local(
                        cx,
                        Operation::Mutation,
                        Err(not_sent(format!(
                            "Order {} not found; cancellation requires its row",
                            named.id
                        ))),
                    )
                } else {
                    let ids: Vec<_> = orders.iter().map(|order| &order.id).collect();
                    self.stop_cancelled_ladder(&ids);
                    self.enqueue(
                        cx,
                        *command,
                        work,
                        orders
                            .iter()
                            .map(|o| Step::Cancel { id: o.id.clone() })
                            .collect(),
                        false,
                    )
                }
            }
            Command::CancelSymbolOrders { command, symbol } => {
                let unseen = self.trading.placed.iter().filter(|(own, id)| {
                    own == symbol
                        && cx.store.order(id).is_none()
                        && !self.account.terminal.contains(id)
                });
                let steps = (cx.store.orders().iter())
                    .filter(|o| o.symbol == *symbol && o.status == OrderStatus::Open)
                    .map(|o| &o.id)
                    .chain(unseen.map(|(_, id)| id))
                    .map(|id| Step::Cancel { id: id.clone() })
                    .collect();
                self.enqueue(cx, *command, work, steps, true)
            }
            // FetchAccount is refused by the engine (AccountLookup::Unsupported).
            Command::FetchAccount { .. } => {}
            Command::FetchOrderBook { .. } => crate::public_context::local(
                cx,
                Operation::Read,
                Err("Kraken Spot order book snapshots use subscriptions".into()),
            ),
            Command::FetchLeverage { .. } => {
                crate::public_context::local(cx, Operation::Read, Ok("null".into()))
            }
            command @ (Command::SetLeverage { .. }
            | Command::SetMarginType { .. }
            | Command::SetPositionMode { .. }
            | Command::FetchStpMode { .. }
            | Command::SetStpMode { .. }) => {
                let operation = if matches!(command, Command::FetchStpMode { .. }) {
                    Operation::Read
                } else {
                    Operation::Mutation
                };
                crate::public_context::local(
                    cx,
                    operation,
                    Err(
                        not_sent("Kraken Spot does not support this account setting")
                            .kind(ErrorKind::Unsupported),
                    ),
                );
            }
            Command::Query { command, query } => {
                let mut completion = Completion::new(*command);
                match query {
                    Query::OrderByClientId { .. } => {
                        completion.finish(cx, Ok(r#"{"found":false,"definitive":false}"#.into()));
                    }
                    Query::PublicTrades { .. } => {
                        completion.finish(
                            cx,
                            Err(
                                VenueError::new("Kraken Spot public trades are not implemented")
                                    .kind(ErrorKind::Unsupported)
                                    .outcome(Outcome::NotSent),
                            ),
                        );
                    }
                    Query::Fills { .. } | Query::OrderHistory { .. } | Query::Income { .. } => {
                        completion.incomplete(
                            safe_cex_engine::history::IncompleteReason::NoNativeRead,
                            "history is INCOMPLETE: Kraken Spot adapter has no native history read",
                        );
                        HistoryRows::<()>::new(completion, |rows| {
                            serde_json::to_string(rows)
                                .map_err(|error| VenueError::new(error.to_string()))
                        })
                        .finish(cx, Ok(()));
                    }
                }
            }
            _ => return false,
        }
        true
    }
}

fn fail_job(cx: &mut Cx<'_, Pending>, job: &Job, error: VenueError) {
    cx.fail(job.command, error);
}

/// Refused before any request was sent.
pub(super) fn not_sent(message: impl Into<String>) -> VenueError {
    VenueError::new(message).outcome(Outcome::NotSent)
}

/// A 2xx answer that does not prove what happened.
fn unproven(message: impl Into<String>) -> VenueError {
    VenueError::new(message).outcome(Outcome::Unknown)
}

/// A failed private write, classified by HTTP status and Kraken's documented
/// error prefixes. 408/429/5xx and malformed answers do not prove a refusal.
pub(super) fn write_failure(status: u16, body: &str, message: String) -> VenueError {
    let error = VenueError::new(message);
    let rejected = |error: VenueError, kind| error.kind(kind).outcome(Outcome::Rejected);
    match status {
        200..=299 => {}
        401 => return rejected(error, ErrorKind::AuthInvalid),
        403 => return rejected(error, ErrorKind::AuthPermission),
        429 => return error.kind(ErrorKind::RateLimited).outcome(Outcome::Unknown),
        408 => return error.outcome(Outcome::Unknown),
        400..=499 => return rejected(error, ErrorKind::Rejected),
        _ => return error.outcome(Outcome::Unknown),
    }
    let Ok(envelope) = serde_json::from_str::<super::wire::Envelope<'_>>(body) else {
        return error.outcome(Outcome::Unknown);
    };
    let mut failures = envelope
        .error
        .iter()
        .map(|code| native_write_failure(error.clone(), code));
    let Some(first) = failures.next() else {
        return error.outcome(Outcome::Unknown);
    };
    // Every code must prove refusal before a write may be retried or unfenced.
    if first.outcome == Some(Outcome::Unknown) {
        return first;
    }
    failures
        .find(|failure| failure.outcome == Some(Outcome::Unknown))
        .unwrap_or(first)
}

fn native_write_failure(error: VenueError, code: &str) -> VenueError {
    let rejected = |error: VenueError, kind| error.kind(kind).outcome(Outcome::Rejected);
    let error = match code {
        "EAPI:Invalid key" | "EAPI:Invalid signature" | "EAPI:Invalid nonce" => {
            rejected(error, ErrorKind::AuthInvalid)
        }
        "EGeneral:Permission denied" => rejected(error, ErrorKind::AuthPermission),
        // Documented: docs.kraken.com/exchange/guides/general/errors.md
        "ETrade:Invalid request"
        | "EService:Market in cancel_only mode"
        | "EService:Market in post_only mode" => rejected(error, ErrorKind::Rejected),
        "EAPI:Rate limit exceeded" | "EOrder:Rate limit exceeded" => {
            error.kind(ErrorKind::RateLimited).outcome(Outcome::Unknown)
        }
        "EService:Unavailable"
        | "EService:Busy"
        | "EService:Deadline elapsed"
        | "EGeneral:Internal error" => error.outcome(Outcome::Unknown),
        // Documented to partially fill and cancel the remainder, so nothing proves no fill.
        "EOrder:Reduce only:Position is closed" => error.outcome(Outcome::Unknown),
        code if code.starts_with("EOrder:") || code.starts_with("EGeneral:Invalid arguments") => {
            rejected(error, ErrorKind::Rejected)
        }
        _ => error.outcome(Outcome::Unknown),
    };
    error.venue_code(code.to_owned())
}
