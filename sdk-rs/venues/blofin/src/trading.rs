//! Trading command jobs: each command owns a Preflight root and one streamed
//! serial Plan. A lost write response is never retried.
use super::*;
mod cover;
mod effects;
use effects::{EffectRow, EffectWrite};
use safe_cex_engine::beside::{self, Work};
use safe_cex_engine::cancel_split::{CancelGroup, rows_by_order, stops_the_rest};
use safe_cex_engine::classify::{
    BatchItem, CodeTable, Intent, Key, Native, NativeCode, Row, SatisfiedIntent, Verdict,
    WriteFact, decode_int,
};
use safe_cex_engine::credential_selection::CredentialRole;
use safe_cex_engine::error::{GONE_ORDER_TEXT, closed_unconfirmed};
use safe_cex_engine::gone_order::OrderEnd;
use safe_cex_engine::model::*;
use safe_cex_engine::request_context::plan::{SerialCall, SerialPolicy, Slot};
use safe_cex_engine::request_context::{
    HttpOwnerRetirement, Plan, Preflight, PreflightPolicy, PreflightPurpose, ReconciliationData,
};
use safe_cex_engine::setting_holds::SettingKey;
use safe_cex_engine::write_plan::{
    AppliedEffect, Element, ElementOutcome, ElementOutcomes, ElementResult, WritePlan,
};
use safe_cex_engine::{CommandWait, ErrorKind, Outcome, VenueError};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
/// The default BrokerID. Every minted client order ID keeps it as its prefix, whichever
/// BrokerID the payload carries: own-order recognition and ownership tags read the prefix.
const BROKER: &str = "b3cdedc0a20880ba";
const CALLER_ID_MERGED: &str = "BloFin would merge this full-position leg and the other one into one TP/SL order, which keeps only one caller client order ID. Nothing was placed.";
/// Each call's own bound; the streamed Plan has no whole-job deadline.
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
const DUPLICATE_POSITION_TPSL: i64 = 102114;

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

/// Every row: the order-tpsl duplicate first, the attached-level edit's own 102067 last.
const ROWS: &[Row] = &[
    // TEAL-969: a second whole-position TP/SL was refused with no new stop.
    // This first row is only used for a successful HTTP response to order-tpsl.
    refused(Key::Int(DUPLICATE_POSITION_TPSL), ErrorKind::Rejected),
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
    // Attached TP/SL shape. 152611 and 152612 seen live, nothing placed (TEAL-1216).
    refused(Key::Range(152601, 152602), ErrorKind::InvalidInput),
    refused(Key::Range(152611, 152614), ErrorKind::InvalidInput),
    // Order, price and size rules.
    refused(Key::Int(542), ErrorKind::Rejected),
    refused(Key::Int(102014), ErrorKind::Rejected),
    refused(Key::Int(102015), ErrorKind::Rejected),
    refused(Key::Int(102022), ErrorKind::Rejected),
    refused(Key::Range(102037, 102055), ErrorKind::Rejected),
    refused(Key::Int(102064), ErrorKind::Rejected),
    refused(Key::Int(102065), ErrorKind::Rejected),
    // Undocumented: the position limit at this leverage, order ID 0 (live, TEAL-1216).
    refused(Key::Int(102087), ErrorKind::Rejected),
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
    // "Please update the app to the latest version.": how BloFin refuses an attached leg's
    // edit in the plain fields. The leg stayed unchanged (live, TEAL-1252).
    Row {
        key: Key::Int(102136),
        verdict: Verdict::Refused(ErrorKind::Unsupported),
        only: Some(Intent::Amend),
    },
    // Attached TP/SL level rules, each documented as a refusal of the request; 102190 seen
    // live with the order unchanged. 102177, 102182 and 102185 are undocumented.
    refused(Key::Range(102175, 102176), ErrorKind::InvalidInput),
    refused(Key::Range(102178, 102181), ErrorKind::InvalidInput),
    refused(Key::Range(102183, 102184), ErrorKind::InvalidInput),
    refused(Key::Range(102186, 102193), ErrorKind::InvalidInput),
    // Internal error: proves nothing.
    Row {
        key: Key::Int(103013),
        verdict: Verdict::Unknown(Some(ErrorKind::Internal)),
        only: None,
    },
    // "The order has been canceled" and "Cancel failed: does not exist".
    gone(1000),
    gone(102068),
    // "Order modification failed as the order has been filled, triggered, canceled or does
    // not exist": an attached-level edit of a cancelled entry changed nothing (live,
    // TEAL-1252). Any other edit, an amend-tpsl above all, leaves it Unknown, like 102068.
    Row {
        key: Key::Int(102067),
        verdict: Verdict::Refused(ErrorKind::Rejected),
        only: Some(Intent::Amend),
    },
];

const TPSL_PLACEMENT_CODES: CodeTable = CodeTable {
    rows: ROWS.split_at(ROWS.len() - 1).0,
    success: &[Key::Int(0)],
    unlisted: Verdict::Unknown(None),
    status: &[
        // "Network Firewall Restrictions" and "Rate Limits".
        (403, Verdict::Refused(ErrorKind::AuthPermission)),
        (429, Verdict::Refused(ErrorKind::RateLimited)),
    ],
};

const CODES: CodeTable = CodeTable {
    rows: TPSL_PLACEMENT_CODES.rows.split_at(1).1,
    ..TPSL_PLACEMENT_CODES
};

/// An attached level's own edit (`amend-order` naming `attachTpslId`).
const LEVEL_EDIT_CODES: CodeTable = CodeTable {
    rows: ROWS.split_at(1).1,
    ..TPSL_PLACEMENT_CODES
};

/// Whether a failed place proves no order exists. A 429 may have placed it.
fn definite_refusal(error: &VenueError) -> bool {
    error.outcome != Some(Outcome::Unknown) && error.kind != Some(ErrorKind::RateLimited)
}

fn own_reason(reason: &str) -> &str {
    reason
        .strip_prefix("BloFin cancellation rejected: ")
        .unwrap_or(reason)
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
    acknowledged: HashMap<String, Target>,
    /// Commands that may not start yet, each a Preflight parked with no I/O.
    queue: VecDeque<Queued>,
    /// The job under way, and those that passed its unanswered write (TEAL-1372).
    jobs: Vec<Active>,
    /// Jobs whose Plan the engine sealed itself: restore their Store rows and
    /// reconcile at the next callback that holds Cx.
    retired: Vec<Job>,
    /// Orders put back under new ids after a refused replacement: (original
    /// native id, new native ids, symbol). A later cancel of the original or its
    /// market reaches them.
    restored: VecDeque<(String, Vec<String>, String)>,
    /// Entries whose lost stop needs no word when they end: told, protected or given up.
    told_cut: HashSet<String>,
    /// The separate stops filled parts were given (TEAL-1292).
    separate_stops: cover::Stops,
    pub(crate) gone: crate::gone_order::GoneTargets,
}
/// How many of those are remembered.
const TOLD_KEPT: usize = 4096;
/// How many put-back orders are remembered for a later cancel to follow.
const RESTORED_KEPT: usize = 64;
struct Queued {
    preflight: Preflight,
    command: Command,
    /// The caller's wait, when it set one.
    deadline: Option<f64>,
    work: Work,
}
struct Active {
    preflight: Preflight,
    plan: Option<Plan>,
    work: Work,
    job: Job,
}
pub struct Request {
    command: CommandId,
    slot: Slot,
    context: Context,
    step: Step,
    write_index: Option<usize>,
    effect_write: Option<EffectWrite>,
}
/// Where a job is driven from: entry custody, the current call's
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
    /// An amend's replaced original, re-checked when its cancel is finally sent.
    guard: Option<StopGuard>,
    /// The protection a cancel removes with its tpsl order and puts back: the
    /// cancel goes only while each still reads as planned (TEAL-868).
    kept_protection: Vec<KeptProtection>,
    /// Merges withheld at planning while the command's other orders go: every
    /// terminal of the command leads with it.
    refused: Option<String>,
    /// Named orders to cancel: a refused one does not stop the ones after it.
    names_cancels: bool,
    /// Why each named order that stayed did, for every terminal of the command.
    stayed: Vec<String>,
    /// BloFin refused one of them, not only legs that were never sent.
    cancel_refused: bool,
    /// The last cancel answer found an order already gone: its put-back must not go.
    found_gone: bool,
    /// What an early stop still owes (TEAL-868), boxed: every hosted probe's stack
    /// holds the largest venue engine, and the server suite runs near its limit.
    owed: Box<Owed>,
    /// The original placed again, unchanged, once its replacement is refused.
    restore: VecDeque<Step>,
    /// The put-back is under way: the replacement was refused.
    restoring: bool,
    /// Re-reads of a cancelled original that did not yet read as cancelled.
    verify_reads: u8,
    /// Re-reads of an accepted native edit that did not yet read as edited.
    amend_reads: u8,
    report: crate::unknown_telemetry::Report,
    /// Entries whose filled part gets a stop of its own before they go (TEAL-1292).
    cover: Option<Box<cover::Cover>>,
    /// An edit's own calls, held until its filled part has a stop.
    after_cover: VecDeque<Step>,
    /// Entries whose stop the trader gives up with them.
    gave_up: Vec<String>,
}
#[derive(Default)]
struct Owed {
    /// The first row is a leg removal and the second its fallback cancel.
    leg_fallback: bool,
    /// How that removal itself ended, for when its fallback cancel changes nothing.
    leg_removal: Option<ElementResult>,
    /// The orders a cancel names, in the command's order.
    named: Vec<String>,
    /// The order each journal row cancels, by its native ID.
    cancels: Vec<Option<String>>,
    /// A replaced order's successors, each with the order the command names for it.
    successors: Vec<(String, String)>,
    /// Journal rows of orders BloFin found gone without saying how they ended.
    gone: Vec<usize>,
    /// Put-backs by client order id, with the held legs whose cancel they follow.
    put_backs: HashMap<String, Vec<String>>,
    /// Held legs whose cancel BloFin acknowledged.
    acked: HashSet<String>,
    /// Why the command stopped while acknowledged put-backs still go.
    stopped: Option<VenueError>,
    /// Symbols of put-backs dropped when the command stopped.
    skipped: Vec<String>,
    /// Journal rows of calls refused before release (vetoed, unprepared, unsigned, over
    /// budget): they never left.
    unreleased: HashSet<usize>,
    /// What each journal row is, by its step at planning.
    rows: Vec<Named>,
    /// Words for an unknown ending are staged with the engine, so each call restages them.
    staged: bool,
    /// A cancelled TP/SL leg's sibling put back as a new order: (sibling store id, its client order id).
    sibling_put_backs: Vec<(String, String)>,
    /// A refused cancel row whose put-back was dropped: the order still rests (TEAL-892).
    put_back_skipped: Option<String>,
    /// TP/SL rows BloFin refused under envelope 0: the rest still go, then the command
    /// fails with them rather than ending as an empty success (TEAL-954).
    tpsl_refused: Option<String>,
    /// Held legs whose put-back BloFin definitely refused after cancelling them, with
    /// gone-stop words for every terminal (TEAL-954).
    put_back_gone: Vec<(String, String)>,
    /// Held legs a put-back accepted, or of unknown outcome, may carry again: none is named gone.
    put_back_placed: HashSet<String>,
}
/// A journal row the account can name: a placement by its symbol (from its caller identity),
/// or a cancel by its reason. Other rows (an amend, a setting) have their own fallbacks.
#[derive(Clone)]
enum Named {
    Placement(String),
    Cancel,
    Other,
}
/// The journal's definite refusals under one reason: the placement symbols it names and
/// whether BloFin saw them (refused) or they never left.
struct Failed {
    reason: String,
    symbols: Vec<String>,
    sent: bool,
}
/// A protective leg as planned when its cancel put it back: its order row and source.
struct KeptProtection {
    order: Order,
    source: Option<account::Source>,
}
impl KeptProtection {
    fn new(order: &Order, source: Option<&account::Source>) -> Self {
        Self {
            order: order.clone(),
            source: source.cloned(),
        }
    }
    /// Still the leg that was planned: open on the same side at the same trigger, size and
    /// caller, in the same position, with the same source and execution price.
    fn holds(
        &self,
        store: &safe_cex_engine::Store,
        sources: &HashMap<String, account::Source>,
    ) -> bool {
        let planned = &self.order;
        let order_holds = store.order(&planned.id).is_some_and(|current| {
            matches!(current.status, OrderStatus::Open | OrderStatus::Canceling)
                && current.side == planned.side
                && current.price == planned.price
                && current.amount == planned.amount
                && current.client_order_id == planned.client_order_id
        });
        let leg = |s: &account::Source| {
            if planned.kind == OrderType::StopLoss {
                (s.sl_type.clone(), s.sl_order_price)
            } else {
                (s.tp_type.clone(), s.tp_order_price)
            }
        };
        // A row that ends the leg drops its source with it; the status says so above.
        let source_holds = self.source.as_ref().is_none_or(|planned| {
            sources.get(&self.order.id).is_none_or(|current| {
                current.margin_mode == planned.margin_mode
                    && current.position_side == planned.position_side
                    && leg(current) == leg(planned)
            })
        });
        order_holds && source_holds
    }
}
/// The amended order (and the entry it is attached to) as planned, and the
/// replacement trigger's reference: the cancel goes only while all still hold.
struct StopGuard {
    order: Order,
    parent: Option<Order>,
    trigger: f64,
    /// Every reference the move must clear: master's original for the leg, the one the
    /// replacement sends, and last for a source carried over a row that omitted it
    /// (TEAL-755). The cancel goes only where master's guard would also let it go.
    references: Vec<StopTriggerType>,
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
        for &reference in &self.references {
            let label = match reference {
                StopTriggerType::MarkPrice => "mark",
                StopTriggerType::IndexPrice => "index",
                StopTriggerType::LastPrice => "last",
            };
            let Some(price) = fresh_reference(store, &self.order.symbol, reference, now) else {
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
        }
        Ok(())
    }
}
struct Step {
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
    /// One leg of a two-leg tpsl order dropped by amend-tpsl.
    AmendTpsl,
    /// After an amend-tpsl: the tpsl order must still hold the leg that was kept (live,
    /// 2026-11-02) and no longer the one it removed (TEAL-868).
    VerifyTpsl(Box<RemovedLeg>),
    Verify(Target),
    /// A native in-place stop edit (amend-order, amend-tpsl or amend-algo): a
    /// refusal leaves the stop as it was. `symbol` names it ("BTCUSDT stop").
    NativeAmend {
        symbol: String,
        /// An attached level's own edit, the one amend whose 102067 is a refusal.
        level: bool,
    },
    /// The read naming the attached level the next step edits, when no stored source has its id
    /// (a frame-fed page: its handed-over state carries none).
    ReadLevel(Box<LevelEdit>),
    /// The read after an accepted native edit: the order must show exactly it.
    VerifyAmend(Box<AmendCheck>),
    /// A covered cancel's own reads.
    Cover(cover::CoverRead),
    Setting,
}
/// A leg an amend-tpsl removes, as planned.
struct RemovedLeg {
    inst_id: String,
    tpsl_id: String,
    id: String,
    symbol: String,
    kind: OrderType,
    price: f64,
}
/// An edit of one attached leg's trigger.
struct LevelEdit {
    symbol: String,
    inst_id: String,
    order_id: String,
    sl: bool,
    trigger: f64,
}
impl LevelEdit {
    /// BloFin edits an attached leg only through its level: the plain `newSlTriggerPrice` on the
    /// order is refused with 102136 (live, TEAL-1252). Omitted level fields stay unchanged.
    fn body(&self, level: &str) -> Result<String, String> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Level<'a> {
            attach_tpsl_id: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            new_tp_trigger_price: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            new_sl_trigger_price: Option<&'a str>,
        }
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Amend<'a> {
            inst_id: &'a str,
            order_id: &'a str,
            attach_algo_orders: [Level<'a>; 1],
        }
        let trigger = num::format(self.trigger);
        serde_json::to_string(&Amend {
            inst_id: &self.inst_id,
            order_id: &self.order_id,
            attach_algo_orders: [Level {
                attach_tpsl_id: level,
                new_tp_trigger_price: (!self.sl).then_some(&trigger),
                new_sl_trigger_price: self.sl.then_some(&trigger),
            }],
        })
        .map_err(|e| e.to_string())
    }
    /// The level's id in an order-detail answer, or why this edit cannot be sent.
    fn level(&self, response: &Response<'_>) -> Result<String, String> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Detail<'a> {
            #[serde(borrow, default)]
            order_id: crate::wire::Str<'a>,
            #[serde(borrow, default)]
            state: crate::wire::Str<'a>,
            #[serde(borrow, default)]
            attach_algo_orders: Option<Vec<crate::wire::Attachment<'a>>>,
        }
        let symbol = &self.symbol;
        let read = (200..300).contains(&response.status) && check(response).is_ok();
        let reply = read
            .then(|| serde_json::from_str::<Data<OneOrMany<Detail<'_>>>>(response.body).ok())
            .flatten()
            .ok_or_else(|| format!("Your {symbol} could not be read, so nothing was edited"))?;
        let rows = match &reply.data {
            OneOrMany::One(row) => std::slice::from_ref(row),
            OneOrMany::Many(rows) => rows.as_slice(),
        };
        let row = rows
            .iter()
            .find(|row| *row.order_id == *self.order_id)
            .ok_or_else(|| format!("BloFin does not list your {symbol}; nothing was edited"))?;
        if &*row.state != "live" {
            return Err(format!(
                "Your {symbol}’s order is no longer waiting (BloFin reads it {}); nothing was edited",
                &*row.state
            ));
        }
        crate::wire::attached_level(
            row.attach_algo_orders.as_deref().unwrap_or_default(),
            self.sl,
        )
        .map(str::to_owned)
        .ok_or_else(|| format!("BloFin lists no single {symbol} to edit; nothing was edited"))
    }
}
/// What an accepted native stop edit must leave on its native order.
struct AmendCheck {
    symbol: String,
    /// The edited order's store id, which an in-place edit keeps.
    order_id: String,
    /// The native id field and value naming the order in the read.
    key: (&'static str, String),
    inst_id: String,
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
pub(crate) struct Target {
    pub(crate) id: String,
    pub(crate) inst_id: String,
    pub(crate) family: u8,
    store_ids: Vec<String>,
    /// The ids its caller named, of those above or its own.
    pub(crate) named: Vec<String>,
    filled: f64,
    filled_native: f64,
    /// The order as placed, when only its acknowledgement names it and it carried a stop.
    bracket: Option<Box<Order>>,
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
        // Only a source BloFin accepts goes back; master sent last for any other.
        let reference = match reference {
            "last" | "mark" | "index" => reference,
            _ => "last",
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
    /// A limit or market order's own legs, or a standalone TP/SL.
    #[serde(flatten)]
    protection: Protection,
    /// A trigger order's legs only: BloFin refuses an order carrying both forms (TEAL-1216).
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
#[derive(Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct ResultRow<'a> {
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
    fn placement_id(&self, family: u8) -> &str {
        match family {
            0 => &self.order_id,
            1 => &self.tpsl_id,
            _ => &self.algo_id,
        }
    }

    fn message(&self) -> &str {
        self.msg.as_deref().unwrap_or_default()
    }
    fn reason(&self) -> String {
        venue_reason(self.message(), &self.code)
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

fn correlate_batch_rows<'r, 'a>(
    rows: &'r [ResultRow<'a>],
    receipts: &[OrderIdentityReceipt],
) -> (Vec<Option<&'r ResultRow<'a>>>, bool) {
    let mut by_client = HashMap::new();
    for row in rows {
        by_client
            .entry(row.client_order_id.as_ref())
            .and_modify(|matched: &mut Option<&ResultRow<'_>>| {
                if let Some(prior) = *matched {
                    if prior.code == "0" && row.code == "0" && prior.order_id == row.order_id {
                        if row.normal_dispatch_failed() {
                            *matched = Some(row);
                        }
                    } else if prior != row {
                        *matched = None;
                    }
                }
            })
            .or_insert(Some(row));
    }
    let matched = receipts
        .iter()
        .map(|receipt| by_client.remove(receipt.identity.as_str()).flatten())
        .collect();
    (matched, !by_client.is_empty())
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
        .filter(|o| o.attached_to().is_none())?;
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
            if real.is_empty() || (held && !ids.contains(&sibling)) {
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
fn cancel_store_ids(
    store: &safe_cex_engine::Store,
    ids: &[String],
    family: u8,
    real: &str,
) -> Vec<String> {
    let mut out: Vec<String> = store
        .orders()
        .iter()
        .filter(|o| o.id == real || o.id.split("__").next() == Some(real))
        .map(|o| o.id.clone())
        .collect();
    let routed = |id: &str| lost_cancel_route(store, id, ids).is_some_and(|(_, f)| f == family);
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
            kept.extend(
                legs.into_iter()
                    .filter(|leg| inline_leg_of(store, leg) == Some(real)),
            );
        }
        1 => kept.extend(
            legs.into_iter()
                .filter(|leg| tpsl_leg_of(store, leg) == Some(real)),
        ),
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
        .filter(|o| o.attached_to().is_none() && o.status != OrderStatus::Creating)?;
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
/// A refusal's text as a reason, the one way BloFin's text (or a host's refusal before
/// release) enters an error or the journal (TEAL-868): spaces and trailing stops trimmed,
/// and its code when nothing is left. Policy checks (dispatch, classification) still read
/// the text as BloFin sent it.
pub(crate) fn venue_reason(message: &str, code: &str) -> String {
    let text = message.trim().trim_end_matches(|c: char| {
        c.is_whitespace() || matches!(c, '.' | ',' | ';' | ':' | '!' | '?')
    });
    match (text, code.trim()) {
        ("", "") => "no reason given".to_owned(),
        ("", code) => format!("code {code}"),
        (text, _) => text.to_owned(),
    }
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
    /// An order found gone is not one of these: the engine reads how it ended (TEAL-1262).
    fn has_unknown(&self) -> bool {
        self.writes.as_ref().is_some_and(|writes| {
            writes.outcomes().iter().any(|row| {
                matches!(&row.result, ElementResult::Unknown { error }
                    if !error.message.contains(GONE_ORDER_TEXT))
            })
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
        // A leg removed by an amend, whose refusal falls back to cancelling the order.
        let removes_leg = self.intent == Intent::Cancel
            && (self.steps.front()).is_some_and(|step| matches!(step.effect, Effect::AmendTpsl));
        let mut writes = WritePlan::new(Vec::new());
        for step in self
            .steps
            .iter_mut()
            .chain(&mut self.after_cover)
            .chain(&mut self.amend_fallback)
            .chain(&mut self.restore)
        {
            Self::enrol(&mut writes, &mut self.owed, step, removes_leg);
        }
        self.owed.leg_fallback = removes_leg;
        self.writes = Some(writes);
    }
    /// Journals the steps from `start` on, planned after the job began.
    fn enrol_from(&mut self, start: usize) {
        if let Some(writes) = &mut self.writes {
            for step in self.steps.range_mut(start..) {
                Self::enrol(writes, &mut self.owed, step, false);
            }
        }
    }
    fn enrol(writes: &mut WritePlan, owed: &mut Owed, step: &mut Step, removes_leg: bool) {
        if step.read() {
            return;
        }
        step.write_index = Some(owed.rows.len());
        for offset in 0..step.element_count() {
            let row = match (&step.effect, &step.placement) {
                (Effect::Place { .. }, Some(write)) => step
                    .receipts
                    .iter()
                    .find(|receipt| receipt.identity == write.payloads[offset].client_order_id)
                    .map_or(Named::Other, |receipt| {
                        Named::Placement(receipt.symbol.clone())
                    }),
                (Effect::Cancel(_), _) => Named::Cancel,
                _ => Named::Other,
            };
            let own = match &step.effect {
                Effect::Cancel(targets) => targets.get(offset).map(|target| &target.id),
                Effect::AmendTpsl if removes_leg => owed.named.first(),
                _ => None,
            };
            let named = own.map(|id| {
                let successor = |(new, _): &&(String, String)| new == id;
                let old = owed.successors.iter().find(successor);
                old.map_or(id, |(_, old)| old).clone()
            });
            owed.cancels.push(named);
            writes.push(Element {
                index: owed.rows.len(),
                client_order_id: step
                    .placement
                    .as_ref()
                    .map(|write| write.payloads[offset].client_order_id.clone()),
                role: None,
            });
            owed.rows.push(row);
        }
    }

    /// Whether a write may still follow the one on its way.
    fn sends_more(&self) -> bool {
        let waiting = [
            &self.steps,
            &self.amend_fallback,
            &self.restore,
            &self.after_cover,
        ];
        self.cover.is_some()
            || self.amend_verify.is_some()
            || waiting.iter().any(|steps| !steps.is_empty())
    }

    /// The journal, a named cancel's rows by the orders the command names.
    fn rows(&self) -> Option<Vec<ElementOutcome>> {
        let mut rows = self.writes.as_ref()?.outcomes();
        // Seen only when the command failed over another order: nothing read how these ended.
        for row in &mut rows {
            if self.owed.gone.contains(&row.element.index)
                && matches!(row.result, ElementResult::Applied { .. })
            {
                row.result = ElementResult::Unknown {
                    error: Box::new(closed_unconfirmed("", GONE_ORDER_TEXT, false)),
                };
            }
        }
        if self.owed.named.is_empty() {
            return Some(rows);
        }
        let ids = self.owed.cancels.iter().cloned();
        let rows = rows_by_order(&self.owed.named, ids.zip(rows));
        Some(match &self.cover {
            Some(cover) if cover.cancels() => cover.outcomes(&self.owed.named, rows),
            _ => rows,
        })
    }

    fn settle_write(&mut self, index: Option<usize>, results: Vec<ElementResult>) {
        if let Some(index) = index {
            for (offset, result) in results.into_iter().enumerate() {
                self.record_write(index + offset, result);
            }
        }
        self.pending_write = None;
    }

    /// The journal's one writer. A leg removal's first row is the named leg's: once its fallback
    /// cancel is sent, that one's result is the leg's too, unless that cancel changed nothing.
    fn record_write(&mut self, index: usize, result: ElementResult) {
        let Some(writes) = &mut self.writes else {
            return;
        };
        let own = match index {
            0 if self.owed.leg_fallback => {
                self.owed.leg_removal = Some(result.clone());
                None
            }
            1 if self.owed.leg_fallback => match result {
                ElementResult::NotSent { .. } => self.owed.leg_removal.clone(),
                _ => Some(result.clone()),
            },
            _ => None,
        };
        let own = own.is_none_or(|own| writes.record(0, own).is_ok());
        let recorded = writes.record(index, result).is_ok();
        debug_assert!(own && recorded, "BloFin reporting index missing");
    }

    fn settle_pending(&mut self, error: &VenueError) {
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
    /// Settles a call refused before release `NotSent` whatever its error's kind (a budget
    /// refusal is RateLimited): it never reached the wire, so it is never Unknown (TEAL-868).
    fn settle_unreleased(&mut self, error: &VenueError) {
        if let Some((index, count)) = self.pending_write {
            self.owed.unreleased.extend(index..index + count);
            let result = ElementResult::NotSent {
                error: Some(Box::new(error.clone())),
            };
            self.settle_write(Some(index), vec![result; count]);
        }
    }
    fn failure(&mut self, cx: &mut Cx<'_, Pending>, error: VenueError) -> VenueError {
        self.settle_pending(&error);
        let mut error = error;
        if let Some(rows) = self.rows() {
            error.elements = Some(Box::new(ElementOutcomes(rows)));
        }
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

    /// A held leg this cancel or a queued one removes and puts back no longer reads as
    /// planned (TEAL-868). An earlier chunk's legs already read cancelled; they are done.
    fn protection_changed(
        &self,
        targets: &[Target],
        store: &safe_cex_engine::Store,
        sources: &HashMap<String, account::Source>,
    ) -> bool {
        let queued = self.steps.iter().filter_map(|step| match &step.effect {
            Effect::Cancel(targets) => Some(targets),
            _ => None,
        });
        let removing: Vec<&Target> = targets.iter().chain(queued.flatten()).collect();
        self.kept_protection.iter().any(|kept| {
            removing
                .iter()
                .any(|target| target.store_ids.contains(&kept.order.id))
                && !kept.holds(store, sources)
        })
    }
    /// The held legs a put-back step carries again.
    fn put_back_legs(&self, step: &Step) -> Vec<String> {
        step.receipts
            .iter()
            .filter_map(|receipt| self.owed.put_backs.get(&receipt.identity))
            .flatten()
            .cloned()
            .collect()
    }
    /// A definitely refused put-back: each held leg it carried that BloFin cancelled, and
    /// no other put-back may have carried again, is gone. A leg a cancel found already
    /// gone was removed, not cancelled, and is not named.
    fn put_back_refused(&mut self, store: &safe_cex_engine::Store, step: &Step) {
        for leg in self.put_back_legs(step) {
            let cancelled = store
                .order(&leg)
                .is_some_and(|order| order.status == OrderStatus::Canceled);
            if !cancelled
                || self.owed.put_back_placed.contains(&leg)
                || self.owed.put_back_gone.iter().any(|(gone, _)| *gone == leg)
            {
                continue;
            }
            if let Some(kept) = self
                .kept_protection
                .iter()
                .find(|kept| kept.order.id == leg)
            {
                let order = &kept.order;
                let text = safe_cex_engine::error::stop_gone_text(
                    &order.symbol,
                    order.side,
                    order.kind,
                    false,
                );
                self.owed.put_back_gone.push((leg, text));
            }
        }
    }
    /// A put-back accepted, or of unknown outcome, may carry its held legs again.
    fn put_back_carried(&mut self, step: &Step) {
        for leg in self.put_back_legs(step) {
            self.owed.put_back_gone.retain(|(gone, _)| *gone != leg);
            self.owed.put_back_placed.insert(leg);
        }
    }
    /// A queued placement that needs no unsent chunk: an independent order, or a put-back
    /// every one of whose held legs BloFin acknowledged cancelling. Plain read-backs end
    /// before any TP/SL chunk, so none is still queued when a put-back is due.
    fn still_due(&self, step: &Step) -> bool {
        match &step.effect {
            Effect::Place { .. } => step.receipts.iter().all(|receipt| {
                self.owed
                    .put_backs
                    .get(&receipt.identity)
                    .is_none_or(|legs| legs.iter().all(|leg| self.owed.acked.contains(leg)))
            }),
            _ => false,
        }
    }
    /// A command that cancels held legs or withheld merges: its early stops salvage, and
    /// its endings name what was not sent (TEAL-868).
    fn owes(&self) -> bool {
        !self.owed.put_backs.is_empty() || self.refused.is_some()
    }
    /// Stops a command that owes protection but still sends, in master's order, each
    /// queued placement needing no unsent chunk; the rest are dropped and named (TEAL-868).
    /// False when nothing is due.
    fn salvage(&mut self, error: &VenueError) -> bool {
        if self.restoring
            || !self.owes()
            || !self
                .steps
                .iter()
                .any(|step| step.is_place() && self.still_due(step))
        {
            return false;
        }
        let (due, dropped): (VecDeque<Step>, VecDeque<Step>) = std::mem::take(&mut self.steps)
            .into_iter()
            .partition(|step| self.still_due(step));
        for step in &dropped {
            self.skip(step);
        }
        self.steps = due;
        self.owed.stopped.get_or_insert_with(|| error.clone());
        true
    }
    /// The journal's definite refusals, merged by reason in journal order (TEAL-868): what
    /// a terminal names as refused is exactly what the journal settled refused, so an
    /// accepted or Unknown row is never named.
    fn failures(&self) -> Vec<Failed> {
        let mut failures: Vec<Failed> = Vec::new();
        let rows = self
            .writes
            .as_ref()
            .map(WritePlan::outcomes)
            .unwrap_or_default();
        for row in rows {
            let ElementResult::NotSent { error: Some(error) } = row.result else {
                continue;
            };
            let symbol = match self.owed.rows.get(row.element.index) {
                Some(Named::Placement(symbol)) => Some(symbol.clone()),
                Some(Named::Cancel) => None,
                _ => continue,
            };
            let sent = !self.owed.unreleased.contains(&row.element.index);
            let reason = error.message;
            let failed = match failures
                .iter()
                .position(|failed| failed.reason == reason && failed.sent == sent)
            {
                Some(index) => &mut failures[index],
                None => {
                    failures.push(Failed {
                        reason,
                        symbols: Vec::new(),
                        sent,
                    });
                    failures.last_mut().expect("just recorded")
                }
            };
            if let Some(symbol) = symbol.filter(|symbol| !failed.symbols.contains(symbol)) {
                failed.symbols.push(symbol);
            }
        }
        failures
    }
    /// The one account every terminal of a command that owes protection gives, from its
    /// own journal as it ends (TEAL-868): the withheld merges, each definite refusal with
    /// its reason and orders, then every order never sent. Empty for any other command.
    fn account(&self) -> Vec<String> {
        if !self.owes() && self.stayed.is_empty() {
            return Vec::new();
        }
        // A cancel command's only placements put back the other leg of an order it cancels.
        let what = if self.intent == Intent::Cancel {
            ("other TP/SL orders", "placed again")
        } else {
            ("orders", "sent")
        };
        let unplaced = |symbols: &[String]| {
            format!(
                "The {} for {} were not {}",
                what.0,
                symbols.join(", "),
                what.1
            )
        };
        let mut parts: Vec<String> = self.refused.iter().cloned().collect();
        parts.extend(self.stayed.iter().cloned());
        for failed in self.failures() {
            let reason = failed.reason.trim_end_matches('.');
            // Already said beside the order it kept.
            if failed.symbols.is_empty() && parts.iter().any(|p| p.contains(own_reason(reason))) {
                continue;
            }
            parts.push(match (failed.symbols.is_empty(), failed.sent) {
                (true, _) => reason.to_owned(),
                (false, true) => format!(
                    "BloFin refused the orders for {}: {reason}",
                    failed.symbols.join(", ")
                ),
                (false, false) => format!("{}: {reason}", unplaced(&failed.symbols)),
            });
        }
        let mut unsent = self.owed.skipped.clone();
        for receipt in self.steps.iter().flat_map(|step| &step.receipts) {
            if !unsent.contains(&receipt.symbol) {
                unsent.push(receipt.symbol.clone());
            }
        }
        if !unsent.is_empty() {
            parts.push(format!("{}.", unplaced(&unsent)));
        }
        parts
    }
    /// A definite terminal's words: the journal's first refusal, which the engine would
    /// lead with (an amend's, say), and the ending error, each unless the account already
    /// carries it, then the account. None when there is nothing to name.
    fn definite_words(&self, ending: &str) -> Option<String> {
        let parts = self.account();
        if parts.is_empty() {
            return None;
        }
        let failures = self.failures();
        let named = |message: &str| {
            failures.iter().any(|failed| {
                !failed.reason.is_empty()
                    && (failed.reason.contains(message) || message.contains(failed.reason.as_str()))
            })
        };
        let first = self.writes.as_ref().and_then(|writes| {
            writes
                .outcomes()
                .into_iter()
                .find_map(|row| match row.result {
                    ElementResult::NotSent { error: Some(error) } => Some(error.message),
                    _ => None,
                })
        });
        let lead = first
            .into_iter()
            .chain([ending.to_owned()])
            .filter(|message| !named(message) && !self.stayed.iter().any(|s| message.contains(s)))
            .fold(String::new(), |lead, message| {
                safe_cex_engine::error::join_note(&lead, &message)
            });
        Some(safe_cex_engine::error::join_note(&lead, &parts.join("; ")))
    }
    /// An unknown terminal's words after `base`, the venue's own sentence or, for a reply the
    /// engine seals itself (staged before each call, without legs `in_flight` may carry), the
    /// engine's. None while there is nothing to name and nothing was staged before.
    fn unknown_words(&self, base: Option<&str>, in_flight: Option<&Step>) -> Option<String> {
        let carried = in_flight
            .map(|step| self.put_back_legs(step))
            .unwrap_or_default();
        let mut parts = self.account();
        parts.extend(
            self.owed
                .put_back_gone
                .iter()
                .filter(|(leg, _)| !carried.contains(leg))
                .map(|(_, text)| text.clone()),
        );
        if parts.is_empty() && !self.owed.staged {
            return None;
        }
        let refusal = self.writes.as_ref().is_some_and(|writes| {
            writes
                .outcomes()
                .iter()
                .any(|row| matches!(row.result, ElementResult::NotSent { error: Some(_) }))
        });
        let base = base.unwrap_or(if refusal {
            safe_cex_engine::request_context::UNKNOWN_AFTER_REFUSAL
        } else {
            safe_cex_engine::UNKNOWN_HTTP_OUTCOME_TEXT
        });
        Some(safe_cex_engine::error::join_note(base, &parts.join("; ")))
    }
    /// A definitely refused cancel leaves its order resting: its put-back is dropped, and the
    /// command names it. Only a cancel of named orders keeps this account.
    fn cancel_stays(&mut self, target: &Target, reason: &str) {
        if !Blofin::skip_put_backs(self, target, reason) && self.names_cancels {
            let reason = own_reason(reason).trim_end_matches('.');
            self.stayed
                .push(format!("Order {} wasn’t cancelled: {reason}.", target.id));
        }
        self.cancel_refused = true;
    }
    /// BloFin refused a whole cancel call, so every order in it stays.
    fn whole_cancel_stays(&mut self, step: &Step, error: &VenueError) {
        if let Effect::Cancel(targets) = &step.effect
            && self.names_cancels
            && definite_refusal(error)
        {
            // Before any put-back is settled: its own rows are the refused ones.
            self.settle_pending(error);
            for target in targets {
                self.cancel_stays(target, &error.message);
            }
        }
    }
    /// Names an unsent placement's symbol once, in a command that owes protection.
    fn skip(&mut self, step: &Step) {
        if !self.owes() {
            return;
        }
        for receipt in &step.receipts {
            if !self.owed.skipped.contains(&receipt.symbol) {
                self.owed.skipped.push(receipt.symbol.clone());
            }
        }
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
            guard: None,
            kept_protection: Vec::new(),
            refused: None,
            names_cancels: false,
            stayed: Vec::new(),
            cancel_refused: false,
            found_gone: false,
            owed: Box::default(),
            restore: VecDeque::new(),
            restoring: false,
            verify_reads: 0,
            amend_reads: 0,
            report: Default::default(),
            cover: None,
            after_cover: VecDeque::new(),
            gave_up: Vec::new(),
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
            Effect::Verify(_)
                | Effect::VerifyTpsl(_)
                | Effect::ReadLevel(_)
                | Effect::VerifyAmend(_)
                | Effect::Cover(_)
        )
    }
    fn is_place(&self) -> bool {
        matches!(self.effect, Effect::Place { .. })
    }
    fn is_cancel(&self) -> bool {
        matches!(self.effect, Effect::Cancel(_))
    }
    fn is_tpsl_place(&self) -> bool {
        matches!(self.effect, Effect::Place { family: 1, .. })
    }
    fn matches_single_client_id(&self, echoed: &str) -> bool {
        !echoed.is_empty()
            && matches!(self.receipts.as_slice(), [receipt] if receipt.identity == echoed)
    }
    fn intent(&self) -> Intent {
        match self.effect {
            Effect::Place { .. } => Intent::Place,
            Effect::Cancel(_) => Intent::Cancel,
            Effect::AmendTpsl | Effect::NativeAmend { .. } => Intent::Amend,
            Effect::Verify(_)
            | Effect::VerifyTpsl(_)
            | Effect::ReadLevel(_)
            | Effect::VerifyAmend(_)
            | Effect::Cover(_) => Intent::Read,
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
        let mut jobs = self.trading.jobs.iter();
        if let Some(active) = jobs.find(|active| active.job.command == request.command)
            && let Some(rows) = active.job.rows()
        {
            evidence.write_plan(&WritePlan::from(rows));
        }
    }

    pub(crate) fn observe_unproven_trade(&mut self, request: &Request) {
        let mut jobs = self.trading.jobs.iter_mut();
        if let Some(active) = jobs.find(|active| active.job.command == request.command) {
            active.job.unproven_notice_owed = true;
        }
    }

    fn placement(
        &self,
        cx: &Cx<'_, Pending>,
        opts: &PlaceOrderOpts,
        source: Option<&account::Source>,
        replacing: bool,
    ) -> Result<Vec<(u8, Placement, Order)>, String> {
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
        // A standalone stop's own trigger type names its own leg's source when no leg
        // source is chosen. The stop-loss mark default (TEAL-755) is for fresh placements
        // only: a replacement keeps master's last for a source it cannot carry over.
        let leg_source = |leg: OrderType, kind: Option<StopTriggerType>| {
            kind.or(if opts.kind == leg {
                opts.trigger_type
            } else {
                None
            })
        };
        let default_source = |fresh: StopTriggerType| {
            (conditional || protective).then_some(if replacing {
                StopTriggerType::LastPrice
            } else {
                fresh
            })
        };
        let protection = Protection {
            tp_trigger_price: tp.map(num::format),
            tp_order_price: tp.map(|_| "-1".into()),
            tp_trigger_price_type: tp.and_then(|_| {
                leg_source(OrderType::TakeProfit, opts.tp_trigger_type)
                    .or_else(|| default_source(StopTriggerType::LastPrice))
                    .map(|kind| trigger(Some(kind)).into())
            }),
            sl_trigger_price: sl.map(num::format),
            sl_order_price: sl.map(|_| "-1".into()),
            sl_trigger_price_type: sl.and_then(|_| {
                leg_source(OrderType::StopLoss, opts.sl_trigger_type)
                    .or_else(|| default_source(StopTriggerType::MarkPrice))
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
            attach_algo_orders: if conditional && (tp.is_some() || sl.is_some()) {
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
            num::split_lots(
                amount,
                m.limits.amount.max,
                safe_cex_engine::Venue::order_minimum(self, m, opts.kind).amount,
                m.precision.amount,
                1000,
            )
            .ok_or("BloFin order requires too many splits")?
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
    fn add_placements(
        &self,
        job: &mut Job,
        rows: Vec<(u8, Placement, Order)>,
    ) -> Result<(), String> {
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
            let reads = Self::replaced_reads(&job.replacement_targets);
            job.steps.extend(reads);
        }
        Self::push_placements(job, rows)
    }
    /// The read that must show each replaced plain order cancelled before a placement.
    fn replaced_reads(targets: &[Target]) -> Vec<Step> {
        targets
            .iter()
            .filter(|t| t.family == 0)
            .map(|target| Step {
                write_index: None,
                placement: None,
                receipts: Vec::new(),
                orders: Vec::new(),
                path: "/api/v1/trade/order-detail",
                body: String::new(),
                effect: Effect::Verify(target.clone()),
                delay: 0.0,
            })
            .collect()
    }
    /// Master's cancels in master's chunk order and master's placements in master's order,
    /// interleaved: a placement goes once every chunk up to the one whose legs it puts back
    /// has gone, so a later chunk's refusal leaves earlier put-backs in place (TEAL-868). A
    /// replaced plain order's read-back follows its cancel, before any put-back. `kept` names
    /// each row's held legs; `withheld` chunks are not sent at all.
    fn add_cancels_and_restores(
        &self,
        job: &mut Job,
        targets: Vec<Target>,
        rows: Vec<(u8, Placement, Order)>,
        kept: Vec<Vec<String>>,
        withheld: &HashSet<usize>,
    ) -> Result<(), String> {
        let start = job.steps.len();
        Self::add_cancels(job, targets);
        let pauses: Vec<f64> = job.steps.range(start..).map(|step| step.delay).collect();
        let mut chunks: VecDeque<(usize, Step)> = job
            .steps
            .drain(start..)
            .enumerate()
            .filter(|(index, _)| !withheld.contains(index))
            .collect();
        let chunk_of = |leg: &String| {
            chunks.iter().find_map(|(index, step)| {
                matches!(&step.effect, Effect::Cancel(targets)
                    if targets.iter().any(|t| t.store_ids.contains(leg)))
                .then_some(*index)
            })
        };
        // A merge's first held leg names its chunk: one whose legs span chunks is withheld.
        let needs: Vec<Option<usize>> = kept
            .iter()
            .map(|legs| legs.first().and_then(chunk_of))
            .collect();
        let plain = chunks
            .iter()
            .filter(|(_, step)| {
                matches!(&step.effect, Effect::Cancel(targets) if targets.iter().any(|t| t.family == 0))
            })
            .map(|(index, _)| *index)
            .max();
        let send_through = |job: &mut Job, chunks: &mut VecDeque<(usize, Step)>, last: usize| {
            while let Some((_, step)) = chunks.pop_front_if(|(index, _)| *index <= last) {
                job.steps.push_back(step);
            }
        };
        if !rows.is_empty() {
            job.replacement_targets = chunks
                .iter()
                .filter_map(|(_, step)| match &step.effect {
                    Effect::Cancel(targets) => Some(targets.clone()),
                    _ => None,
                })
                .flatten()
                .collect();
            if let Some(plain) = plain {
                send_through(job, &mut chunks, plain);
                // The read-back waits as long as on master, after every later chunk's pause.
                if let Some(step) = job.steps.back_mut() {
                    step.delay = pauses[plain..].iter().sum();
                }
            }
            let reads = Self::replaced_reads(&job.replacement_targets);
            job.steps.extend(reads);
        }
        for ((_, placement, _), legs) in rows.iter().zip(&kept) {
            if !legs.is_empty() {
                job.owed
                    .put_backs
                    .insert(placement.client_order_id.clone(), legs.clone());
            }
        }
        let (normal, special): (Vec<_>, Vec<_>) = rows
            .into_iter()
            .zip(needs)
            .partition(|((family, ..), _)| *family == 0);
        Self::push_placements(job, normal.into_iter().map(|(row, _)| row).collect())?;
        for (row, need) in special {
            if let Some(need) = need {
                send_through(job, &mut chunks, need);
            }
            Self::push_placements(job, vec![row])?;
        }
        job.steps.extend(chunks.into_iter().map(|(_, step)| step));
        Ok(())
    }
    fn push_placements(job: &mut Job, rows: Vec<(u8, Placement, Order)>) -> Result<(), String> {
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
    /// The unnamed entry that a cancel of `id`, its inline leg, would end with it.
    fn entry_it_would_end(
        &self,
        store: &safe_cex_engine::Store,
        ids: &[String],
        id: &str,
    ) -> Option<String> {
        let entry = match store.order(id) {
            Some(order) => self
                .account
                .sources
                .get(id)
                .filter(|source| {
                    matches!(order.kind, OrderType::StopLoss | OrderType::TakeProfit)
                        && !matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled)
                        && source.tpsl_id.is_empty()
                        && !source.order_id.is_empty()
                })
                .map(|source| source.order_id.clone()),
            None if self.trading.acknowledged.contains_key(id) => None,
            None => inline_leg_of(store, id).map(str::to_owned),
        };
        entry.filter(|entry| !ids.contains(entry))
    }
    /// Which cancels one part can hold: the job batches BloFin's plain, TP/SL and trigger orders
    /// apart, with its pause between two requests.
    pub(crate) fn shared_cancel(&self, order: &Order) -> CancelGroup {
        let native = order.id.split("__").next().unwrap_or(&order.id);
        let replaced = |(old, ..): &(String, _, _)| old.as_str() == native;
        let source = self.account.sources.get(&order.id);
        let inline = source.is_none_or(|s| s.tpsl_id.is_empty());
        // One half of a pair leaves by an edit of its order, which only a part of its own sends: in a
        // shared request the whole order went, and the position had no stop until it was placed again.
        let pair = source.is_some_and(|s| !inline && s.tp > 0.0 && s.sl > 0.0);
        // A leg attached to its entry goes by that entry's cancel, and a replaced order
        // cancels its successors: calls and results of that order alone.
        if native != order.id && inline
            || pair
            || matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled)
            || self.trading.restored.iter().any(replaced)
        {
            return CancelGroup::ALONE;
        }
        CancelGroup {
            key: 1,
            max: usize::MAX,
            one_symbol: false,
        }
    }
    fn cancel_targets(&self, cx: &Cx<'_, Pending>, ids: &[String]) -> Result<Vec<Target>, String> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for id in ids {
            let Some(order) = cx.store.order(id) else {
                if let Some(target) = self.trading.acknowledged.get(id) {
                    if seen.insert((target.family, target.id.clone())) {
                        // An acknowledged id ends the same rows and copies as a listed one.
                        let store_ids = cancel_store_ids(cx.store, ids, target.family, &target.id);
                        out.push(Target {
                            store_ids,
                            ..target.clone()
                        });
                    }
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
                let real = id.split("__").next().unwrap_or(id);
                if seen.insert((family, real.to_string())) {
                    // Rows and copies sharing the native id end with its answer, never reopened.
                    let store_ids = cancel_store_ids(cx.store, ids, family, real);
                    out.push(Target {
                        id: real.to_string(),
                        inst_id: m.id.clone(),
                        family,
                        store_ids,
                        named: vec![],
                        filled: order.filled,
                        filled_native: order
                            .extra
                            .as_ref()
                            .and_then(|e| e.filled_in_placement_units)
                            .unwrap_or(order.filled / m.contract_size.unwrap_or(1.0)),
                        bracket: None,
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
            let real = id.split("__").next().unwrap_or(id);
            let source = self.account.sources.get(id);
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
            if seen.insert((family, real.to_string())) {
                let store_ids = cancel_store_ids(cx.store, ids, family, real);
                let native_order = cx.store.order(real).unwrap_or(order);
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
                    named: vec![],
                    filled: native_order.filled,
                    filled_native,
                    bracket: None,
                });
            }
        }
        for target in &mut out {
            let named = |id: &&String| **id == target.id || target.store_ids.contains(id);
            target.named = ids.iter().filter(named).cloned().collect();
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
        reference: StopTriggerType,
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
        let slot = match order.kind {
            OrderType::TakeProfit => Some(0),
            OrderType::StopLoss => Some(1),
            _ => None,
        };
        let carried_in = |s: &account::Source| slot.is_some_and(|i| s.carried[i]);
        // Master's original: the leg's own stored source, where a carried one reads as the
        // last master stored for the row that omitted it.
        let kind = match (order.kind, source) {
            (_, Some(s)) if carried_in(s) => "",
            (OrderType::StopLoss, Some(s)) => s.sl_type.as_str(),
            (OrderType::TakeProfit, Some(s)) => s.tp_type.as_str(),
            (_, Some(s)) => s.trigger_price_type.as_str(),
            (_, None) => "",
        };
        let original_reference = match kind {
            "mark" => StopTriggerType::MarkPrice,
            "index" => StopTriggerType::IndexPrice,
            _ => StopTriggerType::LastPrice,
        };
        // The entry's source the replacement is built from: a carried one adds master's last.
        let entry_carried = parent
            .as_ref()
            .and_then(|p| self.account.sources.get(&p.id))
            .is_some_and(carried_in);
        let mut references = Vec::new();
        for candidate in [Some(original_reference), Some(reference)]
            .into_iter()
            .chain([entry_carried.then_some(StopTriggerType::LastPrice)])
            .flatten()
        {
            if !references.contains(&candidate) {
                references.push(candidate);
            }
        }
        // A leg acts only once its entry has filled; a standalone stop acts at once.
        let live = leg && parent.as_ref().is_none_or(|p| p.filled > 0.0);
        let below =
            live.then(|| (order.kind == OrderType::StopLoss) == (order.side == OrderSide::Sell));
        let guard = StopGuard {
            order: order.clone(),
            parent: parent.clone(),
            trigger,
            references,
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
    /// The trigger reference a replacement sends for the edited `kind`; BloFin's default last
    /// when it names none. The cancel guard checks this one, not the leg's stored copy.
    fn sent_reference(rows: &[(u8, Placement, Order)], kind: OrderType) -> StopTriggerType {
        let leg = |protection: &Protection| match kind {
            OrderType::StopLoss => protection.sl_trigger_price_type.clone(),
            OrderType::TakeProfit => protection.tp_trigger_price_type.clone(),
            _ => None,
        };
        // A guarded leg's replacement is its entry or standalone order, whose top-level
        // protection holds the leg; a conditional's legs are not orders of their own.
        let sent = rows.iter().find_map(|(_, p, _)| match kind {
            OrderType::Conditional => p.trigger_price_type.clone(),
            _ => leg(&p.protection),
        });
        match sent.as_deref() {
            Some("mark") => StopTriggerType::MarkPrice,
            Some("index") => StopTriggerType::IndexPrice,
            _ => StopTriggerType::LastPrice,
        }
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
        let Effect::Cancel(targets) = &request.step.effect else {
            return Ok(());
        };
        let Some(active) = self
            .trading
            .jobs
            .iter()
            .find(|active| active.job.command == request.command && !active.job.restoring)
        else {
            return Ok(());
        };
        if active
            .job
            .protection_changed(targets, store, &self.account.sources)
        {
            return Err(VenueError::new(PROTECTION_CHANGED));
        }
        match &active.job.guard {
            Some(guard) => guard.validate(store, release.time.raw_ms),
            None => Ok(()),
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
            new_tp_trigger_price_type: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            new_sl_trigger_price: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            new_sl_trigger_price_type: Option<&'a str>,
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
            new_tp_trigger_price_type: None,
            new_sl_trigger_price: None,
            new_sl_trigger_price_type: None,
        };
        let mut level_edit = None;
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
            [
                body.new_tp_trigger_price_type,
                body.new_sl_trigger_price_type,
            ] = kept_trigger_types(source);
            for (sent, carried, name) in [
                (
                    body.new_tp_trigger_price_type,
                    source.carried[0],
                    "tpTriggerPriceType",
                ),
                (
                    body.new_sl_trigger_price_type,
                    source.carried[1],
                    "slTriggerPriceType",
                ),
            ] {
                if let Some(kind) = sent.filter(|_| !carried) {
                    texts.push((name, kind.to_owned()));
                }
            }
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
            fields.push((
                if sl {
                    "slTriggerPrice"
                } else {
                    "tpTriggerPrice"
                },
                trigger,
            ));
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
            // A level edit keeps each leg's reference type, as BloFin documents.
            texts.extend(stored_leg_types(source));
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
            level_edit = Some(LevelEdit {
                symbol: format!(
                    "{} {}",
                    order.symbol,
                    if sl { "stop" } else { "take profit" }
                ),
                inst_id: source.inst_id.clone(),
                order_id: source.order_id.clone(),
                sl,
                trigger,
            });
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
                for (trigger, order_price, name) in [
                    (source.tp, source.tp_order_price, "tpOrderPrice"),
                    (source.sl, source.sl_order_price, "slOrderPrice"),
                ] {
                    if trigger > 0.0 && order_price != 0.0 {
                        fields.push((name, order_price));
                    }
                }
                texts.extend(stored_leg_types(source));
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
        if level_edit.is_none()
            && body.new_size.is_none()
            && body.new_price.is_none()
            && body.new_trigger_price.is_none()
            && body.new_tp_trigger_price.is_none()
            && body.new_sl_trigger_price.is_none()
        {
            return Err("BloFin amend has nothing to change".into());
        }
        let level = level_edit.is_some();
        // An unnamed level is read first, and that read completes the body.
        let (native_body, level_read) = match level_edit {
            None => (
                serde_json::to_string(&body).map_err(|e| e.to_string())?,
                None,
            ),
            Some(edit) => {
                let level = &source.levels[usize::from(edit.sl)];
                (edit.body(level)?, level.is_empty().then_some(edit))
            }
        };
        let level_read = level_read.map(|edit| Step {
            write_index: None,
            placement: None,
            receipts: Vec::new(),
            orders: Vec::new(),
            path: read,
            body: String::new(),
            effect: Effect::ReadLevel(Box::new(edit)),
            delay: 0.0,
        });
        let amend = Step {
            write_index: None,
            placement: None,
            receipts: Vec::new(),
            orders: Vec::new(),
            path,
            body: native_body,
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
                level,
            },
            delay: 0.0,
        };
        let verify = Step {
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
                fields,
                texts,
                rows,
                leg: leg_edit,
                planned: self.account.source_writes,
            })),
            delay: 0.0,
        };
        Ok(Some(
            level_read.into_iter().chain([amend, verify]).collect(),
        ))
    }
    /// A proven native edit moves its stored rows and sources at once: with the
    /// private socket down no frame follows, and a REST census may not run (TEAL-216).
    /// A fence keeps a frame sent before the edit from moving it back.
    fn apply_proven_amend(&mut self, cx: &mut Cx<'_, Pending>, check: &AmendCheck) {
        let changed = |before: f64, after: f64| {
            (!crate::account::near(before, after)).then_some((before, after))
        };
        // An attached leg row sees no frame of its own: its entry's frame moves only the
        // source. A source not reading this edit's trigger is newer than the proof if it
        // reads otherwise than planned, or was written since (an edit back to it).
        if let Some((sl, observed, trigger)) = check.leg {
            let (key, id) = (check.key.0, check.key.1.as_str());
            let account = &self.account;
            if account.sources.iter().any(|(store_id, source)| {
                let named = match key {
                    "tpslId" => source.tpsl_id == id,
                    _ => source.order_id == id,
                };
                let slot = if sl { source.sl } else { source.tp };
                let written = account
                    .source_written
                    .get(store_id)
                    .is_some_and(|&seq| seq > check.planned);
                named
                    && changed(slot, trigger).is_some()
                    && (written || changed(slot, observed).is_some())
            }) {
                return;
            }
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
                self.account
                    .fence_amend(&row.id, (before.price, before.amount), after);
            }
        }
        // The next edit reads its sibling trigger back from these sources.
        if let Some((sl, _, trigger)) = check.leg {
            let (key, id) = (check.key.0, check.key.1.as_str());
            for source in self
                .account
                .sources
                .values_mut()
                .filter(|source| match key {
                    "tpslId" => source.tpsl_id == id,
                    _ => source.order_id == id,
                })
            {
                *if sl { &mut source.sl } else { &mut source.tp } = trigger;
            }
        }
        cx.store.invalidate_order_snapshots();
    }
    /// A proven leg removal ends the leg's row, and the kept leg's source stops naming it, so
    /// the next edit does not expect it. A row moved since planning is a newer edit.
    fn apply_removed_leg(&mut self, cx: &mut Cx<'_, Pending>, leg: &RemovedLeg) {
        if cx
            .store
            .order(&leg.id)
            .is_some_and(|row| !crate::account::near(row.price, leg.price))
        {
            return;
        }
        cx.store.set_order_status(&leg.id, OrderStatus::Canceled);
        self.account.sources.remove(&leg.id);
        self.account.source_written.remove(&leg.id);
        for source in self.account.sources.values_mut() {
            if source.tpsl_id == leg.tpsl_id {
                source.clear_leg(leg.kind);
            }
        }
        cx.store.invalidate_order_snapshots();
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
        let order = cx.store.order(id)?;
        let leg = order.kind;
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
            new_tp_trigger_price_type: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            new_sl_trigger_price: Option<&'static str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            new_sl_trigger_price_type: Option<&'a str>,
        }
        let [tp_type, sl_type] = self
            .account
            .sources
            .get(id)
            .map_or([None; 2], kept_trigger_types);
        // BloFin: a trigger price of 0 removes that leg.
        let removing_tp = leg == OrderType::TakeProfit;
        let body = Amend {
            inst_id: &target.inst_id,
            tpsl_id: &target.id,
            new_tp_trigger_price: removing_tp.then_some("0"),
            new_tp_trigger_price_type: tp_type.filter(|_| !removing_tp),
            new_sl_trigger_price: (!removing_tp).then_some("0"),
            new_sl_trigger_price_type: sl_type.filter(|_| removing_tp),
        };
        let amend = Step {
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
            write_index: None,
            placement: None,
            receipts: Vec::new(),
            orders: Vec::new(),
            path: TPSL_PENDING,
            body: String::new(),
            effect: Effect::VerifyTpsl(Box::new(RemovedLeg {
                inst_id: target.inst_id.clone(),
                tpsl_id: target.id.clone(),
                id: id.clone(),
                symbol: order.symbol.clone(),
                kind: leg,
                price: order.price,
            })),
            delay: 0.0,
        };
        Some((amend, verify))
    }
    /// A refused cancel row leaves its TP/SL order resting: putting its kept leg
    /// back would duplicate that protection, so the put-back is never sent.
    fn skip_put_backs(job: &mut Job, target: &Target, message: &str) -> bool {
        let skipped: Vec<&str> = job
            .owed
            .sibling_put_backs
            .iter()
            .filter(|(kept, _)| target.store_ids.contains(kept))
            .map(|(_, client_order_id)| client_order_id.as_str())
            .collect();
        let is_skipped = |step: &Step| {
            step.placement.as_ref().is_some_and(|write| {
                write
                    .payloads
                    .iter()
                    .all(|p| skipped.contains(&p.client_order_id.as_str()))
            })
        };
        let (dropped, kept): (Vec<Step>, Vec<Step>) = std::mem::take(&mut job.steps)
            .into_iter()
            .partition(is_skipped);
        job.steps = kept.into();
        if dropped.is_empty() {
            return false;
        }
        let words = format!(
            "BloFin didn’t cancel TP/SL order {} ({message}). It is still open, so its other leg was not placed again",
            target.id
        );
        for step in dropped {
            let error = Box::new(not_sent(words.clone()));
            let count = step.element_count();
            // It never left, so an account must not call it refused by BloFin.
            if let Some(index) = step.write_index {
                job.owed.unreleased.extend(index..index + count);
            }
            let results = vec![ElementResult::NotSent { error: Some(error) }; count];
            job.settle_write(step.write_index, results);
        }
        job.owed.put_back_skipped = Some(match job.owed.put_back_skipped.take() {
            Some(earlier) => format!("{earlier}; {words}"),
            None => words,
        });
        true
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
    fn replacement(
        &self,
        cx: &Cx<'_, Pending>,
        order: &Order,
        price: Option<f64>,
        amount: Option<f64>,
    ) -> Result<Vec<(u8, Placement, Order)>, String> {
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
            }
            return Ok(rows);
        }
        if order.kind == OrderType::Conditional && source.is_none() {
            return Err(
                "The BloFin trigger’s details need to load before it can be replaced".into(),
            );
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
            replaces_order_id: None,
        };
        self.placement(cx, &raw, source, true)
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
        self.trading.acknowledged.retain(|id, _| {
            !cx.store
                .orders()
                .iter()
                .any(|o| o.id == *id || o.attached_to() == Some(id.as_str()))
        });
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
        let work = self.work(cx, &command);
        if self.next_up(cx.store, Some(&work)) != Some(self.trading.queue.len()) {
            if let Err(reason) = cx.park_preflight(&preflight) {
                let _ = cx.fail_preflight(&preflight, not_sent(reason.venue_error().message));
                return;
            }
            self.trading.queue.push_back(Queued {
                preflight,
                command,
                deadline,
                work,
            });
            return;
        }
        self.start_job(cx, preflight, command, work);
    }
    /// What a command does, for the rule on what may pass an unanswered write.
    fn work(&self, cx: &Cx<'_, Pending>, command: &Command) -> Work {
        let capabilities = self.capabilities();
        let mut work = Work::of(command, cx.store, &|order| {
            capabilities.reduce_only_enforced(cx.store, order)
        });
        // BloFin keeps both full-position legs of a side in one order, so writes to either never cross.
        let whole = |symbol: &str, side| format!("whole {symbol} {side:?}");
        let mut row = |id: &str| {
            // The two legs of one TP/SL order share its native ID.
            work.names(id.split("__").next().unwrap_or(id));
            if let Some(order) = cx.store.order(id).or_else(|| cx.store.lost_order(id))
                && order.amount <= 0.0
                && matches!(order.kind, OrderType::StopLoss | OrderType::TakeProfit)
            {
                work.names(whole(&order.symbol, order.side));
            }
        };
        match command {
            Command::CancelOrders { ids, .. } | Command::CancelOrdersWithoutStop { ids, .. } => {
                ids.iter().for_each(|id| row(id));
            }
            Command::AmendOrder { id, .. } => row(id),
            Command::PlaceOrders { orders, .. } => {
                for order in orders.iter().filter(|order| {
                    order.amount == 0.0
                        && matches!(order.kind, OrderType::StopLoss | OrderType::TakeProfit)
                }) {
                    work.names(whole(&order.symbol, order.side));
                }
            }
            _ => {}
        }
        work
    }
    /// The queued command that may start now; `last` stands behind all of them.
    fn next_up(&self, store: &safe_cex_engine::Store, last: Option<&Work>) -> Option<usize> {
        let under_way: Vec<_> = self.trading.jobs.iter().map(|job| &job.work).collect();
        let queue: Vec<_> = (self.trading.queue.iter().map(|queued| &queued.work))
            .chain(last)
            .collect();
        beside::next(&under_way, &queue, store, true)
    }
    fn take_job(&mut self, wanted: impl Fn(&Active) -> bool) -> Option<Active> {
        let index = self.trading.jobs.iter().position(wanted)?;
        Some(self.trading.jobs.swap_remove(index))
    }
    fn plan_trade(
        &self,
        cx: &Cx<'_, Pending>,
        command: Command,
    ) -> (CommandId, Result<Job, String>) {
        let command_id = match &command {
            Command::PlaceOrders { command, .. }
            | Command::CancelOrders { command, .. }
            | Command::CancelOrdersWithoutStop { command, .. }
            | Command::CoverFilledPart { command, .. }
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
                Command::CancelOrders { .. }
                | Command::CancelOrdersWithoutStop { .. }
                | Command::CoverFilledPart { .. }
                | Command::CancelSymbolOrders { .. } => Intent::Cancel,
                _ => Intent::Setting,
            };
            let mut job = Job::new(command_id, intent);
            let without_stop = matches!(command, Command::CancelOrdersWithoutStop { .. });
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
                        rows.extend(self.placement(cx, opts, None, false)?);
                    }
                    // Combine an existing opposite full-position leg before writing.
                    let mut kept = vec![Vec::new(); rows.len()];
                    for ((family, p, order), kept) in rows.iter_mut().zip(&mut kept) {
                        if *family != 1 || order.amount != 0.0 {
                            continue;
                        }
                        let caller = orders
                            .iter()
                            .any(|o| o.client_order_id.as_ref() == Some(&p.client_order_id));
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
                            p.protection
                                .merge_leg(opposite, self.account.sources.get(&opposite.id));
                            job.kept_protection.push(KeptProtection::new(
                                opposite,
                                self.account.sources.get(&opposite.id),
                            ));
                            kept.push(opposite.id.clone());
                        }
                    }
                    // A merge whose held legs fall in different cancel chunks would strand the
                    // first if a later one is refused (TEAL-868). Master's chunks stay byte for
                    // byte: from the first chunk such a merge touches, every chunk is withheld whole.
                    // Placements that put no held leg back still go.
                    let cancel_ids: Vec<String> = kept.iter().flatten().cloned().collect();
                    let targets = self.cancel_targets(cx, &cancel_ids)?;
                    let mut chunks = Job::new(command_id, intent);
                    Self::add_cancels(&mut chunks, targets.clone());
                    let touched = |legs: &Vec<String>| -> HashSet<usize> {
                        legs.iter()
                            .filter_map(|leg| {
                                chunks.steps.iter().position(|step| {
                                    matches!(&step.effect, Effect::Cancel(targets)
                                        if targets.iter().any(|t| t.store_ids.contains(leg)))
                                })
                            })
                            .collect()
                    };
                    // A withheld chunk stands for a chunk that failed in master's order: every
                    // later chunk is withheld too, with each merge that needs one of them.
                    let withheld: HashSet<usize> = kept
                        .iter()
                        .map(touched)
                        .filter(|chunks| chunks.len() > 1)
                        .flatten()
                        .min()
                        .map_or_else(HashSet::new, |first| (first..chunks.steps.len()).collect());
                    let mut refused = Vec::new();
                    let mut sent_rows = Vec::new();
                    let mut sent_kept = Vec::new();
                    for (row, legs) in rows.into_iter().zip(kept) {
                        if touched(&legs).iter().any(|c| withheld.contains(c)) {
                            if !refused.contains(&row.2.symbol) {
                                refused.push(row.2.symbol);
                            }
                        } else {
                            sent_rows.push(row);
                            sent_kept.push(legs);
                        }
                    }
                    if !refused.is_empty() {
                        let message = format!(
                            "BloFin shows more than one whole-position TP/SL to merge, so the orders for {} were not sent.",
                            refused.join(", ")
                        );
                        if sent_rows.is_empty() {
                            return Err(format!("{message} Check Open Orders."));
                        }
                        job.refused = Some(message);
                    }
                    self.add_cancels_and_restores(
                        &mut job, targets, sent_rows, sent_kept, &withheld,
                    )?;
                }
                Command::CancelOrders { mut ids, .. }
                | Command::CancelOrdersWithoutStop { mut ids, .. } => {
                    job.owed.named.clone_from(&ids);
                    for (old, new, _) in &self.trading.restored {
                        if ids
                            .iter()
                            .any(|id| id.split("__").next() == Some(old.as_str()))
                        {
                            let added = new.iter().filter(|n| !ids.contains(n));
                            let added = added.map(|new| (new.clone(), old.clone()));
                            job.owed.successors.extend(added);
                            ids.extend(
                                new.iter()
                                    .filter(|n| !ids.contains(n))
                                    .cloned()
                                    .collect::<Vec<_>>(),
                            );
                        }
                    }
                    job.names_cancels = true;
                    // An inline leg's native cancel target is its entry: alone, that cancel
                    // ends the entry. No removal of only the leg is proven, so it stays.
                    let store = &*cx.store;
                    let kept: Vec<(String, String)> = ids
                        .iter()
                        .filter_map(|id| {
                            self.entry_it_would_end(store, &ids, id)
                                .map(|entry| (id.clone(), entry))
                        })
                        .collect();
                    let alone = ids.iter().all(|id| kept.iter().any(|(leg, _)| leg == id));
                    let listed = kept.iter().any(|(leg, _)| store.order(leg).is_some());
                    if !kept.is_empty() && (!alone || listed) {
                        let words = kept
                            .iter()
                            .map(|(leg, entry)| {
                                format!("Order {leg} is attached to order {entry}, so it wasn’t cancelled: BloFin would cancel the entry with it. Edit it, or cancel the entry.")
                            })
                            .collect::<Vec<_>>()
                            .join(" ");
                        if alone {
                            return Err(words);
                        }
                        ids.retain(|id| !kept.iter().any(|(leg, _)| leg == id));
                        job.stayed.push(words);
                    }
                    let mut preserved = Vec::new();
                    let mut kept = Vec::new();
                    let mut seen = HashSet::new();
                    for id in &ids {
                        let real = id.split("__").next().unwrap_or(id);
                        // A leg of a pending entry is the entry's own; only a tpsl order's legs are siblings.
                        let entry_leg = cx.store.order(real).is_some_and(|o| {
                            !matches!(o.kind, OrderType::StopLoss | OrderType::TakeProfit)
                        });
                        if let Some(order) = cx.store.order(id)
                            && !entry_leg
                            && !matches!(order.status, OrderStatus::Closed | OrderStatus::Canceled)
                            && matches!(order.kind, OrderType::StopLoss | OrderType::TakeProfit)
                        {
                            // One tpsl id carries both legs: cancelling one cancels the other, which
                            // goes back at its own size (ruled), or at full size when it was positional.
                            for sibling in cx.store.orders().iter().filter(|o| {
                                !matches!(o.status, OrderStatus::Closed | OrderStatus::Canceled)
                                    && o.id != *id
                                    && !ids.contains(&o.id)
                                    && o.id.split("__").next() == Some(real)
                                    && matches!(o.kind, OrderType::StopLoss | OrderType::TakeProfit)
                            }) {
                                if seen.insert(sibling.id.clone()) {
                                    job.kept_protection.push(KeptProtection::new(
                                        sibling,
                                        self.account.sources.get(&sibling.id),
                                    ));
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
                                        job.owed
                                            .sibling_put_backs
                                            .push((sibling.id.clone(), p.client_order_id.clone()));
                                    }
                                    kept.extend(rows.iter().map(|_| vec![sibling.id.clone()]));
                                    preserved.extend(rows);
                                }
                            }
                        }
                    }
                    let targets = self.cancel_targets(cx, &ids)?;
                    let amend = self.single_leg_amend(cx, &ids, &targets, !preserved.is_empty());
                    let mut plain = Vec::new();
                    let mut entries = Vec::new();
                    for target in targets {
                        match self.may_need_cover(cx, &target, &ids) {
                            Some(entry) if !without_stop => entries.push((entry, target)),
                            _ => {
                                if target.family == 0 {
                                    job.gave_up.push(target.id.clone());
                                }
                                plain.push(target);
                            }
                        }
                    }
                    let targets = plain;
                    if !entries.is_empty() {
                        job.cover = Some(Box::new(cover::Cover::new(
                            cover::Purpose::Cancel,
                            entries,
                            &job.owed,
                        )));
                    }
                    self.add_cancels_and_restores(
                        &mut job,
                        targets,
                        preserved,
                        kept,
                        &HashSet::new(),
                    )?;
                    // Preserve the existing native fast path and its cancel/re-place
                    // fallback for the surviving sibling.
                    if let Some((step, verify)) = amend {
                        job.amend_fallback = std::mem::take(&mut job.steps);
                        job.replacing_stop = None;
                        job.amend_verify = Some(verify);
                        job.steps.push_back(step);
                    }
                    // Every other named order had already ended: only the legs are left to answer.
                    if job.steps.is_empty() && job.cover.is_none() && !job.stayed.is_empty() {
                        return Err(job.stayed.join(" "));
                    }
                }
                Command::CoverFilledPart { id, .. } => {
                    job.cover = self.keep_cover(cx, &id)?;
                }
                Command::CancelSymbolOrders { symbol, .. } => {
                    let ids = cx
                        .store
                        .orders()
                        .iter()
                        .filter(|o| {
                            o.symbol == symbol
                                && !matches!(
                                    o.status,
                                    OrderStatus::Closed
                                        | OrderStatus::Canceled
                                        | OrderStatus::Creating
                                )
                        })
                        .map(|o| o.id.clone())
                        .chain(
                            self.trading
                                .acknowledged
                                .iter()
                                .filter(|(_, t)| {
                                    cx.store.market(&symbol).is_some_and(|m| m.id == t.inst_id)
                                })
                                .map(|(id, _)| id.clone()),
                        )
                        .collect::<Vec<_>>();
                    let targets = self.cancel_targets(cx, &ids)?;
                    job.gave_up
                        .extend(targets.iter().map(|target| target.id.clone()));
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
                            } else if sibling.kind != order.kind {
                                p.protection
                                    .merge_leg(sibling, self.account.sources.get(&sibling.id));
                            }
                        }
                    }
                    let sent = Self::sent_reference(&rows, order.kind);
                    Self::add_cancels(&mut job, self.cancel_targets(cx, &[id])?);
                    self.add_placements(&mut job, rows)?;
                    self.guard_replacement(cx, &mut job, order, price, sent)?;
                    if attached {
                        job.cover = self.edit_cover(cx, order, price)?;
                    }
                    if job.cover.is_some() {
                        job.after_cover = std::mem::take(&mut job.steps);
                    }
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
    fn start_job(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        preflight: Preflight,
        command: Command,
        mut work: Work,
    ) {
        let mut job = match self.plan_trade(cx, command).1 {
            Ok(job) => job,
            Err(error) => {
                let _ =
                    cx.fail_preflight(&preflight, not_sent(error).kind(ErrorKind::InvalidInput));
                return self.next_job(cx);
            }
        };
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
        if self.trading.told_cut.len() >= TOLD_KEPT {
            self.trading.told_cut.clear();
        }
        self.trading.told_cut.extend(job.gave_up.drain(..));
        if job.steps.is_empty() && job.cover.is_none() {
            let _ = cx.done_empty_plan(&preflight, "[]".into());
            return self.next_job(cx);
        }
        // A filled part's separate stop is sized by the position, which a close would change.
        work.holds |= job.cover.is_some();
        let active = Active {
            preflight,
            plan: None,
            work,
            job,
        };
        self.drive(cx, active, At::Entry);
    }
    /// Advances a job from `at`: abort on execution progress, admit
    /// or continue the next call, or settle.
    fn drive(&mut self, cx: &mut Cx<'_, Pending>, mut active: Active, at: At<'_>) {
        let current = match &at {
            At::Data(slot, context) => Some((*slot, *context)),
            _ => None,
        };
        if let Err(error) = self.cover_next(cx, &mut active.job) {
            return self.end(cx, active, current, error);
        }
        let Some(step) = active.job.steps.pop_front() else {
            return self.finish(cx, active, current);
        };
        if matches!(step.effect, Effect::Place { .. } | Effect::Verify(_))
            && active.job.cover.is_none()
            && active.job.replacement_targets.iter().any(|target| {
                self.filled_native(&target.id) > target.filled_native
                    || cx.store.order(&target.id).is_some_and(|o| {
                        o.status == OrderStatus::Closed || o.filled > target.filled
                    })
            })
        {
            let error = VenueError::new("BloFin replacement aborted after execution progress");
            return self.end(cx, active, current, error);
        }
        let next = serial(&step);
        let slot = match at {
            At::Entry => {
                let Some((credential, _)) = self.trade_identity(CredentialRole::Mutation) else {
                    active.job.steps.push_front(step);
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
                        // Not sent: it stays queued, so the ending names it.
                        active.job.steps.push_front(step);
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
                        active.job.steps.push_front(step);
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
        let write_index = step.write_index;
        if let Some(index) = write_index {
            let count = step.element_count();
            active.job.pending_write = Some((index, count));
            for offset in 0..count {
                active.job.record_write(
                    index + offset,
                    ElementResult::Unknown {
                        error: Box::new(unknown("Write dispatched; awaiting outcome")),
                    },
                );
            }
        }
        let plan = active.plan.clone().expect("admitted Plan");
        let narrowed = matches!(
            (active.job.intent, step.intent()),
            (Intent::Place, Intent::Cancel) | (Intent::Amend, Intent::Place)
        );
        let covering = step.is_place()
            && active.job.intent == Intent::Cancel
            && active
                .job
                .cover
                .as_ref()
                .is_some_and(|cover| cover.placing());
        let context = if covering {
            cx.plan_cancel_cover_leg_context(&plan, &slot, &step.orders)
        } else if narrowed {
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
        } else if let Some(words) = active
            .job
            .cover
            .as_ref()
            .filter(|_| !step.read())
            .and_then(|cover| cover.if_lost())
        {
            active.job.owed.staged = true;
            let _ = cx.present_plan_failure(&plan, words);
        } else if let Some(words) = active.job.unknown_words(None, Some(&step)) {
            active.job.owed.staged = true;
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
                    // A row that already ended stays ended, so the release check sees it.
                    if cx.store.order(id).is_some_and(|o| {
                        !matches!(o.status, OrderStatus::Closed | OrderStatus::Canceled)
                    }) {
                        cx.store.set_order_status(id, OrderStatus::Canceling);
                        active.job.canceling.push(id.clone());
                    }
                }
            }
            Effect::AmendTpsl
            | Effect::NativeAmend { .. }
            | Effect::VerifyTpsl(_)
            | Effect::ReadLevel(_)
            | Effect::VerifyAmend(_)
            | Effect::Verify(_)
            | Effect::Cover(_)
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
        } else if let Effect::ReadLevel(edit) = &step.effect {
            (
                Method::Get,
                format!(
                    "{}?instId={}&orderId={}",
                    step.path, edit.inst_id, edit.order_id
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
        } else if let Effect::Cover(read) = &step.effect {
            (Method::Get, read.path())
        } else if let Effect::VerifyTpsl(leg) = &step.effect {
            (
                Method::Get,
                format!(
                    "{}?instId={}&tpslId={}",
                    step.path, leg.inst_id, leg.tpsl_id
                ),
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
        for receipt in &step.receipts {
            active.work.names(receipt.identity.as_str());
        }
        let command = active.job.command;
        cx.command_progress(command, step.receipts.clone());
        let url = format!("{}{}", self.host(), path);
        let request = Request {
            command,
            slot,
            context: context.clone(),
            step,
            write_index,
            effect_write,
        };
        active.work.more = active.job.sends_more();
        self.trading.jobs.push(active);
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
                let mut jobs = self.trading.jobs.iter_mut();
                if let Some(active) = jobs.find(|active| active.job.command == command) {
                    active.job.report.issued = Some(request);
                }
                self.next_job(cx);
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
        // Never released, even over budget: a put-back's leg is definitely gone.
        let unreleased = error.outcome == Some(Outcome::NotSent);
        let mut error = error;
        let wrote = active
            .job
            .writes
            .as_ref()
            .is_some_and(|w| !w.outcomes().is_empty());
        if active.job.cover.is_some()
            && wrote
            && let Err(told) = self.cover_failed(cx, &mut active.job, error.clone(), false)
        {
            error = told;
        }
        if active.job.restoring {
            error.protection =
                (!unknown).then_some(safe_cex_engine::error::Protection::Unprotected);
            error.presents = true;
        }
        let recorded = error.message.clone();
        let mut error = active.job.failure(cx, error);
        self.cleanup_job(cx, &active.job);
        // Every terminal of a command that owes protection gives the job's own account.
        let words = if error.outcome == Some(Outcome::Unknown) {
            active.job.unknown_words(Some(&error.message), None)
        } else {
            let own = active.job.cover.as_ref().map(|_| recorded.clone());
            active.job.definite_words(&recorded).or(own)
        };
        match &active.plan {
            None => {
                if let Some(words) = words {
                    error.message = words;
                }
                let failed = cx.fail_preflight(&active.preflight, error);
                debug_assert!(failed.is_ok(), "Preflight terminal stranded");
            }
            Some(plan) => {
                if let Some((slot, context)) = current {
                    let finished = cx.finish_plan_call(plan, slot, context);
                    // As in `finish`: an oversized accepted ID leaves the call unsealable (State).
                    debug_assert!(
                        matches!(
                            finished,
                            Ok(()) | Err(safe_cex_engine::request_context::Error::State)
                        ),
                        "Plan call seal stranded"
                    );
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
                // Legs a refused put-back left cancelled, whatever else ended the command.
                let gone = std::mem::take(&mut active.job.owed.put_back_gone);
                let stop_gone = active
                    .job
                    .replacing_stop
                    .as_ref()
                    .filter(|(id, ..)| {
                        !gone.iter().any(|(leg, _)| leg == id)
                            && active.job.ids.is_empty()
                            && cx
                                .store
                                .order(id)
                                .is_none_or(|order| order.status == OrderStatus::Canceled)
                    })
                    .map(|(_, symbol, side, kind)| {
                        safe_cex_engine::error::stop_gone_text(symbol, *side, *kind, unknown)
                    })
                    .or(order_gone);
                if !gone.is_empty()
                    && (!unknown || unreleased)
                    && error.outcome != Some(Outcome::Unknown)
                {
                    error.protection = Some(safe_cex_engine::error::Protection::Unprotected);
                    // Protection presents the error's own words: keep the command's account.
                    if let Some(words) = &words {
                        error.message = words.clone();
                    }
                }
                let stop_gone = gone.into_iter().map(|(_, text)| text).fold(
                    stop_gone,
                    |note, leg| match note {
                        Some(note) if note.contains(&leg) => Some(note),
                        Some(note) => Some(format!("{note}; {leg}")),
                        None => Some(leg),
                    },
                );
                match words {
                    // BloFin presents its own Unknown; a definite one replaces the journal's.
                    Some(words) if error.outcome == Some(Outcome::Unknown) => error.message = words,
                    Some(words) => {
                        let _ = cx.override_plan_failure_message(plan, words);
                    }
                    None => {}
                }
                let failed = match stop_gone {
                    Some(note) => cx.fail_plan_noted(plan, error, &note),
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
        if let Some(error) = active.job.owed.stopped.take() {
            return self.end(cx, active, current, error);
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
        if let Some(refused) = &active.job.refused {
            let error = VenueError::new(format!("{refused} Check Open Orders."));
            return self.end(cx, active, current, error);
        }
        let skipped = active.job.owed.put_back_skipped.take();
        let refused = active.job.owed.tpsl_refused.take();
        if !active.job.stayed.is_empty()
            && !active.job.cancel_refused
            && skipped.is_none()
            && refused.is_none()
        {
            let others = " Your other orders were cancelled.";
            active.job.stayed[0].push_str(others);
        }
        let stayed = (!active.job.stayed.is_empty()).then(|| active.job.stayed.join(" "));
        if let Some(words) = skipped
            .into_iter()
            .chain(refused)
            .chain(stayed)
            .reduce(|a, b| format!("{a}; {b}"))
        {
            let error = VenueError::new(words).partial_ids(&active.job.ids);
            return self.end(cx, active, current, error);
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
                let old = guard.parent.as_ref().unwrap_or(&guard.order).id.clone();
                if self.trading.restored.len() >= RESTORED_KEPT {
                    self.trading.restored.pop_front();
                }
                self.trading.restored.push_back((
                    old.split("__").next().unwrap_or(&old).to_owned(),
                    active.job.ids.clone(),
                    guard.order.symbol.clone(),
                ));
            }
            let error = error.partial_ids(&active.job.ids);
            let error = active.job.failure(cx, error);
            let failed = cx.fail_plan(plan, error);
            debug_assert!(failed.is_ok(), "Plan terminal stranded");
            return self.next_job(cx);
        }
        let ids = serde_json::to_string(&active.job.ids).expect("order ids");
        let keeping = active.job.cover.as_ref().is_some_and(|cover| cover.keeps());
        let done = match keeping {
            true => cx.done_unwritten_plan(plan, ids),
            false => cx.done_plan(plan, ids),
        };
        if done.is_ok() {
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
                self.account.hedge_mode = *hedged;
                cx.store.set_hedged(*hedged);
                cx.hold_setting(SettingKey::Hedged);
            }
        }
    }
    /// Wakes the queued command that may start now, if any: a job ended or sent a write,
    /// or a position showed.
    pub(crate) fn next_job(&mut self, cx: &mut Cx<'_, Pending>) {
        while !self.trading.queue.is_empty()
            && let Some(index) = self.next_up(cx.store, None)
        {
            let Err(reason) = cx.request_preflight_ready(&self.trading.queue[index].preflight)
            else {
                return;
            };
            // One that cannot wake must not stall the others.
            let queued = self.trading.queue.remove(index).expect("queued command");
            let _ = cx.fail_preflight(&queued.preflight, not_sent(reason.venue_error().message));
        }
    }
    pub(crate) fn trading_preflight_ready(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        preflight: &Preflight,
    ) {
        let index = (self.trading.queue.iter())
            .position(|queued| queued.preflight.owner() == preflight.owner())
            .filter(|index| self.next_up(cx.store, None) == Some(*index));
        let Some(queued) = index.and_then(|index| self.trading.queue.remove(index)) else {
            // Another one is first by now.
            let _ = cx.park_preflight(preflight);
            return self.next_job(cx);
        };
        if queued.deadline.is_some_and(|deadline| cx.now >= deadline) {
            let error = safe_cex_engine::request_context::Error::TimedOut
                .venue_error()
                .outcome(Outcome::NotSent);
            let _ = cx.fail_preflight(&queued.preflight, error);
            return self.next_job(cx);
        }
        self.start_job(cx, queued.preflight, queued.command, queued.work);
    }
    /// A native pause ended: issue the next call on the slot it handed back.
    pub(crate) fn trading_plan_ready(&mut self, cx: &mut Cx<'_, Pending>, plan: &Plan) {
        let Some(active) = self.take_job(|active| {
            (active.plan.as_ref()).is_some_and(|own| own.owner() == plan.owner())
        }) else {
            return;
        };
        let slot = (cx.plan_slots(plan).ok()).and_then(|slots| slots.into_iter().next());
        match slot {
            Some(slot) => self.drive(cx, active, At::Ready(slot)),
            None => self.trading.jobs.push(active),
        }
    }
    /// The engine retired a trading owner itself: forget it, keep its job for
    /// restoration, and name the queued Preflight to wake.
    pub(crate) fn trading_retired(&mut self, owner: &HttpOwnerRetirement) -> Option<Preflight> {
        let queue = &mut self.trading.queue;
        let waited = queue.len();
        queue.retain(|queued| !owner.matches_preflight(&queued.preflight));
        let mut ended = queue.len() < waited;
        if let Some(active) = self.take_job(|active| owner.matches_preflight(&active.preflight)) {
            self.trading.retired.push(active.job);
            ended = true;
        }
        // Without the Store it cannot be said which may start: the first one finds out.
        let front = self.trading.queue.front().filter(|_| ended);
        front.map(|queued| queued.preflight.clone())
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
        let mut owed = None;
        for job in std::mem::take(&mut self.trading.retired) {
            if job.unproven_notice_owed {
                unknown_event(cx, job.command, &unknown("").message);
            }
            self.cleanup_job(cx, &job);
            cx.store.invalidate_order_snapshots();
            owed = Some(owed == Some(true) || job.join);
        }
        owed
    }
    /// A half-applied hedged join refreshes the account, as native's join did.
    fn refresh_retired(&mut self, cx: &mut Cx<'_, Pending>, join: bool) {
        self.reconcile_orders(cx);
        if join {
            self.refresh_account(cx);
        }
    }
    fn read_cover_again(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        mut active: Active,
        request: &Request,
        read: &cover::CoverRead,
    ) {
        let step = cover::read_step(read.clone());
        let next = serial(&step);
        active.job.steps.push_front(step);
        let plan = active.plan.clone().expect("live Plan");
        match cx.continue_serial_plan_after(
            &plan,
            &request.slot,
            &request.context,
            VERIFY_PAUSE_MS,
            next,
        ) {
            Ok(()) => self.trading.jobs.push(active),
            Err(reason) => {
                let error = VenueError::new(reason.venue_error().message);
                self.end(cx, active, Some((&request.slot, &request.context)), error)
            }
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
        let Some(mut active) =
            self.take_job(|active| active.job.command == request.command && active.plan.is_some())
        else {
            return;
        };
        let plan = active.plan.clone().expect("live Plan");
        if !request.step.read() {
            if !released {
                error.outcome = Some(Outcome::NotSent);
                error.message = venue_reason(
                    &error.message,
                    error.venue_code.as_deref().unwrap_or_default(),
                );
                active.job.settle_unreleased(&error);
                if request.step.is_tpsl_place() {
                    active.job.put_back_refused(cx.store, &request.step);
                }
                // Refused before release (the release check): the Plan still carries the
                // placements owed, on this call's slot (TEAL-868).
                if active.job.salvage(&error) {
                    let step = active.job.steps.pop_front().expect("a due placement");
                    match cx.continue_serial_plan(
                        &plan,
                        &request.slot,
                        &request.context,
                        serial(&step),
                    ) {
                        Ok(slot) => return self.issue(cx, active, slot, step),
                        Err(_) => active.job.steps.push_front(step),
                    }
                }
                // Nor does it end the other entries: this one stays, and says so.
                if active.job.cover.as_ref().is_some_and(|c| c.writing())
                    && error.kind != Some(ErrorKind::Timeout)
                {
                    match self.cover_failed(cx, &mut active.job, error, true) {
                        Ok(()) => {
                            let at = At::Data(&request.slot, &request.context);
                            return self.drive(cx, active, at);
                        }
                        Err(kept) => error = kept,
                    }
                }
            }
            if released {
                // The engine seals and reports this released call's loss.
                active.job.report.engine_owned();
                error.outcome = Some(Outcome::Unknown);
                if request.step.is_place() {
                    cx.store.invalidate_order_snapshots();
                }
                if request.step.is_tpsl_place() {
                    active.job.put_back_carried(&request.step);
                }
            }
            let _ = cx.finish_plan_failed_call(&plan, &request.slot, &request.context);
        } else if let Effect::Cover(read) = &request.step.effect {
            match self.cover_answer(cx, &mut active.job, read, None) {
                Ok(true) => return self.read_cover_again(cx, active, &request, read),
                Ok(false) => {
                    let at = At::Data(&request.slot, &request.context);
                    return self.drive(cx, active, at);
                }
                Err(kept) => error = kept,
            }
        }
        self.end(cx, active, None, error);
    }
    pub(crate) fn trade_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        response: Response<'_>,
    ) {
        // An answer goes to its own job, whichever passed it meanwhile.
        let Some(mut active) = self.take_job(|active| active.job.command == request.command) else {
            return;
        };
        let delivered = active
            .plan
            .as_ref()
            .is_some_and(|plan| cx.validate_plan_delivery(plan, &request.context).is_ok());
        if !delivered {
            self.trading.jobs.push(active);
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
                    Ok(()) => self.trading.jobs.push(active),
                    Err(reason) => {
                        let error = VenueError::new(reason.venue_error().message);
                        self.end(cx, active, current, error)
                    }
                };
            }
            let error = VenueError::new("BloFin replacement final order verification failed");
            return self.end(cx, active, current, error);
        }
        if let Effect::ReadLevel(edit) = &request.step.effect {
            let body = edit.level(&response).and_then(|level| edit.body(&level));
            return match (body, active.job.steps.front_mut()) {
                (Ok(body), Some(amend)) => {
                    amend.body = body;
                    self.drive(cx, active, At::Data(&request.slot, &request.context))
                }
                (body, _) => {
                    self.reconcile_orders(cx);
                    let why = body.err().unwrap_or_else(|| "nothing was edited".into());
                    self.end(cx, active, current, not_sent(why))
                }
            };
        }
        if let Effect::VerifyAmend(check) = &request.step.effect {
            let fault = amend_mismatch(&response, check);
            // BloFin reports an amend's result on its orders channel (`amendResult`), so a
            // read straight after the ack can predate the edit (Sentry ETG): read it again.
            let again = !matches!(
                fault,
                None | Some(ReadBackFault::Ended(_) | ReadBackFault::Filled(_))
            ) && active.job.amend_reads + 1 < VERIFY_READS;
            // A tpsl order that triggered or was cancelled after the edit leaves the
            // pending list; its history shows which, and the edit (Sentry F97).
            let history = matches!(fault, Some(ReadBackFault::Unlisted(_)))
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
                    Ok(()) => self.trading.jobs.push(active),
                    Err(reason) => {
                        let error = VenueError::new(reason.venue_error().message);
                        self.end(cx, active, current, error)
                    }
                };
            }
            return match fault {
                None => {
                    self.apply_proven_amend(cx, check);
                    // Proven from history, the order has left the book since: refresh it.
                    if request.step.path == TPSL_HISTORY {
                        self.reconcile_orders(cx);
                    }
                    // A DELEGATED receipt settles an ID-less ordinary amend as Unknown (TEAL-215).
                    active.job.ids.push(check.order_id.clone());
                    self.drive(cx, active, At::Data(&request.slot, &request.context))
                }
                Some(fault) => {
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
        if let Effect::Cover(read) = &request.step.effect {
            return match self.cover_answer(cx, &mut active.job, read, Some(&response)) {
                Ok(false) => self.drive(cx, active, At::Data(&request.slot, &request.context)),
                Ok(true) => self.read_cover_again(cx, active, &request, read),
                Err(error) => self.end(cx, active, current, error),
            };
        }
        if let Effect::VerifyTpsl(leg) = &request.step.effect {
            let read = removal_read(&response, leg);
            let (removed, kept) = match &read {
                Ok(read) => *read,
                Err(_) => (false, true),
            };
            // An accepted edit can apply after its answer, and a failed read proves nothing:
            // read again. Only a read without the kept leg releases the fallback's cancel.
            if kept && !removed {
                if active.job.amend_reads + 1 < VERIFY_READS {
                    active.job.amend_reads += 1;
                    let step = request.step;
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
                        Ok(()) => self.trading.jobs.push(active),
                        Err(reason) => {
                            let error = VenueError::new(reason.venue_error().message);
                            self.end(cx, active, current, error)
                        }
                    };
                }
                self.reconcile_orders(cx);
                let name = if leg.kind == OrderType::TakeProfit {
                    "take profit"
                } else {
                    "stop"
                };
                let (why, kind) = match read {
                    Ok(_) => ("BloFin still lists it".to_owned(), ErrorKind::Internal),
                    Err(why) => (
                        format!("it could not be read back ({why})"),
                        ErrorKind::VenueUnavailable,
                    ),
                };
                let error = VenueError::new(format!(
                    "BloFin accepted removing the {} {name}, but {why}. Check Open Orders",
                    leg.symbol
                ))
                .kind(kind);
                return self.end(cx, active, current, error);
            }
            if removed {
                self.apply_removed_leg(cx, leg);
            }
            if !kept {
                // The kept leg does not read as resting, so a refused cancel must not drop its
                // put-back: a duplicate beats no stop, as on master (TEAL-892).
                active.job.owed.sibling_put_backs.clear();
                // Nor is the order then said to have stayed.
                active.job.names_cancels = false;
                let fallback = std::mem::take(&mut active.job.amend_fallback);
                for step in fallback.into_iter().rev() {
                    active.job.steps.push_front(step);
                }
            }
            active.job.amend_fallback.clear();
            return self.drive(cx, active, At::Data(&request.slot, &request.context));
        }
        let mut reconcile = false;
        let covering = active.job.cover.as_ref().is_some_and(|c| c.writing());
        let stayed = (active.job.stayed.len(), active.job.cancel_refused);
        let mut answer =
            self.write_answer(cx, &mut active.job, &request, &response, &mut reconcile);
        if covering {
            active.job.stayed.truncate(stayed.0);
            active.job.cancel_refused = stayed.1;
            if let Err(error) = self.cover_written(cx, &mut active.job, &request, answer) {
                active.job.report.answered(response.status);
                cx.store.invalidate_order_snapshots();
                return self.end(cx, active, current, error);
            }
            answer = Ok(());
        } else if answer.is_ok() {
            self.note_cancels(cx, &mut active.job, &request);
        }
        if let Err(error) = answer {
            if reconcile {
                self.reconcile_orders(cx);
            }
            if request.step.is_place() {
                cx.store.invalidate_order_snapshots();
            }
            if request.step.is_tpsl_place() {
                if definite_refusal(&error) {
                    active.job.put_back_refused(cx.store, &request.step);
                } else {
                    active.job.put_back_carried(&request.step);
                }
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
            // A definite refusal still lets the acknowledged chunks' put-backs go (TEAL-868).
            // An Unknown never salvages: the engine also seals its write first, so this guard
            // is defence in depth.
            // A refused cancel of named orders goes on: what stays is named at the end.
            let goes_on = active.job.names_cancels
                && !active.job.found_gone
                && request.step.is_cancel()
                && definite_refusal(&error)
                && !stops_the_rest(&error);
            if !goes_on && !(definite_refusal(&error) && active.job.salvage(&error)) {
                active.job.report.answered(response.status);
                return self.end(cx, active, current, error);
            }
            active.job.settle_pending(&error);
        }
        if active.job.has_unknown() {
            // An ignored native row: the journal's Unknown terminal reports this answer.
            active.job.report.answered(response.status);
        }
        if let Err(error) = self.cover_next(cx, &mut active.job) {
            return self.end(cx, active, current, error);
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
                Ok(()) => self.trading.jobs.push(active),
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
                VenueError::new(http_failure_text(response.status, detail, response.body))
            };
            self.record_failed(cx, context, &CODES, native, &mut error);
            job.whole_cancel_stays(&request.step, &error);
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
        let duplicate = NativeCode::Int(DUPLICATE_POSITION_TPSL);
        let codes = if request.step.is_tpsl_place()
            && (envelope.code == duplicate
                || rows
                    .iter()
                    .any(|row| native(&row.code, row.message()).code == duplicate))
        {
            let whole_position = request.step.placement.as_ref().is_some_and(
                |write| matches!(write.payloads.as_slice(), [payload] if payload.size == "-1"),
            );
            let proven = whole_position
                && match rows.as_slice() {
                    [] => reply.code == "102114",
                    [row] => {
                        matches!(&*reply.code, "0" | "1" | "102114")
                            && row.code == "102114"
                            && matches!(&*row.tpsl_id, "" | "0")
                            && (row.client_order_id.is_empty()
                                || request.step.matches_single_client_id(&row.client_order_id))
                    }
                    _ => false,
                };
            if !proven {
                let _ = cx.http_write_unproven(context, UNKNOWN_WRITE.to_owned());
                return Err(unknown(UNKNOWN_WRITE));
            }
            &TPSL_PLACEMENT_CODES
        } else if matches!(effect, Effect::NativeAmend { level: true, .. }) {
            &LEVEL_EDIT_CODES
        } else {
            &CODES
        };
        if is_batch_write
            && !matches!(&*reply.code, "0" | "1" | "2")
            && matches!(codes.verdict(&envelope, intent), Verdict::Unknown(_))
        {
            let mut error = unknown(UNKNOWN_WRITE);
            self.record_failed(
                cx,
                context,
                codes,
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
                let reply_rows_empty = rows.is_empty();
                let (rows, surplus) = if *family == 0 {
                    correlate_batch_rows(&rows, &request.step.receipts)
                } else {
                    (rows.iter().map(Some).collect(), false)
                };
                // Legacy TS:2248-2256 checks normal row messages, :2304 only
                // checks the TP/SL envelope, and :2045 checks trigger row codes/IDs.
                let dispatch_failed = reply.code != "0"
                    || match family {
                        0 => rows
                            .iter()
                            .flatten()
                            .any(|row| row.normal_dispatch_failed()),
                        1 => false,
                        _ => rows.iter().flatten().any(|row| {
                            (!row.code.is_empty() && row.code != "0") || row.algo_id.is_empty()
                        }),
                    };
                let multi_position = reply.code == MULTI_POSITION_CODE
                    || rows
                        .iter()
                        .flatten()
                        .any(|row| row.code == MULTI_POSITION_CODE);
                let message = if multi_position {
                    MULTI_POSITION_MESSAGE.to_owned()
                } else {
                    format!(
                        "BloFin placement {}: {}",
                        reply.code,
                        venue_reason(&reply.msg, &reply.code)
                    )
                };
                if reply.code != "0" && reply_rows_empty {
                    let mut error = VenueError::new(message);
                    self.record_failed(cx, context, codes, Some(envelope), &mut error);
                    return Err(error);
                }
                if *family != 0 && rows.len() != *count {
                    let _ = cx.http_write_unproven(context, UNKNOWN_WRITE.to_owned());
                    return Err(unknown(UNKNOWN_WRITE));
                }
                let mut maybe_live = false;
                let mut items = Vec::with_capacity(rows.len());
                let mut results = Vec::with_capacity(rows.len());
                let mut seen = HashSet::new();
                let duplicate_ids: HashSet<_> = rows
                    .iter()
                    .flatten()
                    .filter(|row| !row.failed())
                    .map(|row| row.placement_id(*family))
                    .filter(|id| !seen.insert(*id))
                    .collect();
                let mut error = None;
                let mut unproven = surplus;
                for row in rows.iter().copied() {
                    let Some(row) = row else {
                        unproven = true;
                        results.push(ElementResult::Unknown {
                            error: Box::new(unknown(
                                "BloFin did not correlate this placement acknowledgement",
                            )),
                        });
                        continue;
                    };
                    let id = row.placement_id(*family);
                    // Only a non-zero row code refuses, and code 0 accepts whatever its
                    // text says. A cancel-only "gone" code or a code-less row with
                    // unexpected text proves nothing here.
                    let refused = !row.code.is_empty() && row.code != "0";
                    let gone = matches!(&*row.code, "1000" | "102068");
                    let odd = row.has_unproven_error();
                    // TP/SL acceptance must echo the submitted ID. A refusal may omit its echo.
                    let uncorrelated_tpsl = *family == 1
                        && (!refused || !row.client_order_id.is_empty())
                        && !request.step.matches_single_client_id(&row.client_order_id);
                    let mut row_native = native(&row.code, row.message());
                    if refused && !gone && !uncorrelated_tpsl {
                        if row_native.code == duplicate
                            && envelope.code == duplicate
                            && row_native.message.trim().is_empty()
                        {
                            row_native.message = envelope.message;
                        }
                        let reason = venue_reason(row_native.message, &row.code);
                        results.push(failed_element(cx, context, codes, &row_native, &reason));
                        maybe_live |=
                            matches!(codes.verdict(&row_native, intent), Verdict::Unknown(_));
                        items.push(BatchItem::Native(row_native));
                        error = Some(format!("BloFin placement rejected: {reason}"));
                    } else if refused
                        || uncorrelated_tpsl
                        || id.trim().is_empty()
                        || id == "0"
                        || duplicate_ids.contains(id)
                        || odd
                    {
                        unproven = true;
                        results.push(ElementResult::Unknown {
                            error: Box::new(unknown(format!(
                                "BloFin placement acknowledgement is unproven: {}",
                                row.reason()
                            ))),
                        });
                        error = Some(format!("BloFin placement rejected: {}", row.reason()));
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
                // A partial-success envelope can contain a confirmed row beside an unproven one.
                let contradiction =
                    reply.code != "0" && !refused && (reply.code != "2" || !unproven);
                unproven |= contradiction;
                if contradiction {
                    for result in &mut results {
                        *result = ElementResult::Unknown {
                            error: Box::new(unknown(message.clone())),
                        };
                    }
                }
                let accepted: Vec<String> = results
                    .iter()
                    .filter_map(|result| match result {
                        ElementResult::Placed { order_ids } => order_ids.first().cloned(),
                        _ => None,
                    })
                    .collect();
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
                    if accepted.is_empty() {
                        let _ = cx.http_write_unproven(context, message);
                    } else {
                        let _ = cx.http_write_unproven_result(context, |evidence| {
                            for id in &accepted {
                                if !evidence.order_id(id) {
                                    break;
                                }
                            }
                        });
                    }
                } else {
                    let message = error.clone().unwrap_or_default();
                    let _ = cx.http_write_batch(context, codes, *count, &items, message, None);
                }
                let any_accepted = !accepted.is_empty();
                for id in accepted {
                    if cx.store.order(&id).is_none() {
                        let bracket = rows
                            .iter()
                            .flatten()
                            .find(|row| row.placement_id(*family) == id)
                            .and_then(|row| {
                                request.step.orders.iter().find(|order| {
                                    order.client_order_id.as_deref() == Some(&*row.client_order_id)
                                })
                            })
                            .filter(|order| {
                                order.stop_loss.is_some()
                                    && order.kind == OrderType::Limit
                                    && !order.reduce_only
                            })
                            .map(|order| {
                                Box::new(Order {
                                    id: id.clone(),
                                    ..order.clone()
                                })
                            });
                        self.trading.acknowledged.insert(
                            id.clone(),
                            Target {
                                id: id.clone(),
                                inst_id: inst_id.clone(),
                                family: *family,
                                store_ids: vec![],
                                named: vec![],
                                filled: 0.0,
                                filled_native: 0.0,
                                bracket: bracket.filter(|_| *family == 0),
                            },
                        );
                    }
                    job.ids.push(id);
                }
                if *family == 1 && refused && !unproven && !maybe_live {
                    job.put_back_refused(cx.store, &request.step);
                } else if *family == 1 && (any_accepted || unproven || maybe_live) {
                    job.put_back_carried(&request.step);
                }
                if !dispatch_failed && (*family != 0 || !unproven) {
                    if *family == 1
                        && refused
                        && let Some(words) = error
                    {
                        job.owed.tpsl_refused = Some(match job.owed.tpsl_refused.take() {
                            Some(earlier) => format!("{earlier}; {words}"),
                            None => words,
                        });
                    }
                    return Ok(());
                }
                let error = error.unwrap_or_else(|| {
                    rows.iter()
                        .flatten()
                        .find(|row| *family == 0 && row.normal_dispatch_failed())
                        .map_or(message, |row| {
                            format!("BloFin placement rejected: {}", row.reason())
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
                    let message = format!(
                        "BloFin cancellation rejected: {}",
                        venue_reason(&reply.msg, &reply.code)
                    );
                    let mut error = VenueError::new(message);
                    self.record_failed(
                        cx,
                        context,
                        codes,
                        Some(native(&reply.code, &reply.msg)),
                        &mut error,
                    );
                    job.whole_cancel_stays(&request.step, &error);
                    return Err(error);
                }
                let mut matched: Vec<Option<&ResultRow<'_>>> = vec![None; targets.len()];
                let mut unproven = rows.len() != targets.len();
                let mut error =
                    unproven.then(|| "BloFin cancellation response count mismatch".to_owned());
                for row in &rows {
                    // A gone trigger's one row answers with null identities.
                    let anonymous =
                        row.order_id.is_empty() && row.tpsl_id.is_empty() && row.algo_id.is_empty();
                    let found = if anonymous && rows.len() == 1 && targets.len() == 1 {
                        Some(0)
                    } else {
                        targets.iter().position(|t| match t.family {
                            0 => row.order_id == t.id,
                            1 => row.tpsl_id == t.id || row.algo_id == t.id,
                            _ => row.algo_id == t.id,
                        })
                    };
                    match found {
                        None => {
                            unproven = true;
                            error =
                                Some("BloFin cancellation returned an unrelated identity".into());
                        }
                        Some(index) if matched[index].is_some() => {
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
                let mut refused = Vec::new();
                let mut found_gone = Vec::new();
                for (index, (target, row)) in targets.iter().zip(&matched).enumerate() {
                    let Some(row) = row else {
                        results.push(ElementResult::Unknown {
                            error: Box::new(unknown("Missing BloFin cancel acknowledgement")),
                        });
                        continue;
                    };
                    // BloFin's tpsl and algo cancels answer code 500 with this text for an order
                    // already filled, triggered, canceled or missing; legacy counts it done too.
                    // Only under the documented code: the same text under an unlisted one stays unproven.
                    let gone_text = row.code == "500" && says_gone(row.message());
                    let gone = matches!(&*row.code, "1000" | "102068") || gone_text;
                    // Each row speaks for itself: code 2 is "partially succeeded".
                    let accepted = row.code == "0"
                        || (reply.code == "0" && row.code.is_empty() && !row.has_unproven_error());
                    let replacing = !job.replacement_targets.is_empty();
                    let covered = gone && job.cover.as_mut().is_some_and(|cover| cover.note_gone());
                    if gone && !covered {
                        // 1000 is documented as canceled, but also answers with the text that
                        // doesn't say how the order ended.
                        let canceled = row.code == "1000" && !says_gone(row.message());
                        found_gone.push((index, canceled));
                        let row = request.write_index.filter(|_| !canceled);
                        job.owed.gone.extend(row.map(|first| first + index));
                        // The named leg's own row ends as its fallback cancel does.
                        if job.owed.leg_fallback && row == Some(1) {
                            job.owed.gone.push(0);
                        }
                        let end = canceled.then_some(OrderEnd::Cancelled);
                        self.cancel_found_gone(cx, request.command, target, end);
                    }
                    if gone && replacing {
                        replacement_already_gone = true;
                        job.found_gone = true;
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
                            codes,
                            &native(&row.code, row.message()),
                            &format!("BloFin cancellation rejected: {}", row.reason()),
                        ));
                    }
                    if accepted {
                        items.push(BatchItem::Accepted(&target.id));
                    } else if gone_text && !replacing {
                        // 500 is generic: name its "does not exist" as the documented code,
                        // so the orders are read again (TEAL-1279).
                        items.push(BatchItem::Native(native("102068", row.message())));
                    } else {
                        items.push(BatchItem::Native(native(&row.code, row.message())));
                    }
                    // An accepted row's held legs are cancelled even if the chunk is refused;
                    // envelope 0 counts every row, as master's success path does. A refused row's
                    // own sibling put-back is dropped below, before any salvage (TEAL-892).
                    if accepted || reply.code == "0" {
                        job.owed.acked.extend(target.store_ids.iter().cloned());
                    }
                    if gone || accepted {
                        self.trading.acknowledged.remove(&target.id);
                        cx.store.invalidate_order_snapshots();
                        if target.family != 1 {
                            self.remember_terminal(&target.id);
                        }
                        for id in &target.store_ids {
                            self.remember_terminal(id);
                        }
                        let ids = target
                            .store_ids
                            .iter()
                            .map(String::as_str)
                            .collect::<Vec<_>>();
                        // It may have filled: an order that opens stays listed, and counted as
                        // risk, until the read that follows. A stop or close goes now, so a
                        // new one never merges with it.
                        let opens = gone
                            && !replacing
                            && ids.iter().any(|id| {
                                cx.store.order(id).is_some_and(|order| {
                                    !order.reduce_only && order.parent_id.is_none()
                                })
                            });
                        if opens {
                            job.canceling.retain(|id| !target.store_ids.contains(id));
                            continue;
                        }
                        if gone {
                            cx.store.remove_orders(&ids);
                        } else {
                            for id in &target.store_ids {
                                if !cx
                                    .store
                                    .order(id)
                                    .is_some_and(|o| o.status == OrderStatus::Closed)
                                {
                                    cx.store.set_order_status(id, OrderStatus::Canceled);
                                }
                            }
                        }
                        for id in &target.store_ids {
                            self.account.sources.remove(id);
                        }
                    } else {
                        let unknown_row = matches!(
                            CODES.verdict(&native(&row.code, row.message()), Intent::Cancel),
                            Verdict::Unknown(_)
                        );
                        maybe_live |= unknown_row;
                        error = Some(format!("BloFin cancellation rejected: {}", row.reason()));
                        // Only a definite refusal in a consistent reply proves the order still rests.
                        if !unknown_row && !unproven {
                            refused.push((target, row.reason()));
                        }
                    }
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
                // A reply that misses, repeats or misnames a row proves no refusal in it either (TEAL-994).
                if unproven {
                    for result in &mut results {
                        if matches!(result, ElementResult::NotSent { .. }) {
                            *result = ElementResult::Unknown {
                                error: Box::new(unknown("BloFin's cancel reply was incomplete")),
                            };
                        }
                    }
                }
                // Seen only when the command failed over another order.
                for (index, canceled) in found_gone {
                    if !canceled {
                        results[index] = ElementResult::Unknown {
                            error: Box::new(closed_unconfirmed("", GONE_ORDER_TEXT, false)),
                        };
                    }
                }
                job.settle_write(request.write_index, results);
                for (target, message) in refused {
                    job.cancel_stays(target, &message);
                }
                if unproven {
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
                    && reply.code == "0"
                    && targets.iter().all(|target| target.family < 2)
                {
                    return Ok(());
                }
                if reply.code != "0"
                    && error.is_none()
                    && !rows
                        .iter()
                        .all(|row| row.code == "1000" || says_gone(row.message()))
                {
                    error = Some(format!(
                        "BloFin cancellation rejected: {}",
                        venue_reason(&reply.msg, &reply.code)
                    ));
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
                    self.record_failed(cx, context, codes, Some(native(code, message)), &mut error);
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
                let message = format!("BloFin TP/SL amend {code}: {}", venue_reason(msg, code));
                let mut error = VenueError::new(message);
                self.record_failed(cx, context, codes, Some(native(code, msg)), &mut error);
                job.settle_write(
                    request.write_index,
                    vec![failed_element(
                        cx,
                        context,
                        codes,
                        &native(code, msg),
                        &error.message,
                    )],
                );
                // Only a definite refusal falls back; one that may have landed must not stack a cancel.
                if !definite_refusal(&error) {
                    return Err(error);
                }
                let fallback = std::mem::take(&mut job.amend_fallback);
                for step in fallback.into_iter().rev() {
                    job.steps.push_front(step);
                }
                Ok(())
            }
            Effect::NativeAmend { symbol, .. } => {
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
                let gone = matches!(code, "1000" | "102067" | "102068")
                    || (code == "500" && says_gone(msg));
                let reason = venue_reason(msg, code);
                let message = if gone {
                    format!(
                        "Your {symbol} was already filled, triggered or canceled; nothing was edited"
                    )
                } else if code == "102060" {
                    // Post-only move that would match: the engine reason ends it (TEAL-209).
                    safe_cex_engine::error::post_only_refused_text(&format!(
                        "Your {symbol} is unchanged: BloFin refused the edit ({code}: {reason})"
                    ))
                } else {
                    format!(
                        "Your {symbol} is unchanged: BloFin refused the edit ({code}: {reason})"
                    )
                };
                let mut error = VenueError::new(message.clone());
                self.record_failed(cx, context, codes, Some(native(code, msg)), &mut error);
                if gone {
                    *reconcile = true;
                    error.message = format!("{}; {message}", error.message);
                    error.presents = true;
                }
                Err(error)
            }
            Effect::Verify(_)
            | Effect::VerifyTpsl(_)
            | Effect::ReadLevel(_)
            | Effect::VerifyAmend(_)
            | Effect::Cover(_) => {
                unreachable!("a Read call")
            }
        }
    }
}

/// Whether a tpsl read shows the leg removed, and the other one kept; or why it proves neither.
fn removal_read(response: &Response<'_>, leg: &RemovedLeg) -> Result<(bool, bool), String> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Row<'a> {
        #[serde(borrow, default)]
        tpsl_id: crate::wire::Str<'a>,
        // Null or blank is no leg; malformed text proves nothing, so it fails the read.
        #[serde(default, deserialize_with = "safe_cex_engine::de::number_or_zero")]
        tp_trigger_price: f64,
        #[serde(default, deserialize_with = "safe_cex_engine::de::number_or_zero")]
        sl_trigger_price: f64,
    }
    let misread = || "the read was not understood".to_owned();
    // BloFin answers most errors as HTTP 200 with its code in the body. Without a code the
    // body can be a firewall's or gateway's whole page, which is never shown.
    check(response).map_err(|why| {
        let coded = serde_json::from_str::<crate::wire::Envelope<'_>>(response.body)
            .is_ok_and(|envelope| !matches!(&*envelope.code, "" | "0"));
        if coded {
            why.trim_end_matches('.').to_owned()
        } else if (200..300).contains(&response.status) {
            misread()
        } else {
            format!("the read answered HTTP {}", response.status)
        }
    })?;
    let reply =
        serde_json::from_str::<Data<OneOrMany<Row<'_>>>>(response.body).map_err(|_| misread())?;
    let rows = match &reply.data {
        OneOrMany::One(row) => std::slice::from_ref(row),
        OneOrMany::Many(rows) => rows.as_slice(),
    };
    let holds = |kind: OrderType| {
        rows.iter().any(|row| {
            &*row.tpsl_id == leg.tpsl_id.as_str()
                && if kind == OrderType::TakeProfit {
                    row.tp_trigger_price > 0.0
                } else {
                    row.sl_trigger_price > 0.0
                }
        })
    };
    let kept = if leg.kind == OrderType::TakeProfit {
        OrderType::StopLoss
    } else {
        OrderType::TakeProfit
    };
    Ok((!holds(leg.kind), holds(kept)))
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
/// BloFin's one text for every way an order can be no longer open.
fn says_gone(message: &str) -> bool {
    message
        .to_ascii_lowercase()
        .contains("filled, triggered, canceled or does not exist")
}
const TPSL_PENDING: &str = "/api/v1/trade/orders-tpsl-pending";
/// Lists a tpsl order in every state, triggered (`effective`) and cancelled included.
const TPSL_HISTORY: &str = "/api/v1/trade/orders-tpsl-history";
/// The fields an amend read-back compares, across the three pending reads.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReadBackRow<'a> {
    #[serde(borrow, default)]
    order_id: crate::wire::Str<'a>,
    #[serde(borrow, default)]
    tpsl_id: crate::wire::Str<'a>,
    #[serde(borrow, default)]
    algo_id: crate::wire::Str<'a>,
    #[serde(borrow, default, deserialize_with = "crate::wire::nullable_text")]
    state: crate::wire::Str<'a>,
    #[serde(default, deserialize_with = "crate::wire::nullable_number")]
    tp_trigger_price: crate::wire::Number,
    #[serde(default, deserialize_with = "crate::wire::nullable_number")]
    sl_trigger_price: crate::wire::Number,
    #[serde(default, deserialize_with = "crate::wire::nullable_number")]
    size: crate::wire::Number,
    #[serde(default, deserialize_with = "crate::wire::nullable_number")]
    price: crate::wire::Number,
    #[serde(default, deserialize_with = "crate::wire::nullable_number")]
    trigger_price: crate::wire::Number,
    #[serde(default, deserialize_with = "crate::wire::nullable_number")]
    order_price: crate::wire::Number,
    #[serde(default, deserialize_with = "crate::wire::nullable_number")]
    tp_order_price: crate::wire::Number,
    #[serde(default, deserialize_with = "crate::wire::nullable_number")]
    sl_order_price: crate::wire::Number,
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
    /// The attached level holding the stop (`sl`) or take-profit, as `account::source` reads it.
    fn attachment(&self, sl: bool) -> Option<&crate::wire::Attachment<'_>> {
        crate::wire::attached_leg(self.attach_algo_orders.as_deref().unwrap_or_default(), sl)
    }
    /// A leg field reads from the order first, then the attached level holding that leg.
    fn leg(
        &self,
        own: f64,
        sl: bool,
        attached: impl Fn(&crate::wire::Attachment<'_>) -> f64,
    ) -> f64 {
        if own != 0.0 {
            own
        } else {
            self.attachment(sl).map_or(0.0, attached)
        }
    }
    fn text(&self, name: &str) -> &str {
        let take_profit = name == "tpTriggerPriceType";
        let own: &str = if take_profit {
            &self.tp_trigger_price_type
        } else {
            &self.sl_trigger_price_type
        };
        match self.attachment(!take_profit) {
            Some(a) if own.is_empty() && take_profit => &a.tp_trigger_price_type,
            Some(a) if own.is_empty() => &a.sl_trigger_price_type,
            _ => own,
        }
    }
    fn field(&self, name: &str) -> f64 {
        match name {
            "tpTriggerPrice" => self.leg(self.tp_trigger_price.0, false, |a| a.tp_trigger_price.0),
            "slTriggerPrice" => self.leg(self.sl_trigger_price.0, true, |a| a.sl_trigger_price.0),
            "tpOrderPrice" => self.leg(self.tp_order_price.0, false, |a| a.tp_order_price.0),
            "slOrderPrice" => self.leg(self.sl_order_price.0, true, |a| a.sl_order_price.0),
            "size" => self.size.0,
            "price" => self.price.0,
            "triggerPrice" => self.trigger_price.0,
            _ => self.order_price.0,
        }
    }
}
/// What an accepted native edit's read shows that differs from `expected`, if anything.
fn amend_mismatch(response: &Response<'_>, expected: &AmendCheck) -> Option<ReadBackFault> {
    if !(200..300).contains(&response.status) || check(response).is_err() {
        return Some(ReadBackFault::Unread(format!(
            "the read answered HTTP {}",
            response.status
        )));
    }
    let Ok(reply) = serde_json::from_str::<Data<OneOrMany<ReadBackRow<'_>>>>(response.body) else {
        return Some(ReadBackFault::Unread("the read was not understood".into()));
    };
    let rows: Vec<&ReadBackRow<'_>> = match &reply.data {
        OneOrMany::One(row) => vec![row],
        OneOrMany::Many(rows) => rows.iter().collect(),
    };
    let (key, id) = (&expected.key.0, &expected.key.1);
    let Some(row) = rows.into_iter().find(|row| row.id(key) == id.as_str()) else {
        return Some(ReadBackFault::Unlisted(format!("{key} {id} is not listed")));
    };
    if matches!(&*row.state, "canceled" | "order_failed") {
        return Some(ReadBackFault::Ended(row.state.to_string()));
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
                return Some(ReadBackFault::Differs(found));
            }
            lost.get_or_insert(found);
        }
    }
    for (field, want) in &expected.texts {
        let got = row.text(field);
        if got != want {
            return Some(ReadBackFault::Differs(format!(
                "{field} reads {got:?}, expected {want:?}"
            )));
        }
    }
    if let Some(found) = lost {
        return Some(ReadBackFault::Filled(found));
    }
    None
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
            "BloFin {setting} setting rejected (HTTP {status}, venue code {code}): {}",
            venue_reason(message, code)
        ),
        None => {
            format!("BloFin {setting} setting rejected (HTTP {status}): no BloFin error details")
        }
    };
    VenueError::new(message)
}

/// A non-2xx answer's native text, for reads and writes. A write's outcome and kind are
/// the journal's, from the recorded fact (`CODES`). A body without BloFin's envelope is its own text.
pub(crate) fn http_failure_text(status: u16, detail: Option<(&str, &str)>, body: &str) -> String {
    let http = status.to_string();
    let (code, message) = detail.unwrap_or((&http, body));
    format!("BloFin HTTP {status}: {}", venue_reason(message, code))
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

/// The trigger types an `amend-tpsl` must restate: BloFin puts every leg whose type it omits,
/// edited or not, on its default `last`, and refuses a type for a leg the order lacks
/// (live, TEAL-1252).
fn kept_trigger_types(source: &crate::account::Source) -> [Option<&str>; 2] {
    [(source.tp, &source.tp_type), (source.sl, &source.sl_type)].map(|(trigger, kind)| {
        Some(kind.as_str()).filter(|kind| trigger > 0.0 && matches!(*kind, "mark" | "index"))
    })
}

/// Each attached leg's reference type its read-back must show: wherever the stored order knows
/// it and did not carry it over a row that omitted it (TEAL-755).
fn stored_leg_types(
    source: &crate::account::Source,
) -> impl Iterator<Item = (&'static str, String)> + '_ {
    [
        (
            source.tp,
            &source.tp_type,
            source.carried[0],
            "tpTriggerPriceType",
        ),
        (
            source.sl,
            &source.sl_type,
            source.carried[1],
            "slTriggerPriceType",
        ),
    ]
    .into_iter()
    .filter(|(trigger, kind, carried, _)| *trigger > 0.0 && !kind.is_empty() && !carried)
    .map(|(_, kind, _, name)| (name, kind.clone()))
}

const PROTECTION_CHANGED: &str = "BloFin protection changed before cancel; check Open Orders";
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
    codes: &CodeTable,
    native: &Native<'_>,
    message: &str,
) -> ElementResult {
    let error = cx
        .classify_write(context, codes, Some(native), message.to_owned())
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
        codes: &CodeTable,
        native: Option<Native<'_>>,
        error: &mut VenueError,
    ) {
        // Keep Cx calls in this synchronous helper, outside closures and nested
        // expressions, so the managed request's provenance remains inspectable.
        // Classify the delivered attempt before choosing its presentation or fallback.
        // Unknown guidance must be in the journal, not only in the later terminal.
        let unknown_text = unknown_write_text(native.as_ref());
        let classified =
            match cx.classify_write(context, codes, native.as_ref(), unknown_text.clone()) {
                Ok(fact) if !matches!(fact.verdict(), Verdict::Unknown(_)) => {
                    cx.classify_write(context, codes, native.as_ref(), error.message.clone())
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

    #[test]
    fn a_venue_reason_is_its_text_or_its_code() {
        assert_eq!(venue_reason("  Order refused. ", "102014"), "Order refused");
        assert_eq!(venue_reason("Failed (busy)!?", "1"), "Failed (busy)");
        assert_eq!(venue_reason(" .;: ", "102014"), "code 102014");
        assert_eq!(venue_reason("", " "), "no reason given");
    }

    fn verdict(code: &str, intent: Intent) -> Verdict {
        CODES.verdict(&native(code, ""), intent)
    }

    #[test]
    fn the_code_table_holds_the_shared_invariants() {
        safe_cex_engine::classify::assert_table(&CODES);
        safe_cex_engine::classify::assert_table(&TPSL_PLACEMENT_CODES);
        safe_cex_engine::classify::assert_table(&LEVEL_EDIT_CODES);
        // The level table is the general one plus its 102067, nothing taken away.
        assert_eq!(LEVEL_EDIT_CODES.rows.len(), CODES.rows.len() + 1);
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

    /// TEAL-1216: both came back live with nothing placed, and read as unconfirmed orders.
    #[test]
    fn attached_leg_and_position_limit_codes_refuse_a_placement() {
        for code in [
            "102087", "152601", "152602", "152611", "152612", "152613", "152614",
        ] {
            assert!(verdict(code, Intent::Place).is_refusal(), "{code}");
        }
        for code in ["152600", "152603", "152610", "152615"] {
            assert_eq!(
                verdict(code, Intent::Place),
                Verdict::Unknown(None),
                "{code}"
            );
        }
    }

    /// TEAL-1252: 102136 is proven for an edit alone, 102067 for an attached-level edit alone;
    /// the level rules are documented.
    #[test]
    fn attached_level_codes_refuse_and_their_undocumented_neighbours_do_not() {
        assert!(verdict("102136", Intent::Amend).is_refusal());
        assert_eq!(verdict("102136", Intent::Place), Verdict::Unknown(None));
        let level = |code: &str, intent| LEVEL_EDIT_CODES.verdict(&native(code, ""), intent);
        assert!(level("102067", Intent::Amend).is_refusal());
        assert!(level("102136", Intent::Amend).is_refusal());
        assert_eq!(level("102067", Intent::Place), Verdict::Unknown(None));
        // An amend-tpsl's 102067 may follow a stop that fired: it proves nothing.
        for table in [&CODES, &TPSL_PLACEMENT_CODES] {
            for intent in [Intent::Amend, Intent::Cancel, Intent::Place] {
                assert_eq!(
                    table.verdict(&native("102067", ""), intent),
                    Verdict::Unknown(None)
                );
            }
        }
        for code in [
            "102175", "102176", "102178", "102181", "102183", "102184", "102186", "102189",
            "102190", "102193",
        ] {
            assert!(verdict(code, Intent::Amend).is_refusal(), "{code}");
        }
        for code in ["102174", "102177", "102182", "102185", "102194"] {
            assert_eq!(
                verdict(code, Intent::Amend),
                Verdict::Unknown(None),
                "{code}"
            );
        }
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
