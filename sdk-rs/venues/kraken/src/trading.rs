//! Commands are validated in full before the first write and submitted once.
use crate::{Kraken, Pending, sign};
use safe_cex_engine::beside::{self, Kind, Work};
use safe_cex_engine::classify::{
    self, CodeTable, Intent, Key, Native, NativeCode, Released, Row, Verdict,
};
use safe_cex_engine::error::post_only_refused_text;
use safe_cex_engine::gone_order::OrderEnd;
use safe_cex_engine::model::*;
use safe_cex_engine::num;
use safe_cex_engine::request_context::Operation;
use safe_cex_engine::{Command, CommandId, Cx, ErrorKind, Method, Outcome, Response, VenueError};
use serde::{Deserialize, Serialize};
use std::collections::{HashSet, VecDeque};

#[derive(Default)]
pub struct Trading {
    queue: VecDeque<Job>,
    /// The commands under way, each with one request out at most.
    jobs: Vec<Job>,
    /// Commands that ended unproven, whose followers are still to be looked at.
    unproven: Vec<Work>,
}
impl Trading {
    fn job(&mut self, command: CommandId) -> Option<&mut Job> {
        self.jobs.iter_mut().find(|job| job.command == command)
    }
    fn take(&mut self, wanted: impl Fn(&Job) -> bool) -> Option<Job> {
        let index = self.jobs.iter().position(wanted)?;
        Some(self.jobs.swap_remove(index))
    }
}
struct Job {
    command: CommandId,
    root: Option<safe_cex_engine::request_context::Context>,
    /// What it does, for the rule on what may pass an unanswered write.
    work: Work,
    /// Its request is out.
    waiting: bool,
    steps: VecDeque<Step>,
    ids: Vec<String>,
    canceled_ids: Vec<String>,
    /// A write took effect, so a later failure cannot mean nothing happened.
    effective: bool,
    telemetry_request: Option<safe_cex_engine::RequestId>,
    telemetry_status: Option<u16>,
    telemetry_managed: bool,
    telemetry_native_response: bool,
}
#[derive(Clone)]
enum Step {
    Place(Box<Prepared>),
    Cancel(Vec<String>),
    /// Reaches orders the store has not seen; their rows follow from the stream.
    CancelSymbol(String),
    Edit {
        original: Box<Order>,
        replacement: Box<Order>,
        form: String,
    },
    Setting {
        symbol: String,
        leverage: f64,
        margin: MarginType,
        use_current: bool,
    },
    Leverage {
        symbol: String,
    },
}
impl Step {
    fn is_read(&self) -> bool {
        matches!(self, Self::Leverage { .. })
    }
}
#[derive(Clone)]
struct Prepared {
    form: String,
    order: Order,
}
pub struct Request {
    pub(super) command: CommandId,
    step: Step,
    settings_revision: u64,
    pub(super) context: Option<safe_cex_engine::request_context::Context>,
}
impl Request {
    pub(super) fn budget_write_owned(&self) -> bool {
        !self.step.is_read()
    }
}
#[derive(Deserialize, Default)]
struct Reply {
    #[serde(default)]
    result: String,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    errors: Vec<ApiError>,
    #[serde(default, rename = "sendStatus")]
    send: Option<Status>,
    #[serde(default, rename = "editStatus")]
    edit: Option<Status>,
    #[serde(default, rename = "cancelStatus")]
    cancel: Option<Status>,
    #[serde(default, rename = "batchStatus")]
    batch: Option<Vec<Status>>,
    #[serde(default, rename = "leveragePreferences")]
    preferences: Option<Vec<Preference>>,
}
#[derive(Deserialize)]
struct ApiError {
    message: String,
}
#[derive(Deserialize)]
struct Status {
    #[serde(default)]
    status: String,
    /// Null or absent on some refusals: `editStatus.orderId` is documented as nullable.
    #[serde(default, alias = "orderId", deserialize_with = "nullable_text")]
    order_id: String,
    #[serde(default, rename = "orderEvents", deserialize_with = "nullable_events")]
    events: Vec<OrderEvent>,
}
fn nullable_events<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<OrderEvent>, D::Error> {
    Ok(Option::<Vec<OrderEvent>>::deserialize(d)?.unwrap_or_default())
}
fn nullable_text<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(Option::<String>::deserialize(d)?.unwrap_or_default())
}
#[derive(Deserialize)]
struct OrderEvent {
    #[serde(default, rename = "type", deserialize_with = "nullable_text")]
    kind: String,
    // Other event types carry other fields; only an execution's number counts.
    #[serde(default)]
    amount: Option<Box<serde_json::value::RawValue>>,
}
#[derive(Deserialize)]
struct Preference {
    symbol: String,
    #[serde(rename = "maxLeverage")]
    leverage: Option<f64>,
}
#[derive(Serialize)]
struct Batch<'a> {
    #[serde(rename = "batchOrder")]
    orders: Vec<Cancel<'a>>,
}
#[derive(Serialize)]
struct Cancel<'a> {
    order: &'static str,
    order_id: &'a str,
}

impl Kraken {
    pub(super) fn trading_root(
        &self,
        command: CommandId,
    ) -> Option<&safe_cex_engine::request_context::Context> {
        let job = self
            .trading
            .jobs
            .iter()
            .find(|job| job.command == command)?;
        job.root.as_ref()
    }
    pub(super) fn discard_provider_trade(
        &mut self,
        owner: safe_cex_engine::request_context::Owner,
    ) {
        let owned = |job: &Job| job.root.as_ref().is_some_and(|root| root.owner() == owner);
        if let Some(job) = self.trading.take(owned) {
            self.trading.unproven.push(job.work);
        }
        self.trading.queue.retain(|job| !owned(job));
    }
    pub(super) fn trading_finish_deferred(&mut self, cx: &mut Cx<'_, Pending>) {
        self.trading_pump(cx);
    }
    pub(crate) fn trading_command(&mut self, cx: &mut Cx<'_, Pending>, command: &Command) -> bool {
        let (id, result) = match command {
            Command::PlaceOrders { command, orders } => (*command, self.prepare_orders(cx, orders)),
            Command::CancelOrders { command, ids } => (*command, self.prepare_cancel(ids)),
            Command::CancelSymbolOrders { command, symbol } => {
                let ids = cx
                    .store
                    .orders()
                    .iter()
                    .filter(|o| o.symbol == *symbol)
                    .map(|o| o.id.clone())
                    .collect::<Vec<_>>();
                let mut steps = self.prepare_cancel(&ids);
                if let Ok(steps) = &mut steps
                    && !symbol.is_empty()
                {
                    steps.push_back(Step::CancelSymbol(symbol.clone()));
                }
                (*command, steps)
            }
            Command::AmendOrder {
                command,
                id,
                price,
                amount,
            } => (*command, self.prepare_amend(cx, id, *price, *amount)),
            Command::SetLeverage {
                command,
                symbol,
                leverage,
                side: _,
            } => (
                *command,
                self.prepare_setting(cx, symbol, Some(*leverage), true),
            ),
            Command::SetMarginType {
                command,
                symbol,
                isolated,
            } => (*command, self.prepare_setting(cx, symbol, None, *isolated)),
            Command::FetchLeverage { command, symbol } => {
                let result = if cx.store.market(symbol).is_none() {
                    Err(format!("Unknown Kraken market {symbol}"))
                } else {
                    Ok(VecDeque::from([Step::Leverage {
                        symbol: symbol.clone(),
                    }]))
                };
                (*command, result)
            }
            Command::SetPositionMode { hedged, .. } => {
                if *hedged {
                    crate::public_context::local(
                        cx,
                        Operation::Mutation,
                        Err(not_sent("Kraken Futures only supports one-way positions")
                            .kind(ErrorKind::Unsupported)),
                    );
                } else {
                    let _ = cx.done_local_setting("null".into(), |_| {});
                }
                return true;
            }
            _ => return false,
        };
        match result {
            Err(error) => crate::public_context::local(
                cx,
                if matches!(command, Command::FetchLeverage { .. }) {
                    Operation::Read
                } else {
                    Operation::Mutation
                },
                Err(not_sent(error)),
            ),
            Ok(steps) => {
                if !self.can_sign() || self.options.public_data_only {
                    crate::public_context::local(
                        cx,
                        if matches!(command, Command::FetchLeverage { .. }) {
                            Operation::Read
                        } else {
                            Operation::Mutation
                        },
                        Err(not_sent("Kraken trading requires API credentials")
                            .kind(ErrorKind::AuthInvalid)),
                    );
                } else {
                    let root = if let Some(ids) = &self.identities {
                        use safe_cex_engine::credential_selection::CredentialRole;
                        let read = matches!(command, Command::FetchLeverage { .. });
                        let slots = sign::setup::futures_slots(ids);
                        let Ok((selection, identity)) = slots.select(if read {
                            CredentialRole::Read { scope: None }
                        } else {
                            CredentialRole::Mutation
                        }) else {
                            return true;
                        };
                        let mut policy = crate::public_context::policy(if read {
                            Operation::Read
                        } else {
                            Operation::Mutation
                        });
                        policy.credential = Some(selection.authority(identity));
                        let Ok(root) = cx.admit_http_command(policy) else {
                            return true;
                        };
                        Some(root)
                    } else {
                        None
                    };
                    let capabilities = safe_cex_engine::Venue::capabilities(self);
                    let mut work = Work::of(command, cx.store, &|order| {
                        capabilities.reduce_only_enforced(cx.store, order)
                    });
                    work.more = places_or_edits(&steps);
                    // A leverage read changes nothing that a close or a cancel depends on.
                    work.holds &= !matches!(command, Command::FetchLeverage { .. });
                    self.trading.queue.push_back(Job {
                        command: id,
                        root,
                        work,
                        waiting: false,
                        steps,
                        ids: Vec::new(),
                        canceled_ids: Vec::new(),
                        effective: false,
                        telemetry_request: None,
                        telemetry_status: None,
                        telemetry_managed: false,
                        telemetry_native_response: false,
                    });
                    self.trading_pump(cx);
                }
            }
        }
        true
    }
    fn prepare_orders(
        &self,
        cx: &Cx<'_, Pending>,
        orders: &[PlaceOrderOpts],
    ) -> Result<VecDeque<Step>, String> {
        if orders.iter().any(|o| o.client_order_id.is_some()) {
            return Err("Kraken does not support caller client order IDs".into());
        }
        if orders
            .iter()
            .any(|o| o.bybit_bbo.is_some() || o.bybit_slippage_tolerance_ticks.is_some())
        {
            return Err("Bybit execution controls are supported only on Bybit".into());
        }
        if orders.iter().any(|o| o.stp_mode.is_some()) {
            return Err("Kraken per-order self-trade prevention is unsupported".into());
        }
        let mut steps = VecDeque::new();
        for opts in orders {
            steps.push_back(Step::Place(Box::new(self.prepare_order(cx, opts)?)));
            // A zero bracket price means "no leg", as on the other venues.
            let leg = |price: Option<f64>| price.filter(|p| *p != 0.0);
            let (stop_loss, take_profit) = (leg(opts.stop_loss), leg(opts.take_profit));
            if stop_loss.is_some() || take_profit.is_some() {
                if opts.kind != OrderType::Limit {
                    return Err(
                        "Kraken does not support take-profit/stop-loss legs on a market entry; use a limit entry or place TP/SL separately"
                            .into(),
                    );
                }
                for (kind, price) in [
                    (OrderType::StopLoss, stop_loss),
                    (OrderType::TakeProfit, take_profit),
                ] {
                    if let Some(price) = price {
                        let mut leg = opts.clone();
                        leg.kind = kind;
                        leg.side = opts.side.opposite();
                        leg.price = Some(price);
                        leg.trigger_price = None;
                        leg.reduce_only = Some(true);
                        leg.stop_loss = None;
                        leg.take_profit = None;
                        leg.time_in_force = None;
                        steps.push_back(Step::Place(Box::new(self.prepare_order(cx, &leg)?)));
                    }
                }
            }
        }
        Ok(steps)
    }
    fn prepare_order(
        &self,
        cx: &Cx<'_, Pending>,
        opts: &PlaceOrderOpts,
    ) -> Result<Prepared, String> {
        if opts.client_order_id.is_some() {
            return Err("Kraken does not support caller client order IDs".into());
        }
        let market = cx
            .store
            .market(&opts.symbol)
            .ok_or_else(|| format!("Unknown Kraken market {}", opts.symbol))?;
        if !market.active || market.is_read_only == Some(true) {
            return Err("Kraken market is not tradable".into());
        }
        if (opts.trigger_price.is_some() && !opts.redundant_protective_trigger())
            || opts.kind == OrderType::Conditional
        {
            return Err("Kraken opening conditional orders are unsupported".into());
        }
        // Legacy TS kraken.exchange.ts:452 sends one rounded size, even above max.
        let amount = adjust(opts.amount, market.precision.amount)?;
        if amount <= 0.0 || amount < market.limits.amount.min {
            return Err("Invalid Kraken order size".into());
        }
        let kind = match (opts.kind, opts.time_in_force) {
            (OrderType::Limit, Some(TimeInForce::PostOnly)) => "post",
            (OrderType::Limit, Some(TimeInForce::ImmediateOrCancel)) => "ioc",
            (OrderType::Limit, Some(TimeInForce::FillOrKill)) => "fok",
            (OrderType::Limit, _) => "lmt",
            (OrderType::Market, _) => "mkt",
            (OrderType::StopLoss, _) => "stp",
            (OrderType::TakeProfit, _) => "take_profit",
            (OrderType::TrailingStopLoss, _) => "trailing_stop",
            _ => unreachable!(),
        };
        let protective = matches!(
            opts.kind,
            OrderType::StopLoss | OrderType::TakeProfit | OrderType::TrailingStopLoss
        );
        let reduce_only = protective || opts.reduce_only == Some(true);
        let client = format!(
            "ts_{}",
            safe_cex_crypto::uuid::uuid_with_entropy(|bytes| cx.fill_entropy(bytes))?
        );
        let mut params = vec![
            ("broker", "AA73 N84G 7YOF J26Y".to_owned()),
            ("cliOrdId", client.clone()),
            ("orderType", kind.into()),
            ("symbol", market.symbol.clone()),
            (
                "side",
                if opts.side == OrderSide::Buy {
                    "buy"
                } else {
                    "sell"
                }
                .into(),
            ),
            ("size", number(amount)),
        ];
        let price = if opts.kind == OrderType::Market {
            0.0
        } else {
            adjust(
                opts.price.ok_or("Kraken order requires a price")?,
                market.precision.price,
            )?
        };
        if opts.kind != OrderType::Market && price <= 0.0 {
            return Err("Invalid Kraken order price".into());
        }
        let trigger =
            if opts.kind == OrderType::StopLoss || opts.kind == OrderType::TrailingStopLoss {
                opts.sl_trigger_type.or(opts.trigger_type)
            } else {
                opts.tp_trigger_type.or(opts.trigger_type)
            };
        match opts.kind {
            OrderType::Limit => params.push(("limitPrice", number(price))),
            OrderType::StopLoss | OrderType::TakeProfit => {
                params.push(("stopPrice", number(price)))
            }
            OrderType::TrailingStopLoss => {
                let last = cx
                    .store
                    .ticker(&opts.symbol)
                    .map(|t| t.last)
                    .filter(|v| v.is_finite() && *v > 0.0)
                    .ok_or("Kraken trailing stop requires a current last price")?;
                let deviation = adjust((last - price).abs(), market.precision.price)?;
                if deviation <= 0.0 {
                    return Err("Kraken trailing price must differ from last".into());
                }
                params.push(("trailingStopMaxDeviation", number(deviation)));
                params.push(("trailingStopDeviationUnit", "QUOTE_CURRENCY".into()));
            }
            _ => {}
        }
        if protective && let Some(trigger) = trigger {
            params.push(("triggerSignal", signal(trigger).into()));
        }
        if reduce_only {
            params.push(("reduceOnly", "true".into()));
        }
        let order = Order {
            id: String::new(),
            parent_id: None,
            status: OrderStatus::Open,
            symbol: opts.symbol.clone(),
            kind: opts.kind,
            side: opts.side,
            price,
            amount,
            filled: 0.0,
            remaining: amount,
            reduce_only,
            close: opts.close,
            client_order_id: Some(client),
            time_in_force: opts.time_in_force,
            last_update: cx.now,
            trigger_type: trigger,
            take_profit: None,
            stop_loss: None,
            extra: None,
        };
        Ok(Prepared {
            form: sign::form(&params),
            order,
        })
    }
    fn prepare_cancel(&self, ids: &[String]) -> Result<VecDeque<Step>, String> {
        let unique = ids.iter().collect::<HashSet<_>>();
        if unique.len() != ids.len() || ids.iter().any(|id| id.is_empty()) {
            return Err("Kraken cancellation requires distinct nonempty IDs".into());
        }
        Ok(if ids.is_empty() {
            VecDeque::new()
        } else {
            VecDeque::from([Step::Cancel(ids.to_vec())])
        })
    }
    fn prepare_amend(
        &self,
        cx: &Cx<'_, Pending>,
        id: &str,
        price: Option<f64>,
        amount: Option<f64>,
    ) -> Result<VecDeque<Step>, String> {
        let original = cx
            .store
            .order(id)
            .filter(|o| matches!(o.status, OrderStatus::Open | OrderStatus::Updating))
            .cloned()
            .ok_or("Kraken amendment requires a reconciled open order")?;
        if original.kind == OrderType::TrailingStopLoss {
            return Err(
                "Cannot safely amend a Kraken trailing stop: it would reset trailing state".into(),
            );
        }
        if price.is_none() && amount.is_none() {
            return Err("Kraken amendment requires a price or amount".into());
        }
        let market = cx
            .store
            .market(&original.symbol)
            .ok_or("Unknown Kraken market")?;
        let mut replacement = original.clone();
        let mut params = vec![("orderId", original.id.clone())];
        if let Some(amount) = amount {
            replacement.amount = adjust(amount, market.precision.amount)?;
            if replacement.amount <= original.filled
                || replacement.amount < market.limits.amount.min
                || (market.limits.amount.max > 0.0 && replacement.amount > market.limits.amount.max)
            {
                return Err("Invalid Kraken amendment size".into());
            }
            replacement.remaining = adjust(
                replacement.amount - original.filled,
                market.precision.amount,
            )?;
            // ABSOLUTE sets the total including fills: a fill the socket has not reported cannot grow it.
            params.push(("qtyMode", "ABSOLUTE".into()));
            params.push(("size", number(replacement.amount)));
        }
        let protective = matches!(original.kind, OrderType::StopLoss | OrderType::TakeProfit);
        if let Some(price) = price {
            replacement.price = adjust(price, market.precision.price)?;
            if replacement.price <= 0.0 {
                return Err("Invalid Kraken amendment price".into());
            }
            let field = if protective {
                "stopPrice"
            } else {
                "limitPrice"
            };
            params.push((field, number(replacement.price)));
        }
        if protective || original.kind == OrderType::Limit {
            Ok(VecDeque::from([Step::Edit {
                original: Box::new(original),
                replacement: Box::new(replacement),
                form: sign::form(&params),
            }]))
        } else {
            Err("Kraken amendment supports limit and reconciled protective orders only".into())
        }
    }
    fn prepare_setting(
        &self,
        cx: &Cx<'_, Pending>,
        symbol: &str,
        leverage: Option<f64>,
        isolated: bool,
    ) -> Result<VecDeque<Step>, String> {
        let market = cx.store.market(symbol).ok_or("Unknown Kraken market")?;
        let use_current = leverage.is_none() && isolated;
        let leverage = leverage
            .or(if !isolated {
                Some(market.limits.leverage.max)
            } else {
                None
            })
            .or_else(|| self.account_setting(symbol).map(|s| s.0))
            .or_else(|| {
                cx.store
                    .positions()
                    .iter()
                    .find(|p| p.symbol == symbol)
                    .map(|p| p.leverage)
            })
            .unwrap_or(market.limits.leverage.max);
        if !leverage.is_finite() || leverage <= 0.0 {
            return Err("Invalid Kraken leverage".into());
        }
        let leverage = num::clamp_leverage(
            leverage,
            market.limits.leverage.min,
            market.limits.leverage.max,
        )?;
        Ok(VecDeque::from([Step::Setting {
            symbol: symbol.into(),
            leverage,
            use_current,
            margin: if isolated {
                MarginType::Isolated
            } else {
                MarginType::Cross
            },
        }]))
    }
    /// The command to send the next request of: one under way, or the queued one that may go now.
    fn next_job(&mut self, store: &safe_cex_engine::Store) -> Option<usize> {
        if let Some(index) = self.trading.jobs.iter().position(|job| !job.waiting) {
            return Some(index);
        }
        let under_way: Vec<_> = self.trading.jobs.iter().map(|job| &job.work).collect();
        let queue: Vec<_> = self.trading.queue.iter().map(|job| &job.work).collect();
        let index = beside::next(&under_way, &queue, store, true)?;
        let job = self.trading.queue.remove(index)?;
        self.trading.jobs.push(job);
        Some(self.trading.jobs.len() - 1)
    }
    /// Openings and edits asked for before a write ended unproven are not sent after it. Closes and
    /// stops, cancels, settings and reads remain.
    fn drop_after_unproven(&mut self, cx: &mut Cx<'_, Pending>) {
        for unproven in std::mem::take(&mut self.trading.unproven) {
            for job in std::mem::take(&mut self.trading.queue) {
                let others = std::iter::once(&unproven);
                if !places_or_edits(&job.steps)
                    || job.work.kind == Kind::Closes
                    || job.work.may_pass(others, cx.store, true)
                {
                    self.trading.queue.push_back(job);
                } else {
                    fail_job(cx, &job, queued_uncertainty());
                }
            }
        }
    }
    fn trading_pump(&mut self, cx: &mut Cx<'_, Pending>) {
        loop {
            self.drop_after_unproven(cx);
            let Some(index) = self.next_job(cx.store) else {
                return;
            };
            let job = &mut self.trading.jobs[index];
            let Some(mut step) = job.steps.pop_front() else {
                let job = self.trading.jobs.swap_remove(index);
                let result = serde_json::to_string(&job.ids).unwrap();
                if let Some(root) = &job.root {
                    let _ = cx.done_context(root, result);
                } else {
                    cx.done(job.command, serde_json::to_string(&job.ids).unwrap());
                }
                continue;
            };
            let command = job.command;
            job.work.more = !job.steps.is_empty();
            if let Step::Setting {
                symbol,
                leverage,
                use_current: true,
                ..
            } = &mut step
                && let Some((confirmed, _)) = self.account_setting(symbol)
            {
                *leverage = confirmed;
            }
            let (method, path, form) = match &step {
                Step::Place(p) => (
                    Method::Post,
                    "/derivatives/api/v3/sendorder",
                    p.form.clone(),
                ),
                Step::Cancel(ids) if ids.len() == 1 => (
                    Method::Post,
                    "/derivatives/api/v3/cancelorder",
                    sign::form(&[("order_id", ids[0].clone())]),
                ),
                Step::Cancel(ids) => {
                    let body = Batch {
                        orders: ids
                            .iter()
                            .map(|id| Cancel {
                                order: "cancel",
                                order_id: id,
                            })
                            .collect(),
                    };
                    (
                        Method::Post,
                        "/derivatives/api/v3/batchorder",
                        format!(
                            "json={}",
                            safe_cex_engine::url::encode_component(
                                &serde_json::to_string(&body).unwrap()
                            )
                        ),
                    )
                }
                Step::CancelSymbol(symbol) => (
                    Method::Post,
                    "/derivatives/api/v3/cancelallorders",
                    sign::form(&[("symbol", symbol.to_uppercase())]),
                ),
                Step::Edit { form, .. } => {
                    (Method::Post, "/derivatives/api/v3/editorder", form.clone())
                }
                Step::Setting {
                    symbol,
                    leverage,
                    margin,
                    ..
                } => {
                    let mut params = vec![("symbol", symbol.to_uppercase())];
                    if *margin == MarginType::Isolated {
                        params.push(("maxLeverage", number(*leverage)));
                    }
                    (
                        Method::Put,
                        "/derivatives/api/v3/leveragepreferences",
                        sign::form(&params),
                    )
                }
                Step::Leverage { symbol } => {
                    if let Some((leverage, margin)) = self.account_setting(symbol) {
                        let data = leverage_result(cx, symbol, leverage, margin);
                        self.trading_finish(cx, command, Ok(data));
                        continue;
                    }
                    (
                        Method::Get,
                        "/derivatives/api/v3/leveragepreferences",
                        String::new(),
                    )
                }
            };
            self.trading.jobs[index].waiting = true;
            if let Step::Place(prepared) = &step {
                cx.command_progress(
                    command,
                    prepared
                        .order
                        .client_order_id
                        .iter()
                        .map(|identity| OrderIdentityReceipt {
                            symbol: prepared.order.symbol.clone(),
                            kind: OrderIdentityKind::ClientOrderId,
                            identity: identity.clone(),
                        })
                        .collect(),
                );
            }
            if let Err(error) = self.signed_request(
                cx,
                method,
                path,
                form,
                Pending::Trade(Request {
                    command,
                    step,
                    settings_revision: self.account_settings_revision(),
                    context: None,
                }),
            ) {
                self.trading_finish(cx, command, Err(not_sent(error)));
            }
        }
    }
    pub(crate) fn note_trading_request(
        &mut self,
        command: CommandId,
        request: safe_cex_engine::RequestId,
        managed: bool,
    ) {
        if let Some(job) = self.trading.job(command) {
            job.telemetry_request = Some(request);
            job.telemetry_status = None;
            job.telemetry_managed = managed;
            job.telemetry_native_response = false;
        }
    }
    pub(crate) fn trading_http(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        response: Response<'_>,
    ) {
        let context = request.context.clone();
        let command = request.command;
        let Some(job) = self.trading.job(command) else {
            return;
        };
        let before = job.ids.len() + job.canceled_ids.len();
        job.telemetry_status = Some(response.status);
        job.telemetry_native_response = true;
        let ok = (200..300).contains(&response.status);
        let leverage_read = request.step.is_read();
        let intent = match &request.step {
            Step::Place(_) => Intent::Place,
            Step::Cancel(_) | Step::CancelSymbol(_) => Intent::Cancel,
            Step::Edit { .. } => Intent::Amend,
            Step::Setting { .. } => Intent::Setting,
            Step::Leverage { .. } => Intent::Read,
        };
        let reply = serde_json::from_str::<Reply>(response.body).map_err(|_| {
            let message = "Invalid Kraken trading response";
            if ok {
                unproven(message)
            } else {
                classified_failure(&response, intent, None, message)
            }
        });
        let native_code = reply
            .as_ref()
            .ok()
            .and_then(|r| {
                r.error
                    .as_ref()
                    .filter(|code| !code.is_empty())
                    .or(r.status.as_ref())
                    .or_else(|| {
                        r.send
                            .as_ref()
                            .or(r.edit.as_ref())
                            .or(r.cancel.as_ref())
                            .map(|status| &status.status)
                    })
            })
            .cloned();
        let result = reply
            .and_then(|r| {
                if !ok
                    || r.result != "success"
                    || matches!(r.status.as_deref(), Some("BAD_REQUEST" | "unauthorized"))
                    || r.error.as_ref().is_some_and(|e| !e.is_empty())
                    || !r.errors.is_empty()
                {
                    let code = r
                        .error
                        .as_deref()
                        .filter(|code| !code.is_empty())
                        .or_else(|| r.errors.first().map(|e| e.message.as_str()));
                    let message = if !ok {
                        let detail = code.map(|code| format!(": {code}")).unwrap_or_default();
                        format!("Kraken HTTP {}{detail}", response.status)
                    } else {
                        code.unwrap_or("Kraken rejected trading request").to_owned()
                    };
                    let code = code.or(r
                        .status
                        .as_deref()
                        .filter(|status| matches!(*status, "BAD_REQUEST" | "unauthorized")));
                    return Err(classified_failure(&response, intent, code, message));
                }
                self.trading_apply(cx, command, request.step, request.settings_revision, r)
            })
            .map_err(|error| {
                let partial = self
                    .trading
                    .job(command)
                    .is_some_and(|job| job.effective || !job.ids.is_empty());
                trading_failure(error, partial)
            });
        if let Some(context) = context.as_ref().filter(|_| !leverage_read) {
            let ids = self
                .trading
                .job(command)
                .map(|job| {
                    job.ids
                        .iter()
                        .chain(&job.canceled_ids)
                        .cloned()
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let fact = match &result {
                Ok(_) => safe_cex_engine::classify::WriteFact::Accepted { order_ids: ids },
                Err(error) => {
                    let code = error
                        .venue_code
                        .as_deref()
                        .or(native_code.as_deref())
                        .map(|code| code.split(':').next().unwrap_or(code).trim());
                    let native = code.map(|code| Native {
                        code: NativeCode::Text(code),
                        message: code,
                    });
                    let table = if code.is_some_and(documented_status_refusal) {
                        &STATUS_CODES
                    } else {
                        &ERROR_CODES
                    };
                    let Ok(fact) =
                        cx.classify_write(context, table, native.as_ref(), &error.message)
                    else {
                        self.trading_finish(
                            cx,
                            command,
                            Err(unproven("Kraken write evidence is unavailable")),
                        );
                        return;
                    };
                    let prior_effects =
                        before > 0 || self.trading.job(command).is_some_and(|job| job.effective);
                    safe_cex_engine::classify::WriteFact::Failed {
                        fact: if error.outcome == Some(Outcome::Rejected) && !prior_effects {
                            fact
                        } else {
                            fact.unproven()
                        }
                        .with_order_ids(&ids),
                        known_effects: ids.len() > before,
                    }
                }
            };
            if let Err(reason) = cx.http_write_fact(context, fact, None) {
                self.trading_finish(
                    cx,
                    command,
                    Err(reason.venue_error().outcome(Outcome::Unknown)),
                );
                return;
            }
        }
        match result {
            Ok(Some(result)) => self.trading_finish(cx, command, Ok(result)),
            Ok(None) => {
                if let Some(job) = self.trading.job(command) {
                    job.waiting = false;
                    job.effective = true;
                }
            }
            Err(mut error) => {
                // A leverage read has no write outcome.
                if leverage_read {
                    error.outcome = None;
                }
                self.trading_finish(cx, command, Err(error))
            }
        }
        if self.identities.is_none() {
            self.trading_pump(cx);
        }
    }
    fn trading_apply(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        step: Step,
        settings_revision: u64,
        reply: Reply,
    ) -> Result<Option<String>, VenueError> {
        match step {
            Step::Place(mut p) => {
                let status = reply
                    .send
                    .ok_or_else(|| unproven("Kraken placement missing sendStatus"))?;
                // The sendStatus enum lists partiallyFilled: the entry is live and its brackets follow.
                if !matches!(
                    status.status.as_str(),
                    "placed" | "partiallyFilled" | "filled"
                ) || status.order_id.is_empty()
                {
                    // A documented refusal, read as the engine's one reduce-only reason.
                    if status.status == "wouldNotReducePosition" {
                        return Err(VenueError::reduce_only_refused(status.status.as_str())
                            .venue_code(status.status.as_str()));
                    }
                    return Err(status_failure(
                        format!("Kraken placement rejected or incomplete: {}", status.status),
                        &status.status,
                        false,
                    ));
                }
                if self
                    .trading
                    .job(command)
                    .is_some_and(|j| j.ids.contains(&status.order_id))
                {
                    return Err(unproven("Kraken placement returned duplicate order ID"));
                }
                p.order.id = status.order_id.clone();
                p.order.last_update = cx.now;
                let executed: f64 = status
                    .events
                    .iter()
                    .filter(|event| event.kind == "EXECUTION")
                    .filter_map(|event| event.amount.as_ref()?.get().parse::<f64>().ok())
                    .sum();
                // A market or IOC order never rests, whatever its status says.
                let rests = !matches!(p.order.kind, OrderType::Market)
                    && !matches!(
                        p.order.time_in_force,
                        Some(TimeInForce::ImmediateOrCancel | TimeInForce::FillOrKill)
                    )
                    && executed < p.order.amount;
                if status.status == "placed" && rests {
                    let order = cx
                        .store
                        .order(&p.order.id)
                        .cloned()
                        .unwrap_or_else(|| p.order.clone());
                    self.account_order_accepted(cx, &order);
                } else {
                    self.account_order_removed(cx, &p.order.id);
                }
                self.trading.job(command).unwrap().ids.push(status.order_id);
            }
            Step::CancelSymbol(_) => {
                let status = reply
                    .cancel
                    .ok_or_else(|| unproven("Kraken cancel-all missing cancelStatus"))?;
                if !matches!(status.status.as_str(), "cancelled" | "noOrdersToCancel") {
                    return Err(unproven(format!(
                        "Kraken cancel-all not confirmed: {}",
                        status.status
                    )));
                }
            }
            Step::Cancel(ids) => {
                let statuses = if ids.len() == 1 {
                    vec![
                        reply
                            .cancel
                            .ok_or_else(|| unproven("Kraken cancellation missing cancelStatus"))?,
                    ]
                } else {
                    reply
                        .batch
                        .ok_or_else(|| unproven("Kraken batch cancellation missing batchStatus"))?
                };
                if statuses.len() != ids.len() {
                    return Err(unproven(
                        "Kraken batch cancellation response count mismatch",
                    ));
                }
                let mut seen = HashSet::new();
                let mut error: Option<VenueError> = None;
                let mut cancelled = false;
                for mut status in statuses {
                    // Already gone: `filled` says how it ended, `notFound` does not, so
                    // the command waits for the order's own status (TEAL-1262).
                    let gone = matches!(status.status.as_str(), "notFound" | "filled");
                    // A lone cancel's notFound may omit order_id, as the docs allow.
                    if gone && ids.len() == 1 && status.order_id.is_empty() {
                        status.order_id = ids[0].clone();
                    }
                    if (status.status == "cancelled" || gone)
                        && ids.contains(&status.order_id)
                        && seen.insert(status.order_id.clone())
                    {
                        cancelled = true;
                        if let Some(job) = self.trading.job(command) {
                            if gone {
                                let end =
                                    (status.status == "filled").then_some(OrderEnd::Filled(None));
                                cx.cancel_found_gone(job.command, &status.order_id, end);
                            } else {
                                job.canceled_ids.push(status.order_id.clone());
                            }
                        }
                        self.account_order_removed(cx, &status.order_id);
                    } else {
                        let message = format!(
                            "Kraken cancellation rejected or identity mismatch: {}",
                            status.status
                        );
                        let failure = if ids.contains(&status.order_id) {
                            status_failure(message, &status.status, false)
                        } else {
                            unproven(message)
                        };
                        // Keep an unknown leg's text and native diagnostics together.
                        error = match error {
                            Some(first) if first.outcome == Some(Outcome::Unknown) => Some(first),
                            _ => Some(failure),
                        };
                    }
                }
                if let Some(mut error) = error {
                    // Other orders in the batch were cancelled.
                    if cancelled && error.outcome == Some(Outcome::Rejected) {
                        error.outcome = Some(Outcome::Unknown);
                    }
                    return Err(error);
                }
            }
            Step::Edit {
                original,
                mut replacement,
                ..
            } => {
                let status = reply
                    .edit
                    .ok_or_else(|| unproven("Kraken amendment missing editStatus"))?;
                if !matches!(status.status.as_str(), "edited" | "filled")
                    || status.order_id != original.id
                {
                    let message = format!(
                        "Kraken amendment rejected or identity mismatch: {}",
                        status.status
                    );
                    // A refusal that names no order answers this edit; one naming another does not.
                    let ours = status.order_id == original.id || status.order_id.is_empty();
                    return Err(if ours {
                        status_failure(message, &status.status, true)
                    } else {
                        unproven(message)
                    });
                }
                if status.status == "edited"
                    && let Some(current) = cx.store.order(&original.id).cloned()
                {
                    if current.price == original.price
                        && current.amount == original.amount
                        && current.kind == original.kind
                        && current.side == original.side
                        && current.trigger_type == original.trigger_type
                    {
                        replacement.filled = current.filled.max(replacement.filled);
                        replacement.remaining = (replacement.amount - replacement.filled).max(0.0);
                        replacement.last_update = cx.now;
                        self.account_order_accepted(cx, &replacement);
                    } else {
                        self.account_order_accepted(cx, &current);
                    }
                }
                if status.status == "filled" {
                    self.account_order_removed(cx, &original.id);
                }
                self.trading.job(command).unwrap().ids.push(status.order_id);
            }
            Step::Setting {
                symbol,
                leverage,
                margin,
                ..
            } => self.account_settings_accepted(cx, &symbol, leverage, margin),
            Step::Leverage { symbol } => {
                let prefs = reply
                    .preferences
                    .ok_or("Kraken leverage response missing preferences")?;
                let market = cx.store.market(&symbol).ok_or("Unknown Kraken market")?;
                // A read: no outcome to classify.
                let leverage = prefs
                    .iter()
                    .find(|p| p.symbol.eq_ignore_ascii_case(&market.symbol))
                    .and_then(|p| p.leverage)
                    .filter(|n| n.is_finite() && *n > 0.0);
                let margin = if leverage.is_some() {
                    MarginType::Isolated
                } else {
                    MarginType::Cross
                };
                let leverage = leverage.unwrap_or(market.limits.leverage.max);
                if settings_revision == self.account_settings_revision() {
                    self.account_settings_accepted(cx, &symbol, leverage, margin);
                }
                let (leverage, margin) =
                    self.account_setting(&symbol).unwrap_or((leverage, margin));
                return Ok(Some(leverage_result(cx, &symbol, leverage, margin)));
            }
        }
        Ok(None)
    }
    fn trading_finish(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        result: Result<String, VenueError>,
    ) {
        if let Some(job) = self.trading.take(|job| job.command == command) {
            match result {
                Ok(result) => {
                    if let Some(root) = &job.root {
                        let _ = cx.done_context(root, result);
                    } else {
                        cx.done(job.command, result);
                    }
                }
                Err(mut error) => {
                    let ids: Vec<_> = job
                        .canceled_ids
                        .iter()
                        .cloned()
                        .chain(job.ids.iter().cloned())
                        .collect();
                    error = error.partial_ids(&ids);
                    error = trading_failure(error, job.effective || !job.ids.is_empty());
                    if error.outcome == Some(Outcome::Rejected) {
                        cx.placement_resolved(job.command);
                    }
                    let unknown = error.outcome == Some(Outcome::Unknown);
                    // Managed transport failures emit through the engine hook; only a
                    // native response belongs to this emitter on the managed lane.
                    if unknown
                        && (!job.telemetry_managed || job.telemetry_native_response)
                        && let Some(request) = job.telemetry_request
                    {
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
                        self.trading.unproven.push(job.work);
                    }
                }
            }
        }
    }
    pub(crate) fn trading_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        error: &str,
    ) {
        let error = VenueError::new(format!(
            "Kraken didn’t confirm this change: {error}. Check your open orders before trying again."
        ))
        .kind(ErrorKind::Network);
        let error = if request.step.is_read() {
            error
        } else {
            error.outcome(Outcome::Unknown)
        };
        self.trading_finish(cx, request.command, Err(error));
        if self.identities.is_none() {
            self.trading_pump(cx);
        }
    }
    pub(crate) fn trading_sign_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        error: VenueError,
    ) {
        self.trading_finish(cx, request.command, Err(error.outcome(Outcome::NotSent)));
        if self.identities.is_none() {
            self.trading_pump(cx);
        }
    }
}

fn fail_job(cx: &mut Cx<'_, Pending>, job: &Job, error: VenueError) {
    if let Some(root) = &job.root {
        let _ = cx.fail_context(root, error);
    } else {
        cx.fail(job.command, error);
    }
}
fn places_or_edits(steps: &VecDeque<Step>) -> bool {
    steps
        .iter()
        .any(|step| matches!(step, Step::Place(_) | Step::Edit { .. }))
}
fn queued_uncertainty() -> VenueError {
    not_sent(
        "This Kraken Futures change wasn’t sent because an earlier change hasn’t been confirmed. Check your open orders before trying again.",
    )
}
fn trading_failure(mut error: VenueError, partial: bool) -> VenueError {
    if partial {
        error.outcome = Some(Outcome::Unknown);
    }
    if error.outcome == Some(Outcome::Unknown)
        && !error.message.contains("Check Open Orders")
        && !error.message.contains("Check your open orders")
    {
        error.message = format!(
            "Kraken didn’t confirm this change: {}. Check your open orders before trying again.",
            error.message.trim_end_matches('.')
        );
    }
    error
}
/// Refused before any request was sent.
fn not_sent(message: impl Into<String>) -> VenueError {
    VenueError::new(message).outcome(Outcome::NotSent)
}

/// A 2xx answer that does not prove what happened.
fn unproven(message: impl Into<String>) -> VenueError {
    VenueError::new(message).outcome(Outcome::Unknown)
}

// Native error codes retain authority on non-2xx replies; the shared classifier
// keeps transport, 408 and 5xx ahead of every native refusal.
const ERROR_CODES: CodeTable = CodeTable {
    rows: &[
        Row {
            key: Key::Text("authenticationError"),
            verdict: Verdict::Refused(ErrorKind::AuthInvalid),
            only: None,
        },
        Row {
            key: Key::Text("unauthorized"),
            verdict: Verdict::Refused(ErrorKind::AuthInvalid),
            only: None,
        },
        Row {
            key: Key::Text("apiLimitExceeded"),
            verdict: Verdict::Refused(ErrorKind::RateLimited),
            only: None,
        },
        Row {
            key: Key::Text("accountInactive"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Text("insufficientFunds"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        // "The venue is in cancel-only mode and accepts only cancellations until it is lifted":
        // the shared Error schema of send, edit, cancel and batch order (TEALSTREET-NEXT-F9W).
        // https://docs.kraken.com/api/docs/futures-api/trading/send-order/
        Row {
            key: Key::Text("cancelOnly"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Text("invalidAccount"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Text("invalidAmount"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        // "The request failed to pass valid JSON": docs.kraken.com send-order, Error schema.
        Row {
            key: Key::Text("Json Parse Error"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Text("invalidArgument"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Text("invalidSide"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Text("MAX_LEVERAGE_OUT_OF_BOUNDS"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Text("invalidUnit"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Text("marketUnavailable"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Text("nonceBelowThreshold"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Text("nonceDuplicate"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Text("notFound"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Text("requiredArgumentMissing"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Text("BAD_REQUEST"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Text("Server Error"),
            verdict: Verdict::Unknown(None),
            only: None,
        },
        Row {
            key: Key::Text("Unavailable"),
            verdict: Verdict::Unknown(None),
            only: None,
        },
        Row {
            key: Key::Text("unknownError"),
            verdict: Verdict::Unknown(None),
            only: None,
        },
    ],
    success: &[Key::Text("success")],
    unlisted: Verdict::Unknown(None),
    status: &[
        (400, Verdict::Refused(ErrorKind::Rejected)),
        (401, Verdict::Refused(ErrorKind::AuthInvalid)),
        (403, Verdict::Refused(ErrorKind::AuthPermission)),
        (404, Verdict::Refused(ErrorKind::Rejected)),
        (429, Verdict::Refused(ErrorKind::RateLimited)),
    ],
};
fn classified_failure(
    response: &Response<'_>,
    intent: Intent,
    code: Option<&str>,
    message: impl Into<String>,
) -> VenueError {
    // "nonceBelowThreshold: TOO_SMALL": the code is what precedes the detail.
    let native = code
        .map(|code| code.split(':').next().unwrap_or(code).trim())
        .map(|code| Native {
            code: NativeCode::Text(code),
            message: code,
        });
    let released = Released::Response(response);
    let verdict = classify::verdict(&ERROR_CODES, intent, released, native.as_ref());
    let mut error = classify::error(verdict, intent, released, native.as_ref(), message);
    if native.as_ref().is_some_and(|n| n.message == "cancelOnly")
        && error.outcome == Some(Outcome::Rejected)
    {
        error.message = CANCEL_ONLY_TEXT.into();
    }
    if intent != Intent::Read
        && error.outcome == Some(Outcome::Unknown)
        && (matches!(response.status, 408 | 429 | 500..)
            || error.kind == Some(ErrorKind::RateLimited))
    {
        error.message =
            "Kraken didn’t confirm this change. Check your open orders before trying again.".into();
    }
    error
}

// Native order-status vocabulary shared by local and provider classifications.
const STATUS_CODES: CodeTable = CodeTable {
    rows: &[
        Row {
            key: Key::Text("invalidOrderType"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Text("invalidSide"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Text("clientOrderIdTooLong"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Text("invalidDomainConfiguration"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Text("marketSuspended"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Text("marketInactive"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Text("invalidPrice"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Text("invalidSize"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Text("tooManySmallOrders"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Text("insufficientAvailableFunds"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Text("wouldCauseLiquidation"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Text("clientOrderIdTooBig"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Text("clientOrderIdInvalid"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Text("maxPositionViolation"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Text("outsidePriceCollar"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Text("wouldIncreasePriceDispersion"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Text("wouldIncreasePriceDislocation"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Text("notFound"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Text("orderForEditNotAStop"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Text("orderForEditNotFound"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Text("postWouldExecute"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Text("iocWouldNotExecute"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Text("selfFill"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Text("wouldNotReducePosition"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Text("marketIsPostOnly"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Text("tooManyOrders"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Text("fixedLeverageTooHigh"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Text("cannotEditTriggerPriceOfTrailingStop"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Text("cannotEditLimitPriceOfTrailingStop"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        // "The edit was refused because": the market's maker protection window.
        // docs.kraken.com/api/docs/futures-api/trading/edit-order-spring/
        Row {
            key: Key::Text("makerProtectionOrderLimitExceeded"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Text("editAlreadyHeld"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        // "Refused because the venue is in cancel-only mode": sendStatus, editStatus and
        // batchStatus, never cancelStatus. docs.kraken.com/api/docs/futures-api/trading/send-order/
        Row {
            key: Key::Text("marketIsCancelOnly"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
    ],
    success: &[],
    unlisted: Verdict::Unknown(None),
    status: ERROR_CODES.status,
};
pub(crate) const ORDER_STATUS: &str = "/derivatives/api/v3/orders/status";
/// How the order in an `orders/status` reply ended; `None` while it is live, or once Kraken
/// has dropped it, 5 s after it ended.
pub(crate) fn order_end(body: &str, id: &str) -> Option<OrderEnd> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Order {
        order_id: String,
        #[serde(default)]
        quantity: Option<f64>,
        #[serde(default)]
        filled: Option<f64>,
    }
    #[derive(Deserialize)]
    struct Row {
        order: Order,
        status: String,
    }
    #[derive(Deserialize)]
    struct Reply {
        result: String,
        orders: Vec<Row>,
    }
    let reply = serde_json::from_str::<Reply>(body).ok()?;
    let row = reply
        .orders
        .iter()
        .find(|row| reply.result == "success" && row.order.order_id == id)?;
    match row.status.as_str() {
        "FULLY_EXECUTED" => Some(OrderEnd::filled(
            row.order.filled.unwrap_or(f64::NAN),
            row.order.quantity.unwrap_or(f64::NAN),
        )),
        "CANCELLED" | "REJECTED" | "TRIGGER_ACTIVATION_FAILURE" => Some(OrderEnd::Cancelled),
        _ => None,
    }
}
fn documented_status_refusal(status: &str) -> bool {
    STATUS_CODES
        .rows
        .iter()
        .any(|row| matches!(row.key, Key::Text(code) if code == status))
}

/// Kraken's own reason for a cancel-only refusal, the same words its account reads use.
const CANCEL_ONLY_TEXT: &str = "Kraken is in cancel-only mode; new orders are paused";

/// A send/edit/cancel status that is not success. Only Kraken's documented
/// refusal statuses prove nothing happened.
fn status_failure(message: String, status: &str, edit: bool) -> VenueError {
    let message = if status == "marketIsCancelOnly" {
        CANCEL_ONLY_TEXT.to_owned()
    } else {
        message
    };
    // A refused post-only send ends with the engine reason (TEAL-209); an edit's
    // postWouldExecute cancels the resting order, a loss that must not read as one.
    let mut error = VenueError::new(if status == "postWouldExecute" && !edit {
        post_only_refused_text(&message)
    } else {
        message
    });
    // postWouldExecute: only a send is a harmless refusal; edit cancels the old order.
    // https://docs.kraken.com/api-reference/order-management/send-order
    if status == "postWouldExecute" && !edit {
        error.cause_code = Some(safe_cex_engine::ErrorCause::PostOnlyWouldTake);
    }
    // A success status with a missing or mismatched id does not prove what happened.
    if status.is_empty() || matches!(status, "placed" | "filled" | "cancelled" | "edited") {
        return error.outcome(Outcome::Unknown);
    }
    // On an edit these cancel the resting order, possibly after fills.
    if edit && matches!(status, "postWouldExecute" | "iocWouldNotExecute") {
        return error.outcome(Outcome::Unknown).venue_code(status);
    }
    // Documented: docs.kraken.com/api/docs/futures-api/trading/send-order
    let refused = documented_status_refusal(status);
    if refused {
        error
            .kind(ErrorKind::Rejected)
            .outcome(Outcome::Rejected)
            .venue_code(status)
    } else {
        error.outcome(Outcome::Unknown).venue_code(status)
    }
}

fn number(n: f64) -> String {
    safe_cex_engine::num::format(n)
}
fn adjust(value: f64, step: f64) -> Result<f64, String> {
    if !value.is_finite() || !step.is_finite() || step <= 0.0 {
        return Err("Kraken requires finite numbers and valid precision".into());
    }
    let rounded = safe_cex_engine::num::adjust(value, step);
    if !rounded.is_finite() {
        return Err("Kraken numeric value overflow".into());
    }
    Ok(rounded)
}
fn signal(trigger: StopTriggerType) -> &'static str {
    match trigger {
        StopTriggerType::MarkPrice => "mark",
        StopTriggerType::LastPrice => "last",
        StopTriggerType::IndexPrice => "index",
    }
}
fn leverage_result(
    cx: &Cx<'_, Pending>,
    symbol: &str,
    leverage: f64,
    margin: MarginType,
) -> String {
    let _ = cx.store.market(symbol).unwrap();
    format!(
        "{{\"buyLeverage\":{leverage},\"sellLeverage\":{leverage},\"marginType\":\"{}\",\"positionMode\":\"oneway\"}}",
        if margin == MarginType::Isolated {
            "isolated"
        } else {
            "cross"
        }
    )
}

// Rule 5 (#3726): display decoration must preserve existing guidance and all typed error facts.
#[cfg(test)]
mod notification_display_tests {
    use super::*;

    fn display(error: &VenueError) -> VenueError {
        trading_failure(error.clone(), false)
    }

    #[test]
    fn already_guided_unknown_display_is_idempotent() {
        for message in [
            "We couldn’t confirm this change. Check your open orders before trying again.",
            "The exchange reply didn’t confirm this change. Check your open orders before trying again.",
            "The outcome of this order change is unknown. Check Open Orders",
            "Restoring the original wasn’t confirmed. Check your open orders before adding protection.",
        ] {
            let original = VenueError::new(message)
                .outcome(Outcome::Unknown)
                .kind(ErrorKind::RateLimited)
                .venue_code("429");
            let rendered = display(&original);
            assert_eq!(rendered.message, message);
            assert_eq!(display(&rendered).message, message);
            assert_eq!(rendered.outcome, original.outcome);
            assert_eq!(rendered.kind, original.kind);
            assert_eq!(rendered.venue_code, original.venue_code);
        }
    }

    #[test]
    fn unguided_unknown_gets_one_action_and_refusals_remain_unchanged() {
        let original = VenueError::new("No reply arrived").outcome(Outcome::Unknown);
        let rendered = display(&original);
        assert_eq!(
            rendered
                .message
                .matches("Check your open orders before trying again.")
                .count(),
            1
        );
        assert_eq!(display(&rendered).message, rendered.message);
        assert_eq!(rendered.outcome, original.outcome);
        for outcome in [None, Some(Outcome::NotSent), Some(Outcome::Rejected)] {
            let mut refusal = VenueError::new("Order declined")
                .kind(ErrorKind::Rejected)
                .venue_code("10001");
            refusal.outcome = outcome;
            let rendered = display(&refusal);
            assert_eq!(rendered.message, refusal.message);
            assert_eq!(rendered.outcome, refusal.outcome);
            assert_eq!(rendered.kind, refusal.kind);
            assert_eq!(rendered.venue_code, refusal.venue_code);
        }
    }

    #[test]
    fn partial_effect_stays_unknown_without_repeating_existing_guidance() {
        let original = VenueError::new(
            "We couldn’t confirm this change. Check your open orders before trying again.",
        )
        .outcome(Outcome::Rejected)
        .kind(ErrorKind::Rejected)
        .venue_code("insufficientFunds");
        let rendered = trading_failure(original.clone(), true);
        assert_eq!(rendered.outcome, Some(Outcome::Unknown));
        assert_eq!(rendered.message, original.message);
        assert_eq!(rendered.kind, original.kind);
        assert_eq!(rendered.venue_code, original.venue_code);
    }
}

#[cfg(test)]
mod typed_refusal_tests {
    use super::*;
    #[test]
    fn post_only_send_is_typed_but_a_lost_edit_is_not() {
        for edit in [false, true] {
            let error = status_failure("native".into(), "postWouldExecute", edit);
            assert_eq!(error.cause_code.is_some(), !edit);
        }
        assert!(
            status_failure("native".into(), "new-code", false)
                .cause_code
                .is_none()
        );
    }
}
