//! Trading command jobs: each command owns a Preflight root and one streamed
//! serial Plan. A lost write response is never retried.
use super::*;
mod effects;
use effects::{EffectRow, EffectWrite};
use safe_cex_engine::classify::{
    BatchItem, CodeTable, Intent, Key, Native, NativeCode, Row, SatisfiedIntent, Verdict,
    WriteFact, decode_int,
};
use safe_cex_engine::credential_selection::CredentialRole;
use safe_cex_engine::model::*;
use safe_cex_engine::request_context::plan::{SerialCall, SerialPolicy, Slot};
use safe_cex_engine::request_context::{
    HttpOwnerRetirement, Plan, Preflight, PreflightPolicy, PreflightPurpose, ReconciliationData,
};
use safe_cex_engine::setting_holds::SettingKey;
use safe_cex_engine::write_plan::{AppliedEffect, Element, ElementResult, WritePlan};
use safe_cex_engine::{CommandWait, ErrorKind, Outcome, VenueError};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
/// The default BrokerID. Every minted client order ID keeps it as its prefix, whichever
/// BrokerID the payload carries: own-order recognition and ownership tags read the prefix.
const BROKER: &str = "b3cdedc0a20880ba";
const CALLER_ID_MERGED: &str = "BloFin would merge this full-position leg and the other one into one TP/SL order, which keeps only one caller client order ID. Nothing was placed.";
/// Each call's own bound; the streamed Plan has no whole-job deadline.
const RESTORE_CALL_LIMIT: usize = 120;
const CALL_MS: u32 = 20_000;

/// BloFin's documented error codes (docs.blofin.com, "Errors", read
/// 2026-10-26). Cited refusals are pre-execution; anything unlisted proves
/// nothing. "Gone" is satisfied only for a cancel. BloFin returns its 400/401
/// codes in a 200 body; only 403 (firewall) and 429 are documented HTTP statuses.
const UNKNOWN_WRITE: &str =
    "We couldn’t confirm this change. Check your open orders before trying again.";
/// 152405 refuses only the copy that arrived late; a host resend after sleep
/// can follow an earlier delivery that executed, so the write stays Unknown.
const STALE_WRITE_DETAIL: &str =
    "the request reached BloFin more than 60 seconds after it was signed (152405)";

fn unknown_write_text(native: Option<&Native<'_>>) -> String {
    match native {
        Some(native) if native.code == NativeCode::Int(152_405) => {
            safe_cex_engine::error::with_detail(UNKNOWN_WRITE, STALE_WRITE_DETAIL)
        }
        _ => UNKNOWN_WRITE.to_owned(),
    }
}

pub(crate) fn terminal_failure_text(error: &VenueError) -> String {
    if error.outcome == Some(Outcome::Unknown)
        && !error.message.contains("Check your open orders")
        && !(error.message.contains("unknown") && error.message.contains("Check Open Orders"))
    {
        format!(
            "We couldn’t confirm this change: {}. Check your open orders before trying again.",
            error.message.trim_end_matches('.')
        )
    } else {
        error.message.clone()
    }
}

const CODES: CodeTable = CodeTable {
    rows: &[
        Row {
            key: Key::Int(429),
            verdict: Verdict::Unknown(Some(ErrorKind::RateLimited)),
            only: None,
        },
        // "Bad Request" and "Invalid signature" body codes.
        refused(Key::Int(400), ErrorKind::InvalidInput),
        refused(Key::Int(401), ErrorKind::AuthInvalid),
        // Request parameter validation.
        refused(Key::Range(152001, 152015), ErrorKind::InvalidInput),
        refused(Key::Int(152420), ErrorKind::InvalidInput),
        refused(Key::Int(152423), ErrorKind::InvalidInput),
        // Order, price and size rules.
        refused(Key::Int(542), ErrorKind::Rejected),
        refused(Key::Int(102014), ErrorKind::Rejected),
        refused(Key::Int(102015), ErrorKind::Rejected),
        refused(Key::Int(102022), ErrorKind::Rejected),
        refused(Key::Range(102037, 102055), ErrorKind::Rejected),
        refused(Key::Int(102064), ErrorKind::Rejected),
        refused(Key::Int(102065), ErrorKind::Rejected),
        refused(Key::Int(102089), ErrorKind::Rejected),
        refused(Key::Int(102167), ErrorKind::Rejected),
        // Native: Multi-Position mode refuses the whole placement.
        refused(Key::Int(102143), ErrorKind::Unsupported),
        // Balance and margin.
        refused(Key::Int(103003), ErrorKind::Rejected),
        refused(Key::Int(150004), ErrorKind::Rejected),
        // Leverage and margin-mode settings blocked.
        refused(Key::Int(110006), ErrorKind::Rejected),
        refused(Key::Int(110019), ErrorKind::Rejected),
        // Authentication.
        refused(Key::Int(152401), ErrorKind::AuthInvalid),
        refused(Key::Int(152402), ErrorKind::AuthExpired),
        // 152405 (stale timestamp) stays unlisted: see `STALE_WRITE_DETAIL`.
        refused(Key::Int(152406), ErrorKind::AuthPermission),
        refused(Key::Int(152408), ErrorKind::AuthInvalid),
        refused(Key::Int(152409), ErrorKind::AuthInvalid),
        // Seen live inside a 200 on refused placements (deaws2 capture).
        refused(Key::Int(102016), ErrorKind::Rejected),
        // Price band: min/max buy, min/max sell ("Order maximum sell price is
        // 302,471 USDT"), each with order ID 0 (live capture 2026-12-01).
        refused(Key::Range(102122, 102125), ErrorKind::Rejected),
        // 102060: post-only amend would match; the order stayed unchanged (capture 2026-12-01).
        // https://docs.blofin.com/index.html#amend-order
        Row {
            key: Key::Int(102060),
            verdict: Verdict::RefusedCause(safe_cex_engine::ErrorCause::PostOnlyWouldTake),
            only: Some(Intent::Amend),
        },
        // Internal error: proves nothing.
        Row {
            key: Key::Int(103013),
            verdict: Verdict::Unknown(Some(ErrorKind::Internal)),
            only: None,
        },
        // "The order has been canceled" and "Cancel failed: does not exist".
        gone(1000),
        gone(102068),
    ],
    success: &[Key::Int(0)],
    unlisted: Verdict::Unknown(None),
    status: &[
        // "Network Firewall Restrictions" and "Rate Limits".
        (403, Verdict::Refused(ErrorKind::AuthPermission)),
        (429, Verdict::Refused(ErrorKind::RateLimited)),
    ],
};

/// Whether a failed place proves no order exists. A 429 may have placed it.
fn definite_refusal(error: &VenueError) -> bool {
    error.outcome != Some(Outcome::Unknown) && error.kind != Some(ErrorKind::RateLimited)
}

const fn refused(key: Key, kind: ErrorKind) -> Row {
    Row {
        key,
        verdict: Verdict::Refused(kind),
        only: None,
    }
}

const fn gone(code: i64) -> Row {
    Row {
        key: Key::Int(code),
        verdict: Verdict::Satisfied(SatisfiedIntent::Cancel),
        only: Some(Intent::Cancel),
    }
}

#[derive(Default)]
pub(crate) struct Trading {
    acknowledged: HashMap<(u8, String, String), Target>,
    /// Commands behind the active job, each a Preflight parked with no I/O.
    queue: VecDeque<Queued>,
    active: Option<Active>,
    /// A job whose Plan the engine sealed itself: restore its Store rows and
    /// reconcile at the next callback that holds Cx.
    retired: Option<Job>,
    /// Original orders and the attributed native targets restored after a
    /// refused replacement. A later cancel can follow the original identity.
    restored: VecDeque<(Order, Vec<Target>)>,
}
impl Trading {
    pub(crate) fn note_protection_execution(&mut self, source: &account::Source, caller: &str) {
        if let Some(active) = self.active.as_mut() {
            for guard in &mut active.job.kept_protection {
                if guard.source.same_native_order(source)
                    && (caller.is_empty() || guard.caller.as_deref() == Some(caller))
                    && compatible_algo_alias(&guard.source.algo_id, &source.algo_id)
                    && (source.order_id.is_empty() || source.order_id == guard.source.order_id)
                {
                    guard.executed = true;
                }
            }
        }
    }
}
/// How many put-back orders are remembered for a later cancel to follow.
const RESTORED_KEPT: usize = 64;
struct Queued {
    preflight: Preflight,
    command: Command,
    /// The caller's wait, when it set one.
    deadline: Option<f64>,
}
struct Active {
    preflight: Preflight,
    plan: Option<Plan>,
    job: Job,
}
pub struct Request {
    command: CommandId,
    slot: Slot,
    context: Context,
    step: Step,
    write_index: Option<usize>,
    effect_write: Option<EffectWrite>,
    cancel_clients: HashMap<String, Option<String>>,
}
/// Where the active job is driven from: entry custody, the current call's
/// DATA, or a Plan-ready callback holding the next slot.
enum At<'a> {
    Entry,
    Data(&'a Slot, &'a Context),
    Ready(Slot),
}
struct Job {
    command: CommandId,
    intent: Intent,
    steps: VecDeque<Step>,
    writes: Option<WritePlan>,
    pending_write: Option<(usize, usize)>,
    // The engine seals this reply itself; emit telemetry at the next Cx callback.
    unproven_notice_owed: bool,
    ids: Vec<String>,
    /// Store rows issued so far, restored on every terminal.
    creating: Vec<String>,
    canceling: Vec<String>,
    replacement_targets: Vec<Target>,
    commit: Commit,
    /// The hedged leverage legs: a failure refreshes the account, as native's join did.
    join: bool,
    /// An amend cancelling this stop before placing its replacement.
    replacing_stop: Option<(String, String, OrderSide, OrderType)>,
    /// The same for any other order: its id and symbol.
    replacing_order: Option<(String, String)>,
    /// The read-back that must show the kept leg after an accepted amend-tpsl.
    amend_verify: Option<Step>,
    amend_fallback: VecDeque<Step>,
    kept_protection: Vec<KeptProtection>,
    unrestored: HashMap<(String, String), Outcome>,
    active_restore: Option<(String, String)>,
    restored_identities: HashSet<(String, String)>,
    put_back_targets: Vec<Target>,
    alias_targets: Vec<Target>,
    restore_error: Option<Box<VenueError>>,
    /// An amend's replaced original, re-checked when its cancel is finally sent.
    guard: Option<StopGuard>,
    /// The original placed again, unchanged, once its replacement is refused.
    restore: VecDeque<Step>,
    /// The put-back is under way: the replacement was refused.
    restoring: bool,
    /// Re-reads of a cancelled original that did not yet read as cancelled.
    verify_reads: u8,
    /// Re-reads of an accepted native edit that did not yet read as edited.
    amend_reads: u8,
    terminal_amend_source: Option<Box<crate::account::Source>>,
    terminal_amend_rows: Vec<String>,
    report: crate::unknown_telemetry::Report,
}
struct KeptProtection {
    id: String,
    size: f64,
    side: OrderSide,
    caller: Option<String>,
    source: account::Source,
    canceled_geometry: Option<Box<(Order, account::Source)>>,
    executed: bool,
}

/// The amended order (and the entry it is attached to) as planned, and the
/// replacement trigger's reference: the cancel goes only while all still hold.
struct StopGuard {
    order: Order,
    parent: Option<Order>,
    trigger: f64,
    reference: StopTriggerType,
    /// The side a live protective trigger must stay on; None when nothing can
    /// fire at once (an untriggered entry or the leg of an unfilled entry).
    below: Option<bool>,
}
impl StopGuard {
    fn validate(&self, store: &safe_cex_engine::Store, now: f64) -> Result<(), VenueError> {
        use safe_cex_engine::protective_amend::{fresh_reference, refused};
        let unchanged = || format!("Your {} order was not changed", self.order.symbol);
        // This cancel's own optimistic Canceling status is not a change.
        let same = |planned: &Order| {
            store.order(&planned.id).is_some_and(|current| {
                current == planned
                    || (current.status == OrderStatus::Canceling && {
                        let mut current = current.clone();
                        current.status = planned.status;
                        current == *planned
                    })
            })
        };
        if !same(&self.order) || self.parent.as_ref().is_some_and(|parent| !same(parent)) {
            return Err(refused(Some(format!(
                "{}: it changed before cancellation",
                unchanged()
            ))));
        }
        let label = match self.reference {
            StopTriggerType::MarkPrice => "mark",
            StopTriggerType::IndexPrice => "index",
            StopTriggerType::LastPrice => "last",
        };
        let Some(price) = fresh_reference(store, &self.order.symbol, self.reference, now) else {
            return Err(refused(Some(format!(
                "{}: a fresh {label} price is required before cancellation",
                unchanged()
            ))));
        };
        if let Some(below) = self.below
            && ((below && self.trigger >= price) || (!below && self.trigger <= price))
        {
            return Err(refused(Some(format!(
                "{}: the replacement would trigger immediately against the {label} price",
                unchanged()
            ))));
        }
        Ok(())
    }
}
struct Step {
    restore_target: Option<Box<Target>>,
    restore_ready: bool,
    survivor_only: bool,
    write_index: Option<usize>,
    placement: Option<PlannedPlacement>,
    receipts: Vec<OrderIdentityReceipt>,
    /// Creating rows this placement call adds.
    orders: Vec<Order>,
    path: &'static str,
    body: String,
    effect: Effect,
    delay: f64,
}
type PlacementRow = (u8, Placement, Order);

#[derive(Clone)]
struct PlannedPlacement {
    payloads: Vec<Placement>,
    body: String,
}

enum Effect {
    Place {
        family: u8,
        count: usize,
        inst_id: String,
    },
    Cancel(Vec<Target>),
    /// One leg of a two-leg tpsl order dropped by amend-tpsl; the store rows it removes.
    AmendTpsl,
    /// After an amend-tpsl: the tpsl order must still hold the leg that was kept (live, 2026-11-02).
    VerifyTpsl {
        inst_id: String,
        tpsl_id: String,
        kept: OrderType,
        survivor: Box<crate::account::Source>,
        caller: Option<String>,
        size: f64,
    },
    Verify(Target),
    /// A native in-place stop edit (amend-order, amend-tpsl or amend-algo): a
    /// refusal leaves the stop as it was. `symbol` names it ("BTCUSDT stop").
    NativeAmend {
        symbol: String,
    },
    /// The read after an accepted native edit: the order must show exactly it.
    VerifyAmend(Box<AmendCheck>),
    Setting,
}
/// What an accepted native stop edit must leave on its native order.
struct AmendCheck {
    symbol: String,
    /// The edited order's store id, which an in-place edit keeps.
    order_id: String,
    /// The native id field and value naming the order in the read.
    key: (&'static str, String),
    inst_id: String,
    algo_alias: String,
    caller: Option<String>,
    /// Native fields and the values they must now read.
    fields: Vec<(&'static str, f64)>,
    /// Native text fields and the values they must now read, such as a leg's trigger type.
    texts: Vec<(&'static str, String)>,
    /// The stored rows the proven edit moves (TEAL-216).
    rows: Vec<ProvenRow>,
    /// A stop (true) or take-profit trigger now set on every source naming `key`,
    /// with the trigger the sources showed when the edit was planned.
    leg: Option<(bool, f64, f64)>,
    /// `source_writes` when the edit was planned.
    planned: u64,
}
impl AmendCheck {
    fn names_source(&self, source: &crate::account::Source) -> bool {
        if source.inst_id != self.inst_id {
            return false;
        }
        let id = self.key.1.as_str();
        match self.key.0 {
            "tpslId" => {
                source.tpsl_id == id && compatible_algo_alias(&self.algo_alias, &source.algo_id)
            }
            "algoId" => source.algo_id == id && source.tpsl_id.is_empty(),
            _ => source.order_id == id && source.tpsl_id.is_empty() && source.algo_id.is_empty(),
        }
    }
}

fn compatible_algo_alias(expected: &str, reported: &str) -> bool {
    expected.is_empty() || reported.is_empty() || expected == reported
}

fn require_preserved_stop_source(source: Option<&account::Source>) -> Result<(), String> {
    if source
        .and_then(|source| Blofin::reported_trigger(&source.sl_type))
        .is_none()
    {
        return Err(
            "The BloFin stop-loss trigger source needs to load before the order can be replaced"
                .into(),
        );
    }
    Ok(())
}

/// A stored row as a proven native edit leaves it.
struct ProvenRow {
    id: String,
    /// The (price, amount) it showed when the edit was planned.
    observed: (f64, f64),
    price: f64,
    /// A size edit: the proven total in base units and in native size, and the
    /// contract size. What is left counts fills seen when the proof lands.
    size: Option<(f64, f64, f64)>,
}
#[derive(Default)]
enum Commit {
    #[default]
    None,
    Leverage {
        symbol: String,
        leverage: f64,
    },
    Margin(MarginType),
    Mode(bool),
}
#[derive(Clone)]
struct Target {
    id: String,
    inst_id: String,
    family: u8,
    store_ids: Vec<String>,
    caller: Option<String>,
    filled: f64,
    filled_native: f64,
}
#[derive(Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
struct Protection {
    #[serde(skip_serializing_if = "Option::is_none")]
    tp_trigger_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tp_order_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tp_trigger_price_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sl_trigger_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sl_order_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sl_trigger_price_type: Option<String>,
}
impl Protection {
    fn merge_leg(&mut self, order: &Order, source: Option<&account::Source>) {
        let (execution, reference) = source.map_or((-1.0, "last"), |s| {
            if order.kind == OrderType::StopLoss {
                (s.sl_order_price, s.sl_type.as_str())
            } else {
                (s.tp_order_price, s.tp_type.as_str())
            }
        });
        let execution = if execution == 0.0 { -1.0 } else { execution };
        let reference = if reference.is_empty() {
            "last"
        } else {
            reference
        };
        if order.kind == OrderType::StopLoss {
            self.sl_trigger_price = Some(num::format(order.price));
            self.sl_order_price = Some(num::format(execution));
            self.sl_trigger_price_type = Some(reference.into());
        } else {
            self.tp_trigger_price = Some(num::format(order.price));
            self.tp_order_price = Some(num::format(execution));
            self.tp_trigger_price_type = Some(reference.into());
        }
    }
    fn retain_leg(&mut self, kind: OrderType) {
        if kind == OrderType::StopLoss {
            self.tp_trigger_price = None;
            self.tp_order_price = None;
            self.tp_trigger_price_type = None;
        } else {
            self.sl_trigger_price = None;
            self.sl_order_price = None;
            self.sl_trigger_price_type = None;
        }
    }
}
#[derive(Clone, Serialize)]
#[serde(untagged)]
enum Reduce {
    Boolean(bool),
    Text(&'static str),
}
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Placement {
    inst_id: String,
    margin_mode: String,
    position_side: String,
    side: &'static str,
    size: String,
    client_order_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    broker_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    order_type: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reduce_only: Option<Reduce>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trigger_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trigger_price_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    order_price: Option<String>,
    #[serde(flatten)]
    protection: Protection,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    attach_algo_orders: Vec<Protection>,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Cancel<'a> {
    inst_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    order_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tpsl_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    algo_id: Option<&'a str>,
}
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ResultRow<'a> {
    #[serde(borrow, default, deserialize_with = "nullable_text")]
    inst_id: Str<'a>,

    #[serde(borrow, default, deserialize_with = "nullable_text")]
    client_order_id: Str<'a>,
    #[serde(borrow, default, deserialize_with = "nullable_text")]
    order_id: Str<'a>,
    #[serde(borrow, default, deserialize_with = "nullable_text")]
    tpsl_id: Str<'a>,
    #[serde(borrow, default, deserialize_with = "nullable_text")]
    algo_id: Str<'a>,
    #[serde(borrow, default, deserialize_with = "nullable_text")]
    code: Str<'a>,
    #[serde(borrow, default)]
    msg: Option<Str<'a>>,
}
impl ResultRow<'_> {
    fn message(&self) -> &str {
        self.msg.as_deref().unwrap_or_default()
    }
    fn normal_dispatch_failed(&self) -> bool {
        self.msg.as_deref().is_some_and(|message| {
            !matches!(
                message.trim().to_ascii_lowercase().as_str(),
                "success" | "order placed"
            )
        })
    }
}
impl ResultRow<'_> {
    fn has_unproven_error(&self) -> bool {
        self.code.is_empty()
            && !matches!(
                self.message().trim().to_ascii_lowercase().as_str(),
                "" | "success" | "order placed"
            )
    }
    fn failed(&self) -> bool {
        (!self.code.is_empty() && self.code != "0") || self.has_unproven_error()
    }
}
fn failed_row<'r, 'a>(rows: &'r [ResultRow<'a>], intent: Intent) -> Option<&'r ResultRow<'a>> {
    // A known refusal cannot hide another row whose write may have landed.
    rows.iter()
        .find(|row| {
            row.failed()
                && matches!(
                    CODES.verdict(&native(&row.code, row.message()), intent),
                    Verdict::Unknown(_)
                )
        })
        .or_else(|| rows.iter().find(|row| row.failed()))
}

fn failed_detail<'r>(
    code: &'r str,
    message: &'r str,
    rows: &'r [ResultRow<'_>],
    intent: Intent,
) -> Option<(&'r str, &'r str)> {
    let row = failed_row(rows, intent).map(|row| (&*row.code, row.message()));
    // Aggregate failure/partial-success envelopes defer to their physical rows.
    let aggregate = matches!(code, "1" | "2") && row.is_some();
    let envelope = (code != "0" && !aggregate).then_some((code, message));
    envelope
        .into_iter()
        .chain(row)
        .find(|(code, message)| {
            matches!(
                CODES.verdict(&native(code, message), intent),
                Verdict::Unknown(_)
            )
        })
        .or(row)
        .or(envelope)
}
#[derive(Deserialize)]
#[serde(untagged)]
enum ResultRows<'a> {
    Many(#[serde(borrow)] Vec<ResultRow<'a>>),
    One(#[serde(borrow)] ResultRow<'a>),
}
impl<'a> ResultRows<'a> {
    fn as_slice(&self) -> &[ResultRow<'a>] {
        match self {
            Self::Many(rows) => rows,
            Self::One(row) => std::slice::from_ref(row),
        }
    }
    fn rows(self) -> Vec<ResultRow<'a>> {
        match self {
            Self::Many(v) => v,
            Self::One(v) => vec![v],
        }
    }
}
#[derive(Deserialize)]
struct Reply<'a> {
    #[serde(borrow)]
    code: Str<'a>,
    #[serde(borrow, default, deserialize_with = "nullable_text")]
    msg: Str<'a>,
    #[serde(borrow, default)]
    data: Option<ResultRows<'a>>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OrderDetail<'a> {
    #[serde(borrow)]
    inst_id: Str<'a>,
    #[serde(borrow)]
    order_id: Str<'a>,
    #[serde(borrow)]
    state: Str<'a>,
    #[serde(borrow)]
    filled_size: Str<'a>,
}
/// The payload `brokerId`: the account's own BrokerID when it is a valid one, else the default.
fn payload_broker(configured: Option<&str>) -> &str {
    configured
        .filter(|id| (1..=32).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric()))
        .unwrap_or(BROKER)
}
fn minted(cx: &Cx<'_, Pending>) -> Result<String, String> {
    Ok(format!(
        "{BROKER}{}",
        safe_cex_crypto::uuid::uuid_with_entropy(|bytes| cx.fill_entropy(bytes))?
    )
    .chars()
    .take(32)
    .collect())
}
/// A kept copy of `id` and its cancel family (0 order, 1 tpsl, 2 algo), when the copy
/// itself proves the route: never a placement still creating, nor a leg attached inline
/// to its entry, nor one leg of a tpsl whose other leg would end with it unasked.
fn lost_cancel_route<'s>(
    store: &'s safe_cex_engine::Store,
    id: &str,
    ids: &[String],
) -> Option<(&'s Order, u8)> {
    let order = store
        .lost_order(id)
        .filter(|o| o.status != OrderStatus::Creating && !o.id.starts_with("creating:"))
        .filter(|o| o.parent_id.is_none())?;
    let family = match (order.kind, id.split_once("__")) {
        (OrderType::Limit | OrderType::Market, None) => 0,
        (OrderType::Conditional, None) => 2,
        (OrderType::TakeProfit, Some((real, "take_profit")))
        | (OrderType::StopLoss, Some((real, "stop_loss"))) => {
            let other = if order.kind == OrderType::TakeProfit {
                "stop_loss"
            } else {
                "take_profit"
            };
            let sibling = format!("{real}__{other}");
            let held = store.order(&sibling).is_some() || store.lost_order(&sibling).is_some();
            if real.is_empty()
                || (held && !ids.contains(&sibling) && !ids.iter().any(|id| id == real))
            {
                return None;
            }
            1
        }
        _ => return None,
    };
    Some((order, family))
}
/// Every row the native cancel of `real` on `family` ends, whichever route asked: its
/// listed rows, the kept copies requested here that route to it, a cancelled entry's own
/// kept copy with the kept legs proven attached to it inline, and a tpsl's kept legs.
fn cancel_family(order: &Order) -> u8 {
    match order.kind {
        OrderType::Conditional => 2,
        OrderType::StopLoss | OrderType::TakeProfit if order.parent_id.is_none() => 1,
        _ => 0,
    }
}

fn cancel_store_ids(
    store: &safe_cex_engine::Store,
    sources: &HashMap<String, account::Source>,
    ids: &[String],
    family: u8,
    real: &str,
    instrument: &str,
) -> Vec<String> {
    let mut out: Vec<String> = store
        .orders()
        .iter()
        .filter(|order| {
            store
                .market(&order.symbol)
                .is_some_and(|market| market.id == instrument)
        })
        .filter(|order| match family {
            0 => {
                (order.id == real && matches!(order.kind, OrderType::Limit | OrderType::Market))
                    || (order.parent_id.as_deref() == Some(real)
                        && sources
                            .get(&order.id)
                            .is_none_or(|source| source.tpsl_id.is_empty()))
            }
            1 => sources
                .get(&order.id)
                .is_some_and(|source| source.tpsl_id == real),
            _ => order.id == real && order.kind == OrderType::Conditional,
        })
        .map(|o| o.id.clone())
        .collect();
    let routed = |id: &str| {
        lost_cancel_route(store, id, ids).is_some_and(|(order, f)| {
            f == family
                && store
                    .market(&order.symbol)
                    .is_some_and(|market| market.id == instrument)
        })
    };
    let mut kept: Vec<String> = ids
        .iter()
        .filter(|id| id.split("__").next() == Some(real) && routed(id))
        .cloned()
        .collect();
    let legs = ["take_profit", "stop_loss"].map(|suffix| format!("{real}__{suffix}"));
    match family {
        0 => {
            if routed(real) {
                kept.push(real.to_string());
            }
            kept.extend(legs.into_iter().filter(|leg| {
                inline_leg_of(store, leg) == Some(real)
                    && store
                        .lost_order(leg)
                        .and_then(|order| store.market(&order.symbol))
                        .is_some_and(|market| market.id == instrument)
            }));
        }
        1 => kept.extend(legs.into_iter().filter(|leg| {
            tpsl_leg_of(store, leg) == Some(real)
                && store
                    .lost_order(leg)
                    .and_then(|order| store.market(&order.symbol))
                    .is_some_and(|market| market.id == instrument)
        })),
        _ => {}
    }
    for id in kept {
        if !out.contains(&id) {
            out.push(id);
        }
    }
    out
}
/// The tpsl whose kept standalone leg `id` is: its one cancel-tpsl ends every leg.
fn tpsl_leg_of<'i>(store: &safe_cex_engine::Store, id: &'i str) -> Option<&'i str> {
    let order = store
        .lost_order(id)
        .filter(|o| o.parent_id.is_none() && o.status != OrderStatus::Creating)?;
    let suffix = match order.kind {
        OrderType::TakeProfit => "__take_profit",
        OrderType::StopLoss => "__stop_loss",
        _ => return None,
    };
    id.strip_suffix(suffix).filter(|real| !real.is_empty())
}
/// The entry whose kept inline leg `id` is: it has no native target of its own.
fn inline_leg_of<'s>(store: &'s safe_cex_engine::Store, id: &str) -> Option<&'s str> {
    let order = store.lost_order(id)?;
    let parent = order.parent_id.as_deref()?;
    let suffix = match order.kind {
        OrderType::TakeProfit => "take_profit",
        OrderType::StopLoss => "stop_loss",
        _ => return None,
    };
    (id.split_once("__") == Some((parent, suffix))).then_some(parent)
}
/// Why a cancel of `id` with no row, acknowledgement or routable kept copy is refused unsent.
fn unreconciled_cancel(store: &safe_cex_engine::Store, id: &str) -> String {
    if store.loaded().orders {
        format!(
            "Order {id} isn’t among your open orders, so it wasn’t cancelled. Check Open Orders."
        )
    } else {
        format!(
            "Open orders are still loading, so order {id} wasn’t cancelled. Try again in a moment."
        )
    }
}
fn trigger(value: Option<StopTriggerType>) -> &'static str {
    match value {
        Some(StopTriggerType::MarkPrice) => "mark",
        Some(StopTriggerType::IndexPrice) => "index",
        _ => "last",
    }
}
/// A code the table cannot call a refusal (busy, internal, unlisted): the write may be live.
fn outcome_unknown(code: &str, message: &str) -> bool {
    matches!(
        CODES.verdict(&native(code, message), Intent::Place),
        Verdict::Unknown(_)
    )
}
fn native_side(side: OrderSide) -> &'static str {
    if side == OrderSide::Buy {
        "buy"
    } else {
        "sell"
    }
}
fn margin(value: MarginType) -> &'static str {
    if value == MarginType::Isolated {
        "isolated"
    } else {
        "cross"
    }
}
fn positive(value: f64, label: &str) -> Result<(), String> {
    if value.is_finite() && value > 0.0 {
        Ok(())
    } else {
        Err(format!("BloFin {label} must be positive"))
    }
}
impl Job {
    fn has_unknown(&self) -> bool {
        self.writes.as_ref().is_some_and(|writes| {
            writes
                .outcomes()
                .iter()
                .any(|row| matches!(row.result, ElementResult::Unknown { .. }))
        })
    }
    fn settle_applied(&mut self, request: &Request) -> Result<(), VenueError> {
        let write = request.effect_write.as_ref().ok_or_else(|| {
            unknown("BloFin accepted effect has no report description").kind(ErrorKind::Internal)
        })?;
        self.settle_write(
            request.write_index,
            (0..write.targets.len())
                .map(|index| write.applied(index))
                .collect(),
        );
        Ok(())
    }
    fn prepare_writes(&mut self) {
        let mut elements = Vec::new();
        for step in self
            .steps
            .iter_mut()
            .chain(&mut self.amend_fallback)
            .chain(&mut self.restore)
        {
            if step.read() {
                continue;
            }
            step.write_index = Some(elements.len());
            for offset in 0..step.element_count() {
                elements.push(Element {
                    index: elements.len(),
                    client_order_id: step
                        .placement
                        .as_ref()
                        .map(|write| write.payloads[offset].client_order_id.clone()),
                    role: None,
                });
            }
        }
        self.writes = Some(WritePlan::new(elements));
    }

    fn report_unrestored_protection(&self, mut error: VenueError) -> VenueError {
        let mut targets: Vec<_> = self
            .unrestored
            .iter()
            .map(|((instrument, id), outcome)| {
                let state = if *outcome == Outcome::Unknown {
                    "unconfirmed"
                } else {
                    "not sent"
                };
                format!("{instrument} {id} ({state})")
            })
            .collect();
        targets.sort_unstable();
        if targets.is_empty() {
            return error;
        }
        error.message = format!(
            "{}. Protective orders still to restore: {}",
            error.message,
            targets.join(", ")
        );
        error.protection = Some(safe_cex_engine::error::Protection::Unprotected);
        if self
            .unrestored
            .values()
            .any(|outcome| *outcome == Outcome::Unknown)
        {
            error.outcome = Some(Outcome::Unknown);
        }
        self.writes
            .as_ref()
            .map_or(error.clone(), |writes| writes.attach(error))
    }

    fn keep_owed_restores(&mut self, error: VenueError) -> bool {
        let owed = self
            .steps
            .iter()
            .take_while(|step| step.restore_ready)
            .count();
        self.steps.truncate(owed);
        if self.restore_error.is_none()
            || (error.outcome == Some(Outcome::Unknown)
                && self
                    .restore_error
                    .as_ref()
                    .is_some_and(|prior| prior.outcome != Some(Outcome::Unknown)))
        {
            self.restore_error = Some(Box::new(error));
        }
        owed != 0
    }

    fn settle_write(&mut self, index: Option<usize>, results: Vec<ElementResult>) {
        if let (Some(writes), Some(index)) = (&mut self.writes, index) {
            for (offset, result) in results.into_iter().enumerate() {
                let recorded = writes.record(index + offset, result);
                debug_assert!(recorded.is_ok(), "BloFin reporting index missing");
            }
        }
        self.pending_write = None;
    }

    fn settle_pending_failure(&mut self, error: &VenueError) {
        if let Some((index, count)) = self.pending_write.take() {
            let result = if definite_refusal(error) {
                ElementResult::NotSent {
                    error: Some(Box::new(error.clone())),
                }
            } else {
                ElementResult::Unknown {
                    error: Box::new(unknown_guidance(error.clone().outcome(Outcome::Unknown))),
                }
            };
            self.settle_write(Some(index), vec![result; count]);
        }
    }

    fn failure(&mut self, cx: &mut Cx<'_, Pending>, error: VenueError) -> VenueError {
        self.settle_pending_failure(&error);
        let mut error = self
            .writes
            .as_ref()
            .map_or(error.clone(), |writes| writes.attach(error));
        error = self.report_unrestored_protection(error);
        let uncertain = error.outcome == Some(Outcome::Unknown)
            || error.elements.as_ref().is_some_and(|rows| {
                rows.iter()
                    .any(|row| matches!(row.result, ElementResult::Unknown { .. }))
            });
        if uncertain {
            error = unknown_guidance(error.outcome(Outcome::Unknown));
            error.presents = true;
            unknown_event(cx, self.command, &error.message);
            self.report.emit(cx, self.command, &error, &self.ids);
        }
        error
    }

    fn new(command: CommandId, intent: Intent) -> Self {
        Self {
            command,
            intent,
            steps: VecDeque::new(),
            writes: None,
            pending_write: None,
            unproven_notice_owed: false,
            ids: vec![],
            creating: vec![],
            canceling: vec![],
            replacement_targets: vec![],
            commit: Commit::None,
            join: false,
            replacing_stop: None,
            replacing_order: None,
            amend_verify: None,
            amend_fallback: VecDeque::new(),
            kept_protection: Vec::new(),
            unrestored: HashMap::new(),
            active_restore: None,
            restored_identities: HashSet::new(),
            put_back_targets: Vec::new(),
            alias_targets: Vec::new(),
            restore_error: None,
            guard: None,
            restore: VecDeque::new(),
            restoring: false,
            verify_reads: 0,
            amend_reads: 0,
            terminal_amend_source: None,
            terminal_amend_rows: Vec::new(),
            report: Default::default(),
        }
    }
}
impl Step {
    fn element_count(&self) -> usize {
        if let Some(write) = &self.placement {
            write.payloads.len()
        } else if let Effect::Cancel(targets) = &self.effect {
            targets.len()
        } else {
            1
        }
    }
    fn read(&self) -> bool {
        matches!(
            self.effect,
            Effect::Verify(_) | Effect::VerifyTpsl { .. } | Effect::VerifyAmend(_)
        )
    }
    fn is_place(&self) -> bool {
        matches!(self.effect, Effect::Place { .. })
    }
    fn intent(&self) -> Intent {
        match self.effect {
            Effect::Place { .. } => Intent::Place,
            Effect::Cancel(_) => Intent::Cancel,
            Effect::AmendTpsl | Effect::NativeAmend { .. } => Intent::Amend,
            Effect::Verify(_) | Effect::VerifyTpsl { .. } | Effect::VerifyAmend(_) => Intent::Read,
            Effect::Setting => Intent::Setting,
        }
    }
}
impl Blofin {
    fn plan_effect(step: &Step) -> EffectWrite {
        let body = if matches!(step.effect, Effect::Cancel(_)) {
            None
        } else {
            let parsed = serde_json::from_str::<EffectRow>(&step.body);
            debug_assert!(
                parsed.is_ok(),
                "BloFin effect body must match its serializer"
            );
            parsed.ok()
        };
        let (effect, targets) = match &step.effect {
            Effect::Cancel(targets) => (
                AppliedEffect::Cancel,
                targets
                    .iter()
                    .map(|target| Some(target.id.clone()))
                    .collect(),
            ),
            Effect::AmendTpsl | Effect::NativeAmend { .. } => (
                AppliedEffect::Amend,
                vec![body.as_ref().and_then(EffectRow::target).map(str::to_owned)],
            ),
            Effect::Setting => (AppliedEffect::Settings, vec![None]),
            _ => unreachable!("read and placement have no applied-effect report"),
        };
        EffectWrite {
            effect,
            targets,
            position_key: body.and_then(|row| row.inst_id),
        }
    }

    pub(crate) fn capture_trade_write_plan(
        &self,
        request: &Request,
        evidence: &mut safe_cex_engine::request_context::UnprovenEvidence,
    ) {
        if let Some(active) = self.trading.active.as_ref()
            && active.job.command == request.command
            && let Some(writes) = active.job.writes.as_ref()
        {
            evidence.write_plan(writes);
        }
    }

    pub(crate) fn observe_unproven_trade(&mut self, request: &Request) {
        if let Some(active) = self.trading.active.as_mut()
            && active.job.command == request.command
        {
            active.job.unproven_notice_owed = true;
        }
    }

    fn placement(
        &self,
        cx: &Cx<'_, Pending>,
        opts: &PlaceOrderOpts,
        source: Option<&account::Source>,
    ) -> Result<Vec<PlacementRow>, String> {
        // Zero means unset for these fields, as in the TS exchange and the Bybit port.
        let opts = &PlaceOrderOpts {
            price: opts.price.filter(|p| *p != 0.0),
            stop_loss: opts.stop_loss.filter(|p| *p != 0.0),
            take_profit: opts.take_profit.filter(|p| *p != 0.0),
            ..opts.clone()
        };
        let m = cx
            .store
            .market(&opts.symbol)
            .ok_or_else(|| format!("Unknown market {}", opts.symbol))?;
        if !self.account.mode_loaded {
            return Err("BloFin position mode is not loaded".into());
        }
        let margin_mode = cx
            .store
            .setting(&opts.symbol)
            .and_then(|s| s.margin_type)
            .or(self.account.margin)
            .ok_or("BloFin margin mode is not loaded")?;
        let protective = matches!(opts.kind, OrderType::StopLoss | OrderType::TakeProfit);
        if opts.time_in_force.is_some_and(|t| {
            t != TimeInForce::GoodTillCancel
                && (t != TimeInForce::PostOnly || opts.kind != OrderType::Limit)
        }) {
            return Err("Unsupported BloFin time in force".into());
        }
        let conditional = opts.kind == OrderType::Conditional;
        if opts.kind == OrderType::TrailingStopLoss {
            return Err("BloFin trailing stops are unsupported".into());
        }
        // A reduce-only trigger is the same order-algo row with `reduceOnly`;
        // close-only has no trigger shape.
        if conditional
            && (opts.close.unwrap_or(false)
                || opts
                    .time_in_force
                    .is_some_and(|v| v != TimeInForce::GoodTillCancel))
        {
            return Err("Invalid BloFin trigger shape".into());
        }
        if !opts.amount.is_finite() || opts.amount < 0.0 || (!protective && opts.amount == 0.0) {
            return Err("BloFin amount must be positive".into());
        }
        let amount = num::adjust(opts.amount, m.precision.amount);
        if !protective || opts.amount > 0.0 {
            positive(amount, "amount")?;
        }
        let mut price = opts.price.map(|p| num::adjust(p, m.precision.price));
        if opts.kind == OrderType::Limit {
            positive(price.unwrap_or(0.0), "price")?;
        }
        if protective {
            positive(
                price
                    .or(if opts.kind == OrderType::StopLoss {
                        opts.stop_loss
                    } else {
                        opts.take_profit
                    })
                    .unwrap_or(0.0),
                "trigger price",
            )?;
        }
        if let Some(value) = opts.price {
            positive(value, "price")?;
        }
        for p in [opts.take_profit, opts.stop_loss, opts.trigger_price]
            .into_iter()
            .flatten()
        {
            positive(p, "trigger price")?;
        }
        if conditional {
            positive(
                num::adjust(opts.trigger_price.unwrap_or(0.0), m.precision.price),
                "trigger price",
            )?;
        }
        // TEAL-550: a standalone SL/TP is one TP/SL order carrying `clientOrderId`, never split.
        let caller_shape = if protective {
            opts.trigger_price.is_none() || opts.redundant_protective_trigger()
        } else {
            matches!(opts.kind, OrderType::Limit | OrderType::Market)
                && opts.trigger_price.is_none()
        };
        if let Some(id) = &opts.client_order_id
            && (id.is_empty()
                || id.len() > 32
                || !id.bytes().all(|c| c.is_ascii_alphanumeric())
                || !caller_shape
                || opts.stop_loss.is_some()
                || opts.take_profit.is_some()
                || opts.amount > m.limits.amount.max)
        {
            return Err("BloFin cannot honor caller clientOrderId on this order".into());
        }
        let reduce = protective || opts.reduce_only.unwrap_or(false);
        let side = if !cx.store.hedged() {
            "net"
        } else if (opts.side == OrderSide::Buy) ^ reduce {
            "long"
        } else {
            "short"
        };
        let tick = |p: f64| num::adjust(p, m.precision.price);
        let tp = if opts.kind == OrderType::TakeProfit {
            price.or(opts.take_profit.map(tick))
        } else {
            opts.take_profit.map(tick)
        };
        let sl = if opts.kind == OrderType::StopLoss {
            price.or(opts.stop_loss.map(tick))
        } else {
            opts.stop_loss.map(tick)
        };
        for p in [tp, sl].into_iter().flatten() {
            positive(p, "trigger price")?;
        }
        let protection = Protection {
            tp_trigger_price: tp.map(num::format),
            tp_order_price: tp.map(|_| "-1".into()),
            tp_trigger_price_type: tp.and_then(|_| {
                opts.tp_trigger_type
                    .or_else(|| (conditional || protective).then_some(StopTriggerType::LastPrice))
                    .map(|kind| trigger(Some(kind)).into())
            }),
            sl_trigger_price: sl.map(num::format),
            sl_order_price: sl.map(|_| "-1".into()),
            sl_trigger_price_type: sl.and_then(|_| {
                opts.sl_trigger_type
                    .or_else(|| (conditional || protective).then_some(StopTriggerType::MarkPrice))
                    .map(|kind| trigger(Some(kind)).into())
            }),
        };
        let mut payload = Placement {
            broker_id: self
                .options
                .broker_attribution
                .then(|| payload_broker(self.options.broker_id.as_deref()).to_owned()),
            inst_id: m.id.clone(),
            margin_mode: margin(margin_mode).into(),
            position_side: side.into(),
            side: native_side(opts.side),
            size: num::format(if protective && amount == 0.0 {
                -1.0
            } else {
                amount
            }),
            client_order_id: opts
                .client_order_id
                .clone()
                .map(Ok)
                .unwrap_or_else(|| minted(cx))?,
            order_type: if protective {
                None
            } else if conditional {
                Some("trigger")
            } else if opts.kind == OrderType::Market {
                Some("market")
            } else if opts.time_in_force == Some(TimeInForce::PostOnly) {
                Some("post_only")
            } else {
                Some("limit")
            },
            price: if opts.kind == OrderType::Limit {
                price.take().map(num::format)
            } else {
                None
            },
            // order-algo and order-tpsl document `reduceOnly` as a string.
            reduce_only: if protective || (conditional && reduce) {
                Some(Reduce::Text("true"))
            } else if reduce {
                Some(Reduce::Boolean(true))
            } else {
                None
            },
            trigger_price: if conditional {
                opts.trigger_price
                    .map(|p| num::format(num::adjust(p, m.precision.price)))
            } else {
                None
            },
            trigger_price_type: conditional.then(|| "last".into()),
            order_price: conditional.then(|| {
                num::format(
                    opts.price
                        .map(|p| num::adjust(p, m.precision.price))
                        .unwrap_or(-1.0),
                )
            }),
            protection: if conditional {
                Protection::default()
            } else {
                protection.clone()
            },
            attach_algo_orders: if !protective && (tp.is_some() || sl.is_some()) {
                vec![protection]
            } else {
                vec![]
            },
        };
        if let Some(source) = source {
            if source.inst_id != m.id
                || !matches!(source.margin_mode.as_str(), "cross" | "isolated")
                || !matches!(source.position_side.as_str(), "net" | "long" | "short")
            {
                if conditional {
                    return Err(
                        "BloFin’s original order details aren’t complete enough to replace it"
                            .into(),
                    );
                }
            } else {
                payload.margin_mode = source.margin_mode.clone();
                payload.position_side = source.position_side.clone();
            }
            if !conditional {
                if payload.protection.tp_trigger_price.is_some() {
                    payload.protection.tp_order_price =
                        Some(num::format(if source.tp_order_price == 0.0 {
                            -1.0
                        } else {
                            source.tp_order_price
                        }));
                }
                if payload.protection.sl_trigger_price.is_some() {
                    payload.protection.sl_order_price =
                        Some(num::format(if source.sl_order_price == 0.0 {
                            -1.0
                        } else {
                            source.sl_order_price
                        }));
                }
                // The original row's references, sent explicitly; BloFin's default is last.
                let reference = |kind: &str| match kind {
                    "" => Some("last".to_owned()),
                    "last" | "mark" | "index" => Some(kind.to_owned()),
                    _ => None,
                };
                if payload.protection.tp_trigger_price.is_some()
                    && let Some(kind) = reference(&source.tp_type)
                {
                    payload.protection.tp_trigger_price_type = Some(kind);
                }
                if payload.protection.sl_trigger_price.is_some()
                    && let Some(kind) = reference(&source.sl_type)
                {
                    payload.protection.sl_trigger_price_type = Some(kind);
                }
            }
            if !conditional && !protective && (!payload.attach_algo_orders.is_empty()) {
                payload.attach_algo_orders = vec![payload.protection.clone()];
            }
            if conditional {
                if !matches!(
                    source.trigger_price_type.as_str(),
                    "last" | "mark" | "index"
                ) || !(source.order_price == -1.0 || source.order_price > 0.0)
                {
                    return Err(
                        "BloFin’s original trigger details aren’t complete enough to replace it"
                            .into(),
                    );
                }
                payload.trigger_price_type = Some(source.trigger_price_type.clone());
                payload.order_price = Some(num::format(source.order_price));
                if source.tp > 0.0 || source.sl > 0.0 {
                    payload.attach_algo_orders = vec![Protection {
                        tp_trigger_price: (source.tp > 0.0).then(|| num::format(source.tp)),
                        sl_trigger_price: (source.sl > 0.0).then(|| num::format(source.sl)),
                        tp_order_price: (source.tp > 0.0).then(|| {
                            num::format(if source.tp_order_price == 0.0 {
                                -1.0
                            } else {
                                source.tp_order_price
                            })
                        }),
                        sl_order_price: (source.sl > 0.0).then(|| {
                            num::format(if source.sl_order_price == 0.0 {
                                -1.0
                            } else {
                                source.sl_order_price
                            })
                        }),
                        tp_trigger_price_type: (source.tp > 0.0).then(|| {
                            if source.tp_type.is_empty() {
                                "last".into()
                            } else if matches!(source.tp_type.as_str(), "last" | "mark" | "index") {
                                source.tp_type.clone()
                            } else {
                                "last".into()
                            }
                        }),
                        sl_trigger_price_type: (source.sl > 0.0).then(|| {
                            if source.sl_type.is_empty() {
                                "last".into()
                            } else if matches!(source.sl_type.as_str(), "last" | "mark" | "index") {
                                source.sl_type.clone()
                            } else {
                                "last".into()
                            }
                        }),
                    }];
                }
            }
        }
        let family = if conditional {
            2
        } else if protective {
            1
        } else {
            0
        };
        let quantities = if family == 0 && amount > m.limits.amount.max {
            positive(m.limits.amount.max, "maximum size")?;
            let lots = (amount / m.limits.amount.max).ceil();
            if lots > 1000.0 {
                return Err("BloFin order requires too many splits".into());
            }
            // TS:2199-2220 rounds equal lots, then appends its native remainder.
            let rest = num::adjust(amount % m.limits.amount.max, m.precision.amount);
            let each = num::adjust((amount - rest) / lots, m.precision.amount);
            let mut quantities = vec![each; lots as usize];
            if rest != 0.0 {
                quantities.push(rest);
            }
            quantities
        } else {
            vec![amount]
        };
        let mut result = Vec::new();
        for quantity in quantities {
            let mut p = payload.clone();
            if !result.is_empty() {
                p.client_order_id = minted(cx)?;
            }
            p.size = num::format(if protective && quantity == 0.0 {
                -1.0
            } else {
                num::adjust(quantity, m.precision.amount)
            });
            let base_amount = quantity * m.contract_size.unwrap_or(1.0);
            result.push((
                family,
                p.clone(),
                Order {
                    id: format!("creating:{}", p.client_order_id),
                    parent_id: None,
                    status: OrderStatus::Creating,
                    symbol: opts.symbol.clone(),
                    kind: opts.kind,
                    side: opts.side,
                    price: if conditional {
                        opts.trigger_price.unwrap_or(0.0)
                    } else {
                        opts.price.unwrap_or(0.0)
                    },
                    amount: base_amount,
                    filled: 0.0,
                    remaining: base_amount,
                    reduce_only: reduce,
                    close: None,
                    client_order_id: Some(p.client_order_id),
                    time_in_force: opts.time_in_force,
                    last_update: cx.now,
                    trigger_type: opts.trigger_type,
                    take_profit: tp,
                    stop_loss: sl,
                    extra: None,
                },
            ));
        }
        Ok(result)
    }
    fn placement_write(family: u8, payloads: &[Placement]) -> Result<PlannedPlacement, String> {
        let first = payloads.first().ok_or("Empty BloFin placement write")?;
        let body = if family == 0 {
            serde_json::to_string(payloads)
        } else {
            serde_json::to_string(first)
        }
        .map_err(|error| error.to_string())?;
        Ok(PlannedPlacement {
            payloads: payloads.to_vec(),
            body,
        })
    }
    fn add_placements(&self, job: &mut Job, rows: Vec<PlacementRow>) -> Result<(), String> {
        if !rows.is_empty() {
            job.replacement_targets = job
                .steps
                .iter()
                .filter_map(|step| {
                    if let Effect::Cancel(targets) = &step.effect {
                        Some(targets.clone())
                    } else {
                        None
                    }
                })
                .flatten()
                .collect();
            for target in job.replacement_targets.iter().filter(|t| t.family == 0) {
                job.steps.push_back(Step {
                    restore_target: None,
                    restore_ready: false,
                    survivor_only: false,
                    write_index: None,
                    placement: None,
                    receipts: Vec::new(),
                    orders: Vec::new(),
                    path: "/api/v1/trade/order-detail",
                    body: String::new(),
                    effect: Effect::Verify(target.clone()),
                    delay: 0.0,
                });
            }
        }
        let mut normal = Vec::new();
        let mut normal_receipts = Vec::new();
        let mut normal_orders = Vec::new();
        let mut special = Vec::new();
        for (family, p, order) in rows {
            let receipt = OrderIdentityReceipt {
                symbol: order.symbol.clone(),
                kind: OrderIdentityKind::ClientOrderId,
                identity: p.client_order_id.clone(),
            };
            if family == 0 {
                normal.push(p);
                normal_receipts.push(receipt);
                normal_orders.push(order);
            } else {
                special.push((family, p, receipt, order));
            }
        }
        // Keep caller order while respecting BloFin's homogeneous-batch rule.
        let mut start = 0;
        while start < normal.len() {
            let first = &normal[start];
            let count = normal[start..]
                .iter()
                .take(20)
                .take_while(|p| p.inst_id == first.inst_id && p.margin_mode == first.margin_mode)
                .count();
            let batch = &normal[start..start + count];
            let placement = Self::placement_write(0, batch)?;
            let receipts = normal_receipts[start..start + count].to_vec();
            let orders = normal_orders[start..start + count].to_vec();
            start += count;
            job.steps.push_back(Step {
                restore_target: None,
                restore_ready: false,
                survivor_only: false,
                write_index: None,
                placement: Some(placement.clone()),
                receipts,
                orders,
                path: "/api/v1/trade/batch-orders",
                body: placement.body.clone(),
                effect: Effect::Place {
                    family: 0,
                    count: batch.len(),
                    inst_id: first.inst_id.clone(),
                },
                delay: 350.0,
            });
        }
        for (family, payload, receipt, order) in special {
            let placement = Self::placement_write(family, std::slice::from_ref(&payload))?;
            job.steps.push_back(Step {
                restore_target: None,
                restore_ready: false,
                survivor_only: false,
                write_index: None,
                placement: Some(placement.clone()),
                receipts: vec![receipt],
                orders: vec![order],
                path: if family == 1 {
                    "/api/v1/trade/order-tpsl"
                } else {
                    "/api/v1/trade/order-algo"
                },
                body: placement.body.clone(),
                effect: Effect::Place {
                    family,
                    count: 1,
                    inst_id: payload.inst_id.clone(),
                },
                delay: 350.0,
            });
        }
        Ok(())
    }
    fn listed_cancel_scopes<'a>(
        &'a self,
        store: &'a safe_cex_engine::Store,
        id: &'a str,
    ) -> impl Iterator<Item = (u8, &'a str, &'a Order)> {
        let legs = ["stop_loss", "take_profit"].map(|suffix| format!("{id}__{suffix}"));
        let live = |order: &&Order| {
            !matches!(
                order.status,
                OrderStatus::Closed | OrderStatus::Canceled | OrderStatus::Creating
            )
        };
        let candidate = move |id: &str| {
            store
                .order(id)
                .filter(live)
                .or_else(|| store.lost_order(id).filter(live))
        };
        let direct = candidate(id).and_then(|order| match order.kind {
            OrderType::Limit | OrderType::Market => Some((0, order)),
            OrderType::Conditional => Some((2, order)),
            _ => None,
        });
        direct
            .into_iter()
            .chain(legs.into_iter().filter_map(move |leg| {
                let order = candidate(&leg)?;
                let native = self.account.sources.get(&leg).map_or(
                    order.parent_id.is_none() && store.lost_order(&leg).is_some(),
                    |source| source.tpsl_id == id,
                );
                native.then_some((1, order))
            }))
            .filter_map(|(family, order)| {
                (!matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled))
                    .then(|| {
                        store
                            .market(&order.symbol)
                            .map(|market| (family, market.id.as_str(), order))
                    })
                    .flatten()
            })
    }

    fn cancel_targets(&self, cx: &Cx<'_, Pending>, ids: &[String]) -> Result<Vec<Target>, String> {
        self.cancel_targets_for_market(cx, ids, None, None)
    }

    fn cancel_targets_for_market(
        &self,
        cx: &Cx<'_, Pending>,
        ids: &[String],
        instrument: Option<&str>,
        family_scope: Option<u8>,
    ) -> Result<Vec<Target>, String> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for id in ids {
            let mut acknowledged = self.trading.acknowledged.values().filter(|target| {
                target.id == *id
                    && instrument.is_none_or(|inst| target.inst_id == inst)
                    && family_scope.is_none_or(|family| target.family == family)
            });
            let route = acknowledged.next();
            if acknowledged.next().is_some() {
                return Err("BloFin cancellation ID is ambiguous across native orders".into());
            }
            let mut listed_order = None;
            if !id.contains("__") {
                let mut scope = route.map(|target| (target.family, target.inst_id.as_str()));
                for (family, market, order) in self.listed_cancel_scopes(cx.store, id) {
                    if instrument.is_some_and(|inst| inst != market)
                        || family_scope.is_some_and(|scope| scope != family)
                    {
                        continue;
                    }
                    if scope.is_some_and(|known| known != (family, market)) {
                        return Err(
                            "BloFin cancellation ID is ambiguous across native orders".into()
                        );
                    }
                    scope = Some((family, market));
                    if listed_order.is_none_or(|selected: &Order| {
                        !cx.store
                            .order(&selected.id)
                            .is_some_and(|live| std::ptr::eq(live, selected))
                    }) {
                        listed_order = Some(order);
                    }
                }
            }
            let id = listed_order.map_or(id, |order| &order.id);
            let Some(order) = cx.store.order(id).filter(|order| {
                !matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled)
                    && family_scope.is_none_or(|family| family == cancel_family(order))
                    && instrument.is_none_or(|inst| {
                        cx.store.market(&order.symbol).is_some_and(|m| m.id == inst)
                    })
            }) else {
                if let Some(target) = route {
                    if seen.insert((target.family, target.inst_id.clone(), target.id.clone())) {
                        // An acknowledged id ends the same rows and copies as a listed one.
                        let store_ids = cancel_store_ids(
                            cx.store,
                            &self.account.sources,
                            ids,
                            target.family,
                            &target.id,
                            &target.inst_id,
                        );
                        out.push(Target {
                            store_ids,
                            ..target.clone()
                        });
                    }
                    continue;
                }
                if listed_order.is_none()
                    && cx.store.order(id).is_some_and(|order| {
                        matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled)
                    })
                {
                    continue;
                }
                // A row a snapshot dropped may still rest: its kept copy names its symbol
                // and native route (AGT-394, TEAL-289).
                let Some((order, family)) = lost_cancel_route(cx.store, id, ids) else {
                    // A kept inline leg rides the cancel of its entry requested with it.
                    let entry = inline_leg_of(cx.store, id).filter(|entry| {
                        ids.iter().any(|other| other == entry)
                            && (cx.store.order(entry).is_some_and(|o| {
                                matches!(o.kind, OrderType::Limit | OrderType::Market)
                                    && !matches!(
                                        o.status,
                                        OrderStatus::Closed | OrderStatus::Canceled
                                    )
                            }) || lost_cancel_route(cx.store, entry, ids)
                                .is_some_and(|(_, f)| f == 0))
                    });
                    if entry.is_some() {
                        continue;
                    }
                    return Err(unreconciled_cancel(cx.store, id));
                };
                // A UI cancel pin is not native evidence: a protective or conditional
                // route needs its loaded source (TEAL-303).
                if family != 0
                    && !cx.store.lost_orders().any(|kept| kept.id == *id)
                    && !self.account.sources.contains_key(id)
                {
                    return Err(
                        "The BloFin protective order’s details need to load before it can be cancelled"
                            .into(),
                    );
                }
                let m = cx
                    .store
                    .market(&order.symbol)
                    .ok_or("Unknown cancel market")?;
                if instrument.is_some_and(|inst| inst != m.id)
                    || family_scope.is_some_and(|expected| expected != family)
                {
                    return Err(
                        "BloFin retained cancel target belongs to a different native scope".into(),
                    );
                }
                let real = id.split("__").next().unwrap_or(id);
                if seen.insert((family, m.id.clone(), real.to_string())) {
                    // Rows and copies sharing the native id end with its answer, never reopened.
                    let store_ids =
                        cancel_store_ids(cx.store, &self.account.sources, ids, family, real, &m.id);
                    out.push(Target {
                        id: real.to_string(),
                        inst_id: m.id.clone(),
                        family,
                        store_ids,
                        caller: order.client_order_id.clone(),
                        filled: order.filled,
                        filled_native: order
                            .extra
                            .as_ref()
                            .and_then(|e| e.filled_in_placement_units)
                            .unwrap_or(order.filled / m.contract_size.unwrap_or(1.0)),
                    });
                }
                continue;
            };
            if matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled) {
                continue;
            }
            let m = cx
                .store
                .market(&order.symbol)
                .ok_or("Unknown cancel market")?;
            let family = if order.kind == OrderType::Conditional {
                2
            } else if matches!(order.kind, OrderType::StopLoss | OrderType::TakeProfit) {
                1
            } else {
                0
            };
            let source = self.account.sources.get(id);
            let real = match source {
                Some(source) if family == 1 && !source.tpsl_id.is_empty() => {
                    source.tpsl_id.as_str()
                }
                Some(source) if family == 1 && !source.order_id.is_empty() => {
                    source.order_id.as_str()
                }
                _ => id.split("__").next().unwrap_or(id),
            };
            if family == 2 && source.is_none_or(|s| s.algo_id != *id || s.inst_id != m.id) {
                return Err("The BloFin conditional order’s details need to load before it can be cancelled".into());
            }
            // Inline attached legs share the normal parent's native cancel target.
            let family = if family == 1
                && source.is_some_and(|s| s.tpsl_id.is_empty() && !s.order_id.is_empty())
            {
                0
            } else {
                family
            };
            if seen.insert((family, m.id.clone(), real.to_string())) {
                let store_ids =
                    cancel_store_ids(cx.store, &self.account.sources, ids, family, real, &m.id);
                let native_order = if family == 0 {
                    cx.store.order(real).unwrap_or(order)
                } else {
                    order
                };
                let filled_native = native_order
                    .extra
                    .as_ref()
                    .and_then(|e| e.filled_in_placement_units)
                    .unwrap_or(native_order.filled / m.contract_size.unwrap_or(1.0));
                out.push(Target {
                    id: real.to_string(),
                    inst_id: m.id.clone(),
                    family,
                    store_ids,
                    caller: native_order.client_order_id.clone(),
                    filled: native_order.filled,
                    filled_native,
                });
            }
        }
        Ok(out)
    }
    /// A stop, take-profit or trigger edit BloFin cannot make in place: its
    /// cancel is re-checked at the final send, and the original (with its
    /// attached legs, or the entry carrying it) is placed again if the
    /// replacement is refused outright.
    fn guard_replacement(
        &self,
        cx: &Cx<'_, Pending>,
        job: &mut Job,
        order: &Order,
        price: Option<f64>,
    ) -> Result<(), String> {
        let leg = matches!(order.kind, OrderType::StopLoss | OrderType::TakeProfit);
        if !leg && order.kind != OrderType::Conditional {
            return Ok(());
        }
        let source = self.account.sources.get(&order.id);
        let parent = source
            .filter(|s| leg && s.tpsl_id.is_empty() && !s.order_id.is_empty())
            .and_then(|s| cx.store.order(&s.order_id))
            .cloned();
        let original = parent.as_ref().unwrap_or(order);
        let m = cx
            .store
            .market(&order.symbol)
            .ok_or("Unknown replacement market")?;
        let trigger = num::adjust(price.unwrap_or(order.price), m.precision.price);
        let kind = match (order.kind, source) {
            (OrderType::StopLoss, Some(s)) => s.sl_type.as_str(),
            (OrderType::TakeProfit, Some(s)) => s.tp_type.as_str(),
            (_, Some(s)) => s.trigger_price_type.as_str(),
            (_, None) => "",
        };
        let reference = match kind {
            "mark" => StopTriggerType::MarkPrice,
            "index" => StopTriggerType::IndexPrice,
            _ => StopTriggerType::LastPrice,
        };
        // A leg acts only once its entry has filled; a standalone stop acts at once.
        let live = leg && parent.as_ref().is_none_or(|p| p.filled > 0.0);
        let below =
            live.then(|| (order.kind == OrderType::StopLoss) == (order.side == OrderSide::Sell));
        let guard = StopGuard {
            order: order.clone(),
            parent: parent.clone(),
            trigger,
            reference,
            below,
        };
        guard
            .validate(cx.store, cx.now)
            .map_err(|error| error.message)?;
        let mut restore = Job::new(job.command, Intent::Place);
        self.add_placements(&mut restore, self.replacement(cx, original, None, None)?)?;
        job.guard = Some(guard);
        job.restore = restore.steps;
        Ok(())
    }
    pub(crate) fn report_expired_restores(
        &mut self,
        cx: &Cx<'_, Pending>,
        owner: safe_cex_engine::request_context::Owner,
        mut error: VenueError,
    ) -> VenueError {
        if let safe_cex_engine::request_context::Owner::Command { id, .. } = owner
            && let Some(active) = self.trading.active.as_mut()
            && active.job.command == id
        {
            if let Some(target) = active.job.active_restore.take() {
                let released = active
                    .job
                    .report
                    .issued
                    .is_some_and(|request| cx.independent_write_was_released(owner, request));
                let outcome = if released {
                    Outcome::Unknown
                } else {
                    Outcome::NotSent
                };
                error.outcome = Some(outcome);
                active.job.unrestored.insert(target, outcome);
                active.job.settle_pending_failure(&error);
            }
            return active.job.report_unrestored_protection(error);
        }
        error
    }

    /// The final-claim re-check of an amend's destructive cancel.
    pub(crate) fn stop_release_veto(
        &self,
        store: &safe_cex_engine::Store,
        pending: &Pending,
        release: &safe_cex_engine::request_context::HttpRelease,
    ) -> Result<(), VenueError> {
        let Pending::Trade(request) = pending else {
            return Ok(());
        };
        if let Some(target) = request.step.restore_target.as_deref() {
            let survivor_changed = self.trading.active.as_ref().is_some_and(|active| {
                active.job.kept_protection.iter().any(|guard| {
                    guard.source.inst_id == target.inst_id
                        && guard.source.tpsl_id == target.id
                        && (guard.executed
                            || store.order(&guard.id).is_some_and(|order| {
                                store
                                    .market(&order.symbol)
                                    .is_some_and(|market| market.id == target.inst_id)
                                    && order.client_order_id != guard.caller
                            }))
                })
            });
            if !request.step.restore_ready
                || survivor_changed
                || self.replacement_progress(store, target)
            {
                return Err(VenueError::new(
                    "BloFin replacement aborted after execution progress",
                ));
            }
            return Ok(());
        }
        let Effect::Cancel(targets) = &request.step.effect else {
            return Ok(());
        };
        let Some(active) = self
            .trading
            .active
            .as_ref()
            .filter(|active| active.job.command == request.command && !active.job.restoring)
        else {
            return Ok(());
        };
        for expected in &active.job.alias_targets {
            if !targets.iter().any(|target| {
                target.family == expected.family
                    && target.id == expected.id
                    && target.inst_id == expected.inst_id
            }) {
                continue;
            }
            let listed =
                self.listed_cancel_scopes(store, &expected.id)
                    .filter(|(family, instrument, _)| {
                        *family == expected.family && *instrument == expected.inst_id
                    });
            let mut found = false;
            for (_, _, order) in listed {
                if order.client_order_id != expected.caller {
                    return Err(VenueError::new(
                        "BloFin restored cancel target changed before release",
                    ));
                }
                found = true;
            }
            if !found
                && !self
                    .trading
                    .acknowledged
                    .get(&(
                        expected.family,
                        expected.inst_id.clone(),
                        expected.id.clone(),
                    ))
                    .is_some_and(|target| target.caller == expected.caller)
            {
                return Err(VenueError::new(
                    "BloFin restored cancel target changed before release",
                ));
            }
        }
        for target in targets.iter().filter(|target| target.family == 0) {
            // An untagged row (a census omits clientOrderId) is no evidence of another
            // caller, so an acknowledged target still releases against its kept copy.
            if self
                .listed_cancel_scopes(store, &target.id)
                .any(|(family, market, order)| {
                    family == target.family
                        && market == target.inst_id
                        && order.client_order_id.is_some()
                        && order.client_order_id != target.caller
                })
            {
                return Err(VenueError::new(
                    "BloFin cancel target changed before release",
                ));
            }
        }
        let mut guards = active.job.kept_protection.iter().filter(|guard| {
            targets.iter().any(|target| {
                target.family == 1
                    && target.id == guard.source.tpsl_id
                    && target.inst_id == guard.source.inst_id
            })
        });
        if !guards.all(|guard| {
            self.kept_protection_matches(store, guard, active.job.canceling.contains(&guard.id))
        }) {
            return Err(VenueError::new(
                "BloFin protection changed before cancel; check Open Orders",
            ));
        }
        if let Some(guard) = &active.job.guard {
            guard.validate(store, release.time.raw_ms)?;
        }
        Ok(())
    }

    fn recoverable_position(source: &account::Source) -> bool {
        matches!(source.margin_mode.as_str(), "cross" | "isolated")
            && matches!(source.position_side.as_str(), "net" | "long" | "short")
    }

    fn recoverable_size(size: f64) -> bool {
        size.is_finite() && (size >= 0.0 || size == -1.0)
    }

    fn keep_protection(&self, order: &Order) -> Result<KeptProtection, String> {
        let source = self
            .account
            .sources
            .get(&order.id)
            .filter(|source| !source.tpsl_id.is_empty() && Self::recoverable_position(source))
            .ok_or("BloFin protection details need to load before cancel")?;
        let size = order
            .extra
            .as_ref()
            .and_then(|extra| extra.remaining_native)
            .filter(|size| Self::recoverable_size(*size))
            .ok_or("BloFin protection size needs to load before cancel")?;
        Ok(KeptProtection {
            id: order.id.clone(),
            size,
            side: order.side,
            caller: order.client_order_id.clone(),
            source: source.clone(),
            canceled_geometry: None,
            executed: false,
        })
    }

    fn kept_protection_matches(
        &self,
        store: &safe_cex_engine::Store,
        guard: &KeptProtection,
        own_cancel: bool,
    ) -> bool {
        let survivor = &guard.source;
        live_tpsl_size(store, &guard.id, guard.size, own_cancel)
            && store.order(&guard.id).is_some_and(|order| {
                order.side == guard.side && order.client_order_id == guard.caller
            })
            && self.account.sources.get(&guard.id).is_some_and(|source| {
                source.same_native_order(survivor)
                    && source.algo_id == survivor.algo_id
                    && source.order_id == survivor.order_id
                    && source.position_side == survivor.position_side
                    && source.margin_mode == survivor.margin_mode
                    && source.tp == survivor.tp
                    && source.sl == survivor.sl
                    && source.tp_type == survivor.tp_type
                    && source.sl_type == survivor.sl_type
                    && source.tp_order_price == survivor.tp_order_price
                    && source.sl_order_price == survivor.sl_order_price
            })
    }
    fn refresh_owed_protection(
        &self,
        store: &safe_cex_engine::Store,
        guard: &KeptProtection,
        step: &mut Step,
    ) -> Result<bool, String> {
        let current = store.order(&guard.id).and_then(|order| match order.status {
            OrderStatus::Open | OrderStatus::Canceling => self
                .account
                .sources
                .get(&guard.id)
                .map(|source| (order, source)),
            OrderStatus::Canceled if !self.account.sources.contains_key(&guard.id) => guard
                .canceled_geometry
                .as_deref()
                .and_then(|(last, source)| (last.filled == order.filled).then_some((last, source))),
            _ => None,
        });
        let (order, source) = current
            .filter(|(order, source)| {
                order.side == guard.side
                    && order.client_order_id == guard.caller
                    && source.same_native_order(&guard.source)
                    && compatible_algo_alias(&guard.source.algo_id, &source.algo_id)
                    && source.order_id == guard.source.order_id
                    && Self::recoverable_position(source)
            })
            .ok_or("The surviving BloFin protection no longer matches its native identity")?;
        if order.kind == OrderType::StopLoss {
            require_preserved_stop_source(Some(source))?;
        }
        let size = order
            .extra
            .as_ref()
            .and_then(|extra| extra.remaining_native)
            .filter(|size| Self::recoverable_size(*size))
            .ok_or("The surviving BloFin protection size is unknown")?;
        let placement = step
            .placement
            .as_mut()
            .ok_or("BloFin restoration payload is missing")?;
        let [payload] = placement.payloads.as_mut_slice() else {
            return Err("BloFin restoration must name a single position".into());
        };
        let merged = payload.protection.tp_trigger_price.is_some()
            && payload.protection.sl_trigger_price.is_some();
        let position_changed = whole_position_size(size) != whole_position_size(guard.size)
            || source.margin_mode != guard.source.margin_mode
            || source.position_side != guard.source.position_side;
        let keep_addition = !merged || !position_changed;
        if !keep_addition {
            payload.protection.retain_leg(order.kind);
            step.survivor_only = true;
            step.orders.clear();
        }
        payload.protection.merge_leg(order, Some(source));
        payload.size = if whole_position_size(size) == 0.0 {
            "-1".into()
        } else {
            num::format(size)
        };
        payload.margin_mode.clone_from(&source.margin_mode);
        payload.position_side.clone_from(&source.position_side);
        for pending in &mut step.orders {
            pending.amount = order.amount;
            pending.remaining = order.remaining;
            if pending.kind == order.kind {
                pending.price = order.price;
            }
        }
        placement.body = serde_json::to_string(payload).map_err(|error| error.to_string())?;
        step.body.clone_from(&placement.body);
        Ok(keep_addition)
    }

    fn replacement_progress(&self, store: &safe_cex_engine::Store, target: &Target) -> bool {
        let moved = |id: &str| {
            store.order(id).is_none_or(|order| {
                store
                    .market(&order.symbol)
                    .is_some_and(|market| market.id == target.inst_id)
            }) && (store.market_by_id(&target.inst_id).is_some_and(|market| {
                self.filled_native(&market.symbol, target.family, id, target.caller.as_deref())
                    > target.filled_native
            }) || store.order(id).is_some_and(|order| {
                order.status == OrderStatus::Closed || order.filled > target.filled
            }))
        };
        if target.family == 1 {
            target.store_ids.iter().any(|id| moved(id))
        } else {
            moved(&target.id)
        }
    }

    /// A stop edit BloFin can make in place: the edited field alone (omitted
    /// fields stay unchanged), then a read that must show exactly that edit.
    /// None when the order's shape has no native edit (the guarded replacement).
    fn native_amend(
        &self,
        cx: &Cx<'_, Pending>,
        order: &Order,
        price: Option<f64>,
        amount: Option<f64>,
    ) -> Result<Option<Vec<Step>>, String> {
        let Some(source) = self.account.sources.get(&order.id) else {
            return Ok(None);
        };
        if matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled) {
            return Err("Cannot amend a terminal BloFin order".into());
        }
        let m = cx
            .store
            .market(&order.symbol)
            .ok_or("Unknown amend market")?;
        let trigger = price
            .map(|p| {
                let trigger = num::adjust(p, m.precision.price);
                positive(trigger, "amend price").map(|()| trigger)
            })
            .transpose()?;
        let contract = m.contract_size.unwrap_or(1.0);
        let filled = order
            .extra
            .as_ref()
            .and_then(|e| e.filled_in_placement_units)
            .unwrap_or(order.filled / contract);
        let size = amount
            .map(|total| num::left_of_total(total, filled))
            .transpose()?;
        let leg = matches!(order.kind, OrderType::StopLoss | OrderType::TakeProfit);
        let sl = order.kind == OrderType::StopLoss;
        // The sibling leg, which must still read as it was.
        let sibling = |sl: bool| if sl { source.tp } else { source.sl };
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Amend<'a> {
            inst_id: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            order_id: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            tpsl_id: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            algo_id: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            new_price: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            new_size: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            new_trigger_price: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            new_tp_trigger_price: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            new_sl_trigger_price: Option<String>,
        }
        let mut body = Amend {
            inst_id: &source.inst_id,
            order_id: None,
            tpsl_id: None,
            algo_id: None,
            new_price: None,
            new_size: None,
            new_trigger_price: None,
            new_tp_trigger_price: None,
            new_sl_trigger_price: None,
        };
        let mut fields = Vec::new();
        let mut texts = Vec::new();
        let mut rows = Vec::new();
        let mut leg_edit = None;
        // A size edit leaves the total asked for.
        let proven_size =
            amount.map(|total| (crate::account::clean(total * contract), total, contract));
        let (path, read, key) = if leg && !source.tpsl_id.is_empty() {
            // A standalone TP/SL order: its legs and size.
            if let Some(trigger) = trigger {
                let value = Some(num::format(trigger));
                if sl {
                    body.new_sl_trigger_price = value;
                    fields.push(("slTriggerPrice", trigger));
                } else {
                    body.new_tp_trigger_price = value;
                    fields.push(("tpTriggerPrice", trigger));
                }
            }
            if sibling(sl) > 0.0 {
                fields.push((
                    if sl {
                        "tpTriggerPrice"
                    } else {
                        "slTriggerPrice"
                    },
                    sibling(sl),
                ));
            }
            if let Some(size) = size {
                body.new_size = Some(num::format(size));
                fields.push(("size", size));
            }
            // Both legs share the order's size; only the edited one takes the trigger.
            for suffix in ["take_profit", "stop_loss"] {
                if let Some(row) = cx.store.order(&format!("{}__{suffix}", source.tpsl_id)) {
                    rows.push(ProvenRow {
                        id: row.id.clone(),
                        observed: (row.price, row.amount),
                        price: trigger.filter(|_| row.id == order.id).unwrap_or(row.price),
                        size: proven_size,
                    });
                }
            }
            leg_edit = trigger.map(|trigger| (sl, if sl { source.sl } else { source.tp }, trigger));
            body.tpsl_id = Some(&source.tpsl_id);
            (
                "/api/v1/trade/amend-tpsl",
                TPSL_PENDING,
                ("tpslId", source.tpsl_id.clone()),
            )
        } else if leg && !source.order_id.is_empty() {
            // Attached to an entry: only an open, unfilled limit entry edits in place.
            let Some(parent) = cx.store.order(&source.order_id) else {
                return Ok(None);
            };
            if parent.kind != OrderType::Limit
                || parent.status != OrderStatus::Open
                || parent.filled != 0.0
            {
                return Ok(None);
            }
            let Some(trigger) = trigger else {
                // Attached protection follows its entry's size.
                return Ok(None);
            };
            if sl {
                body.new_sl_trigger_price = Some(num::format(trigger));
                fields.push(("slTriggerPrice", trigger));
            } else {
                body.new_tp_trigger_price = Some(num::format(trigger));
                fields.push(("tpTriggerPrice", trigger));
            }
            fields.push((
                if sl {
                    "tpTriggerPrice"
                } else {
                    "slTriggerPrice"
                },
                sibling(sl),
            ));
            rows.push(ProvenRow {
                id: order.id.clone(),
                observed: (order.price, order.amount),
                price: trigger,
                size: None,
            });
            leg_edit = Some((sl, if sl { source.sl } else { source.tp }, trigger));
            fields.push(("price", parent.price));
            fields.push((
                "size",
                parent
                    .extra
                    .as_ref()
                    .and_then(|e| e.remaining_native)
                    .unwrap_or(parent.amount / contract),
            ));
            body.order_id = Some(&source.order_id);
            (
                "/api/v1/trade/amend-order",
                "/api/v1/trade/order-detail",
                ("orderId", source.order_id.clone()),
            )
        } else if order.kind == OrderType::Conditional
            && source.algo_id == order.id
            && source.tp <= 0.0
            && source.sl <= 0.0
        {
            // A trigger order without attached legs: its trigger and size.
            if let Some(trigger) = trigger {
                body.new_trigger_price = Some(num::format(trigger));
                fields.push(("triggerPrice", trigger));
            }
            if let Some(size) = size {
                body.new_size = Some(num::format(size));
                fields.push(("size", size));
            }
            if source.order_price > 0.0 {
                fields.push(("orderPrice", source.order_price));
            }
            rows.push(ProvenRow {
                id: order.id.clone(),
                observed: (order.price, order.amount),
                price: trigger.unwrap_or(order.price),
                size: proven_size,
            });
            body.algo_id = Some(&source.algo_id);
            (
                "/api/v1/trade/amend-algo",
                "/api/v1/trade/orders-algo-pending",
                ("algoId", source.algo_id.clone()),
            )
        } else if order.kind == OrderType::Limit
            && source.order_id == order.id
            && source.tpsl_id.is_empty()
            && source.algo_id.is_empty()
        {
            // A resting limit's price move or resize keeps its attached legs; an
            // out-of-band, matching post-only or leg-crossing move is refused and
            // changes nothing (live 2026-12-01/03). `newSize` is the new total: BloFin
            // requires it to be no less than the filled size. Restating the total is no resize.
            let resize = amount
                .map(|total| num::adjust(total, m.precision.amount))
                .filter(|total| {
                    (total - num::adjust(order.amount / contract, m.precision.amount)).abs()
                        >= m.precision.amount / 2.0
                });
            if let Some(total) = resize {
                positive(total, "amend size")?;
                // The rounded total, not the request, must still leave a remainder.
                num::left_of_total(total, filled)?;
                body.new_size = Some(num::format(total));
                fields.push(("size", total));
            }
            if let Some(price) = trigger {
                body.new_price = Some(num::format(price));
                fields.push(("price", price));
            }
            if trigger.is_some() || resize.is_some() {
                rows.push(ProvenRow {
                    id: order.id.clone(),
                    observed: (order.price, order.amount),
                    price: trigger.unwrap_or(order.price),
                    size: resize
                        .map(|total| (crate::account::clean(total * contract), total, contract)),
                });
            }
            // The legs must read as stored: each trigger, and the execution price
            // and reference type wherever the stored order knows them.
            if source.tp > 0.0 || source.sl > 0.0 {
                fields.push(("tpTriggerPrice", source.tp));
                fields.push(("slTriggerPrice", source.sl));
                for (trigger, order_price, kind, names) in [
                    (
                        source.tp,
                        source.tp_order_price,
                        &source.tp_type,
                        ("tpOrderPrice", "tpTriggerPriceType"),
                    ),
                    (
                        source.sl,
                        source.sl_order_price,
                        &source.sl_type,
                        ("slOrderPrice", "slTriggerPriceType"),
                    ),
                ] {
                    if trigger > 0.0 && order_price != 0.0 {
                        fields.push((names.0, order_price));
                    }
                    if trigger > 0.0 && !kind.is_empty() {
                        texts.push((names.1, kind.clone()));
                    }
                }
            }
            body.order_id = Some(&source.order_id);
            (
                "/api/v1/trade/amend-order",
                "/api/v1/trade/order-detail",
                ("orderId", source.order_id.clone()),
            )
        } else {
            return Ok(None);
        };
        if leg {
            for (field, kind) in [
                ("tpTriggerPriceType", &source.tp_type),
                ("slTriggerPriceType", &source.sl_type),
            ] {
                if !kind.is_empty() {
                    texts.push((field, kind.clone()));
                }
            }
        }
        if body.new_size.is_none()
            && body.new_price.is_none()
            && body.new_trigger_price.is_none()
            && body.new_tp_trigger_price.is_none()
            && body.new_sl_trigger_price.is_none()
        {
            return Err("BloFin amend has nothing to change".into());
        }
        let amend = Step {
            restore_target: None,
            restore_ready: false,
            survivor_only: false,
            write_index: None,
            placement: None,
            receipts: Vec::new(),
            orders: Vec::new(),
            path,
            body: serde_json::to_string(&body).map_err(|e| e.to_string())?,
            effect: Effect::NativeAmend {
                symbol: format!(
                    "{} {}",
                    order.symbol,
                    match order.kind {
                        OrderType::TakeProfit => "take profit",
                        OrderType::StopLoss => "stop",
                        OrderType::Limit => "limit order",
                        _ => "trigger order",
                    }
                ),
            },
            delay: 0.0,
        };
        let verify = Step {
            restore_target: None,
            restore_ready: false,
            survivor_only: false,
            write_index: None,
            placement: None,
            receipts: Vec::new(),
            orders: Vec::new(),
            path: read,
            body: String::new(),
            effect: Effect::VerifyAmend(Box::new(AmendCheck {
                symbol: format!(
                    "{} {}",
                    order.symbol,
                    match order.kind {
                        OrderType::TakeProfit => "take profit",
                        OrderType::StopLoss => "stop",
                        OrderType::Limit => "limit order",
                        _ => "trigger order",
                    }
                ),
                order_id: order.id.clone(),
                key,
                inst_id: source.inst_id.clone(),
                algo_alias: source.algo_id.clone(),
                caller: order.client_order_id.clone(),
                fields,
                texts,
                rows,
                leg: leg_edit,
                planned: self.account.source_writes,
            })),
            delay: 0.0,
        };
        Ok(Some(vec![amend, verify]))
    }
    pub(crate) fn retain_canceled_protection(
        &mut self,
        previous: &Order,
        terminal: &Order,
        source: &account::Source,
    ) {
        if terminal.status == OrderStatus::Canceled
            && matches!(previous.status, OrderStatus::Open | OrderStatus::Canceling)
            && previous.filled == terminal.filled
            && let Some(active) = self.trading.active.as_mut()
            && let Some(guard) = active.job.kept_protection.iter_mut().find(|guard| {
                guard.id == previous.id
                    && guard.caller == previous.client_order_id
                    && guard.caller == terminal.client_order_id
                    && guard.source.same_native_order(source)
                    && compatible_algo_alias(&guard.source.algo_id, &source.algo_id)
                    && guard.source.order_id == source.order_id
            })
        {
            let mut survivor = previous.clone();
            survivor.price = terminal.price;
            survivor.amount = terminal.amount;
            survivor.extra.clone_from(&terminal.extra);
            guard.canceled_geometry = Some(Box::new((survivor, source.clone())));
        }
    }

    pub(crate) fn retain_terminal_amend_source(
        &mut self,
        source: &crate::account::Source,
        row_id: Option<&str>,
    ) {
        if let Some(active) = self.trading.active.as_mut()
            && let Some(known) = active.job.terminal_amend_source.as_mut()
            && known.same_native_order(source)
            && compatible_algo_alias(&known.algo_id, &source.algo_id)
        {
            if known.algo_id.is_empty() {
                known.algo_id.clone_from(&source.algo_id);
            }
            known.absorb_newer_references(source);
            if let Some(id) = row_id
                && !active.job.terminal_amend_rows.iter().any(|row| row == id)
            {
                active.job.terminal_amend_rows.push(id.to_owned());
            }
        }
    }

    fn newer_amend_reference_conflict(
        &self,
        check: &AmendCheck,
        references: [Option<StopTriggerType>; 2],
        terminal_source: Option<&crate::account::Source>,
    ) -> bool {
        let mut expected: [Option<&str>; 2] = [None, None];
        for (slot, kind) in expected.iter_mut().zip(references) {
            *slot = kind.map(|kind| trigger(Some(kind)));
        }
        for (field, value) in &check.texts {
            let index = match *field {
                "tpTriggerPriceType" => 0,
                "slTriggerPriceType" => 1,
                _ => continue,
            };
            expected[index].get_or_insert(value);
        }
        self.account
            .sources
            .values()
            .chain(terminal_source)
            .any(|source| {
                check.names_source(source)
                    && ((source.tp_reference_seq > check.planned
                        && expected[0].is_some_and(|want| source.tp_type != want))
                        || (source.sl_reference_seq > check.planned
                            && expected[1].is_some_and(|want| source.sl_type != want)))
            })
    }

    /// A proven native edit moves its stored rows and sources at once: with the
    /// private socket down no frame follows, and a REST census may not run (TEAL-216).
    /// A fence keeps a frame sent before the edit from moving it back.
    fn apply_proven_amend(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        check: &AmendCheck,
        [tp, sl]: [Option<StopTriggerType>; 2],
    ) -> bool {
        if !self
            .account
            .sources
            .get(&check.order_id)
            .is_some_and(|source| check.names_source(source))
            || check.rows.iter().any(|row| {
                !self
                    .account
                    .sources
                    .get(&row.id)
                    .is_some_and(|source| check.names_source(source))
            })
        {
            return false;
        }
        let changed = |before: f64, after: f64| {
            (!crate::account::near(before, after)).then_some((before, after))
        };
        if let Some((sl, _, _)) = check.leg
            && check.key.0 == "orderId"
        {
            let id = &check.key.1;
            let Some(parent) = cx.store.order(id) else {
                return false;
            };
            let Some(source) = self
                .account
                .sources
                .get(id)
                .filter(|source| check.names_source(source))
            else {
                return false;
            };
            let Some(market) = cx
                .store
                .market(&parent.symbol)
                .filter(|market| market.id == check.inst_id)
            else {
                return false;
            };
            if parent.status != OrderStatus::Open
                || parent.filled != 0.0
                || check.fields.iter().any(|(field, expected)| {
                    let actual = match *field {
                        "price" => parent.price,
                        "size" => parent
                            .extra
                            .as_ref()
                            .and_then(|extra| extra.remaining_native)
                            .unwrap_or(parent.amount / market.contract_size.unwrap_or(1.0)),
                        "tpTriggerPrice" if sl => source.tp,
                        "slTriggerPrice" if !sl => source.sl,
                        _ => return false,
                    };
                    changed(actual, *expected).is_some()
                })
            {
                return false;
            }
        }
        // An attached leg row sees no frame of its own: its entry's frame moves only the
        // source. A source not reading this edit's trigger is newer than the proof if it
        // reads otherwise than planned, or was written since (an edit back to it).
        if let Some((sl, observed, trigger)) = check.leg {
            let account = &self.account;
            if account.sources.iter().any(|(store_id, source)| {
                let named = check.names_source(source);
                let slot = if sl { source.sl } else { source.tp };
                let written = account
                    .source_written
                    .get(store_id)
                    .is_some_and(|&seq| seq > check.planned);
                named
                    && changed(slot, trigger).is_some()
                    && (written || changed(slot, observed).is_some())
            }) {
                return false;
            }
        }
        if check.rows.iter().any(|row| {
            cx.store.order(&row.id).is_none_or(|current| {
                let target_amount = row.size.map_or(row.observed.1, |size| size.0);
                cx.store
                    .market(&current.symbol)
                    .is_none_or(|market| market.id != check.inst_id)
                    || matches!(current.status, OrderStatus::Closed | OrderStatus::Canceled)
                    || ([row.observed, (row.price, target_amount)].into_iter().all(
                        |(price, amount)| {
                            changed(current.price, price).is_some()
                                || changed(current.amount, amount).is_some()
                        },
                    ))
            })
        }) {
            return false;
        }
        let now = cx.now;
        for row in &check.rows {
            let Some(before) = cx.store.order(&row.id).cloned() else {
                continue;
            };
            // A frame that ended the order, or showed an edit made elsewhere, after this
            // edit was planned is newer than the proof and keeps the row it left.
            if matches!(before.status, OrderStatus::Closed | OrderStatus::Canceled)
                || changed(before.price, row.observed.0).is_some()
                || changed(before.amount, row.observed.1).is_some()
            {
                continue;
            }
            cx.store.update_order(&row.id, |order| {
                order.price = row.price;
                if let Some((amount, total, contract)) = row.size {
                    // A fill that landed while the edit was in flight counts against the new total.
                    let filled = order
                        .extra
                        .as_ref()
                        .and_then(|e| e.filled_in_placement_units)
                        .unwrap_or(order.filled / contract);
                    order.amount = amount;
                    order.remaining = crate::account::clean((amount - order.filled).max(0.0));
                    order.close = None;
                    order
                        .extra
                        .get_or_insert_with(OrderExtra::default)
                        .remaining_native = Some(crate::account::clean((total - filled).max(0.0)));
                }
                order.last_update = now;
            });
            let after = (
                row.price,
                row.size.map_or(before.amount, |(amount, ..)| amount),
            );
            if changed(before.price, after.0).is_some() || changed(before.amount, after.1).is_some()
            {
                self.account.fence_amend(&before, after);
            }
        }
        // The next edit reads its sibling trigger back from these sources.
        if let Some((sl, _, trigger)) = check.leg {
            for source in self
                .account
                .sources
                .values_mut()
                .filter(|source| check.names_source(source))
            {
                *if sl { &mut source.sl } else { &mut source.tp } = trigger;
            }
        }
        if tp.is_some() || sl.is_some() {
            self.account.source_writes += 1;
            let revision = self.account.source_writes;
            for (store_id, source) in &mut self.account.sources {
                if !check.names_source(source) {
                    continue;
                }
                for (kind, cached, seq) in [
                    (tp, &mut source.tp_type, &mut source.tp_reference_seq),
                    (sl, &mut source.sl_type, &mut source.sl_reference_seq),
                ] {
                    if let Some(kind) = kind {
                        *cached = trigger(Some(kind)).into();
                        *seq = revision;
                    }
                }
                source.publish_stored_references(cx.store, store_id);
            }
        }
        cx.store.invalidate_order_snapshots();
        true
    }
    fn publish_terminal_amend(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        check: &AmendCheck,
        terminal_rows: &[String],
    ) {
        let ids: Vec<_> = self
            .account
            .sources
            .iter()
            .filter(|(_, source)| check.names_source(source))
            .filter_map(|(id, _)| {
                let order = cx.store.order(id)?;
                (cx.store.market(&order.symbol)?.id == check.inst_id).then(|| id.clone())
            })
            .collect();
        for row in &check.rows {
            if terminal_rows.contains(&row.id)
                && !self.account.sources.contains_key(&row.id)
                && cx.store.order(&row.id).is_some_and(|order| {
                    order.status == OrderStatus::Closed
                        && cx
                            .store
                            .market(&order.symbol)
                            .is_some_and(|market| market.id == check.inst_id)
                })
            {
                cx.store
                    .update_order(&row.id, |order| order.price = row.price);
            }
        }
        for id in ids {
            let family = match check.key.0 {
                "tpslId" => 1,
                "algoId" => 2,
                _ => 0,
            };
            self.remember_terminal(&check.inst_id, family, &id);
            self.account.amend_fences.remove(&id);
            self.account.source_written.remove(&id);
            self.account.sources.remove(&id);
            cx.store.update_order(&id, |order| {
                if !matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled) {
                    if let Some(proven) = check.rows.iter().find(|row| row.id == id) {
                        order.price = proven.price;
                        if let Some((amount, total, contract)) = proven.size {
                            order.amount = amount;
                            order.remaining = account::clean((amount - order.filled).max(0.0));
                            let extra = order.extra.get_or_insert_with(OrderExtra::default);
                            let filled = extra
                                .filled_in_placement_units
                                .unwrap_or(order.filled / contract);
                            extra.remaining_native =
                                Some(account::clean((total - filled).max(0.0)));
                        }
                    }
                    order.status = OrderStatus::Closed;
                    order.last_update = cx.now;
                }
            });
        }
    }

    /// An amend-tpsl that removes one leg of a two-leg tpsl order, when that is the whole cancel.
    fn single_leg_amend(
        &self,
        cx: &Cx<'_, Pending>,
        ids: &[String],
        targets: &[Target],
        sibling_survives: bool,
    ) -> Option<(Step, Step)> {
        let ([id], [target], true) = (ids, targets, sibling_survives) else {
            return None;
        };
        let leg = cx.store.order(id)?.kind;
        if target.family != 1 || !matches!(leg, OrderType::StopLoss | OrderType::TakeProfit) {
            return None;
        }
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Amend<'a> {
            inst_id: &'a str,
            tpsl_id: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            new_tp_trigger_price: Option<&'static str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            new_sl_trigger_price: Option<&'static str>,
        }
        // BloFin: a trigger price of 0 removes that leg.
        let removing_tp = leg == OrderType::TakeProfit;
        let suffix = if removing_tp {
            "stop_loss"
        } else {
            "take_profit"
        };
        let survivor_id = format!("{}__{suffix}", target.id);
        let survivor = self.account.sources.get(&survivor_id)?;
        let size = cx
            .store
            .order(&survivor_id)?
            .extra
            .as_ref()?
            .remaining_native?;
        let body = Amend {
            inst_id: &target.inst_id,
            tpsl_id: &target.id,
            new_tp_trigger_price: removing_tp.then_some("0"),
            new_sl_trigger_price: (!removing_tp).then_some("0"),
        };
        let amend = Step {
            restore_target: None,
            restore_ready: false,
            survivor_only: false,
            write_index: None,
            placement: None,
            receipts: Vec::new(),
            orders: Vec::new(),
            path: "/api/v1/trade/amend-tpsl",
            body: serde_json::to_string(&body).ok()?,
            effect: Effect::AmendTpsl,
            delay: 0.0,
        };
        let verify = Step {
            restore_target: None,
            restore_ready: false,
            survivor_only: false,
            write_index: None,
            placement: None,
            receipts: Vec::new(),
            orders: Vec::new(),
            path: TPSL_PENDING,
            body: String::new(),
            effect: Effect::VerifyTpsl {
                inst_id: target.inst_id.clone(),
                tpsl_id: target.id.clone(),
                survivor: Box::new(survivor.clone()),
                caller: target.caller.clone(),
                size,
                kept: if removing_tp {
                    OrderType::StopLoss
                } else {
                    OrderType::TakeProfit
                },
            },
            delay: 0.0,
        };
        Some((amend, verify))
    }
    fn add_cancels(job: &mut Job, targets: Vec<Target>) {
        for family in 0..3 {
            let rows: Vec<_> = targets
                .iter()
                .filter(|t| t.family == family)
                .cloned()
                .collect();
            for batch in rows.chunks(if family == 0 {
                20
            } else if family == 1 {
                10
            } else {
                1
            }) {
                let payload: Vec<_> = batch
                    .iter()
                    .map(|t| Cancel {
                        inst_id: &t.inst_id,
                        order_id: (family == 0).then_some(t.id.as_str()),
                        tpsl_id: (family == 1).then_some(t.id.as_str()),
                        algo_id: (family == 2).then_some(t.id.as_str()),
                    })
                    .collect();
                job.steps.push_back(Step {
                    restore_target: None,
                    restore_ready: false,
                    survivor_only: false,
                    write_index: None,
                    placement: None,
                    receipts: Vec::new(),
                    orders: Vec::new(),
                    path: match family {
                        0 => "/api/v1/trade/cancel-batch-orders",
                        1 => "/api/v1/trade/cancel-tpsl",
                        _ => "/api/v1/trade/cancel-algo",
                    },
                    body: if family == 2 {
                        serde_json::to_string(&payload[0]).unwrap()
                    } else {
                        serde_json::to_string(&payload).unwrap()
                    },
                    effect: Effect::Cancel(batch.to_vec()),
                    delay: if family == 1 { 1000.0 } else { 350.0 },
                });
            }
        }
    }
    fn add_confirmed_restores(
        &self,
        job: &mut Job,
        mut preserved: HashMap<(String, String), Vec<PlacementRow>>,
    ) -> Result<(), String> {
        if !preserved.is_empty() {
            let cancels = std::mem::take(&mut job.steps);
            for cancel in cancels {
                let Effect::Cancel(targets) = &cancel.effect else {
                    unreachable!("cancel plan contains only cancel steps");
                };
                let restores: Vec<_> = targets
                    .iter()
                    .filter(|target| target.family == 1)
                    .filter_map(|target| {
                        let key = (target.inst_id.clone(), target.id.clone());
                        preserved.remove(&key).map(|rows| (target.clone(), rows))
                    })
                    .collect();
                job.steps.push_back(cancel);
                for (target, rows) in restores {
                    let mut restore = Job::new(job.command, Intent::Cancel);
                    self.add_placements(&mut restore, rows)?;
                    for mut step in restore.steps {
                        step.restore_target = Some(Box::new(target.clone()));
                        job.steps.push_back(step);
                    }
                }
            }
            if !preserved.is_empty() {
                return Err("BloFin could not match protection to its cancellation".into());
            }
        }
        Ok(())
    }

    fn replacement(
        &self,
        cx: &Cx<'_, Pending>,
        order: &Order,
        price: Option<f64>,
        amount: Option<f64>,
    ) -> Result<Vec<PlacementRow>, String> {
        if matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled) {
            return Err("Cannot amend a terminal BloFin order".into());
        }
        if amount.is_some_and(|v| !v.is_finite() || v < 0.0) {
            return Err("BloFin replacement amount is invalid".into());
        }
        if let Some(price) = price {
            positive(price, "amend price")?;
        }
        let m = cx
            .store
            .market(&order.symbol)
            .ok_or("Unknown replacement market")?;
        if let Some(price) = price {
            positive(num::adjust(price, m.precision.price), "amend price")?;
        }
        let source = self.account.sources.get(&order.id);
        if matches!(order.kind, OrderType::StopLoss | OrderType::TakeProfit)
            && let Some(parent) = source
                .filter(|s| s.tpsl_id.is_empty() && !s.order_id.is_empty())
                .and_then(|s| cx.store.order(&s.order_id))
        {
            let parent_source = self.account.sources.get(&parent.id);
            if order.kind == OrderType::StopLoss
                || parent_source.is_some_and(|source| source.sl > 0.0)
            {
                require_preserved_stop_source(parent_source)?;
            }
            // Editing attached protection cannot resize its entry.
            let mut rows = self.replacement(cx, parent, None, None)?;
            for (_, p, _) in &mut rows {
                let value =
                    num::format(num::adjust(price.unwrap_or(order.price), m.precision.price));
                if order.kind == OrderType::StopLoss {
                    p.protection.sl_trigger_price = Some(value);
                    p.protection
                        .sl_order_price
                        .get_or_insert_with(|| "-1".into());
                } else {
                    p.protection.tp_trigger_price = Some(value);
                    p.protection
                        .tp_order_price
                        .get_or_insert_with(|| "-1".into());
                }
                p.attach_algo_orders = vec![p.protection.clone()];
            }
            return Ok(rows);
        }
        if order.kind == OrderType::Conditional && source.is_none() {
            return Err(
                "The BloFin trigger’s details need to load before it can be replaced".into(),
            );
        }
        if order.kind == OrderType::Conditional && source.is_some_and(|source| source.sl > 0.0) {
            require_preserved_stop_source(source)?;
        }
        if let Some(price) = price {
            positive(num::adjust(price, m.precision.price), "amend price")?;
        }
        let filled_native = order
            .extra
            .as_ref()
            .and_then(|e| e.filled_in_placement_units)
            .unwrap_or(order.filled / m.contract_size.unwrap_or(1.0));
        let qty = amount
            .map(|total| num::left_of_total(total, filled_native))
            .transpose()?
            .or_else(|| order.extra.as_ref().and_then(|e| e.remaining_native))
            .unwrap_or(order.remaining / m.contract_size.unwrap_or(1.0));
        let raw = PlaceOrderOpts {
            symbol: order.symbol.clone(),
            kind: order.kind,
            side: order.side,
            amount: if amount.is_none()
                && order.amount <= 0.0
                && matches!(order.kind, OrderType::StopLoss | OrderType::TakeProfit)
            {
                0.0
            } else {
                qty
            },
            price: if order.kind == OrderType::Conditional {
                source
                    .filter(|s| s.order_price > 0.0)
                    .map(|s| s.order_price)
            } else {
                price.or(Some(order.price))
            },
            trigger_price: (order.kind == OrderType::Conditional)
                .then(|| price.unwrap_or(order.price)),
            stop_loss: source.filter(|s| s.sl > 0.0).map(|s| s.sl),
            take_profit: source.filter(|s| s.tp > 0.0).map(|s| s.tp),
            reduce_only: Some(order.reduce_only),
            time_in_force: order.time_in_force,
            trigger_type: order.trigger_type,
            tp_trigger_type: None,
            sl_trigger_type: None,
            client_order_id: None,
            close: None,
            stp_mode: None,
            max_slippage_pct: None,
            bybit_bbo: None,
            bybit_slippage_tolerance_ticks: None,
            implied_volatility: None,
            attached_stop_scope: None,
        };
        self.placement(cx, &raw, source)
    }
    pub(crate) fn trading_command(&mut self, cx: &mut Cx<'_, Pending>, command: Command) {
        // The owed refresh allocates I/O, so it waits until this command has
        // used its own admission.
        let retired = self.restore_retired(cx);
        self.enter_trade(cx, command);
        if let Some(join) = retired {
            self.refresh_retired(cx, join);
        }
    }
    /// Root first: the Preflight exists before validation, so every refusal is
    /// its own NotSent terminal. A command behind a live job parks in FIFO order.
    fn enter_trade(&mut self, cx: &mut Cx<'_, Pending>, command: Command) {
        let listed: Vec<_> = self
            .trading
            .acknowledged
            .keys()
            .filter(|(family, instrument, id)| {
                self.listed_cancel_scopes(cx.store, id)
                    .any(|(listed_family, market, order)| {
                        listed_family == *family
                            && market == instrument
                            && cx
                                .store
                                .order(&order.id)
                                .is_some_and(|listed| std::ptr::eq(listed, order))
                    })
            })
            .cloned()
            .collect();
        for key in listed {
            self.trading.acknowledged.remove(&key);
        }
        let policy = PreflightPolicy {
            purpose: PreflightPurpose::WriteAfterReads,
            read_credential: self
                .trade_identity(CredentialRole::Read { scope: None })
                .map(|(credential, _)| credential),
            write_credential: self
                .trade_identity(CredentialRole::Mutation)
                .map(|(credential, _)| credential),
        };
        // A parked command keeps its caller's wait; it is checked at its wake.
        let deadline = match cx.command_wait() {
            Some(CommandWait::Expired) => {
                let _ = cx.reject_expired_command(Operation::Mutation);
                return;
            }
            Some(CommandWait::Remaining(ms)) => Some(cx.now + f64::from(ms)),
            None => None,
        };
        let Ok(preflight) = cx.begin_preflight(policy) else {
            return;
        };
        if let (_, Err(error)) = self.plan_trade(cx, command.clone()) {
            let _ = cx.fail_preflight(&preflight, not_sent(error).kind(ErrorKind::InvalidInput));
            return;
        }
        if self.trading.active.is_some() || !self.trading.queue.is_empty() {
            if let Err(reason) = cx.park_preflight(&preflight) {
                let _ = cx.fail_preflight(&preflight, not_sent(reason.venue_error().message));
                return;
            }
            self.trading.queue.push_back(Queued {
                preflight,
                command,
                deadline,
            });
            return;
        }
        self.start_job(cx, preflight, command);
    }
    fn plan_trade(
        &self,
        cx: &Cx<'_, Pending>,
        command: Command,
    ) -> (CommandId, Result<Job, String>) {
        let command_id = match &command {
            Command::PlaceOrders { command, .. }
            | Command::CancelOrders { command, .. }
            | Command::AmendOrder { command, .. }
            | Command::CancelSymbolOrders { command, .. }
            | Command::SetLeverage { command, .. }
            | Command::SetMarginType { command, .. }
            | Command::SetPositionMode { command, .. } => *command,
            _ => return (0, Err("Unsupported trading command".into())),
        };
        let plan = (|| {
            if !self.signed() {
                return Err("BloFin trading requires API credentials".into());
            }
            if !self.account.mode_loaded || self.account.margin.is_none() {
                return Err("BloFin account settings are not loaded".into());
            }
            let intent = match &command {
                Command::PlaceOrders { .. } => Intent::Place,
                Command::AmendOrder { .. } => Intent::Amend,
                Command::CancelOrders { .. } | Command::CancelSymbolOrders { .. } => Intent::Cancel,
                _ => Intent::Setting,
            };
            let mut job = Job::new(command_id, intent);
            match command {
                Command::PlaceOrders { orders, .. } => {
                    if self.trading.acknowledged.len() >= 4096 {
                        return Err("BloFin unobserved placement capacity exceeded; reconcile before placing".into());
                    }
                    if orders.iter().any(|order| {
                        order.bybit_bbo.is_some() || order.bybit_slippage_tolerance_ticks.is_some()
                    }) {
                        return Err(
                            "Bybit BBO and TickSize controls are not supported by BloFin".into(),
                        );
                    }
                    let mut seen = HashSet::new();
                    let mut rows = Vec::new();
                    for opts in &orders {
                        if let Some(id) = &opts.client_order_id
                            && !seen.insert(id)
                        {
                            return Err("Duplicate caller clientOrderId".into());
                        }
                        rows.extend(self.placement(cx, opts, None)?);
                    }
                    // Combine an existing opposite full-position leg before writing.
                    let mut cancel_ids = Vec::new();
                    let mut retained = Vec::new();
                    let mut preserved = HashMap::new();
                    for (family, mut p, order) in rows {
                        if family != 1 || order.amount != 0.0 {
                            retained.push((family, p, order));
                            continue;
                        }
                        let caller = orders
                            .iter()
                            .any(|o| o.client_order_id.as_ref() == Some(&p.client_order_id));
                        let mut target = None;
                        for opposite in cx.store.orders().iter().filter(|o| {
                            !matches!(o.status, OrderStatus::Closed | OrderStatus::Canceled)
                                && o.symbol == order.symbol
                                && o.side == order.side
                                && o.amount <= 0.0
                                && matches!(o.kind, OrderType::StopLoss | OrderType::TakeProfit)
                                && o.kind != order.kind
                        }) {
                            // TEAL-550: the merged row has one ID, so a caller's ID would either tag the
                            // other leg or vanish with the cancelled row. Ours are broker-prefixed mints.
                            if caller
                                || opposite
                                    .client_order_id
                                    .as_deref()
                                    .is_some_and(|id| !id.starts_with(BROKER))
                            {
                                return Err(CALLER_ID_MERGED.into());
                            }
                            if opposite.kind == OrderType::StopLoss {
                                require_preserved_stop_source(
                                    self.account.sources.get(&opposite.id),
                                )?;
                            }
                            let guard = self.keep_protection(opposite)?;
                            if p.margin_mode != guard.source.margin_mode
                                || p.position_side != guard.source.position_side
                            {
                                return Err(
                                    "BloFin protection belongs to a different position".into()
                                );
                            }
                            if target
                                .replace((
                                    guard.source.inst_id.clone(),
                                    guard.source.tpsl_id.clone(),
                                ))
                                .is_some()
                            {
                                return Err("BloFin found more than one existing protection order for this position".into());
                            }
                            job.kept_protection.push(guard);
                            p.protection
                                .merge_leg(opposite, self.account.sources.get(&opposite.id));
                            cancel_ids.push(opposite.id.clone());
                        }
                        if let Some(target) = target {
                            if preserved.insert(target, vec![(family, p, order)]).is_some() {
                                return Err(
                                    "BloFin cannot replace the same existing protection twice"
                                        .into(),
                                );
                            }
                        } else {
                            retained.push((family, p, order));
                        }
                    }
                    Self::add_cancels(&mut job, self.cancel_targets(cx, &cancel_ids)?);
                    self.add_confirmed_restores(&mut job, preserved)?;
                    self.add_placements(&mut job, retained)?;
                }
                Command::CancelOrders { mut ids, .. } => {
                    let mut aliases = Vec::new();
                    for (old, restored) in &self.trading.restored {
                        let root = old.id.split("__").next().unwrap_or(&old.id);
                        if ids.iter().any(|id| id == root)
                            && (self
                                .listed_cancel_scopes(cx.store, root)
                                .any(|(_, _, order)| {
                                    order.id != old.id
                                        || order.symbol != old.symbol
                                        || order.kind != old.kind
                                        || order.client_order_id != old.client_order_id
                                })
                                || self
                                    .trading
                                    .acknowledged
                                    .values()
                                    .any(|target| target.id == root))
                        {
                            continue;
                        }
                        let old_match = |id: &String| {
                            id.split("__").next() == Some(root)
                                && cx
                                    .store
                                    .order(id)
                                    .or_else(|| cx.store.lost_order(id))
                                    .is_none_or(|order| {
                                        old.symbol == order.symbol
                                            && (order.id == old.id
                                                && order.kind == old.kind
                                                && order.client_order_id == old.client_order_id
                                                || order.parent_id.as_deref()
                                                    == Some(old.id.as_str())
                                                    && cx.store.order(&old.id).is_none_or(
                                                        |parent| {
                                                            parent.symbol == old.symbol
                                                                && parent.client_order_id
                                                                    == old.client_order_id
                                                        },
                                                    ))
                                    })
                        };
                        if ids.iter().any(old_match) {
                            ids.retain(|id| !old_match(id));
                            for expected in restored {
                                let routes = self.cancel_targets_for_market(
                                    cx,
                                    std::slice::from_ref(&expected.id),
                                    Some(&expected.inst_id),
                                    Some(expected.family),
                                )?;
                                if routes.is_empty()
                                    && expected.caller.is_some()
                                    && cancel_store_ids(
                                        cx.store,
                                        &self.account.sources,
                                        &[],
                                        expected.family,
                                        &expected.id,
                                        &expected.inst_id,
                                    )
                                    .iter()
                                    .any(|id| {
                                        cx.store.order(id).is_some_and(|order| {
                                            matches!(
                                                order.status,
                                                OrderStatus::Closed | OrderStatus::Canceled
                                            ) && order.client_order_id == expected.caller
                                        })
                                    })
                                {
                                    continue;
                                }
                                let route = routes
                                    .into_iter()
                                    .find(|target| {
                                        target.family == expected.family
                                            && expected.caller.is_some()
                                            && target.caller == expected.caller
                                    })
                                    .ok_or("BloFin could not verify the restored cancel target")?;
                                aliases.push(route);
                            }
                        }
                    }
                    // An inline leg's native cancel target is its entry: alone, that cancel
                    // ends the entry. No removal of only the leg is proven, so it refuses.
                    if let Some(leg) = ids.iter().find(|id| {
                        cx.store.order(id).is_some_and(|o| {
                            matches!(o.kind, OrderType::StopLoss | OrderType::TakeProfit)
                                && !matches!(o.status, OrderStatus::Closed | OrderStatus::Canceled)
                        }) && self.account.sources.get(*id).is_some_and(|s| {
                            s.tpsl_id.is_empty()
                                && !s.order_id.is_empty()
                                && !ids.contains(&s.order_id)
                        })
                    }) {
                        return Err(format!(
                            "Order {leg} is attached to its entry, so it wasn’t cancelled: BloFin would cancel the entry with it. Edit it, or cancel the entry."
                        ));
                    }
                    let mut preserved = HashMap::new();
                    let mut blocked_fallback = None;
                    let mut seen = HashSet::new();
                    for id in &ids {
                        if let Some(order) = cx.store.order(id)
                            && let Some(native) = self.account.sources.get(id).filter(|source| {
                                !source.tpsl_id.is_empty() && !ids.contains(&source.tpsl_id)
                            })
                            && !matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled)
                            && matches!(order.kind, OrderType::StopLoss | OrderType::TakeProfit)
                        {
                            // One tpsl id carries both legs: cancelling one cancels the other, which
                            // goes back at its own size (ruled), or at full size when it was positional.
                            for sibling in cx.store.orders().iter().filter(|o| {
                                !matches!(o.status, OrderStatus::Closed | OrderStatus::Canceled)
                                    && o.id != *id
                                    && !ids.contains(&o.id)
                                    && self
                                        .account
                                        .sources
                                        .get(&o.id)
                                        .is_some_and(|source| source.same_native_order(native))
                                    && matches!(o.kind, OrderType::StopLoss | OrderType::TakeProfit)
                            }) {
                                if seen.insert(sibling.id.clone()) {
                                    if sibling.kind == OrderType::StopLoss
                                        && let Err(error) = require_preserved_stop_source(
                                            self.account.sources.get(&sibling.id),
                                        )
                                    {
                                        blocked_fallback = Some(error);
                                        continue;
                                    }
                                    let guard = self.keep_protection(sibling)?;
                                    let target = (
                                        guard.source.inst_id.clone(),
                                        guard.source.tpsl_id.clone(),
                                    );
                                    job.kept_protection.push(guard);
                                    let size = (sibling.amount <= 0.0).then_some(0.0);
                                    job.replacing_stop = Some((
                                        sibling.id.clone(),
                                        sibling.symbol.clone(),
                                        sibling.side,
                                        sibling.kind,
                                    ));
                                    let mut rows = self.replacement(cx, sibling, None, size)?;
                                    for (_, p, _) in &mut rows {
                                        p.protection.retain_leg(sibling.kind);
                                        p.attach_algo_orders.clear();
                                    }
                                    preserved.insert(target, rows);
                                }
                            }
                        }
                    }
                    let mut targets = self.cancel_targets(cx, &ids)?;
                    job.alias_targets.clone_from(&aliases);
                    for alias in aliases {
                        if !targets.iter().any(|target| {
                            target.family == alias.family
                                && target.inst_id == alias.inst_id
                                && target.id == alias.id
                        }) {
                            targets.push(alias);
                        }
                    }
                    let amend = self.single_leg_amend(
                        cx,
                        &ids,
                        &targets,
                        !preserved.is_empty() || blocked_fallback.is_some(),
                    );
                    if let Some(error) = blocked_fallback {
                        let Some((step, verify)) = amend else {
                            return Err(error);
                        };
                        job.amend_verify = Some(verify);
                        job.steps.push_back(step);
                        return Ok(job);
                    }
                    Self::add_cancels(&mut job, targets);
                    self.add_confirmed_restores(&mut job, preserved)?;
                    // Preserve the existing native fast path and its cancel/re-place
                    // fallback for the surviving sibling.
                    if let Some((step, verify)) = amend {
                        job.amend_fallback = std::mem::take(&mut job.steps);
                        job.replacing_stop = None;
                        job.amend_verify = Some(verify);
                        job.steps.push_back(step);
                    }
                }
                Command::CancelSymbolOrders { symbol, .. } => {
                    let Some(market) = cx.store.market(&symbol) else {
                        return Ok(job);
                    };
                    let mut targets = Vec::new();
                    let mut seen = HashSet::new();
                    let scoped = cx
                        .store
                        .orders()
                        .iter()
                        .filter(|order| {
                            order.symbol == symbol
                                && !matches!(
                                    order.status,
                                    OrderStatus::Closed
                                        | OrderStatus::Canceled
                                        | OrderStatus::Creating
                                )
                        })
                        .map(|order| (order.id.as_str(), cancel_family(order)))
                        .chain(
                            self.trading
                                .acknowledged
                                .values()
                                .filter(|target| target.inst_id == market.id)
                                .map(|target| (target.id.as_str(), target.family)),
                        );
                    for (id, family) in scoped {
                        for target in self.cancel_targets_for_market(
                            cx,
                            &[id.to_owned()],
                            Some(&market.id),
                            Some(family),
                        )? {
                            if seen.insert((target.family, target.id.clone())) {
                                targets.push(target);
                            }
                        }
                    }
                    Self::add_cancels(&mut job, targets);
                }
                Command::AmendOrder {
                    id, price, amount, ..
                } => {
                    let order = cx.store.order(&id).ok_or("Unknown order to amend")?;
                    // A leg attached to its entry carries the entry's size; a resize would be dropped.
                    let attached =
                        matches!(order.kind, OrderType::StopLoss | OrderType::TakeProfit)
                            && self
                                .account
                                .sources
                                .get(&id)
                                .is_some_and(|s| s.tpsl_id.is_empty() && !s.order_id.is_empty());
                    if attached && amount.is_some() {
                        return Err("BloFin attached stop size follows its entry".into());
                    }
                    if let Some(steps) = self.native_amend(cx, order, price, amount)? {
                        job.terminal_amend_source =
                            self.account.sources.get(&id).cloned().map(Box::new);
                        job.steps.extend(steps);
                        return Ok(job);
                    }
                    if matches!(order.kind, OrderType::StopLoss | OrderType::TakeProfit) {
                        job.replacing_stop =
                            Some((id.clone(), order.symbol.clone(), order.side, order.kind));
                    } else {
                        job.replacing_order = Some((id.clone(), order.symbol.clone()));
                    }
                    let mut rows = self.replacement(cx, order, price, amount)?;
                    let real = id.split("__").next().unwrap_or(&id);
                    // Preserve every other protection on a shared native target.
                    for sibling in cx.store.orders().iter().filter(|o| {
                        !matches!(o.status, OrderStatus::Closed | OrderStatus::Canceled)
                            && o.id != id
                            && o.id.split("__").next() == Some(real)
                            && matches!(o.kind, OrderType::StopLoss | OrderType::TakeProfit)
                    }) {
                        for (family, p, _) in &mut rows {
                            if *family == 0 || *family == 2 {
                                let protection = if *family == 2 {
                                    if p.attach_algo_orders.is_empty() {
                                        p.attach_algo_orders.push(Protection::default());
                                    }
                                    &mut p.attach_algo_orders[0]
                                } else {
                                    &mut p.protection
                                };
                                protection
                                    .merge_leg(sibling, self.account.sources.get(&sibling.id));
                                if *family == 0 {
                                    p.attach_algo_orders = vec![p.protection.clone()];
                                }
                            } else if sibling.kind != order.kind {
                                p.protection
                                    .merge_leg(sibling, self.account.sources.get(&sibling.id));
                            }
                        }
                    }
                    Self::add_cancels(&mut job, self.cancel_targets(cx, &[id])?);
                    self.add_placements(&mut job, rows)?;
                    self.guard_replacement(cx, &mut job, order, price)?;
                }
                Command::SetLeverage {
                    symbol, leverage, ..
                } => {
                    positive(leverage, "leverage")?;
                    let market = cx.store.market(&symbol).ok_or("Unknown leverage market")?;
                    let leverage = num::clamp_leverage(
                        leverage,
                        market.limits.leverage.min,
                        market.limits.leverage.max,
                    )?;
                    let mode = self.account.margin.unwrap();
                    #[derive(Serialize)]
                    #[serde(rename_all = "camelCase")]
                    struct Leverage<'a> {
                        inst_id: &'a str,
                        leverage: String,
                        margin_mode: &'static str,
                        #[serde(skip_serializing_if = "Option::is_none")]
                        position_side: Option<&'static str>,
                    }
                    let sides = if mode == MarginType::Isolated && cx.store.hedged() {
                        vec![Some("long"), Some("short")]
                    } else {
                        vec![None]
                    };
                    job.join = sides.len() == 2;
                    for side in sides {
                        job.steps.push_back(Step {
                            restore_target: None,
                            restore_ready: false,
                            survivor_only: false,
                            write_index: None,
                            placement: None,
                            receipts: Vec::new(),
                            orders: Vec::new(),
                            path: "/api/v1/account/set-leverage",
                            body: serde_json::to_string(&Leverage {
                                inst_id: &market.id,
                                leverage: num::format(leverage),
                                margin_mode: margin(mode),
                                position_side: side,
                            })
                            .unwrap(),
                            effect: Effect::Setting,
                            delay: 0.0,
                        });
                    }
                    job.commit = Commit::Leverage { symbol, leverage };
                }
                Command::SetMarginType { isolated, .. } => {
                    let mode = if isolated {
                        MarginType::Isolated
                    } else {
                        MarginType::Cross
                    };
                    job.steps.push_back(Step {
                        restore_target: None,
                        restore_ready: false,
                        survivor_only: false,
                        write_index: None,
                        placement: None,
                        receipts: Vec::new(),
                        orders: Vec::new(),
                        path: "/api/v1/account/set-margin-mode",
                        body: format!("{{\"marginMode\":\"{}\"}}", margin(mode)),
                        effect: Effect::Setting,
                        delay: 0.0,
                    });
                    job.commit = Commit::Margin(mode);
                }
                Command::SetPositionMode { hedged, .. } => {
                    job.steps.push_back(Step {
                        restore_target: None,
                        restore_ready: false,
                        survivor_only: false,
                        write_index: None,
                        placement: None,
                        receipts: Vec::new(),
                        orders: Vec::new(),
                        path: "/api/v1/account/set-position-mode",
                        body: format!(
                            "{{\"positionMode\":\"{}\"}}",
                            if hedged {
                                "long_short_mode"
                            } else {
                                "net_mode"
                            }
                        ),
                        effect: Effect::Setting,
                        delay: 0.0,
                    });
                    job.commit = Commit::Mode(hedged);
                }
                _ => unreachable!(),
            }
            Ok(job)
        })();
        (command_id, plan)
    }
    /// Plans against the current Store, then admits the first call.
    fn start_job(&mut self, cx: &mut Cx<'_, Pending>, preflight: Preflight, command: Command) {
        let mut job = match self.plan_trade(cx, command).1 {
            Ok(job) => job,
            Err(error) => {
                let _ =
                    cx.fail_preflight(&preflight, not_sent(error).kind(ErrorKind::InvalidInput));
                return self.next_job(cx);
            }
        };
        if !job.kept_protection.is_empty()
            && job.steps.len() + job.amend_fallback.len() > RESTORE_CALL_LIMIT
        {
            let error =
                not_sent("BloFin protective cancel batch exceeds bounded restoration capacity");
            let _ = cx.fail_preflight(&preflight, error);
            return self.next_job(cx);
        }
        job.prepare_writes();
        if matches!(job.commit, Commit::Margin(_))
            && (cx.store.positions().iter().any(|p| p.contracts > 0.0)
                || cx
                    .store
                    .orders()
                    .iter()
                    .any(|o| o.status == OrderStatus::Open))
        {
            cx.notice(
                Level::Error,
                code::SETTING_CAUTION,
                "Changing margin type with open positions / orders is allowed but can cause unexpected behavior. Symbols with open positions will remain synced to previous mode until position is closed.",
            );
        }
        if job.steps.is_empty() {
            let _ = cx.done_empty_plan(&preflight, "[]".into());
            return self.next_job(cx);
        }
        let active = Active {
            preflight,
            plan: None,
            job,
        };
        self.drive(cx, active, At::Entry);
    }
    /// Advances the active job from `at`: abort on execution progress, admit
    /// or continue the next call, or settle.
    fn drive(&mut self, cx: &mut Cx<'_, Pending>, mut active: Active, at: At<'_>) {
        let current = match &at {
            At::Data(slot, context) => Some((*slot, *context)),
            _ => None,
        };
        let Some(step) = active.job.steps.pop_front() else {
            return self.finish(cx, active, current);
        };
        if step.restore_target.is_none()
            && matches!(step.effect, Effect::Place { .. } | Effect::Verify(_))
            && active
                .job
                .replacement_targets
                .iter()
                .any(|target| self.replacement_progress(cx.store, target))
        {
            let error = VenueError::new("BloFin replacement aborted after execution progress");
            return self.end(cx, active, current, error);
        }
        let next = serial(&step);
        let slot = match at {
            At::Entry => {
                let Some((credential, _)) = self.trade_identity(CredentialRole::Mutation) else {
                    return self.end(
                        cx,
                        active,
                        None,
                        not_sent("BloFin requires API credentials"),
                    );
                };
                let policy = SerialPolicy {
                    credential: Some(credential),
                    pacing: None,
                    refusals_complete: true,
                };
                match cx.admit_serial_plan(&active.preflight, next, policy) {
                    Ok((plan, slot)) => {
                        active.plan = Some(plan);
                        slot
                    }
                    Err(reason) => {
                        let error = not_sent(reason.venue_error().message);
                        return self.end(cx, active, None, error);
                    }
                }
            }
            At::Data(slot, context) => {
                let plan = active.plan.clone().expect("live Plan");
                match cx.continue_serial_plan(&plan, slot, context, next) {
                    Ok(slot) => slot,
                    Err(reason) => {
                        let error = VenueError::new(reason.venue_error().message);
                        return self.end(cx, active, current, error);
                    }
                }
            }
            At::Ready(slot) => slot,
        };
        self.issue(cx, active, slot, step);
    }
    /// Queues one Plan call, applying native optimistic status after admission
    /// and before release.
    fn issue(&mut self, cx: &mut Cx<'_, Pending>, mut active: Active, slot: Slot, step: Step) {
        let effect_write = if !step.read() && step.placement.is_none() {
            Some(Self::plan_effect(&step))
        } else {
            None
        };
        let write_index = if step.survivor_only {
            active.job.settle_write(
                step.write_index,
                vec![ElementResult::NotSent {
                    error: Some(Box::new(not_sent(
                        "BloFin omitted the requested addition from the protection restore",
                    ))),
                }],
            );
            None
        } else {
            step.write_index
        };
        if let Some(index) = write_index {
            let count = step.element_count();
            active.job.pending_write = Some((index, count));
            if let Some(writes) = &mut active.job.writes {
                for offset in 0..count {
                    let recorded = writes.record(
                        index + offset,
                        ElementResult::Unknown {
                            error: Box::new(unknown("Write dispatched; awaiting outcome")),
                        },
                    );
                    debug_assert!(recorded.is_ok(), "BloFin reporting index missing");
                }
            }
        }
        let plan = active.plan.clone().expect("admitted Plan");
        let narrowed = matches!(
            (active.job.intent, step.intent()),
            (Intent::Place, Intent::Cancel) | (Intent::Amend, Intent::Place)
        );
        let context = if narrowed {
            cx.plan_leg_context_with_intent(&plan, &slot, step.intent())
        } else {
            cx.plan_leg_context(&plan, &slot)
        };
        let context = match context {
            Ok(context) => context,
            Err(reason) => {
                let error = not_sent(reason.venue_error().message);
                return self.end(cx, active, None, error);
            }
        };
        if let Effect::Cancel(targets) = &step.effect
            && active.job.kept_protection.iter().any(|guard| {
                targets.iter().any(|target| {
                    target.family == 1
                        && target.id == guard.source.tpsl_id
                        && target.inst_id == guard.source.inst_id
                })
            })
            && let Err(reason) = cx.reserve_cancel_restore_evidence(&context, RESTORE_CALL_LIMIT)
        {
            return self.end(cx, active, None, not_sent(reason.venue_error().message));
        }
        let role = if step.read() {
            CredentialRole::Read { scope: None }
        } else {
            CredentialRole::Mutation
        };
        let Some((_, identity)) = self.trade_identity(role) else {
            return self.end(
                cx,
                active,
                None,
                not_sent("BloFin requires API credentials"),
            );
        };
        // A 408 or 5xx on a put-back is sealed before this venue sees it:
        // say what is unknown rather than repeat the replacement's refusal.
        if active.job.restoring && matches!(step.effect, Effect::Place { .. }) {
            let what = active
                .job
                .replacing_stop
                .as_ref()
                .map(|(_, symbol, ..)| format!("{symbol} stop"))
                .or_else(|| {
                    active
                        .job
                        .replacing_order
                        .as_ref()
                        .map(|(_, symbol)| format!("{symbol} order"))
                })
                .unwrap_or_else(|| "order".into());
            let words = format!(
                "Your replacement {what} was declined, and restoring the original wasn’t confirmed. Check your open orders before adding protection."
            );
            let _ = cx.present_plan_failure(&plan, words);
        }
        match &step.effect {
            Effect::Place { .. } => {
                cx.store.invalidate_order_snapshots();
                for order in &step.orders {
                    cx.store.upsert_order(order.clone());
                    active.job.creating.push(order.id.clone());
                }
            }
            Effect::Cancel(targets) => {
                cx.store.invalidate_order_snapshots();
                for id in targets.iter().flat_map(|t| &t.store_ids) {
                    cx.store.set_order_status(id, OrderStatus::Canceling);
                    active.job.canceling.push(id.clone());
                }
            }
            Effect::AmendTpsl
            | Effect::NativeAmend { .. }
            | Effect::VerifyTpsl { .. }
            | Effect::VerifyAmend(_)
            | Effect::Verify(_)
            | Effect::Setting => {}
        }
        let (method, path) = if let Effect::Verify(target) = &step.effect {
            (
                Method::Get,
                format!(
                    "{}?instId={}&orderId={}",
                    step.path, target.inst_id, target.id
                ),
            )
        } else if let Effect::VerifyAmend(check) = &step.effect {
            (
                Method::Get,
                format!(
                    "{}?instId={}&{}={}",
                    step.path, check.inst_id, check.key.0, check.key.1
                ),
            )
        } else if let Effect::VerifyTpsl {
            inst_id, tpsl_id, ..
        } = &step.effect
        {
            (
                Method::Get,
                format!("{}?instId={inst_id}&tpslId={tpsl_id}", step.path),
            )
        } else {
            (Method::Post, step.path.to_owned())
        };
        let body = (method == Method::Post).then(|| step.body.clone());
        let recipe = crate::dispatch_signing::Http::new(
            identity,
            self.options.testnet,
            method,
            path.clone(),
            body.clone(),
        );
        cx.command_progress(active.job.command, step.receipts.clone());
        let url = format!("{}{}", self.host(), path);
        let cancel_clients = match &step.effect {
            Effect::Cancel(targets) => targets
                .iter()
                .flat_map(|target| &target.store_ids)
                .filter_map(|id| {
                    let order = cx.store.order(id).or_else(|| cx.store.lost_order(id))?;
                    Some((id.clone(), order.client_order_id.clone()))
                })
                .collect(),
            _ => HashMap::new(),
        };
        active.job.active_restore = step
            .restore_target
            .as_deref()
            .map(|target| (target.inst_id.clone(), target.id.clone()));
        active.job.report.issued = None;
        let request = Request {
            command: active.job.command,
            slot,
            context: context.clone(),
            step,
            write_index,
            effect_write,
            cancel_clients,
        };
        self.trading.active = Some(active);
        let issued = cx.request_signed_managed(
            context,
            None,
            method,
            url,
            body,
            Box::new(recipe),
            Pending::Trade(Box::new(request)),
        );
        match issued {
            Ok(request) => {
                if let Some(active) = &mut self.trading.active {
                    active.job.report.issued = Some(request);
                }
            }
            Err((Pending::Trade(request), reason)) => {
                self.trade_call_failed(cx, *request, reason.venue_error(), false);
            }
            Err(_) => {}
        }
    }
    /// Restores the job's optimistic rows: Creating removed, Canceling reopened.
    fn cleanup_job(&mut self, cx: &mut Cx<'_, Pending>, job: &Job) {
        let ids: Vec<_> = job.creating.iter().map(String::as_str).collect();
        cx.store.remove_orders(&ids);
        for id in &job.canceling {
            if cx
                .store
                .order(id)
                .is_some_and(|o| o.status == OrderStatus::Canceling)
            {
                cx.store.set_order_status(id, OrderStatus::Open);
            }
        }
    }
    /// Fails the job under its owner (the journal projects the outcome), then
    /// wakes the next queued command.
    fn end(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        mut active: Active,
        current: Option<(&Slot, &Context)>,
        error: VenueError,
    ) {
        let unknown = !definite_refusal(&error);
        let mut error = error;
        if active.job.restoring {
            error.protection =
                (!unknown).then_some(safe_cex_engine::error::Protection::Unprotected);
            error.presents = true;
        }
        let error = active.job.failure(cx, error);
        self.cleanup_job(cx, &active.job);
        match &active.plan {
            None => {
                let failed = cx.fail_preflight(&active.preflight, error);
                debug_assert!(failed.is_ok(), "Preflight terminal stranded");
            }
            Some(plan) => {
                if let Some((slot, context)) = current {
                    let finished = cx.finish_plan_call(plan, slot, context);
                    debug_assert!(finished.is_ok(), "Plan call seal stranded");
                }
                // Its row ended only because the cancel landed: nothing replaced it.
                let order_gone = active
                    .job
                    .replacing_order
                    .as_ref()
                    .filter(|(id, _)| {
                        active.job.ids.is_empty()
                            && cx
                                .store
                                .order(id)
                                .is_none_or(|order| order.status == OrderStatus::Canceled)
                    })
                    .map(|(_, symbol)| safe_cex_engine::error::order_gone_text(symbol, unknown));
                let stop_gone = active
                    .job
                    .replacing_stop
                    .as_ref()
                    .filter(|(id, ..)| {
                        active.job.ids.is_empty()
                            && cx
                                .store
                                .order(id)
                                .is_none_or(|order| order.status == OrderStatus::Canceled)
                    })
                    .map(|(_, symbol, side, kind)| {
                        safe_cex_engine::error::stop_gone_text(symbol, *side, *kind, unknown)
                    })
                    .or(order_gone);
                let failed = match &stop_gone {
                    Some(note) => cx.fail_plan_noted(plan, error, note),
                    None => cx.fail_plan(plan, error),
                };
                debug_assert!(failed.is_ok(), "Plan terminal stranded");
                if active.job.join {
                    self.refresh_account(cx);
                }
            }
        }
        self.next_job(cx);
    }
    fn finish(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        mut active: Active,
        current: Option<(&Slot, &Context)>,
    ) {
        if let Some(error) = active.job.restore_error.take() {
            return self.end(cx, active, current, *error);
        }
        // A final Unknown needs the venue's indexed failure terminal; done_plan
        // would otherwise seal directly without its logical outcome rows.
        if active.job.has_unknown() {
            return self.end(
                cx,
                active,
                current,
                unknown("BloFin job ended without its call"),
            );
        }
        self.cleanup_job(cx, &active.job);
        let plan = active.plan.as_ref().expect("a job with calls has a Plan");
        if let Some((slot, context)) = current {
            let finished = cx.finish_plan_call(plan, slot, context);
            // An accepted ID over the engine's field budget leaves the call
            // unsealable (State); the Plan terminal below seals it Unknown.
            debug_assert!(
                matches!(
                    finished,
                    Ok(()) | Err(safe_cex_engine::request_context::Error::State)
                ),
                "Plan call seal stranded"
            );
        }
        if active.job.restoring {
            let what = active
                .job
                .replacing_stop
                .as_ref()
                .map(|(_, symbol, ..)| format!("{symbol} stop"))
                .or_else(|| {
                    active
                        .job
                        .replacing_order
                        .as_ref()
                        .map(|(_, symbol)| format!("{symbol} order"))
                })
                .unwrap_or_else(|| "order".into());
            let mut error = VenueError::new(format!(
                "Your {what} is unchanged: its replacement was refused, so the original was put back as a new order"
            ));
            error.protection = Some(safe_cex_engine::error::Protection::Restored);
            error.presents = true;
            if let Some(guard) = &active.job.guard {
                let old = guard.parent.as_ref().unwrap_or(&guard.order).clone();
                if self.trading.restored.len() >= RESTORED_KEPT {
                    self.trading.restored.pop_front();
                }
                self.trading
                    .restored
                    .push_back((old, std::mem::take(&mut active.job.put_back_targets)));
            }
            let error = error.partial_ids(&active.job.ids);
            let error = active.job.failure(cx, error);
            let failed = cx.fail_plan(plan, error);
            debug_assert!(failed.is_ok(), "Plan terminal stranded");
            return self.next_job(cx);
        }
        let ids = serde_json::to_string(&active.job.ids).expect("order ids");
        if cx.done_plan(plan, ids).is_ok() {
            self.commit(cx, &active.job.commit);
        } else {
            let error = active
                .job
                .failure(cx, VenueError::new("BloFin job ended without its call"));
            let failed = cx.fail_plan(plan, error);
            debug_assert!(failed.is_ok(), "Plan terminal stranded");
        }
        self.next_job(cx);
    }
    /// Frame-fed: keep a confirmed margin mode over stale source frames until
    /// the source reports it (`safe_cex_engine::setting_holds`).
    pub(crate) fn hold_margin_over_source(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        ours: Option<MarginType>,
    ) {
        if !cx.setting_held(&margin_hold()) {
            return;
        }
        if self.account.margin == ours {
            cx.release_setting(&margin_hold());
        } else {
            self.account.margin = ours;
        }
    }
    /// Frame-fed: a held margin mode outlasts the source's per-symbol settings.
    pub(crate) fn reapply_held_margin(&mut self, cx: &mut Cx<'_, Pending>) {
        if let Some(mode) = self
            .account
            .margin
            .filter(|_| cx.setting_held(&margin_hold()))
        {
            margin_on_flat_symbols(cx, mode);
        }
    }
    /// Commit effects apply only after a successful terminal.
    fn commit(&mut self, cx: &mut Cx<'_, Pending>, commit: &Commit) {
        match commit {
            Commit::None => {}
            Commit::Leverage { symbol, leverage } => {
                self.account.settings_revision += 1;
                self.account.positions_revision += 1;
                cx.store.update_setting(symbol, |s| {
                    s.leverage = *leverage;
                    s.buy_leverage = Some(*leverage);
                    s.sell_leverage = Some(*leverage);
                });
                cx.store.update_positions(|p| {
                    if p.symbol == *symbol {
                        p.leverage = *leverage;
                    }
                });
                cx.hold_setting(SettingKey::Leverage(symbol.clone()));
            }
            Commit::Margin(mode) => {
                self.account.settings_revision += 1;
                self.account.positions_revision += 1;
                self.account.margin = Some(*mode);
                margin_on_flat_symbols(cx, *mode);
                cx.hold_setting(margin_hold());
                self.refresh_account(cx);
            }
            Commit::Mode(hedged) => {
                self.account.settings_revision += 1;
                self.account.positions_revision += 1;
                cx.store.set_hedged(*hedged);
                cx.hold_setting(SettingKey::Hedged);
            }
        }
    }
    /// The active job ended: wake the oldest queued Preflight (FIFO).
    fn next_job(&mut self, cx: &mut Cx<'_, Pending>) {
        while self.trading.active.is_none()
            && let Some(queued) = self.trading.queue.front()
        {
            let Err(reason) = cx.request_preflight_ready(&queued.preflight) else {
                return;
            };
            // A front that cannot wake must not stall the FIFO.
            let queued = self.trading.queue.pop_front().expect("queued front");
            let _ = cx.fail_preflight(&queued.preflight, not_sent(reason.venue_error().message));
        }
    }
    pub(crate) fn trading_preflight_ready(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        preflight: &Preflight,
    ) {
        let front = self.trading.active.is_none()
            && self
                .trading
                .queue
                .front()
                .is_some_and(|queued| queued.preflight.owner() == preflight.owner());
        if !front {
            // Woken out of turn: park again, still in FIFO order.
            let _ = cx.park_preflight(preflight);
            return;
        }
        let queued = self.trading.queue.pop_front().expect("queued front");
        if queued.deadline.is_some_and(|deadline| cx.now >= deadline) {
            let error = safe_cex_engine::request_context::Error::TimedOut
                .venue_error()
                .outcome(Outcome::NotSent);
            let _ = cx.fail_preflight(&queued.preflight, error);
            return self.next_job(cx);
        }
        self.start_job(cx, queued.preflight, queued.command);
    }
    /// A native pause ended: issue the next call on the slot it handed back.
    pub(crate) fn trading_plan_ready(&mut self, cx: &mut Cx<'_, Pending>, plan: &Plan) {
        let Some(active) = self.trading.active.take() else {
            return;
        };
        let slot = active
            .plan
            .as_ref()
            .filter(|own| own.owner() == plan.owner())
            .and_then(|_| cx.plan_slots(plan).ok())
            .and_then(|slots| slots.into_iter().next());
        match slot {
            Some(slot) => self.drive(cx, active, At::Ready(slot)),
            None => self.trading.active = Some(active),
        }
    }
    /// The engine retired a trading owner itself: forget it, keep an active
    /// job for restoration, and name the queued Preflight to wake.
    pub(crate) fn trading_retired(&mut self, owner: &HttpOwnerRetirement) -> Option<Preflight> {
        self.trading
            .queue
            .retain(|queued| !owner.matches_preflight(&queued.preflight));
        if self
            .trading
            .active
            .as_ref()
            .is_some_and(|active| owner.matches_preflight(&active.preflight))
        {
            let active = self.trading.active.take().expect("retired job");
            self.trading.retired = Some(active.job);
        }
        if self.trading.active.is_some() {
            return None;
        }
        self.trading
            .queue
            .front()
            .map(|queued| queued.preflight.clone())
    }
    /// Native restore and reconcile for a job the engine sealed as Unknown.
    pub(crate) fn settle_retired_trade(&mut self, cx: &mut Cx<'_, Pending>) {
        if let Some(join) = self.restore_retired(cx) {
            self.refresh_retired(cx, join);
        }
    }
    pub(crate) fn reconcile_retired_trade(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.restore_retired(cx) == Some(true) {
            self.refresh_account(cx);
        }
    }
    /// The I/O-free half of the settle. `Some(join)` when a refresh is owed.
    fn restore_retired(&mut self, cx: &mut Cx<'_, Pending>) -> Option<bool> {
        let job = self.trading.retired.take()?;
        if job.unproven_notice_owed {
            unknown_event(cx, job.command, &unknown("").message);
        }
        self.cleanup_job(cx, &job);
        cx.store.invalidate_order_snapshots();
        Some(job.join)
    }
    /// A half-applied hedged join refreshes the account, as native's join did.
    fn refresh_retired(&mut self, cx: &mut Cx<'_, Pending>, join: bool) {
        self.reconcile_orders(cx);
        if join {
            self.refresh_account(cx);
        }
    }
    /// A call failed before or after release; a released write is Unknown.
    pub(crate) fn trade_call_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        mut error: VenueError,
        released: bool,
    ) {
        let Some(mut active) = self.trading.active.take() else {
            return;
        };
        let Some(plan) = active
            .plan
            .clone()
            .filter(|_| active.job.command == request.command)
        else {
            self.trading.active = Some(active);
            return;
        };
        if !request.step.read() {
            if !released {
                error.outcome = Some(Outcome::NotSent);
            }
            if released {
                // The engine seals and reports this released call's loss.
                active.job.report.engine_owned();
                error.outcome = Some(Outcome::Unknown);
                if request.step.is_place() {
                    cx.store.invalidate_order_snapshots();
                }
            }
            if let Some(target) = request.step.restore_target.as_deref() {
                active.job.active_restore = None;
                if released {
                    active.job.unrestored.insert(
                        (target.inst_id.clone(), target.id.clone()),
                        Outcome::Unknown,
                    );
                }
                if let Some((index, count)) = active.job.pending_write {
                    let result = if released {
                        ElementResult::Unknown {
                            error: Box::new(error.clone()),
                        }
                    } else {
                        ElementResult::NotSent {
                            error: Some(Box::new(error.clone())),
                        }
                    };
                    active.job.settle_write(Some(index), vec![result; count]);
                }
                if !cx.independent_write_expired(request.context.owner())
                    && active.job.keep_owed_restores(error.clone())
                {
                    return self.drive(cx, active, At::Data(&request.slot, &request.context));
                }
                if let Some(prior) = active.job.restore_error.take() {
                    error = *prior;
                }
            }
            let _ = cx.finish_plan_failed_call(&plan, &request.slot, &request.context);
        }
        self.end(cx, active, None, error);
    }
    pub(crate) fn trade_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        response: Response<'_>,
    ) {
        let Some(mut active) = self.trading.active.take() else {
            return;
        };
        let delivered = active.job.command == request.command
            && active
                .plan
                .as_ref()
                .is_some_and(|plan| cx.validate_plan_delivery(plan, &request.context).is_ok());
        if !delivered {
            self.trading.active = Some(active);
            return;
        }
        let current = Some((&request.slot, &request.context));
        if let Effect::Verify(target) = &request.step.effect {
            let read = verify_read(&response, target);
            if read == VerifyRead::Cancelled {
                return self.drive(cx, active, At::Data(&request.slot, &request.context));
            }
            // A cancel BloFin has not finished yet is read again; a fill is final.
            if read == VerifyRead::Pending && active.job.verify_reads + 1 < VERIFY_READS {
                active.job.verify_reads += 1;
                active.job.steps.push_front(Step {
                    restore_target: None,
                    restore_ready: false,
                    survivor_only: false,
                    write_index: None,
                    placement: None,
                    receipts: Vec::new(),
                    orders: Vec::new(),
                    path: request.step.path,
                    body: String::new(),
                    effect: Effect::Verify(target.clone()),
                    delay: 0.0,
                });
                let plan = active.plan.clone().expect("live Plan");
                let next = serial(active.job.steps.front().expect("the re-read"));
                return match cx.continue_serial_plan_after(
                    &plan,
                    &request.slot,
                    &request.context,
                    VERIFY_PAUSE_MS,
                    next,
                ) {
                    Ok(()) => self.trading.active = Some(active),
                    Err(reason) => {
                        let error = VenueError::new(reason.venue_error().message);
                        self.end(cx, active, current, error)
                    }
                };
            }
            let error = VenueError::new("BloFin replacement final order verification failed");
            return self.end(cx, active, current, error);
        }
        if let Effect::VerifyAmend(check) = &request.step.effect {
            let family = match check.key.0 {
                "tpslId" => 1,
                "algoId" => 2,
                _ => 0,
            };
            let ended = |id| self.account.terminal_contains(&check.inst_id, family, id);
            let ended_on_stream =
                ended(&check.key.1) || check.rows.iter().any(|row| ended(&row.id));
            let algo_alias = if check.algo_alias.is_empty() && check.key.0 == "tpslId" {
                self.account
                    .sources
                    .values()
                    .find(|source| check.names_source(source) && !source.algo_id.is_empty())
                    .or(active.job.terminal_amend_source.as_deref())
                    .map_or("", |source| &source.algo_id)
            } else {
                check.algo_alias.as_str()
            };
            let caller_changed =
                check
                    .rows
                    .iter()
                    .map(|row| row.id.as_str())
                    .chain(std::iter::once(check.order_id.as_str()))
                    .chain(self.account.sources.iter().filter_map(|(id, source)| {
                        check.names_source(source).then_some(id.as_str())
                    }))
                    .any(|id| {
                        cx.store
                            .order(id)
                            .or_else(|| cx.store.lost_order(id))
                            .is_some_and(|order| order.client_order_id != check.caller)
                    });
            let readback = if caller_changed {
                Err(ReadBackFault::Differs(
                    "the order caller changed after dispatch".into(),
                ))
            } else {
                verify_amend(&response, check, ended_on_stream, algo_alias)
            };
            // BloFin reports an amend's result on its orders channel (`amendResult`), so a
            // read straight after the ack can predate the edit (Sentry ETG): read it again.
            let again = !matches!(
                &readback,
                Ok(_) | Err(ReadBackFault::Ended(_) | ReadBackFault::Filled(_))
            ) && active.job.amend_reads + 1 < VERIFY_READS;
            // A tpsl order that triggered or was cancelled after the edit leaves the
            // pending list; its history shows which, and the edit (Sentry F97).
            let history = matches!(&readback, Err(ReadBackFault::Unlisted(_)))
                && request.step.path == TPSL_PENDING;
            if again || history {
                let mut step = request.step;
                if again {
                    active.job.amend_reads += 1;
                } else {
                    step.path = TPSL_HISTORY;
                }
                let next = serial(&step);
                active.job.steps.push_front(step);
                let plan = active.plan.clone().expect("live Plan");
                return match cx.continue_serial_plan_after(
                    &plan,
                    &request.slot,
                    &request.context,
                    VERIFY_PAUSE_MS,
                    next,
                ) {
                    Ok(()) => self.trading.active = Some(active),
                    Err(reason) => {
                        let error = VenueError::new(reason.venue_error().message);
                        self.end(cx, active, current, error)
                    }
                };
            }
            let readback = readback.and_then(|(references, terminal_proof)| {
                if self.newer_amend_reference_conflict(
                    check,
                    references,
                    active.job.terminal_amend_source.as_deref(),
                ) {
                    return Err(ReadBackFault::Differs(
                        "a newer order update reports a different protection trigger source".into(),
                    ));
                }
                if !terminal_proof && !self.apply_proven_amend(cx, check, references) {
                    return Err(ReadBackFault::Differs(
                        "the local order changed after the edit was sent".into(),
                    ));
                }
                Ok(terminal_proof)
            });
            return match readback {
                Ok(terminal_proof) => {
                    if terminal_proof {
                        self.publish_terminal_amend(cx, check, &active.job.terminal_amend_rows);
                    }
                    if terminal_proof || request.step.path == TPSL_HISTORY {
                        self.reconcile_orders(cx);
                    }
                    // A DELEGATED receipt settles an ID-less ordinary amend as Unknown (TEAL-215).
                    active.job.ids.push(check.order_id.clone());
                    self.drive(cx, active, At::Data(&request.slot, &request.context))
                }
                Err(fault) => {
                    self.reconcile_orders(cx);
                    // The journal holds the accepted write, so the outcome is never
                    // NotSent or Rejected; the kind says what the read showed: no order,
                    // one that reads otherwise, or a fill that beat the edit.
                    let error = match fault {
                        ReadBackFault::Unread(why) => VenueError::new(format!(
                            "BloFin accepted the {} edit, but it could not be read back ({why}). Check Open Orders",
                            check.symbol
                        ))
                        .kind(ErrorKind::VenueUnavailable),
                        ReadBackFault::Ended(state) => VenueError::new(format!(
                            "BloFin accepted the {} edit, but the order is no longer open (BloFin reads it {state}). Check Open Orders",
                            check.symbol
                        ))
                        .kind(ErrorKind::Internal),
                        // Nothing is open to check: the order filled as it was.
                        ReadBackFault::Filled(found) => VenueError::new(format!(
                            "Your {} filled before BloFin applied the edit; nothing was edited ({found})",
                            check.symbol
                        ))
                        .kind(ErrorKind::Rejected),
                        ReadBackFault::Differs(found) | ReadBackFault::Unlisted(found) => VenueError::new(format!(
                            "BloFin accepted the {} edit, but the order does not read as edited ({found}). Check Open Orders",
                            check.symbol
                        ))
                        .kind(ErrorKind::Internal),
                    };
                    self.end(cx, active, current, error)
                }
            };
        }
        if let Effect::VerifyTpsl {
            inst_id,
            tpsl_id,
            kept,
            survivor,
            caller,
            size,
        } = &request.step.effect
        {
            let keeping_sl = *kept == OrderType::StopLoss;
            let (kept_suffix, removed_suffix) = if keeping_sl {
                ("stop_loss", "take_profit")
            } else {
                ("take_profit", "stop_loss")
            };
            let kept_id = format!("{tpsl_id}__{kept_suffix}");
            let removed = format!("{tpsl_id}__{removed_suffix}");
            let survivor_is_live = live_tpsl_size(cx.store, &kept_id, *size, false);
            let same_caller = |id| {
                cx.store
                    .order(id)
                    .or_else(|| cx.store.lost_order(id))
                    .is_none_or(|order| order.client_order_id == *caller)
            };
            let confirmed = survivor_is_live
                && same_caller(&kept_id)
                && same_caller(&removed)
                && self
                    .account
                    .sources
                    .get_mut(&kept_id)
                    .is_some_and(|source| {
                        if !source.same_native_order(survivor)
                            || (!survivor.algo_id.is_empty() && source.algo_id != survivor.algo_id)
                            || !tpsl_confirms_removal(
                                &response,
                                source,
                                *kept,
                                *size,
                                caller.as_deref(),
                            )
                        {
                            return false;
                        }
                        if keeping_sl {
                            source.tp = 0.0;
                            source.tp_order_price = 0.0;
                            source.tp_type.clear();
                        } else {
                            source.sl = 0.0;
                            source.sl_order_price = 0.0;
                            source.sl_type.clear();
                        }
                        true
                    });
            if !confirmed {
                self.reconcile_orders(cx);
                return self.end(
                    cx,
                    active,
                    current,
                    VenueError::new("BloFin did not confirm the TP/SL edit; check Open Orders"),
                );
            }
            if let Some(source) = self
                .account
                .sources
                .get(&kept_id)
                .filter(|source| !source.order_id.is_empty())
                .cloned()
            {
                self.clear_linked_protection_leg(cx, &source, removed_suffix);
            }
            if self
                .account
                .sources
                .get(&removed)
                .is_some_and(|source| source.inst_id == *inst_id && source.tpsl_id == *tpsl_id)
            {
                self.remember_terminal(inst_id, 1, &removed);
                self.account.sources.remove(&removed);
                self.account.source_written.remove(&removed);
                cx.store.set_order_status(&removed, OrderStatus::Canceled);
            }
            active.job.amend_fallback.clear();
            return self.drive(cx, active, At::Data(&request.slot, &request.context));
        }
        let mut reconcile = false;
        let answer = self.write_answer(cx, &mut active.job, &request, &response, &mut reconcile);
        if let Some(target) = request.step.restore_target.as_deref() {
            active.job.active_restore = None;
            let key = (target.inst_id.clone(), target.id.clone());
            match &answer {
                Ok(()) => {
                    active.job.unrestored.remove(&key);
                }
                Err(error) if error.outcome == Some(Outcome::Unknown) => {
                    active.job.unrestored.insert(key, Outcome::Unknown);
                }
                _ => {}
            }
        }
        let owes_restores = active
            .job
            .steps
            .front()
            .is_some_and(|step| step.restore_ready);
        if owes_restores
            && request.step.intent() == Intent::Cancel
            && let Err(reason) =
                cx.plan_independent_cancel_restores(&request.context, RESTORE_CALL_LIMIT, 120_000)
        {
            return self.end(cx, active, current, reason.venue_error());
        }
        let answer = match answer {
            Err(error)
                if request.step.restore_target.is_some()
                    || (owes_restores && request.step.intent() == Intent::Cancel) =>
            {
                active.job.settle_pending_failure(&error);
                active.job.keep_owed_restores(error);
                Ok(())
            }
            answer => answer,
        };
        if let Err(error) = answer {
            if reconcile {
                self.reconcile_orders(cx);
            }
            if request.step.is_place() {
                cx.store.invalidate_order_snapshots();
            }
            // Only a definite refusal proves no replacement exists: put the original back once.
            if request.step.is_place()
                && !active.job.restoring
                && !active.job.restore.is_empty()
                && active.job.ids.is_empty()
                && definite_refusal(&error)
            {
                if let Some((index, count)) = active.job.pending_write.take() {
                    active.job.settle_write(
                        Some(index),
                        vec![
                            ElementResult::NotSent {
                                error: Some(Box::new(error.clone()))
                            };
                            count
                        ],
                    );
                }
                active.job.steps = std::mem::take(&mut active.job.restore);
                active.job.restoring = true;
                return self.drive(cx, active, At::Data(&request.slot, &request.context));
            }
            active.job.report.answered(response.status);
            return self.end(cx, active, current, error);
        }
        if active.job.has_unknown() {
            // An ignored native row: the journal's Unknown terminal reports this answer.
            active.job.report.answered(response.status);
        }
        // Native facts are recorded before the TS dispatch policy permits
        // another call, including an ignored row refusal.
        let delay = request.step.delay as u32;
        if delay > 0
            && let Some(next) = active.job.steps.front()
        {
            let plan = active.plan.clone().expect("live Plan");
            let next = serial(next);
            return match cx.continue_serial_plan_after(
                &plan,
                &request.slot,
                &request.context,
                delay,
                next,
            ) {
                Ok(()) => self.trading.active = Some(active),
                Err(reason) => {
                    let error = VenueError::new(reason.venue_error().message);
                    self.end(cx, active, current, error)
                }
            };
        }
        self.drive(cx, active, At::Data(&request.slot, &request.context))
    }
    /// Decodes one write answer, records its journal fact exactly once and
    /// applies native Store effects. `Err` ends the job; any requested account
    /// reconciliation is dispatched by the response handler after classification.
    fn write_answer(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        job: &mut Job,
        request: &Request,
        response: &Response<'_>,
        reconcile: &mut bool,
    ) -> Result<(), VenueError> {
        let context = &request.context;
        let parsed = serde_json::from_str::<Reply<'_>>(response.body);
        if !(200..300).contains(&response.status) {
            let detail = parsed.as_ref().ok().and_then(|reply| {
                failed_detail(
                    &reply.code,
                    &reply.msg,
                    reply.data.as_ref().map_or(&[], ResultRows::as_slice),
                    request.step.intent(),
                )
            });
            let native = detail.map(|(code, message)| native(code, message));
            let mut error = if let Effect::Setting = &request.step.effect {
                setting_failure(request.step.path, response.status, detail, false)
            } else {
                http_failure(response.status, response.body)
            };
            self.record_failed(cx, context, native, &mut error);
            return Err(error);
        }
        let reply = match parsed {
            Ok(reply) => reply,
            Err(_) => {
                let _ = cx.http_write_unproven(context, UNKNOWN_WRITE.to_owned());
                return Err(unknown(UNKNOWN_WRITE));
            }
        };
        let rows = reply.data.map(ResultRows::rows).unwrap_or_default();
        // Success and aggregate envelopes delegate to rows. An uncertain error
        // envelope makes the entire batch unproven before any row or Store effect.
        let effect = &request.step.effect;
        let is_batch_write = matches!(effect, Effect::Place { .. } | Effect::Cancel(_));
        let envelope = native(&reply.code, &reply.msg);
        let intent = request.step.intent();
        if is_batch_write
            && !matches!(&*reply.code, "0" | "1" | "2")
            && matches!(CODES.verdict(&envelope, intent), Verdict::Unknown(_))
        {
            let mut error = unknown(UNKNOWN_WRITE);
            self.record_failed(
                cx,
                context,
                Some(native(&reply.code, &reply.msg)),
                &mut error,
            );
            // The terminal Unknown path reports this once with the closed projection.
            return Err(error);
        }
        match &request.step.effect {
            Effect::Place {
                family,
                count,
                inst_id,
            } => {
                // Legacy TS:2248-2256 checks normal row messages, :2304 only
                // checks the TP/SL envelope, and :2045 checks trigger row codes/IDs.
                let restoring_protection = request.step.restore_target.is_some();
                let restoring = restoring_protection || job.restoring;
                let dispatch_failed = reply.code != "0"
                    || match family {
                        0 => rows.iter().any(ResultRow::normal_dispatch_failed),
                        1 => false,
                        _ => rows.iter().any(|row| {
                            (!row.code.is_empty() && row.code != "0") || row.algo_id.is_empty()
                        }),
                    };
                let multi_position = reply.code == MULTI_POSITION_CODE
                    || rows.iter().any(|row| row.code == MULTI_POSITION_CODE);
                let message = if multi_position {
                    MULTI_POSITION_MESSAGE.to_owned()
                } else {
                    format!("BloFin placement {}: {}", reply.code, reply.msg)
                };
                if rows.len() != *count {
                    if reply.code != "0" && rows.is_empty() {
                        let mut error = VenueError::new(message);
                        self.record_failed(
                            cx,
                            context,
                            Some(native(&reply.code, &reply.msg)),
                            &mut error,
                        );
                        if restoring_protection {
                            let result = if definite_refusal(&error) {
                                ElementResult::NotSent {
                                    error: Some(Box::new(error.clone())),
                                }
                            } else {
                                ElementResult::Unknown {
                                    error: Box::new(error.clone()),
                                }
                            };
                            job.settle_write(request.write_index, vec![result; *count]);
                        }
                        return Err(error);
                    }
                    let _ = cx.http_write_unproven(context, UNKNOWN_WRITE.to_owned());
                    return Err(unknown(UNKNOWN_WRITE));
                }
                let mut maybe_live = false;
                let mut items = Vec::with_capacity(rows.len());
                let mut results = Vec::with_capacity(rows.len());
                let mut seen = HashSet::new();
                let mut error = None;
                let mut unproven = false;
                for row in &rows {
                    let id = match family {
                        0 => &row.order_id,
                        1 => &row.tpsl_id,
                        _ => &row.algo_id,
                    };
                    // Only a non-zero row code refuses, and code 0 accepts whatever its
                    // text says. A cancel-only "gone" code or a code-less row with
                    // unexpected text proves nothing here.
                    let refused = !row.code.is_empty() && row.code != "0";
                    let gone = matches!(&*row.code, "1000" | "102068");
                    let odd = row.has_unproven_error();
                    let foreign = restoring
                        && ((!row.inst_id.is_empty() && row.inst_id != *inst_id)
                            || (!row.client_order_id.is_empty()
                                && !request
                                    .step
                                    .receipts
                                    .iter()
                                    .any(|receipt| receipt.identity == row.client_order_id)));

                    let receipts = &request.step.receipts;
                    let collides = restoring_protection
                        && self.listed_cancel_scopes(cx.store, id).any(
                            |(listed_family, market, order)| {
                                listed_family == 1
                                    && (market == inst_id
                                        || (row.inst_id.is_empty()
                                            && row.client_order_id.is_empty()))
                                    && !receipts.iter().any(|receipt| {
                                        order.client_order_id.as_deref() == Some(&receipt.identity)
                                    })
                            },
                        );
                    let put_back_collision = job.restoring
                        && !restoring_protection
                        && (self.listed_cancel_scopes(cx.store, id).any(
                            |(listed_family, market, order)| {
                                listed_family == *family
                                    && (market == inst_id || row.inst_id.is_empty())
                                    && !receipts.iter().any(|receipt| {
                                        order.client_order_id.as_deref() == Some(&receipt.identity)
                                    })
                            },
                        ) || self.trading.acknowledged.values().any(|target| {
                            target.id == *id
                                && target.family == *family
                                && (target.inst_id == *inst_id || row.inst_id.is_empty())
                                && !receipts.iter().any(|receipt| {
                                    target.caller.as_deref() == Some(&receipt.identity)
                                })
                        }));
                    let ambiguous_route = restoring_protection
                        && self.trading.acknowledged.values().any(|target| {
                            target.family == 1
                                && target.id == *id
                                && (target.inst_id == *inst_id
                                    || (row.inst_id.is_empty() && row.client_order_id.is_empty()))
                        });
                    if refused && !gone && !foreign {
                        items.push(BatchItem::Native(native(&row.code, row.message())));
                        results.push(failed_element(
                            cx,
                            context,
                            native(&row.code, row.message()),
                            row.message(),
                        ));
                        maybe_live |= outcome_unknown(&row.code, row.message());
                        error = Some(format!("BloFin placement rejected: {}", row.message()));
                    } else if foreign
                        || collides
                        || put_back_collision
                        || ambiguous_route
                        || (restoring
                            && (row.code != "0"
                                || !safe_cex_engine::request_context::write_identity_fits(id)
                                || id.chars().any(char::is_whitespace)
                                || job
                                    .restored_identities
                                    .contains(&(inst_id.clone(), id.to_string()))))
                        || refused
                        || id.is_empty()
                        || id == "0"
                        || !seen.insert(id.to_string())
                        || odd
                    {
                        unproven = true;
                        results.push(ElementResult::Unknown {
                            error: Box::new(unknown(format!(
                                "BloFin placement acknowledgement is unproven: {}",
                                row.message()
                            ))),
                        });
                        error = Some(format!("BloFin placement rejected: {}", row.message()));
                    } else {
                        items.push(BatchItem::Accepted(id));
                        results.push(ElementResult::Placed {
                            order_ids: vec![id.to_string()],
                        });
                    }
                }
                let refused = items
                    .iter()
                    .any(|item| matches!(item, BatchItem::Native(_)));
                if *count > 1 && rows.iter().any(|row| !row.client_order_id.is_empty()) {
                    let mut aligned = vec![None; *count];
                    for (row, result) in rows.iter().zip(results) {
                        let index = request
                            .step
                            .receipts
                            .iter()
                            .position(|receipt| receipt.identity == row.client_order_id);
                        if let Some(index) = index {
                            if aligned[index].is_some() {
                                aligned[index] = Some(ElementResult::Unknown {
                                    error: Box::new(unknown(
                                        "BloFin returned duplicate caller identities",
                                    )),
                                });
                                unproven = true;
                            } else {
                                aligned[index] = Some(result);
                            }
                        } else {
                            unproven = true;
                        }
                    }
                    results = aligned
                        .into_iter()
                        .map(|result| {
                            result.unwrap_or_else(|| {
                                unproven = true;
                                ElementResult::Unknown {
                                    error: Box::new(unknown(
                                        "BloFin did not correlate this placement acknowledgement",
                                    )),
                                }
                            })
                        })
                        .collect();
                }
                let mut accepted: Vec<_> = results
                    .iter()
                    .enumerate()
                    .filter_map(|(index, result)| {
                        let ElementResult::Placed { order_ids } = result else {
                            return None;
                        };
                        let caller = request
                            .step
                            .receipts
                            .get(index)
                            .map(|receipt| receipt.identity.clone());
                        let id = order_ids.first()?;
                        safe_cex_engine::request_context::write_identity_fits(id)
                            .then(|| (id.clone(), caller))
                    })
                    .collect();
                // A failed envelope over all-accepted rows is a contradiction.
                let contradiction = reply.code != "0" && !refused;
                unproven |= contradiction;
                if contradiction {
                    for result in &mut results {
                        *result = ElementResult::Unknown {
                            error: Box::new(unknown(message.clone())),
                        };
                    }
                }
                if contradiction || restoring && unproven {
                    accepted.clear();
                }
                let survivor_only = request.step.survivor_only;
                job.settle_write(request.write_index, results);
                if multi_position {
                    error = Some(MULTI_POSITION_MESSAGE.to_owned());
                }
                if unproven || maybe_live {
                    error = Some(UNKNOWN_WRITE.to_owned());
                }
                if unproven || maybe_live {
                    error = Some(unknown(error.clone().unwrap_or_else(|| message.clone())).message);
                }
                if unproven {
                    let message = error.clone().unwrap_or_else(|| message.clone());
                    let _ = cx.http_write_unproven(context, message);
                } else {
                    let message = error.clone().unwrap_or_default();
                    let _ = cx.http_write_batch(context, &CODES, *count, &items, message, None);
                }
                if !unproven {
                    let retained = cx.recorded_placement_ids(context).unwrap_or_default();
                    accepted.retain(|(id, _)| retained.contains(id));
                }
                for (id, caller) in accepted {
                    if restoring_protection {
                        job.restored_identities
                            .insert((inst_id.clone(), id.clone()));
                    }
                    let target = Target {
                        id: id.clone(),
                        inst_id: inst_id.clone(),
                        family: *family,
                        store_ids: vec![],
                        caller,
                        filled: 0.0,
                        filled_native: 0.0,
                    };
                    if job.restoring {
                        job.put_back_targets.push(target.clone());
                    }
                    if !unproven
                        && !self.listed_cancel_scopes(cx.store, &id).any(
                            |(listed_family, market, _)| {
                                listed_family == *family && market == inst_id
                            },
                        )
                    {
                        self.trading
                            .acknowledged
                            .insert((*family, inst_id.clone(), id.clone()), target);
                    }
                    if !survivor_only {
                        job.ids.push(id);
                    }
                }
                if !(dispatch_failed || restoring && (unproven || refused)) {
                    return Ok(());
                }
                let error = error.unwrap_or_else(|| {
                    rows.iter()
                        .find(|row| *family == 0 && row.normal_dispatch_failed())
                        .map_or(message, |row| {
                            format!("BloFin placement rejected: {}", row.message())
                        })
                });
                Err(if unproven || maybe_live {
                    unknown(error)
                } else {
                    VenueError::new(error)
                })
            }
            Effect::Cancel(targets) => {
                if reply.code != "0" && rows.is_empty() {
                    let message = format!("BloFin cancellation rejected: {}", reply.msg);
                    let mut error = VenueError::new(message);
                    self.record_failed(
                        cx,
                        context,
                        Some(native(&reply.code, &reply.msg)),
                        &mut error,
                    );
                    return Err(error);
                }
                let strict_tpsl = |target: &Target| {
                    target.family == 1
                        && job.kept_protection.iter().any(|guard| {
                            guard.source.tpsl_id == target.id
                                && guard.source.inst_id == target.inst_id
                        })
                };
                let guarded_chunk = targets.iter().any(strict_tpsl);
                // A definitive envelope cannot also prove an individual cancel.
                if !matches!(&*reply.code, "0" | "2") && rows.iter().any(|row| row.code == "0") {
                    let error = unknown("BloFin cancellation envelope contradicts a success row");
                    let _ = cx.http_write_unproven(context, error.message.clone());
                    job.settle_write(
                        request.write_index,
                        vec![
                            ElementResult::Unknown {
                                error: Box::new(error.clone())
                            };
                            targets.len()
                        ],
                    );
                    return Err(error);
                }
                let mut proof = HashSet::new();
                let mut matched: Vec<Option<&ResultRow<'_>>> = vec![None; targets.len()];
                let mut duplicate = vec![false; targets.len()];
                let mut unproven = rows.len() != targets.len();
                let mut error =
                    unproven.then(|| "BloFin cancellation response count mismatch".to_owned());
                let native_names = |row: &ResultRow<'_>, target: &Target| match target.family {
                    0 => row.order_id == target.id,
                    1 => {
                        row.tpsl_id == target.id
                            || (!strict_tpsl(target) && row.algo_id == target.id)
                    }
                    _ => row.algo_id == target.id,
                };
                let names = |row: &ResultRow<'_>, target: &Target| {
                    (row.inst_id.is_empty() || row.inst_id == target.inst_id)
                        && native_names(row, target)
                };
                for row in &rows {
                    // A gone trigger's one row answers with null identities.
                    let anonymous =
                        row.order_id.is_empty() && row.tpsl_id.is_empty() && row.algo_id.is_empty();
                    let found = if anonymous
                        && rows.len() == 1
                        && targets.len() == 1
                        && (row.inst_id.is_empty() || row.inst_id == targets[0].inst_id)
                        && (matches!(&*row.code, "1000" | "102068") || cancel_gone_text(row))
                    {
                        Some(0)
                    } else {
                        let mut candidates = targets
                            .iter()
                            .enumerate()
                            .filter(|(_, target)| names(row, target));
                        candidates
                            .next()
                            .and_then(|(index, _)| candidates.next().is_none().then_some(index))
                    };
                    match found {
                        None => {
                            for (index, target) in targets.iter().enumerate() {
                                if native_names(row, target) {
                                    duplicate[index] = true;
                                }
                            }
                            unproven = true;
                            error =
                                Some("BloFin cancellation returned an unrelated identity".into());
                        }
                        Some(index) if matched[index].is_some() => {
                            duplicate[index] = true;
                            unproven = true;
                            error =
                                Some("BloFin cancellation returned duplicate identities".into());
                        }
                        Some(index) => matched[index] = Some(row),
                    }
                }
                let mut replacement_already_gone = false;
                let mut items = Vec::with_capacity(targets.len());
                let mut results = Vec::with_capacity(targets.len());
                let effect_write = request
                    .effect_write
                    .as_ref()
                    .ok_or_else(|| unknown("BloFin cancellation lacks its effect description"))?;
                let mut maybe_live = false;
                for (index, (target, row)) in targets.iter().zip(&matched).enumerate() {
                    let row = row.filter(|row| {
                        !duplicate[index]
                            && (row.client_order_id.is_empty()
                                || target.caller.as_deref() == Some(&row.client_order_id)
                                || (!strict_tpsl(target) && target.caller.is_none()))
                            && (!strict_tpsl(target)
                                || (row.tpsl_id == target.id
                                    && !row.code.is_empty()
                                    && rows.iter().filter(|row| names(row, target)).count() == 1))
                    });
                    let Some(row) = row else {
                        items.push(BatchItem::Native(native(
                            "",
                            "Missing exact BloFin cancel acknowledgement",
                        )));
                        unproven = true;
                        results.push(ElementResult::Unknown {
                            error: Box::new(unknown("Missing BloFin cancel acknowledgement")),
                        });
                        continue;
                    };
                    // BloFin's tpsl and algo cancels answer code 500 with this text for an order
                    // already filled, triggered, canceled or missing; legacy counts it done too.
                    // Only under the documented code: the same text under an unlisted one stays unproven.
                    let gone_text = cancel_gone_text(row);
                    let gone = matches!(&*row.code, "1000" | "102068") || gone_text;
                    // Each row speaks for itself: code 2 is "partially succeeded".
                    let accepted = row.code == "0"
                        || (reply.code == "0" && row.code.is_empty() && !row.has_unproven_error());
                    if row.code == "0"
                        && let Some(guard) = job.kept_protection.iter().find(|guard| {
                            target.family == 1
                                && guard.source.tpsl_id == target.id
                                && guard.source.inst_id == target.inst_id
                        })
                    {
                        job.unrestored.insert(
                            (target.inst_id.clone(), target.id.clone()),
                            Outcome::NotSent,
                        );
                        let mut valid = true;
                        for step in job.steps.iter_mut().filter(|step| {
                            step.restore_target.as_deref().is_some_and(|planned| {
                                planned.family == target.family
                                    && planned.id == target.id
                                    && planned.inst_id == target.inst_id
                            })
                        }) {
                            match self.refresh_owed_protection(cx.store, guard, step) {
                                Ok(true) => {}
                                Ok(false) => {
                                    error = Some("BloFin restored only the surviving protection because its position changed".into());
                                }
                                Err(reason) => {
                                    valid = false;
                                    error = Some(reason);
                                }
                            }
                        }
                        if valid {
                            proof.insert((target.inst_id.clone(), target.id.clone()));
                        }
                    }
                    let replacing = !job.replacement_targets.is_empty() || strict_tpsl(target);
                    if gone && replacing {
                        replacement_already_gone = true;
                        // Nothing to move: the old order ended first, and no replacement goes out.
                        job.replacing_stop = None;
                        job.replacing_order = None;
                        error = Some(
                            "The order was already filled, triggered or canceled before the move; no replacement was sent"
                                .into(),
                        );
                    }
                    if accepted || gone {
                        results.push(effect_write.applied(index));
                    } else {
                        results.push(failed_element(
                            cx,
                            context,
                            native(&row.code, row.message()),
                            row.message(),
                        ));
                    }
                    if accepted || (gone_text && !replacing) {
                        items.push(BatchItem::Accepted(&target.id));
                    } else {
                        items.push(BatchItem::Native(native(&row.code, row.message())));
                    }
                    if gone || accepted {
                        self.trading.acknowledged.remove(&(
                            target.family,
                            target.inst_id.clone(),
                            target.id.clone(),
                        ));
                        cx.store.invalidate_order_snapshots();
                        if target.store_ids.is_empty() && row.code == "0" && names(row, target) {
                            if target.family == 1 {
                                for suffix in ["stop_loss", "take_profit"] {
                                    self.account.remember_canceled_identity(
                                        &target.inst_id,
                                        target.family,
                                        &format!("{}__{suffix}", target.id),
                                        target.caller.as_deref(),
                                    );
                                }
                            } else {
                                self.account.remember_canceled_identity(
                                    &target.inst_id,
                                    target.family,
                                    &target.id,
                                    target.caller.as_deref(),
                                );
                            }
                        }
                        for id in &target.store_ids {
                            if cx.store.order(id).is_some_and(|order| {
                                cx.store
                                    .market(&order.symbol)
                                    .is_some_and(|market| market.id != target.inst_id)
                            }) {
                                self.account.remember_canceled_identity(
                                    &target.inst_id,
                                    target.family,
                                    id,
                                    request
                                        .cancel_clients
                                        .get(id)
                                        .and_then(|caller| caller.as_deref())
                                        .or(target.caller.as_deref()),
                                );
                            }
                        }
                        let owned = cancel_store_ids(
                            cx.store,
                            &self.account.sources,
                            &target.store_ids,
                            target.family,
                            &target.id,
                            &target.inst_id,
                        );
                        // The ACK's explicit caller confirms an untagged target's first attribution.
                        let first_caller = |store: &safe_cex_engine::Store, id: &str| {
                            let order = store.order(id)?.client_order_id.as_deref()?;
                            (matches!(request.cancel_clients.get(id), Some(None))
                                && order == &*row.client_order_id)
                                .then(|| order.to_owned())
                        };
                        for id in owned
                            .into_iter()
                            .filter(|id| {
                                let Some(order) = cx.store.order(id) else {
                                    return target.store_ids.contains(id);
                                };
                                cx.store
                                    .market(&order.symbol)
                                    .is_some_and(|market| market.id == target.inst_id)
                                    && match request.cancel_clients.get(id) {
                                        Some(client) => {
                                            order.client_order_id == *client
                                                || first_caller(cx.store, id).is_some()
                                        }
                                        None => {
                                            order.client_order_id.is_none()
                                                || order.client_order_id == target.caller
                                        }
                                    }
                            })
                            .collect::<Vec<_>>()
                        {
                            let first = first_caller(cx.store, &id);
                            let caller = first.as_deref().or_else(|| {
                                request
                                    .cancel_clients
                                    .get(&id)
                                    .map_or(target.caller.as_deref(), |caller| caller.as_deref())
                            });
                            self.account.remember_canceled_identity(
                                &target.inst_id,
                                target.family,
                                &id,
                                caller,
                            );
                            if gone {
                                cx.store.remove_orders(&[&id]);
                            } else if !cx
                                .store
                                .order(&id)
                                .is_some_and(|order| order.status == OrderStatus::Closed)
                            {
                                cx.store.set_order_status(&id, OrderStatus::Canceled);
                            }
                            self.account.sources.remove(&id);
                        }
                    } else {
                        maybe_live |= matches!(
                            CODES.verdict(&native(&row.code, row.message()), Intent::Cancel),
                            Verdict::Unknown(_)
                        );
                        error = Some(format!("BloFin cancellation rejected: {}", row.message()));
                    }
                }
                if guarded_chunk {
                    job.steps.retain_mut(|step| {
                        if let Some(key) = &step.restore_target
                            && targets.iter().any(|target| {
                                target.family == 1
                                    && target.inst_id == key.inst_id
                                    && target.id == key.id
                            })
                        {
                            step.restore_ready =
                                proof.contains(&(key.inst_id.clone(), key.id.clone()));
                            return step.restore_ready;
                        }
                        true
                    });
                }
                if unproven || maybe_live {
                    error = Some(UNKNOWN_WRITE.to_owned());
                }
                if results
                    .iter()
                    .any(|result| matches!(result, ElementResult::Unknown { .. }))
                {
                    error = Some(unknown(error.clone().unwrap_or_default()).message);
                }
                job.settle_write(request.write_index, results);
                if unproven && (!guarded_chunk || proof.is_empty()) {
                    let message = error.clone().unwrap_or_default();
                    let _ = cx.http_write_unproven(context, message);
                } else {
                    let message = error.clone().unwrap_or_default();
                    let _ = cx.http_write_applied_batch(
                        context,
                        &CODES,
                        targets.len(),
                        &items,
                        message,
                        None,
                    );
                }
                // TS:2445/2488 ignore normal/TP-SL row errors under envelope 0.
                // Trigger cancellations (:2542) still inspect every row.
                if !replacement_already_gone
                    && (!guarded_chunk || error.is_none())
                    && reply.code == "0"
                    && targets.iter().all(|target| target.family < 2)
                {
                    return Ok(());
                }
                if reply.code != "0"
                    && error.is_none()
                    && !rows.iter().all(|row| {
                        row.code == "1000"
                            || row
                                .message()
                                .to_ascii_lowercase()
                                .contains("filled, triggered, canceled or does not exist")
                    })
                {
                    error = Some(format!("BloFin cancellation rejected: {}", reply.msg));
                }
                match error {
                    Some(error) if unproven || maybe_live => Err(unknown(error)),
                    Some(error) => Err(VenueError::new(error)),
                    None => Ok(()),
                }
            }
            Effect::Setting => {
                let refused = failed_row(&rows, request.step.intent());
                if reply.code != "0" || refused.is_some() {
                    let (code, message) =
                        failed_detail(&reply.code, &reply.msg, &rows, request.step.intent())
                            .expect("failed setting answer");
                    let mut error = setting_failure(
                        request.step.path,
                        response.status,
                        Some((code, message)),
                        refused.is_none(),
                    );
                    self.record_failed(cx, context, Some(native(code, message)), &mut error);
                    return Err(error);
                }
                job.settle_applied(request)?;
                let accepted = WriteFact::Accepted { order_ids: vec![] };
                let _ = cx.http_write_fact(context, accepted, None);
                Ok(())
            }
            Effect::AmendTpsl => {
                let refused = failed_row(&rows, request.step.intent());
                if reply.code == "0" && refused.is_none() {
                    job.settle_applied(request)?;
                    let _ = cx.http_write_fact(
                        context,
                        WriteFact::Accepted { order_ids: vec![] },
                        None,
                    );
                    cx.store.invalidate_order_snapshots();
                    if let Some(verify) = job.amend_verify.take() {
                        job.steps.push_front(verify);
                    }
                    return Ok(());
                }
                let (code, msg) =
                    failed_detail(&reply.code, &reply.msg, &rows, request.step.intent())
                        .expect("failed TP/SL answer");
                let message = format!("BloFin TP/SL amend {code}: {msg}");
                let mut error = VenueError::new(message);
                self.record_failed(cx, context, Some(native(code, msg)), &mut error);
                job.settle_write(
                    request.write_index,
                    vec![failed_element(
                        cx,
                        context,
                        native(code, msg),
                        &error.message,
                    )],
                );
                // Only a definite refusal falls back; one that may have landed must not stack a cancel.
                if !definite_refusal(&error) || job.amend_fallback.is_empty() {
                    return Err(error);
                }
                if job.amend_verify.is_none()
                    || !job
                        .kept_protection
                        .iter()
                        .all(|guard| self.kept_protection_matches(cx.store, guard, false))
                {
                    return Err(error);
                }
                let fallback = std::mem::take(&mut job.amend_fallback);
                for step in fallback.into_iter().rev() {
                    job.steps.push_front(step);
                }
                Ok(())
            }
            Effect::NativeAmend { symbol } => {
                let refused = failed_row(&rows, request.step.intent());
                if reply.code == "0" && refused.is_none() {
                    job.settle_applied(request)?;
                    let _ = cx.http_write_fact(
                        context,
                        WriteFact::Accepted { order_ids: vec![] },
                        None,
                    );
                    cx.store.invalidate_order_snapshots();
                    return Ok(());
                }
                let (code, msg) =
                    failed_detail(&reply.code, &reply.msg, &rows, request.step.intent())
                        .expect("failed native amendment answer");
                let gone = matches!(code, "1000" | "102068")
                    || (code == "500"
                        && msg
                            .to_ascii_lowercase()
                            .contains("filled, triggered, canceled or does not exist"));
                let message = if gone {
                    format!(
                        "Your {symbol} was already filled, triggered or canceled; nothing was edited"
                    )
                } else if code == "102060" {
                    // Post-only move that would match: the engine reason ends it (TEAL-209).
                    safe_cex_engine::error::post_only_refused_text(&format!(
                        "Your {symbol} is unchanged: BloFin refused the edit ({code}: {msg})"
                    ))
                } else {
                    format!("Your {symbol} is unchanged: BloFin refused the edit ({code}: {msg})")
                };
                let mut error = VenueError::new(message.clone());
                self.record_failed(cx, context, Some(native(code, msg)), &mut error);
                if gone {
                    *reconcile = true;
                    error.message = format!("{}; {message}", error.message);
                    error.presents = true;
                }
                Err(error)
            }
            Effect::Verify(_) | Effect::VerifyTpsl { .. } | Effect::VerifyAmend(_) => {
                unreachable!("a Read call")
            }
        }
    }
}

fn cancel_gone_text(row: &ResultRow<'_>) -> bool {
    row.code == "500"
        && row
            .message()
            .to_ascii_lowercase()
            .contains("filled, triggered, canceled or does not exist")
}

fn live_tpsl_size(store: &safe_cex_engine::Store, id: &str, size: f64, own_cancel: bool) -> bool {
    store.order(id).is_some_and(|order| {
        (order.status == OrderStatus::Open
            || (own_cancel && order.status == OrderStatus::Canceling))
            && order
                .extra
                .as_ref()
                .and_then(|extra| extra.remaining_native)
                == Some(size)
    })
}

fn whole_position_size(size: f64) -> f64 {
    if size == -1.0 { 0.0 } else { size }
}

/// Whether a tpsl read shows `tpsl_id` still holding the `kept` leg's trigger.
fn tpsl_confirms_removal(
    response: &Response<'_>,
    source: &crate::account::Source,
    kept: OrderType,
    expected_size: f64,
    caller: Option<&str>,
) -> bool {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Leg<'a> {
        #[serde(borrow, default, deserialize_with = "crate::wire::nullable_text")]
        client_order_id: crate::wire::Str<'a>,
        #[serde(borrow, default, deserialize_with = "crate::wire::nullable_text")]
        inst_id: crate::wire::Str<'a>,
        #[serde(borrow, default, deserialize_with = "crate::wire::nullable_text")]
        tpsl_id: crate::wire::Str<'a>,
        #[serde(borrow, default, deserialize_with = "crate::wire::nullable_text")]
        algo_id: crate::wire::Str<'a>,
        #[serde(borrow, default, deserialize_with = "crate::wire::nullable_text")]
        order_id: crate::wire::Str<'a>,
        #[serde(default, deserialize_with = "crate::wire::present_trigger_price")]
        tp_trigger_price: Option<crate::wire::Number>,
        #[serde(default, deserialize_with = "crate::wire::present_trigger_price")]
        sl_trigger_price: Option<crate::wire::Number>,
        #[serde(default, deserialize_with = "crate::wire::present_nullable_number")]
        tp_order_price: Option<crate::wire::Number>,
        #[serde(default, deserialize_with = "crate::wire::present_nullable_number")]
        sl_order_price: Option<crate::wire::Number>,
        #[serde(borrow, default, deserialize_with = "crate::wire::nullable_text")]
        tp_trigger_price_type: crate::wire::Str<'a>,
        #[serde(borrow, default, deserialize_with = "crate::wire::nullable_text")]
        sl_trigger_price_type: crate::wire::Str<'a>,
        #[serde(borrow, default, deserialize_with = "crate::wire::nullable_text")]
        state: crate::wire::Str<'a>,
        #[serde(default, deserialize_with = "crate::wire::present_nullable_number")]
        size: Option<crate::wire::Number>,
    }
    let Ok(reply) = serde_json::from_str::<Data<OneOrMany<Leg<'_>>>>(response.body) else {
        return false;
    };
    let rows = match &reply.data {
        OneOrMany::One(row) => std::slice::from_ref(row),
        OneOrMany::Many(rows) => rows,
    };
    let mut matching = rows.iter().filter(|row| {
        row.tpsl_id == source.tpsl_id && (row.inst_id.is_empty() || row.inst_id == source.inst_id)
    });
    let Some(row) = matching.next().filter(|_| matching.next().is_none()) else {
        return false;
    };
    (200..300).contains(&response.status) && check(response).is_ok() && {
        let (
            price,
            execution,
            reference,
            removed,
            expected_price,
            expected_execution,
            expected_reference,
        ) = if kept == OrderType::StopLoss {
            (
                row.sl_trigger_price,
                row.sl_order_price,
                &row.sl_trigger_price_type,
                row.tp_trigger_price,
                source.sl,
                source.sl_order_price,
                &source.sl_type,
            )
        } else {
            (
                row.tp_trigger_price,
                row.tp_order_price,
                &row.tp_trigger_price_type,
                row.sl_trigger_price,
                source.tp,
                source.tp_order_price,
                &source.tp_type,
            )
        };
        row.state == "live"
            && (row.client_order_id.is_empty() || Some(row.client_order_id.as_ref()) == caller)
            && row.size.is_some_and(|size| {
                whole_position_size(size.0) == whole_position_size(expected_size)
            })
            && (row.algo_id.is_empty()
                || source.algo_id.is_empty()
                || row.algo_id == source.algo_id)
            && compatible_algo_alias(&source.order_id, &row.order_id)
            && expected_price > 0.0
            && price.is_some_and(|price| price.0 == expected_price)
            && (expected_execution == 0.0
                || execution.is_some_and(|price| price.0 == expected_execution))
            && (expected_reference.is_empty() || reference.as_ref() == expected_reference.as_str())
            && removed.is_some_and(|price| price.0 == 0.0)
    }
}

/// Why an accepted native edit could not be confirmed.
enum ReadBackFault {
    /// The read itself failed: the order's state is unconfirmed.
    Unread(String),
    /// The read answered, and the order does not show the edit.
    Differs(String),
    /// The read answered without the order.
    Unlisted(String),
    /// The order reads cancelled or failed since the edit.
    Ended(String),
    /// The order filled before the edit applied: BloFin acks the amend, then fails it on
    /// the orders channel (`amendResult` -1, live 2026-12-16, Sentry ETG).
    Filled(String),
}
const TPSL_PENDING: &str = "/api/v1/trade/orders-tpsl-pending";
/// Lists a tpsl order in every state, triggered (`effective`) and cancelled included.
const TPSL_HISTORY: &str = "/api/v1/trade/orders-tpsl-history";
/// The fields an amend read-back compares, across the three pending reads.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReadBackRow<'a> {
    #[serde(borrow, default, deserialize_with = "crate::wire::nullable_text")]
    client_order_id: crate::wire::Str<'a>,
    #[serde(borrow, default, deserialize_with = "crate::wire::nullable_text")]
    inst_id: crate::wire::Str<'a>,
    #[serde(borrow, default)]
    order_id: crate::wire::Str<'a>,
    #[serde(borrow, default)]
    tpsl_id: crate::wire::Str<'a>,
    #[serde(borrow, default)]
    algo_id: crate::wire::Str<'a>,
    #[serde(borrow, default, deserialize_with = "crate::wire::nullable_text")]
    state: crate::wire::Str<'a>,
    #[serde(default, deserialize_with = "crate::wire::present_trigger_price")]
    tp_trigger_price: Option<crate::wire::Number>,
    #[serde(default, deserialize_with = "crate::wire::present_trigger_price")]
    sl_trigger_price: Option<crate::wire::Number>,
    #[serde(default, deserialize_with = "crate::wire::nullable_number")]
    size: crate::wire::Number,
    #[serde(default, deserialize_with = "crate::wire::nullable_number")]
    price: crate::wire::Number,
    #[serde(default, deserialize_with = "crate::wire::nullable_number")]
    trigger_price: crate::wire::Number,
    #[serde(default, deserialize_with = "crate::wire::nullable_number")]
    order_price: crate::wire::Number,
    #[serde(default, deserialize_with = "crate::wire::present_nullable_number")]
    tp_order_price: Option<crate::wire::Number>,
    #[serde(default, deserialize_with = "crate::wire::present_nullable_number")]
    sl_order_price: Option<crate::wire::Number>,
    #[serde(borrow, default, deserialize_with = "crate::wire::nullable_text")]
    tp_trigger_price_type: crate::wire::Str<'a>,
    #[serde(borrow, default, deserialize_with = "crate::wire::nullable_text")]
    sl_trigger_price_type: crate::wire::Str<'a>,
    /// An order lists its legs here when its own leg fields are empty, as the census reads them.
    #[serde(borrow, default)]
    attach_algo_orders: Option<Vec<crate::wire::Attachment<'a>>>,
}
impl ReadBackRow<'_> {
    fn id(&self, key: &str) -> &str {
        match key {
            "orderId" => &self.order_id,
            "tpslId" => &self.tpsl_id,
            _ => &self.algo_id,
        }
    }
    fn attachment(&self) -> Option<&crate::wire::Attachment<'_>> {
        self.attach_algo_orders.as_deref().and_then(<[_]>::first)
    }
    /// A leg field present on the order, explicit null included, outranks its first
    /// attachment, as the census reads it.
    fn leg(
        &self,
        own: Option<crate::wire::Number>,
        attached: impl Fn(&crate::wire::Attachment<'_>) -> Option<crate::wire::Number>,
    ) -> f64 {
        own.or_else(|| self.attachment().and_then(attached))
            .unwrap_or_default()
            .0
    }
    fn text(&self, name: &str) -> &str {
        let take_profit = name == "tpTriggerPriceType";
        let own: &str = if take_profit {
            &self.tp_trigger_price_type
        } else {
            &self.sl_trigger_price_type
        };
        match self.attachment() {
            Some(a) if own.is_empty() && take_profit => &a.tp_trigger_price_type,
            Some(a) if own.is_empty() => &a.sl_trigger_price_type,
            _ => own,
        }
    }
    fn field(&self, name: &str) -> f64 {
        match name {
            "tpTriggerPrice" => self.leg(self.tp_trigger_price, |a| a.tp_trigger_price),
            "slTriggerPrice" => self.leg(self.sl_trigger_price, |a| a.sl_trigger_price),
            "tpOrderPrice" => self.leg(self.tp_order_price, |a| a.tp_order_price),
            "slOrderPrice" => self.leg(self.sl_order_price, |a| a.sl_order_price),
            "size" => self.size.0,
            "price" => self.price.0,
            "triggerPrice" => self.trigger_price.0,
            _ => self.order_price.0,
        }
    }
}
/// What an accepted native edit's read shows that differs from `expected`, if anything.
fn verify_amend(
    response: &Response<'_>,
    expected: &AmendCheck,
    ended_on_stream: bool,
    algo_alias: &str,
) -> Result<([Option<StopTriggerType>; 2], bool), ReadBackFault> {
    if !(200..300).contains(&response.status) || check(response).is_err() {
        return Err(ReadBackFault::Unread(format!(
            "the read answered HTTP {}",
            response.status
        )));
    }
    let Ok(reply) = serde_json::from_str::<Data<OneOrMany<ReadBackRow<'_>>>>(response.body) else {
        return Err(ReadBackFault::Unread("the read was not understood".into()));
    };
    let (key, id) = (&expected.key.0, &expected.key.1);
    let matches = |row: &&ReadBackRow<'_>| {
        row.id(key) == id.as_str()
            && (row.client_order_id.is_empty()
                || Some(row.client_order_id.as_ref()) == expected.caller.as_deref())
            && (row.inst_id.is_empty() || row.inst_id == expected.inst_id.as_str())
            && (*key != "orderId" || (row.tpsl_id.is_empty() && row.algo_id.is_empty()))
            && (*key != "algoId" || row.tpsl_id.is_empty())
            && (*key != "tpslId" || compatible_algo_alias(algo_alias, &row.algo_id))
    };
    let row = match &reply.data {
        OneOrMany::One(row) => Some(row).filter(matches),
        OneOrMany::Many(rows) => rows.iter().find(matches),
    };
    let Some(row) = row else {
        return Err(ReadBackFault::Unlisted(format!("{key} {id} is not listed")));
    };
    if matches!(
        &*row.state,
        "canceled" | "partially_canceled" | "order_failed"
    ) {
        return Err(ReadBackFault::Ended(row.state.to_string()));
    }
    let terminal_proof = matches!(&*row.state, "filled" | "effective");
    if ended_on_stream && !terminal_proof {
        return Err(ReadBackFault::Ended(
            "terminal on the private stream".into(),
        ));
    }
    // An order that filled as edited proves the edit. One that filled with only its edited
    // price or size reading otherwise lost to the fill; protection reading otherwise, or a leg
    // edit (it reads its entry, whose fill is not the leg's), stays a mismatch to check.
    let filled = &*row.state == "filled" && expected.leg.is_none();
    let mut lost = None;
    for (field, want) in &expected.fields {
        let got = row.field(field);
        if (got - want).abs() > want.abs() * 1e-9 + 1e-12 {
            let found = format!("{field} reads {got}, expected {want}");
            if !(filled && matches!(*field, "price" | "size")) {
                return Err(ReadBackFault::Differs(found));
            }
            lost.get_or_insert(found);
        }
    }
    for (field, want) in &expected.texts {
        let got = row.text(field);
        let protective = expected.key.0 == "tpslId" || expected.leg.is_some();
        if got != want && !(protective && got.is_empty()) {
            return Err(ReadBackFault::Differs(format!(
                "{field} reads {got:?}, expected {want:?}"
            )));
        }
    }
    if let Some(found) = lost {
        return Err(ReadBackFault::Filled(found));
    }
    Ok((
        [
            Blofin::reported_trigger(row.text("tpTriggerPriceType")),
            Blofin::reported_trigger(row.text("slTriggerPriceType")),
        ],
        terminal_proof,
    ))
}

/// How many times the order a replacement cancelled, or an accepted native edit, is
/// read before the edit gives up.
const VERIFY_READS: u8 = 3;
const VERIFY_PAUSE_MS: u32 = 500;

#[derive(PartialEq)]
enum VerifyRead {
    /// Cancelled with exactly the fills the replacement was planned from.
    Cancelled,
    /// Not readable, not listed, or still resting: the cancel may not have landed yet.
    Pending,
    /// Filled, or more fills in any state: the replacement would be mis-sized.
    Progressed,
}

fn verify_read(response: &Response<'_>, target: &Target) -> VerifyRead {
    if !(200..300).contains(&response.status) || check(response).is_err() {
        return VerifyRead::Pending;
    }
    let Ok(reply) = serde_json::from_str::<Data<OneOrMany<OrderDetail<'_>>>>(response.body) else {
        return VerifyRead::Pending;
    };
    let row = match &reply.data {
        OneOrMany::One(row) => Some(row),
        OneOrMany::Many(rows) if rows.len() == 1 => rows.first(),
        _ => None,
    };
    let Some(row) = row.filter(|row| row.inst_id == target.inst_id && row.order_id == target.id)
    else {
        return VerifyRead::Pending;
    };
    let filled = row
        .filled_size
        .parse::<f64>()
        .ok()
        .filter(|f| f.is_finite() && *f >= 0.0);
    // Planned fills may come from base units divided by the contract size.
    let same_fills = filled.is_some_and(|filled| {
        (filled - target.filled_native).abs() <= target.filled_native.abs() * 1e-9 + 1e-12
    });
    // More fills than planned stop the edit whatever the state, so a later stale read
    // cannot pass a replacement sized from the planned fill.
    if filled.is_some_and(|filled| filled > target.filled_native && !same_fills) {
        return VerifyRead::Progressed;
    }
    match row.state.as_ref() {
        "canceled" | "partially_canceled" if same_fills => VerifyRead::Cancelled,
        "canceled" | "partially_canceled" | "filled" => VerifyRead::Progressed,
        _ => VerifyRead::Pending,
    }
}

/// BloFin refuses placements in Multi-Position mode with this code.
const MULTI_POSITION_CODE: &str = "102143";
const MULTI_POSITION_MESSAGE: &str = "BloFin Multi-Position mode is not supported in Tealstreet yet. Turn off Multi-Position mode on BloFin, then retry from Tealstreet.";

/// The journal retains native code/message; the text identifies the setting and HTTP status.
/// `envelope` says the detail is the top-level reply, with no failed row under it.
fn setting_failure(
    path: &str,
    status: u16,
    detail: Option<(&str, &str)>,
    envelope: bool,
) -> VenueError {
    let setting = match path {
        "/api/v1/account/set-leverage" => "leverage",
        "/api/v1/account/set-margin-mode" => "margin mode",
        "/api/v1/account/set-position-mode" => "position mode",
        _ => unreachable!("only setting writes use setting_failure"),
    };
    let message = match detail {
        // BloFin answers 400 to every set-position-mode body from a Tealstreet key,
        // `{}` included, before validating it; its other setters validate (TEAL-230).
        Some(("400", "Bad Request")) if setting == "position mode" && status == 200 && envelope => {
            "BloFin refused the position mode change from Tealstreet (venue code 400). \
             Change position mode on BloFin, then reload this account."
                .to_owned()
        }
        Some((code, message)) => format!(
            "BloFin {setting} setting rejected (HTTP {status}, venue code {code}): {message}"
        ),
        None => {
            format!("BloFin {setting} setting rejected (HTTP {status}): no BloFin error details")
        }
    };
    VenueError::new(message)
}

/// A non-2xx answer's native text. Its outcome and kind are the journal's,
/// from the recorded fact (`CODES`).
fn http_failure(status: u16, body: &str) -> VenueError {
    VenueError::new(format!("BloFin HTTP {status}: {body}"))
}

// PARITY-EXCEPTION wording follows the engine without changing its fence.
fn unknown_event(cx: &mut Cx<'_, Pending>, command: CommandId, message: &str) {
    cx.event(
        Level::Warn,
        code::CHILD_LEG_FAILED,
        message,
        vec![
            ("command", command.into()),
            ("outcome", safe_cex_engine::Value::StaticStr("unknown")),
        ],
    );
}

fn unknown_guidance(mut error: VenueError) -> VenueError {
    if error.outcome == Some(Outcome::Unknown)
        && !error.message.contains("Check your open orders")
        && !error.message.contains("Check Open Orders")
    {
        error.message = if error.presents
            || matches!(error.kind, Some(ErrorKind::Network | ErrorKind::Timeout))
        {
            format!(
                "We couldn’t confirm this change: {}. Check your open orders before trying again.",
                error.message.trim_end_matches('.')
            )
        } else {
            UNKNOWN_WRITE.into()
        };
    }
    error
}

/// The write may have executed; reconcile before resending.
fn unknown(message: impl Into<String>) -> VenueError {
    unknown_guidance(VenueError::new(message).outcome(Outcome::Unknown))
}

/// Refused before any request was sent.
fn not_sent(message: impl Into<String>) -> VenueError {
    VenueError::new(message).outcome(Outcome::NotSent)
}

/// One call of the job's streamed Plan; BloFin never resends a write.
fn serial(step: &Step) -> SerialCall {
    SerialCall {
        auth: Default::default(),
        operation: if step.read() {
            Operation::Read
        } else {
            Operation::Mutation
        },
        timeout_ms: CALL_MS,
        attempts: 1,
        pacing: None,
    }
}

/// BloFin codes are decimal strings; a non-integer stays text evidence.
fn native<'a>(code: &'a str, message: &'a str) -> Native<'a> {
    Native {
        code: decode_int(code).map_or(NativeCode::Text(code), NativeCode::Int),
        message,
    }
}

fn failed_element(
    cx: &mut Cx<'_, Pending>,
    context: &Context,
    native: Native<'_>,
    message: &str,
) -> ElementResult {
    let error = cx
        .classify_write(context, &CODES, Some(&native), message.to_owned())
        .map(|fact| unknown_guidance(fact.error().clone()))
        .unwrap_or_else(|_| unknown(message));
    if matches!(error.outcome, Some(Outcome::NotSent | Outcome::Rejected)) {
        ElementResult::NotSent {
            error: Some(Box::new(error)),
        }
    } else {
        ElementResult::Unknown {
            error: Box::new(error.outcome(Outcome::Unknown)),
        }
    }
}

impl Blofin {
    /// Records one whole failed answer for the delivered write.
    fn record_failed(
        &self,
        cx: &mut Cx<'_, Pending>,
        context: &Context,
        native: Option<Native<'_>>,
        error: &mut VenueError,
    ) {
        // Keep Cx calls in this synchronous helper, outside closures and nested
        // expressions, so the managed request's provenance remains inspectable.
        // Classify the delivered attempt before choosing its presentation or fallback.
        // Unknown guidance must be in the journal, not only in the later terminal.
        let unknown_text = unknown_write_text(native.as_ref());
        let classified =
            match cx.classify_write(context, &CODES, native.as_ref(), unknown_text.clone()) {
                Ok(fact) if !matches!(fact.verdict(), Verdict::Unknown(_)) => {
                    cx.classify_write(context, &CODES, native.as_ref(), error.message.clone())
                }
                other => other,
            };
        *error = match classified {
            Ok(fact) => {
                let error = fact.error().clone();
                let failed = WriteFact::Failed {
                    fact,
                    known_effects: false,
                };
                let _ = cx.http_write_fact(context, failed, None);
                error
            }
            // A released write never ends factless.
            Err(_) => {
                let _ = cx.http_write_unproven(context, unknown_text.clone());
                unknown(unknown_text)
            }
        };
    }
}

/// Bounded correlation for a released write: its endpoint. BloFin has no late
/// reconcile codec; the order snapshot reconciles.
pub(crate) fn trade_reconciliation(
    request: &Request,
) -> Result<ReconciliationData, safe_cex_engine::request_context::Error> {
    ReconciliationData::new(request.step.path.to_owned())
}

/// The account margin mode lives in VENUE_STATE, so it holds under a venue key.
fn margin_hold() -> SettingKey {
    SettingKey::Venue("margin", String::new())
}

/// A margin-mode change applies to every symbol without an open position.
fn margin_on_flat_symbols(cx: &mut Cx<'_, Pending>, mode: MarginType) {
    let symbols = cx
        .store
        .markets()
        .iter()
        .map(|m| m.symbol.clone())
        .collect::<Vec<_>>();
    for symbol in symbols {
        if !cx
            .store
            .positions()
            .iter()
            .any(|p| p.symbol == symbol && p.contracts > 0.0)
        {
            cx.store
                .update_setting(&symbol, |s| s.margin_type = Some(mode));
        }
    }
}

// Rule 5 (Sam, 2026-11-20): display wording only; outcome and no-retry checks stay.
#[cfg(test)]
mod tests {
    use super::*;

    fn verdict(code: &str, intent: Intent) -> Verdict {
        CODES.verdict(&native(code, ""), intent)
    }

    #[test]
    fn the_code_table_holds_the_shared_invariants() {
        safe_cex_engine::classify::assert_table(&CODES);
    }

    #[test]
    fn cited_codes_refuse_and_unlisted_codes_prove_nothing() {
        for code in [
            "152001", "152015", "102015", "102037", "102055", "103003", "110019",
        ] {
            assert!(verdict(code, Intent::Place).is_refusal(), "{code}");
        }
        assert_eq!(
            verdict("152401", Intent::Setting),
            Verdict::Refused(ErrorKind::AuthInvalid)
        );
        for code in [
            "102036",
            "102056",
            "152016",
            "999999",
            "1",
            "2",
            "none-placed",
        ] {
            assert_eq!(
                verdict(code, Intent::Place),
                Verdict::Unknown(None),
                "{code}"
            );
        }
        assert_eq!(
            verdict("103013", Intent::Cancel),
            Verdict::Unknown(Some(ErrorKind::Internal))
        );
    }

    #[test]
    fn gone_is_satisfied_only_for_a_cancel() {
        for code in ["1000", "102068"] {
            assert_eq!(
                verdict(code, Intent::Cancel),
                Verdict::Satisfied(SatisfiedIntent::Cancel)
            );
            for intent in [Intent::Place, Intent::Amend, Intent::Setting] {
                assert_eq!(verdict(code, intent), Verdict::Unknown(None), "{code}");
            }
        }
    }

    #[test]
    fn no_exact_row_lies_inside_a_range_of_its_scope() {
        // So first-match order can never decide a verdict (assert_table also
        // refuses overlap; this states the reason the table relies on).
        for row in CODES.rows {
            let Key::Int(code) = row.key else { continue };
            for other in CODES.rows {
                if let Key::Range(low, high) = other.key {
                    assert!(
                        row.only != other.only || !(low..=high).contains(&code),
                        "{code} inside {low}-{high}"
                    );
                }
            }
        }
    }

    #[test]
    fn exact_rows_beside_ranges_keep_their_own_kinds() {
        // 102064 sits just past the 102037-102055 range; 102143 is the native
        // Multi-Position refusal, typed Unsupported rather than the range's kind.
        assert_eq!(
            verdict("102064", Intent::Place),
            Verdict::Refused(ErrorKind::Rejected)
        );
        assert_eq!(
            verdict("102143", Intent::Place),
            Verdict::Refused(ErrorKind::Unsupported)
        );
        assert_eq!(
            verdict("152420", Intent::Place),
            Verdict::Refused(ErrorKind::InvalidInput)
        );
    }
}

// Rule 5 (#3726): display decoration must preserve existing guidance and all typed error facts.
#[cfg(test)]
mod notification_display_tests {
    use super::*;

    fn display(error: &VenueError) -> VenueError {
        {
            let mut rendered = error.clone();
            rendered.message = terminal_failure_text(error);
            rendered
        }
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
}

// Rule 5 (#3726): inner guidance cannot repeat an engine HTTP action.
#[cfg(test)]
mod notification_guard_tests {
    use super::*;
    #[test]
    fn guided_inner_failure_retains_text_and_facts() {
        let original = VenueError::new("The exchange reply didn’t confirm this change. Check your open orders before trying again.")
            .outcome(Outcome::Unknown).kind(ErrorKind::Network).venue_code("429");
        let shown = unknown_guidance(original.clone());
        assert_eq!(shown.message, original.message);
        assert_eq!(shown.outcome, original.outcome);
        assert_eq!(shown.kind, original.kind);
        assert_eq!(shown.venue_code, original.venue_code);
    }
    #[test]
    fn unguided_inner_failure_keeps_one_action_and_refusals_remain_unchanged() {
        let shown = unknown_guidance(
            VenueError::new("lost")
                .outcome(Outcome::Unknown)
                .kind(ErrorKind::Network),
        );
        assert!(shown.message.contains("lost"));
        assert_eq!(shown.message.matches("Check your open orders").count(), 1);
        let original = VenueError::new("declined").outcome(Outcome::Rejected);
        assert_eq!(unknown_guidance(original.clone()).message, original.message);
    }
}

#[cfg(test)]
mod typed_refusal_tests {
    use super::*;
    #[test]
    fn typed_refusals_keep_unknown_statuses_and_codes_untyped() {
        use safe_cex_engine::classify::{self, Intent, Native, NativeCode, Released};
        for (code, cause) in [(102060, "POST_ONLY_WOULD_TAKE")] {
            let native = Native {
                code: NativeCode::Int(code),
                message: "localized native text",
            };
            for status in [200, 400, 408, 429, 500, 503] {
                let response = safe_cex_engine::Response {
                    status,
                    headers: "",
                    body: "",
                };
                let fact = classify::fact(
                    &CODES,
                    Intent::Amend,
                    Released::Response(&response),
                    Some(&native),
                    "unchanged text",
                );
                let wire = serde_json::to_value(fact.error()).unwrap();
                if matches!(status, 200 | 400) {
                    assert_eq!(wire["causeCode"], cause, "code {code}");
                    assert_eq!(wire["kind"], "rejected");
                    assert_eq!(wire["outcome"], "rejected");
                } else {
                    assert!(wire.get("causeCode").is_none());
                    assert_eq!(wire["outcome"], "unknown");
                }
                assert_eq!(wire["message"], "unchanged text");
            }
        }
        let native = Native {
            code: NativeCode::Int(99999999),
            message: "No position Post Only",
        };
        let response = safe_cex_engine::Response {
            status: 200,
            headers: "",
            body: "",
        };
        assert!(
            classify::fact(
                &CODES,
                Intent::Amend,
                Released::Response(&response),
                Some(&native),
                "native"
            )
            .error()
            .cause_code
            .is_none()
        );
    }
}
