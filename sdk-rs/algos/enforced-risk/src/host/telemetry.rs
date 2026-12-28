//! TS: apps/web/src/order/autoStopTelemetry.ts (TEAL-631). Every Auto SL decision, write, lifecycle
//! event, unprotected window and gate refusal, so a position with no stop (or a refused add) can be
//! explained afterwards. Records only: nothing here changes what the maintainer does.
//!
//! The maintainer emits each record as [`Event::Record`](super::maintainer::Event::Record); the host
//! sends it down its existing diagnostic path (the web's ring and Sentry sink, the server's journal).
//! A record serializes to the web's `AutoStopRecord` JSON, and [`AutoStopRecord::diagnostic_line`]
//! is the one `auto-sl <type> key=value` text every host logs. Venue and warning text is scrubbed
//! (`safe_cex_engine::diagnostic::scrub`) and bounded before it enters a record.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::Serialize;
use serde_json::Value;

use super::maintainer::Event;
use super::opening::AutoStopRefusalReason;
use crate::types::{AutoStopNoneReason, AutoStopOrRefused, Budget, PositionSide, StopState};

/// TS: UNPROTECTED_REPORT_AFTER_MS. A window still open this long is recorded `overdue`, once.
pub const UNPROTECTED_REPORT_AFTER_MS: f64 = 20_000.0;
/// TS: MAX_MESSAGE, in characters.
const MAX_MESSAGE: usize = 300;
/// TS: MAX_OWN_PLACED.
const MAX_OWN_PLACED: usize = 512;
/// Rust only (TS never forgets an adopted id): the taken-over stops each side remembers after they
/// leave it, so one that comes back is not adopted again.
const MAX_GONE_ADOPTED: usize = 64;

/// TS: AutoStopWhere. `account` is the host's account label, never a credential.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AutoStopWhere {
    pub account: String,
    pub exchange: String,
    pub symbol: String,
    pub side: PositionSide,
}

impl AutoStopWhere {
    /// The side a venue key names (`owner\0account\0symbol\0side`).
    pub fn of_key(k: &str, exchange: &str) -> Option<Self> {
        let parts: Vec<&str> = k.split('\u{0}').collect();
        let side = match *parts.get(3)? {
            "long" => PositionSide::Long,
            "short" => PositionSide::Short,
            _ => return None,
        };
        Some(AutoStopWhere {
            account: (*parts.get(1)?).to_owned(),
            exchange: exchange.to_owned(),
            symbol: (*parts.get(2)?).to_owned(),
            side,
        })
    }
}

/// TS: AutoStopDecisionResult.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum DecisionResult {
    Price,
    PastMaxLoss,
    NoFit,
    Liquidation,
    Unknown,
    Flat,
    NotEnforced,
    StopLimit,
    Excluded,
    Refused,
}

impl From<AutoStopNoneReason> for DecisionResult {
    fn from(reason: AutoStopNoneReason) -> Self {
        match reason {
            AutoStopNoneReason::NotEnforced => DecisionResult::NotEnforced,
            AutoStopNoneReason::Flat => DecisionResult::Flat,
            AutoStopNoneReason::Unknown => DecisionResult::Unknown,
            AutoStopNoneReason::PastMaxLoss => DecisionResult::PastMaxLoss,
            AutoStopNoneReason::NoFit => DecisionResult::NoFit,
            AutoStopNoneReason::Liquidation => DecisionResult::Liquidation,
            AutoStopNoneReason::StopLimit => DecisionResult::StopLimit,
        }
    }
}

/// How a price was reached: the max loss alone, or clamped short of liquidation or to the venue's band.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PriceVia {
    MaxLoss,
    Liquidation,
    VenueBand,
}

/// TS: AutoStopDecision.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoStopDecision {
    pub result: DecisionResult,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub via: Option<PriceVia>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position_size: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry_price: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reference_price: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub liquidation_price: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_loss: Option<f64>,
    /// Left out where unbounded (an infinite committed loss), never recorded as a number.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub committed_loss: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_state: Option<StopState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub buffer_bps: Option<f64>,
    /// Working loss stops on the side, and whether one stops the whole position.
    pub stops: usize,
    pub whole: bool,
    /// Set when an opening order's legs were priced in (the pre-entry tighten).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub candidate: bool,
}

/// TS: DecisionInput, as a plan has it.
#[derive(Clone, Debug, Default)]
pub struct DecisionInput<'a> {
    pub open: Option<bool>,
    /// The side's position: contracts and entry price.
    pub position: Option<(f64, f64)>,
    pub budget: Option<&'a Budget>,
    pub buffer_bps: Option<f64>,
    pub stops: usize,
    pub whole: bool,
    pub reference_price: Option<f64>,
    pub liquidation_price: Option<f64>,
    pub candidate: bool,
}

fn finite(value: Option<f64>) -> Option<f64> {
    value.filter(|value| value.is_finite())
}

impl AutoStopDecision {
    /// TS: autoStopDecisionOf. The record of one core answer.
    pub fn of(result: &AutoStopOrRefused, input: DecisionInput<'_>) -> Self {
        let (result, price, via) = match result {
            AutoStopOrRefused::Price(at) => (
                DecisionResult::Price,
                finite(Some(at.price)),
                Some(if at.clamped_by_venue_band {
                    PriceVia::VenueBand
                } else if at.clamped_by_liquidation {
                    PriceVia::Liquidation
                } else {
                    PriceVia::MaxLoss
                }),
            ),
            AutoStopOrRefused::None(none) => (none.reason.into(), None, None),
            AutoStopOrRefused::Refused(refused) => {
                (DecisionResult::Refused, finite(Some(refused.price)), None)
            }
        };
        AutoStopDecision {
            result,
            price,
            via,
            open: input.open,
            position_size: input.position.and_then(|(size, _)| finite(Some(size))),
            entry_price: input.position.and_then(|(_, entry)| finite(Some(entry))),
            reference_price: finite(input.reference_price),
            liquidation_price: finite(input.liquidation_price),
            max_loss: input
                .budget
                .and_then(|budget| finite(Some(budget.max_loss))),
            committed_loss: input
                .budget
                .and_then(|budget| finite(Some(budget.committed_loss))),
            stop_state: input.budget.map(|budget| budget.stop_state),
            buffer_bps: finite(input.buffer_bps),
            stops: input.stops,
            whole: input.whole,
            candidate: input.candidate,
        }
    }

    /// A side TEAL-600 left to the trader.
    pub fn excluded() -> Self {
        AutoStopDecision {
            result: DecisionResult::Excluded,
            price: None,
            via: None,
            open: Some(true),
            position_size: None,
            entry_price: None,
            reference_price: None,
            liquidation_price: None,
            max_loss: None,
            committed_loss: None,
            stop_state: None,
            buffer_bps: None,
            stops: 0,
            whole: false,
            candidate: false,
        }
    }

    /// TS: decisionSignature. A mark tick, a flat side's max loss following the balance, the
    /// committed loss and a price clamped to a moving bound (liquidation, or the venue's band
    /// around the mark) are no new decision.
    fn signature(&self) -> AutoStopDecision {
        AutoStopDecision {
            reference_price: None,
            liquidation_price: None,
            max_loss: None,
            committed_loss: None,
            price: if matches!(self.via, Some(PriceVia::Liquidation | PriceVia::VenueBand)) {
                None
            } else {
                self.price
            },
            ..self.clone()
        }
    }
}

/// TS: AutoStopWriteAction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum WriteAction {
    Place,
    Replace,
    Amend,
    Resize,
    Cancel,
}

/// A write's phase. `accountChanged` is the host never sending it, or the account changing under
/// the pass (TS records that throw as `rejected`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum WritePhase {
    Sent,
    Acked,
    Rejected,
    Unknown,
    RetryScheduled,
    AccountChanged,
}

/// A failed write's typed fields, as the host read them from the venue error (TS readEngineErrorFields).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FailureFields {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub venue_code: Option<String>,
    /// The venue error says the write took the position's stop away (TS hasUnprotectedFact): for a warning only.
    #[serde(skip)]
    pub unprotected: bool,
}

/// TS: AutoStopWriteError. The typed fields of a failed write and its scrubbed message.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct WriteError {
    #[serde(flatten)]
    pub fields: FailureFields,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl WriteError {
    /// TS: autoStopWriteError. A venue code enters a record only when it is short and plain, for
    /// every host: anything else could carry text the scrub misses.
    pub fn of(fields: &FailureFields, message: &str) -> Self {
        WriteError {
            fields: FailureFields {
                venue_code: fields
                    .venue_code
                    .clone()
                    .filter(|code| plain_venue_code(code)),
                ..fields.clone()
            },
            message: Some(scrubbed(message)).filter(|text| !text.is_empty()),
        }
    }
}

fn plain_venue_code(code: &str) -> bool {
    (1..=32).contains(&code.len())
        && code
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// TS: AutoStopLifecycleEvent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum LifecycleEvent {
    Adopted,
    Tightened,
    Loosened,
    Resized,
    StopGone,
    Warning,
    /// Rust only (TEAL-1099): an out-of-date positions list shows a position with no live stop. No window opens for it.
    NoStopOnStaleList,
    /// Rust only: the positions list is current again after `NoStopOnStaleList`.
    PositionsCurrent,
    /// The venue refused a stop (`from`) for its distance, and the side now prices within
    /// `max_adverse_move_bps` (TEAL-643).
    RepricedToBand,
}

/// Why an open side has no live stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum UnprotectedReason {
    PastMaxLoss,
    NoFit,
    Liquidation,
    Unknown,
    Flat,
    NotEnforced,
    StopLimit,
    AttachedStop,
    AttachedStopUnread,
    PlacementRejected,
    AwaitingConfirmation,
    MoveFailed,
    Placing,
    /// Its max loss needs a balance not read yet, or its turn-on is not judged for want of one.
    BalanceUnread,
}

impl UnprotectedReason {
    /// The serialized name, for a host's closed diagnostic fields.
    pub fn as_str(self) -> &'static str {
        match self {
            UnprotectedReason::PastMaxLoss => "pastMaxLoss",
            UnprotectedReason::NoFit => "noFit",
            UnprotectedReason::Liquidation => "liquidation",
            UnprotectedReason::Unknown => "unknown",
            UnprotectedReason::Flat => "flat",
            UnprotectedReason::NotEnforced => "notEnforced",
            UnprotectedReason::StopLimit => "stopLimit",
            UnprotectedReason::AttachedStop => "attachedStop",
            UnprotectedReason::AttachedStopUnread => "attachedStopUnread",
            UnprotectedReason::PlacementRejected => "placementRejected",
            UnprotectedReason::AwaitingConfirmation => "awaitingConfirmation",
            UnprotectedReason::MoveFailed => "moveFailed",
            UnprotectedReason::Placing => "placing",
            UnprotectedReason::BalanceUnread => "balanceUnread",
        }
    }
}

impl From<AutoStopRefusalReason> for UnprotectedReason {
    fn from(reason: AutoStopRefusalReason) -> Self {
        match reason {
            AutoStopRefusalReason::NotEnforced => UnprotectedReason::NotEnforced,
            AutoStopRefusalReason::Flat => UnprotectedReason::Flat,
            AutoStopRefusalReason::Unknown => UnprotectedReason::Unknown,
            AutoStopRefusalReason::PastMaxLoss => UnprotectedReason::PastMaxLoss,
            AutoStopRefusalReason::NoFit => UnprotectedReason::NoFit,
            AutoStopRefusalReason::Liquidation => UnprotectedReason::Liquidation,
            AutoStopRefusalReason::StopLimit => UnprotectedReason::StopLimit,
            AutoStopRefusalReason::AttachedStop => UnprotectedReason::AttachedStop,
            AutoStopRefusalReason::AttachedStopUnread => UnprotectedReason::AttachedStopUnread,
        }
    }
}

/// How an unprotected window ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum WindowEnd {
    StopLive,
    Flat,
    Inactive,
    Excluded,
    /// Another writer maintains the account now (a client took over from the resident, another tab).
    HandedOver,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum UnprotectedPhase {
    Start,
    Overdue,
    End,
}

/// An open window as a gate refusal names it.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenWindow {
    pub reason: UnprotectedReason,
    pub started_at: f64,
}

/// TS: AutoStopRecord, without the side.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum RecordBody {
    Decision {
        decision: AutoStopDecision,
    },
    #[serde(rename_all = "camelCase")]
    Write {
        action: WriteAction,
        phase: WritePhase,
        #[serde(skip_serializing_if = "Option::is_none")]
        price: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        size: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        order_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        order_ids: Option<Vec<String>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<WriteError>,
        /// A refused first stop (or extras' cancel) is retried after this many ms.
        #[serde(skip_serializing_if = "Option::is_none")]
        retry_in_ms: Option<f64>,
    },
    #[serde(rename_all = "camelCase")]
    Lifecycle {
        event: LifecycleEvent,
        #[serde(skip_serializing_if = "Option::is_none")]
        order_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        from: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        to: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        max_adverse_move_bps: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        message: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        position_open: Option<bool>,
    },
    #[serde(rename_all = "camelCase")]
    Unprotected {
        phase: UnprotectedPhase,
        reason: UnprotectedReason,
        started_at: f64,
        #[serde(skip_serializing_if = "Option::is_none")]
        duration_ms: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        end_reason: Option<WindowEnd>,
        #[serde(skip_serializing_if = "Option::is_none")]
        decision: Option<AutoStopDecision>,
        #[serde(skip_serializing_if = "Option::is_none")]
        last_error: Option<WriteError>,
    },
    #[serde(rename_all = "camelCase")]
    GateRefusal {
        message: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        decision: Option<AutoStopDecision>,
        #[serde(skip_serializing_if = "Option::is_none")]
        unprotected: Option<OpenWindow>,
        #[serde(skip_serializing_if = "Option::is_none")]
        last_error: Option<WriteError>,
    },
}

/// TS: AutoStopRecord.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AutoStopRecord {
    #[serde(flatten)]
    pub side: AutoStopWhere,
    pub at: f64,
    #[serde(flatten)]
    pub body: RecordBody,
}

impl AutoStopRecord {
    /// TS appendDiagnostic's severity: a window, a refusal or a failed write warns.
    pub fn warns(&self) -> bool {
        match &self.body {
            RecordBody::Unprotected { .. } | RecordBody::GateRefusal { .. } => true,
            RecordBody::Write { error, .. } => error.is_some(),
            RecordBody::Lifecycle { event, .. } => *event == LifecycleEvent::NoStopOnStaleList,
            _ => false,
        }
    }

    /// The `unprotected` record a host reports once per episode (TS's Sentry sink).
    pub fn is_overdue(&self) -> bool {
        matches!(
            self.body,
            RecordBody::Unprotected {
                phase: UnprotectedPhase::Overdue,
                ..
            }
        )
    }

    /// The record as one level of scalars with dotted keys (TS autoStopRecordFields): `type`,
    /// the side, then `decision.result`, `error.venueCode` and so on. `at` is left to the line's
    /// own timestamp.
    pub fn fields(&self) -> Vec<(String, Value)> {
        let mut out = Vec::new();
        let value = serde_json::to_value(self).unwrap_or(Value::Null);
        flatten(&value, String::new(), &mut out);
        out.retain(|(key, _)| key != "at");
        out
    }

    /// TS ringText: `auto-sl <type> key=value ...`, plain text with no braces or brackets for a
    /// redactor to parse.
    pub fn diagnostic_line(&self) -> String {
        let fields = self.fields();
        let kind = fields
            .iter()
            .find(|(key, _)| key == "type")
            .and_then(|(_, value)| value.as_str())
            .unwrap_or("record")
            .to_owned();
        let text: Vec<String> = fields
            .into_iter()
            .filter(|(key, _)| key != "type")
            .map(|(key, value)| {
                let value = match value {
                    Value::String(text) => text.replace(['{', '}', '[', ']'], "|"),
                    other => other.to_string(),
                };
                format!("{key}={value}")
            })
            .collect();
        format!("auto-sl {kind} {}", text.join(" "))
    }
}

fn flatten(value: &Value, path: String, out: &mut Vec<(String, Value)>) {
    match value {
        Value::Null => {}
        Value::Object(map) => {
            for (key, inner) in map {
                let path = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                flatten(inner, path, out);
            }
        }
        Value::Array(items) => {
            let scalars: Vec<String> = items
                .iter()
                .filter_map(|item| match item {
                    Value::String(text) => Some(text.clone()),
                    Value::Number(number) => Some(number.to_string()),
                    Value::Bool(flag) => Some(flag.to_string()),
                    _ => None,
                })
                .collect();
            out.push((path, Value::String(scalars.join(","))));
        }
        scalar => out.push((path, scalar.clone())),
    }
}

/// TS scrubbed: credentials out, then bounded.
pub fn scrubbed(text: &str) -> String {
    safe_cex_engine::diagnostic::scrub(text)
        .chars()
        .take(MAX_MESSAGE)
        .collect()
}

#[derive(Clone, Debug)]
struct Episode {
    side: AutoStopWhere,
    started_at: f64,
    reason: UnprotectedReason,
    reported: bool,
    /// The latest look could not tell: its order list was incomplete, so the window is not reported.
    unread: bool,
}

/// The telemetry's own memory, keyed by venue key `k`. Pure: callers pass `now`.
#[derive(Clone, Debug, Default)]
pub struct AutoStopTelemetry {
    last_decision: BTreeMap<String, AutoStopDecision>,
    last_error: BTreeMap<String, WriteError>,
    seen_stops: BTreeMap<String, BTreeSet<String>>,
    adopted: BTreeSet<String>,
    /// Each side's adopted stops gone from it, oldest first: a stop owned again or relisted is the
    /// same stop, not a new one taken over.
    adopted_gone: BTreeMap<String, VecDeque<String>>,
    /// Ids the maintainer's own placements came back with: never a stop taken over.
    own_placed: VecDeque<String>,
    /// Stops whose cancel the maintainer sent: their leaving is not `stopGone`.
    cancelled: BTreeSet<String>,
    episodes: BTreeMap<String, Episode>,
    /// Each side's last `where`, for records made without a store at hand (a warning).
    sides: BTreeMap<String, AutoStopWhere>,
}

fn entry(k: &str, id: &str) -> String {
    format!("{k}\u{0}{id}")
}

/// Keeps side `k`'s entries only for the ids in `live`; other sides' entries are left alone.
fn retain_live(set: &mut BTreeSet<String>, k: &str, live: &BTreeSet<String>) {
    set.retain(|key| match key.rsplit_once('\u{0}') {
        Some((side, id)) if side == k => live.contains(id),
        _ => true,
    });
}

impl AutoStopTelemetry {
    fn emit(
        &mut self,
        k: &str,
        side: &AutoStopWhere,
        at: f64,
        body: RecordBody,
        out: &mut Vec<Event>,
    ) {
        self.sides.insert(k.to_owned(), side.clone());
        out.push(Event::Record(Box::new(AutoStopRecord {
            side: side.clone(),
            at,
            body,
        })));
    }

    /// The side's `where` as last recorded.
    pub fn side_of(&self, k: &str) -> Option<&AutoStopWhere> {
        self.sides.get(k)
    }

    /// The side's open unprotected window.
    pub fn open_window(&self, k: &str) -> Option<OpenWindow> {
        self.episodes.get(k).map(|episode| OpenWindow {
            reason: episode.reason,
            started_at: episode.started_at,
        })
    }

    /// TS: recordAutoStopDecision. Recorded only when it changes.
    pub fn decision(
        &mut self,
        k: &str,
        side: &AutoStopWhere,
        decision: AutoStopDecision,
        now: f64,
        out: &mut Vec<Event>,
    ) {
        if self
            .last_decision
            .get(k)
            .is_some_and(|last| last.signature() == decision.signature())
        {
            return;
        }
        self.last_decision.insert(k.to_owned(), decision.clone());
        self.emit(k, side, now, RecordBody::Decision { decision }, out);
    }

    /// A write as sent. A cancel's stops are marked before the send: a store can drop the row
    /// before the venue's answer arrives.
    #[allow(clippy::too_many_arguments)] // the write's own fields
    pub fn write_sent(
        &mut self,
        k: &str,
        side: &AutoStopWhere,
        action: WriteAction,
        details: WriteDetails,
        now: f64,
        out: &mut Vec<Event>,
    ) {
        if action == WriteAction::Cancel {
            for id in details.order_ids.iter().flatten() {
                self.cancelled.insert(entry(k, id));
            }
        }
        self.emit(k, side, now, details.body(action, WritePhase::Sent), out);
    }

    /// A write's answer: acked with the ids it returned, rejected or unknown with the venue's
    /// fields, or never sent.
    #[allow(clippy::too_many_arguments)] // the write's own fields
    pub fn write_settled(
        &mut self,
        k: &str,
        side: &AutoStopWhere,
        action: WriteAction,
        mut details: WriteDetails,
        answer: WriteAnswer,
        now: f64,
        out: &mut Vec<Event>,
    ) {
        let phase = match answer {
            WriteAnswer::Acked { ids } => {
                self.last_error.remove(k);
                if matches!(action, WriteAction::Place | WriteAction::Replace) {
                    self.note_own_placed(k, ids.iter().cloned());
                    if !ids.is_empty() {
                        details.order_ids = Some(ids);
                    }
                }
                WritePhase::Acked
            }
            WriteAnswer::Failed {
                error,
                may_have_taken_effect,
            } => {
                self.last_error.insert(k.to_owned(), error.clone());
                details.error = Some(error);
                if may_have_taken_effect {
                    WritePhase::Unknown
                } else {
                    self.uncancel(k, action, &details);
                    WritePhase::Rejected
                }
            }
            WriteAnswer::AccountChanged => {
                self.uncancel(k, action, &details);
                WritePhase::AccountChanged
            }
        };
        self.emit(k, side, now, details.body(action, phase), out);
    }

    fn uncancel(&mut self, k: &str, action: WriteAction, details: &WriteDetails) {
        if action == WriteAction::Cancel {
            for id in details.order_ids.iter().flatten() {
                self.cancelled.remove(&entry(k, id));
            }
        }
    }

    /// TS: recordAutoStopRetry. The backoff a refused write waits, with the error behind it.
    pub fn retry(
        &mut self,
        k: &str,
        side: &AutoStopWhere,
        action: WriteAction,
        retry_in_ms: f64,
        now: f64,
        out: &mut Vec<Event>,
    ) {
        let details = WriteDetails {
            error: self.last_error.get(k).cloned(),
            retry_in_ms: Some(retry_in_ms),
            ..WriteDetails::default()
        };
        self.emit(
            k,
            side,
            now,
            details.body(action, WritePhase::RetryScheduled),
            out,
        );
    }

    /// TS: recordAutoStopLifecycle. A message is scrubbed.
    #[allow(clippy::too_many_arguments)] // the record's own fields
    pub fn lifecycle(
        &mut self,
        k: &str,
        side: &AutoStopWhere,
        event: LifecycleEvent,
        order_id: Option<String>,
        from: Option<f64>,
        to: Option<f64>,
        message: Option<&str>,
        position_open: Option<bool>,
        now: f64,
        out: &mut Vec<Event>,
    ) {
        let body = RecordBody::Lifecycle {
            event,
            order_id,
            from: finite(from),
            to: finite(to),
            max_adverse_move_bps: None,
            message: message.map(scrubbed).filter(|text| !text.is_empty()),
            position_open,
        };
        self.emit(k, side, now, body, out);
    }

    /// TS: recordAutoStopLifecycle `repricedToBand`.
    #[allow(clippy::too_many_arguments)] // the record's own fields
    pub fn repriced_to_band(
        &mut self,
        k: &str,
        side: &AutoStopWhere,
        from: Option<f64>,
        max_adverse_move_bps: f64,
        message: &str,
        now: f64,
        out: &mut Vec<Event>,
    ) {
        let body = RecordBody::Lifecycle {
            event: LifecycleEvent::RepricedToBand,
            order_id: None,
            from: finite(from),
            to: None,
            max_adverse_move_bps: finite(Some(max_adverse_move_bps)),
            message: Some(scrubbed(message)).filter(|text| !text.is_empty()),
            position_open: None,
        };
        self.emit(k, side, now, body, out);
    }

    /// TS: observeAutoStopStops. A stop seen before and gone now without our cancel (the venue
    /// cancelled it, it triggered or filled) is `stopGone`; one not placed by the maintainer and
    /// not known as its own (`stops`' flag) is `adopted`, once. A list not loaded or stale (`orders_complete`
    /// false) is no observation: it would call every stop it misses gone.
    #[allow(clippy::too_many_arguments)] // TS's own parameters
    pub fn observe_stops(
        &mut self,
        k: &str,
        side: &AutoStopWhere,
        stops: &[(String, bool, Option<f64>)],
        orders_complete: bool,
        position_open: Option<bool>,
        now: f64,
        out: &mut Vec<Event>,
    ) {
        if !orders_complete {
            return;
        }
        let current: BTreeSet<String> = stops.iter().map(|(id, _, _)| id.clone()).collect();
        let before = self.seen_stops.remove(k).unwrap_or_default();
        for id in before.difference(&current) {
            if !self.cancelled.remove(&entry(k, id)) {
                self.lifecycle(
                    k,
                    side,
                    LifecycleEvent::StopGone,
                    Some(id.clone()),
                    None,
                    None,
                    None,
                    position_open,
                    now,
                    out,
                );
            }
        }
        for (id, own, price) in stops {
            let key = entry(k, id);
            if *own || self.own_placed.contains(&key) || self.adopted.contains(&key) {
                continue;
            }
            let returned = self.adopted_gone.get_mut(k).and_then(|gone| {
                let at = gone.iter().position(|held| held == id)?;
                gone.remove(at)
            });
            self.adopted.insert(key);
            if returned.is_some() {
                continue;
            }
            self.lifecycle(
                k,
                side,
                LifecycleEvent::Adopted,
                Some(id.clone()),
                None,
                *price,
                None,
                None,
                now,
                out,
            );
        }
        // A trader's own bot re-placing its stop all month, or a cancel of an order never among the
        // side's stops, leaves the side its live stops plus at most MAX_GONE_ADOPTED gone ones. A
        // stop can leave the side and return (its ownership flips back), so gone ones are kept.
        let gone: Vec<String> = self
            .adopted
            .iter()
            .filter_map(|key| match key.rsplit_once('\u{0}') {
                Some((of, id)) if of == k && !current.contains(id) => Some(id.to_owned()),
                _ => None,
            })
            .collect();
        if !gone.is_empty() {
            let held = self.adopted_gone.entry(k.to_owned()).or_default();
            for id in gone {
                self.adopted.remove(&entry(k, &id));
                held.push_back(id);
            }
            while held.len() > MAX_GONE_ADOPTED {
                held.pop_front();
            }
        }
        retain_live(&mut self.cancelled, k, &current);
        self.seen_stops.insert(k.to_owned(), current);
    }

    /// TS observeAutoStopProtection, unprotected: starts the side's window (recorded once, with the
    /// decision behind it), or updates an open window's reason.
    pub fn unprotected(
        &mut self,
        k: &str,
        side: &AutoStopWhere,
        reason: UnprotectedReason,
        now: f64,
        out: &mut Vec<Event>,
    ) {
        if let Some(episode) = self.episodes.get_mut(k) {
            episode.reason = reason;
            episode.unread = false;
            return;
        }
        self.episodes.insert(
            k.to_owned(),
            Episode {
                side: side.clone(),
                started_at: now,
                reason,
                reported: false,
                unread: false,
            },
        );
        let body = RecordBody::Unprotected {
            phase: UnprotectedPhase::Start,
            reason,
            started_at: now,
            duration_ms: None,
            end_reason: None,
            decision: self.last_decision.get(k).cloned(),
            last_error: None,
        };
        self.emit(k, side, now, body, out);
    }

    /// The side's stops could not be read: an open window stays, unreported until they can (TEAL-1036).
    pub fn protection_unread(&mut self, k: &str) {
        if let Some(episode) = self.episodes.get_mut(k) {
            episode.unread = true;
        }
    }

    /// The venue answered an amend of `old` with the orders it placed instead (Bitget UTA): `old` is not
    /// gone from the side, nor is any of `ids` taken over (TEAL-1036).
    pub fn stop_replaced(&mut self, k: &str, old: &str, ids: impl IntoIterator<Item = String>) {
        self.cancelled.insert(entry(k, old));
        self.note_own_placed(k, ids);
    }

    /// The venue put `new` in the place of `old` itself (an Orderly rebuild): neither gone nor taken over.
    pub fn stop_rebuilt(&mut self, k: &str, old: &str, new: &str) {
        if self
            .seen_stops
            .get(k)
            .is_some_and(|seen| seen.contains(old))
        {
            self.stop_replaced(k, old, [new.to_owned()]);
        }
    }

    fn note_own_placed(&mut self, k: &str, ids: impl IntoIterator<Item = String>) {
        for id in ids {
            self.own_placed.push_back(entry(k, &id));
        }
        while self.own_placed.len() > MAX_OWN_PLACED {
            self.own_placed.pop_front();
        }
    }

    /// TS endEpisode: the side's window, if one is open, ends.
    pub fn protected(&mut self, k: &str, end: WindowEnd, now: f64, out: &mut Vec<Event>) {
        let Some(episode) = self.episodes.remove(k) else {
            return;
        };
        self.last_error.remove(k);
        let body = RecordBody::Unprotected {
            phase: UnprotectedPhase::End,
            reason: episode.reason,
            started_at: episode.started_at,
            duration_ms: Some(now - episode.started_at),
            end_reason: Some(end),
            decision: None,
            last_error: None,
        };
        self.emit(k, &episode.side, now, body, out);
    }

    /// TS endAutoStopWindows: ends `account`'s open windows on symbols outside `keep`.
    pub fn end_windows(
        &mut self,
        account: &str,
        end: WindowEnd,
        keep: Option<&BTreeSet<String>>,
        now: f64,
        out: &mut Vec<Event>,
    ) {
        let ending: Vec<String> = self
            .episodes
            .iter()
            .filter(|(_, episode)| {
                episode.side.account == account
                    && !keep.is_some_and(|keep| keep.contains(&episode.side.symbol))
            })
            .map(|(k, _)| k.clone())
            .collect();
        for k in ending {
            self.protected(&k, end, now, out);
        }
    }

    /// TS's one-shot timer: each window open `UNPROTECTED_REPORT_AFTER_MS` is recorded overdue
    /// once, with its decision and the last venue error. The host calls this from its own timer.
    pub fn overdue(&mut self, now: f64, out: &mut Vec<Event>) {
        let due: Vec<String> = self
            .episodes
            .iter()
            .filter(|(_, episode)| {
                !episode.reported
                    && !episode.unread
                    && now - episode.started_at >= UNPROTECTED_REPORT_AFTER_MS
            })
            .map(|(k, _)| k.clone())
            .collect();
        for k in due {
            let Some(episode) = self.episodes.get_mut(&k) else {
                continue;
            };
            episode.reported = true;
            let (side, started_at, reason) =
                (episode.side.clone(), episode.started_at, episode.reason);
            let body = RecordBody::Unprotected {
                phase: UnprotectedPhase::Overdue,
                reason,
                started_at,
                duration_ms: Some(now - started_at),
                end_reason: None,
                decision: self.last_decision.get(&k).cloned(),
                last_error: self.last_error.get(&k).cloned(),
            };
            self.emit(&k, &side, now, body, out);
        }
    }

    /// When the next unreported window becomes overdue, for the host's timer.
    pub fn next_overdue_at(&self) -> Option<f64> {
        self.episodes
            .values()
            .filter(|episode| !episode.reported && !episode.unread)
            .map(|episode| episode.started_at + UNPROTECTED_REPORT_AFTER_MS)
            .reduce(f64::min)
    }

    /// TS: recordAutoStopGateRefusal. The gate's own decision where it has one, else the side's
    /// last pass, with the open window and the last venue error.
    pub fn gate_refusal(
        &mut self,
        k: &str,
        side: &AutoStopWhere,
        message: &str,
        decision: Option<AutoStopDecision>,
        now: f64,
        out: &mut Vec<Event>,
    ) {
        let body = RecordBody::GateRefusal {
            message: scrubbed(message),
            decision: decision.or_else(|| self.last_decision.get(k).cloned()),
            unprotected: self.open_window(k),
            last_error: self.last_error.get(k).cloned(),
        };
        self.emit(k, side, now, body, out);
    }

    /// Forgets `account`'s sides on symbols outside `held` once nothing is left there, so a
    /// long-lived host keeps no memory of every side it ever saw. Open windows are ended first.
    /// With `orders_read`, a complete order list, a stop such a side still had is `stopGone`: it closed
    /// the position before the next round saw it flat (TEAL-1036). Without one they are kept for it.
    pub fn forget_sides_beyond(
        &mut self,
        account: &str,
        held: &BTreeSet<String>,
        orders_read: bool,
        now: f64,
        out: &mut Vec<Event>,
    ) {
        let gone = |k: &str| {
            let parts: Vec<&str> = k.split('\u{0}').collect();
            parts.get(1) == Some(&account)
                && parts.get(2).is_some_and(|symbol| !held.contains(*symbol))
        };
        let side_of_entry = |key: &str| key.rsplit_once('\u{0}').map_or("", |(k, _)| k).to_owned();
        self.last_decision.retain(|k, _| !gone(k));
        self.last_error.retain(|k, _| !gone(k));
        if !orders_read {
            return;
        }
        let left: Vec<(String, AutoStopWhere)> = self
            .seen_stops
            .keys()
            .filter(|k| gone(k))
            .filter_map(|k| Some((k.clone(), self.sides.get(k)?.clone())))
            .collect();
        for (k, side) in left {
            self.observe_stops(&k, &side, &[], true, Some(false), now, out);
        }
        self.seen_stops.retain(|k, _| !gone(k));
        self.sides
            .retain(|k, _| !gone(k) || self.episodes.contains_key(k));
        self.adopted.retain(|key| !gone(&side_of_entry(key)));
        self.adopted_gone.retain(|k, _| !gone(k));
        self.cancelled.retain(|key| !gone(&side_of_entry(key)));
        self.own_placed.retain(|key| !gone(&side_of_entry(key)));
    }
}

/// What a write carries besides its action and phase.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WriteDetails {
    pub price: Option<f64>,
    pub size: Option<f64>,
    pub order_id: Option<String>,
    pub order_ids: Option<Vec<String>>,
    pub error: Option<WriteError>,
    pub retry_in_ms: Option<f64>,
}

impl WriteDetails {
    fn body(&self, action: WriteAction, phase: WritePhase) -> RecordBody {
        RecordBody::Write {
            action,
            phase,
            price: finite(self.price),
            size: finite(self.size),
            order_id: self.order_id.clone(),
            order_ids: self.order_ids.clone(),
            error: self.error.clone(),
            retry_in_ms: self.retry_in_ms,
        }
    }
}

/// How a write ended, as telemetry records it.
#[derive(Clone, Debug, PartialEq)]
pub enum WriteAnswer {
    Acked {
        ids: Vec<String>,
    },
    Failed {
        error: WriteError,
        may_have_taken_effect: bool,
    },
    AccountChanged,
}

#[cfg(test)]
#[path = "telemetry_tests.rs"]
mod tests;
