//! Derive writes run one at a time through an engine serial plan. An order reply
//! carries the venue order id; a reply that is not a definite result is Unknown
//! and never resent. Spec: docs/plans/DERIVE_RUST_PORT.md "Trading".
use crate::account::{CLOSING_MARK, read_label};
use crate::order_sign::{self, OrderParams, Terms};
use crate::venue::{Derive, Pending};
use safe_cex_engine::credential_selection::{CredentialRole, Slots};
use safe_cex_engine::model::*;
use safe_cex_engine::request_context::{
    Context, Operation, Plan, Preflight, PreflightPolicy, PreflightPurpose,
    plan::{CallAuth, SerialCall, SerialPolicy, Slot},
};
use safe_cex_engine::{Command, CommandId, Cx, ErrorKind, Method, Outcome, Response, VenueError};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

/// A resting order's signature lifetime: under Derive's 120-day ceiling with margin
/// for clock skew. The order leaves the book five seconds before it.
const RESTING_LIFETIME_SEC: u64 = 100 * 86_400;
/// Market, IOC and FOK orders execute at once; their signature needs only minutes.
const IMMEDIATE_LIFETIME_SEC: u64 = 300;
/// Derive requires a trigger order's signature to last 30 to 90 days; the middle
/// leaves room for clock differences either way.
const TRIGGER_LIFETIME_SEC: u64 = 60 * 86_400;
const MAX_LABEL_BYTES: usize = 64;
const KEPT_CANCELLED: usize = 256;

/// Jobs that run one at a time.
#[derive(Default)]
struct Lane {
    queue: VecDeque<Job>,
    active: Option<Job>,
    inflight: bool,
}
impl Lane {
    fn holds(&self, command: CommandId) -> bool {
        let mut jobs = self.active.iter().chain(&self.queue);
        jobs.any(|job| job.command == command)
    }
}

#[derive(Default)]
pub struct Trading {
    /// The lane the current callback works on.
    lane: Lane,
    /// Long placements, so that nothing else waits minutes for one (TEAL-1219).
    ladders: Lane,
    /// The last orders Derive cancelled: a late row may still list one.
    cancelled: VecDeque<String>,
}

struct Job {
    command: CommandId,
    custody: Custody,
    steps: VecDeque<Step>,
    ids: Vec<String>,
    /// A write took effect, so a later failure cannot mean nothing happened.
    effective: bool,
    deadline: Option<f64>,
}

struct Custody {
    preflight: Preflight,
    ready: bool,
    plan: Option<Plan>,
    slot: Option<Slot>,
    context: Option<Context>,
}

struct Step {
    call: Call,
    effect: Effect,
}

enum Call {
    /// `private/order`, or `private/replace` when the params name an order to cancel.
    Order {
        params: Box<OrderParams>,
        /// The size, for the fee cap recomputed when the order is released.
        amount: f64,
        asset: String,
        sub_id: String,
        lifetime_sec: u64,
    },
    Cancel {
        order_id: String,
        instrument_name: String,
    },
    CancelInstrument {
        instrument_name: String,
    },
    /// An untriggered stop or take-profit, which `private/cancel` does not reach.
    CancelTrigger {
        order_id: String,
    },
}

enum Effect {
    Place,
    /// The open order a replace cancels.
    Amend(String),
    Cancel(String),
    /// The symbol whose untriggered stops are cancelled after `cancel_by_instrument`.
    CancelSymbol(String),
}

pub struct Request {
    context: Context,
    plan: Plan,
    command: CommandId,
    effect: Effect,
}

/// A write's URL, body and the step that signs it at dispatch.
type Outbound = (String, Option<String>, Box<dyn safe_cex_engine::SignStep>);

fn call() -> SerialCall {
    SerialCall {
        auth: CallAuth::Preflight,
        pacing: None,
        operation: Operation::Mutation,
        timeout_ms: 20_000,
        attempts: 1,
    }
}

impl Derive {
    /// Runs `work` on the long placements' lane when it holds `command`, else on the other.
    fn on_lane_of<R>(&mut self, command: CommandId, work: impl FnOnce(&mut Self) -> R) -> R {
        let ladder = self.trading.ladders.holds(command);
        self.on_lane(ladder, work)
    }

    fn on_lane<R>(&mut self, ladder: bool, work: impl FnOnce(&mut Self) -> R) -> R {
        let trading = &mut self.trading;
        if ladder {
            std::mem::swap(&mut trading.lane, &mut trading.ladders);
        }
        let result = work(self);
        let trading = &mut self.trading;
        if ladder {
            std::mem::swap(&mut trading.lane, &mut trading.ladders);
        }
        result
    }

    /// A cancel of one of a long placement's orders ends it.
    fn stop_cancelled_ladder(&self, cx: &mut Cx<'_, Pending>, cancelled: &[String]) {
        if let Some(job) = &self.trading.ladders.active
            && job.ids.iter().any(|id| cancelled.contains(id))
        {
            cx.stop_ladder(job.command);
        }
    }

    fn trade_slots(cx: &Cx<'_, Pending>) -> Slots<safe_cex_engine::signing::Identity> {
        Slots::new(
            cx.address_nonce_identities().primary.clone(),
            None,
            Default::default(),
        )
    }

    pub(crate) fn trade_command(&mut self, cx: &mut Cx<'_, Pending>, command: Command) {
        let (id, built) = match command {
            Command::PlaceOrders { command, orders } => (command, self.place_steps(cx, &orders)),
            Command::CancelOrders { command, ids } => {
                let refs = ids
                    .into_iter()
                    .map(|id| {
                        // A row an out-of-date list dropped may still rest.
                        cx.store
                            .last_known_order(&id)
                            .map(|o| CancelOrderRef {
                                id: id.clone(),
                                symbol: o.symbol.clone(),
                            })
                            .ok_or_else(|| format!("Order {id} not found; provide its symbol"))
                    })
                    .collect::<Result<Vec<_>, _>>();
                (command, refs.and_then(|refs| self.cancel_steps(cx, &refs)))
            }
            // Only an algo naming its own lost order may supply a rowless symbol.
            Command::CancelOrdersWithSymbols {
                command,
                orders,
                own_orders,
            } => {
                let refs = orders
                    .into_iter()
                    .map(|named| match cx.store.last_known_order(&named.id) {
                        Some(order) => Ok(CancelOrderRef {
                            id: named.id,
                            symbol: order.symbol.clone(),
                        }),
                        None if own_orders => Ok(named),
                        None => Err(format!(
                            "Order {} not found; cancellation requires its row",
                            named.id
                        )),
                    })
                    .collect::<Result<Vec<_>, String>>();
                (command, refs.and_then(|refs| self.cancel_steps(cx, &refs)))
            }
            Command::CancelSymbolOrders { command, symbol } => {
                let step = cx
                    .store
                    .market(&symbol)
                    .filter(|market| market.is_read_only != Some(true))
                    .map(|market| {
                        VecDeque::from([Step {
                            call: Call::CancelInstrument {
                                instrument_name: market.id.clone(),
                            },
                            effect: Effect::CancelSymbol(symbol.clone()),
                        }])
                    })
                    .ok_or_else(|| "Unknown Derive market".to_owned());
                (command, step)
            }
            Command::AmendOrder {
                command,
                id,
                price,
                amount,
            } => (
                command,
                self.amend_step(cx, &id, price, amount)
                    .map(|step| VecDeque::from([step])),
            ),
            _ => return,
        };
        if self.options.public_data_only || self.account.subaccount.is_none() {
            let kind = if self.options.public_data_only {
                ErrorKind::Unsupported
            } else {
                ErrorKind::AuthInvalid
            };
            cx.refuse_command(
                Operation::Mutation,
                not_sent("Derive trading requires a loaded private subaccount").kind(kind),
            );
            return;
        }
        match built {
            Err(error) => cx.refuse_command(Operation::Mutation, not_sent(error)),
            Ok(steps) => {
                let cancelled: Vec<_> = (steps.iter())
                    .filter_map(|step| match &step.effect {
                        Effect::Cancel(id) => Some(id.clone()),
                        _ => None,
                    })
                    .collect();
                self.stop_cancelled_ladder(cx, &cancelled);
                let ladder = cx.is_ladder(id);
                self.on_lane(ladder, |derive| {
                    let Some(custody) = derive.admit_trade(cx) else {
                        return;
                    };
                    derive.trading.lane.queue.push_back(Job {
                        command: id,
                        custody,
                        steps,
                        ids: vec![],
                        effective: false,
                        deadline: cx.command_deadline(id),
                    });
                    derive.pump_trades(cx);
                });
            }
        }
    }

    fn place_steps(
        &self,
        cx: &Cx<'_, Pending>,
        orders: &[PlaceOrderOpts],
    ) -> Result<VecDeque<Step>, String> {
        let subaccount = self
            .account
            .subaccount
            .ok_or("Derive trading requires a loaded private subaccount")?;
        let mut labels = std::collections::HashSet::new();
        let mut steps = VecDeque::new();
        for opts in orders {
            let market = cx
                .store
                .market(&opts.symbol)
                .ok_or("Unknown Derive market")?;
            if !market.active {
                return Err("Derive market is not active".into());
            }
            let trigger = matches!(opts.kind, OrderType::StopLoss | OrderType::TakeProfit);
            if opts.stop_loss.is_some()
                || opts.take_profit.is_some()
                || !matches!(
                    opts.kind,
                    OrderType::Limit
                        | OrderType::Market
                        | OrderType::StopLoss
                        | OrderType::TakeProfit
                )
                || (!trigger
                    && (opts.trigger_price.is_some()
                        || opts.trigger_type.is_some()
                        || opts.tp_trigger_type.is_some()
                        || opts.sl_trigger_type.is_some()))
            {
                return Err(
                    "Derive conditional limit and attached protective orders are not supported yet"
                        .into(),
                );
            }
            let watch = if opts.kind == OrderType::StopLoss {
                opts.sl_trigger_type.or(opts.trigger_type)
            } else {
                opts.tp_trigger_type.or(opts.trigger_type)
            };
            if trigger && watch.is_some_and(|t| t != StopTriggerType::MarkPrice) {
                return Err("Derive triggers watch the mark price".into());
            }
            if opts.stp_mode.is_some()
                || opts.bybit_bbo.is_some()
                || opts.bybit_slippage_tolerance_ticks.is_some()
                || opts.implied_volatility.is_some()
                || opts.max_slippage_pct.is_some()
            {
                return Err("Derive does not accept these execution controls".into());
            }
            let identity = self
                .signing
                .get(&market.id)
                .ok_or("Derive market signing data is missing")?;
            let mut trigger_price = None;
            let (order_type, time_in_force, limit) = match opts.kind {
                OrderType::StopLoss | OrderType::TakeProfit => {
                    if !matches!(
                        opts.time_in_force,
                        None | Some(TimeInForce::ImmediateOrCancel)
                    ) {
                        return Err("Derive trigger orders execute as market orders".into());
                    }
                    let at = opts
                        .trigger_price
                        .or(opts.price)
                        .ok_or("Derive trigger orders require a trigger price")?;
                    let at = checked(at, market.precision.price)?;
                    let limit = self.market_limit(
                        cx,
                        &opts.symbol,
                        opts.side == OrderSide::Buy,
                        market.precision.price,
                        Some(at),
                    )?;
                    trigger_price = Some(decimal(at)?);
                    ("market", None, limit)
                }
                OrderType::Market => {
                    if opts.price.is_some() {
                        return Err("Derive market orders take no limit price".into());
                    }
                    if !matches!(
                        opts.time_in_force,
                        None | Some(TimeInForce::ImmediateOrCancel)
                    ) {
                        return Err("Derive market orders execute immediately".into());
                    }
                    let limit = self.market_limit(
                        cx,
                        &opts.symbol,
                        opts.side == OrderSide::Buy,
                        market.precision.price,
                        None,
                    )?;
                    ("market", None, limit)
                }
                _ => {
                    let tif = match opts.time_in_force {
                        None | Some(TimeInForce::GoodTillCancel) => "gtc",
                        Some(TimeInForce::PostOnly) => "post_only",
                        Some(TimeInForce::ImmediateOrCancel) => "ioc",
                        Some(TimeInForce::FillOrKill) => "fok",
                    };
                    let price = opts.price.ok_or("Derive limit orders require a price")?;
                    ("limit", Some(tif), checked(price, market.precision.price)?)
                }
            };
            let immediate = order_type == "market" || matches!(time_in_force, Some("ioc" | "fok"));
            let reduce_only = opts.reduce_only == Some(true) || opts.close == Some(true);
            if reduce_only && !immediate {
                return Err("Derive accepts reduce-only only on market, IOC and FOK orders".into());
            }
            let amount = checked(opts.amount, market.precision.amount)?;
            if amount < market.limits.amount.min
                || (market.limits.amount.max > 0. && amount > market.limits.amount.max)
            {
                return Err("Derive order size is outside the market's limits".into());
            }
            let marks = trigger && reduce_only;
            if let Some(label) = &opts.client_order_id {
                if label.is_empty() || label.len() > MAX_LABEL_BYTES {
                    return Err("Derive clientOrderId must be 1 to 64 bytes".into());
                }
                if label.starts_with(CLOSING_MARK) {
                    return Err(format!(
                        "Derive clientOrderId can’t start with {CLOSING_MARK}: it marks a stop that only closes"
                    ));
                }
                if marks && CLOSING_MARK.len() + label.len() > MAX_LABEL_BYTES {
                    return Err(format!(
                        "Derive clientOrderId on a reduce-only stop or target can be at most {} bytes",
                        MAX_LABEL_BYTES - CLOSING_MARK.len()
                    ));
                }
                if !labels.insert(label.clone())
                    || cx
                        .store
                        .orders()
                        .iter()
                        .any(|o| o.client_order_id.as_deref() == Some(label))
                {
                    return Err(format!("Derive clientOrderId {label} is already in use"));
                }
            }
            let label = if marks {
                let own = opts.client_order_id.as_deref().unwrap_or_default();
                Some(format!("{CLOSING_MARK}{own}"))
            } else {
                opts.client_order_id.clone()
            };
            let index = cx.store.ticker(&opts.symbol).map_or(0., |t| t.index);
            let max_fee = max_fee(identity, limit, index, amount)?;
            steps.push_back(Step {
                call: Call::Order {
                    params: Box::new(OrderParams {
                        instrument_name: market.id.clone(),
                        subaccount_id: subaccount,
                        direction: if opts.side == OrderSide::Buy {
                            "buy"
                        } else {
                            "sell"
                        },
                        order_type,
                        time_in_force,
                        amount: decimal(amount)?,
                        limit_price: decimal(limit)?,
                        max_fee,
                        reduce_only: reduce_only.then_some(true),
                        label,
                        referral_code: crate::REFERRAL_CODE,
                        trigger_type: trigger.then_some(if opts.kind == OrderType::StopLoss {
                            "stoploss"
                        } else {
                            "takeprofit"
                        }),
                        trigger_price_type: trigger.then_some("mark"),
                        trigger_price,
                        order_id_to_cancel: None,
                        expected_filled_amount: None,
                    }),
                    amount,
                    asset: identity.base_asset_address.clone(),
                    sub_id: identity.base_asset_sub_id.clone(),
                    lifetime_sec: if trigger {
                        TRIGGER_LIFETIME_SEC
                    } else if immediate {
                        IMMEDIATE_LIFETIME_SEC
                    } else {
                        RESTING_LIFETIME_SEC
                    },
                },
                effect: Effect::Place,
            });
        }
        if steps.is_empty() {
            return Err("Derive order batch is empty".into());
        }
        Ok(steps)
    }

    /// A resting limit order moved by `private/replace`: a new order for the size
    /// still open, cancelling the old one only if it has not filled further.
    fn amend_step(
        &self,
        cx: &Cx<'_, Pending>,
        id: &str,
        price: Option<f64>,
        amount: Option<f64>,
    ) -> Result<Step, String> {
        let subaccount = self
            .account
            .subaccount
            .ok_or("Derive trading requires a loaded private subaccount")?;
        let order = cx
            .store
            .order(id)
            .ok_or("Derive amend requires a known open order")?;
        if order.status != OrderStatus::Open || order.kind != OrderType::Limit {
            return Err("Derive amends only open limit orders".into());
        }
        let market = cx
            .store
            .market(&order.symbol)
            .ok_or("Unknown Derive market")?;
        let identity = self
            .signing
            .get(&market.id)
            .ok_or("Derive market signing data is missing")?;
        if !market.active {
            return Err("Derive market is not active".into());
        }
        // Held to placement's rules: an off-step size is refused, not rounded.
        let price = checked(price.unwrap_or(order.price), market.precision.price)?;
        let total = checked(amount.unwrap_or(order.amount), market.precision.amount)?;
        if market.limits.amount.max > 0. && total > market.limits.amount.max {
            return Err("Derive order size is outside the market's limits".into());
        }
        let open = safe_cex_engine::num::adjust(total - order.filled, market.precision.amount);
        if open.is_nan() || open <= 0. || open < market.limits.amount.min {
            return Err("Derive amend leaves less than the market's minimum open".into());
        }
        let time_in_force = match order.time_in_force {
            Some(TimeInForce::PostOnly) => "post_only",
            _ => "gtc",
        };
        let index = cx.store.ticker(&order.symbol).map_or(0., |t| t.index);
        Ok(Step {
            call: Call::Order {
                params: Box::new(OrderParams {
                    instrument_name: market.id.clone(),
                    subaccount_id: subaccount,
                    direction: if order.side == OrderSide::Buy {
                        "buy"
                    } else {
                        "sell"
                    },
                    order_type: "limit",
                    time_in_force: Some(time_in_force),
                    amount: decimal(open)?,
                    limit_price: decimal(price)?,
                    max_fee: max_fee(identity, price, index, open)?,
                    reduce_only: None,
                    label: order.client_order_id.clone(),
                    referral_code: crate::REFERRAL_CODE,
                    trigger_type: None,
                    trigger_price_type: None,
                    trigger_price: None,
                    order_id_to_cancel: Some(id.to_owned()),
                    expected_filled_amount: Some(if order.filled > 0. {
                        decimal(order.filled)?
                    } else {
                        "0".into()
                    }),
                }),
                amount: open,
                asset: identity.base_asset_address.clone(),
                sub_id: identity.base_asset_sub_id.clone(),
                lifetime_sec: RESTING_LIFETIME_SEC,
            },
            effect: Effect::Amend(id.to_owned()),
        })
    }

    /// The band protecting a market order, aligned inward to the tick. A trigger order's
    /// band is scaled from the mark to its trigger, which keeps it fillable once it fires
    /// (Derive refuses an unfillable one, 11055).
    fn market_limit(
        &self,
        cx: &Cx<'_, Pending>,
        symbol: &str,
        buy: bool,
        tick: f64,
        trigger: Option<f64>,
    ) -> Result<f64, String> {
        // Scaled as band × trigger / mark, the reference's order of operations.
        let (at, mark) = match trigger {
            None => (1., 1.),
            Some(at) => (at, cx.store.ticker(symbol).map_or(0., |t| t.mark)),
        };
        if mark <= 0. {
            return Err("Derive trigger orders need the market's live price band".into());
        }
        let (min, max) = self
            .bounds
            .get(symbol)
            .copied()
            .filter(|(min, max)| *min > 0. && *max > 0.)
            .ok_or(if trigger.is_some() {
                "Derive trigger orders need the market's live price band"
            } else {
                "Derive market orders need the market's live price band"
            })?;
        Ok(if buy {
            floor_to(max * at / mark, tick)
        } else {
            ceil_to(min * at / mark, tick)
        })
    }

    /// A queued order signs the band and index in force when it is released, as the
    /// reference does, not those it was admitted under.
    fn price_at_release(
        &self,
        cx: &Cx<'_, Pending>,
        params: &mut OrderParams,
        amount: f64,
    ) -> Result<(), String> {
        let market = cx
            .store
            .market_by_id(&params.instrument_name)
            .ok_or("Unknown Derive market")?;
        let identity = self
            .signing
            .get(&params.instrument_name)
            .ok_or("Derive market signing data is missing")?;
        if params.order_type == "market" {
            let trigger = match params.trigger_price.as_deref() {
                Some(at) => Some(
                    at.parse::<f64>()
                        .map_err(|_| "Invalid Derive order number")?,
                ),
                None => None,
            };
            let limit = self.market_limit(
                cx,
                &market.symbol,
                params.direction == "buy",
                market.precision.price,
                trigger,
            )?;
            params.limit_price = decimal(limit)?;
        }
        let limit = params
            .limit_price
            .parse::<f64>()
            .map_err(|_| "Invalid Derive order number")?;
        let index = cx.store.ticker(&market.symbol).map_or(0., |t| t.index);
        params.max_fee = max_fee(identity, limit, index, amount)?;
        Ok(())
    }

    fn cancel_steps(
        &self,
        cx: &Cx<'_, Pending>,
        refs: &[CancelOrderRef],
    ) -> Result<VecDeque<Step>, String> {
        refs.iter()
            .map(|r| {
                let market = cx.store.market(&r.symbol).ok_or("Unknown Derive market")?;
                if market.is_read_only == Some(true) {
                    return Err("Derive option markets are read-only".into());
                }
                let row = cx.store.last_known_order(&r.id);
                let call = if row.is_some_and(|o| is_trigger(o.kind)) {
                    Call::CancelTrigger {
                        order_id: r.id.clone(),
                    }
                } else {
                    Call::Cancel {
                        order_id: r.id.clone(),
                        instrument_name: market.id.clone(),
                    }
                };
                Ok(Step {
                    call,
                    effect: Effect::Cancel(r.id.clone()),
                })
            })
            .collect::<Result<VecDeque<_>, String>>()
            .and_then(|steps| {
                if steps.is_empty() {
                    Err("Derive cancel batch is empty".into())
                } else {
                    Ok(steps)
                }
            })
    }

    fn admit_trade(&self, cx: &mut Cx<'_, Pending>) -> Option<Custody> {
        if self.trading.lane.queue.len() >= 256 {
            cx.refuse_command(
                Operation::Mutation,
                not_sent("Derive command queue is full"),
            );
            return None;
        }
        let slots = Self::trade_slots(cx);
        let authority = match slots.select(CredentialRole::Mutation) {
            Ok((selection, identity)) if identity.verified_signing_address().is_ok() => {
                selection.authority(identity)
            }
            _ => {
                cx.refuse_command(
                    Operation::Mutation,
                    not_sent("Derive session-key signing provider is required")
                        .kind(ErrorKind::AuthInvalid),
                );
                return None;
            }
        };
        let preflight = cx
            .begin_preflight(PreflightPolicy {
                purpose: PreflightPurpose::WriteAfterReads,
                read_credential: None,
                write_credential: Some(authority),
            })
            .ok()?;
        let ready = self.trading.lane.active.is_none() && self.trading.lane.queue.is_empty();
        if !ready && let Err(reason) = cx.park_preflight_for(&preflight, None) {
            let _ = cx.fail_preflight(&preflight, not_sent(reason.venue_error().message));
            return None;
        }
        Some(Custody {
            preflight,
            ready,
            plan: None,
            slot: None,
            context: None,
        })
    }

    /// Refuses the queued jobs whose caller stopped waiting, and the long placements a cancel
    /// covers.
    fn refuse_overdue(&mut self, cx: &mut Cx<'_, Pending>) {
        self.trading.lane.queue.retain(|job| {
            let error = if job.deadline.is_some_and(|at| cx.now >= at) {
                not_sent("This wasn’t sent because time ran out.").kind(ErrorKind::Timeout)
            } else if let Some(reason) = cx.placement_over(job.command) {
                let orders = job.steps.len();
                safe_cex_engine::stopped_early(0, orders, orders, reason)
            } else {
                return true;
            };
            let _ = cx.fail_preflight(&job.custody.preflight, error);
            false
        });
    }

    fn pump_trades(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.trading.lane.inflight {
            return;
        }
        self.refuse_overdue(cx);
        if self.trading.lane.active.is_none() {
            self.trading.lane.active = self.trading.lane.queue.pop_front();
        }
        let Some(job) = self.trading.lane.active.as_mut() else {
            return;
        };
        let custody = &mut job.custody;
        if custody.plan.is_none() && !custody.ready {
            let _ = cx.request_preflight_ready(&custody.preflight);
            return;
        }
        let Some(step) = job.steps.pop_front() else {
            self.finish_trade(cx, Ok(()));
            return;
        };
        self.trading.lane.inflight = true;
        if let Err(error) = self.submit_trade(cx, step) {
            self.finish_trade(cx, Err(error));
        }
    }

    fn submit_trade(&mut self, cx: &mut Cx<'_, Pending>, step: Step) -> Result<(), VenueError> {
        let slots = Self::trade_slots(cx);
        let owner = self
            .options
            .wallet
            .clone()
            .ok_or_else(|| not_sent("Derive owner wallet is missing"))?;
        let network = if self.options.testnet {
            crate::sign::Network::Testnet
        } else {
            crate::sign::Network::Mainnet
        };
        let rest = self.rest();
        let (url, body, recipe): Outbound = match step.call {
            Call::Order {
                mut params,
                amount,
                asset,
                sub_id,
                lifetime_sec,
            } => {
                self.price_at_release(cx, &mut params, amount)
                    .map_err(not_sent)?;
                let (_, identity, claim) = slots
                    .select_with_nonce(CredentialRole::Mutation, &safe_cex_engine::nonce::DERIVE)
                    .map_err(|e| e.sign_error().venue_error())?;
                let method = if params.order_id_to_cancel.is_some() {
                    "replace"
                } else {
                    "order"
                };
                let url = format!("{rest}/private/{method}");
                if let Some(job) = &self.trading.lane.active {
                    cx.command_progress(
                        job.command,
                        params
                            .label
                            .iter()
                            .filter_map(|label| read_label(label, params.trigger_type.is_some()).1)
                            .map(|own_id| OrderIdentityReceipt {
                                symbol: cx
                                    .store
                                    .market_by_id(&params.instrument_name)
                                    .map(|m| m.symbol.clone())
                                    .unwrap_or_default(),
                                kind: OrderIdentityKind::ClientOrderId,
                                identity: own_id.to_owned(),
                            })
                            .collect(),
                    );
                }
                let recipe = order_sign::Order::new(
                    identity,
                    claim,
                    url.clone(),
                    *params,
                    Terms {
                        asset,
                        sub_id,
                        owner,
                        network,
                        lifetime_sec,
                    },
                )
                .map_err(|e| e.venue_error())?;
                (url, None, Box::new(recipe))
            }
            Call::Cancel {
                order_id,
                instrument_name,
            } => {
                #[derive(Serialize)]
                struct Cancel<'a> {
                    order_id: &'a str,
                    subaccount_id: u64,
                    instrument_name: &'a str,
                }
                let body = serde_json::to_string(&Cancel {
                    order_id: &order_id,
                    subaccount_id: self.account.subaccount.unwrap_or_default(),
                    instrument_name: &instrument_name,
                })
                .map_err(|_| not_sent("Invalid Derive cancel"))?;
                self.headers_step(&slots, owner, format!("{rest}/private/cancel"), body)?
            }
            Call::CancelInstrument { instrument_name } => {
                #[derive(Serialize)]
                struct Cancel<'a> {
                    subaccount_id: u64,
                    instrument_name: &'a str,
                }
                let body = serde_json::to_string(&Cancel {
                    subaccount_id: self.account.subaccount.unwrap_or_default(),
                    instrument_name: &instrument_name,
                })
                .map_err(|_| not_sent("Invalid Derive cancel"))?;
                self.headers_step(
                    &slots,
                    owner,
                    format!("{rest}/private/cancel_by_instrument"),
                    body,
                )?
            }
            Call::CancelTrigger { order_id } => {
                #[derive(Serialize)]
                struct Cancel<'a> {
                    order_id: &'a str,
                    subaccount_id: u64,
                }
                let body = serde_json::to_string(&Cancel {
                    order_id: &order_id,
                    subaccount_id: self.account.subaccount.unwrap_or_default(),
                })
                .map_err(|_| not_sent("Invalid Derive cancel"))?;
                self.headers_step(
                    &slots,
                    owner,
                    format!("{rest}/private/cancel_trigger_order"),
                    body,
                )?
            }
        };
        let (selection, identity) = slots
            .select(CredentialRole::Mutation)
            .map_err(|_| not_sent("Derive session-key signing provider is required"))?;
        let authority = selection.authority(identity);
        let job = self
            .trading
            .lane
            .active
            .as_mut()
            .ok_or_else(|| not_sent("Derive active trade is missing"))?;
        let custody = &mut job.custody;
        if let Some(plan) = &custody.plan {
            if let Some(context) = custody.context.take() {
                let slot = custody
                    .slot
                    .as_ref()
                    .ok_or_else(|| unknown("Derive trade slot is missing"))?;
                custody.slot = Some(
                    cx.continue_serial_plan(plan, slot, &context, call())
                        .map_err(|e| e.venue_error())?,
                );
            }
        } else {
            let (plan, slot) = cx
                .admit_serial_plan(
                    &custody.preflight,
                    call(),
                    SerialPolicy {
                        credential: Some(authority),
                        pacing: None,
                        refusals_complete: false,
                    },
                )
                .map_err(|e| e.venue_error())?;
            custody.plan = Some(plan);
            custody.slot = Some(slot);
        }
        let plan = custody
            .plan
            .clone()
            .ok_or_else(|| unknown("Derive trade plan is missing"))?;
        let slot = custody
            .slot
            .as_ref()
            .ok_or_else(|| unknown("Derive trade slot is missing"))?;
        let context = cx
            .plan_leg_context(&plan, slot)
            .map_err(|e| e.venue_error())?;
        custody.context = Some(context.clone());
        cx.request_signed_managed(
            context.clone(),
            None,
            Method::Post,
            url,
            body,
            recipe,
            Pending::Trade(Request {
                context,
                plan,
                command: job.command,
                effect: step.effect,
            }),
        )
        .map(|_| ())
        .map_err(|(_, e)| e.venue_error())
    }

    fn headers_step(
        &self,
        slots: &Slots<safe_cex_engine::signing::Identity>,
        owner: String,
        url: String,
        body: String,
    ) -> Result<Outbound, VenueError> {
        let (_, identity) = slots
            .select(CredentialRole::Mutation)
            .map_err(|_| not_sent("Derive session-key signing provider is required"))?;
        let recipe =
            crate::auth::Headers::new(identity.clone(), owner, url.clone(), Some(body.clone()));
        Ok((url, Some(body), Box::new(recipe)))
    }

    /// Stores a write reply's order. A fill, or a row that does not decode and is left to the
    /// snapshot that follows, may have changed the position.
    fn commit_reply_order(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        row: Option<crate::account::WireOrder>,
    ) {
        let order = row.and_then(|row| self.order_row(cx, &row));
        if order.as_ref().is_none_or(|order| order.filled != 0.) {
            self.account.positions_moved = true;
        }
        match order {
            Some(order) if order.status == OrderStatus::Open => cx.store.upsert_order(order),
            Some(order) => cx.store.remove_orders(&[order.id.as_str()]),
            None => {}
        }
    }

    pub(crate) fn trade_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        response: Result<Response<'_>, &str>,
    ) {
        self.on_lane_of(request.command, |derive| {
            derive.lane_response(cx, request, response)
        })
    }

    fn lane_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        response: Result<Response<'_>, &str>,
    ) {
        if self
            .trading
            .lane
            .active
            .as_ref()
            .is_none_or(|job| job.command != request.command)
            || cx
                .validate_plan_delivery(&request.plan, &request.context)
                .is_err()
        {
            return;
        }
        self.trading.lane.inflight = false;
        let reply = response
            .map_err(|error| Box::new((unknown(error).kind(ErrorKind::Network), None)))
            .and_then(parse_reply);
        let result = match reply {
            Ok(result) => result,
            Err(refusal) => {
                let (mut error, native) = *refusal;
                if matches!(request.effect, Effect::Cancel(_) | Effect::CancelSymbol(_))
                    && let Some(kind) = native.and_then(refused_for_all)
                {
                    error.kind = Some(kind);
                }
                if error.outcome == Some(Outcome::Rejected) {
                    let table = safe_cex_engine::classify::CodeTable {
                        rows: &RATE_LIMIT_ROWS,
                        success: &[],
                        unlisted: safe_cex_engine::classify::Verdict::Refused(match error.kind {
                            None | Some(ErrorKind::Rejected) => ErrorKind::InvalidInput,
                            Some(kind) => kind,
                        }),
                        status: &[],
                    };
                    let native = native.map(|code| safe_cex_engine::classify::Native {
                        code: safe_cex_engine::classify::NativeCode::Int(code),
                        message: &error.message,
                    });
                    let _ = cx.http_write_failure(
                        &request.context,
                        &table,
                        native.as_ref(),
                        error.message.clone(),
                        None,
                    );
                } else if response.is_ok() {
                    let _ = cx.http_write_unproven(&request.context, &error.message);
                }
                if error.outcome != Some(Outcome::Rejected) {
                    self.account.positions_moved = true;
                }
                self.request_snapshot(cx);
                self.finish_trade(cx, Err(error));
                return;
            }
        };
        let mut partial = None;
        let order_ids = match &request.effect {
            Effect::Place => match placed_order(result) {
                Some((id, row)) => {
                    self.commit_reply_order(cx, row);
                    vec![id]
                }
                None => {
                    let error = unknown("Derive order reply has no order id");
                    let _ = cx.http_write_unproven(&request.context, &error.message);
                    self.account.positions_moved = true;
                    self.request_snapshot(cx);
                    self.finish_trade(cx, Err(error));
                    return;
                }
            },
            Effect::Amend(old) => match serde_json::from_str::<ReplaceResult<'_>>(result) {
                Ok(replaced) => {
                    // The new order's id is read apart from its row, as placement reads it.
                    let placed = replaced.order.and_then(order_identity);
                    match (placed, replaced.create_order_error) {
                        (Some((id, row)), _) => {
                            cx.store.remove_orders(&[old.as_str()]);
                            self.commit_reply_order(cx, row);
                            vec![id]
                        }
                        (None, Some(refused)) => {
                            // The old order is gone; the command must not read as untouched.
                            cx.store.remove_orders(&[old.as_str()]);
                            partial = Some(VenueError::new(format!(
                                "Derive cancelled order {old} but refused its replacement ({}): {}",
                                refused.code, refused.message
                            )));
                            vec![]
                        }
                        (None, None) => {
                            // Unknown: the old row stays until a snapshot settles it.
                            let error = unknown("Derive replace reply has no new order");
                            let _ = cx.http_write_unproven(&request.context, &error.message);
                            self.account.positions_moved = true;
                            self.request_snapshot(cx);
                            self.finish_trade(cx, Err(error));
                            return;
                        }
                    }
                }
                Err(_) => {
                    let error = unknown("Derive replace reply is not readable");
                    let _ = cx.http_write_unproven(&request.context, &error.message);
                    self.account.positions_moved = true;
                    self.request_snapshot(cx);
                    self.finish_trade(cx, Err(error));
                    return;
                }
            },
            Effect::Cancel(id) => {
                cx.store.remove_orders(&[id.as_str()]);
                if self.trading.cancelled.len() == KEPT_CANCELLED {
                    self.trading.cancelled.pop_front();
                }
                self.trading.cancelled.push_back(id.clone());
                vec![]
            }
            Effect::CancelSymbol(_) => vec![],
        };
        // cancel_by_instrument leaves untriggered stops, and one left behind can still fire.
        // They are read now, not when the command arrived, so a stop placed by a job queued
        // ahead of this one is cancelled too.
        let stops: Vec<Step> = match &request.effect {
            Effect::CancelSymbol(symbol) => cx
                .store
                .orders()
                .iter()
                .filter(|o| &o.symbol == symbol && is_trigger(o.kind))
                .filter(|o| !self.trading.cancelled.contains(&o.id))
                .map(|o| Step {
                    call: Call::CancelTrigger {
                        order_id: o.id.clone(),
                    },
                    effect: Effect::Cancel(o.id.clone()),
                })
                .collect(),
            _ => vec![],
        };
        if cx
            .http_write_fact(
                &request.context,
                safe_cex_engine::classify::WriteFact::Accepted {
                    order_ids: order_ids.clone(),
                },
                None,
            )
            .is_err()
        {
            return;
        }
        self.request_snapshot(cx);
        let Some(job) = self.trading.lane.active.as_mut() else {
            return;
        };
        job.effective = true;
        job.ids.extend(order_ids);
        job.steps.extend(stops);
        if let Some(error) = partial {
            self.finish_trade(cx, Err(error));
            return;
        }
        if job.steps.is_empty() {
            let (Some(plan), Some(slot)) = (&job.custody.plan, &job.custody.slot) else {
                self.finish_trade(cx, Err(unknown("Derive trade plan is missing")));
                return;
            };
            if let Err(error) = cx.finish_plan_call(plan, slot, &request.context) {
                self.finish_trade(cx, Err(error.venue_error()));
                return;
            }
            job.custody.context = None;
            self.finish_trade(cx, Ok(()));
            return;
        }
        // The retained context continues the same serial plan for the next leg.
        self.pump_trades(cx);
    }

    pub(crate) fn trade_owner_retired(
        &mut self,
        retired: &safe_cex_engine::request_context::HttpOwnerRetirement,
    ) -> Option<Preflight> {
        let ladders = &self.trading.ladders;
        let mut jobs = ladders.active.iter().chain(&ladders.queue);
        let ladder = jobs.any(|job| retired.matches_preflight(&job.custody.preflight));
        self.on_lane(ladder, |derive| derive.lane_owner_retired(retired))
    }

    fn lane_owner_retired(
        &mut self,
        retired: &safe_cex_engine::request_context::HttpOwnerRetirement,
    ) -> Option<Preflight> {
        self.trading
            .lane
            .queue
            .retain(|job| !retired.matches_preflight(&job.custody.preflight));
        if self
            .trading
            .lane
            .active
            .as_ref()
            .is_some_and(|job| retired.matches_preflight(&job.custody.preflight))
        {
            self.trading.lane.active = self.trading.lane.queue.pop_front();
            // The engine settles a lost or HTTP 5xx reply itself; that write may have filled.
            self.account.positions_moved |= self.trading.lane.inflight;
            self.trading.lane.inflight = false;
        }
        self.trading
            .lane
            .active
            .as_ref()
            .filter(|job| job.custody.plan.is_none())
            .map(|job| job.custody.preflight.clone())
    }

    pub(crate) fn trade_preflight_ready(&mut self, cx: &mut Cx<'_, Pending>, owner: &Preflight) {
        let ladder = (self.trading.ladders.active.as_ref())
            .is_some_and(|job| job.custody.preflight.owner() == owner.owner());
        self.on_lane(ladder, |derive| derive.lane_preflight_ready(cx, owner))
    }

    fn lane_preflight_ready(&mut self, cx: &mut Cx<'_, Pending>, owner: &Preflight) {
        if let Some(job) = &mut self.trading.lane.active
            && job.custody.preflight.owner() == owner.owner()
        {
            job.custody.ready = true;
            self.pump_trades(cx);
        }
    }

    pub(crate) fn trade_plan_ready(&mut self, cx: &mut Cx<'_, Pending>, owner: &Plan) {
        let ladder = (self.trading.ladders.active.as_ref())
            .and_then(|job| job.custody.plan.as_ref())
            .is_some_and(|plan| plan.owner() == owner.owner());
        self.on_lane(ladder, |derive| derive.lane_plan_ready(cx, owner))
    }

    fn lane_plan_ready(&mut self, cx: &mut Cx<'_, Pending>, owner: &Plan) {
        let Some(job) = &mut self.trading.lane.active else {
            return;
        };
        if job
            .custody
            .plan
            .as_ref()
            .is_none_or(|plan| plan.owner() != owner.owner())
        {
            return;
        }
        if job.steps.is_empty() {
            self.finish_trade(cx, Ok(()));
            return;
        }
        let next = if let Some(context) = job.custody.context.take() {
            cx.continue_settled_serial_plan(owner, &context, call())
        } else {
            cx.plan_slots(owner).and_then(|slots| {
                slots
                    .into_iter()
                    .next()
                    .ok_or(safe_cex_engine::request_context::Error::State)
            })
        };
        match next {
            Ok(slot) => job.custody.slot = Some(slot),
            Err(error) => {
                self.finish_trade(cx, Err(error.venue_error()));
                return;
            }
        }
        self.pump_trades(cx);
    }

    fn finish_trade(&mut self, cx: &mut Cx<'_, Pending>, result: Result<(), VenueError>) {
        self.trading.lane.inflight = false;
        if let Some(job) = self.trading.lane.active.take() {
            let result = match result {
                Err(mut error) => {
                    // Once one leg took effect, a later refusal is not "nothing happened".
                    if (job.effective || !job.ids.is_empty())
                        && matches!(error.outcome, Some(Outcome::Rejected | Outcome::NotSent))
                    {
                        error.outcome = None;
                    }
                    Err(error)
                }
                Ok(()) => serde_json::to_string(&job.ids)
                    .map_err(|_| unknown("Invalid Derive order identity response")),
            };
            let custody = &job.custody;
            match (&custody.plan, result) {
                (Some(plan), Err(error)) => {
                    let _ = cx.fail_plan(plan, error);
                }
                (Some(plan), Ok(data)) => {
                    if let (Some(slot), Some(context)) = (&custody.slot, &custody.context)
                        && let Err(error) = cx.finish_plan_call(plan, slot, context)
                    {
                        let _ = cx.fail_plan(plan, error.venue_error());
                    } else {
                        let _ = cx.done_plan(plan, data);
                    }
                }
                (None, Err(error)) => {
                    let _ = cx.fail_preflight(&custody.preflight, error);
                }
                (None, Ok(data)) => {
                    let _ = cx.done_empty_plan(&custody.preflight, data);
                }
            }
        }
        self.pump_trades(cx);
    }
}

impl Request {
    pub(crate) fn reconciliation(
        &self,
    ) -> Result<
        safe_cex_engine::request_context::ReconciliationData,
        safe_cex_engine::request_context::Error,
    > {
        let identity: Vec<(Option<String>, Option<String>)> = match &self.effect {
            Effect::Cancel(id) | Effect::Amend(id) => vec![(Some(id.clone()), None)],
            _ => vec![],
        };
        safe_cex_engine::request_context::ReconciliationData::new(
            serde_json::to_string(&identity)
                .map_err(|_| safe_cex_engine::request_context::Error::Invalid)?,
        )
    }
}

#[derive(Deserialize)]
struct OrderResult<'a> {
    #[serde(borrow)]
    order: &'a serde_json::value::RawValue,
}

#[derive(Deserialize)]
struct PlacedId {
    order_id: String,
}

/// The placed order's id, which completes the command, and its row if that decodes.
fn placed_order(result: &str) -> Option<(String, Option<crate::account::WireOrder>)> {
    order_identity(serde_json::from_str::<OrderResult<'_>>(result).ok()?.order)
}

/// A nonempty order id, and the full row if that decodes too.
fn order_identity(
    order: &serde_json::value::RawValue,
) -> Option<(String, Option<crate::account::WireOrder>)> {
    let id = serde_json::from_str::<PlacedId>(order.get())
        .ok()
        .map(|placed| placed.order_id)
        .filter(|id| !id.is_empty())?;
    Some((id, serde_json::from_str(order.get()).ok()))
}

#[derive(Deserialize)]
struct ReplaceResult<'a> {
    #[serde(borrow, default)]
    order: Option<&'a serde_json::value::RawValue>,
    #[serde(default)]
    create_order_error: Option<ReplyError>,
}

#[derive(Deserialize)]
struct Reply<'a> {
    #[serde(borrow, default)]
    result: Option<&'a serde_json::value::RawValue>,
    #[serde(default)]
    error: Option<ReplyError>,
}

#[derive(Deserialize)]
pub(crate) struct ReplyError {
    pub(crate) code: i64,
    message: String,
    #[serde(default)]
    data: Option<Detail>,
}

impl ReplyError {
    pub(crate) fn text(&self) -> Option<&str> {
        match &self.data {
            Some(Detail::Text(text)) if !text.is_empty() => Some(text),
            _ => None,
        }
    }
}

fn reply(body: &str) -> Option<Reply<'_>> {
    serde_json::from_str(body).ok()
}

pub(crate) fn reply_error(body: &str) -> Option<ReplyError> {
    reply(body)?.error
}

/// An error's `data`: a text detail such as `"Retry after 200 ms"`, or anything else.
#[derive(Deserialize)]
#[serde(untagged)]
enum Detail {
    Text(String),
    Other(serde::de::IgnoredAny),
}

/// Error codes after which the venue may have acted: JSON-RPC internal error, and
/// Derive's order and engine confirmation timeouts (9000, 9001), whose docs say the
/// order was accepted and its state must be queried before resubmitting.
const MAY_HAVE_ACTED: [i64; 3] = [-32603, 9000, 9001];

/// Derive's own "Rate limit exceeded" answer: refused before it ran.
const RATE_LIMITED: i64 = -32_000;
const RATE_LIMIT_ROWS: [safe_cex_engine::classify::Row; 1] = [safe_cex_engine::classify::Row {
    key: safe_cex_engine::classify::Key::Int(RATE_LIMITED),
    verdict: safe_cex_engine::classify::Verdict::RateLimitRefused,
    only: None,
}];

/// The refusals that say nothing about one order, so the next cancel would get the same:
/// a rate limit, the account, key or permission, or a paused exchange.
/// https://docs.derive.xyz/error-codes
fn refused_for_all(code: i64) -> Option<ErrorKind> {
    Some(match code {
        RATE_LIMITED => ErrorKind::RateLimited,
        401 | 14_000 | 14_001 | 14_014 | 14_020 | 14_023 | 14_026 => ErrorKind::AuthInvalid,
        14_030 => ErrorKind::AuthExpired,
        403 | 14_021 | 14_031 | 16_000..=16_002 => ErrorKind::AuthPermission,
        9002 | 9003 => ErrorKind::VenueUnavailable,
        _ => return None,
    })
}

/// The JSON-RPC result, or why there is none. A well-formed error envelope below
/// HTTP 500 is a refusal; anything else may have executed.
fn parse_reply(response: Response<'_>) -> Result<&str, Box<(VenueError, Option<i64>)>> {
    match reply(response.body) {
        Some(Reply {
            error: Some(error), ..
        }) if response.status < 500 && !MAY_HAVE_ACTED.contains(&error.code) => {
            let detail = error
                .text()
                .map_or(String::new(), |text| format!(": {text}"));
            Err(Box::new((
                rejected(format!(
                    "Derive refused the request ({}): {}{detail}",
                    error.code, error.message
                )),
                Some(error.code),
            )))
        }
        Some(Reply {
            result: Some(result),
            error: None,
        }) if response.status == 200 => Ok(result.get()),
        _ => Err(Box::new((
            unknown(format!(
                "Derive didn’t confirm this change (HTTP {}). Check your open orders before trying again.",
                response.status
            )),
            None,
        ))),
    }
}

/// `2 × max(maker, taker) × max(limit, index) + base_fee / amount`, rounded up to
/// a micro-dollar: a cap the venue checks, never the fee charged.
fn max_fee(
    identity: &crate::public_data::SigningIdentity,
    limit: f64,
    index: f64,
    amount: f64,
) -> Result<String, String> {
    let rate = identity
        .maker_fee_rate
        .unwrap_or(0.)
        .max(identity.taker_fee_rate.unwrap_or(0.));
    let base = identity.base_fee.unwrap_or(0.);
    let fee = 2. * rate * limit.max(index) + base / amount;
    if !fee.is_finite() || fee < 0. {
        return Err("Derive fee rates are missing".into());
    }
    decimal(ceil_to(fee, 1e-6).max(1e-6))
}

fn is_trigger(kind: OrderType) -> bool {
    matches!(kind, OrderType::StopLoss | OrderType::TakeProfit)
}

/// The value snapped to its step, refusing one more than a rounding error off it.
fn checked(value: f64, step: f64) -> Result<f64, String> {
    if !value.is_finite() || value <= 0. || !step.is_finite() || step <= 0. {
        return Err("Invalid Derive order number".into());
    }
    let snapped = safe_cex_engine::num::adjust(value, step);
    if (snapped - value).abs() > step * 1e-7 {
        return Err("Derive order number does not match market precision".into());
    }
    Ok(snapped)
}

fn floor_to(value: f64, step: f64) -> f64 {
    let steps = (value / step + 1e-9).floor();
    safe_cex_engine::num::adjust(steps * step, step)
}

fn ceil_to(value: f64, step: f64) -> f64 {
    let steps = (value / step - 1e-9).ceil();
    safe_cex_engine::num::adjust(steps * step, step)
}

/// A plain decimal with at most twelve fractional digits, as Derive signs it.
/// Rounded to twelve digits first, then printed shortest: `{:.12}` alone prints
/// binary noise past about 8192 (90000.1 as 90000.100000000006, off the tick).
fn decimal(value: f64) -> Result<String, String> {
    let rounded = if value.is_finite() {
        format!("{value:.12}").parse::<f64>().unwrap_or(0.)
    } else {
        0.
    };
    if rounded <= 0. {
        return Err("Invalid Derive order number".into());
    }
    crate::sign::E18::parse(&rounded.to_string())
        .map(|word| word.wire())
        .map_err(|_| "Derive order number exceeds supported precision".into())
}

/// Refused before any request was sent.
fn not_sent(message: impl Into<String>) -> VenueError {
    VenueError::new(message).outcome(Outcome::NotSent)
}

fn rejected(message: impl Into<String>) -> VenueError {
    VenueError::new(message)
        .kind(ErrorKind::Rejected)
        .outcome(Outcome::Rejected)
}

/// The write may have executed; reconcile before resubmitting.
fn unknown(message: impl Into<String>) -> VenueError {
    VenueError::new(message).outcome(Outcome::Unknown)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity() -> crate::public_data::SigningIdentity {
        crate::public_data::SigningIdentity {
            base_asset_address: String::new(),
            base_asset_sub_id: "0".into(),
            base_fee: Some(0.01),
            maker_fee_rate: Some(0.0001),
            taker_fee_rate: Some(0.0003),
        }
    }

    #[test]
    fn max_fee_caps_twice_the_larger_rate_plus_the_base_fee_share() {
        // 2 × 0.0003 × 3000 + 0.01 / 0.5 = 1.8 + 0.02
        assert_eq!(max_fee(&identity(), 3000., 2990., 0.5).unwrap(), "1.82");
        // The index is used when it is above the limit.
        assert_eq!(max_fee(&identity(), 2900., 3100., 1.).unwrap(), "1.87");
    }

    #[test]
    fn decimals_are_plain_and_bounded() {
        assert_eq!(decimal(0.1 + 0.2).unwrap(), "0.3");
        assert_eq!(decimal(90_000.).unwrap(), "90000");
        assert_eq!(decimal(90_000.1).unwrap(), "90000.1");
        assert_eq!(decimal(103_456.7).unwrap(), "103456.7");
        assert_eq!(decimal(0.000_000_000_001).unwrap(), "0.000000000001");
        assert!(decimal(0.).is_err());
        assert!(decimal(1e-13).is_err());
    }

    #[test]
    fn order_numbers_snap_to_their_step() {
        let sent = |value, step| decimal(checked(value, step).unwrap()).unwrap();
        assert_eq!(sent(2900.500000001, 0.01), "2900.5");
        assert_eq!(sent(90_000.100000001, 0.1), "90000.1");
        assert_eq!(sent(0.30000000000000004, 0.001), "0.3");
        assert!(checked(2900.505, 0.01).is_err());
    }

    #[test]
    fn band_limits_align_inward() {
        assert_eq!(floor_to(3060.004, 0.01), 3060.);
        assert_eq!(ceil_to(2939.996, 0.01), 2940.);
    }

    #[test]
    fn replies_classify_by_envelope() {
        let ok = |body| {
            parse_reply(Response {
                status: 200,
                headers: "",
                body,
            })
        };
        assert_eq!(ok(r#"{"id":1,"result":"ok"}"#).unwrap(), r#""ok""#);
        let (error, code) =
            *ok(r#"{"id":1,"error":{"code":11000,"message":"Insufficient funds"}}"#).unwrap_err();
        assert_eq!(
            (error.outcome, code),
            (Some(Outcome::Rejected), Some(11000))
        );
        for body in [
            r#"{"id":1,"error":{"code":-32603,"message":"Internal error"}}"#,
            r#"{"id":1,"error":{"code":9000,"message":"Order confirmation timeout"}}"#,
            r#"{"id":1,"error":{"code":9001,"message":"Engine confirmation timeout"}}"#,
        ] {
            let (error, _) = *ok(body).unwrap_err();
            assert_eq!(error.outcome, Some(Outcome::Unknown), "{body}");
        }
        let (error, _) = *parse_reply(Response {
            status: 502,
            headers: "",
            body: "bad gateway",
        })
        .unwrap_err();
        assert_eq!(error.outcome, Some(Outcome::Unknown));
    }
}
