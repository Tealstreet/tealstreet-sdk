//! Commands are FIFO jobs; every accepted write advances exactly once.
use crate::{
    MexcFutures, Pending,
    account::{Rails, Scope},
    wire::*,
};
use safe_cex_engine::model::*;
use safe_cex_engine::request_context::{Operation, Policy, RetryPolicy};
use safe_cex_engine::text::JoinWith;
use safe_cex_engine::{
    Command, CommandId, Cx, ErrorKind, Method, Outcome, RequestId, Response, TimerId, VenueError,
    num,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};

pub(crate) mod managed;
pub(crate) mod protection;

const SUBMIT: &str = "/api/v1/private/order/submit";
const BATCH: &str = "/api/v1/private/order/submit_batch";
/// An edit waits for this read.
pub(crate) const LEGS_READ_MS: u32 = 2_000;
/// Each page of the coin's open orders holds 100; an edit waits for no more than this many.
const LEGS_PAGES: u8 = 5;
const LEGS_UNREAD: &str = "MEXC hasn’t confirmed this order’s stop loss and take profit yet, so it wasn’t changed. Try again in a moment.";
const LEGS_FOUND: &str = "MEXC has only now confirmed this order’s stop loss and take profit, so it wasn’t changed. Please try again.";
const PLAN: &str = "/api/v1/private/planorder/place/v2";
const STOP: &str = "/api/v1/private/stoporder/place";
const BAND: &str = "/api/v1/contract/ticker";
const LEVERAGE: &str = "/api/v1/private/position/leverage";
/// How long an order or a change waits for the coin's own mode and leverage.
const SETTING_READ_MS: f64 = 5_000.0;

fn local_mutation_policy() -> Policy {
    Policy {
        operation: Operation::Mutation,
        credential: None,
        timeout_ms: 20_000,
        pacing: None,
        retry: RetryPolicy::Never,
    }
}

pub struct Request {
    pub command: CommandId,
    pub call: Call,
    pub revision: u64,
}
#[derive(Clone)]
pub enum Call {
    ProtectiveRead {
        page: u8,
        after_cancel: bool,
        attempt: u8,
    },
    NativeEdit,
    ProtectivePlace {
        restore: bool,
    },
    Place {
        opts: PlaceOrderOpts,
        scope: Scope,
        amend: Option<AmendIntent>,
    },
    Batch {
        orders: Vec<PlaceOrderOpts>,
    },
    Cancel {
        ids: Vec<String>,
        regular: bool,
    },
    Leverage {
        symbol: String,
        position_type: u8,
        leverage: f64,
        isolated: bool,
        keep_leverage: bool,
        keep_margin: bool,
    },
    Mode {
        hedged: bool,
    },
    AmendRead {
        opts: PlaceOrderOpts,
        intent: AmendIntent,
        attempt: u8,
    },
    /// The coin's own margin mode and leverage, which every order carries.
    SettingRead {
        symbol: String,
    },
    /// The coin's open orders, read before a waiting entry is cancelled whose stop loss and take
    /// profit no row has named. MEXC documents them for this list, not for `order/get`.
    LegsRead {
        id: String,
        market: String,
        page: u8,
    },
    /// MEXC's live limit-price band, read just before an amend's cancel (TEAL-29).
    BandRead {
        symbol: String,
        market: String,
        side: OrderSide,
        price: f64,
        tick: f64,
    },
}
#[derive(Clone)]
pub struct AmendIntent {
    id: String,
    amount: Option<f64>,
}
pub struct Step {
    receipts: Vec<OrderIdentityReceipt>,
    path: &'static str,
    body: String,
    call: Call,
}
pub struct Job {
    command: CommandId,
    steps: VecDeque<Step>,
    ids: Vec<String>,
    gap: f64,
    total_orders: usize,
    failed_index: Option<usize>,
    /// A step took effect, so a later failure cannot mean nothing happened.
    effective: bool,
    /// The symbol of an order this job cancels before placing its replacement.
    replaces: Option<String>,
    protection: Option<Box<protection::Edit>>,
    /// Coins whose setting this job has asked the account for.
    settings_asked: Vec<String>,
    managed: Option<managed::Run>,
    telemetry_request: Option<RequestId>,
    telemetry_status: Option<u16>,
}
#[derive(Default)]
pub struct Trading {
    queue: VecDeque<Job>,
    active: Option<Job>,
    waiting: bool,
    pub timer: Option<TimerId>,
    /// Ends the active job's wait for a coin's setting.
    setting_timer: Option<TimerId>,
    next_submit: f64,
    batch_denied: bool,
    read_retry: Option<(TimerId, Request)>,
    retired_managed: bool,
    /// Each symbol's published `(bidLimitPriceRate, askLimitPriceRate)` limit-price band.
    pub(crate) price_limits: HashMap<String, (f64, f64)>,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Regular<'a> {
    symbol: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    price: Option<String>,
    vol: f64,
    side: u8,
    #[serde(rename = "type")]
    kind: u8,
    open_type: u8,
    leverage: f64,
    external_oid: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    reduce_only: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stp_mode: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stop_loss_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    take_profit_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    loss_trend: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    profit_trend: Option<u8>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResultRow<'a> {
    #[serde(borrow, default, deserialize_with = "id")]
    order_id: Str<'a>,
    #[serde(borrow, default, deserialize_with = "id")]
    id: Str<'a>,
    #[serde(default, deserialize_with = "number")]
    error_code: f64,
    #[serde(borrow, default, alias = "message", alias = "msg")]
    error_msg: Str<'a>,
}
#[derive(Deserialize)]
#[serde(untagged)]
enum ResultRows<'a> {
    One(#[serde(borrow)] ResultRow<'a>),
    Many(#[serde(borrow)] Vec<ResultRow<'a>>),
}
/// A nonzero row code is an error, not an order identity; write_failure proves its outcome.
fn row_refusal(payload: &str) -> Option<String> {
    let rows = match serde_json::from_str::<ResultRows<'_>>(payload).ok()? {
        ResultRows::One(row) => vec![row],
        ResultRows::Many(rows) => rows,
    };
    rows.iter().find(|row| row.error_code != 0.0).map(|row| {
        format!(
            "MEXC refused the order [{}]: {}",
            row.error_code,
            match row.error_msg.trim() {
                "" => "no reason given",
                text => text,
            }
        )
    })
}
fn result_id(payload: &str) -> Result<String, String> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum IdResult<'a> {
        Row(#[serde(borrow)] ResultRow<'a>),
        Scalar(#[serde(borrow, deserialize_with = "id")] Str<'a>),
        Rows(#[serde(borrow)] Vec<ResultRow<'a>>),
    }
    let result: IdResult<'_> =
        serde_json::from_str(payload).map_err(|e| format!("MEXC placement: {e}"))?;
    let id = match result {
        IdResult::Scalar(s) => s.to_string(),
        IdResult::Row(r) => {
            if r.order_id.is_empty() {
                r.id.to_string()
            } else {
                r.order_id.to_string()
            }
        }
        IdResult::Rows(r) => r
            .first()
            .map(|r| {
                if r.id.is_empty() {
                    r.order_id.to_string()
                } else {
                    r.id.to_string()
                }
            })
            .unwrap_or_default(),
    };
    if id.is_empty() {
        Err("MEXC order placement returned no order id".into())
    } else {
        Ok(id)
    }
}
fn trend(t: Option<StopTriggerType>) -> u8 {
    match t {
        Some(StopTriggerType::MarkPrice) => 2,
        Some(StopTriggerType::IndexPrice) => 3,
        _ => 1,
    }
}
fn native_side(side: OrderSide, reduce: bool) -> u8 {
    match (side, reduce) {
        (OrderSide::Buy, false) => 1,
        (OrderSide::Buy, true) => 2,
        (OrderSide::Sell, false) => 3,
        (OrderSide::Sell, true) => 4,
    }
}
/// An amount below one volume step was rounded up to a whole contract before: it now refuses,
/// naming the minimum in contracts and in base so a base-sized entry is recognisable.
fn below_minimum(step: f64, m: &safe_cex_engine::model::Market) -> String {
    let contracts = num::format(step);
    let base = num::format(step * m.contract_size.unwrap_or(1.0));
    let unit = if step == 1.0 { "contract" } else { "contracts" };
    format!(
        "MEXC order size is below the {contracts} {unit} minimum ({base} {})",
        m.base
    )
}
fn json<T: Serialize>(value: &T) -> Result<String, String> {
    serde_json::to_string(value).map_err(|e| e.to_string())
}

/// The direction whose leverage an order carries: the one it opens, or the one it closes.
fn rail_side(opts: &PlaceOrderOpts) -> PositionSide {
    if (opts.side == OrderSide::Buy) != opts.reduce_only.unwrap_or(false) {
        PositionSide::Long
    } else {
        PositionSide::Short
    }
}

impl MexcFutures {
    /// The read of MEXC's live limit-price band that must precede the cancel of an amend whose
    /// replacement is a limit at `price` (TEAL-29). Contracts publishing no band rate skip it.
    pub(crate) fn band_step(
        &self,
        cx: &Cx<'_, Pending>,
        order: &Order,
        price: f64,
    ) -> Option<Step> {
        if order.kind != OrderType::Limit {
            return None;
        }
        let (bid, ask) = self.trading.price_limits.get(&order.symbol).copied()?;
        let banded = match order.side {
            OrderSide::Buy => bid > 0.0,
            OrderSide::Sell => ask > 0.0,
        };
        let market = cx.store.market(&order.symbol)?;
        banded.then(|| Step {
            receipts: Vec::new(),
            path: BAND,
            body: String::new(),
            call: Call::BandRead {
                symbol: order.symbol.clone(),
                market: market.id.clone(),
                side: order.side,
                price: num::adjust(price, market.precision.price),
                tick: market.precision.price,
            },
        })
    }

    /// MEXC's ticker carries the exact band it enforces: live, a buy past `maxBidPrice` drew
    /// 2003 "Exceeded the maximum buying price". Past it, or unreadable, nothing is cancelled.
    fn band_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        response: Response<'_>,
    ) {
        let Call::BandRead {
            symbol,
            side,
            market: _,
            price,
            tick,
        } = &request.call
        else {
            return;
        };
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Band {
            max_bid_price: Option<f64>,
            min_ask_price: Option<f64>,
        }
        #[derive(Deserialize)]
        struct Reply {
            success: Option<bool>,
            data: Option<Band>,
        }
        let band = serde_json::from_str::<Reply>(response.body)
            .ok()
            .filter(|reply| (200..300).contains(&response.status) && reply.success == Some(true))
            .and_then(|reply| reply.data);
        let limit = band.and_then(|band| match side {
            OrderSide::Buy => band.max_bid_price,
            OrderSide::Sell => band.min_ask_price,
        });
        let refusal = match limit.filter(|limit| limit.is_finite() && *limit > 0.0) {
            None => Some(band_unreadable(symbol)),
            Some(limit) => {
                // Both are tick prices: half a tick absorbs f64 error and nothing else.
                let breached = match side {
                    OrderSide::Buy => *price - limit > tick / 2.0,
                    OrderSide::Sell => limit - *price > tick / 2.0,
                };
                breached.then(|| {
                    let (kind, edge) = match side {
                        OrderSide::Buy => ("buy", "maximum buying price"),
                        OrderSide::Sell => ("sell", "minimum selling price"),
                    };
                    format!(
                        "Your {symbol} order was not changed: a {kind} limit at {} is past MEXC's {edge} of {}",
                        num::format(*price),
                        num::format(limit),
                    )
                })
            }
        };
        match refusal {
            Some(message) => self.trade_failed(cx, request.command, not_sent(message)),
            None => {
                self.trading.waiting = false;
                self.advance_trade(cx);
            }
        }
    }

    fn order_rails(&self, symbol: &str) -> Rails {
        self.account.rails.get(symbol).copied().unwrap_or(Rails {
            long: 20.0,
            short: 20.0,
            isolated: false,
        })
    }
    fn leverage_for(&self, opts: &PlaceOrderOpts) -> f64 {
        let r = self.order_rails(&opts.symbol);
        match rail_side(opts) {
            PositionSide::Long => r.long,
            PositionSide::Short => r.short,
        }
    }
    /// The first coin of the active job whose mode and leverage would be a guess: neither the
    /// account nor a position has named them yet.
    fn unread_setting(&self) -> Option<String> {
        let unread = |symbol: &str, side: PositionSide| {
            let key = (symbol.to_owned(), side);
            (!self.account.rail_revision.contains_key(&key)).then_some(key.0)
        };
        let order = |opts: &PlaceOrderOpts| unread(&opts.symbol, rail_side(opts));
        let job = self.trading.active.as_ref()?;
        job.steps.iter().find_map(|step| match &step.call {
            // A stop for the whole position names the position, not the setting.
            Call::Place {
                scope: Scope::Stop, ..
            } => None,
            Call::Place { opts, .. } => order(opts),
            Call::Batch { orders } => orders.iter().find_map(order),
            Call::Leverage {
                symbol,
                position_type,
                ..
            } => unread(
                symbol,
                if *position_type == 1 {
                    PositionSide::Long
                } else {
                    PositionSide::Short
                },
            ),
            _ => None,
        })
    }
    /// Reads a coin's setting before anything of the active job goes out.
    fn read_setting(&mut self, cx: &mut Cx<'_, Pending>, symbol: String) {
        let Some(job) = self.trading.active.as_mut() else {
            return;
        };
        let command = job.command;
        // Once more, because a newer position can have overtaken the first answer.
        let asked = job.settings_asked.iter().filter(|s| **s == symbol).count();
        let market = cx.store.market(&symbol).filter(|_| asked < 2);
        let Some(market) = market.map(|m| m.id.clone()) else {
            self.setting_read_failed(cx, command, ErrorKind::VenueUnavailable);
            return;
        };
        job.settings_asked.push(symbol.clone());
        if self.trading.setting_timer.is_none() {
            self.trading.setting_timer = Some(cx.set_timer(SETTING_READ_MS));
        }
        self.trading.waiting = true;
        self.signed(
            cx,
            Method::Get,
            LEVERAGE,
            crate::sign::query([("symbol", market)]),
            false,
            Pending::Trade(Request {
                command,
                call: Call::SettingRead { symbol },
                revision: self.account.revision,
            }),
        );
    }
    fn setting_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        response: Response<'_>,
    ) {
        let Call::SettingRead { symbol } = &request.call else {
            return;
        };
        let rows = (response.status == 200)
            .then(|| Envelope::checked(response.body).ok())
            .flatten()
            .and_then(|envelope| envelope.payload().ok())
            .and_then(|data| serde_json::from_str::<Vec<LeverageRow>>(data).ok())
            .filter(|rows| {
                let named = |r: &LeverageRow| {
                    matches!(r.open_type, 1.0 | 2.0) && r.leverage.is_finite() && r.leverage > 0.0
                };
                !rows.is_empty() && rows.iter().all(named)
            });
        let Some(rows) = rows else {
            self.setting_read_failed(cx, request.command, ErrorKind::VenueUnavailable);
            return;
        };
        self.apply_leverage(cx, symbol, request.revision, &rows);
        self.trading.waiting = false;
        self.advance_trade(cx);
    }
    /// Nothing of the job was sent: an order is never sent with a mode or leverage nobody read.
    pub(crate) fn setting_read_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        kind: ErrorKind,
    ) {
        let order = (self.trading.active.as_ref()).is_some_and(|job| {
            job.total_orders > 0 && job.replaces.is_none() && job.protection.is_none()
        });
        let text = if order {
            "The order wasn't sent. Please try again."
        } else {
            "The change wasn't sent. Please try again."
        };
        self.trade_failed(cx, command, not_sent(text).kind(kind));
    }
    fn regular_body(
        &mut self,
        cx: &Cx<'_, Pending>,
        opts: &PlaceOrderOpts,
        batch: bool,
    ) -> Result<(String, OrderIdentityReceipt), String> {
        let m = cx
            .store
            .market(&opts.symbol)
            .ok_or_else(|| format!("Market {} not found", opts.symbol))?;
        let step = self.volume_units.get(&opts.symbol).copied().unwrap_or(1.0);
        let vol = num::adjust(opts.amount, step);
        if vol < step {
            return Err(below_minimum(step, m));
        }
        let kind = if opts.kind == OrderType::Market {
            5
        } else {
            match opts.time_in_force {
                Some(TimeInForce::PostOnly) => 2,
                Some(TimeInForce::ImmediateOrCancel) => 3,
                Some(TimeInForce::FillOrKill) => 4,
                _ => 1,
            }
        };
        let payload = Regular {
            symbol: &m.id,
            price: if opts.kind == OrderType::Market {
                None
            } else {
                Some(num::format(num::adjust(
                    opts.price.unwrap_or(0.0),
                    m.precision.price,
                )))
            },
            vol,
            side: native_side(opts.side, opts.reduce_only.unwrap_or(false)),
            kind,
            open_type: if self.order_rails(&opts.symbol).isolated {
                1
            } else {
                2
            },
            leverage: num::clamp_leverage(
                self.leverage_for(opts),
                m.limits.leverage.min,
                m.limits.leverage.max,
            )?,
            external_oid: format!(
                "ts_{}",
                safe_cex_crypto::uuid::uuid_with_entropy(|bytes| cx.fill_entropy(bytes))?
            ),
            reduce_only: opts.reduce_only.filter(|v| *v),
            stp_mode: batch.then_some(0),
            stop_loss_price: opts
                .stop_loss
                .map(|v| num::format(num::adjust(v, m.precision.price))),
            take_profit_price: opts
                .take_profit
                .map(|v| num::format(num::adjust(v, m.precision.price))),
            loss_trend: opts
                .stop_loss
                .map(|_| trend(opts.sl_trigger_type.or(opts.trigger_type))),
            profit_trend: opts
                .take_profit
                .map(|_| trend(opts.tp_trigger_type.or(opts.trigger_type))),
        };
        let receipt = OrderIdentityReceipt {
            symbol: opts.symbol.clone(),
            kind: OrderIdentityKind::ClientOrderId,
            identity: payload.external_oid.clone(),
        };
        Ok((json(&payload)?, receipt))
    }
    fn placement(
        &mut self,
        cx: &Cx<'_, Pending>,
        mut opts: PlaceOrderOpts,
    ) -> Result<Step, String> {
        let m = cx
            .store
            .market(&opts.symbol)
            .ok_or_else(|| format!("Market {} not found", opts.symbol))?;
        if matches!(
            opts.kind,
            OrderType::Conditional | OrderType::TrailingStopLoss
        ) {
            return Err(
                "MEXC opening conditional and trailing-stop placement is not implemented".into(),
            );
        }
        let stop = matches!(opts.kind, OrderType::StopLoss | OrderType::TakeProfit);
        // Only an explicit close with no amount means the whole position, in native contracts,
        // as a full-position stop does below. A reduce-only order is never widened: a size the
        // page sized down to 0 stays refused rather than closing more than the user asked.
        if !stop && opts.amount == 0.0 && opts.close == Some(true) {
            let target = if opts.side == OrderSide::Sell {
                PositionSide::Long
            } else {
                PositionSide::Short
            };
            let p = cx
                .store
                .positions()
                .iter()
                .find(|p| p.symbol == opts.symbol && p.side == target && p.contracts > 0.0)
                .ok_or_else(|| "MEXC close requires an open position".to_owned())?;
            opts.amount = num::adjust(
                p.contracts / m.contract_size.unwrap_or(1.0),
                self.volume_units.get(&opts.symbol).copied().unwrap_or(1.0),
            );
            opts.reduce_only = Some(true);
        }
        // A reduce-only order can only close the leg on its far side (a buy closes a short);
        // MEXC's close sides would otherwise rest against nothing, so it is refused here.
        if !stop && opts.reduce_only == Some(true) {
            let target = if opts.side == OrderSide::Sell {
                PositionSide::Long
            } else {
                PositionSide::Short
            };
            if !cx
                .store
                .positions()
                .iter()
                .any(|p| p.symbol == opts.symbol && p.side == target && p.contracts > 0.0)
            {
                return Err(format!(
                    "MEXC reduce-only {} needs an open {} position on {} to reduce",
                    if opts.side == OrderSide::Sell {
                        "sell"
                    } else {
                        "buy"
                    },
                    if target == PositionSide::Long {
                        "long"
                    } else {
                        "short"
                    },
                    opts.symbol
                ));
            }
        }
        if !opts.amount.is_finite() || opts.amount < 0.0 || (!stop && opts.amount == 0.0) {
            return Err("MEXC order requires a positive native amount".into());
        }
        for value in [
            opts.price,
            opts.trigger_price,
            opts.stop_loss,
            opts.take_profit,
        ]
        .into_iter()
        .flatten()
        {
            if !value.is_finite() || value <= 0.0 {
                return Err("MEXC order requires a positive price".into());
            }
        }
        if !stop {
            if opts.kind == OrderType::Limit && opts.price.is_none() {
                return Err("MEXC limit order requires a positive price".into());
            }
            let (body, receipt) = self.regular_body(cx, &opts, false)?;
            return Ok(Step {
                receipts: vec![receipt],
                path: SUBMIT,
                body,
                call: Call::Place {
                    opts,
                    scope: Scope::Regular,
                    amend: None,
                },
            });
        }
        opts.reduce_only = Some(true);
        let trigger = opts
            .trigger_price
            .or(opts.price)
            .filter(|v| *v > 0.0)
            .ok_or_else(|| "MEXC stop requires a positive trigger price".to_owned())?;
        let trigger_price = num::format(num::adjust(trigger, m.precision.price));
        let target = if opts.side == OrderSide::Sell {
            PositionSide::Long
        } else {
            PositionSide::Short
        };
        if opts.amount == 0.0 {
            let p = cx
                .store
                .positions()
                .iter()
                .find(|p| p.symbol == opts.symbol && p.side == target && p.contracts > 0.0)
                .ok_or_else(|| "MEXC full-position stop requires an open position".to_owned())?;
            let position_id = self.account.native_ids.get(&p.id).ok_or_else(|| {
                "MEXC full-position stop requires a native position id".to_owned()
            })?;
            #[derive(Serialize)]
            #[serde(rename_all = "camelCase")]
            struct Stop<'a> {
                position_id: &'a str,
                vol: f64,
                loss_trend: u8,
                profit_trend: u8,
                #[serde(skip_serializing_if = "Option::is_none")]
                stop_loss_price: Option<String>,
                #[serde(skip_serializing_if = "Option::is_none")]
                take_profit_price: Option<String>,
                profit_loss_vol_type: &'static str,
                vol_type: u8,
                #[serde(skip_serializing_if = "Option::is_none")]
                take_profit_type: Option<u8>,
                #[serde(skip_serializing_if = "Option::is_none")]
                stop_loss_type: Option<u8>,
            }
            let take = opts.kind == OrderType::TakeProfit;
            let vol = num::adjust(
                p.contracts / m.contract_size.unwrap_or(1.0),
                self.volume_units.get(&opts.symbol).copied().unwrap_or(1.0),
            );
            if !vol.is_finite() || vol <= 0.0 {
                return Err("MEXC full-position stop requires a positive native volume".into());
            }
            let body = json(&Stop {
                position_id,
                vol,
                loss_trend: if take {
                    1
                } else {
                    trend(opts.sl_trigger_type.or(opts.trigger_type))
                },
                profit_trend: if take {
                    trend(opts.tp_trigger_type.or(opts.trigger_type))
                } else {
                    1
                },
                stop_loss_price: (!take).then(|| trigger_price.clone()),
                take_profit_price: take.then_some(trigger_price),
                profit_loss_vol_type: "SAME",
                vol_type: 2,
                take_profit_type: take.then_some(0),
                stop_loss_type: (!take).then_some(0),
            })?;
            return Ok(Step {
                receipts: Vec::new(),
                path: STOP,
                body,
                call: Call::Place {
                    opts,
                    scope: Scope::Stop,
                    amend: None,
                },
            });
        }
        let vol = num::adjust(
            opts.amount,
            self.volume_units.get(&opts.symbol).copied().unwrap_or(1.0),
        );
        let step = self.volume_units.get(&opts.symbol).copied().unwrap_or(1.0);
        if vol < step {
            return Err(below_minimum(step, m));
        }
        if vol * m.contract_size.unwrap_or(1.0) > m.limits.amount.max {
            return Err("MEXC stop amount exceeds native volume limits".into());
        }
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Plan<'a> {
            symbol: &'a str,
            vol: f64,
            leverage: f64,
            side: u8,
            open_type: u8,
            trigger_price: String,
            trigger_type: u8,
            execute_cycle: u8,
            order_type: u8,
            trend: u8,
            position_mode: u8,
            reduce_only: bool,
        }
        let take = opts.kind == OrderType::TakeProfit;
        let gte = (take && opts.side == OrderSide::Sell) || (!take && opts.side == OrderSide::Buy);
        let body = json(&Plan {
            symbol: &m.id,
            vol,
            leverage: num::clamp_leverage(
                self.leverage_for(&opts),
                m.limits.leverage.min,
                m.limits.leverage.max,
            )?,
            side: native_side(opts.side, true),
            open_type: if self.order_rails(&opts.symbol).isolated {
                1
            } else {
                2
            },
            trigger_price,
            trigger_type: if gte { 1 } else { 2 },
            execute_cycle: 2,
            order_type: 5,
            trend: trend(
                (if take {
                    opts.tp_trigger_type
                } else {
                    opts.sl_trigger_type
                })
                .or(opts.trigger_type),
            ),
            position_mode: if cx.store.hedged() { 1 } else { 2 },
            reduce_only: true,
        })?;
        Ok(Step {
            receipts: Vec::new(),
            path: PLAN,
            body,
            call: Call::Place {
                opts,
                scope: Scope::Plan,
                amend: None,
            },
        })
    }
    fn place_steps(
        &mut self,
        cx: &Cx<'_, Pending>,
        orders: Vec<PlaceOrderOpts>,
        allow_batch: bool,
    ) -> Result<VecDeque<Step>, String> {
        if orders.iter().any(|order| {
            order.bybit_bbo.is_some() || order.bybit_slippage_tolerance_ticks.is_some()
        }) {
            return Err("Bybit BBO and TickSize controls are not supported by MEXC".into());
        }
        if orders.iter().any(|o| o.client_order_id.is_some()) {
            return Err("mexc cannot honor a caller clientOrderId".into());
        }
        // AGT-115: stop bodies carry only their own trigger, so attached legs would be
        // dropped; refuse the whole command before any write.
        if orders
            .iter()
            .any(PlaceOrderOpts::stop_entry_with_attached_legs)
        {
            return Err(stop_entry_legs_refusal("MEXC"));
        }
        let steps: VecDeque<_> = orders
            .iter()
            .cloned()
            .map(|o| self.placement(cx, o))
            .collect::<Result<_, _>>()?;
        if allow_batch
            && !orders.is_empty()
            && !self.trading.batch_denied
            && orders
                .iter()
                .all(|o| matches!(o.kind, OrderType::Limit | OrderType::Market))
        {
            let mut batch = VecDeque::new();
            for orders in orders.chunks(50) {
                let (bodies, receipts): (Vec<_>, Vec<_>) = orders
                    .iter()
                    .map(|o| self.regular_body(cx, o, true))
                    .collect::<Result<Vec<_>, _>>()?
                    .into_iter()
                    .unzip();
                batch.push_back(Step {
                    receipts,
                    path: BATCH,
                    body: format!("[{}]", bodies.join_with(",")),
                    call: Call::Batch {
                        orders: orders.to_vec(),
                    },
                });
            }
            Ok(batch)
        } else {
            Ok(steps)
        }
    }
    fn cancel_steps(&self, cx: &Cx<'_, Pending>, ids: &[String]) -> Result<VecDeque<Step>, String> {
        let mut stops: Vec<String> = Vec::new();
        let mut groups: [Vec<&Order>; 3] = Default::default();
        for id in ids {
            let o = cx
                .store
                .order(id)
                .ok_or_else(|| format!("MEXC order {id} not found"))?;
            let group = if self.account.stop_ids.contains(id) {
                // Both sides of one order: MEXC has one ID for them.
                let native = protection::alias(id).0;
                if stops.iter().any(|known| known == native) {
                    continue;
                }
                stops.push(native.to_owned());
                0
            } else if self.account.plan_ids.contains(id) {
                1
            } else {
                2
            };
            groups[group].push(o);
        }
        let mut steps = VecDeque::new();
        for (group, orders) in groups.iter().enumerate() {
            for orders in orders.chunks(50) {
                let mut ids: Vec<_> = orders.iter().map(|o| o.id.clone()).collect();
                let (path, body) = match group {
                    0 => {
                        #[derive(Serialize)]
                        #[serde(rename_all = "camelCase")]
                        struct C<'a> {
                            stop_plan_order_id: &'a str,
                        }
                        (
                            "/api/v1/private/stoporder/cancel",
                            json(
                                &ids.iter()
                                    .map(|id| C {
                                        stop_plan_order_id: protection::alias(id).0,
                                    })
                                    .collect::<Vec<_>>(),
                            )?,
                        )
                    }
                    1 => {
                        #[derive(Serialize)]
                        #[serde(rename_all = "camelCase")]
                        struct C<'a> {
                            symbol: &'a str,
                            order_id: &'a str,
                        }
                        (
                            "/api/v1/private/planorder/cancel",
                            json(
                                &orders
                                    .iter()
                                    .map(|o| C {
                                        symbol: &cx.store.market(&o.symbol).unwrap().id,
                                        order_id: &o.id,
                                    })
                                    .collect::<Vec<_>>(),
                            )?,
                        )
                    }
                    _ => ("/api/v1/private/order/cancel", json(&ids)?),
                };
                if group == 0 {
                    ids = self.listed_rows(cx, &ids);
                }
                steps.push_back(Step {
                    receipts: Vec::new(),
                    path,
                    body,
                    call: Call::Cancel {
                        ids,
                        regular: group == 2,
                    },
                });
            }
        }
        Ok(steps)
    }
    fn settings_steps(
        &self,
        cx: &Cx<'_, Pending>,
        symbol: &str,
        leverage: Option<f64>,
        isolated: Option<bool>,
        selected_side: Option<PositionSide>,
    ) -> Result<VecDeque<Step>, String> {
        let m = cx
            .store
            .market(symbol)
            .ok_or_else(|| format!("Market {symbol} not found"))?;
        let r = self.order_rails(symbol);
        let keep_leverage = leverage.is_none();
        let keep_margin = isolated.is_none();
        let mut steps = VecDeque::new();
        for position_type in [1, 2] {
            let side = if position_type == 1 {
                PositionSide::Long
            } else {
                PositionSide::Short
            };
            if selected_side.is_some_and(|selected| selected != side) {
                continue;
            }
            let leverage = num::clamp_leverage(
                leverage.unwrap_or(if position_type == 1 { r.long } else { r.short }),
                m.limits.leverage.min,
                m.limits.leverage.max,
            )?;
            let next_isolated = isolated.unwrap_or(r.isolated);
            let native = cx
                .store
                .positions()
                .iter()
                .find(|p| p.symbol == symbol && p.side == side && p.contracts > 0.0)
                .and_then(|p| self.account.native_ids.get(&p.id));
            #[derive(Serialize)]
            #[serde(rename_all = "camelCase")]
            struct Change<'a> {
                #[serde(skip_serializing_if = "Option::is_none")]
                position_id: Option<&'a str>,
                #[serde(skip_serializing_if = "Option::is_none")]
                symbol: Option<&'a str>,
                #[serde(skip_serializing_if = "Option::is_none")]
                position_type: Option<u8>,
                leverage: f64,
                #[serde(skip_serializing_if = "Option::is_none")]
                open_type: Option<u8>,
            }
            let body = json(&Change {
                position_id: native.map(String::as_str),
                symbol: native.is_none().then_some(&m.id),
                position_type: native.is_none().then_some(position_type),
                leverage,
                open_type: if native.is_none() || isolated.is_some() {
                    Some(if next_isolated { 1 } else { 2 })
                } else {
                    None
                },
            })?;
            steps.push_back(Step {
                receipts: Vec::new(),
                path: "/api/v1/private/position/change_leverage",
                body,
                call: Call::Leverage {
                    symbol: symbol.into(),
                    position_type,
                    leverage,
                    isolated: next_isolated,
                    keep_leverage,
                    keep_margin,
                },
            });
        }
        Ok(steps)
    }
    pub fn trade_command(&mut self, cx: &mut Cx<'_, Pending>, command: Command) {
        let mut refusal_kind = None;
        let mut protection = None;
        let total_orders = match &command {
            Command::PlaceOrders { orders, .. } => orders.len(),
            Command::AmendOrder { .. } => 1,
            _ => 0,
        };
        let (command, steps, gap) = match command {
            Command::PlaceOrders { command, orders } => {
                let multiple = orders.len() > 1;
                let result = self.place_steps(cx, orders, multiple);
                (command, result, if multiple { 1500.0 } else { 450.0 })
            }
            Command::CancelOrders { command, ids } => {
                let result = match self.other_side_kept(cx, &ids) {
                    Some(refusal) => {
                        refusal_kind = Some(ErrorKind::Unsupported);
                        Err(refusal)
                    }
                    None => self.cancel_steps(cx, &ids),
                };
                (command, result, 0.0)
            }
            // The trader's own "cancel anyway" after that refusal.
            Command::CancelOrdersWithoutStop { command, ids } => {
                (command, self.cancel_steps(cx, &ids), 0.0)
            }
            Command::AmendOrder {
                command,
                id,
                price,
                amount,
            } => {
                let result = (|| {
                    let (native_id, leg) = protection::alias(&id);
                    // One side of a stop order that holds both has a row of its own.
                    let side = (cx.store.order(&id))
                        .filter(|_| leg.is_some() && self.account.stop_ids.contains(&id));
                    let same_size = side.is_some_and(|o| {
                        amount == o.extra.as_ref().and_then(|extra| extra.remaining_native)
                            || amount == Some(o.amount)
                    });
                    if side.is_some() && amount.is_some() && !same_size {
                        return Err("The size was not changed: MEXC keeps this stop loss and take profit in one order. To change the size, cancel both and place them again".into());
                    }
                    let amount = amount.filter(|_| side.is_none());
                    let o = side
                        .or_else(|| cx.store.order(native_id))
                        .ok_or_else(|| format!("MEXC order {id} not found"))?;
                    if o.status != OrderStatus::Open {
                        return Err("MEXC only amends open orders".into());
                    }
                    if protection::protected(o) || leg.is_some() {
                        if o.filled != 0. {
                            return Err(
                                "MEXC filled protective order cannot be edited; stop not changed"
                                    .into(),
                            );
                        }
                        let scope = if side.is_some() || self.account.stop_ids.contains(native_id) {
                            Scope::Stop
                        } else if self.account.plan_ids.contains(native_id) {
                            Scope::Plan
                        } else {
                            Scope::Regular
                        };
                        if scope == Scope::Stop && o.amount == 0. {
                            let side = if o.side == OrderSide::Sell {
                                PositionSide::Long
                            } else {
                                PositionSide::Short
                            };
                            if !cx
                                .store
                                .positions()
                                .iter()
                                .any(|p| p.symbol == o.symbol && p.side == side && p.contracts > 0.)
                            {
                                refusal_kind = Some(ErrorKind::VenueUnavailable);
                                return Err("MEXC position not loaded yet; try again in a moment. The order is unchanged".into());
                            }
                        }
                        protection = Some(Box::new(protection::Edit {
                            observed: o.clone(),
                            scope,
                            leg,
                            price: price.map(|p| {
                                num::adjust(
                                    p,
                                    cx.store.market(&o.symbol).map_or(0., |m| m.precision.price),
                                )
                            }),
                            amount,
                            native: String::new(),
                            replacement: None,
                            restore: None,
                            canceled: false,
                            cancel_proven: false,
                            restoring: false,
                            refusal: None,
                            started: cx.now,
                        }));
                        return Ok(VecDeque::from([Step {
                            receipts: vec![],
                            path: "",
                            body: String::new(),
                            call: Call::ProtectiveRead {
                                page: 1,
                                after_cancel: false,
                                attempt: 0,
                            },
                        }]));
                    }
                    let opts = PlaceOrderOpts {
                        symbol: o.symbol.clone(),
                        kind: o.kind,
                        side: o.side,
                        amount: amount.unwrap_or_else(|| {
                            o.extra.as_ref().and_then(|e| e.remaining_native).unwrap_or(
                                o.remaining
                                    / cx.store
                                        .market(&o.symbol)
                                        .and_then(|m| m.contract_size)
                                        .unwrap_or(1.0),
                            )
                        }),
                        price: price.or(Some(o.price)),
                        trigger_price: None,
                        reduce_only: Some(o.reduce_only),
                        time_in_force: o.time_in_force,
                        trigger_type: o.trigger_type,
                        tp_trigger_type: o.extra.as_ref().and_then(|e| e.tp_trigger_type),
                        sl_trigger_type: o.extra.as_ref().and_then(|e| e.sl_trigger_type),
                        stop_loss: o.stop_loss,
                        take_profit: o.take_profit,
                        client_order_id: None,
                        close: o.close,
                        stp_mode: None,
                        max_slippage_pct: None,
                        bybit_bbo: None,
                        bybit_slippage_tolerance_ticks: None,
                        implied_volatility: None,
                        attached_stop_scope: None,
                        replaces_order_id: None,
                    };
                    // Checked before the cancel: a replacement below the minimum would lose the order.
                    let contract = cx
                        .store
                        .market(&o.symbol)
                        .and_then(|m| m.contract_size)
                        .unwrap_or(1.0);
                    let left = match amount {
                        Some(total) => {
                            safe_cex_engine::num::left_of_total(total, o.filled / contract)?
                        }
                        None => opts.amount,
                    };
                    // Native full-position stops use zero as a sentinel; placement resolves
                    // and validates the live position quantity before any cancellation.
                    let full_position_stop =
                        opts.amount == 0.0 && self.account.stop_ids.contains(&id);
                    if full_position_stop {
                        let target = if o.side == OrderSide::Sell {
                            PositionSide::Long
                        } else {
                            PositionSide::Short
                        };
                        if !cx
                            .store
                            .positions()
                            .iter()
                            .any(|p| p.symbol == o.symbol && p.side == target && p.contracts > 0.0)
                        {
                            refusal_kind = Some(ErrorKind::VenueUnavailable);
                            return Err("MEXC position not loaded yet; try again in a moment. The order is unchanged".into());
                        }
                    } else {
                        replacement_fits(cx, &o.symbol, left)
                            .map_err(|error| format!("{error}; the order is unchanged"))?;
                    }
                    let band = opts.price.and_then(|price| self.band_step(cx, o, price));
                    let mut replacement = self.placement(cx, opts)?;
                    if let Call::Place { amend, .. } = &mut replacement.call {
                        *amend = Some(AmendIntent {
                            id: id.clone(),
                            amount,
                        });
                    }
                    let mut steps = self.cancel_steps(cx, &[id])?;
                    steps.push_back(replacement);
                    if let Some(band) = band {
                        steps.push_front(band);
                    }
                    // Not known is never "none": the replacement would go out without it.
                    let known = (o.extra.as_ref())
                        .is_some_and(|extra| extra.stop_loss_known && extra.take_profit_known);
                    if o.kind == OrderType::Limit && !known {
                        let market = (cx.store.market(&o.symbol))
                            .ok_or_else(|| format!("Market {} not found", o.symbol))?;
                        steps.push_front(Step {
                            receipts: vec![],
                            path: "",
                            body: String::new(),
                            call: Call::LegsRead {
                                id: o.id.clone(),
                                market: market.id.clone(),
                                page: 1,
                            },
                        });
                    }
                    Ok(steps)
                })();
                (command, result, 450.0)
            }
            Command::CancelSymbolOrders { command, symbol } => {
                let result = (|| {
                    let m = cx
                        .store
                        .market(&symbol)
                        .ok_or_else(|| format!("Market {symbol} not found"))?;
                    let regular: Vec<_> = cx
                        .store
                        .orders()
                        .iter()
                        .filter(|o| {
                            o.symbol == symbol
                                && !self.account.stop_ids.contains(&o.id)
                                && !self.account.plan_ids.contains(&o.id)
                        })
                        .map(|o| o.id.clone())
                        .collect();
                    #[derive(Serialize)]
                    struct Cancel<'a> {
                        symbol: &'a str,
                    }
                    let mut steps = VecDeque::from([Step {
                        receipts: Vec::new(),
                        path: "/api/v1/private/order/cancel_all",
                        body: json(&Cancel { symbol: &m.id })?,
                        call: Call::Cancel {
                            ids: regular,
                            regular: false,
                        },
                    }]);
                    for (path, is_stop) in [
                        ("/api/v1/private/planorder/cancel_all", false),
                        ("/api/v1/private/stoporder/cancel_all", true),
                    ] {
                        let ids = cx
                            .store
                            .orders()
                            .iter()
                            .filter(|o| {
                                o.symbol == symbol
                                    && if is_stop {
                                        self.account.stop_ids.contains(&o.id)
                                    } else {
                                        self.account.plan_ids.contains(&o.id)
                                    }
                            })
                            .map(|o| o.id.clone())
                            .collect();
                        steps.push_back(Step {
                            receipts: Vec::new(),
                            path,
                            body: json(&Cancel { symbol: &m.id })?,
                            call: Call::Cancel {
                                ids,
                                regular: false,
                            },
                        });
                    }
                    Ok(steps)
                })();
                (command, result, 0.0)
            }
            Command::SetLeverage {
                command,
                symbol,
                leverage,
                side,
            } => (
                command,
                if leverage.is_finite() && leverage > 0.0 {
                    self.settings_steps(cx, &symbol, Some(leverage), None, side)
                } else {
                    Err("Invalid leverage".into())
                },
                0.0,
            ),
            Command::SetMarginType {
                command,
                symbol,
                isolated,
            } => (
                command,
                self.settings_steps(cx, &symbol, None, Some(isolated), None),
                0.0,
            ),
            Command::SetPositionMode {
                command,
                hedged,
                symbol: _,
            } => {
                #[derive(Serialize)]
                #[serde(rename_all = "camelCase")]
                struct Mode {
                    position_mode: u8,
                }
                (
                    command,
                    json(&Mode {
                        position_mode: if hedged { 1 } else { 2 },
                    })
                    .map(|body| {
                        VecDeque::from([Step {
                            receipts: Vec::new(),
                            path: "/api/v1/private/position/change_position_mode",
                            body,
                            call: Call::Mode { hedged },
                        }])
                    }),
                    0.0,
                )
            }
            _ => return,
        };
        if let Err(error) = &steps {
            let Ok(context) = cx.admit_http_command(local_mutation_policy()) else {
                return;
            };
            let _ = cx.command_error_context(&context, error);
            let mut error = not_sent(error.as_str());
            if let Some(kind) = refusal_kind {
                error = error.kind(kind);
            }
            let _ = cx.fail_context(&context, error);
            return;
        }
        if self.credentials.is_none() {
            let Ok(context) = cx.admit_http_command(local_mutation_policy()) else {
                return;
            };
            let _ = cx.fail_context(
                &context,
                not_sent("MEXC trading needs an API key").kind(ErrorKind::AuthInvalid),
            );
            return;
        }
        if let Ok(steps) = steps {
            let replaces = steps.iter().find_map(|step| match &step.call {
                Call::Place {
                    opts,
                    amend: Some(_),
                    ..
                } => Some(opts.symbol.clone()),
                _ => None,
            });
            let managed = if protection.as_ref().is_some_and(|edit| {
                edit.scope == Scope::Stop
                    || (edit.scope == Scope::Plan
                        && edit.leg.is_none()
                        && edit.observed.reduce_only)
            }) {
                match self.protective_owner(
                    cx,
                    self.trading.active.is_some() || !self.trading.queue.is_empty(),
                ) {
                    Ok(run) => Some(run),
                    Err(managed::OwnerError::MissingCredential) => {
                        if let Ok(context) = cx.admit_http_command(local_mutation_policy()) {
                            let _=cx.fail_context(&context,not_sent("MEXC protective edit needs valid read and primary signing credentials").kind(ErrorKind::AuthInvalid));
                        }
                        return;
                    }
                    Err(managed::OwnerError::Entry) => return,
                }
            } else {
                None
            };
            self.trading.queue.push_back(Job {
                command,
                steps,
                ids: vec![],
                gap,
                total_orders,
                failed_index: None,
                effective: false,
                replaces,
                protection,
                settings_asked: Vec::new(),
                managed,
                telemetry_request: None,
                telemetry_status: None,
            });
            self.advance_trade(cx);
        }
    }
    fn advance_trade(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.trading.waiting || self.trading.timer.is_some() {
            return;
        }
        if self.trading.active.is_none() {
            self.trading.active = self.trading.queue.pop_front();
        }
        if !self.protective_fifo_ready(cx) {
            return;
        }
        let Some(job) = self.trading.active.as_mut() else {
            return;
        };
        let Some(next) = job.steps.front() else {
            let job = self.trading.active.take().unwrap();
            if let Some(run) = job.managed {
                Self::finish_protective(cx, run, json(&job.ids).map_err(VenueError::new));
            } else {
                let result: Result<String, String> = json(&job.ids);
                match result {
                    Ok(data) => cx.done(job.command, data),
                    Err(error) => cx.fail(job.command, error),
                }
            };
            self.advance_trade(cx);
            return;
        };
        let native_next = matches!(&next.call, Call::NativeEdit);
        let submits = matches!(next.path, SUBMIT | BATCH);
        // Before the first step, so an edit does not cancel an order it could not place again.
        if let Some(symbol) = self.unread_setting() {
            self.read_setting(cx, symbol);
            return;
        }
        if let Some(timer) = self.trading.setting_timer.take() {
            cx.clear_timer(timer);
        }
        if (submits || native_next) && cx.now < self.trading.next_submit {
            let delay = self.trading.next_submit - cx.now;
            match self.protective_delay(cx, delay, Operation::Mutation) {
                Ok(true) => {}
                Ok(false) => self.trading.timer = Some(cx.set_timer(delay)),
                Err(error) => {
                    let command = self.trading.active.as_ref().unwrap().command;
                    self.trade_failed(cx, command, error.venue_error());
                }
            }
            return;
        }
        let job = self.trading.active.as_mut().unwrap();
        let mut step = job.steps.pop_front().unwrap();
        let command = job.command;
        let gap = job.gap;
        if let Call::ProtectiveRead {
            page,
            after_cancel,
            attempt,
        } = step.call
        {
            self.send_protective_read(cx, command, page, after_cancel, attempt);
            return;
        }
        if matches!(step.call, Call::BandRead { .. } | Call::LegsRead { .. }) {
            self.read_amend(
                cx,
                Request {
                    command,
                    call: step.call,
                    revision: self.account.revision,
                },
            );
            return;
        }
        if let Call::Place {
            opts,
            amend: Some(intent),
            ..
        } = &step.call
            && matches!(opts.kind, OrderType::Limit | OrderType::Market)
        {
            if cx
                .store
                .order(&intent.id)
                .is_some_and(|o| o.status == OrderStatus::Closed)
            {
                self.trade_failed(
                    cx,
                    command,
                    not_sent("MEXC original order filled during amend"),
                );
                return;
            }
            self.read_amend(
                cx,
                Request {
                    command,
                    call: Call::AmendRead {
                        opts: opts.clone(),
                        intent: intent.clone(),
                        attempt: 0,
                    },
                    revision: self.account.revision,
                },
            );
            return;
        }
        if matches!(step.path, SUBMIT | BATCH) {
            self.trading.next_submit = cx.now + gap.max(450.0);
        } else if native_next {
            self.trading.next_submit = cx.now + 500.0;
        }
        let refreshed=match step.call.clone() {
            Call::Place {mut opts,amend,..}=>{
                let amount=if let Some(amend)=amend {match cx.store.order(&amend.id) {
                    Some(o) if o.status!=OrderStatus::Closed => {let contract=cx.store.market(&o.symbol).and_then(|m|m.contract_size).unwrap_or(1.0);amend.amount.map(|total|safe_cex_engine::num::left_of_total(total,o.filled/contract)).transpose().map(|left|{opts.amount=left.unwrap_or_else(||o.extra.as_ref().and_then(|e|e.remaining_native).unwrap_or(o.remaining/contract));})},
                    _=>Err("MEXC original order filled or disappeared during amend".to_owned()),
                }}else{Ok(())};
                amount.and_then(|_|self.placement(cx,opts))
            }
            Call::Batch {orders}=>orders.iter().map(|o|self.regular_body(cx,o,true)).collect::<Result<Vec<_>,_>>().map(|rows| {
                let (bodies, receipts): (Vec<_>, Vec<_>) = rows.into_iter().unzip();
                Step { receipts, path:BATCH,body:format!("[{}]",bodies.join_with(",")),call:Call::Batch{orders}}
            }),
            Call::Leverage {symbol,position_type,leverage,isolated,keep_leverage,keep_margin}=>self.settings_steps(cx,&symbol,(!keep_leverage).then_some(leverage),(!keep_margin).then_some(isolated),Some(if position_type==1{PositionSide::Long}else{PositionSide::Short})).and_then(|steps|steps.into_iter().find(|s|matches!(&s.call,Call::Leverage {position_type:p,..}if *p==position_type)).ok_or_else(||"MEXC leverage rail missing".into())),
            _=>Ok(step),
        };
        step = match refreshed {
            Ok(step) => step,
            Err(error) => {
                self.trade_failed(cx, command, not_sent(error));
                return;
            }
        };
        self.trading.waiting = true;
        cx.command_progress(command, step.receipts);
        self.signed(
            cx,
            Method::Post,
            step.path,
            step.body,
            false,
            Pending::Trade(Request {
                command,
                call: step.call,
                revision: self.account.revision,
            }),
        );
    }
    pub fn trade_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) {
        if self
            .trading
            .read_retry
            .as_ref()
            .is_some_and(|(t, _)| *t == timer)
        {
            let (_, request) = self.trading.read_retry.take().unwrap();
            if let Call::ProtectiveRead {
                page,
                after_cancel,
                attempt,
            } = request.call
            {
                self.send_protective_read(cx, request.command, page, after_cancel, attempt);
            } else {
                self.read_amend(cx, request);
            }
            return;
        }

        if self.trading.setting_timer == Some(timer) {
            self.trading.setting_timer = None;
            if let Some(command) = self.trading.active.as_ref().map(|job| job.command) {
                self.setting_read_failed(cx, command, ErrorKind::Timeout);
            }
            return;
        }
        if self.trading.timer == Some(timer) {
            self.trading.timer = None;
            self.advance_trade(cx);
        }
    }
    pub(crate) fn note_trading_request(&mut self, command: CommandId, request: RequestId) {
        if let Some(job) = self
            .trading
            .active
            .as_mut()
            .filter(|job| job.command == command)
        {
            job.telemetry_request = Some(request);
            job.telemetry_status = None;
        }
    }
    pub(crate) fn note_trading_response(&mut self, command: CommandId, status: u16) {
        if let Some(job) = self
            .trading
            .active
            .as_mut()
            .filter(|job| job.command == command)
        {
            job.telemetry_status = Some(status);
        }
    }
    pub fn trade_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        mut error: VenueError,
    ) {
        if self
            .trading
            .active
            .as_ref()
            .is_none_or(|j| j.command != command)
        {
            return;
        }
        self.trading.waiting = false;
        if let Some(timer) = self.trading.setting_timer.take() {
            cx.clear_timer(timer);
        }
        if let Some(job) = self.trading.active.take() {
            if let Some(edit) = job.protection.as_ref()
                && (edit.canceled || error.outcome == Some(Outcome::Unknown))
                && error.protection.is_none()
            {
                error.presents = true;
                if error.outcome == Some(Outcome::Unknown) {
                    error.message = format!(
                        "Your {} protection wasn’t confirmed: {}. Check your open orders and position before adding protection.",
                        edit.observed.symbol, error.message
                    );
                } else {
                    error.protection = Some(safe_cex_engine::error::Protection::Unprotected);
                    error.message = format!(
                        "Your {} protection must be re-placed: {}; the original protection is no longer open",
                        edit.observed.symbol, error.message
                    );
                }
            }
            if job.effective
                && job.ids.is_empty()
                && let Some(symbol) = &job.replaces
            {
                let gone = safe_cex_engine::error::order_gone_text(
                    symbol,
                    error.outcome == Some(Outcome::Unknown),
                );
                error.message = format!("{}; {gone}", error.message);
            }
            if (job.effective || !job.ids.is_empty())
                && matches!(error.outcome, Some(Outcome::Rejected | Outcome::NotSent))
            {
                error.outcome = None;
            }
            let failed_index = job.failed_index.unwrap_or(job.ids.len());
            // Engine-sealed managed failures never reach trade_failed; the hook reports them.
            if error.outcome == Some(Outcome::Unknown)
                && let Some(request) = job.telemetry_request
            {
                let event = crate::unknown_outcome::native(
                    command,
                    request,
                    job.telemetry_status,
                    &job.ids,
                );
                cx.event(event.level, event.code, event.message, event.fields);
            }
            if let Some(run) = job.managed {
                Self::finish_protective(
                    cx,
                    run,
                    Err(error.partial(&job.ids, job.total_orders, failed_index)),
                );
            } else {
                cx.fail(
                    command,
                    error.partial(&job.ids, job.total_orders, failed_index),
                );
            }
        }
        self.advance_trade(cx);
    }
    /// The trading reads that precede a write: an amended order, or MEXC's band before a cancel.
    /// A waiting entry goes on to its cancel only once the list shows nothing attached to it.
    fn legs_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        response: Response<'_>,
    ) {
        let Call::LegsRead { id, market, page } = &request.call else {
            return;
        };
        let mut full = false;
        let listed = (response.status == 200)
            .then(|| Envelope::checked(response.body).ok())
            .flatten()
            .and_then(|envelope| envelope.payload().ok())
            .and_then(|data| serde_json::from_str::<Vec<&serde_json::value::RawValue>>(data).ok())
            .and_then(|rows| {
                full = rows.len() == 100;
                rows.iter().find_map(|row| {
                    let raw: OrderRow<'_> = serde_json::from_str(row.get()).ok()?;
                    self.map_order(cx, &raw, Scope::Regular)
                        .filter(|order| order.id == *id)
                })
            });
        let Some(listed) = listed else {
            if full && *page < LEGS_PAGES {
                let call = Call::LegsRead {
                    id: id.clone(),
                    market: market.clone(),
                    page: page + 1,
                };
                return self.read_amend(cx, Request { call, ..request });
            }
            return self.trade_failed(cx, request.command, not_sent(LEGS_UNREAD));
        };
        cx.store.update_order(id, |order| {
            order.stop_loss = listed.stop_loss;
            order.take_profit = listed.take_profit;
            let extra = order.extra.get_or_insert_with(OrderExtra::default);
            let named = listed.extra.unwrap_or_default();
            extra.sl_trigger_type = named.sl_trigger_type;
            extra.tp_trigger_type = named.tp_trigger_type;
            extra.stop_loss_known = true;
            extra.take_profit_known = true;
        });
        if listed.stop_loss.is_some() || listed.take_profit.is_some() {
            return self.trade_failed(cx, request.command, not_sent(LEGS_FOUND));
        }
        self.trading.waiting = false;
        self.advance_trade(cx);
    }
    pub(crate) fn legs_read_failed(&mut self, cx: &mut Cx<'_, Pending>, command: CommandId) {
        self.trade_failed(cx, command, not_sent(LEGS_UNREAD));
    }
    fn read_amend(&mut self, cx: &mut Cx<'_, Pending>, request: Request) {
        let path = match &request.call {
            Call::AmendRead { intent, .. } => format!("/api/v1/private/order/get/{}", intent.id),
            // A public read: its query rides in the path, so the signed payload stays empty.
            Call::BandRead { market, .. } => format!("{BAND}?symbol={market}"),
            Call::LegsRead { market, .. } => {
                format!("/api/v1/private/order/list/open_orders/{market}")
            }
            _ => return,
        };
        let payload = match &request.call {
            Call::LegsRead { page, .. } => crate::sign::query(vec![
                ("page_num", page.to_string()),
                ("page_size", "100".into()),
            ]),
            _ => String::new(),
        };
        self.trading.waiting = true;
        self.signed(
            cx,
            Method::Get,
            &path,
            payload,
            false,
            Pending::Trade(request),
        );
    }
    fn amend_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        response: Response<'_>,
    ) {
        let Call::AmendRead {
            mut opts,
            intent,
            attempt,
        } = request.call
        else {
            return;
        };
        let result = (|| {
            if response.status != 200 {
                return Err(format!(
                    "MEXC amend reconciliation HTTP {}",
                    response.status
                ));
            }
            let envelope = Envelope::checked(response.body)?;
            let raw: OrderRow<'_> =
                serde_json::from_str(envelope.payload()?).map_err(|e| e.to_string())?;
            let order = self
                .map_order(cx, &raw, Scope::Regular)
                .ok_or_else(|| "Invalid MEXC amend order read".to_owned())?;
            if order.id != intent.id || order.symbol != opts.symbol {
                return Err("MEXC amend read returned a different order".into());
            }
            if raw.vol <= 0.0 || raw.deal_vol < 0.0 || raw.deal_vol > raw.vol {
                return Err("Invalid MEXC amend volume; replacement withheld".into());
            }
            if cx
                .store
                .order(&intent.id)
                .is_some_and(|o| o.filled > order.filled)
            {
                return Err("Stale MEXC amend fill quantity; replacement withheld".into());
            }
            if order.status == OrderStatus::Open {
                if attempt >= 5 {
                    return Err(
                        "MEXC cancellation is not yet authoritative; replacement withheld".into(),
                    );
                }
                let retry = Request {
                    command: request.command,
                    call: Call::AmendRead {
                        opts: opts.clone(),
                        intent: intent.clone(),
                        attempt: attempt + 1,
                    },
                    revision: request.revision,
                };
                let timer = cx.set_timer(200.0);
                self.trading.read_retry = Some((timer, retry));
                return Ok(None);
            }
            if order.status == OrderStatus::Closed {
                if !cx
                    .store
                    .order(&intent.id)
                    .is_some_and(|o| o.status == OrderStatus::Closed && o.filled >= order.filled)
                {
                    self.account.revision += 1;
                    self.apply_order(cx, order, Scope::Regular, self.account.revision);
                }
                return Err("MEXC original order filled during amend".into());
            }
            if cx
                .store
                .order(&intent.id)
                .is_some_and(|o| o.status == OrderStatus::Closed)
            {
                return Err("MEXC original order filled during amend".into());
            }
            if raw.state != 4.0 {
                return Err(
                    "MEXC original order became invalid during amend; replacement withheld".into(),
                );
            }
            opts.take_profit = if raw.take_profit_price.is_some() {
                order.take_profit
            } else {
                order.take_profit.or(opts.take_profit)
            };
            opts.stop_loss = if raw.stop_loss_price.is_some() {
                order.stop_loss
            } else {
                order.stop_loss.or(opts.stop_loss)
            };
            if let Some(extra) = &order.extra {
                opts.tp_trigger_type = extra.tp_trigger_type.or(opts.tp_trigger_type);
                opts.sl_trigger_type = extra.sl_trigger_type.or(opts.sl_trigger_type);
            }
            let contract = cx
                .store
                .market(&order.symbol)
                .and_then(|m| m.contract_size)
                .unwrap_or(1.0);
            let left = intent
                .amount
                .map(|total| safe_cex_engine::num::left_of_total(total, order.filled / contract))
                .transpose()?;
            opts.amount = left.unwrap_or_else(|| {
                order
                    .extra
                    .as_ref()
                    .and_then(|e| e.remaining_native)
                    .unwrap_or(0.0)
            });
            self.account.revision += 1;
            self.apply_order(cx, order, Scope::Regular, self.account.revision);
            replacement_fits(cx, &opts.symbol, opts.amount)?;
            self.placement(cx, opts).map(Some)
        })();
        match result {
            Ok(Some(step)) => {
                self.trading.active.as_mut().unwrap().steps.push_front(step);
                self.trading.waiting = false;
                self.advance_trade(cx);
            }
            Ok(None) => {}
            // A read before the replacement: nothing new was sent.
            Err(error) => self.trade_failed(cx, request.command, not_sent(error)),
        }
    }
    fn optimistic(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        opts: PlaceOrderOpts,
        id: String,
        scope: Scope,
    ) {
        // The stream may publish the accepted order before HTTP acknowledges it.
        // Reconciliation still follows every successful stop placement.
        if scope != Scope::Regular {
            self.schedule_stop_refresh(cx, &opts.symbol);
        }
        if self.account.terminal.contains_key(&id)
            || cx
                .store
                .order(&id)
                .is_some_and(|o| matches!(o.status, OrderStatus::Closed | OrderStatus::Canceled))
        {
            return;
        }
        if cx.store.order(&id).is_some() {
            if scope == Scope::Regular {
                cx.store.update_order(&id, |o| {
                    let extra = o.extra.get_or_insert_with(OrderExtra::default);
                    if !extra.take_profit_known {
                        o.take_profit = o.take_profit.or(opts.take_profit);
                    }
                    if !extra.stop_loss_known {
                        o.stop_loss = o.stop_loss.or(opts.stop_loss);
                    }
                    extra.take_profit_known = true;
                    extra.stop_loss_known = true;
                    extra.tp_trigger_type = extra
                        .tp_trigger_type
                        .or(opts.tp_trigger_type.or(opts.trigger_type));
                    extra.sl_trigger_type = extra
                        .sl_trigger_type
                        .or(opts.sl_trigger_type.or(opts.trigger_type));
                });
            }
            return;
        }
        if opts.kind == OrderType::Market {
            return;
        }
        let Some(m) = cx.store.market(&opts.symbol) else {
            return;
        };
        let size = m.contract_size.unwrap_or(1.0);
        let mut native = if scope == Scope::Stop {
            0.0
        } else {
            num::adjust(
                opts.amount,
                self.volume_units.get(&opts.symbol).copied().unwrap_or(1.0),
            )
        };
        if scope == Scope::Regular {
            native = native.max(self.volume_units.get(&opts.symbol).copied().unwrap_or(1.0));
        }
        let price = num::adjust(
            opts.trigger_price.or(opts.price).unwrap_or(0.0),
            m.precision.price,
        );
        let order = Order {
            id: id.clone(),
            parent_id: None,
            status: OrderStatus::Open,
            symbol: opts.symbol,
            kind: opts.kind,
            side: opts.side,
            price,
            amount: native * size,
            filled: 0.0,
            remaining: native * size,
            reduce_only: opts.reduce_only.unwrap_or(false) || scope != Scope::Regular,
            close: None,
            client_order_id: None,
            time_in_force: Some(opts.time_in_force.unwrap_or(TimeInForce::GoodTillCancel)),
            last_update: cx.now,
            trigger_type: match opts.kind {
                OrderType::StopLoss => opts.sl_trigger_type.or(opts.trigger_type),
                OrderType::TakeProfit => opts.tp_trigger_type.or(opts.trigger_type),
                _ => None,
            },
            take_profit: opts.take_profit,
            stop_loss: opts.stop_loss,
            extra: Some(OrderExtra {
                // Our own entry: it has what was sent with it, and nothing else.
                take_profit_known: scope == Scope::Regular,
                stop_loss_known: scope == Scope::Regular,
                tp_trigger_type: opts.tp_trigger_type.or(opts.trigger_type),
                sl_trigger_type: opts.sl_trigger_type.or(opts.trigger_type),
                remaining_native: Some(native),
                ..Default::default()
            }),
        };
        self.account.revision += 1;
        self.account
            .order_updates
            .insert(id.clone(), self.account.revision);
        if scope == Scope::Stop {
            self.account.stop_ids.insert(id.clone());
        }
        if scope == Scope::Plan {
            self.account.plan_ids.insert(id.clone());
        }
        if scope != Scope::Regular {
            self.account.placed.insert(id, cx.now);
        }
        cx.store.upsert_order(order);
    }
    pub fn trade_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        response: Response<'_>,
    ) {
        if !self
            .trading
            .active
            .as_ref()
            .is_some_and(|j| j.command == request.command)
        {
            return;
        }
        self.note_trading_response(request.command, response.status);
        if let Call::ProtectiveRead {
            page,
            after_cancel,
            attempt,
        } = request.call
        {
            self.protective_read_response(
                cx,
                request.command,
                page,
                after_cancel,
                attempt,
                response,
            );
            return;
        }
        let call = &request.call;
        let ambiguous_batch =
            matches!(call, Call::Batch { .. }) && matches!(response.status, 408 | 429 | 500..);
        let native_edit = matches!(call, Call::NativeEdit);
        let protective_write = self
            .trading
            .active
            .as_ref()
            .is_some_and(|j| j.protection.is_some());
        let guarded_regular_place = matches!(call, Call::Place { .. }) && protective_write;
        let protective_place = if let Call::ProtectivePlace { restore } = request.call {
            Some(restore)
        } else {
            None
        };
        if matches!(&request.call, Call::AmendRead { .. }) {
            self.amend_response(cx, request, response);
            return;
        }
        if let Call::BandRead { .. } = &request.call {
            self.band_response(cx, request, response);
            return;
        }
        if let Call::SettingRead { .. } = &request.call {
            self.setting_response(cx, request, response);
            return;
        }
        if let Call::LegsRead { .. } = &request.call {
            self.legs_response(cx, request, response);
            return;
        }
        let envelope = serde_json::from_str::<Envelope<'_>>(response.body);
        if let (Call::Batch { orders }, Ok(e)) = (&request.call, &envelope)
            && (200..500).contains(&response.status)
            // A permission body cannot prove an ambiguous batch was not executed.
            && !ambiguous_batch
            && e.success == Some(false)
            && (e.code == 511.0 || e.message.to_lowercase().contains("do not have access"))
        {
            self.trading.batch_denied = true;
            self.trading.waiting = false;
            let mut all = orders.clone();
            let job = self.trading.active.as_mut().unwrap();
            while let Some(step) = job.steps.pop_front() {
                if let Call::Batch { orders } = step.call {
                    all.extend(orders);
                } else {
                    job.steps.push_front(step);
                    break;
                }
            }
            match self.place_steps(cx, all, false) {
                Ok(mut steps) => {
                    steps.append(&mut self.trading.active.as_mut().unwrap().steps);
                    self.trading.active.as_mut().unwrap().steps = steps;
                    self.advance_trade(cx);
                }
                Err(error) => self.trade_failed(cx, request.command, not_sent(error)),
            }
            return;
        }
        if let Ok(e) = &envelope
            && (e.code == 510.0
                || e.message
                    .to_ascii_lowercase()
                    .contains("requests are too frequent"))
        {
            self.trading.next_submit = self.trading.next_submit.max(cx.now + 1500.0);
        }
        // Set when every failure is an explicit per-order venue refusal.
        let mut refused = false;
        let result = (|| {
            if response.status != 200 {
                let class = if protective_write {
                    "protective"
                } else {
                    "trade"
                };
                return Err(http_failure(class, response));
            }
            let e = Envelope::checked(response.body)?;
            match request.call {
                Call::NativeEdit => {
                    if let Some(data) = e.data
                        && let Some(error) = row_refusal(data.get())
                    {
                        refused = true;
                        return Err(error);
                    }
                    let edit = self
                        .trading
                        .active
                        .as_ref()
                        .unwrap()
                        .protection
                        .as_ref()
                        .unwrap();
                    let id = edit.observed.id.clone();
                    let price = edit.price;
                    let leg = edit.leg;
                    let unchanged = cx.store.order(&id) == Some(&edit.observed);
                    if unchanged {
                        cx.store.update_order(&id, |o| {
                            if crate::stop_pair::is_side(&o.id) {
                                o.price = price.unwrap_or(o.price);
                            } else if let Some(take) = leg {
                                if take {
                                    o.take_profit = price;
                                } else {
                                    o.stop_loss = price;
                                }
                            } else if let Some(price) = price {
                                o.price = price;
                            }
                        });
                    }
                    self.trading.active.as_mut().unwrap().ids.push(id);
                }
                Call::ProtectivePlace { restore } => {
                    if let Some(refusal) = row_refusal(e.payload()?) {
                        refused = true;
                        return Err(refusal);
                    }
                    let id = result_id(e.payload()?)?;
                    if id == "0" {
                        return Err("MEXC placement returned a zero order id".into());
                    }
                    let edit = self
                        .trading
                        .active
                        .as_ref()
                        .unwrap()
                        .protection
                        .as_ref()
                        .unwrap();
                    let mut order = edit.observed.clone();
                    order.id = id.clone();
                    order.status = OrderStatus::Open;
                    order.last_update = cx.now;
                    if !restore {
                        order.price = edit.price.unwrap_or(order.price);
                        if let Some(amount) = edit.amount {
                            let size = cx
                                .store
                                .market(&order.symbol)
                                .and_then(|m| m.contract_size)
                                .unwrap_or(1.);
                            order.amount = amount * size;
                            order.remaining = order.amount;
                        }
                    }
                    self.account.revision += 1;
                    self.apply_order(cx, order, edit.scope, self.account.revision);
                    self.trading.active.as_mut().unwrap().ids.push(id);
                }
                Call::Place { opts, scope, .. } => {
                    if let Some(refusal) = row_refusal(e.payload()?) {
                        refused = true;
                        return Err(refusal);
                    }
                    let id = result_id(e.payload()?)?;
                    self.optimistic(cx, opts, id.clone(), scope);
                    self.trading.active.as_mut().unwrap().ids.push(id);
                }
                Call::Batch { orders } => {
                    let rows: Vec<ResultRow<'_>> =
                        serde_json::from_str(e.payload()?).map_err(|e| e.to_string())?;
                    let mut unproven = rows.len() != orders.len();
                    let mut failures = if unproven {
                        vec!["incomplete results".to_owned()]
                    } else {
                        vec![]
                    };
                    let base = self.trading.active.as_ref().unwrap().ids.len();
                    for (index, (opts, r)) in orders.into_iter().zip(rows).enumerate() {
                        if r.error_code != 0.0 {
                            self.trading
                                .active
                                .as_mut()
                                .unwrap()
                                .failed_index
                                .get_or_insert(base + index);
                            failures.push(format!("{}: {}", r.error_code, r.error_msg));
                            continue;
                        }
                        let id = if r.order_id.is_empty() {
                            r.id.to_string()
                        } else {
                            r.order_id.to_string()
                        };
                        if id.is_empty() {
                            unproven = true;
                            failures.push("missing order id".into());
                            continue;
                        }
                        self.optimistic(cx, opts, id.clone(), Scope::Regular);
                        self.trading.active.as_mut().unwrap().ids.push(id);
                    }
                    if !failures.is_empty() {
                        refused = !unproven;
                        return Err(format!(
                            "MEXC batch order placement failed: {}",
                            failures.join_with(", ")
                        ));
                    }
                }
                Call::Cancel { ids, regular } => {
                    let rows = if regular {
                        serde_json::from_str::<Vec<ResultRow<'_>>>(e.payload()?)
                            .map_err(|e| e.to_string())?
                    } else {
                        vec![]
                    };
                    let mut errors = vec![];
                    let mut unproven = false;
                    for id in ids {
                        if regular && !rows.iter().any(|r| r.order_id == id || r.id == id) {
                            unproven = true;
                            errors.push(format!("{id}: missing cancel result"));
                            continue;
                        }
                        if let Some(row) = rows
                            .iter()
                            .find(|r| (r.order_id == id || r.id == id) && r.error_code != 0.0)
                        {
                            errors.push(format!("{id}: {}", row.error_msg));
                            continue;
                        }
                        self.account.revision += 1;
                        self.account
                            .order_updates
                            .insert(id.clone(), self.account.revision);
                        self.account
                            .terminal
                            .insert(id.clone(), (self.account.revision, cx.now));
                        self.account.placed.remove(&id);
                        if !cx
                            .store
                            .order(&id)
                            .is_some_and(|o| o.status == OrderStatus::Closed)
                        {
                            cx.store.set_order_status(&id, OrderStatus::Canceled);
                        }
                    }
                    if !errors.is_empty() {
                        refused = !unproven;
                        return Err(format!(
                            "MEXC order cancellation failed: {}",
                            errors.join_with(", ")
                        ));
                    }
                }
                Call::Leverage {
                    symbol,
                    position_type,
                    leverage,
                    isolated,
                    ..
                } => {
                    let target = if position_type == 1 {
                        PositionSide::Long
                    } else {
                        PositionSide::Short
                    };
                    if self
                        .account
                        .rail_revision
                        .get(&(symbol.clone(), target))
                        .is_some_and(|&v| v > request.revision)
                    {
                        return Ok(());
                    }
                    let isolated = if self
                        .account
                        .settings_revision
                        .get(&symbol)
                        .is_some_and(|&v| v > request.revision)
                    {
                        self.order_rails(&symbol).isolated
                    } else {
                        isolated
                    };
                    let r = self.account.rails.entry(symbol.clone()).or_default();
                    if position_type == 1 {
                        r.long = leverage;
                    } else {
                        r.short = leverage;
                    }
                    r.isolated = isolated;
                    let rails = *r;
                    self.account.revision += 1;
                    let revision = self.account.revision;
                    self.account
                        .rail_revision
                        .insert((symbol.clone(), target), revision);
                    self.account
                        .settings_revision
                        .insert(symbol.clone(), revision);
                    cx.store.update_setting(&symbol, |s| {
                        s.leverage = rails.long;
                        s.buy_leverage = Some(rails.long);
                        s.sell_leverage = Some(rails.short);
                        s.margin_type = Some(if isolated {
                            MarginType::Isolated
                        } else {
                            MarginType::Cross
                        });
                    });
                    let side = if position_type == 1 {
                        PositionSide::Long
                    } else {
                        PositionSide::Short
                    };
                    for p in cx
                        .store
                        .positions()
                        .iter()
                        .filter(|p| p.symbol == symbol && p.side == side)
                    {
                        self.account.position_updates.insert(p.id.clone(), revision);
                    }
                    cx.store.update_positions(|p| {
                        if p.symbol == symbol && p.side == side {
                            p.leverage = leverage;
                            p.margin_type = Some(if isolated {
                                MarginType::Isolated
                            } else {
                                MarginType::Cross
                            });
                        }
                    });
                }
                Call::AmendRead { .. }
                | Call::ProtectiveRead { .. }
                | Call::SettingRead { .. }
                | Call::LegsRead { .. }
                | Call::BandRead { .. } => unreachable!(),
                Call::Mode { hedged } => {
                    if self.account.mode_revision > request.revision {
                        return Ok(());
                    }
                    self.account.revision += 1;
                    self.account.mode_revision = self.account.revision;
                    cx.store.set_hedged(hedged);
                    self.refresh_account(cx, true);
                }
            }
            Ok(())
        })();
        self.trading.waiting = false;
        match result {
            Ok(()) => {
                if let Some(edit) = self
                    .trading
                    .active
                    .as_mut()
                    .and_then(|j| j.protection.as_mut())
                    && !native_edit
                    && protective_place.is_none()
                {
                    edit.canceled = true;
                }
                if protective_place == Some(true) {
                    let edit = self
                        .trading
                        .active
                        .as_ref()
                        .unwrap()
                        .protection
                        .as_ref()
                        .unwrap();
                    let mut error = VenueError::new(format!(
                        "Your {} protection is unchanged: {}; the original protection was restored",
                        edit.observed.symbol,
                        edit.refusal.as_deref().unwrap_or("replacement refused")
                    ));
                    error.protection = Some(safe_cex_engine::error::Protection::Restored);
                    error.presents = true;
                    self.trade_failed(cx, request.command, error);
                    return;
                }
                if let Some(job) = self.trading.active.as_mut() {
                    job.effective = true;
                }
                self.advance_trade(cx);
            }
            Err(error) => {
                cx.command_error(request.command, &error);
                let mut error = write_failure(
                    response.status,
                    response.body,
                    error,
                    refused,
                    protective_write,
                );
                if ambiguous_batch {
                    error.outcome = Some(Outcome::Unknown);
                }
                if protective_write && error.outcome.is_none() {
                    error.outcome = Some(Outcome::Unknown);
                }
                if (response.status == 429 || error.kind == Some(ErrorKind::RateLimited))
                    && protective_write
                {
                    error.outcome = Some(Outcome::Unknown);
                }
                if native_edit && error.outcome == Some(Outcome::Rejected) {
                    error.outcome = Some(Outcome::NotSent);
                }
                if (protective_place == Some(false) || guarded_regular_place)
                    && error.outcome == Some(Outcome::Rejected)
                    && self.start_protective_restore(cx, request.command, &error)
                {
                    return;
                }
                self.trade_failed(cx, request.command, error);
            }
        }
    }
}

/// Refused before any request was sent.
/// A band read that failed refuses the amend; the order was never touched.
pub(crate) fn band_unreadable(symbol: &str) -> String {
    format!("Your {symbol} order was not changed: MEXC's price limits couldn't be read. Try again.")
}
fn not_sent(message: impl Into<String>) -> VenueError {
    VenueError::new(message).outcome(Outcome::NotSent)
}

/// Classifies a failed write answer. 408/5xx and malformed or unproven 2xx
/// answers are Unknown; undocumented venue codes stay unset.
fn write_failure(
    status: u16,
    body: &str,
    message: String,
    refused: bool,
    protective: bool,
) -> VenueError {
    let mut error = VenueError::new(message);
    // Protective writes classify by the envelope below; their verdicts must not see this code.
    if status != 200
        && !protective
        && let Some(code) = http_venue_code(body)
    {
        error = error.venue_code(code.to_string());
    }
    let rejected = |error: VenueError, kind| error.kind(kind).outcome(Outcome::Rejected);
    match status {
        200 => {}
        400..=499 if protective && !matches!(status, 408 | 429) => {}
        401 => return rejected(error, ErrorKind::AuthInvalid),
        403 => return rejected(error, ErrorKind::AuthPermission),
        429 => return rejected(error, ErrorKind::RateLimited),
        408 => return error.outcome(Outcome::Unknown),
        400..=499 => return rejected(error, ErrorKind::Rejected),
        _ => return error.outcome(Outcome::Unknown),
    }
    let Ok(envelope) = serde_json::from_str::<Envelope<'_>>(body) else {
        return error.outcome(Outcome::Unknown);
    };
    if envelope.success == Some(true) && envelope.code == 0.0 {
        if !refused {
            return error.outcome(Outcome::Unknown);
        }
        if !protective {
            return error;
        }
        let row = envelope.data.and_then(|data| {
            match serde_json::from_str::<ResultRows<'_>>(data.get()).ok()? {
                ResultRows::One(row) => Some(row),
                ResultRows::Many(mut rows) if rows.len() == 1 => rows.pop(),
                _ => None,
            }
        });
        return match row {
            Some(row)
                if row.error_code != 0.
                    && matches!(row.id.as_ref(), "" | "0")
                    && matches!(row.order_id.as_ref(), "" | "0") =>
            {
                write_code_failure(error, row.error_code, &row.error_msg, true)
            }
            _ => error,
        };
    }
    if protective && envelope.success != Some(false) {
        return error.outcome(Outcome::Unknown);
    }
    write_code_failure(error, envelope.code, &envelope.message, protective)
}

use safe_cex_engine::classify::{CodeTable, Key, Row, Verdict};
const WRITE_CODES: CodeTable = CodeTable {
    rows: &[
        Row {
            key: Key::Int(401),
            verdict: Verdict::Refused(ErrorKind::AuthInvalid),
            only: None,
        },
        Row {
            key: Key::Int(602),
            verdict: Verdict::Refused(ErrorKind::AuthInvalid),
            only: None,
        },
        Row {
            key: Key::Int(402),
            verdict: Verdict::Refused(ErrorKind::AuthExpired),
            only: None,
        },
        Row {
            key: Key::Int(406),
            verdict: Verdict::Refused(ErrorKind::AuthPermission),
            only: None,
        },
        Row {
            key: Key::Range(701, 704),
            verdict: Verdict::Refused(ErrorKind::AuthPermission),
            only: None,
        },
        Row {
            key: Key::Int(510),
            verdict: Verdict::Refused(ErrorKind::RateLimited),
            only: None,
        },
        Row {
            key: Key::Int(600),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Range(1001, 1004),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Range(2001, 2009),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Int(2011),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Range(2013, 2015),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        Row {
            key: Key::Int(3001),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
        // "Trading forbidden" and "Open forbidden": MEXC has restricted the account.
        Row {
            key: Key::Range(6001, 6002),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: None,
        },
    ],
    success: &[Key::Int(0)],
    unlisted: Verdict::Unknown(None),
    status: &[],
};
fn write_code_failure(error: VenueError, code: f64, message: &str, protective: bool) -> VenueError {
    let rejected = |error: VenueError, kind| error.kind(kind).outcome(Outcome::Rejected);
    if protective && (!code.is_finite() || code.fract() != 0.) {
        return error.outcome(Outcome::Unknown);
    }
    let mut error = error.venue_code(code.to_string());
    if !message.is_empty() {
        error = error.venue_message(message);
    }
    if code as i64 == 3001 && !protective {
        return error;
    }
    if let Some(row) = WRITE_CODES.rows.iter().find(|row| match row.key {
        Key::Int(n) => code as i64 == n,
        Key::Range(a, b) => (a..=b).contains(&(code as i64)),
        _ => false,
    }) {
        return rejected(error, row.verdict.kind().unwrap());
    }
    match code as i64 {
        500 | 501 | 9999 => error.outcome(Outcome::Unknown),
        _ => error,
    }
}

/// A replacement below the contract minimum would be refused or sized up by placement.
fn replacement_fits(cx: &Cx<'_, Pending>, symbol: &str, native: f64) -> Result<(), String> {
    let Some(market) = cx.store.market(symbol) else {
        return Ok(());
    };
    let minimum = market.limits.amount.min / market.contract_size.unwrap_or(1.0);
    if native < minimum {
        return Err(format!(
            "MEXC replacement of {native} is below the {minimum} contract minimum"
        ));
    }
    Ok(())
}

pub(crate) fn protective_not_sent(message: impl Into<String>) -> VenueError {
    not_sent(message)
}
