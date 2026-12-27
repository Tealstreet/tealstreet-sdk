use super::{
    KrakenSpot, Pending,
    account::{Kind, order_kind},
};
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
        /// The stop-loss or take-profit of the entry sent before it.
        leg: bool,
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
#[derive(Default)]
pub struct Trading {
    queue: VecDeque<Job>,
    active: Option<Job>,
    /// A long placement that lets a queued job run between two of its orders.
    paused: Option<Job>,
    waiting: bool,
    /// The next order of a long placement waits for its turn (`order_limit`).
    turn: Option<TimerId>,
    /// The last long placement's (symbol, id)s: its rows can still be on their way.
    placed: Vec<(String, String)>,
}
impl Trading {
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn command(&self) -> Option<CommandId> {
        self.active.as_ref().map(|job| job.command)
    }
}
struct Job {
    command: CommandId,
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
    /// The unsent stop and target of the last entry sent.
    fn legs(&self) -> usize {
        let is_leg = |step: &&Step| matches!(step, Step::Place { leg: true, .. });
        self.steps.iter().take_while(is_leg).count()
    }
    /// Never sends the steps after the next `keep`.
    fn stop(&mut self, keep: usize, reason: &'static str) {
        if self.steps.len() > keep {
            let before = self.unsent.map_or(0, |(unsent, _)| unsent);
            self.unsent = Some((before + self.steps.len() - keep, reason));
            self.steps.truncate(keep);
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
            leg: false,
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
            // A zero leg means "none", matching the TS truthiness check.
            let stop_loss = o.stop_loss.filter(|p| *p != 0.);
            let take_profit = o.take_profit.filter(|p| *p != 0.);
            if stop_loss.is_some() || take_profit.is_some() {
                if o.kind != OrderType::Limit {
                    return Err(
                        "Kraken Spot does not support take-profit/stop-loss legs on a market entry; use a limit entry or place TP/SL separately"
                            .into(),
                    );
                }
                for (kind, price) in [
                    (OrderType::StopLoss, stop_loss),
                    (OrderType::TakeProfit, take_profit),
                ] {
                    if let Some(price) = price {
                        let mut child = o.clone();
                        child.kind = kind;
                        child.side = o.side.opposite();
                        child.price = Some(price);
                        child.time_in_force = None;
                        child.stop_loss = None;
                        child.take_profit = None;
                        let mut step = self.prepare(cx, &child)?;
                        if let Step::Place { leg, .. } = &mut step {
                            *leg = true;
                        }
                        steps.push_back(step);
                    }
                }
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
        steps: VecDeque<Step>,
        cancel: bool,
    ) {
        self.enqueue_job(cx, command, steps, cancel, false)
    }
    fn enqueue_job(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        steps: VecDeque<Step>,
        cancel: bool,
        sweep: bool,
    ) {
        self.trading.queue.push_back(Job {
            command,
            orders: steps.len(),
            steps,
            ids: vec![],
            cancel,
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
    /// covers, then picks the next job: a long placement goes on only when nothing else waits.
    fn pick_job(&mut self, cx: &mut Cx<'_, Pending>) {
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
        if self.trading.active.as_ref().is_none_or(|job| job.ladder)
            && let Some(at) = self.trading.queue.iter().position(|job| !job.ladder)
        {
            let next = self.trading.queue.remove(at);
            if let Some(ladder) = std::mem::replace(&mut self.trading.active, next) {
                self.trading.paused = Some(ladder);
            }
        }
        if self.trading.active.is_none() {
            let paused = self.trading.paused.take();
            self.trading.active = paused.or_else(|| self.trading.queue.pop_front());
        }
    }
    fn trade_next(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.trading.waiting {
            return;
        }
        self.pick_job(cx);
        let Some(job) = self.trading.active.as_mut() else {
            return;
        };
        if job.ladder && self.trading.turn.is_some() {
            return;
        }
        if !job.steps.is_empty() {
            match cx.order_turn(job.command) {
                OrderTurn::Go => {}
                OrderTurn::Wait(ms) => {
                    self.trading.turn = Some(cx.set_timer(ms));
                    return;
                }
                OrderTurn::Stop(reason) => {
                    // Out of time, the last entry's stop and target still go: it may have filled.
                    let late = job.deadline.is_some_and(|at| cx.now >= at);
                    job.stop(if late { job.legs() } else { 0 }, reason);
                }
            }
        }
        let Some(mut step) = job.steps.pop_front() else {
            let job = self.trading.active.take().unwrap();
            if let Some((unsent, reason)) = job.unsent {
                // Every order it did send was answered.
                cx.placement_resolved(job.command);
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
            self.trade_next(cx);
            return;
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
            self.trade_failed(cx, not_sent("Kraken Spot order closed before amend"));
            return;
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
        self.trading.waiting = true;
        if let Step::Place { receipt, .. } = &step {
            cx.command_progress(job.command, vec![receipt.clone()]);
        }
        self.request_private(cx, path, params, Kind::Trade(step));
    }
    pub(super) fn trade_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) -> bool {
        let due = self.trading.turn == Some(timer);
        if due {
            self.trading.turn = None;
            self.trade_next(cx);
        }
        due
    }
    pub(super) fn trade_response(&mut self, cx: &mut Cx<'_, Pending>, step: Step, text: &str) {
        self.trading.waiting = false;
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
            let Some(job) = self.trading.active.as_mut() else {
                return Err(unproven("Kraken Spot unexpected trade reply"));
            };
            match step {
                Step::Place { receipt, .. } => {
                    let r: Placed = serde_json::from_str(text)
                        .map_err(|_| unproven("Kraken Spot missing placement txids"))?;
                    if r.txid.is_empty() || r.txid.iter().any(String::is_empty) {
                        return Err(unproven("Kraken Spot empty placement txid"));
                    }
                    if job.ladder {
                        if job.ids.is_empty() {
                            self.trading.placed.clear();
                        }
                        let own = |id: &String| (receipt.symbol.clone(), id.clone());
                        self.trading.placed.extend(r.txid.iter().map(own));
                    }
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
            Err(e) => self.trade_failed(cx, e),
        }
    }
    pub(super) fn note_trade_request(&mut self, request: safe_cex_engine::RequestId) {
        if let Some(job) = self.trading.active.as_mut() {
            job.telemetry_request = Some(request);
            job.telemetry_status = None;
        }
    }
    pub(super) fn note_trade_status(&mut self, status: u16) {
        if let Some(job) = self.trading.active.as_mut() {
            job.telemetry_status = Some(status);
        }
    }
    pub(super) fn trade_refused(&self, cx: &mut Cx<'_, Pending>) {
        if let Some(job) = self.trading.active.as_ref().filter(|job| !job.effective) {
            cx.placement_resolved(job.command);
        }
    }
    /// A symbol's cancel goes on past an order Kraken says is already gone.
    pub(super) fn sweep_goes_on(&mut self, cx: &mut Cx<'_, Pending>, error: &VenueError) -> bool {
        let gone = error.outcome == Some(Outcome::Rejected)
            && error.venue_code.as_deref() == Some("EOrder:Unknown order")
            && self.trading.active.as_ref().is_some_and(|job| job.sweep);
        if gone {
            self.trading.waiting = false;
            self.trade_next(cx);
        }
        gone
    }
    /// A cancel of one of a long placement's orders ends it. The stop and target of an entry
    /// that stays go out first.
    fn stop_cancelled_ladder(&mut self, ids: &[&String]) {
        let mut jobs = [&mut self.trading.active, &mut self.trading.paused].into_iter();
        let Some(job) = jobs
            .find_map(|job| job.as_mut().filter(|job| job.ladder))
            .filter(|job| job.ids.iter().any(|id| ids.contains(&id)))
        else {
            return;
        };
        let entry_goes =
            !self.trading.waiting && job.ids.last().is_some_and(|id| ids.contains(&id));
        let keep = if entry_goes { 0 } else { job.legs() };
        job.stop(keep, "you cancelled the orders");
    }
    pub(super) fn trade_failed(&mut self, cx: &mut Cx<'_, Pending>, mut error: VenueError) {
        self.trading.waiting = false;
        if let Some(job) = self.trading.active.take() {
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
                // Refuse them without replay; cancellation can still proceed.
                self.trading.queue.retain(|queued| {
                    if queued.cancel {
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
        self.trade_next(cx);
    }
    /// A nuke's account-wide cancel, queued behind the trading in flight.
    pub(super) fn cancel_account_orders(&mut self, cx: &mut Cx<'_, Pending>, command: CommandId) {
        self.enqueue(cx, command, VecDeque::from([Step::CancelAll]), true)
    }
    pub(super) fn trade_command(&mut self, cx: &mut Cx<'_, Pending>, command: &Command) -> bool {
        match command {
            Command::PlaceOrders { command, orders } => match self.prepare_batch(cx, orders) {
                Ok(steps) => self.enqueue(cx, *command, steps, false),
                Err(e) => crate::public_context::local(cx, Operation::Mutation, Err(not_sent(e))),
            },
            Command::AmendOrder {
                command,
                id,
                price,
                amount,
            } => match self.amend(cx, id, *price, *amount) {
                Ok(s) => self.enqueue(cx, *command, VecDeque::from([s]), false),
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
                        ids.iter()
                            .map(|id| Step::Cancel { id: id.clone() })
                            .collect(),
                        true,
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
                        orders
                            .iter()
                            .map(|o| Step::Cancel { id: o.id.clone() })
                            .collect(),
                        true,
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
                self.enqueue_job(cx, *command, steps, true, true)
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
