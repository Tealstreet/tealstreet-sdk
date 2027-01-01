//! Ordinary (Linear, Inverse, Spot and Demo) trading on the engine's Preflight
//! and Plan core. Each command owns one genuine preflight: signed prerequisite
//! reads, then one admitted native plan whose write facts the engine journal
//! seals. Options run here too; a Hyro placement founds or joins one planned
//! execution of its retained intent (`placements`).
use super::acknowledgement::{self as ack, Answer, Row};
use super::codes::{BYBIT, MARGIN_MODE_ALREADY_SET, PROTECTIVE};
use super::partial;
use super::{
    Call, Job, LocalWrite, Planned, check_client_order_ids, describe, is_virtual, mark_canceled,
    not_sent, trade_command_id, validate_stop_triggers,
};
use crate::sign::Query;
use crate::{BybitLinear, Category, Pending, Rest, Then};
use safe_cex_engine::classify::{
    self, BatchItem, CodeTable, Intent, Native, NativeCode, ReadRetry, Released, Verdict, WriteFact,
};
use safe_cex_engine::model::{MarginType, OrderStatus, OrderType};
use safe_cex_engine::request_context::plan::{
    CallBound, CallTerms, MutationTerminalBound, RetryWindow, SerialCall, SerialPolicy, Slot,
    StepBound,
};
use safe_cex_engine::request_context::{
    Context, Credential, Error as ContextError, HttpOwnerRetirement, Operation, Plan, PlanPolicy,
    Policy, Preflight, PreflightPolicy, PreflightPurpose, ReconciliationData, ResendGrant,
    RetryEvidence, RetryPolicy, WriteResult,
};
use safe_cex_engine::setting_holds::SettingKey;
use safe_cex_engine::text::JoinWith;
use safe_cex_engine::write_plan::{ElementResult, WritePlan};
use safe_cex_engine::{
    Command, CommandId, Cx, ErrorKind, Method, Outcome, Response, TimerId, VenueError,
};
use std::collections::VecDeque;

mod cancellations;
mod close_lots;
mod placements;
pub(crate) mod price;
mod protective;
mod write_plan;
use cancellations::Cancellations;
use close_lots::Close;

/// Every native call (and its one fresh-signature resend) has a 20 s window.
const CALL_TIMEOUT_MS: u32 = 20_000;
const CALL_ATTEMPTS: u16 = 2;
/// How many of a close's calls may end it early; past them it only sends lots Bybit refuses.
const TERMINALS: usize = 64;

/// The continuation a managed ordinary request carries.
pub struct Request {
    command: CommandId,
    context: Context,
}

/// One ordinary trade command between its genuine entry and its seal.
pub(crate) struct Ordinary {
    preflight: Preflight,
    read_credential: Option<Credential>,
    write_credential: Option<Credential>,
    command: Command,
    stage: Stage,
    protection: Option<Box<partial::Readiness>>,
    /// Symbols whose current price this command has read (`price.rs`).
    priced: Vec<String>,
    hyro: Option<HyroCall>,
}

/// A Hyro placement call on its retained intent.
struct HyroCall {
    key: String,
    /// Lots this call's own reads proved absent on both axes.
    proven: Vec<bool>,
    /// The genuine caller receipt bounds lookup work, not the shared execution.
    lookup_deadline: f64,
    execution: Option<safe_cex_engine::engine::ExecutionHandle>,
    /// Every observer root of the execution: the founder's, then joiners'.
    observers: Vec<Context>,
}

enum Stage {
    Idle,
    ProtectiveRead {
        context: Context,
    },
    Price {
        symbol: String,
        context: Context,
        sent_at: f64,
    },
    Mode {
        symbol: String,
        version: u64,
        context: Context,
    },
    Plan(Box<Run>),
    /// A Hyro link-filtered read before admission.
    HyroRead {
        lot: usize,
        axis: crate::hyro::LookupAxis,
        context: Context,
        boundary: (u32, u32),
    },
}

struct Run {
    plan: Plan,
    writes: Option<WritePlan>,
    cancellations: Option<Cancellations>,
    partial: Option<Box<partial::Flow>>,
    /// Logical calls in native dispatch order.
    queue: VecDeque<Leg>,
    active: Option<Active>,
    continue_on_error: bool,
    stop_after_spot_order: bool,
    deferred_error: Option<String>,
    ids: Vec<String>,
    error: Option<VenueError>,
    /// Live rows a cancel-all did not list. The stream can lag a venue-side
    /// removal, so only an order read issued after its answer settles them.
    unlisted: Vec<String>,
    /// That read's category, once issued.
    unlisted_read: Option<Category>,
    /// That read has landed: whether it was complete.
    unlisted_landed: Option<bool>,
    unlisted_scopes: Vec<UnlistedScope>,
    /// Attached-leg clears Bybit answered "order not modified": each is done only once
    /// a read of its parent shows no such leg.
    clears: Vec<ClearCheck>,
    /// A split reduce-only market order whose later lots may find nothing left to close.
    close: Option<Close>,
}

struct ClearCheck {
    parent: String,
    symbol: String,
    stop_loss: bool,
    elements: Vec<usize>,
    effects: Vec<write_plan::EffectTarget>,
    read: ClearRead,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClearRead {
    Owed,
    Out,
    Landed(LegState),
}

/// What a read of the parent says about the leg a clear named.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum LegState {
    Gone,
    Listed,
    /// No answer, or none that shows the open parent and its leg field.
    Unproven,
}

impl ClearCheck {
    /// The failure this clear's read leaves, or nothing once the leg is proved gone.
    fn unconfirmed(&self) -> Option<VenueError> {
        let leg = if self.stop_loss {
            "stop loss"
        } else {
            "take profit"
        };
        let symbol = &self.symbol;
        let what = match self.read {
            ClearRead::Landed(LegState::Gone) => return None,
            ClearRead::Landed(LegState::Listed) => {
                format!("Bybit still shows the {leg} on your {symbol} order")
            }
            _ => format!("Bybit didn’t confirm that the {leg} on your {symbol} order is cancelled"),
        };
        Some(unknown_outcome(
            VenueError::new(format!(
                "{what}, so it may still be open. Check your open orders before trying again."
            ))
            .outcome(Outcome::Unknown),
        ))
    }
}

/// Only the open parent's own row, carrying the leg's field, says anything.
pub(crate) fn attached_leg_state(
    body: &str,
    parent: &str,
    symbol: &str,
    stop_loss: bool,
) -> LegState {
    let Ok(page) = serde_json::from_str::<crate::hyro::Page>(body) else {
        return LegState::Unproven;
    };
    let ([row], Some(0)) = (page.result.list.as_slice(), page.ret_code) else {
        return LegState::Unproven;
    };
    let open = matches!(
        &*row.order_status,
        "New" | "PartiallyFilled" | "Untriggered" | "Created" | "Active"
    );
    if row.order_id != parent || row.symbol != symbol || !open {
        return LegState::Unproven;
    }
    let price = if stop_loss {
        &row.stop_loss
    } else {
        &row.take_profit
    };
    match price.as_deref() {
        Some("") => LegState::Gone,
        Some(price) => match price.parse::<f64>() {
            Ok(0.0) => LegState::Gone,
            Ok(price) if price.is_finite() => LegState::Listed,
            _ => LegState::Unproven,
        },
        None => LegState::Unproven,
    }
}

struct UnlistedScope {
    ids: Vec<String>,
    elements: Vec<usize>,
    effects: Vec<write_plan::EffectTarget>,
}

struct Leg {
    planned: Planned,
    intent: LegIntent,
    /// The Hyro intent lot this leg sends.
    lot: Option<usize>,
    elements: Vec<usize>,
    effects: Vec<write_plan::EffectTarget>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LegIntent {
    Command,
    /// A position TP/SL setting (D1): attached TP/SL amends, placement and
    /// partial-stop trading-stop legs.
    Setting,
    /// The old order of a position-bound cancel-then-recreate (D3).
    ProtectionCancel,
    /// The half of a pair a cancel command adds again first (`pair.rs`).
    KeepPaired,
}

struct Active {
    slot: Slot,
    context: Context,
    leg: Leg,
    local: Option<LocalWrite>,
    results: Option<Vec<ElementResult>>,
    create_peers: Vec<ack::CreatePeer>,
}

fn create_peer_ids(planned: &Planned, store: &safe_cex_engine::Store) -> Vec<ack::CreatePeer> {
    if !matches!(planned.call, Call::PlaceBatch { .. }) {
        return Vec::new();
    }
    let Some(targets) = ack::batch_targets(&planned.body) else {
        return Vec::new();
    };
    store
        .orders()
        .iter()
        .filter(|order| {
            order.status == OrderStatus::Open
                && order.reduce_only
                && !is_virtual(&order.id)
                && order.remaining > 0.0
        })
        .filter_map(|order| {
            let rows: Vec<usize> = targets
                .iter()
                .enumerate()
                .filter(|(_, (symbol, side, position_idx))| {
                    // A hedged row resizes a peer only by closing its leg:
                    // Sell closes the long (1), Buy the short (2).
                    let closes = match position_idx {
                        None | Some(0) => true,
                        Some(1) => side == "Sell",
                        Some(2) => side == "Buy",
                        Some(_) => false,
                    };
                    closes && *symbol == order.symbol && *side == super::side_text(order.side)
                })
                .map(|(row, _)| row)
                .collect();
            (!rows.is_empty()).then(|| ack::CreatePeer {
                id: order.id.clone(),
                rows,
            })
        })
        .take(500)
        .collect()
}

fn unknown_outcome(mut error: VenueError) -> VenueError {
    if error.outcome == Some(Outcome::Unknown) {
        let canonical =
            "We couldn’t confirm this change. Check your open orders before trying again.";
        if !error.message.contains("Check your open orders")
            && !error.message.contains("Check Open Orders")
        {
            error.message = format!("{canonical} {}", error.message);
        }
        error.presents = true;
    }
    error
}

impl Run {
    fn failure(&mut self, error: VenueError) -> VenueError {
        // Mutation call sites normalize Unknowns; proof reads retain their diagnostics.
        match &mut self.writes {
            Some(writes) => writes.attach(error),
            None => error,
        }
    }

    fn clears_landed(&self) -> bool {
        !self.clears.is_empty()
            && self
                .clears
                .iter()
                .all(|clear| matches!(clear.read, ClearRead::Landed(_)))
    }

    /// What a read proved of one leg: applied, or this unknown.
    fn record_read(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        id: CommandId,
        elements: &[usize],
        effects: &[write_plan::EffectTarget],
        error: Option<&VenueError>,
    ) {
        let Some(journal) = &mut self.writes else {
            return;
        };
        let recorded = match error {
            None => write_plan::record_rows(
                journal,
                elements,
                effects
                    .iter()
                    .map(write_plan::EffectTarget::applied)
                    .collect(),
            ),
            Some(error) => write_plan::record_failure(journal, elements, error.clone()),
        };
        if let Err(error) = recorded {
            cx.command_error(id, format!("Bybit outcome recording unavailable: {error}"));
        }
    }

    fn report_unknown(&self, cx: &mut Cx<'_, Pending>, id: CommandId, error: &VenueError) {
        let _ = cx.inherit_plan_uncertainty(&self.plan);
        cx.command_error(id, error.message.clone());
        cx.event(
            safe_cex_engine::Level::Warn,
            "order.outcome_unknown",
            &error.message,
            vec![("command", id.into()), ("outcome", "unknown".into())],
        );
    }

    /// Each clear its read proved is done; the rest leave the command unknown.
    fn settle_clears(&mut self, cx: &mut Cx<'_, Pending>, id: CommandId) {
        for clear in std::mem::take(&mut self.clears) {
            let error = clear.unconfirmed();
            self.record_read(cx, id, &clear.elements, &clear.effects, error.as_ref());
            let Some(error) = error else {
                continue;
            };
            self.report_unknown(cx, id, &error);
            if self
                .error
                .as_ref()
                .is_none_or(|first| first.outcome != Some(Outcome::Unknown))
            {
                self.error = Some(error);
            }
        }
    }

    fn finish_failure(&mut self, cx: &mut Cx<'_, Pending>, error: VenueError) {
        let error = self.failure(error);
        let _ = cx.fail_plan(&self.plan, error);
    }
}

/// What one delivered plan call means for the rest of the plan.
enum Decision {
    Next(Vec<String>),
    ProofPoll(partial::Axis),
    /// Accepted, but these captured rows wait for the plan's order read.
    Unlisted(Vec<String>),
    /// Answered "order not modified": a read of the parent decides.
    ClearCheck(ClearCheck),
    Failed(VenueError),
    /// These lots of a close were accepted, and the rest found nothing left. `flat` when Bybit
    /// says so; otherwise a read of the position decides.
    NothingLeft {
        ids: Vec<String>,
        flat: bool,
        error: VenueError,
    },
    Resend(ResendGrant),
    Replace(
        Vec<(String, Vec<safe_cex_engine::model::OrderIdentityReceipt>)>,
        VenueError,
    ),
    Restore(Call, VenueError),
    NativeFallback(VenueError),
    /// The engine refused the fact; the plan cannot continue.
    Lost,
}

enum Gate {
    Done,
    Fail(VenueError),
}

fn internal(message: &str) -> VenueError {
    VenueError::new(message).kind(ErrorKind::Internal)
}

fn call_bound<'a>(after_refusal: &'a [StepBound<'a>]) -> CallBound<'a> {
    CallBound {
        timeout_ms: CALL_TIMEOUT_MS,
        attempts: CALL_ATTEMPTS,
        retry_window: RetryWindow::FreshAttempt,
        after_refusal,
    }
}

fn partial_call(operation: Operation, attempts: u8) -> SerialCall {
    SerialCall {
        auth: Default::default(),
        operation,
        timeout_ms: CALL_TIMEOUT_MS,
        attempts,
        pacing: None,
    }
}

pub(crate) const HYRO_RECONNECTING: &str =
    "HyroTrader account is reconnecting; wait for private state reconciliation";
const HYRO_RECOVERING: &str = "HyroTrader private state is recovering";

/// Bybit names its own clock in a recv-window refusal; it corrects ours.
pub(crate) fn server_time(message: &str) -> Option<f64> {
    message
        .find("server_timestamp[")
        .map(|at| &message[at + 17..])
        .and_then(|rest| rest.split(']').next())
        .and_then(|digits| digits.parse::<f64>().ok())
}

const MODE_MISMATCH: &str = "position idx not match position mode";

#[derive(serde::Deserialize)]
struct Fields {
    #[serde(rename = "orderLinkId", default)]
    order_link_id: Option<String>,
    #[serde(rename = "orderId", default)]
    order_id: Option<String>,
    #[serde(rename = "request", default)]
    items: Vec<Fields>,
}

/// Our own request body's identity fields.
fn fields(body: &str) -> Fields {
    serde_json::from_str(body).unwrap_or(Fields {
        order_link_id: None,
        order_id: None,
        items: Vec::new(),
    })
}

/// The amend's every field, compared with the stored open order it names: the trigger
/// against the stored trigger and any quantity against the stored size, as sent.
fn trigger_amend_matches_store(store: &safe_cex_engine::Store, body: &str) -> bool {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct TriggerAmend<'a> {
        #[serde(rename = "category")]
        _category: &'a str,
        symbol: &'a str,
        order_id: &'a str,
        trigger_price: &'a str,
        qty: Option<&'a str>,
    }
    let Ok(request) = serde_json::from_str::<TriggerAmend>(body) else {
        return false;
    };
    // Only a trigger-bearing row stores its trigger as its price; a limit's is where it fills.
    store.order(request.order_id).is_some_and(|order| {
        order.status == OrderStatus::Open
            && matches!(
                order.kind,
                OrderType::StopLoss | OrderType::TakeProfit | OrderType::Conditional
            )
            && order.price.is_finite()
            && order.price > 0.0
            && request.symbol == order.symbol
            && request.trigger_price == super::number(order.price)
            && request
                .qty
                .is_none_or(|qty| qty == super::number(order.amount))
    })
}

const TRAILING_PROFIT_UNEDITABLE: &str =
    "A Bybit trailing take-profit cannot be edited here; cancel and recreate it on Bybit";

impl BybitLinear {
    pub(crate) fn ordinary_command(&self, command: &Command) -> bool {
        trade_command_id(command).is_some()
    }

    /// The genuine command entry: one preflight before any check or read.
    pub(crate) fn start_ordinary(&mut self, cx: &mut Cx<'_, Pending>, command: Command) {
        if self.variant.is_hyro() && matches!(command, Command::PlaceOrders { .. }) {
            self.start_hyro(cx, command);
            return;
        }
        let Some(id) = trade_command_id(&command) else {
            return;
        };
        let (policy, read_credential, write_credential) = self.ordinary_preflight();
        // A refused issuance already sealed the command.
        let Ok(preflight) = cx.begin_preflight(policy) else {
            return;
        };
        match self.ordinary_gate(cx, &command) {
            Some(Gate::Done) => {
                let _ = cx.done_empty_plan(&preflight, "[]".into());
                return;
            }
            Some(Gate::Fail(error)) => {
                let _ = cx.fail_preflight(&preflight, error);
                return;
            }
            None => {}
        }
        self.trading.ordinary.insert(
            id,
            Ordinary {
                preflight,
                read_credential,
                write_credential,
                command,
                stage: Stage::Idle,
                protection: None,
                priced: Vec::new(),
                hyro: None,
            },
        );
        self.resume_ordinary(cx, id);
    }

    pub(crate) fn ordinary_preflight(
        &self,
    ) -> (PreflightPolicy, Option<Credential>, Option<Credential>) {
        let credential = |key| {
            self.select_key(key)
                .map(|(selection, identity)| selection.credential(identity.credential.clone()))
        };
        let write_credential = credential(crate::KeyUse::Write);
        let read_credential = credential(crate::KeyUse::AccountRead);
        let purpose = if write_credential.is_some() {
            PreflightPurpose::WriteAfterReads
        } else {
            PreflightPurpose::ReadOnly
        };
        let policy = PreflightPolicy {
            purpose,
            read_credential: read_credential.clone(),
            write_credential: write_credential.clone(),
        };
        (policy, read_credential, write_credential)
    }

    /// Native validation before any read or write, in the legacy order.
    // A product the account has not enabled is its configuration (as for reads).
    fn ordinary_gate(&mut self, cx: &mut Cx<'_, Pending>, command: &Command) -> Option<Gate> {
        if let Some(error) = self.config_error.clone() {
            return Some(Gate::Fail(not_sent(error)));
        }
        // A Hyro placement checks this before its first write instead: a retry
        // that only returns already-recovered identities sends nothing.
        if !self.private_ready() && !matches!(command, Command::PlaceOrders { .. }) {
            return Some(Gate::Fail(not_sent(HYRO_RECONNECTING)));
        }
        // Bybit has no edit for a trailing take-profit; a trading-stop
        // amend would replace it with an ordinary full take-profit.
        if let Command::AmendOrder { id, .. } = command
            && self.account.trailing_profit.contains(id)
        {
            return Some(Gate::Fail(not_sent(TRAILING_PROFIT_UNEDITABLE)));
        }
        let symbol = match command {
            Command::CancelSymbolOrders { symbol, .. }
            | Command::SetLeverage { symbol, .. }
            | Command::SetMarginType { symbol, .. } => Some(symbol.clone()),
            Command::AmendOrder { id, .. } => cx.store.order(id).map(|o| o.symbol.clone()),
            _ => None,
        };
        if let Some(symbol) = symbol
            && !self.category_enabled(self.category_for(&symbol))
        {
            return Some(Gate::Fail(disabled_product()));
        }
        if let Command::PlaceOrders { orders, .. } = command {
            for order in orders {
                if !self.category_enabled(self.category_for(&order.symbol)) {
                    return Some(Gate::Fail(disabled_product()));
                }
                let option = self.category_for(&order.symbol) == Category::Option;
                if !option && order.implied_volatility.is_some() {
                    return Some(Gate::Fail(not_sent(
                        "impliedVolatility is supported only on Bybit options",
                    )));
                }
                // The whole batch validates before any read: an invalid option
                // must not cost a mode read for its linear neighbours.
                if option && let Err(error) = self.format_option(cx, order) {
                    return Some(Gate::Fail(not_sent(error)));
                }
            }
            // An unpriced protective order must never become a market order.
            if let Err(error) = validate_stop_triggers(cx, orders) {
                return Some(Gate::Fail(not_sent(error)));
            }
        }
        if let Some((_, result)) = self.variant_control(command) {
            return Some(match result {
                Ok(()) => Gate::Done,
                Err(error) => Gate::Fail(not_sent(error).kind(ErrorKind::Unsupported)),
            });
        }
        if self.credentials.is_none() {
            return Some(Gate::Fail(
                not_sent("Bybit trading needs an API key").kind(ErrorKind::AuthInvalid),
            ));
        }
        if let Command::PlaceOrders { command, orders } = command
            && let Err(message) = check_client_order_ids(cx, orders)
        {
            cx.command_error(*command, message.clone());
            return Some(Gate::Fail(not_sent(message)));
        }
        None
    }

    /// A settle-coin snapshot omits flat symbols; their mode is read first.
    fn unresolved_mode(&self, cx: &Cx<'_, Pending>, command: &Command) -> Option<String> {
        // Spot has no position mode; Hyro is one-way by venue contract.
        if self.variant.is_spot() || self.variant.is_hyro() {
            return None;
        }
        match command {
            Command::PlaceOrders { orders, .. } => orders
                .iter()
                .find(|o| self.symbol_mode(&o.symbol).is_none())
                .map(|o| o.symbol.clone()),
            Command::AmendOrder { id, .. } => cx
                .store
                .order(id)
                .filter(|o| self.symbol_mode(&o.symbol).is_none())
                .map(|o| o.symbol.clone()),
            _ => None,
        }
    }

    /// Read native prerequisites, or admit the final native plan.
    fn resume_ordinary(&mut self, cx: &mut Cx<'_, Pending>, id: CommandId) {
        let Some(mut entry) = self.trading.ordinary.remove(&id) else {
            return;
        };
        if let Some(symbol) = self.unresolved_mode(cx, &entry.command) {
            self.select_category(self.category_for(&symbol));
            let read = entry.read_credential.clone();
            let context = cx.preflight_read_context(
                &entry.preflight,
                Policy {
                    operation: Operation::Read,
                    credential: read,
                    timeout_ms: CALL_TIMEOUT_MS,
                    pacing: None,
                    retry: RetryPolicy::DefinitiveRefusal,
                },
                CallTerms {
                    wait_ms: 0,
                    timeout_ms: CALL_TIMEOUT_MS,
                    attempts: CALL_ATTEMPTS,
                    retry_window: RetryWindow::FreshAttempt,
                },
            );
            let context = context
                .ok()
                .filter(|context| self.send_mode_read(cx, id, &symbol, context.clone()));
            let Some(context) = context else {
                let error =
                    internal("Bybit position-mode read was refused").outcome(Outcome::NotSent);
                let _ = cx.fail_preflight(&entry.preflight, error);
                return;
            };
            entry.stage = Stage::Mode {
                symbol,
                version: self.trading.mode_version,
                context,
            };
            self.trading.ordinary.insert(id, entry);
            return;
        }
        match self.prepare_price(cx, id, &entry) {
            Ok(Some(stage)) => {
                entry.stage = stage;
                self.trading.ordinary.insert(id, entry);
                return;
            }
            Err(error) => {
                cx.command_error(id, error.message.clone());
                let _ = cx.fail_preflight(&entry.preflight, error);
                return;
            }
            Ok(None) => {}
        }
        let job = match self.plan_job(cx, &entry.command) {
            Some(Ok(job)) => job,
            Some(Err(error)) => {
                cx.command_error(id, error.message.clone());
                let _ = cx.fail_preflight(&entry.preflight, error);
                return;
            }
            None => {
                let _ = cx.fail_preflight(&entry.preflight, not_sent("Unsupported Bybit command"));
                return;
            }
        };
        match self.prepare_protection(cx, id, &mut entry, &job) {
            Ok(Some(context)) => {
                entry.stage = Stage::ProtectiveRead { context };
                self.trading.ordinary.insert(id, entry);
                return;
            }
            Err(error) => {
                cx.command_error(id, error.message.clone());
                let _ = cx.fail_preflight(&entry.preflight, error);
                return;
            }
            Ok(None) => {}
        }
        if job.steps.is_empty() {
            let _ = cx.done_empty_plan(&entry.preflight, "[]".into());
            return;
        }
        let Some(run) = self.admit_ordinary(cx, &entry, job) else {
            let error =
                internal("Bybit couldn’t prepare this order change").outcome(Outcome::NotSent);
            let _ = cx.fail_preflight(&entry.preflight, error);
            return;
        };
        entry.stage = Stage::Plan(Box::new(run));
        self.continue_ordinary(cx, id, entry);
    }

    /// Admit the legacy mutation schedule, including declared batch fallbacks.
    fn admit_ordinary(&self, cx: &mut Cx<'_, Pending>, entry: &Ordinary, job: Job) -> Option<Run> {
        let amend_virtual =
            matches!(&entry.command, Command::AmendOrder { id, .. } if is_virtual(id));
        let mut legs = VecDeque::new();
        let mut delays = Vec::new();
        for mut step in job.steps {
            if step.requests.len() != 1 {
                return None;
            }
            delays.push(step.delay_ms.max(0.0).min(f64::from(u32::MAX)) as u32);
            let planned = step.requests.pop()?;
            let intent = match planned.call {
                // Every trading-stop leg is a position TP/SL setting (D1).
                Call::TradingStop => LegIntent::Setting,
                Call::KeepPaired { .. } => LegIntent::KeepPaired,
                Call::Amend if amend_virtual => LegIntent::Setting,
                Call::PartialStop { .. } | Call::RestorePartialStop { .. } => LegIntent::Setting,
                Call::CancelPartialStop { .. } | Call::ClearAttachedLeg { .. } => {
                    LegIntent::ProtectionCancel
                }
                _ => LegIntent::Command,
            };
            legs.push_back(Leg {
                planned,
                intent,
                lot: None,
                elements: Vec::new(),
                effects: Vec::new(),
            });
        }
        // The plan's largest batch sets its share of the batch floor (AGT-124).
        let mut batch: Option<Option<usize>> = None;
        for leg in &legs {
            if !matches!(
                leg.planned.path,
                "/v5/order/create-batch" | "/v5/order/cancel-batch"
            ) {
                continue;
            }
            let orders = match &leg.planned.call {
                Call::PlaceBatch { fallback } => Some(fallback.len()),
                Call::Cancel { ids } => Some(ids.len()),
                Call::CancelPartialStop { .. } => Some(1),
                _ => None,
            };
            batch = Some(match (batch, orders) {
                (None, orders) => orders,
                (Some(Some(largest)), Some(orders)) => Some(largest.max(orders)),
                _ => None,
            });
        }
        let pacing = batch.map(crate::pacing::batch_write_for);
        let writes = match write_plan::build(&mut legs) {
            Ok(writes) => writes,
            Err(error) => {
                if let Some(id) = trade_command_id(&entry.command) {
                    cx.command_error(id, format!("Bybit outcome reporting unavailable: {error}"));
                }
                None
            }
        };
        let fallbacks: Vec<Vec<CallBound<'_>>> = legs
            .iter()
            .map(|leg| match &leg.planned.call {
                Call::PlaceBatch { fallback } => fallback.iter().map(|_| call_bound(&[])).collect(),
                _ => Vec::new(),
            })
            .collect();
        let branches: Vec<Vec<StepBound<'_>>> = fallbacks
            .iter()
            .map(|calls| {
                calls
                    .chunks(1)
                    .map(|calls| StepBound { wait_ms: 0, calls })
                    .collect()
            })
            .collect();
        let calls: Vec<[CallBound<'_>; 1]> =
            branches.iter().map(|branch| [call_bound(branch)]).collect();
        let steps: Vec<StepBound<'_>> = calls
            .iter()
            .zip(&delays)
            .map(|(calls, wait_ms)| StepBound {
                wait_ms: *wait_ms,
                calls,
            })
            .collect();
        // The fallback keeps its raw trigger; the native leg validates its rounded trigger.
        let partial = legs.iter().find_map(|leg| match &leg.planned.call {
            Call::CancelPartialStop { guard, .. } => {
                Some(Box::new(partial::Flow::new((**guard).clone())))
            }
            _ => None,
        });
        let close = Close::of(&entry.command, |symbol| self.symbol_mode(symbol))
            .filter(|_| entry.hyro.is_none() && !self.variant.is_spot());
        // A close that Bybit says is done sends no further lots.
        let terminals: Vec<MutationTerminalBound> = close
            .iter()
            .flat_map(|_| (0..steps.len().saturating_sub(1)).take(TERMINALS))
            .map(|after_step| MutationTerminalBound { after_step })
            .collect();
        let plan = if partial.is_some() {
            cx.admit_serial_plan(
                &entry.preflight,
                partial_call(Operation::Mutation, 2),
                SerialPolicy {
                    credential: entry.write_credential.clone(),
                    pacing: None,
                    // The native refusal may be followed by a successful legacy edit.
                    // Every failed fallback still uses fail_plan; Unknown never continues.
                    refusals_complete: matches!(
                        legs.front()?.planned.call,
                        Call::NativePartialStop { .. }
                    ),
                },
            )
            .map(|(plan, _)| plan)
        } else {
            cx.admit_plan_with_terminals(
                &entry.preflight,
                &steps,
                PlanPolicy {
                    // An unproven reply seals the batch (the pre-#2012 semantics this adopts).
                    independent_calls: false,
                    operation: Operation::Mutation,
                    credential: entry.write_credential.clone(),
                    pacing,
                    retry: RetryPolicy::DefinitiveRefusal,
                },
                &terminals,
            )
        }
        .ok()?;
        // Mixed cancel/amend commands need every effect in the shared write journal.
        let cancellations = if legs
            .iter()
            .all(|leg| matches!(leg.planned.call, Call::Cancel { .. }))
        {
            Cancellations::new(
                &entry.command,
                &legs
                    .iter()
                    .flat_map(|leg| match &leg.planned.call {
                        Call::Cancel { ids } => ids.as_slice(),
                        _ => &[],
                    })
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
            )
        } else {
            None
        };
        if let Some(report) = &cancellations {
            report.retain(cx, &plan);
        }
        Some(Run {
            plan,
            writes: if cancellations.is_none() {
                writes
            } else {
                None
            },
            cancellations,
            partial,
            queue: legs,
            active: None,
            continue_on_error: job.continue_on_error,
            stop_after_spot_order: false,
            deferred_error: job.deferred_error,
            ids: Vec::new(),
            error: None,
            unlisted: Vec::new(),
            unlisted_read: None,
            unlisted_landed: None,
            unlisted_scopes: Vec::new(),
            clears: Vec::new(),
            close,
        })
    }

    fn send_mode_read(
        &self,
        cx: &mut Cx<'_, Pending>,
        id: CommandId,
        symbol: &str,
        context: Context,
    ) -> bool {
        let query = Query::new()
            .str("category", self.paths.category)
            .str("symbol", symbol)
            .into_string();
        self.send_ordinary(cx, id, context, Method::Get, "/v5/position/list", query)
    }

    /// The native recipe: today's signed request bytes, a fresh signature per
    /// attempt, and the engine's managed lifecycle.
    fn send_ordinary(
        &self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        context: Context,
        method: Method,
        path: &'static str,
        payload: String,
    ) -> bool {
        let Some(identity) = self.signing_identity(method) else {
            return false;
        };
        let mut url = format!("{}{}", self.paths.rest, path);
        if method == Method::Get && !payload.is_empty() {
            url.push('?');
            url.push_str(&payload);
        }
        let step = self.http_signer(identity.clone(), payload.clone());
        let body = (method != Method::Get).then(|| payload.clone());
        let pending = Pending {
            category: self.category,
            rest: Rest {
                path,
                payload,
                stream: false,
                signed: true,
                resent: false,
            },
            then: Then::Ordinary(Request {
                command,
                context: context.clone(),
            }),
            read: None,
        };
        cx.request_signed_managed(context, None, method, url, body, Box::new(step), pending)
            .is_ok()
    }

    /// Issue the next eligible slot, or seal a structurally complete plan.
    fn continue_ordinary(&mut self, cx: &mut Cx<'_, Pending>, id: CommandId, mut entry: Ordinary) {
        let Stage::Plan(run) = &mut entry.stage else {
            self.park(id, entry);
            return;
        };
        if run.active.is_some() {
            self.park(id, entry);
            return;
        }
        let slots = match cx.plan_slots(&run.plan) {
            Ok(slots) => slots,
            Err(error) => {
                let error = if error == ContextError::TimedOut {
                    VenueError::new("Bybit trading plan expired").kind(ErrorKind::Timeout)
                } else {
                    internal("Bybit trading plan lost its schedule")
                };
                run.finish_failure(cx, error);
                return;
            }
        };
        if slots.is_empty() {
            if run.queue.is_empty() {
                if !run.unlisted.is_empty() {
                    if run.unlisted_read.is_some() {
                        self.park(id, entry);
                        return;
                    }
                    let category = self.category;
                    run.unlisted_read = Some(category);
                    // Parked first: a refused read settles it synchronously.
                    self.park(id, entry);
                    self.reconcile_orders(cx);
                    return;
                }
                if !run.clears.is_empty() {
                    let owed: Vec<(String, String, bool)> = run
                        .clears
                        .iter_mut()
                        .filter(|clear| clear.read == ClearRead::Owed)
                        .map(|clear| {
                            clear.read = ClearRead::Out;
                            (clear.parent.clone(), clear.symbol.clone(), clear.stop_loss)
                        })
                        .collect();
                    // Parked first: a refused read settles it synchronously.
                    self.park(id, entry);
                    for (parent, symbol, stop_loss) in owed {
                        self.read_attached_leg(cx, id, parent, symbol, stop_loss);
                    }
                    return;
                }
                if run.close.as_ref().is_some_and(|close| close.unproven) {
                    Self::await_close_read(cx, run);
                    self.park(id, entry);
                    return;
                }
                // A Hyro result names every lot of the intent, earlier calls' included.
                let ids = match &entry.hyro {
                    Some(call) => self
                        .trading
                        .hyro
                        .intents
                        .get(&call.key)
                        .map_or_else(|| "[]".into(), |intent| intent.ids()),
                    None => serde_json::to_string(&run.ids).unwrap_or_default(),
                };
                let failure = run
                    .error
                    .take()
                    .or_else(|| run.deferred_error.take().map(not_sent));
                let sealed = match failure {
                    Some(error) => {
                        let error = run.failure(error);
                        cx.fail_plan(&run.plan, error).map(|()| false)
                    }
                    None => cx.done_plan(&run.plan, ids.clone()).map(|()| true),
                };
                match sealed {
                    Ok(true) => {
                        if let Some(call) = &entry.hyro {
                            self.settle_hyro(&call.key, Some(ids));
                            self.wake_hyro_waiters(cx);
                        }
                    }
                    Ok(false) => {}
                    Err(_) => {
                        run.finish_failure(cx, internal("Bybit trading plan was incomplete"));
                    }
                }
                return;
            }
            // A paced step: `on_http_plan_ready` resumes it.
            self.park(id, entry);
            return;
        }
        // A later Hyro leg waits for reconciled private state (legacy text).
        if !self.private_ready() {
            run.finish_failure(cx, not_sent(HYRO_RECOVERING));
            return;
        }
        let (Ok([slot]), Some(leg)) = (<[Slot; 1]>::try_from(slots), run.queue.pop_front()) else {
            run.finish_failure(cx, internal("Bybit trading plan is not serial"));
            return;
        };
        let context = match leg.intent {
            LegIntent::Setting => {
                cx.plan_leg_context_with_intent(&run.plan, &slot, Intent::Setting)
            }
            LegIntent::ProtectionCancel => cx.plan_protection_cancel_leg_context(&run.plan, &slot),
            LegIntent::KeepPaired => {
                let kept = match &leg.planned.call {
                    Call::KeepPaired { order } => Some(&**order),
                    _ => None,
                };
                cx.plan_cancel_cover_leg_context(&run.plan, &slot, kept)
            }
            LegIntent::Command => cx.plan_leg_context(&run.plan, &slot),
        };
        let Ok(context) = context else {
            run.finish_failure(cx, internal("Bybit trading plan refused its next leg"));
            return;
        };
        if let Some(journal) = &mut run.writes {
            let pending =
                VenueError::new("Write dispatched; awaiting outcome").outcome(Outcome::Unknown);
            if let Err(error) = write_plan::record_failure(journal, &leg.elements, pending) {
                cx.command_error(id, format!("Bybit pending outcome unavailable: {error}"));
            }
        }
        let method = if matches!(leg.planned.call, Call::PartialProof(_)) {
            Method::Get
        } else {
            Method::Post
        };
        if method == Method::Post {
            self.note_hyro_write();
            self.route_body(&leg.planned.body);
        }
        // An amend's ack publishes nothing locally; the census it asks for does (TEAL-226).
        let publishes = !matches!(
            leg.planned.call,
            Call::Amend | Call::NativePartialStop { .. } | Call::ClearAttachedLeg { .. }
        );
        let local = (publishes && self.local_order_lifecycle()).then(|| LocalWrite {
            path: leg.planned.path,
            body: leg.planned.body.clone(),
            socket: self.private.socket,
            snapshot: self.account.orders_snapshot_version,
        });
        match (&entry.hyro, leg.lot) {
            (Some(call), Some(lot)) => self.hyro_leg_sent(cx, id, call, lot, &leg.planned.receipts),
            _ => cx.command_progress(id, leg.planned.receipts.clone()),
        }
        let (path, body, lot) = (leg.planned.path, leg.planned.body.clone(), leg.lot);
        let plan = run.plan.clone();
        if run.partial.is_some()
            && matches!(
                leg.planned.call,
                Call::CancelPartialStop { .. }
                    | Call::PartialProof(_)
                    | Call::PartialStop { .. }
                    | Call::RestorePartialStop { .. }
            )
        {
            let _ = cx.present_plan_failure(
                &plan,
                "The protection edit wasn’t confirmed. Check your open orders before trying again.",
            );
        }
        let key = entry.hyro.as_ref().map(|call| call.key.clone());
        if let (Some(report), Call::Cancel { ids }) = (&mut run.cancellations, &leg.planned.call) {
            report.begin(ids);
        }
        let create_peers = create_peer_ids(&leg.planned, cx.store);
        run.active = Some(Active {
            slot,
            context: context.clone(),
            leg,
            local,
            results: None,
            create_peers,
        });
        self.park(id, entry);
        if !self.send_ordinary(cx, id, context, method, path, body) {
            // A typed pre-send refusal seals the plan in the engine; never hang.
            let failed = match &key {
                Some(key) => {
                    self.hyro_leg_unsent(key, lot);
                    self.take_hyro_live(key)
                }
                None => self.trading.ordinary.remove(&id),
            };
            let mut error = internal("Bybit trading request was refused").outcome(Outcome::NotSent);
            if let Some(mut failed) = failed
                && let Stage::Plan(run) = &mut failed.stage
            {
                if let (Some(writes), Some(active)) = (&mut run.writes, &run.active) {
                    let _ = write_plan::record_failure(writes, &active.leg.elements, error.clone());
                }
                error = run.failure(error);
            }
            let _ = cx.fail_plan(&plan, error);
        }
    }

    /// The request's category drives paths and product state.
    fn route_body(&mut self, body: &str) {
        #[derive(serde::Deserialize)]
        struct Routing<'a> {
            #[serde(borrow)]
            category: Option<&'a str>,
        }
        if let Ok(route) = serde_json::from_str::<Routing>(body)
            && let Some(category) = route.category.and_then(|value| {
                self.categories()
                    .into_iter()
                    .find(|category| category.as_str() == value)
            })
        {
            self.select_category(category);
        }
    }

    pub(crate) fn on_ordinary_plan_ready(&mut self, cx: &mut Cx<'_, Pending>, plan: &Plan) {
        let id = self
            .trading
            .ordinary
            .iter()
            .find_map(|(id, entry)| match &entry.stage {
                Stage::Plan(run) if run.plan.owner() == plan.owner() => Some(*id),
                _ => None,
            });
        if let Some(id) = id
            && let Some(entry) = self.trading.ordinary.remove(&id)
        {
            self.continue_ordinary(cx, id, entry);
            return;
        }
        if let Some((key, id, entry)) = self.take_hyro_plan(plan) {
            self.continue_ordinary(cx, id, entry);
            self.after_hyro(cx, &key, id);
        }
    }

    /// Cleanup only: the engine sealed and retired this generation.
    pub(crate) fn on_ordinary_retired(&mut self, owner: &HttpOwnerRetirement) {
        let mut settled = Vec::new();
        self.trading.ordinary.retain(|id, entry| {
            let retired = owner.matches_preflight(&entry.preflight);
            if let (true, Some(call)) = (retired, &entry.hyro) {
                settled.push((call.key.clone(), *id));
            }
            !retired
        });
        self.retire_hyro(owner, settled);
    }

    pub(crate) fn ordinary_reconciliation(
        &self,
        pending: &Pending,
    ) -> Result<ReconciliationData, ContextError> {
        if !matches!(pending.then, Then::Ordinary(_)) {
            return Err(ContextError::Invalid);
        }
        // A Hyro create keeps its link so a late ACK can be correlated;
        // other unknown effects reconcile through fenced order reads.
        let link = (self.variant.is_hyro() && pending.rest.path == "/v5/order/create")
            .then(|| fields(&pending.rest.payload).order_link_id)
            .flatten();
        ReconciliationData::new(link.unwrap_or_default())
    }

    pub(crate) fn ordinary_write_evidence(
        &self,
        pending: &Pending,
        evidence: &mut safe_cex_engine::request_context::UnprovenEvidence,
    ) {
        let Then::Ordinary(request) = &pending.then else {
            return;
        };
        let entries =
            self.trading
                .ordinary
                .values()
                .chain(self.trading.hyro.intents.values().filter_map(
                    |intent| match &intent.phase {
                        crate::hyro::Phase::Live(entry) => Some(entry.as_ref()),
                        _ => None,
                    },
                ));
        for entry in entries {
            if let Stage::Plan(run) = &entry.stage
                && run
                    .active
                    .as_ref()
                    .is_some_and(|active| active.context == request.context)
                && let Some(writes) = &run.writes
            {
                evidence.write_plan(writes);
                return;
            }
        }
    }

    pub(crate) fn ordinary_cancel_evidence(
        &self,
        request: &Request,
        evidence: &mut safe_cex_engine::request_context::UnprovenEvidence,
    ) {
        if let Some(entry) = self.trading.ordinary.get(&request.command)
            && let Stage::Plan(run) = &entry.stage
            && run
                .active
                .as_ref()
                .is_some_and(|active| active.context == request.context)
            && let Some(report) = &run.cancellations
        {
            report.unproven(evidence);
        }
    }

    pub(crate) fn on_ordinary_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        response: Response<'_>,
    ) {
        let Some(mut entry) = self.take_ordinary(&request) else {
            return;
        };
        let hyro = entry.hyro.as_ref().map(|call| call.key.clone());
        match &mut entry.stage {
            Stage::ProtectiveRead { context } if *context == request.context => {
                self.on_protective_read(cx, request.command, entry, &response)
            }
            Stage::Price { context, .. } if *context == request.context => {
                self.on_price_response(cx, request.command, entry, &response)
            }
            Stage::Mode { context, .. } if *context == request.context => {
                self.on_mode_response(cx, request.command, entry, &response)
            }
            Stage::HyroRead { context, .. } if *context == request.context => {
                self.on_hyro_read(cx, request.command, entry, &response)
            }
            Stage::Plan(run)
                if run
                    .active
                    .as_ref()
                    .is_some_and(|active| active.context == request.context) =>
            {
                self.on_leg_response(cx, request.command, entry, &response)
            }
            _ => self.park(request.command, entry),
        }
        if let Some(key) = hyro {
            self.after_hyro(cx, &key, request.command);
        }
    }

    /// The entry a continuation belongs to: a command's, or a Hyro execution's.
    fn take_ordinary(&mut self, request: &Request) -> Option<Ordinary> {
        let owner = request.context.owner();
        if let safe_cex_engine::request_context::Owner::Execution { .. } = owner {
            return self.take_hyro_owner(owner);
        }
        self.trading.ordinary.remove(&request.command)
    }

    /// Keep an entry until its next callback; a Hyro plan parks on its intent.
    fn park(&mut self, id: CommandId, entry: Ordinary) {
        if let (Some(call), Stage::Plan(_)) = (&entry.hyro, &entry.stage) {
            let key = call.key.clone();
            self.park_hyro(&key, entry);
            return;
        }
        self.trading.ordinary.insert(id, entry);
    }

    fn on_mode_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        id: CommandId,
        mut entry: Ordinary,
        response: &Response<'_>,
    ) {
        let Stage::Mode {
            symbol,
            version,
            context,
        } = std::mem::replace(&mut entry.stage, Stage::Idle)
        else {
            return;
        };
        if cx
            .validate_preflight_delivery(&entry.preflight, &context)
            .is_err()
        {
            entry.stage = Stage::Mode {
                symbol,
                version,
                context,
            };
            self.trading.ordinary.insert(id, entry);
            return;
        }
        let released = Released::Response(response);
        let mode = match ack::answer(response.body) {
            Ok(Answer::Success { result, .. }) => {
                ack::position_mode(result, &symbol).map_err(not_sent)
            }
            Ok(Answer::Refused { code, message, .. }) => {
                // Bybit's own clock is evidence; read it before sanitizing.
                let server = server_time(&message);
                // Signature diagnostics can contain the complete signed origin.
                let message = crate::signing_rejection(code, &message).unwrap_or(message);
                let native = Native {
                    code: NativeCode::Int(code),
                    message: &message,
                };
                let failure = classify::read(
                    &BYBIT,
                    released,
                    Some(&native),
                    describe((code, message.clone())),
                );
                if failure.retry == Some(ReadRetry::NativeResend)
                    && let Ok(context) = cx.preflight_retry_context(
                        &entry.preflight,
                        &context,
                        RetryEvidence::DefinitiveRefusal,
                    )
                {
                    if let Some(server) = server {
                        Self::observe_clock(cx, server);
                    }
                    if !self.send_mode_read(cx, id, &symbol, context.clone()) {
                        let _ = cx.fail_preflight(
                            &entry.preflight,
                            failure.error.outcome(Outcome::NotSent),
                        );
                        return;
                    }
                    entry.stage = Stage::Mode {
                        symbol,
                        version,
                        context,
                    };
                    self.trading.ordinary.insert(id, entry);
                    return;
                }
                Err(failure.error)
            }
            Err(_) => {
                Err(classify::read(&BYBIT, released, None, "Invalid position mode response").error)
            }
        };
        let mode = match mode {
            Ok(mode) => mode,
            Err(error) => {
                cx.command_error(id, error.message.clone());
                // A read before any write: nothing was sent.
                let _ = cx.fail_preflight(&entry.preflight, error.outcome(Outcome::NotSent));
                return;
            }
        };
        if cx
            .finish_preflight_call(&entry.preflight, &context)
            .is_err()
        {
            let error =
                internal("Bybit position-mode read lost its custody").outcome(Outcome::NotSent);
            let _ = cx.fail_preflight(&entry.preflight, error);
            return;
        }
        // A mode change while the read was out leaves this answer stale.
        if version == self.trading.mode_version {
            self.select_category(self.category_for(&symbol));
            self.account.position_modes.entry(symbol).or_insert(mode);
        }
        self.trading.ordinary.insert(id, entry);
        self.resume_ordinary(cx, id);
    }

    fn on_leg_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        id: CommandId,
        mut entry: Ordinary,
        response: &Response<'_>,
    ) {
        let Stage::Plan(run) = &mut entry.stage else {
            return;
        };
        let mut active = run.active.take().expect("matched active leg");
        if cx
            .validate_plan_delivery(&run.plan, &active.context)
            .is_err()
        {
            run.active = Some(active);
            self.park(id, entry);
            return;
        }
        let decision = if let Call::PartialProof(axis) = active.leg.planned.call {
            match run
                .partial
                .as_mut()
                .expect("proof belongs to Partial amend")
                .observe(axis, response, cx.now)
            {
                Ok(partial::Observation::Retry(axis)) => Decision::ProofPoll(axis),
                Ok(partial::Observation::Complete) => {
                    if axis == partial::Axis::Final {
                        run.queue
                            .retain(|leg| !matches!(leg.planned.call, Call::PartialProof(_)));
                    }
                    if matches!(
                        axis,
                        partial::Axis::Target | partial::Axis::TargetHistory | partial::Axis::Final
                    ) {
                        let flow = run.partial.as_mut().unwrap();
                        flow.retire(cx.store);
                        let target = flow.target_id().to_owned();
                        self.note_partial_stop_canceled(&target);
                        mark_canceled(
                            cx,
                            std::slice::from_ref(&target),
                            self.local_order_lifecycle(),
                        );
                    }
                    if axis == partial::Axis::Live {
                        let flow = run.partial.as_mut().unwrap();
                        if let Some(history) = flow.history_proof() {
                            run.queue.front_mut().unwrap().planned = history;
                        } else {
                            flow.skip_history();
                            run.queue.pop_front();
                        }
                    }
                    Decision::Next(Vec::new())
                }
                Err(failure) => {
                    // A stable prefix lets logs count failed proofs per check.
                    cx.notice(
                        safe_cex_engine::Level::Warn,
                        "partial.proof_failed",
                        format!("[proof-diag] {}", failure.reason),
                    );
                    // AGT-34: after a landed cancel the end state is exactly one live stop.
                    let flow = run.partial.as_mut().unwrap();
                    match failure.evidence {
                        // The old stop is still there (or already fired): a second would over-close.
                        partial::Evidence::Live | partial::Evidence::Executed => {
                            Decision::Failed(failure.not_replaced(flow.symbol(), flow.kind()))
                        }
                        // Unreadable evidence: one last orderId read settles it.
                        partial::Evidence::Missing
                            if axis != partial::Axis::Final && !flow.target_proven() =>
                        {
                            flow.note_failure(&failure);
                            Decision::ProofPoll(partial::Axis::Final)
                        }
                        // Still missing: the cancel landed, so the edit goes out (put-back on refusal).
                        partial::Evidence::Missing => {
                            flow.abandon_proof();
                            cx.command_error(
                                id,
                                failure.warning(flow.symbol(), flow.first_failure()),
                            );
                            // The command's result itself says a second stop may exist.
                            run.error = Some(
                                failure.second_stop_may_exist(flow.symbol(), flow.first_failure()),
                            );
                            run.queue
                                .retain(|leg| !matches!(leg.planned.call, Call::PartialProof(_)));
                            Decision::Next(Vec::new())
                        }
                    }
                }
            }
        } else {
            self.leg_decision(
                cx,
                id,
                &mut active,
                response,
                run.cancellations.as_mut(),
                run.close.as_mut(),
            )
        };
        let decision = match decision {
            Decision::Failed(error)
                if run.cancellations.is_none()
                    && !matches!(active.leg.planned.call, Call::PartialProof(_)) =>
            {
                let error = unknown_outcome(error);
                if response.status == 200 && error.outcome == Some(Outcome::Unknown) {
                    cx.event(
                        safe_cex_engine::log::Level::Warn,
                        "order.outcome_unknown",
                        error.message.clone(),
                        vec![("command", id.into()), ("outcome", "unknown".into())],
                    );
                }
                Decision::Failed(error)
            }
            other => other,
        };
        // The logical replacement has settled (a resend is the same write, still
        // open), so the already-gone mark has served.
        if !matches!(decision, Decision::Resend(_))
            && let Call::PartialStop {
                restore: (replaced, _),
                ..
            } = &active.leg.planned.call
        {
            self.trading.gone_before_cancel.remove(replaced);
        }
        if let (Some(call), Some(lot)) = (&entry.hyro, active.leg.lot) {
            self.hyro_leg_decided(&call.key, lot, &decision);
        }
        let Stage::Plan(run) = &mut entry.stage else {
            return;
        };
        let plan = run.plan.clone();
        if !matches!(decision, Decision::Resend(_))
            && !active.leg.elements.is_empty()
            && let Some(journal) = &mut run.writes
        {
            let recorded = if let Some(results) = active.results.take() {
                write_plan::record_rows(journal, &active.leg.elements, results)
            } else {
                match &decision {
                    Decision::Next(_) if !active.leg.effects.is_empty() => write_plan::record_rows(
                        journal,
                        &active.leg.elements,
                        active
                            .leg
                            .effects
                            .iter()
                            .map(write_plan::EffectTarget::applied)
                            .collect(),
                    ),
                    Decision::Next(ids) => write_plan::record_rows(
                        journal,
                        &active.leg.elements,
                        vec![ElementResult::Placed {
                            order_ids: ids.clone(),
                        }],
                    ),
                    Decision::Failed(error)
                    | Decision::NothingLeft { error, .. }
                    | Decision::Replace(_, error)
                    | Decision::Restore(_, error)
                    | Decision::NativeFallback(error) => {
                        write_plan::record_failure(journal, &active.leg.elements, error.clone())
                    }
                    Decision::ClearCheck(_) => write_plan::record_failure(
                        journal,
                        &active.leg.elements,
                        unknown_outcome(
                            internal("Bybit has not confirmed the cancel yet")
                                .outcome(Outcome::Unknown),
                        ),
                    ),
                    Decision::Unlisted(_) => write_plan::record_failure(
                        journal,
                        &active.leg.elements,
                        unknown_outcome(
                            internal("Bybit cancel-all awaits its order read")
                                .outcome(Outcome::Unknown),
                        ),
                    ),
                    _ => write_plan::record_failure(
                        journal,
                        &active.leg.elements,
                        internal("Bybit mutation outcome is unproven").outcome(Outcome::Unknown),
                    ),
                }
            };
            if let Err(error) = recorded {
                cx.command_error(id, format!("Bybit outcome recording unavailable: {error}"));
            }
        }
        match decision {
            Decision::ProofPoll(axis) => {
                let flow = run.partial.as_ref().unwrap();
                let planned = flow.proof(axis);
                let delay_ms = flow.poll_delay_ms(axis);
                run.queue.push_front(Leg {
                    planned,
                    intent: LegIntent::Command,
                    lot: None,
                    elements: Vec::new(),
                    effects: Vec::new(),
                });
                if cx
                    .continue_serial_plan_after(
                        &plan,
                        &active.slot,
                        &active.context,
                        delay_ms,
                        partial_call(Operation::Read, 1),
                    )
                    .is_err()
                {
                    run.queue.pop_front();
                    let (slot, context) = (active.slot.clone(), active.context.clone());
                    self.put_back_after_lost_proof(cx, id, entry, &slot, &context, true);
                    return;
                }
                self.park(id, entry);
                return;
            }
            Decision::Next(ids) => {
                if matches!(active.leg.planned.call, Call::NativePartialStop { .. }) {
                    // An accepted native edit never runs the queued cancel/replacement.
                    run.queue.clear();
                }
                // The old stop is back: the edit failed, but nothing is unprotected.
                if let Call::RestorePartialStop {
                    stop: (symbol, _, kind),
                    refusal,
                } = &active.leg.planned.call
                {
                    let what = if *kind == safe_cex_engine::model::OrderType::TakeProfit {
                        "take profit"
                    } else {
                        "stop"
                    };
                    // Without native lineage the put-back may have lost a TP/SL pairing.
                    let lineage = run.partial.as_ref().is_some_and(|flow| flow.restorable());
                    let put_back = if lineage {
                        "put back as a new order"
                    } else if run.error.is_some() {
                        "put back as a new standalone order"
                    } else {
                        "put back as a new standalone order; check your open orders"
                    };
                    // Unconfirmed cancel: the old order may still be live beside its put-back.
                    // The bounded warning leads: the hosted action result keeps 512 chars,
                    // and the venue's refusal text after it is unbounded.
                    let second = if run.error.is_some() {
                        "Bybit didn’t confirm the old stop’s cancellation. Check your open orders for a second stop. "
                    } else {
                        ""
                    };
                    let presented = VenueError {
                        kind: Some(safe_cex_engine::error::ErrorKind::Rejected),
                        outcome: Some(Outcome::Rejected),
                        protection: Some(safe_cex_engine::error::Protection::Restored),
                        ..VenueError::new(format!(
                            "{second}Your {symbol} {what} is unchanged: its replacement was refused, so the old {what} was {put_back}: {refusal}"
                        ))
                    };
                    let _ = cx.finish_plan_call(&plan, &active.slot, &active.context);
                    let error = run.failure(presented);
                    let _ = cx.fail_plan(&plan, error);
                    return;
                }
                if let Some(close) = &mut run.close {
                    close.placed.extend_from_slice(&ids);
                }
                run.ids.extend(ids);
                self.put_back_instead_of_a_refused_replacement(cx, id, run);
                let continued = if run.partial.is_some() && !run.queue.is_empty() {
                    let next = &run.queue.front().unwrap().planned.call;
                    let operation = if matches!(next, Call::PartialProof(_)) {
                        Operation::Read
                    } else {
                        Operation::Mutation
                    };
                    cx.continue_serial_plan(
                        &plan,
                        &active.slot,
                        &active.context,
                        partial_call(operation, 1),
                    )
                    .map(|_| ())
                } else {
                    cx.finish_plan_call(&plan, &active.slot, &active.context)
                };
                if continued.is_err() {
                    run.finish_failure(cx, internal("Bybit trading plan lost its call"));
                    return;
                }
                if let Some(report) = &run.cancellations {
                    report.retain(cx, &plan);
                }
                if matches!(active.leg.planned.call, Call::PlaceLot { last: true })
                    && run.stop_after_spot_order
                {
                    let error = match run.error.take() {
                        Some(error) => error,
                        None => internal("Bybit split order lost its refusal"),
                    };
                    run.finish_failure(cx, error);
                    return;
                }
            }
            Decision::Unlisted(unlisted) => {
                run.unlisted_scopes.push(UnlistedScope {
                    ids: unlisted.clone(),
                    elements: active.leg.elements.clone(),
                    effects: active.leg.effects.clone(),
                });
                run.unlisted.extend(unlisted);
                if cx
                    .finish_plan_call(&plan, &active.slot, &active.context)
                    .is_err()
                {
                    let _ = cx.fail_plan(&plan, internal("Bybit trading plan lost its call"));
                    return;
                }
            }
            Decision::ClearCheck(clear) => {
                run.clears.push(clear);
                if cx
                    .finish_plan_call(&plan, &active.slot, &active.context)
                    .is_err()
                {
                    let _ = cx.fail_plan(&plan, internal("Bybit trading plan lost its call"));
                    return;
                }
            }
            Decision::NothingLeft { ids, flat, error } => {
                if let Some(close) = &mut run.close {
                    close.placed.extend_from_slice(&ids);
                }
                run.ids.extend(ids);
                let result = serde_json::to_string(&run.ids).unwrap_or_default();
                if flat
                    && !run.queue.is_empty()
                    && cx
                        .done_mutation_plan_after_data(&plan, &active.slot, &active.context, result)
                        .is_ok()
                {
                    return;
                }
                if cx
                    .finish_plan_call(&plan, &active.slot, &active.context)
                    .is_err()
                {
                    run.finish_failure(cx, internal("Bybit trading plan lost its call"));
                    return;
                }
                if let Some(close) = &mut run.close {
                    close.held.push(error.message.clone());
                    close.unproven = !flat;
                }
                if flat {
                    run.error = None;
                } else {
                    run.error.get_or_insert(error);
                }
            }
            Decision::Failed(mut error) => {
                run.drop_close(cx, id);
                if let Some(report) = &mut run.cancellations {
                    error = report.failure(cx, id, &active.leg.planned.call, error);
                }
                if matches!(active.leg.planned.call, Call::CancelPartialStop { .. })
                    && error.outcome != Some(Outcome::Unknown)
                {
                    error.presents = true;
                }
                if matches!(active.leg.planned.call, Call::PartialStop { .. })
                    && error.outcome != Some(Outcome::Unknown)
                {
                    error.protection = Some(safe_cex_engine::error::Protection::Unprotected);
                    error.message = format!("{}; re-place protection on Bybit", error.message);
                }
                if let Call::KeepPaired { order } = &active.leg.planned.call {
                    let unknown = error.outcome == Some(Outcome::Unknown);
                    error.message = safe_cex_engine::error::with_detail(
                        &super::pair::not_kept(&order.symbol, order.kind, unknown),
                        &error.message,
                    );
                    error.presents = true;
                }
                let stop_lost = match &active.leg.planned.call {
                    Call::PartialStop {
                        stop: (symbol, side, kind),
                        ..
                    } => Some(safe_cex_engine::error::stop_gone_text(
                        symbol,
                        *side,
                        *kind,
                        error.outcome == Some(Outcome::Unknown),
                    )),
                    // The old stop could not be put back either: say so as loudly as before.
                    Call::RestorePartialStop {
                        stop: (symbol, side, kind),
                        refusal,
                    } => {
                        let gone = safe_cex_engine::error::stop_gone_text(
                            symbol,
                            *side,
                            *kind,
                            error.outcome == Some(Outcome::Unknown),
                        );
                        // A put-back of unknown outcome may have landed: claim neither.
                        let unknown = error.outcome == Some(Outcome::Unknown);
                        let presented = VenueError {
                            protection: (!unknown)
                                .then_some(safe_cex_engine::error::Protection::Unprotected),
                            presents: true,
                            // An unknown put-back still follows a declined replacement.
                            ..VenueError::new(if unknown {
                                let declined = safe_cex_engine::error::stop_gone_text(
                                    symbol, *side, *kind, false,
                                );
                                safe_cex_engine::error::restore_unconfirmed_text(
                                    &safe_cex_engine::error::with_detail(&declined, refusal),
                                    &gone,
                                    &error.message,
                                )
                            } else {
                                safe_cex_engine::error::with_detail(
                                    &gone,
                                    &format!(
                                        "{refusal}; putting it back failed too: {}",
                                        error.message
                                    ),
                                )
                            })
                        };
                        if entry.hyro.is_none() {
                            cx.command_error(id, error.message.clone());
                        }
                        let error = run.failure(presented);
                        let _ = cx.fail_plan(&plan, error);
                        return;
                    }
                    _ => None,
                };
                // An execution's journal reports each failure to every observer.
                if entry.hyro.is_none() {
                    cx.command_error(id, error.message.clone());
                }
                let spot_order =
                    self.variant.is_spot() && matches!(entry.command, Command::PlaceOrders { .. });
                let more_lots = matches!(active.leg.planned.call, Call::PlaceLot { last: false });
                if spot_order && more_lots {
                    run.stop_after_spot_order = true;
                }
                let stop_serial_order = spot_order && !more_lots;
                if run.continue_on_error
                    && !stop_serial_order
                    && error.outcome != Some(Outcome::Unknown)
                {
                    run.error.get_or_insert(error);
                    if cx
                        .finish_plan_call(&plan, &active.slot, &active.context)
                        .is_err()
                    {
                        run.finish_failure(cx, internal("Bybit trading plan lost its call"));
                        return;
                    }
                } else {
                    let error = run.failure(error);
                    let _ = match &stop_lost {
                        Some(note) => cx.fail_plan_noted(&plan, error, note),
                        None => cx.fail_plan(&plan, error),
                    };
                    return;
                }
            }

            Decision::Resend(grant) => {
                let mut active = active;
                let resent = cx
                    .plan_resend_context(&plan, &active.slot, &active.context, grant)
                    .is_ok_and(|context| {
                        if run.partial.is_some() {
                            active.context = context.clone();
                        }
                        self.send_ordinary(
                            cx,
                            id,
                            context,
                            Method::Post,
                            active.leg.planned.path,
                            active.leg.planned.body.clone(),
                        )
                    });
                if !resent {
                    let _ = cx.fail_plan(&plan, internal("Bybit signature resend was refused"));
                    return;
                }
                cx.notice(
                    safe_cex_engine::Level::Warn,
                    safe_cex_engine::log::code::REQUEST_FAILED,
                    "Bybit rejected a signed request; resending it once",
                );
                let Stage::Plan(run) = &mut entry.stage else {
                    return;
                };
                run.active = Some(active);
                self.park(id, entry);
                return;
            }
            Decision::Replace(fallback, _) => {
                if cx
                    .replace_plan_call(&plan, &active.slot, &active.context)
                    .is_err()
                {
                    let _ = cx.fail_plan(&plan, internal("Bybit batch fallback was refused"));
                    return;
                }
                // Refused whole: nothing was placed, so each order may go alone.
                for (index, (body, receipts)) in fallback.into_iter().enumerate().rev() {
                    run.queue.push_front(Leg {
                        planned: Planned {
                            receipts,
                            path: "/v5/order/create",
                            body,
                            call: Call::PlaceOne,
                        },
                        intent: LegIntent::Command,
                        lot: None,
                        elements: active
                            .leg
                            .elements
                            .get(index)
                            .copied()
                            .into_iter()
                            .collect(),
                        effects: Vec::new(),
                    });
                }
            }
            Decision::NativeFallback(_) => {
                if cx
                    .continue_serial_plan(
                        &plan,
                        &active.slot,
                        &active.context,
                        partial_call(Operation::Mutation, 2),
                    )
                    .is_err()
                {
                    run.finish_failure(cx, internal("Bybit native amend fallback was refused"));
                    return;
                }
            }
            Decision::Restore(call, _) => {
                let continued = cx.continue_serial_plan(
                    &plan,
                    &active.slot,
                    &active.context,
                    partial_call(Operation::Mutation, 1),
                );
                if continued.is_err() {
                    let _ = cx.fail_plan(&plan, internal("Bybit stop restore was refused"));
                    return;
                }
                let Call::RestorePartialStop { .. } = &call else {
                    unreachable!("a restore names its stop")
                };
                let body = match &active.leg.planned.call {
                    Call::PartialStop {
                        restore: (_, body), ..
                    } => body.clone(),
                    _ => unreachable!("only a Partial stop restores"),
                };
                let elements = match run
                    .writes
                    .as_mut()
                    .map(write_plan::append_restore)
                    .transpose()
                {
                    Ok(index) => index.into_iter().collect(),
                    Err(error) => {
                        cx.command_error(
                            id,
                            format!("Bybit restore reporting unavailable: {error}"),
                        );
                        Vec::new()
                    }
                };
                run.queue.push_front(Leg {
                    planned: Planned {
                        receipts: Vec::new(),
                        path: "/v5/position/trading-stop",
                        body,
                        call,
                    },
                    intent: LegIntent::Setting,
                    lot: None,
                    elements,
                    effects: active.leg.effects.clone(),
                });
            }
            Decision::Lost => {
                run.finish_failure(cx, internal("Bybit write fact was refused"));
                return;
            }
        }
        self.continue_ordinary(cx, id, entry);
    }

    /// AGT-34: a replacement the release guard would refuse leaves the position with
    /// neither stop, and a vetoed call cannot continue the plan. Decide before sending:
    /// the old stop goes back instead unless its order or position shows a change.
    fn put_back_instead_of_a_refused_replacement(
        &self,
        cx: &mut Cx<'_, Pending>,
        id: CommandId,
        run: &mut Run,
    ) {
        let Some(refusal) = run
            .partial
            .as_ref()
            .filter(|_| {
                run.queue
                    .front()
                    .is_some_and(|leg| matches!(leg.planned.call, Call::PartialStop { .. }))
            })
            .and_then(|flow| {
                flow.replacement_refusal(cx.store, !self.ticker_unstreamed(cx.store, flow.symbol()))
            })
        else {
            return;
        };
        self.swap_replacement_for_put_back(cx, id, run, refusal);
    }

    /// Replaces the queued replacement with the old stop's put-back, recording the
    /// replacement as not sent. False when the old stop may not go back.
    fn swap_replacement_for_put_back(
        &self,
        cx: &mut Cx<'_, Pending>,
        id: CommandId,
        run: &mut Run,
        refusal: String,
    ) -> bool {
        let (Some(flow), Some(leg)) = (run.partial.as_ref(), run.queue.front()) else {
            return false;
        };
        let Call::PartialStop {
            stop,
            restore: (replaced, body),
        } = &leg.planned.call
        else {
            return false;
        };
        if self.trading.gone_before_cancel.contains(replaced)
            || flow.validate(cx.store, false).is_err()
        {
            return false;
        }
        let call = Call::RestorePartialStop {
            stop: stop.clone(),
            refusal: refusal.clone(),
        };
        let body = body.clone();
        let replaced_leg = run.queue.pop_front().expect("checked front");
        let mut elements = Vec::new();
        if let Some(journal) = run.writes.as_mut() {
            let refused = VenueError::new(refusal).outcome(Outcome::NotSent);
            let recorded = write_plan::record_failure(journal, &replaced_leg.elements, refused)
                .and_then(|()| write_plan::append_restore(journal));
            match recorded {
                Ok(index) => elements.push(index),
                Err(error) => {
                    cx.command_error(id, format!("Bybit restore reporting unavailable: {error}"))
                }
            }
        }
        run.queue.push_front(Leg {
            planned: Planned {
                receipts: Vec::new(),
                path: "/v5/position/trading-stop",
                body,
                call,
            },
            intent: LegIntent::Setting,
            lot: None,
            elements,
            effects: replaced_leg.effects,
        });
        true
    }

    /// The proof reads are lost or the plan cannot schedule the next one, after a
    /// landed cancel: put the old stop back now, or say plainly there is none. Only a
    /// delivered read may be followed by a write (`delivered`).
    fn put_back_after_lost_proof(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        id: CommandId,
        mut entry: Ordinary,
        slot: &Slot,
        context: &Context,
        delivered: bool,
    ) {
        let Stage::Plan(run) = &mut entry.stage else {
            return;
        };
        run.active = None;
        run.queue
            .retain(|leg| !matches!(leg.planned.call, Call::PartialProof(_)));
        let flow = run
            .partial
            .as_mut()
            .expect("proof belongs to Partial amend");
        flow.abandon_proof();
        let refusal = "Bybit's cancellation proof could not be read".to_owned();
        if delivered
            && self.swap_replacement_for_put_back(cx, id, run, refusal)
            && cx
                .continue_serial_plan(
                    &run.plan,
                    slot,
                    context,
                    partial_call(Operation::Mutation, 1),
                )
                .is_ok()
        {
            self.continue_ordinary(cx, id, entry);
            return;
        }
        let flow = run
            .partial
            .as_ref()
            .expect("proof belongs to Partial amend");
        let error = flow.unprotected("Bybit could not be read to confirm it");
        run.finish_failure(cx, error);
    }

    /// This category's order read has landed. A plan cannot seal inside another
    /// call's delivery, so the cancel-alls waiting on it settle on a zero timer.
    /// Only a read they issued answers them: one landing earlier found no waiter.
    pub(crate) fn unlisted_read_landed(&mut self, cx: &mut Cx<'_, Pending>, confirmed: bool) {
        let category = self.category;
        let mut landed = false;
        for entry in self.trading.ordinary.values_mut() {
            if let Stage::Plan(run) = &mut entry.stage
                && run.unlisted_read == Some(category)
                && run.unlisted_landed.is_none()
            {
                run.unlisted_landed = Some(confirmed);
                landed = true;
            }
        }
        if landed {
            self.settle_reads_soon(cx);
        }
    }

    fn settle_reads_soon(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.trading.unlisted_timer.is_none() {
            self.trading.unlisted_timer = Some(cx.set_timer(0.0));
        }
    }

    /// The parent's own row, not the order list: it moves no row of ours, which on a
    /// frame-fed page belong to the data source.
    fn read_attached_leg(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        parent: String,
        symbol: String,
        stop_loss: bool,
    ) {
        self.select_category(self.category_for(&symbol));
        let query = Query::new()
            .str("category", self.paths.category)
            .str("symbol", &symbol)
            .str("orderId", &parent);
        self.send_read(
            cx,
            Rest::get("/v5/order/realtime", query).signed(),
            Then::Account(crate::account::Request::AttachedLeg {
                command,
                parent,
                symbol,
                stop_loss,
            }),
        );
    }

    /// One clear's read has landed; once the command's last one has, it settles on the
    /// same zero timer as a cancel-all.
    pub(crate) fn attached_leg_read(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        parent: &str,
        stop_loss: bool,
        state: LegState,
    ) {
        let Some(Stage::Plan(run)) = self
            .trading
            .ordinary
            .get_mut(&command)
            .map(|entry| &mut entry.stage)
        else {
            return;
        };
        let Some(clear) = run.clears.iter_mut().find(|clear| {
            clear.read == ClearRead::Out && clear.parent == parent && clear.stop_loss == stop_loss
        }) else {
            return;
        };
        clear.read = ClearRead::Landed(state);
        if run.clears_landed() {
            self.settle_reads_soon(cx);
        }
    }

    /// Every cancel-all whose read landed reports what the venue still lists,
    /// by symbol and id, or succeeds. False for any other timer.
    pub(crate) fn on_unlisted_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) -> bool {
        if self.trading.unlisted_timer != Some(timer) {
            return false;
        }
        self.trading.unlisted_timer = None;
        let landed: Vec<CommandId> = self
            .trading
            .ordinary
            .iter()
            .filter(|(_, entry)| {
                matches!(&entry.stage, Stage::Plan(run)
                    if run.unlisted_landed.is_some() || run.clears_landed())
            })
            .map(|(id, _)| *id)
            .collect();
        for id in landed {
            let Some(mut entry) = self.trading.ordinary.remove(&id) else {
                continue;
            };
            if let Stage::Plan(run) = &mut entry.stage
                && run.clears_landed()
            {
                run.settle_clears(cx, id);
            }
            if let Stage::Plan(run) = &mut entry.stage
                && run.unlisted_landed.is_some()
            {
                let unlisted = std::mem::take(&mut run.unlisted);
                let confirmed = run.unlisted_landed.take() == Some(true);
                run.unlisted_read = None;
                let left: Vec<&str> = unlisted
                    .iter()
                    .filter(|order| {
                        cx.store.order(order).is_some_and(|order| {
                            !matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled)
                        })
                    })
                    .map(String::as_str)
                    .collect();
                let unresolved = !confirmed || !left.is_empty();
                let message = if let Some(first) =
                    left.first().and_then(|order| cx.store.order(order))
                {
                    let (count, symbol, list) = (left.len(), &first.symbol, left.join_with(", "));
                    if confirmed {
                        format!("Bybit cancel-all left {count} live order(s) on {symbol}: {list}")
                    } else {
                        format!(
                            "Bybit cancel-all could not confirm {count} order(s) on {symbol}: {list}"
                        )
                    }
                } else {
                    "Bybit cancel-all could not confirm its affected scopes".into()
                };
                let error = unknown_outcome(VenueError::new(message).outcome(Outcome::Unknown));
                for scope in std::mem::take(&mut run.unlisted_scopes) {
                    let applied = confirmed
                        && scope.ids.iter().all(|id| {
                            cx.store.order(id).is_none_or(|order| {
                                matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled)
                            })
                        });
                    let failure = (!applied).then_some(&error);
                    run.record_read(cx, id, &scope.elements, &scope.effects, failure);
                }
                if unresolved {
                    run.report_unknown(cx, id, &error);
                    run.error = Some(error);
                }
            }
            self.continue_ordinary(cx, id, entry);
        }
        true
    }

    /// A failed leg seals the complete indexed mutation plan.
    pub(crate) fn on_ordinary_leg_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        error: VenueError,
    ) {
        let Some(mut entry) = self.take_ordinary(&request) else {
            return;
        };
        if let Some(call) = &entry.hyro {
            let key = call.key.clone();
            self.on_hyro_leg_failed(cx, &request, entry, error);
            self.after_hyro(cx, &key, request.command);
            return;
        }
        if let Stage::ProtectiveRead { context } | Stage::Price { context, .. } = &entry.stage
            && *context == request.context
        {
            let _ = cx.fail_preflight(&entry.preflight, error.outcome(Outcome::NotSent));
            return;
        }
        let Stage::Plan(run) = &mut entry.stage else {
            self.park(request.command, entry);
            return;
        };
        let Some(active) = run
            .active
            .as_ref()
            .filter(|active| active.context == request.context)
        else {
            self.park(request.command, entry);
            return;
        };
        // AGT-34: a proof read lost after the cancel landed is read again, so the
        // edit still reaches its replacement or put-back once one answers.
        if let Call::PartialProof(axis) = active.leg.planned.call
            && let Some(flow) = run.partial.as_mut()
            && flow.read_lost_proof_again()
        {
            let planned = flow.proof(axis);
            let delay_ms = flow.lost_read_delay_ms();
            let (slot, context) = (active.slot.clone(), active.context.clone());
            if cx
                .continue_serial_plan_after(
                    &run.plan,
                    &slot,
                    &context,
                    delay_ms,
                    partial_call(Operation::Read, 1),
                )
                .is_ok()
            {
                run.active = None;
                run.queue.push_front(Leg {
                    planned,
                    intent: LegIntent::Command,
                    lot: None,
                    elements: Vec::new(),
                    effects: Vec::new(),
                });
                self.park(request.command, entry);
                return;
            }
        }
        if matches!(active.leg.planned.call, Call::PartialProof(_)) && run.partial.is_some() {
            let (slot, context) = (active.slot.clone(), active.context.clone());
            cx.notice(
                safe_cex_engine::Level::Warn,
                "partial.proof_failed",
                "[proof-diag] lost",
            );
            self.put_back_after_lost_proof(cx, request.command, entry, &slot, &context, false);
            return;
        }
        // A replacement refused before release (release guard, signing, pacing) sent
        // nothing: put the old stop back rather than end with neither.
        if let Call::PartialStop {
            restore: (replaced, _),
            ..
        } = &active.leg.planned.call
            && error.outcome == Some(Outcome::NotSent)
            && run.partial.is_some()
        {
            let replaced = replaced.clone();
            let (slot, context) = (active.slot.clone(), active.context.clone());
            let active = run.active.take().expect("matched active leg");
            run.queue.push_front(active.leg);
            let refusal = run
                .partial
                .as_ref()
                .and_then(|flow| {
                    flow.replacement_refusal(
                        cx.store,
                        !self.ticker_unstreamed(cx.store, flow.symbol()),
                    )
                })
                .unwrap_or_else(|| error.message.clone());
            let swapped = self.swap_replacement_for_put_back(cx, request.command, run, refusal);
            self.trading.gone_before_cancel.remove(&replaced);
            if swapped {
                let continued = cx.continue_serial_plan(
                    &run.plan,
                    &slot,
                    &context,
                    partial_call(Operation::Mutation, 1),
                );
                if continued.is_ok() {
                    self.continue_ordinary(cx, request.command, entry);
                } else {
                    let flow = run.partial.as_ref().expect("checked above");
                    let error =
                        flow.unprotected("neither its replacement nor the old one could be sent");
                    run.finish_failure(cx, error);
                }
                return;
            }
            let leg = run.queue.pop_front().expect("pushed back above");
            run.active = Some(Active {
                slot,
                context,
                leg,
                local: None,
                results: None,
                create_peers: Vec::new(),
            });
        }
        let Stage::Plan(run) = &mut entry.stage else {
            return;
        };
        let Some(active) = run.active.as_ref() else {
            return;
        };
        // The replacement has settled, so its already-gone mark has served.
        if let Call::PartialStop {
            restore: (replaced, _),
            ..
        } = &active.leg.planned.call
        {
            self.trading.gone_before_cancel.remove(replaced);
        }
        if let Some(report) = &mut run.cancellations {
            let mut error = error;
            // Signing refusals retain NotSent; released transport failures are Unknown.
            error.outcome.get_or_insert(Outcome::Unknown);
            error = report.failure(cx, request.command, &active.leg.planned.call, error);
            let _ = cx.fail_plan(&run.plan, error);
            return;
        }
        let error = if run.continue_on_error
            && !matches!(error.outcome, Some(Outcome::NotSent | Outcome::Rejected))
        {
            error.outcome(Outcome::Unknown)
        } else {
            error
        };
        let error = if matches!(active.leg.planned.call, Call::PartialProof(_)) {
            error
        } else {
            unknown_outcome(error)
        };
        if error.outcome == Some(Outcome::NotSent)
            && matches!(active.leg.planned.call, Call::CancelPartialStop { .. })
        {
            // A transport refusal on the cancel-partial-stop leg surfaces as
            // `NotSent`. The venue path has already composed the right
            // user-facing message for the partial put-back; replace the raw
            // transport text on this definite outcome.
            let _ = cx.override_plan_failure_message(&run.plan, error.message.clone());
        }
        if matches!(active.leg.planned.call, Call::PartialProof(_)) {
            let _ = cx.inherit_plan_uncertainty(&run.plan);
        }
        if let Some(writes) = &mut run.writes {
            let _ = write_plan::record_failure(writes, &active.leg.elements, error.clone());
        }
        run.drop_close(cx, request.command);
        let Some(active) = run.active.as_ref() else {
            return;
        };
        if matches!(active.leg.planned.call, Call::PlaceLot { last: true })
            && run.stop_after_spot_order
            && error.outcome != Some(Outcome::Unknown)
        {
            let error = run.error.take().unwrap_or(error);
            run.finish_failure(cx, error);
            return;
        }
        if run.continue_on_error && error.outcome != Some(Outcome::Unknown) {
            let Some(active) = run.active.take() else {
                return;
            };
            if cx
                .finish_plan_failed_call(&run.plan, &active.slot, &active.context)
                .is_err()
            {
                run.active = Some(active);
                self.park(request.command, entry);
                return;
            }
            cx.command_error(request.command, error.message.clone());
            run.error.get_or_insert(error);
            self.continue_ordinary(cx, request.command, entry);
            return;
        }
        run.finish_failure(cx, error);
    }

    pub(crate) fn partial_stop_release_veto(
        &self,
        store: &safe_cex_engine::Store,
        pending: &Pending,
        release: &safe_cex_engine::request_context::HttpRelease,
    ) -> Result<(), VenueError> {
        let Then::Ordinary(request) = &pending.then else {
            return Ok(());
        };
        let Some(entry) = self.trading.ordinary.get(&request.command) else {
            return Ok(());
        };
        let Stage::Plan(run) = &entry.stage else {
            return Ok(());
        };
        let Some(active) = &run.active else {
            return Ok(());
        };
        if active.context != request.context {
            return Ok(());
        }
        if let Call::CancelPartialStop { guard, .. } | Call::NativePartialStop { guard } =
            &active.leg.planned.call
        {
            guard.validate_order(store, false)?;
            guard.validate_original(store, release.time.raw_ms)?;
            guard.validate(store, release.time.raw_ms)?;
        }
        if let Some(flow) = &run.partial {
            match active.leg.planned.call {
                Call::PartialStop { .. } => {
                    flow.validate(store, !self.ticker_unstreamed(store, flow.symbol()))?
                }
                Call::RestorePartialStop { .. } => flow.validate(store, false)?,
                _ => {}
            }
        }
        Ok(())
    }

    /// Record the classified failure before anything else. `weaken` marks a
    /// refusal the codec cannot prove; `evidence` IDs are reconciliation-only.
    #[allow(clippy::too_many_arguments)]
    fn record_failure(
        cx: &mut Cx<'_, Pending>,
        context: &Context,
        table: &CodeTable,
        native: Option<&Native<'_>>,
        message: String,
        weaken: bool,
        evidence: &[String],
        known_effects: bool,
        gone: bool,
    ) -> Option<(Verdict, Option<ResendGrant>, VenueError)> {
        let mut fact = cx.classify_write(context, table, native, message).ok()?;
        if gone && !known_effects {
            fact = fact.order_gone();
        }
        if weaken {
            fact = fact.unproven();
        }
        if !evidence.is_empty() {
            fact = fact.with_order_ids(evidence);
        }
        let verdict = fact.verdict();
        let error = fact.error().clone();
        let grant = cx
            .http_write_fact(
                context,
                WriteFact::Failed {
                    fact,
                    known_effects,
                },
                None,
            )
            .ok()?;
        Some((verdict, grant, error))
    }

    fn unproven(
        cx: &mut Cx<'_, Pending>,
        context: &Context,
        message: &str,
        evidence: &[String],
    ) -> Decision {
        match Self::record_failure(
            cx,
            context,
            &BYBIT,
            None,
            message.into(),
            true,
            evidence,
            false,
            false,
        ) {
            Some((_, _, error)) => Decision::Failed(error),
            None => Decision::Lost,
        }
    }

    fn accepted(cx: &mut Cx<'_, Pending>, context: &Context, order_ids: Vec<String>) -> bool {
        cx.http_write_fact(context, WriteFact::Accepted { order_ids }, None)
            .is_ok()
    }

    /// The answer to lots of a close: the orders it placed, if any.
    fn closed(cx: &mut Cx<'_, Pending>, context: &Context, order_ids: Vec<String>) -> bool {
        if order_ids.is_empty() {
            return cx
                .http_write_fact(context, WriteFact::NothingLeft, None)
                .is_ok();
        }
        Self::accepted(cx, context, order_ids)
    }

    fn leg_decision(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        id: CommandId,
        active: &mut Active,
        response: &Response<'_>,
        cancellations: Option<&mut Cancellations>,
        close: Option<&mut Close>,
    ) -> Decision {
        let context = &active.context;
        if matches!(
            active.leg.planned.call,
            Call::CancelPartialStop { .. }
                | Call::KeepPaired { .. }
                | Call::NativePartialStop { .. }
                | Call::PartialStop { .. }
                | Call::RestorePartialStop { .. }
        ) && !(200..300).contains(&response.status)
        {
            return match Self::record_failure(cx, context, &PROTECTIVE, None,
                "The protection change wasn’t confirmed. Check your open orders before trying again.".into(), true, &[], false, false) {
                Some((_, _, error)) => Decision::Failed(error),
                None => Decision::Lost,
            };
        }
        match ack::answer(response.body) {
            Err(_) => Self::unproven(
                cx,
                context,
                "Bybit’s reply didn’t confirm this change. Check your open orders before trying again.",
                &[],
            ),
            Ok(Answer::Refused {
                code,
                message,
                result,
                ext,
            }) => {
                let http_ok = (200..300).contains(&response.status);
                self.refused_leg(
                    cx,
                    id,
                    active,
                    code,
                    message,
                    result,
                    ext,
                    http_ok,
                    cancellations,
                    close,
                )
            }
            Ok(Answer::Success { result, ext }) => {
                self.accepted_leg(cx, active, response, result, ext, cancellations, close)
            }
        }
    }

    /// A refused mode means the cached one is wrong: the next write re-reads it.
    fn forget_body_modes(&mut self, body: &str) {
        #[derive(serde::Deserialize)]
        struct Symbols {
            #[serde(default)]
            symbol: Option<String>,
            #[serde(default)]
            request: Vec<Symbols>,
        }
        let Ok(body) = serde_json::from_str::<Symbols>(body) else {
            return;
        };
        for symbol in body
            .symbol
            .iter()
            .chain(body.request.iter().flat_map(|row| &row.symbol))
        {
            self.account.position_modes.remove(symbol);
            for product in &mut self.products {
                product.account.position_modes.remove(symbol);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn refused_leg(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        id: CommandId,
        active: &Active,
        code: i64,
        message: String,
        result: Option<&serde_json::value::RawValue>,
        ext: Option<&serde_json::value::RawValue>,
        http_ok: bool,
        cancellations: Option<&mut Cancellations>,
        close: Option<&mut Close>,
    ) -> Decision {
        let context = &active.context;
        let planned = &active.leg.planned;
        if message.contains(MODE_MISMATCH) {
            self.forget_body_modes(&planned.body);
        }
        // TS treats this as done: the order already holds what was asked.
        if code == 10001
            && matches!(planned.call, Call::Amend | Call::NativePartialStop { .. })
            && message == "order not modified"
            && !planned.body.contains("\"triggerPrice\"")
        {
            let target = fields(&planned.body).order_id.unwrap_or_default();
            return if Self::accepted(cx, context, vec![target.clone()]) {
                Decision::Next(vec![target])
            } else {
                Decision::Lost
            };
        }
        // Bybit says the parent holds no such leg. A read of the parent settles the command
        // (TEAL-1061), and only the order census may move the row (TEAL-1054).
        if code == 10001
            && let Call::ClearAttachedLeg {
                symbol,
                parent,
                stop_loss,
            } = &planned.call
            && message == "order not modified"
            && http_ok
            && ack::clean_amend_refusal(result, ext, parent).is_ok()
        {
            let clear = ClearCheck {
                parent: parent.clone(),
                symbol: symbol.clone(),
                stop_loss: *stop_loss,
                elements: active.leg.elements.clone(),
                effects: active.leg.effects.clone(),
                read: ClearRead::Owed,
            };
            return if Self::accepted(cx, context, Vec::new()) {
                self.schedule_amend_census(cx);
                Decision::ClearCheck(clear)
            } else {
                Decision::Lost
            };
        }
        // A trigger amend is done only when the whole answer is provably clean (a 2xx
        // naming nothing but its own order, strictly decoded) and every value it carries
        // already equals the stored stop's: compared directly, never masking a refusal.
        if code == 10001
            && matches!(planned.call, Call::Amend | Call::NativePartialStop { .. })
            && message == "order not modified"
            && planned.body.contains("\"triggerPrice\"")
            && http_ok
            && fields(&planned.body)
                .order_id
                .is_some_and(|own| ack::clean_amend_refusal(result, ext, &own).is_ok())
            && trigger_amend_matches_store(cx.store, &planned.body)
        {
            let target = fields(&planned.body).order_id.unwrap_or_default();
            return if Self::accepted(cx, context, vec![target.clone()]) {
                Decision::Next(vec![target])
            } else {
                Decision::Lost
            };
        }
        // Bybit's own clock is evidence; read it before sanitizing.
        let server = server_time(&message);
        // Signature diagnostics can contain the complete signed origin.
        let mut message = crate::signing_rejection(code, &message).unwrap_or(message);
        if let Call::MarginMode { .. } = planned.call
            && let Some(reasons) = ack::margin_reasons(result)
        {
            message = reasons;
        }
        let native = Native {
            code: NativeCode::Int(code),
            message: &message,
        };
        let table = if matches!(
            planned.call,
            Call::CancelPartialStop { .. }
                | Call::KeepPaired { .. }
                | Call::PartialStop { .. }
                | Call::RestorePartialStop { .. }
        ) {
            &PROTECTIVE
        } else if code == 110026 && matches!(planned.call, Call::MarginMode { .. }) {
            &MARGIN_MODE_ALREADY_SET
        } else {
            &BYBIT
        };
        let Ok(probe) = cx.classify_write(context, table, Some(&native), "") else {
            return Decision::Lost;
        };
        let rows = ack::carries_rows(result, ext);
        let evidence = ack::evidence_ids(result);
        let targets: &[String] = match &planned.call {
            Call::Cancel { ids } => ids,
            _ => &[],
        };
        // The order a single-target answer may echo: a partial stop, or the
        // amend's target (an attached TP/SL's parent).
        let own_target = match &planned.call {
            Call::CancelPartialStop { id, .. } => Some(id.clone()),
            Call::Amend | Call::NativePartialStop { .. } | Call::ClearAttachedLeg { .. } => {
                fields(&planned.body).order_id
            }
            _ => None,
        };
        // A whole answer with item rows or native IDs contradicts itself; an
        // absent-order answer must only echo its own targets.
        let protective_rate_limit = matches!(
            planned.call,
            Call::CancelPartialStop { .. }
                | Call::KeepPaired { .. }
                | Call::PartialStop { .. }
                | Call::RestorePartialStop { .. }
        ) && probe.verdict().kind() == Some(ErrorKind::RateLimited);
        // Lossy ID extraction cannot authorize a destructive fallback: validate
        // both nested objects, including duplicates and unknown fields, first.
        let malformed_native_refusal = matches!(planned.call, Call::NativePartialStop { .. })
            && own_target
                .as_deref()
                .is_none_or(|target| ack::clean_amend_refusal(result, ext, target).is_err());
        let weaken = malformed_native_refusal
            || protective_rate_limit
            || (probe.verdict() == Verdict::RateLimitRefused
                && ack::clean_rate_limit_refusal(result, ext).is_err())
            || match probe.verdict() {
                Verdict::Satisfied(_) => {
                    matches!(planned.call, Call::CancelAll { .. })
                        || (matches!(planned.call, Call::MarginMode { .. })
                            && ack::margin_applied(result) != Ok(true))
                        || (rows && evidence.is_empty())
                        || evidence.iter().any(|echo| {
                            !targets.contains(echo) && own_target.as_ref() != Some(echo)
                        })
                }
                // A clean native refusal may echo its own target; any other ID is malformed above.
                verdict => {
                    verdict.is_refusal()
                        && (rows
                            || evidence.iter().any(|echo| {
                                !matches!(planned.call, Call::NativePartialStop { .. })
                                    || own_target.as_ref() != Some(echo)
                            }))
                }
            };
        if let (Call::PlaceOne, Some(close)) = (&planned.call, close)
            && http_ok
            && !weaken
        {
            let row = [Row::Refused {
                code,
                message: message.clone(),
            }];
            if let Some(found) = close.judge(&row) {
                close.log(cx, id, &row);
                let text = describe((code, message.clone()));
                let Ok(fact) = cx.classify_write(context, table, Some(&native), text) else {
                    return Decision::Lost;
                };
                let error = fact.error().clone();
                if !Self::closed(cx, context, Vec::new()) {
                    return Decision::Lost;
                }
                return Decision::NothingLeft {
                    ids: Vec::new(),
                    flat: found == close_lots::Refusal::Flat,
                    error,
                };
            }
        }
        let Some((verdict, grant, error)) = Self::record_failure(
            cx,
            context,
            table,
            Some(&native),
            describe((code, message.clone())),
            weaken,
            &evidence,
            false,
            // An edit Bybit refuses as "order not exists": it already filled or was cancelled.
            // Not a leg clear: its parent's fill may have left the leg live on the position.
            matches!(planned.call, Call::Amend | Call::NativePartialStop { .. })
                && matches!(code, 110001 | 170213),
        ) else {
            return Decision::Lost;
        };
        // The parent or its leg is not as our rows show: a read, never this answer, moves them.
        if matches!(planned.call, Call::ClearAttachedLeg { .. })
            && matches!(code, 10001 | 34040 | 110001 | 170213)
        {
            self.schedule_amend_census(cx);
        }
        if weaken {
            return Decision::Failed(error);
        }
        // Bybit's clock corrects ours for the next attempt, even when this
        // write gets no resend (an execution-owned Hyro create).
        if let (Verdict::RefusedResend(_), Some(server)) = (verdict, server) {
            Self::observe_clock(cx, server);
        }
        // 110060 explicitly refuses native TP/SL modification. Input/price, gone-order,
        // auth/rate-limit and unproven replies retain the existing stop without cancelling.
        if matches!(planned.call, Call::NativePartialStop { .. }) {
            return if code == 110060 && http_ok && matches!(verdict, Verdict::Refused(_)) {
                Decision::NativeFallback(error)
            } else {
                Decision::Failed(error)
            };
        }
        match (verdict, &planned.call) {
            // Nothing new rests, so the cancel after it would still end both.
            (Verdict::Satisfied(_), Call::KeepPaired { .. }) => Decision::Failed(error),
            (Verdict::Satisfied(_), call) => {
                if let Call::Cancel { ids } = call {
                    let absent: Vec<&str> = ids.iter().map(String::as_str).collect();
                    super::cancels_found_gone(cx, id, &absent);
                    // Absent at Bybit: a dropped row's kept copy ends; the order read relists it if live.
                    super::forget_lost_trees(cx, &absent);
                    if let Some(report) = cancellations {
                        report.already_gone(error);
                    }
                }
                self.satisfied_effects(cx, call);
                Decision::Next(Vec::new())
            }
            (Verdict::RefusedResend(_), _) if grant.is_some() => {
                Decision::Resend(grant.expect("checked above"))
            }
            // Definitively refused after its cancel landed: the old stop goes back.
            (
                Verdict::Refused(_) | Verdict::RefusedResend(_),
                Call::PartialStop {
                    stop,
                    restore: (replaced, _),
                },
            ) if !self.trading.gone_before_cancel.contains(replaced) => Decision::Restore(
                Call::RestorePartialStop {
                    stop: stop.clone(),
                    refusal: error.message.clone(),
                },
                error,
            ),
            (Verdict::Refused(_), Call::PlaceBatch { fallback })
                if code == 10001 && !fallback.is_empty() =>
            {
                cx.command_error(
                    id,
                    format!("Failed to place batch orders: {}", error.message),
                );
                Decision::Replace(fallback.clone(), error)
            }
            _ => Decision::Failed(error),
        }
    }

    /// The requested state already holds. An absent order is not a Cancelled
    /// transition: the engine reconciles it with one order read (D2, TEAL-1279).
    fn satisfied_effects(&mut self, cx: &mut Cx<'_, Pending>, call: &Call) {
        match call {
            Call::Leverage { symbol, leverage } => self.apply_leverage(cx, symbol, *leverage),
            // Bybit's "not modified" proves nothing about symbols it would skip.
            Call::PositionMode { hedged } => {
                let kept = self.mode_switch_kept(cx);
                self.apply_position_mode(cx, *hedged, &kept);
            }
            Call::MarginMode { isolated } => self.apply_margin_mode(cx, *isolated),
            Call::PartialStop { .. } => self.schedule_partial_stop_refresh(cx),
            // Already gone when we canceled it: a refused replacement never puts it back.
            Call::CancelPartialStop { id, .. } => {
                self.trading.gone_before_cancel.insert(id.clone());
            }
            _ => {}
        }
    }

    fn apply_leverage(&mut self, cx: &mut Cx<'_, Pending>, symbol: &str, leverage: f64) {
        self.note_leverage_ack();
        cx.store.update_setting(symbol, |s| {
            s.leverage = leverage;
            s.buy_leverage = None;
            s.sell_leverage = None;
        });
        cx.store.update_positions(|p| {
            if p.symbol == symbol {
                p.leverage = leverage;
            }
        });
        cx.hold_setting(SettingKey::Leverage(symbol.to_owned()));
    }

    fn apply_margin_mode(&mut self, cx: &mut Cx<'_, Pending>, isolated: bool) {
        let margin = if isolated {
            MarginType::Isolated
        } else {
            MarginType::Cross
        };
        self.account.margin_type = Some(margin);
        for state in &mut self.products {
            state.account.margin_type = Some(margin);
        }
        cx.store.update_positions(|p| p.margin_type = Some(margin));
        // Account-wide, including already-set replies: publish the requested
        // value now and hold it over older source SETTINGS frames.
        let symbols: Vec<String> = cx
            .store
            .markets()
            .iter()
            .filter(|market| cx.store.setting(&market.symbol).is_some())
            .map(|market| market.symbol.clone())
            .collect();
        for symbol in symbols {
            cx.store
                .update_setting(&symbol, |s| s.margin_type = Some(margin));
            cx.hold_setting(SettingKey::MarginType(symbol));
        }
        self.fetch_positions(cx);
    }

    /// `kept`: symbols a partial switch left on their old mode.
    fn apply_position_mode(&mut self, cx: &mut Cx<'_, Pending>, hedged: bool, kept: &[String]) {
        cx.store.set_hedged(hedged);
        self.trading.mode_version += 1;
        if cx.frame_fed() {
            self.hold_position_mode(cx, hedged, kept);
            return;
        }
        self.refresh_after_mode_change(cx);
    }

    fn batch_items<'a>(rows: &'a [Row]) -> Vec<BatchItem<'a>> {
        rows.iter()
            .map(|row| match row {
                Row::Accepted(id) => BatchItem::Accepted(id),
                Row::Refused { code, message } => BatchItem::Native(Native {
                    code: NativeCode::Int(*code),
                    message,
                }),
            })
            .collect()
    }

    fn native_row_results(
        cx: &Cx<'_, Pending>,
        context: &Context,
        table: &CodeTable,
        rows: &[Row],
        effects: &[write_plan::EffectTarget],
    ) -> Result<Vec<ElementResult>, ContextError> {
        rows.iter()
            .enumerate()
            .map(|(index, row)| match row {
                Row::Accepted(id) => Ok(match effects.get(index) {
                    Some(target) => target.applied(),
                    None => ElementResult::Placed {
                        order_ids: vec![id.clone()],
                    },
                }),
                Row::Refused { code, message } => {
                    let native = Native {
                        code: NativeCode::Int(*code),
                        message,
                    };
                    let fact = cx.classify_write(
                        context,
                        table,
                        Some(&native),
                        describe((*code, message.clone())),
                    )?;
                    if matches!(fact.verdict(), Verdict::Satisfied(_))
                        && let Some(target) = effects.get(index)
                    {
                        return Ok(target.applied());
                    }
                    let error = Box::new(unknown_outcome(fact.error().clone()));
                    Ok(if fact.verdict().is_refusal() {
                        ElementResult::NotSent { error: Some(error) }
                    } else {
                        ElementResult::Unknown { error }
                    })
                }
            })
            .collect()
    }

    #[allow(clippy::too_many_arguments)]
    fn accepted_leg(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        active: &mut Active,
        response: &Response<'_>,
        result: Option<&serde_json::value::RawValue>,
        ext: Option<&serde_json::value::RawValue>,
        cancellations: Option<&mut Cancellations>,
        close: Option<&mut Close>,
    ) -> Decision {
        let context = &active.context;
        let planned = &active.leg.planned;
        let local = self.local_order_lifecycle();
        match &planned.call {
            Call::PlaceOne | Call::PlaceLot { .. } => {
                let link = fields(&planned.body).order_link_id;
                let Ok(id) = ack::created(result, link.as_deref()) else {
                    let evidence = ack::evidence_ids(result);
                    return Self::unproven(
                        cx,
                        context,
                        "Bybit create acknowledgement does not prove its order",
                        &evidence,
                    );
                };
                if !Self::accepted(cx, context, vec![id.clone()]) {
                    return Decision::Lost;
                }
                if let Some(local) = &active.local {
                    self.apply_local_write(cx, local, response.body);
                }
                Decision::Next(vec![id])
            }
            Call::PlaceBatch { .. } => {
                let links: Vec<Option<String>> = fields(&planned.body)
                    .items
                    .into_iter()
                    .map(|item| item.order_link_id)
                    .collect();
                let refs: Vec<Option<&str>> = links.iter().map(Option::as_deref).collect();
                let Ok(rows) = ack::created_rows(result, ext, &refs, &active.create_peers) else {
                    let evidence = ack::evidence_ids(result);
                    return Self::unproven(
                        cx,
                        context,
                        &format!(
                            "Bybit create-batch acknowledgement does not prove its orders ({})",
                            ack::create_diagnostic(result, ext, &refs),
                        ),
                        &evidence,
                    );
                };
                let items = Self::batch_items(&rows);
                match Self::native_row_results(cx, context, &BYBIT, &rows, &active.leg.effects) {
                    Ok(results) => active.results = Some(results),
                    Err(_) => return Decision::Lost,
                }
                // The reason travels in the error: algo callers never see `command_error`.
                let reasons: Vec<String> = rows
                    .iter()
                    .filter_map(|row| match row {
                        Row::Refused { code, message } => Some(describe((*code, message.clone()))),
                        Row::Accepted(_) => None,
                    })
                    .collect();
                let failed = format!("Failed to place batch orders: {}", reasons.join_with("; "));
                if let Some(close) = close
                    && (200..300).contains(&response.status)
                    && let Some(found) = close.judge(&rows)
                    && let Some(refused) = items.iter().find_map(|item| match item {
                        BatchItem::Native(native) => Some(native),
                        BatchItem::Accepted(_) => None,
                    })
                {
                    close.log(cx, context_command(context), &rows);
                    let Ok(fact) = cx.classify_write(context, &BYBIT, Some(refused), failed) else {
                        return Decision::Lost;
                    };
                    let ids: Vec<Option<String>> = rows.iter().map(accepted_id).collect();
                    let placed: Vec<String> = ids.iter().flatten().cloned().collect();
                    let error = close_lots::partial(fact.error().clone(), &placed, &rows);
                    if !Self::closed(cx, context, placed.clone()) {
                        return Decision::Lost;
                    }
                    close.held.extend(row_errors(&rows));
                    if let Some(local) = &active.local {
                        self.publish_local_rows(cx, local, &ids);
                    }
                    return Decision::NothingLeft {
                        ids: placed,
                        flat: found == close_lots::Refusal::Flat,
                        error,
                    };
                }
                let Ok(outcome) =
                    cx.http_write_batch(context, &BYBIT, links.len(), &items, failed, None)
                else {
                    return Decision::Lost;
                };
                if rows.iter().any(
                    |row| matches!(row, Row::Refused { message, .. } if message.contains(MODE_MISMATCH)),
                ) {
                    self.forget_body_modes(&planned.body);
                }
                for error in row_errors(&rows) {
                    cx.command_error(context_command(context), error);
                }
                let ids: Vec<Option<String>> = rows.iter().map(accepted_id).collect();
                if !matches!(outcome, WriteResult::Failed(_))
                    && let Some(local) = &active.local
                {
                    self.publish_local_rows(cx, local, &ids);
                }
                match outcome {
                    WriteResult::Accepted { order_ids } => Decision::Next(order_ids),
                    WriteResult::Rejected(error)
                    | WriteResult::KnownPartial(error)
                    | WriteResult::PartialUnknown(error)
                    | WriteResult::Failed(error) => Decision::Failed(error),
                }
            }
            Call::Cancel { ids } if planned.path == "/v5/order/cancel" => {
                let [target] = ids.as_slice() else {
                    return Self::unproven(cx, context, "Bybit cancel has no single target", &[]);
                };
                if ack::targeted(result, target).is_err() {
                    return Self::unproven(
                        cx,
                        context,
                        "Bybit cancel acknowledgement does not name its order",
                        &ack::evidence_ids(result),
                    );
                }
                if !Self::accepted(cx, context, Vec::new()) {
                    return Decision::Lost;
                }
                if let Some(report) = cancellations {
                    report.accepted(target);
                }
                self.note_order_terminal(ids);
                mark_canceled(cx, ids, local);
                Decision::Next(Vec::new())
            }
            Call::Cancel { ids } => {
                let targets: Vec<&str> = ids.iter().map(String::as_str).collect();
                let Ok(ack::Cancelled { rows, foreign }) =
                    ack::cancelled_rows(result, ext, &targets)
                else {
                    return Self::unproven(
                        cx,
                        context,
                        &format!(
                            "Bybit batch cancel could not be confirmed; check open orders on Bybit before retrying ({})",
                            ack::cancel_diagnostic(result, ext, &targets),
                        ),
                        &[],
                    );
                };
                match Self::native_row_results(cx, context, &BYBIT, &rows, &active.leg.effects) {
                    Ok(results) => active.results = Some(results),
                    Err(_) => return Decision::Lost,
                }
                let items = Self::batch_items(&rows);
                let Ok(outcome) = cx.http_write_applied_batch(
                    context,
                    &BYBIT,
                    ids.len(),
                    &items,
                    "Bybit cancel was not confirmed",
                    None,
                ) else {
                    return Decision::Lost;
                };
                if let Some(report) = cancellations
                    && (200..300).contains(&response.status)
                {
                    report.rows(ids, &rows, response);
                }
                if !matches!(outcome, WriteResult::Failed(_)) {
                    // Absent at Bybit: a dropped row's kept copy ends; the order read relists it if live.
                    let absent: Vec<&str> = ids
                        .iter()
                        .zip(&rows)
                        .filter(|(_, row)| {
                            matches!(
                                row,
                                Row::Refused {
                                    code: 110001 | 170213,
                                    ..
                                }
                            )
                        })
                        .map(|(id, _)| id.as_str())
                        .collect();
                    super::cancels_found_gone(cx, context_command(context), &absent);
                    super::forget_lost_trees(cx, &absent);
                    let canceled: Vec<String> = rows
                        .iter()
                        .filter_map(|row| match row {
                            Row::Accepted(id) => Some(id.clone()),
                            Row::Refused { .. } => None,
                        })
                        .collect();
                    if !canceled.is_empty() {
                        self.note_order_terminal(&canceled);
                        mark_canceled(cx, &canceled, local);
                    }
                }
                // Bybit also cancelled orders we never named (attached TP/SL, linked legs).
                if !foreign.is_empty() {
                    self.tell_ended_unasked(cx, context_command(context), &foreign);
                    self.refresh_order_source(cx);
                }
                match outcome {
                    WriteResult::Accepted { .. } => Decision::Next(Vec::new()),
                    WriteResult::Rejected(error)
                    | WriteResult::KnownPartial(error)
                    | WriteResult::PartialUnknown(error)
                    | WriteResult::Failed(error) => Decision::Failed(error),
                }
            }
            Call::CancelPartialStop { id, batch, .. } => {
                let row = if *batch {
                    ack::cancelled_one(result, ext, id)
                } else {
                    ack::targeted(result, id).map(|()| Row::Accepted(id.clone()))
                };
                let Ok(row) = row else {
                    return Self::unproven(
                        cx,
                        context,
                        "Bybit didn’t confirm this stop’s cancellation. Check your open orders before trying again.",
                        &[],
                    );
                };
                let rows = [row];
                match Self::native_row_results(cx, context, &PROTECTIVE, &rows, &active.leg.effects)
                {
                    Ok(results) => active.results = Some(results),
                    Err(_) => return Decision::Lost,
                }
                let items = Self::batch_items(&rows);
                let Ok(outcome) = cx.http_write_applied_batch(
                    context,
                    &PROTECTIVE,
                    1,
                    &items,
                    "Partial stop cancellation was rejected",
                    None,
                ) else {
                    return Decision::Lost;
                };
                match outcome {
                    WriteResult::Accepted { .. } => {
                        if !matches!(rows[0], Row::Accepted(_)) {
                            self.trading.gone_before_cancel.insert(id.clone());
                        }
                        Decision::Next(Vec::new())
                    }
                    WriteResult::Rejected(error)
                    | WriteResult::KnownPartial(error)
                    | WriteResult::PartialUnknown(error)
                    | WriteResult::Failed(error) => Decision::Failed(error),
                }
            }
            Call::CancelAll { ids } => {
                let Ok(affected) = ack::cancelled_all(result) else {
                    return Self::unproven(
                        cx,
                        context,
                        "Bybit didn’t confirm which orders were cancelled. Check your open orders before trying again.",
                        &[],
                    );
                };
                // Futures select at most 500 native orders. The affected
                // list, including uncaptured arrivals, proves what it cancelled.
                let unlisted: Vec<String> = ids
                    .iter()
                    .filter(|id| {
                        !affected.contains(id)
                            && cx.store.order(id).is_some_and(|order| {
                                !matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled)
                            })
                    })
                    .cloned()
                    .collect();
                if !Self::accepted(cx, context, Vec::new()) {
                    return Decision::Lost;
                }
                let decision = if unlisted.is_empty() {
                    Decision::Next(Vec::new())
                } else {
                    Decision::Unlisted(unlisted)
                };
                if !affected.is_empty() {
                    self.note_order_terminal(&affected);
                    mark_canceled(cx, &affected, local);
                }
                // Remove captured rows already terminal; never a live, derived
                // or uncaptured row, and never as cancellation proof.
                if local && cx.validate_http_write_housekeeping(context).is_ok() {
                    let terminal: Vec<&str> = ids
                        .iter()
                        .filter(|id| {
                            cx.store.order(id).is_some_and(|order| {
                                matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled)
                            })
                        })
                        .map(String::as_str)
                        .collect();
                    cx.store.remove_orders(&terminal);
                }
                decision
            }
            Call::ClearAttachedLeg { .. } => {
                let Some(target) = fields(&planned.body).order_id else {
                    return Self::unproven(cx, context, "Bybit amend has no target", &[]);
                };
                if ack::targeted(result, &target).is_err() {
                    return Self::unproven(
                        cx,
                        context,
                        "Bybit amend acknowledgement does not name its order",
                        &ack::evidence_ids(result),
                    );
                }
                if !Self::accepted(cx, context, Vec::new()) {
                    return Decision::Lost;
                }
                // The ack is only "accepted": the order census or a frame removes the leg (TEAL-226).
                self.schedule_amend_census(cx);
                Decision::Next(Vec::new())
            }
            Call::Amend | Call::NativePartialStop { .. } => {
                let Some(target) = fields(&planned.body).order_id else {
                    return Self::unproven(cx, context, "Bybit amend has no target", &[]);
                };
                if ack::targeted(result, &target).is_err() {
                    return Self::unproven(
                        cx,
                        context,
                        "Bybit amend acknowledgement does not name its order",
                        &ack::evidence_ids(result),
                    );
                }
                if !Self::accepted(cx, context, vec![target.clone()]) {
                    return Decision::Lost;
                }
                // The ack is only "accepted": the order census or a frame moves the row (TEAL-226).
                self.schedule_amend_census(cx);
                Decision::Next(vec![target])
            }
            Call::TradingStop
            | Call::KeepPaired { .. }
            | Call::PartialStop { .. }
            | Call::RestorePartialStop { .. } => {
                if !matches!(planned.call, Call::TradingStop)
                    && ack::position_setting(result, ext).is_err()
                {
                    return Self::unproven(
                        cx,
                        context,
                        "The protection settings weren’t confirmed. Check your open orders before trying again.",
                        &[],
                    );
                }
                if !Self::accepted(cx, context, Vec::new()) {
                    return Decision::Lost;
                }
                if let Call::KeepPaired { order } = &planned.call {
                    self.trading.kept_pairs.insert(order.id.clone());
                }
                // No order id comes back; the stop's row arrives on the stream.
                if matches!(
                    planned.call,
                    Call::KeepPaired { .. }
                        | Call::PartialStop { .. }
                        | Call::RestorePartialStop { .. }
                ) {
                    self.schedule_partial_stop_refresh(cx);
                }
                Decision::Next(Vec::new())
            }
            Call::PartialProof(_) => unreachable!("proofs are read deliveries"),
            Call::Leverage { symbol, leverage } => {
                if !Self::accepted(cx, context, Vec::new()) {
                    return Decision::Lost;
                }
                self.apply_leverage(cx, symbol, *leverage);
                Decision::Next(Vec::new())
            }
            Call::MarginMode { isolated } => {
                // Success is retCode 0 with no reasons; the message is not "OK".
                if ack::margin_applied(result) != Ok(true) {
                    return Self::unproven(
                        cx,
                        context,
                        "Bybit margin mode change was not confirmed",
                        &[],
                    );
                }
                if !Self::accepted(cx, context, Vec::new()) {
                    return Decision::Lost;
                }
                self.apply_margin_mode(cx, *isolated);
                Decision::Next(Vec::new())
            }
            Call::PositionMode { hedged } => {
                if !Self::accepted(cx, context, Vec::new()) {
                    return Decision::Lost;
                }
                // Symbols with open orders or positions stay on the old mode; retCode is 0.
                #[derive(serde::Deserialize)]
                struct Answer {
                    #[serde(rename = "retMsg")]
                    message: Option<String>,
                }
                let partial = serde_json::from_str::<Answer>(response.body)
                    .ok()
                    .and_then(|body| body.message)
                    .is_some_and(|message| message.starts_with("Partial symbols"));
                let kept = if partial {
                    self.mode_switch_kept(cx)
                } else {
                    Vec::new()
                };
                self.apply_position_mode(cx, *hedged, &kept);
                if partial {
                    cx.command_error(
                        context_command(context),
                        partial_mode_switch_message(*hedged, &kept),
                    );
                }
                Decision::Next(Vec::new())
            }
        }
    }

    /// Reconcile unknown or absent-order writes with one fresh order read per
    /// product; an in-flight read predates a new seal, so it is not joined.
    pub(crate) fn reconcile_ordinary(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.credentials.is_none() {
            return;
        }
        if self.variant.is_hyro() {
            // The lost creates' link reads go first; the snapshot follows.
            self.reconcile_hyro_links(cx);
            self.reconcile_hyro_snapshot(cx);
            return;
        }
        // An engine re-ask joins the post-mark reads already out; a new seal
        // replaces older ones.
        let reask = cx.reconcile_reask();
        let selected = self.category;
        for category in self.categories() {
            self.select_category(category);
            if reask {
                self.fetch_orders(cx);
            } else {
                self.reconcile_orders(cx);
            }
        }
        self.select_category(selected);
    }
}

/// Bybit's partial reply names no symbols; the kept ones are what this
/// engine saw with open orders or a position.
fn partial_mode_switch_message(hedged: bool, kept: &[String]) -> String {
    const NAMED: usize = 5;
    let mode = if hedged { "Hedge" } else { "One-way" };
    let except = match kept.len() {
        0 => "symbols with open orders or a position".to_owned(),
        n if n <= NAMED => kept.join(", "),
        n => format!("{} and {} more", kept[..NAMED].join(", "), n - NAMED),
    };
    format!(
        "{mode} mode is on, except for {except}: Bybit keeps a symbol's position mode while it has open orders or a position. Close them, then switch again."
    )
}

fn accepted_id(row: &Row) -> Option<String> {
    match row {
        Row::Accepted(id) => Some(id.clone()),
        Row::Refused { .. } => None,
    }
}

/// Each refused row of a batch, named by its place in it.
fn row_errors(rows: &[Row]) -> Vec<String> {
    rows.iter()
        .enumerate()
        .filter_map(|(index, row)| match row {
            Row::Refused { code, message } => Some(format!(
                "Order {}: {}",
                index + 1,
                describe((*code, message.clone()))
            )),
            Row::Accepted(_) => None,
        })
        .collect()
}

fn context_command(context: &Context) -> CommandId {
    match context.owner() {
        safe_cex_engine::request_context::Owner::Command { id, .. } => id,
        _ => 0,
    }
}

fn disabled_product() -> VenueError {
    not_sent("Bybit product is not enabled").kind(ErrorKind::InvalidInput)
}

// Rule 5 (#3726): Hyro order identity and its specific replacement action stay intact.
#[cfg(test)]
mod notification_display_tests {
    use super::*;
    #[test]
    fn hyro_guidance_is_not_prefixed_again() {
        let original = crate::hyro::unknown("retained-link", "lost")
            .kind(safe_cex_engine::ErrorKind::Network)
            .venue_code("native-code");
        let shown = unknown_outcome(original.clone());
        assert_eq!(shown.message, original.message);
        assert_eq!(shown.outcome, original.outcome);
        assert_eq!(shown.kind, original.kind);
        assert_eq!(shown.venue_code, original.venue_code);
        assert!(shown.presents);
        assert_eq!(shown.message.matches("Check your open orders").count(), 1);
    }
    #[test]
    fn unguided_unknown_and_ordinary_refusals_keep_their_distinction() {
        let shown = unknown_outcome(VenueError::new("lost").outcome(Outcome::Unknown));
        assert_eq!(shown.message.matches("Check your open orders").count(), 1);
        let original = VenueError::new("declined").outcome(Outcome::Rejected);
        let shown = unknown_outcome(original.clone());
        assert_eq!(shown.message, original.message);
        assert_eq!(shown.outcome, original.outcome);
        assert_eq!(shown.presents, original.presents);
    }
}
