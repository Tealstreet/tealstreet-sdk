//! Guarded cancel/read/create edits; each physical leg belongs to one serial Plan.
//! A standalone closing stop is created first and then cancelled, so it never leaves a gap.
use super::*;
use crate::account::{Beside, stop_beside};
use safe_cex_engine::classify::{
    CodeTable, Fact, Intent, Key, Native, NativeCode, Row, Verdict, WriteFact,
};
use safe_cex_engine::credential_selection::{CredentialRole, Selection};
use safe_cex_engine::request_context::{
    Context, Error, HttpOwnerRetirement, HttpRelease, Operation, Plan, Policy, Preflight,
    PreflightPolicy, PreflightPurpose, ReconciliationData, RetryPolicy,
    plan::{CallAuth, CallTerms, RetryWindow, SerialCall, SerialPolicy, Slot},
};
use safe_cex_engine::signing::Identity;

const WRITE: SerialCall = SerialCall {
    auth: CallAuth::Preflight,
    operation: Operation::Mutation,
    timeout_ms: 20_000,
    attempts: 2,
    pacing: None,
};
const READ: SerialCall = SerialCall {
    operation: Operation::Read,
    attempts: 1,
    ..WRITE
};
const RESTORE: SerialCall = SerialCall {
    attempts: 1,
    ..WRITE
};
const fn refusal(code: &'static str, kind: ErrorKind) -> Row {
    Row {
        key: Key::Text(code),
        verdict: Verdict::Refused(kind),
        only: None,
    }
}
// KuCoin Classic Futures common errors: 400005 is an invalid signature;
// 300003 is insufficient balance. Unlisted and rate-limit codes prove no outcome.
const TABLE: CodeTable = CodeTable {
    rows: &[
        refusal("400001", ErrorKind::AuthInvalid),
        refusal("400002", ErrorKind::AuthInvalid),
        refusal("400003", ErrorKind::AuthInvalid),
        refusal("400004", ErrorKind::AuthInvalid),
        Row {
            key: Key::Text("400005"),
            verdict: Verdict::RefusedResend(ErrorKind::AuthInvalid),
            only: None,
        },
        refusal("400006", ErrorKind::AuthPermission),
        refusal("400007", ErrorKind::AuthPermission),
        refusal("400100", ErrorKind::Rejected),
        refusal("300003", ErrorKind::Rejected),
        Row {
            key: Key::Text("429000"),
            verdict: Verdict::Unknown(Some(ErrorKind::RateLimited)),
            only: None,
        },
        Row {
            key: Key::Text("404"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: Some(Intent::Cancel),
        },
        Row {
            key: Key::Text("404000"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: Some(Intent::Cancel),
        },
        // the order is in a state that cannot be cancelled: fired, filled or already cancelled
        Row {
            key: Key::Text("100004"),
            verdict: Verdict::Refused(ErrorKind::Rejected),
            only: Some(Intent::Cancel),
        },
    ],
    success: &[Key::Text("200000")],
    unlisted: Verdict::Unknown(None),
    status: &[],
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum At {
    Cancel,
    Proof,
    Place,
    Restore,
    /// Reads the open stops: somebody else cancelled the old one, perhaps to move it too.
    Others,
    /// Takes the new stop back beside one another move placed.
    Withdraw,
}
#[derive(Default)]
pub(crate) struct State {
    #[cfg(not(target_arch = "wasm32"))]
    metadata_refusals: Vec<(Preflight, VenueError)>,
    runs: HashMap<CommandId, Run>,
    references: HashMap<String, [Option<(f64, f64)>; 3]>,
}
impl State {
    pub(super) fn busy(&self) -> bool {
        !self.runs.is_empty()
    }
    pub(super) fn editing(&self, id: &str) -> bool {
        self.runs.values().any(|run| run.original.id == id)
    }
}
struct Run {
    preflight: Preflight,
    plan: Option<Plan>,
    auth: (Selection, Identity),
    read: (Selection, Identity),
    original: Order,
    related: Vec<Order>,
    guards: Vec<StopGuard>,
    input: Command,
    deadline: f64,
    timer: Option<TimerId>,
    next: Option<(At, Step)>,
    replacement: Option<Replacement>,
    placement: Option<Step>,
    stop: Option<Box<StopProtect>>,
    /// The new stop goes out before the old one is cancelled (TEAL-1543): both only close.
    first: bool,
    /// The accepted new stop of a `first` edit; the old one once `kept`.
    placed: Option<String>,
    /// The position changed, so the old stop stays and the smaller one is cancelled instead.
    kept: bool,
    /// KuCoin accepted the cancel and named the old order in its answer.
    cancel_named: bool,
    /// KuCoin refused the cancel: the old order had ended, and not by this edit.
    cancel_refused: bool,
    /// A read after the cancel still showed the old order.
    still_shown: bool,
    cancelled: bool,
    restore_taken: bool,
    request_id: safe_cex_engine::RequestId,
    response_status: Option<u16>,
    /// The in-flight read before the plan, then whether it admitted the replacement.
    ahead: Option<Context>,
    ahead_checked: bool,
}
/// What one edit reads before its plan.
enum Ahead {
    /// KuCoin's live limit-price band, for a guarded limit amend (TEAL-242).
    Band(Band),
    /// The coin's open stops, for a smaller stop: another device may just have placed one (TEAL-1543).
    Stops { old: String, path: String },
}
impl Ahead {
    fn path(&self) -> String {
        match self {
            Ahead::Band(band) => band.path(),
            Ahead::Stops { path, .. } => path.clone(),
        }
    }
    fn check(&self, store: &safe_cex_engine::Store, status: u16, body: &str) -> Result<(), String> {
        match self {
            Ahead::Band(band) => band.check(status, body),
            Ahead::Stops { old, .. } => fit_stops::only_known(store, status, body, old),
        }
    }
    fn unreadable(&self) -> String {
        match self {
            Ahead::Band(band) => band.unreadable(),
            Ahead::Stops { .. } => fit_stops::UNREADABLE.into(),
        }
    }
    /// The stop that gets a smaller size.
    fn old(&self) -> Option<&str> {
        match self {
            Ahead::Band(_) => None,
            Ahead::Stops { old, .. } => Some(old),
        }
    }
}
pub struct AheadRead {
    command: CommandId,
    preflight: Preflight,
    context: Context,
    what: Ahead,
}
pub struct Request {
    command: CommandId,
    plan: Plan,
    slot: Slot,
    context: Context,
    at: At,
    step: Step,
    resent: bool,
}
impl Request {
    pub(crate) fn reconciliation(&self) -> Result<ReconciliationData, Error> {
        ReconciliationData::new(self.command.to_string())
    }
}
impl State {
    pub(crate) fn observe(&mut self, symbol: &str, source: StopTriggerType, price: f64, now: f64) {
        let slot = match source {
            StopTriggerType::LastPrice => 0,
            StopTriggerType::MarkPrice => 1,
            StopTriggerType::IndexPrice => 2,
        };
        self.references.entry(symbol.to_owned()).or_default()[slot] = Some((price, now));
    }
    fn reference(
        &self,
        store: &safe_cex_engine::Store,
        guard: &StopGuard,
        now: f64,
    ) -> Result<(), VenueError> {
        if guard.fitted {
            return Ok(());
        }
        let slot = match guard.reference {
            StopTriggerType::LastPrice => 0,
            StopTriggerType::MarkPrice => 1,
            StopTriggerType::IndexPrice => 2,
        };
        let observed = self
            .references
            .get(&guard.order.symbol)
            .and_then(|fields| fields[slot]);
        let ticker = store.ticker(&guard.order.symbol);
        let current = ticker.map(|t| match guard.reference {
            StopTriggerType::LastPrice => t.last,
            StopTriggerType::MarkPrice => t.mark,
            StopTriggerType::IndexPrice => t.index,
        });
        if !observed.is_some_and(|(price, seen)| {
            positive(price) && seen <= now && now - seen <= 5_000.0 && current == Some(price)
        }) {
            return Err(not_sent("The trigger source needs a fresh price update"));
        }
        Ok(())
    }
    pub(crate) fn retain_listed(&mut self, store: &safe_cex_engine::Store) {
        self.references
            .retain(|symbol, _| store.market(symbol).is_some());
    }
    pub(crate) fn retired(&mut self, owner: &HttpOwnerRetirement) {
        self.runs
            .retain(|_, run| !owner.matches_preflight(&run.preflight));
    }
}
pub(super) fn guarded(store: &safe_cex_engine::Store, id: &str) -> bool {
    store.order(id).is_some_and(|o| {
        advanced(o.kind)
            || o.kind == OrderType::Conditional
            || o.id.contains("__")
            || o.take_profit.is_some()
            || o.stop_loss.is_some()
            || store
                .orders()
                .iter()
                .any(|leg| leg.id.starts_with(&format!("{}__", o.id)))
    })
}
/// The edit only makes a stop smaller that is larger than its position (TEAL-1543).
fn fits(run: &Run) -> bool {
    matches!(run.input, Command::CoverFilledPart { .. })
}
pub(super) fn handles(store: &safe_cex_engine::Store, command: &Command) -> bool {
    matches!(command, Command::AmendOrder { id, .. } if guarded(store, id))
}

fn unknown(message: impl Into<String>) -> VenueError {
    VenueError::new(message).outcome(Outcome::Unknown)
}
fn protection_order(run: &Run) -> &Order {
    run.stop
        .as_ref()
        .map_or(&run.original, |stop| &stop.guard.order)
}
fn protection_name(order: &Order) -> (&'static str, &'static str) {
    let side = if order.side == OrderSide::Buy {
        "short"
    } else {
        "long"
    };
    let kind = if order.kind == OrderType::TakeProfit {
        "take profit"
    } else {
        "stop"
    };
    (side, kind)
}
fn gone(run: &Run, message: impl Into<String>, restored: bool) -> VenueError {
    let order = protection_order(run);
    let symbol = &order.symbol;
    let (side, kind) = protection_name(order);
    let words = if restored {
        format!(
            "Your {symbol} {side} position's {kind} is unchanged: its replacement was refused, so the original was put back as a new order"
        )
    } else {
        format!(
            "Your {symbol} {side} position has no {kind}: its {kind} was removed; please re-place it: {}",
            message.into()
        )
    };
    let mut error = VenueError::new(words);
    error.protection = Some(if restored {
        safe_cex_engine::error::Protection::Restored
    } else {
        safe_cex_engine::error::Protection::Unprotected
    });
    error.presents = true;
    error
}
/// One order fired before its cancel: the other, `rests`, is beside what that left of the position.
fn fired_first(store: &safe_cex_engine::Store, run: &Run, rests: &str) -> VenueError {
    let order = protection_order(run);
    let symbol = &order.symbol;
    let (side, kind) = protection_name(order);
    if run.kept {
        let mut error = VenueError::new(format!(
            "The smaller stop for your {symbol} {side} position fired before it could be cancelled. The old, larger one may still be open. Check your position and open orders."
        ))
        .partial_ids(&[rests.to_string()]);
        error.presents = true;
        return error;
    }
    let size = run
        .replacement
        .as_ref()
        .filter(|new| new.options.close != Some(true) && new.options.amount > 0.0)
        .map_or_else(String::new, |new| {
            let coins = new.options.amount * crate::account::contract_size(store, symbol);
            let base = store.market(symbol).map_or("", |m| m.base.as_str());
            let coins = safe_cex_engine::num::significant15(coins);
            format!(" for {} {base}", safe_cex_engine::num::format(coins))
        });
    let mut error = VenueError::new(format!(
        "Your old {kind} for your {symbol} {side} position fired before it could be cancelled. The new one{size} may still be open. Check your position and open orders."
    ))
    .partial_ids(&[rests.to_string()]);
    error.presents = true;
    error
}
/// Another move replaced the old stop first: its stop rests, and this one was taken back.
fn moved_elsewhere(run: &Run) -> VenueError {
    let order = protection_order(run);
    let (side, kind) = protection_name(order);
    let mut error = VenueError::new(format!(
        "The {kind} for your {} {side} position was changed elsewhere at the same time, so this change was taken back. Check your open orders.",
        order.symbol
    ));
    error.presents = true;
    error
}
fn words(run: &Run, at: At) -> String {
    let order = protection_order(run);
    let symbol = &order.symbol;
    let (side, kind) = protection_name(order);
    if run.first {
        let sized = run.original.close != Some(true)
            && run
                .replacement
                .as_ref()
                .is_some_and(|new| new.options.close != Some(true));
        let both = if sized {
            " If both fire, they can close up to the sum of their sizes."
        } else {
            ""
        };
        if fits(run) && !matches!(at, At::Others | At::Withdraw) {
            return if run.kept {
                format!(
                    "Your {symbol} {side} position changed while its stop was being made smaller, so the old stop stays. Cancelling the smaller one wasn’t confirmed, so both may still be open.{both} Check your open orders."
                )
            } else if at == At::Place {
                format!(
                    "Your {symbol} stop is larger than your position. Making it smaller wasn’t confirmed, so the old one was kept. Both may still be open.{both} Check your open orders."
                )
            } else {
                format!(
                    "A smaller stop for your {symbol} {side} position is in place, but cancelling the old, larger one wasn’t confirmed, so it may still be open.{both} Check your open orders."
                )
            };
        }
        return match at {
            At::Place => format!(
                "The new {kind} for your {symbol} {side} position wasn’t confirmed, so the old one was kept. Both may still be open.{both} Check your open orders before editing again."
            ),
            At::Others | At::Withdraw => format!(
                "The {kind} for your {symbol} {side} position was changed elsewhere at the same time, so two new ones may still be open.{both} Check your open orders."
            ),
            _ => format!(
                "Your new {kind} for your {symbol} {side} position is in place, but cancelling the old one wasn’t confirmed, so it may still be open.{both} Check your open orders."
            ),
        };
    }
    match at {
        At::Cancel => format!(
            "The {kind} edit for your {symbol} {side} position wasn’t confirmed. Check your open orders before editing again."
        ),
        At::Proof | At::Others | At::Withdraw => format!(
            "The {kind} cancellation for your {symbol} {side} position wasn’t confirmed, so no replacement was sent. Check your open orders before trying again."
        ),
        At::Place => format!(
            "The replacement {kind} for your {symbol} {side} position wasn’t confirmed. Check your open orders before adding protection."
        ),
        At::Restore => format!(
            "Restoring the original {kind} for your {symbol} {side} position wasn’t confirmed. Check your open orders before adding protection."
        ),
    }
}

fn call(at: At) -> SerialCall {
    match at {
        At::Proof | At::Others => READ,
        At::Restore => RESTORE,
        _ => WRITE,
    }
}
impl Kucoin {
    pub(crate) fn protective_command(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        input: Command,
    ) {
        let auth = self
            .slots()
            .select(CredentialRole::Mutation)
            .ok()
            .map(|(s, i)| (s, i.clone()));
        let Some(auth) = auth else {
            let Ok(root) = cx.admit_http_command(crate::local_mutation_command_policy()) else {
                return;
            };
            let _ = cx.fail_context(
                &root,
                not_sent("KuCoin credentials are required").kind(ErrorKind::AuthInvalid),
            );
            return;
        };
        let read = self
            .slots()
            .select(CredentialRole::Read { scope: None })
            .ok()
            .map(|(s, i)| (s, i.clone()))
            .unwrap_or_else(|| auth.clone());
        let Ok(preflight) = cx.begin_preflight(PreflightPolicy {
            purpose: PreflightPurpose::WriteAfterReads,
            read_credential: Some(read.0.authority(&read.1)),
            write_credential: Some(auth.0.authority(&auth.1)),
        }) else {
            return;
        };
        if cx.frame_fed() {
            let _ = cx.fail_preflight(
                &preflight,
                not_sent(
                    "Your KuCoin stop is unchanged because its trigger price couldn’t be checked",
                ),
            );
            return;
        }
        let (Command::AmendOrder { id, .. } | Command::CoverFilledPart { id, .. }) = &input else {
            unreachable!()
        };
        let original = cx.store.order(id).unwrap().clone();
        if let Err(error) = cx.park_preflight(&preflight) {
            let _ = cx.fail_preflight(&preflight, error.venue_error());
            return;
        }
        let parent_id = original.id.split("__").next().unwrap();
        let related = cx
            .store
            .orders()
            .iter()
            .filter(|order| {
                order.id == parent_id || order.id.starts_with(&format!("{parent_id}__"))
            })
            .cloned()
            .collect();
        let symbol = original.symbol.clone();
        let timer = cx.set_timer(20.0);
        self.trading.protective.runs.insert(
            command,
            Run {
                preflight,
                plan: None,
                auth,
                read,
                original,
                related,
                guards: vec![],
                input,
                deadline: cx.now + 10_000.0,
                timer: Some(timer),
                next: None,
                replacement: None,
                placement: None,
                stop: None,
                first: false,
                placed: None,
                kept: false,
                cancel_named: false,
                still_shown: false,
                cancel_refused: false,
                cancelled: false,
                restore_taken: false,
                request_id: safe_cex_engine::RequestId(0),
                response_status: None,
                ahead: None,
                ahead_checked: false,
            },
        );
        if !self.account_metadata_ready(cx, &symbol) {
            self.account_metadata(cx, &symbol);
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn protective_metadata_refused(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        symbol: Option<&str>,
        error: &VenueError,
    ) {
        let commands: Vec<_> = self
            .trading
            .protective
            .runs
            .iter()
            .filter(|(_, run)| {
                run.plan.is_none() && symbol.is_none_or(|symbol| run.original.symbol == symbol)
            })
            .map(|(command, _)| *command)
            .collect();
        for command in commands {
            let run = self.trading.protective.runs.remove(&command).unwrap();
            if let Some(timer) = run.timer {
                cx.clear_timer(timer);
            }
            self.trading
                .protective
                .metadata_refusals
                .push((run.preflight, error.clone()));
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn finish_protective_metadata_refusals(&mut self, cx: &mut Cx<'_, Pending>) {
        for (preflight, error) in std::mem::take(&mut self.trading.protective.metadata_refusals) {
            let _ = cx.fail_preflight(&preflight, error);
        }
    }
    pub(crate) fn protective_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) -> bool {
        let Some(command) = self
            .trading
            .protective
            .runs
            .iter()
            .find_map(|(id, run)| (run.timer == Some(timer)).then_some(*id))
        else {
            return false;
        };
        let mut run = self.trading.protective.runs.remove(&command).unwrap();
        run.timer = None;
        if cx.now >= run.deadline {
            let _ = cx.fail_preflight(
                &run.preflight,
                not_sent("KuCoin account metadata unavailable"),
            );
        } else if self.account_metadata_ready(cx, &run.original.symbol) {
            let preflight = run.preflight.clone();
            self.trading.protective.runs.insert(command, run);
            if let Err(error) = cx.request_preflight_ready(&preflight) {
                let _ = cx.fail_preflight(&preflight, error.venue_error());
            }
        } else {
            run.timer = Some(cx.set_timer(20.0));
            self.trading.protective.runs.insert(command, run);
        }
        true
    }
    pub(crate) fn protective_ready(&mut self, cx: &mut Cx<'_, Pending>, preflight: &Preflight) {
        let Some(command) = self
            .trading
            .protective
            .runs
            .iter()
            .find_map(|(id, r)| (r.preflight.owner() == preflight.owner()).then_some(*id))
        else {
            return;
        };
        let mut run = self.trading.protective.runs.remove(&command).unwrap();
        let result = (|| {
            run.guards.clear();
            if run
                .related
                .iter()
                .any(|order| cx.store.order(&order.id) != Some(order))
            {
                return Err("KuCoin stop changed or filled before cancellation".to_string());
            }
            let (parent, opts) = match &run.input {
                Command::AmendOrder {
                    id, price, amount, ..
                } => self.replacement(cx, id, *price, *amount)?,
                Command::CoverFilledPart { id, .. } => {
                    let size = self.fit_size(cx.store, cx.now, id)?;
                    let (parent, mut opts) = self.replacement(cx, id, None, None)?;
                    opts.amount = size;
                    let id = safe_cex_crypto::uuid::uuid_with_entropy(|b| cx.fill_entropy(b))?;
                    opts.client_order_id = Some(format!("{}{id}", fit_stops::FITTED));
                    (parent, opts)
                }
                _ => unreachable!(),
            };
            let stop_limit = native_stop_limit(&parent);
            run.placement = Some(self.format_placement(cx, &opts, stop_limit)?);
            let leg = parent.id != run.original.id;
            let targets: Vec<_> = if advanced(run.original.kind) {
                vec![run.original.clone()]
            } else {
                run.related
                    .iter()
                    .filter(|order| order.id != parent.id && advanced(order.kind))
                    .cloned()
                    .collect()
            };
            if targets.is_empty() {
                return Err(
                    "KuCoin attached protection shape is unavailable; order was not changed".into(),
                );
            }
            let mut first = None;
            for target in run.related.iter().filter(|order| advanced(order.kind)) {
                if target.filled != 0.0 && target.id == parent.id {
                    return Err("KuCoin stop already filled; it was not changed".into());
                }
                let mut stop = self
                    .stop_protect(cx, &target.id, &parent, &opts)?
                    .ok_or("KuCoin protection metadata unavailable")?;
                stop.guard.below = Some(
                    matches!(target.kind, OrderType::StopLoss | OrderType::Conditional)
                        == (target.side == OrderSide::Sell),
                );
                stop.guard.closes = Some(if target.side == OrderSide::Sell {
                    PositionSide::Long
                } else {
                    PositionSide::Short
                });
                stop.guard
                    .validate(cx.store, cx.now)
                    .map_err(|e| e.message)?;
                run.guards.push(stop.guard.clone());
                if target.id == targets[0].id {
                    first = Some(stop);
                }
            }
            let mut stop = first.ok_or("KuCoin protection shape changed before cancellation")?;
            stop.restorable &= !leg && run.original.parent_id.is_none() && run.related.len() == 1;
            let filled = parent
                .extra
                .as_ref()
                .and_then(|e| e.filled_in_placement_units)
                .unwrap_or(parent.filled / crate::account::contract_size(cx.store, &parent.symbol));
            // only orders that can only close may rest beside each other, so the new one decides
            run.first = !leg
                && run.related.len() == 1
                && advanced(run.original.kind)
                && (opts.reduce_only == Some(true) || opts.close == Some(true));
            if fits(&run) && !run.first {
                return Err("KuCoin stop has other orders attached; it was not changed".into());
            }
            let new = if run.first {
                run.placement.take()
            } else {
                None
            };
            let step =
                new.unwrap_or_else(|| cancel(&parent.id, &api_symbol(cx.store, &parent.symbol)));
            let ahead = if fits(&run) {
                let coin = api_symbol(cx.store, &parent.symbol);
                Some(Ahead::Stops {
                    old: parent.id.clone(),
                    path: format!("/api/v1/stopOrders?status=active&symbol={coin}&pageSize=100"),
                })
            } else {
                Band::of(cx, &opts).map(Ahead::Band)
            };
            run.replacement = Some(Replacement {
                amended: (run.original.side, run.original.kind),
                id: parent.id,
                options: opts,
                stop_limit,
                filled,
                polls: 0,
                read_retries: 0,
            });
            run.stop = Some(stop);
            Ok((step, ahead))
        })();
        let (step, ahead) = match result {
            Ok(step) => step,
            Err(error) => {
                let _ = cx.fail_preflight(preflight, not_sent(error));
                return;
            }
        };
        if let Some(ahead) = ahead.filter(|_| !run.ahead_checked) {
            self.protective_ahead_start(cx, command, run, preflight, ahead);
            return;
        }
        let (plan, slot) = match cx.admit_serial_plan(
            preflight,
            WRITE,
            SerialPolicy {
                credential: Some(run.auth.0.authority(&run.auth.1)),
                pacing: None,
                // A definitive family miss may precede a confirmed replacement.
                refusals_complete: true,
            },
        ) {
            Ok(value) => value,
            Err(error) => {
                let _ = cx.fail_preflight(preflight, error.venue_error());
                return;
            }
        };
        run.plan = Some(plan.clone());
        let at = if run.first { At::Place } else { At::Cancel };
        self.trading.protective.runs.insert(command, run);
        self.protective_issue(cx, command, plan, slot, at, step);
    }
    fn protective_ahead_start(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        mut run: Run,
        preflight: &Preflight,
        what: Ahead,
    ) {
        let signer = matches!(what, Ahead::Stops { .. }).then(|| run.read.clone());
        let policy = Policy {
            operation: Operation::Read,
            credential: signer.as_ref().map(|(slot, key)| slot.authority(key)),
            timeout_ms: READ.timeout_ms,
            pacing: None,
            retry: RetryPolicy::Never,
        };
        let terms = CallTerms {
            wait_ms: 0,
            timeout_ms: READ.timeout_ms,
            attempts: 1,
            retry_window: RetryWindow::FreshAttempt,
        };
        let context = match signer {
            Some(_) => cx.preflight_read_context(preflight, policy, terms),
            None => cx.preflight_public_read_context(preflight, policy, terms),
        };
        let context = match context {
            Ok(context) => context,
            Err(error) => {
                self.stops_read(cx, what.old(), false);
                let _ = cx.fail_preflight(preflight, error.venue_error().outcome(Outcome::NotSent));
                return;
            }
        };
        let old = what.old().map(str::to_owned);
        let path = what.path();
        let unreadable = what.unreadable();
        run.ahead = Some(context.clone());
        self.trading.protective.runs.insert(command, run);
        let pending = Pending::Ahead(AheadRead {
            command,
            preflight: preflight.clone(),
            context: context.clone(),
            what,
        });
        let url = format!("{}{}", crate::REST, crate::encoded_path(&path));
        let sent = if let Some((_, key)) = signer {
            let broker = self.options.broker.as_ref();
            let recipe = crate::sign::dispatch::Http::new(
                key,
                Method::Get,
                crate::REST,
                path,
                None,
                broker.map(crate::sign::BrokerOptions::descriptor),
            );
            cx.request_signed_managed(
                context,
                None,
                Method::Get,
                url,
                None,
                Box::new(recipe),
                pending,
            )
            .is_ok()
        } else {
            cx.request_managed(context, None, Method::Get, url, None, pending)
                .is_ok()
        };
        if !sent {
            self.trading.protective.runs.remove(&command);
            self.stops_read(cx, old.as_deref(), false);
            let _ = cx.fail_preflight(preflight, not_sent(unreadable));
        }
    }
    /// The run still waiting on exactly this read.
    fn ahead_run(&mut self, read: &AheadRead) -> Option<Run> {
        let runs = &mut self.trading.protective.runs;
        runs.get(&read.command)
            .filter(|run| {
                run.preflight.owner() == read.preflight.owner()
                    && run.ahead.as_ref() == Some(&read.context)
            })
            .is_some()
            .then(|| runs.remove(&read.command).unwrap())
    }
    pub(crate) fn protective_ahead_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        read: AheadRead,
        status: u16,
        body: &str,
    ) {
        if cx
            .validate_preflight_delivery(&read.preflight, &read.context)
            .is_err()
        {
            return;
        }
        let Some(mut run) = self.ahead_run(&read) else {
            return;
        };
        let checked = read.what.check(cx.store, status, body);
        let readable = checked.as_ref().err().map(String::as_str) != Some(fit_stops::UNREADABLE);
        self.stops_read(cx, read.what.old(), readable);
        if let Err(message) = checked {
            let _ = cx.fail_preflight(&read.preflight, not_sent(message));
            return;
        }
        if let Err(error) = cx.finish_preflight_call(&read.preflight, &read.context) {
            let _ = cx.fail_preflight(&read.preflight, error.venue_error());
            return;
        }
        run.ahead = None;
        run.ahead_checked = true;
        self.trading.protective.runs.insert(read.command, run);
        self.protective_ready(cx, &read.preflight);
    }
    pub(crate) fn protective_ahead_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        read: AheadRead,
        error: VenueError,
    ) {
        if self.ahead_run(&read).is_some() {
            self.stops_read(cx, read.what.old(), false);
            let error = if error.kind == Some(ErrorKind::RateLimited)
                && error.outcome == Some(Outcome::NotSent)
            {
                error
            } else {
                not_sent(read.what.unreadable())
            };
            let _ = cx.fail_preflight(&read.preflight, error);
        }
    }
    pub(crate) fn protective_plan_ready(&mut self, cx: &mut Cx<'_, Pending>, plan: &Plan) {
        let Some(command) = self.trading.protective.runs.iter().find_map(|(id, run)| {
            run.plan
                .as_ref()
                .filter(|p| p.owner() == plan.owner())
                .map(|_| *id)
        }) else {
            return;
        };
        let next = self
            .trading
            .protective
            .runs
            .get_mut(&command)
            .unwrap()
            .next
            .take();
        let Some((at, step)) = next else { return };
        let step = self.fit_rechecked(cx, command, plan, at).unwrap_or(step);
        match cx
            .plan_slots(plan)
            .and_then(|s| s.into_iter().next().ok_or(Error::State))
        {
            Ok(slot) => self.protective_issue(cx, command, plan.clone(), slot, at, step),
            Err(error) => {
                let _ = cx.fail_plan(plan, error.venue_error());
            }
        }
    }
    /// What to cancel instead of the old stop, when the position no longer fits the smaller one.
    fn fit_rechecked(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        plan: &Plan,
        at: At,
    ) -> Option<Step> {
        let run = self.trading.protective.runs.get(&command)?;
        let new = run.replacement.as_ref()?;
        if at != At::Cancel
            || !fits(run)
            || run.kept
            || run.placed.is_none()
            || self.fit_holds(cx.store, cx.now, &run.original, new.options.amount)
        {
            return None;
        }
        let run = self.trading.protective.runs.get_mut(&command)?;
        run.kept = true;
        let target = run.replacement.as_mut()?;
        target.filled = 0.0;
        let old = std::mem::replace(&mut target.id, run.placed.take()?);
        run.placed = Some(old);
        let leaving = target.id.clone();
        let _ = cx.present_plan_failure(plan, words(run, At::Cancel));
        let symbol = api_symbol(cx.store, &run.original.symbol);
        Some(cancel(&leaving, &symbol))
    }
    fn protective_issue(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        plan: Plan,
        slot: Slot,
        at: At,
        step: Step,
    ) {
        // The engine counts this command as a cancel, so its new stop has to be declared.
        let covers = self.trading.protective.runs.get(&command);
        let covers = covers.filter(|run| at == At::Place && fits(run));
        let context = match at {
            _ if let Some(run) = covers => {
                cx.plan_cancel_cover_leg_context(&plan, &slot, [&run.original])
            }
            At::Cancel | At::Withdraw => cx.plan_protection_cancel_leg_context(&plan, &slot),
            At::Proof | At::Others => cx.plan_leg_context(&plan, &slot),
            _ => cx.plan_leg_context_with_intent(&plan, &slot, Intent::Place),
        };
        match context {
            Ok(context) => self.protective_queue(
                cx,
                Request {
                    command,
                    plan,
                    slot,
                    context,
                    at,
                    step,
                    resent: false,
                },
            ),
            Err(error) => {
                let _ = cx.fail_plan(&plan, error.venue_error());
            }
        }
    }
    fn protective_queue(&mut self, cx: &mut Cx<'_, Pending>, pending: Request) {
        let Some(run) = self.trading.protective.runs.get(&pending.command) else {
            return;
        };
        let plan = pending.plan.clone();
        if let Err(error) = cx.present_plan_failure(&plan, words(run, pending.at)) {
            let _ = cx.fail_plan(&plan, error.venue_error());
            return;
        }
        let auth = if matches!(pending.at, At::Proof | At::Others) {
            &run.read
        } else {
            &run.auth
        };
        let recipe = crate::sign::dispatch::Http::new(
            auth.1.clone(),
            pending.step.method,
            crate::REST,
            pending.step.path.clone(),
            pending.step.body.clone(),
            self.options
                .broker
                .as_ref()
                .map(crate::sign::BrokerOptions::descriptor),
        );
        if let Some(receipt) = &pending.step.receipt {
            cx.command_progress(pending.command, vec![receipt.clone()]);
        }
        self.side_stop_sent(pending.step.side_stop.as_ref());
        let command = pending.command;
        let places = pending.at == At::Place;
        match cx.request_signed_managed(
            pending.context.clone(),
            None,
            pending.step.method,
            format!("{}{}", crate::REST, crate::encoded_path(&pending.step.path)),
            pending.step.body.clone(),
            Box::new(recipe),
            Pending::Protective(pending),
        ) {
            Ok(request) => {
                if let Some(run) = self.trading.protective.runs.get_mut(&command) {
                    run.request_id = request;
                    run.response_status = None;
                    if places && fits(run) {
                        let state = &mut self.trading.fit_stops;
                        state.smaller_sent(&run.original.id, Some(cx.now));
                    }
                }
            }
            Err((Pending::Protective(pending), error)) => {
                self.protective_failed(cx, pending, error.venue_error());
            }
            // As before this hook: any other returned Pending is not this run's.
            Err(_) => {}
        }
    }
    pub(crate) fn protective_veto(
        &self,
        store: &safe_cex_engine::Store,
        pending: &Request,
        release: &HttpRelease,
    ) -> Result<(), VenueError> {
        if matches!(pending.at, At::Proof | At::Others) {
            return Ok(());
        }
        let run = self
            .trading
            .protective
            .runs
            .get(&pending.command)
            .filter(|r| {
                r.plan
                    .as_ref()
                    .is_some_and(|p| p.owner() == pending.plan.owner())
            })
            .ok_or_else(|| not_sent("KuCoin protective edit was retired"))?;
        let stop = run
            .stop
            .as_ref()
            .ok_or_else(|| not_sent("KuCoin stop guard unavailable"))?;
        // another stop stands: cancelling this one by its ID is right whatever changed since
        if run.first && matches!(pending.at, At::Cancel | At::Withdraw) {
            return Ok(());
        }
        if run.first || pending.at == At::Cancel {
            let parent = &run.replacement.as_ref().unwrap().id;
            let related: Vec<_> = store
                .orders()
                .iter()
                .filter(|order| order.id == *parent || order.id.starts_with(&format!("{parent}__")))
                .collect();
            if related.len() != run.related.len()
                || run.related.iter().any(|order| !related.contains(&order))
            {
                let mut error = not_sent(
                    "Your KuCoin order was not changed: it changed or filled before cancellation (protection group changed)",
                );
                error.presents = true;
                return Err(error);
            }
            return run
                .guards
                .iter()
                .try_for_each(|guard| {
                    guard.validate(store, release.time.raw_ms).and_then(|_| {
                        self.trading
                            .protective
                            .reference(store, guard, release.time.raw_ms)
                            .map_err(|mut error| {
                                error.message = format!(
                                    "Your {} order was not changed: {}",
                                    guard.order.symbol, error.message
                                );
                                error
                            })
                    })
                })
                .map_err(|mut error| {
                    error.presents = true;
                    error
                });
        }
        let parent = &run.replacement.as_ref().unwrap().id;
        if store
            .orders()
            .iter()
            .any(|order| order.id == *parent || order.id.starts_with(&format!("{parent}__")))
            || self.account_order_filled(parent) > run.replacement.as_ref().unwrap().filled
        {
            return Err(gone(
                run,
                "new order or fill invalidated cancellation proof",
                false,
            )
            .outcome(Outcome::NotSent));
        }
        for guard in &run.guards {
            if let Some(side) = guard.closes
                && !store
                    .positions()
                    .iter()
                    .any(|p| p.symbol == guard.order.symbol && p.side == side && p.contracts > 0.0)
            {
                return Err(
                    gone(run, "no position remains on its protected side", false)
                        .outcome(Outcome::NotSent),
                );
            }
            let trigger = if pending.at == At::Restore {
                stop.original_trigger
            } else {
                guard.trigger
            };
            guard
                .validate_trigger(store, release.time.raw_ms, trigger)
                .and_then(|_| {
                    self.trading
                        .protective
                        .reference(store, guard, release.time.raw_ms)
                })
                .map_err(|error| gone(run, error.message, false).outcome(Outcome::NotSent))?;
        }
        Ok(())
    }
    pub(crate) fn protective_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        pending: Request,
        error: VenueError,
    ) {
        if !self
            .trading
            .protective
            .runs
            .get(&pending.command)
            .is_some_and(|run| {
                run.plan
                    .as_ref()
                    .is_some_and(|plan| plan.owner() == pending.plan.owner())
            })
        {
            return;
        }
        let mut run = self
            .trading
            .protective
            .runs
            .remove(&pending.command)
            .unwrap();
        run.response_status = None;
        if pending.at == At::Proof {
            self.protective_proof_error(cx, &pending, run, error.message);
            return;
        }
        if pending.at == At::Others {
            self.protective_others(cx, &pending, run, None);
            return;
        }
        if run.placed.is_some() {
            self.protective_both_rest(cx, &pending, &run, pending.at);
            return;
        }
        let error = if run.cancelled
            && error.outcome == Some(Outcome::NotSent)
            && error.protection.is_none()
        {
            gone(&run, error.message, false)
        } else {
            error
        };
        let mut error = error;
        if error.outcome == Some(Outcome::NotSent) {
            if pending.at == At::Place && fits(&run) {
                let state = &mut self.trading.fit_stops;
                state.smaller_sent(&run.original.id, None);
            }
            error.presents = true;
        }
        let _ = cx.fail_plan(&pending.plan, error);
    }
    /// The new stop rests, but a cancel beside it failed or never left: two may be open.
    fn protective_both_rest(&self, cx: &mut Cx<'_, Pending>, pending: &Request, run: &Run, at: At) {
        let _ = cx.inherit_plan_uncertainty(&pending.plan);
        let mut error = unknown(words(run, at));
        error.presents = true;
        let _ = cx.fail_plan(&pending.plan, error);
    }
    /// A place-first edit with one of its two orders gone: `rests`, the other, is the answer.
    fn protective_replaced(
        &self,
        cx: &mut Cx<'_, Pending>,
        pending: &Request,
        run: &Run,
        rests: String,
    ) {
        let finished = cx
            .finish_plan_call(&pending.plan, &pending.slot, &pending.context)
            .and_then(|_| cx.done_plan(&pending.plan, json(&[rests])));
        let new = run.replacement.as_ref().unwrap();
        if let Err(error) = finished {
            let _ = cx.fail_plan(&pending.plan, error.venue_error());
        } else if fits(run) && !run.kept && new.filled == 0.0 {
            fit_stops::made_smaller(cx, &run.original, new.options.amount);
        }
    }
    /// The old stop was cancelled, but not by this edit. If another edit moved it at the same
    /// time, its new stop rests beside ours. The later one goes, and only if the other covers the
    /// whole position: losing the only stop is worse than having two (TEAL-1543).
    fn protective_others(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        pending: &Request,
        mut run: Run,
        body: Option<&str>,
    ) {
        let symbol = api_symbol(cx.store, &run.original.symbol);
        let new = run.placed.clone().unwrap_or_default();
        let beside = body.map_or(Beside::Unsure, |body| {
            stop_beside(cx.store, body, &new, &run.original.id)
        });
        let replacement = run.replacement.as_mut().unwrap();
        let looks = if matches!(beside, Beside::Nothing) {
            3
        } else {
            10
        };
        if matches!(beside, Beside::Whole) {
            self.protective_next(cx, pending, run, At::Withdraw, cancel(&new, &symbol), 20);
        } else if replacement.polls < looks {
            replacement.polls += 1;
            let step = open_stops(replacement.clone(), &symbol);
            self.protective_next(cx, pending, run, At::Others, step, 100);
        } else if !run.cancelled {
            self.protective_both_rest(cx, pending, &run, At::Cancel);
        } else if matches!(beside, Beside::Nothing) {
            self.protective_replaced(cx, pending, &run, new);
        } else {
            self.protective_both_rest(cx, pending, &run, At::Others);
        }
    }
    /// The smaller stop is gone again, so the old one that stays may need another.
    fn fit_taken_back(&mut self, run: &Run) {
        if run.kept {
            let state = &mut self.trading.fit_stops;
            state.smaller_sent(&run.original.id, None);
        }
    }
    fn protective_proof_error(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        pending: &Request,
        mut run: Run,
        message: String,
    ) {
        let replacement = run.replacement.as_mut().unwrap();
        if replacement.read_retries < 2 {
            replacement.read_retries += 1;
            let step = confirm_cancel(
                replacement.clone(),
                &api_symbol(cx.store, &run.original.symbol),
            );
            self.protective_next(cx, pending, run, At::Proof, step, 100);
        } else {
            let _ = cx.inherit_plan_uncertainty(&pending.plan);
            let error = unknown(if run.first {
                words(&run, At::Proof)
            } else {
                format!(
                    "KuCoin cancel was sent but could not be confirmed: {message}. Check Open Orders"
                )
            });
            native_unknown(cx, pending.command, &run, &error);
            let _ = cx.fail_plan(&pending.plan, error);
        }
    }
    /// The cancel has not settled yet: reads again, 30 times at most.
    fn protective_proof_again(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        pending: &Request,
        mut run: Run,
    ) {
        let replacement = run.replacement.as_mut().unwrap();
        if replacement.polls >= 30 {
            // accepted by name and then denied on every read: the old order is gone
            if run.cancel_named
                && !run.still_shown
                && let Some(new) = run.placed.take()
            {
                self.account_order_terminal(cx, &run.replacement.as_ref().unwrap().id);
                self.fit_taken_back(&run);
                self.protective_replaced(cx, pending, &run, new);
                return;
            }
            if run.cancel_refused && !run.still_shown && run.placed.is_some() && !run.kept {
                replacement.polls = 0;
                let symbol = api_symbol(cx.store, &run.original.symbol);
                let step = open_stops(replacement.clone(), &symbol);
                self.protective_next(cx, pending, run, At::Others, step, 20);
                return;
            }
            let _ = cx.inherit_plan_uncertainty(&pending.plan);
            let error = unknown(words(&run, At::Proof));
            native_unknown(cx, pending.command, &run, &error);
            let _ = cx.fail_plan(&pending.plan, error);
            return;
        }
        replacement.polls += 1;
        let step = confirm_cancel(
            replacement.clone(),
            &api_symbol(cx.store, &run.original.symbol),
        );
        self.protective_next(cx, pending, run, At::Proof, step, 100);
    }
    fn protective_next(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        pending: &Request,
        mut run: Run,
        at: At,
        step: Step,
        delay: u32,
    ) {
        run.next = Some((at, step));
        self.trading.protective.runs.insert(pending.command, run);
        if let Err(error) = cx.continue_serial_plan_after(
            &pending.plan,
            &pending.slot,
            &pending.context,
            delay,
            call(at),
        ) {
            let _ = cx.fail_plan(&pending.plan, error.venue_error());
        }
    }
    pub(crate) fn protective_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        mut pending: Request,
        status: u16,
        body: &str,
    ) {
        if cx
            .validate_plan_delivery(&pending.plan, &pending.context)
            .is_err()
        {
            return;
        }
        let Some(mut run) = self.trading.protective.runs.remove(&pending.command) else {
            return;
        };
        run.response_status = Some(status);
        let envelope = serde_json::from_str::<Envelope<'_>>(body).ok();
        let success =
            (200..300).contains(&status) && envelope.as_ref().is_some_and(|e| e.code == "200000");
        if pending.at == At::Proof {
            // right after a cancel KuCoin may deny the order for a moment, then show it cancelled
            if envelope.as_ref().is_some_and(Envelope::order_unknown) {
                self.protective_proof_again(cx, &pending, run);
                return;
            }
            self.protective_proof(cx, pending, run, envelope.filter(|_| success));
            return;
        }
        if pending.at == At::Others {
            self.protective_others(cx, &pending, run, success.then_some(body));
            return;
        }
        let placed = if matches!(pending.at, At::Place | At::Restore) && success {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct Created {
                order_id: String,
            }
            envelope
                .as_ref()
                .and_then(|e| e.data)
                .and_then(|d| serde_json::from_str::<Created>(d.get()).ok())
                .filter(|d| {
                    !d.order_id.is_empty() && d.order_id != run.replacement.as_ref().unwrap().id
                })
                .map(|d| d.order_id)
        } else {
            None
        };
        let cancels = matches!(pending.at, At::Cancel | At::Withdraw);
        if success && (cancels || placed.is_some()) {
            let ids: Vec<String> = placed.clone().into_iter().collect();
            if let Err(error) = cx.http_write_fact(
                &pending.context,
                WriteFact::Accepted {
                    order_ids: ids.clone(),
                },
                None,
            ) {
                let _ = cx.fail_plan(&pending.plan, error.venue_error());
                return;
            }
            if cancels {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Cancelled {
                    cancelled_order_ids: Vec<String>,
                }
                let target = match &run.placed {
                    Some(new) if pending.at == At::Withdraw => new,
                    _ => &run.replacement.as_ref().unwrap().id,
                };
                let named = envelope
                    .as_ref()
                    .and_then(|e| e.data)
                    .and_then(|d| serde_json::from_str::<Cancelled>(d.get()).ok())
                    .is_some_and(|d| d.cancelled_order_ids.contains(target));
                if pending.at == At::Withdraw {
                    if named {
                        let _ = cx.fail_plan(&pending.plan, moved_elsewhere(&run));
                    } else {
                        self.protective_both_rest(cx, &pending, &run, pending.at);
                    }
                    return;
                }
                run.cancel_named = named;
                let step = confirm_cancel(
                    run.replacement.as_ref().unwrap().clone(),
                    &api_symbol(cx.store, &run.original.symbol),
                );
                self.protective_next(cx, &pending, run, At::Proof, step, 20);
            } else {
                if let Some(id) = placed {
                    self.account_placed_order(cx, &id, pending.step.body.as_deref().unwrap());
                    if run.first {
                        let old = &run.replacement.as_ref().unwrap().id;
                        let step = cancel(old, &api_symbol(cx.store, &run.original.symbol));
                        run.placed = Some(id);
                        let named = cx.present_plan_failure(&pending.plan, words(&run, At::Cancel));
                        if let Err(error) = named {
                            let _ = cx.fail_plan(&pending.plan, error.venue_error());
                            return;
                        }
                        self.protective_next(cx, &pending, run, At::Cancel, step, 20);
                        return;
                    }
                }
                if let Err(error) =
                    cx.finish_plan_call(&pending.plan, &pending.slot, &pending.context)
                {
                    let _ = cx.fail_plan(&pending.plan, error.venue_error());
                    return;
                }
                if pending.at == At::Restore {
                    let _ = cx.fail_plan(&pending.plan, gone(&run, "", true));
                } else {
                    if let Err(error) = cx.done_plan(&pending.plan, json(&ids)) {
                        let _ = cx.fail_plan(&pending.plan, error.venue_error());
                    }
                }
            }
            return;
        }
        let message = envelope.as_ref().map_or_else(
            || format!("Invalid KuCoin response (HTTP {status})"),
            |e| format!("KuCoin API Error {}: {} (HTTP {status})", e.code, e.msg),
        );
        let native = envelope.as_ref().map(|e| Native {
            code: NativeCode::Text(e.code),
            message: e.msg,
        });
        let fact = match cx.classify_write(&pending.context, &TABLE, native.as_ref(), message) {
            Ok(fact) => fact,
            Err(error) => {
                let _ = cx.fail_plan(&pending.plan, error.venue_error());
                return;
            }
        };
        let fact: Fact = if status == 429 || success {
            fact.unproven()
        } else {
            fact
        };
        let error = fact.error().clone();
        let refused = fact.verdict().is_refusal();
        let grant = match cx.http_write_fact(
            &pending.context,
            WriteFact::Failed {
                fact,
                known_effects: false,
            },
            None,
        ) {
            Ok(grant) => grant,
            Err(error) => {
                let _ = cx.fail_plan(&pending.plan, error.venue_error());
                return;
            }
        };
        if let Some(grant) = grant
            && pending.at != At::Restore
            && !pending.resent
        {
            pending.resent = true;
            match cx.plan_resend_context(&pending.plan, &pending.slot, &pending.context, grant) {
                Ok(context) => {
                    pending.context = context;
                    self.trading.protective.runs.insert(pending.command, run);
                    self.protective_queue(cx, pending);
                }
                Err(error) => {
                    let _ = cx.fail_plan(&pending.plan, error.venue_error());
                }
            }
            return;
        }
        if pending.at == At::Withdraw {
            self.protective_both_rest(cx, &pending, &run, pending.at);
            return;
        }
        if refused
            && status == 404
            && pending.at == At::Cancel
            && matches!(
                pending.step.call,
                Call::Cancel {
                    fallback: false,
                    ..
                }
            )
        {
            let id = run.replacement.as_ref().unwrap().id.clone();
            let step = Step {
                receipt: None,
                side_stop: None,
                method: Method::Delete,
                path: format!("/api/v1/stopOrders/{}", encode(&id)),
                body: None,
                call: Call::Cancel { id, fallback: true },
            };
            // The native order-family fallback has no pacing delay.
            match cx.continue_serial_plan(&pending.plan, &pending.slot, &pending.context, WRITE) {
                Ok(slot) => {
                    self.trading.protective.runs.insert(pending.command, run);
                    self.protective_issue(
                        cx,
                        pending.command,
                        pending.plan,
                        slot,
                        At::Cancel,
                        step,
                    );
                }
                Err(error) => {
                    let _ = cx.fail_plan(&pending.plan, error.venue_error());
                }
            }
        } else if refused && run.first && pending.at == At::Cancel {
            // the old one may have fired or been cancelled already: its own row says which
            run.cancel_refused = true;
            let step = confirm_cancel(
                run.replacement.as_ref().unwrap().clone(),
                &api_symbol(cx.store, &run.original.symbol),
            );
            self.protective_next(cx, &pending, run, At::Proof, step, 20);
        } else if refused
            && pending.at == At::Place
            && run.cancelled
            && !run.restore_taken
            && run.stop.as_ref().is_some_and(|s| s.restorable)
        {
            run.restore_taken = true;
            let restore = run.stop.as_ref().unwrap().restore.clone();
            self.protective_next(cx, &pending, run, At::Restore, restore, 20);
        } else {
            let error = if refused && run.first {
                let order = protection_order(&run);
                let (_, kind) = protection_name(order);
                let mut error = error;
                error.message = if fits(&run) {
                    let state = &mut self.trading.fit_stops;
                    state.smaller_sent(&run.original.id, None);
                    format!(
                        "Your {} stop is larger than your position, so KuCoin would cancel it without closing anything. Making it smaller failed: {}. Check your position and its stop.",
                        order.symbol, error.message
                    )
                } else {
                    format!(
                        "Your {} {kind} was not changed: {}",
                        order.symbol, error.message
                    )
                };
                error.presents = true;
                error
            } else if refused && run.cancelled {
                gone(
                    &run,
                    if pending.at == At::Restore {
                        format!(
                            "its replacement and the put-back were both refused ({})",
                            error.message
                        )
                    } else {
                        error.message
                    },
                    false,
                )
            } else {
                error
            };
            if error.outcome == Some(Outcome::Unknown) {
                native_unknown(cx, pending.command, &run, &error);
            }
            let _ = cx.fail_plan(&pending.plan, error);
        }
    }
    fn protective_proof(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        pending: Request,
        mut run: Run,
        envelope: Option<Envelope<'_>>,
    ) {
        #[derive(Clone, Copy, Deserialize)]
        struct Fill(#[serde(deserialize_with = "safe_cex_engine::de::number")] f64);
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Proof {
            #[serde(default, alias = "orderId")]
            id: String,
            #[serde(default)]
            is_active: Option<bool>,
            #[serde(default)]
            cancel_exist: Option<bool>,
            #[serde(default)]
            status: String,
            #[serde(default)]
            filled_size: Option<Fill>,
            #[serde(default)]
            deal_size: Option<Fill>,
            #[serde(default)]
            size: Option<Fill>,
        }
        let proof = envelope
            .and_then(|e| e.data)
            .and_then(|d| serde_json::from_str::<Proof>(d.get()).ok());
        let replacement = run.replacement.as_mut().unwrap();
        let proof = match proof
            .filter(|p| p.id == replacement.id && p.filled_size.or(p.deal_size).is_some())
        {
            Some(proof) => proof,
            None => {
                self.protective_proof_error(
                    cx,
                    &pending,
                    run,
                    "cancellation proof is invalid or missing the exact target/fills".into(),
                );
                return;
            }
        };
        let filled = proof.filled_size.or(proof.deal_size).unwrap().0;
        if !filled.is_finite()
            || filled < 0.0
            || proof
                .filled_size
                .zip(proof.deal_size)
                .is_some_and(|(a, b)| a.0 != b.0)
        {
            self.protective_proof_error(cx, &pending, run, "invalid final fill quantity".into());
            return;
        }
        if filled
            < replacement
                .filled
                .max(self.account_order_filled(&replacement.id))
        {
            self.protective_proof_error(
                cx,
                &pending,
                run,
                "cancellation proof has stale fills".into(),
            );
            return;
        }
        replacement.read_retries = 0;
        let cancelled = proof.is_active == Some(false)
            && (proof.cancel_exist == Some(true)
                || matches!(proof.status.as_str(), "canceled" | "cancelled"));
        let fully_filled = proof.is_active == Some(false)
            && (proof.size.is_some_and(|n| positive(n.0) && filled >= n.0)
                // a fired whole-position stop may read back without a size
                || (run.first && filled > 0.0));
        if !cancelled && !fully_filled {
            run.still_shown = true;
            self.protective_proof_again(cx, &pending, run);
            return;
        }
        self.account_order_terminal(cx, &replacement.id);
        run.cancelled = true;
        if run.placed.is_some() && !run.kept && run.cancel_refused && filled <= replacement.filled {
            replacement.polls = 0;
            let step = open_stops(
                replacement.clone(),
                &api_symbol(cx.store, &run.original.symbol),
            );
            self.protective_next(cx, &pending, run, At::Others, step, 20);
            return;
        }
        if let Some(id) = run.placed.take() {
            let fired = filled > replacement.filled;
            self.fit_taken_back(&run);
            if fired {
                let error = fired_first(cx.store, &run, &id);
                let _ = cx.fail_plan(&pending.plan, error);
                return;
            }
            self.protective_replaced(cx, &pending, &run, id);
            return;
        }
        if filled > replacement.filled {
            let _ = cx.fail_plan(
                &pending.plan,
                gone(&run, "the target filled during cancellation", false),
            );
            return;
        }
        let step = run
            .placement
            .take()
            .expect("the validated replacement was captured before cancellation");
        self.protective_next(cx, &pending, run, At::Place, step, 20);
    }
}

fn native_unknown(cx: &mut Cx<'_, Pending>, command: CommandId, run: &Run, error: &VenueError) {
    crate::unknown_outcome::NativeSource {
        request_id: run.request_id,
        status: run.response_status,
    }
    .emit(cx, command, error, std::iter::empty());
}
