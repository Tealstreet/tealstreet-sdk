//! Realtime events v1: the envelope (`docs/plans/REALTIME_EVENTS_v1.md` §6.1),
//! both planes' catalogs (§5.2, §6.3) and the device contract the hub serves
//! (§19 D1). This file is the ONE definition. The box produces from it, the
//! gateway compiles a generated copy of it (`llt/news-gateway`, drift-tested in
//! NX), and web and mobile read TypeScript generated from it by
//! `tests/generated.rs`. Never restate a type from here by hand.
//!
//! Self-contained on purpose: only `serde` and `serde_json`, so the gateway's
//! copy needs nothing from this workspace. TypeScript derives sit on lines of
//! their own (`cfg_attr(feature = "ts", ...)`), which the gateway's copy drops.

use serde::{Deserialize, Deserializer, Serialize};

/// The router's owner cap; the full tenant-prefixed subject, never stripped (§3 rule 7).
pub const MAX_OWNER_CHARS: usize = 512;
/// A transition batch on the link (§7).
pub const MAX_EVENTS_PER_FRAME: usize = 50;
/// The jobs an `algos` account entry shows, in TEAL-340's order (§6.3).
pub const MAX_ALGO_JOBS_SHOWN: usize = 2;
/// Rows a `positions` frame carries; `rowCount` stays the true count.
pub const MAX_POSITION_ROWS: usize = 64;
/// Accounts one owner-level frame or one widget may name.
pub const MAX_ACCOUNTS: usize = 64;

// ---------------------------------------------------------------------------
// Shared closed vocabulary
// ---------------------------------------------------------------------------

/// Only version 1 deserializes; a breaking change is a new type (§6.6).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts", ts(type = "1"))]
pub struct V1;

impl Serialize for V1 {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u8(1)
    }
}

impl<'de> Deserialize<'de> for V1 {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match u8::deserialize(deserializer)? {
            1 => Ok(V1),
            other => Err(serde::de::Error::custom(format!(
                "unsupported version {other}"
            ))),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "lowercase")]
pub enum EventClass {
    Transition,
    State,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub enum Source {
    Manual,
    Webhook,
    Signal,
    Algo,
    AutoStop,
    Venue,
    System,
}

/// An order's side.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "lowercase")]
pub enum OrderSide {
    Buy,
    Sell,
}

/// A position's side.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "lowercase")]
pub enum PositionSide {
    Long,
    Short,
}

/// An exec's step side may be none.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "lowercase")]
pub enum StepSide {
    Buy,
    Sell,
    None,
}

/// Today's host-notification spelling (`chase`, not `chaser`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "lowercase")]
pub enum AlgoType {
    Chase,
    Twap,
    Exec,
}

/// safe-cex's order types, by their wire spelling (pinned against
/// `safe_cex_types::OrderType` in `tests/generated.rs`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub enum OrderType {
    #[serde(rename = "market")]
    Market,
    #[serde(rename = "limit")]
    Limit,
    #[serde(rename = "conditional")]
    Conditional,
    #[serde(rename = "stop_market")]
    StopLoss,
    #[serde(rename = "take_profit_market")]
    TakeProfit,
    #[serde(rename = "trailing_stop_market")]
    TrailingStopLoss,
}

/// The account an event is about. `digest` is the box's `accountDigest`
/// (`host_notify::Scope`): 64 lowercase hex, mapped to a label only on the
/// owner's own device (§6.1). `null` on the envelope means owner-level.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct AccountRef {
    pub digest: String,
    pub venue: String,
}

/// Where a frame sits in its account's history (§6.4).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct Stream {
    /// One resident incarnation: box, boot and a per-boot counter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub epoch: Option<String>,
    /// The router's lease epoch for the owner; null when the box holds no lease.
    pub owner_epoch: Option<u64>,
    /// Transitions only: per (owner, account, epoch), from 1, gapless.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub seq: Option<u64>,
    /// State only: the last transition this value includes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub as_of_seq: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct Correlation {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub trigger_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub automation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub job_id: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct Causation {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub event_id: Option<String>,
    pub hops: u8,
}

/// A T1 section: absent when nobody registered T1 interest, `null` when it was
/// asked for and not captured (§6.5), never zeros.
#[derive(Clone, Debug, PartialEq, Default)]
pub enum T1<T> {
    #[default]
    Absent,
    NotCaptured,
    Present(T),
}

impl<T> T1<T> {
    pub fn is_absent(&self) -> bool {
        matches!(self, T1::Absent)
    }
    pub fn present(&self) -> Option<&T> {
        match self {
            T1::Present(value) => Some(value),
            _ => None,
        }
    }
}

impl<T: Serialize> Serialize for T1<T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            T1::Present(value) => value.serialize(serializer),
            // Absent is skipped by its field; only NotCaptured reaches here as null.
            _ => serializer.serialize_none(),
        }
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for T1<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(match Option::<T>::deserialize(deserializer)? {
            Some(value) => T1::Present(value),
            None => T1::NotCaptured,
        })
    }
}

// ---------------------------------------------------------------------------
// Account plane: the envelope (§6.1)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct AccountEventV1 {
    pub v: V1,
    /// 64 lowercase hex, deterministic (§6.4).
    pub id: String,
    pub class: EventClass,
    /// The full prefixed subject. Never in a consumer payload.
    pub owner: String,
    /// `null`: an owner-level event (`algos`, `alert.fired`).
    pub account: Option<AccountRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub stream: Option<Stream>,
    /// The venue's time, when the venue reports one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub occurred_at: Option<u64>,
    /// The producer's clock.
    pub observed_at: u64,
    pub source: Source,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub correlation: Option<Correlation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub causation: Option<Causation>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(optional, type = "true"))]
    pub replayed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub client_present: Option<bool>,
    /// Salted per user before any push, as today.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub collapse_key: Option<String>,
    /// `kind`, `t0` and `t1`, typed per kind.
    #[serde(flatten)]
    pub body: AccountBody,
}

/// The closed account catalog (§6.3): `kind` with its T0 and T1 sections.
/// A kind this build does not know deserializes as `Unknown`, which consumers
/// ignore and the hub never forwards to a push adapter (§6.6).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "kind")]
pub enum AccountBody {
    #[serde(rename = "fill")]
    Fill {
        t0: FillT0,
        #[serde(default, skip_serializing_if = "T1::is_absent")]
        #[cfg_attr(feature = "ts", ts(optional = nullable))]
        t1: T1<FillT1>,
    },
    #[serde(rename = "order.accepted")]
    OrderAccepted {
        t0: OrderT0,
        #[serde(default, skip_serializing_if = "T1::is_absent")]
        #[cfg_attr(feature = "ts", ts(optional = nullable))]
        t1: T1<OrderT1>,
    },
    #[serde(rename = "order.rejected")]
    OrderRejected {
        t0: OrderRejectedT0,
        #[serde(default, skip_serializing_if = "T1::is_absent")]
        #[cfg_attr(feature = "ts", ts(optional = nullable))]
        t1: T1<OrderT1>,
    },
    #[serde(rename = "order.cancelled")]
    OrderCancelled { t0: OrderCancelledT0 },
    #[serde(rename = "position.changed")]
    PositionChanged {
        t0: PositionChangedT0,
        #[serde(default, skip_serializing_if = "T1::is_absent")]
        #[cfg_attr(feature = "ts", ts(optional = nullable))]
        t1: T1<PositionChangedT1>,
    },
    #[serde(rename = "positions")]
    Positions {
        t0: PositionsT0,
        #[serde(default, skip_serializing_if = "T1::is_absent")]
        #[cfg_attr(feature = "ts", ts(optional = nullable))]
        t1: T1<PositionsT1>,
    },
    #[serde(rename = "account")]
    Account {
        t0: AccountStateT0,
        #[serde(default, skip_serializing_if = "T1::is_absent")]
        #[cfg_attr(feature = "ts", ts(optional = nullable))]
        t1: T1<AccountStateT1>,
    },
    #[serde(rename = "algos")]
    Algos {
        t0: AlgosT0,
        #[serde(default, skip_serializing_if = "T1::is_absent")]
        #[cfg_attr(feature = "ts", ts(optional = nullable))]
        t1: T1<AlgosT1>,
    },
    #[serde(rename = "algo.started")]
    AlgoStarted {
        t0: AlgoStartedT0,
        #[serde(default, skip_serializing_if = "T1::is_absent")]
        #[cfg_attr(feature = "ts", ts(optional = nullable))]
        t1: T1<AlgoStartedT1>,
    },
    #[serde(rename = "algo.stopped")]
    AlgoStopped {
        t0: AlgoStoppedT0,
        #[serde(default, skip_serializing_if = "T1::is_absent")]
        #[cfg_attr(feature = "ts", ts(optional = nullable))]
        t1: T1<AlgoStoppedT1>,
    },
    #[serde(rename = "risk.autoStop.failed")]
    RiskAutoStopFailed {
        t0: RiskAutoStopFailedT0,
        #[serde(default, skip_serializing_if = "T1::is_absent")]
        #[cfg_attr(feature = "ts", ts(optional = nullable))]
        t1: T1<RiskAutoStopFailedT1>,
    },
    #[serde(rename = "risk.gate.refused")]
    RiskGateRefused {
        t0: RiskGateRefusedT0,
        #[serde(default, skip_serializing_if = "T1::is_absent")]
        #[cfg_attr(feature = "ts", ts(optional = nullable))]
        t1: T1<RiskGateRefusedT1>,
    },
    #[serde(rename = "account.keyRefused")]
    AccountKeyRefused { t0: KeyRefusedT0 },
    #[serde(rename = "delegated.shutdownWarning")]
    ShutdownWarning { t0: ShutdownT0 },
    #[serde(rename = "delegated.shutdown")]
    Shutdown { t0: ShutdownT0 },
    #[serde(rename = "trigger.executed")]
    TriggerExecuted { t0: TriggerT0 },
    #[serde(rename = "trigger.refused")]
    TriggerRefused { t0: TriggerRefusedT0 },
    #[serde(rename = "alert.fired")]
    AlertFired { t0: AlertFiredT0 },
    #[serde(other)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

/// The catalog as a fieldless enum, for subscriptions (§4.4 `selects`) and
/// allowlists. `AccountBody::kind` maps a body to it; a test pins that every
/// body's tag is this kind's spelling.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub enum AccountKind {
    #[serde(rename = "fill")]
    Fill,
    #[serde(rename = "order.accepted")]
    OrderAccepted,
    #[serde(rename = "order.rejected")]
    OrderRejected,
    #[serde(rename = "order.cancelled")]
    OrderCancelled,
    #[serde(rename = "position.changed")]
    PositionChanged,
    #[serde(rename = "positions")]
    Positions,
    #[serde(rename = "account")]
    Account,
    #[serde(rename = "algos")]
    Algos,
    #[serde(rename = "algo.started")]
    AlgoStarted,
    #[serde(rename = "algo.stopped")]
    AlgoStopped,
    #[serde(rename = "risk.autoStop.failed")]
    RiskAutoStopFailed,
    #[serde(rename = "risk.gate.refused")]
    RiskGateRefused,
    #[serde(rename = "account.keyRefused")]
    AccountKeyRefused,
    #[serde(rename = "delegated.shutdownWarning")]
    ShutdownWarning,
    #[serde(rename = "delegated.shutdown")]
    Shutdown,
    #[serde(rename = "trigger.executed")]
    TriggerExecuted,
    #[serde(rename = "trigger.refused")]
    TriggerRefused,
    #[serde(rename = "alert.fired")]
    AlertFired,
}

impl AccountKind {
    pub const ALL: [AccountKind; 18] = [
        Self::Fill,
        Self::OrderAccepted,
        Self::OrderRejected,
        Self::OrderCancelled,
        Self::PositionChanged,
        Self::Positions,
        Self::Account,
        Self::Algos,
        Self::AlgoStarted,
        Self::AlgoStopped,
        Self::RiskAutoStopFailed,
        Self::RiskGateRefused,
        Self::AccountKeyRefused,
        Self::ShutdownWarning,
        Self::Shutdown,
        Self::TriggerExecuted,
        Self::TriggerRefused,
        Self::AlertFired,
    ];

    pub fn class(self) -> EventClass {
        match self {
            Self::Positions | Self::Account | Self::Algos => EventClass::State,
            _ => EventClass::Transition,
        }
    }

    /// Owner-level kinds carry `account: null`; every other kind names one.
    pub fn owner_level(self) -> bool {
        matches!(self, Self::Algos | Self::AlertFired)
    }

    /// The spelling an event id hashes (§6.4): today's for the two kinds that
    /// exist today, so an id does not depend on which box version sent it.
    pub fn id_spelling(self) -> &'static str {
        match self {
            Self::OrderRejected => "orderRejected",
            Self::AlgoStopped => "algoStopped",
            other => other.wire(),
        }
    }

    pub fn wire(self) -> &'static str {
        match self {
            Self::Fill => "fill",
            Self::OrderAccepted => "order.accepted",
            Self::OrderRejected => "order.rejected",
            Self::OrderCancelled => "order.cancelled",
            Self::PositionChanged => "position.changed",
            Self::Positions => "positions",
            Self::Account => "account",
            Self::Algos => "algos",
            Self::AlgoStarted => "algo.started",
            Self::AlgoStopped => "algo.stopped",
            Self::RiskAutoStopFailed => "risk.autoStop.failed",
            Self::RiskGateRefused => "risk.gate.refused",
            Self::AccountKeyRefused => "account.keyRefused",
            Self::ShutdownWarning => "delegated.shutdownWarning",
            Self::Shutdown => "delegated.shutdown",
            Self::TriggerExecuted => "trigger.executed",
            Self::TriggerRefused => "trigger.refused",
            Self::AlertFired => "alert.fired",
        }
    }
}

impl AccountBody {
    /// `None` for a kind this build does not know.
    pub fn kind(&self) -> Option<AccountKind> {
        Some(match self {
            Self::Fill { .. } => AccountKind::Fill,
            Self::OrderAccepted { .. } => AccountKind::OrderAccepted,
            Self::OrderRejected { .. } => AccountKind::OrderRejected,
            Self::OrderCancelled { .. } => AccountKind::OrderCancelled,
            Self::PositionChanged { .. } => AccountKind::PositionChanged,
            Self::Positions { .. } => AccountKind::Positions,
            Self::Account { .. } => AccountKind::Account,
            Self::Algos { .. } => AccountKind::Algos,
            Self::AlgoStarted { .. } => AccountKind::AlgoStarted,
            Self::AlgoStopped { .. } => AccountKind::AlgoStopped,
            Self::RiskAutoStopFailed { .. } => AccountKind::RiskAutoStopFailed,
            Self::RiskGateRefused { .. } => AccountKind::RiskGateRefused,
            Self::AccountKeyRefused { .. } => AccountKind::AccountKeyRefused,
            Self::ShutdownWarning { .. } => AccountKind::ShutdownWarning,
            Self::Shutdown { .. } => AccountKind::Shutdown,
            Self::TriggerExecuted { .. } => AccountKind::TriggerExecuted,
            Self::TriggerRefused { .. } => AccountKind::TriggerRefused,
            Self::AlertFired { .. } => AccountKind::AlertFired,
            Self::Unknown => return None,
        })
    }

    /// Drops every amount, for a consumer that may not show them (§6.5, §18).
    /// A section that was asked for stays marked `null`, never zeros.
    pub fn without_t1(&self) -> Self {
        fn strip<T>(t1: &T1<T>) -> T1<T> {
            if t1.is_absent() {
                T1::Absent
            } else {
                T1::NotCaptured
            }
        }
        let mut body = self.clone();
        match &mut body {
            Self::Fill { t1, .. } => *t1 = strip(t1),
            Self::OrderAccepted { t1, .. } | Self::OrderRejected { t1, .. } => *t1 = strip(t1),
            Self::PositionChanged { t1, .. } => *t1 = strip(t1),
            Self::Positions { t1, .. } => *t1 = strip(t1),
            Self::Account { t1, .. } => *t1 = strip(t1),
            Self::Algos { t1, .. } => *t1 = strip(t1),
            Self::AlgoStarted { t1, .. } => *t1 = strip(t1),
            Self::AlgoStopped { t1, .. } => *t1 = strip(t1),
            Self::RiskAutoStopFailed { t1, .. } => *t1 = strip(t1),
            Self::RiskGateRefused { t1, .. } => *t1 = strip(t1),
            Self::OrderCancelled { .. }
            | Self::AccountKeyRefused { .. }
            | Self::ShutdownWarning { .. }
            | Self::Shutdown { .. }
            | Self::TriggerExecuted { .. }
            | Self::TriggerRefused { .. }
            | Self::AlertFired { .. }
            | Self::Unknown => {}
        }
        body
    }
}

// --- T0 and T1 sections, per kind (§6.3) -----------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub enum FillVerb {
    Filled,
    PartiallyFilled,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct FillT0 {
    pub symbol: String,
    pub side: OrderSide,
    pub verb: FillVerb,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub algo: Option<AlgoType>,
    /// 64 hex, equal on every resident of the venue account (AGT-196).
    pub fill_key: String,
    pub placed_here: bool,
    /// TEAL-160: 32-hex per-fill tokens. Push-only: never stored.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(as = "Option<Vec<String>>", optional))]
    pub fill_tokens: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct FillT1 {
    pub quantity: Option<f64>,
    pub average_price: Option<f64>,
    pub fee: Option<f64>,
    pub realized_pnl: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct OrderT0 {
    pub symbol: String,
    pub side: OrderSide,
    pub order_type: OrderType,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct OrderT1 {
    pub quantity: Option<f64>,
    pub price: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub trigger: Option<f64>,
}

/// A closed reason code, `^[a-z][A-Za-z0-9]{0,47}$`. Each kind's set is owned
/// by its producer phase; the pattern keeps free text off every lane.
pub type ReasonCode = String;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct OrderRejectedT0 {
    pub symbol: String,
    pub side: OrderSide,
    /// Today's `venueRejected` for an algo placement the venue refused.
    pub reason: ReasonCode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub algo: Option<AlgoType>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub enum CancelCause {
    User,
    Venue,
    Expiry,
    AutoStop,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct OrderCancelledT0 {
    pub symbol: String,
    pub side: OrderSide,
    pub cause: CancelCause,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub enum PositionVerb {
    Opened,
    Increased,
    Reduced,
    Closed,
    Flipped,
    Liquidated,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct PositionChangedT0 {
    pub symbol: String,
    pub side: PositionSide,
    pub verb: PositionVerb,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct PositionChangedT1 {
    pub size: Option<f64>,
    pub entry_price: Option<f64>,
    pub realized_pnl: Option<f64>,
}

/// One position leg; hedged legs are separate rows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct PositionRowT0 {
    pub symbol: String,
    pub side: PositionSide,
    /// The currency the row's uPnL is in (quote, or base on an inverse market).
    pub upnl_currency: Option<String>,
}

/// `positions` state. `loaded` is the store's completeness proof
/// (`Store::positions_complete()`), read in the same engine turn as the rows:
/// flat, an empty list and totals need it; open rows show without it (§8).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct PositionsT0 {
    pub loaded: bool,
    /// The largest exposures first, at most `MAX_POSITION_ROWS`.
    pub rows: Vec<PositionRowT0>,
    pub row_count: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct PositionRowT1 {
    /// Absolute, in the store's contracts.
    pub size: Option<f64>,
    pub entry_price: Option<f64>,
    pub mark_price: Option<f64>,
    pub upnl: Option<f64>,
    pub liquidation_price: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct Totals {
    /// Over every row, not only those shown; null when they cannot be summed.
    pub upnl: Option<f64>,
    pub currency: Option<String>,
}

/// Index-aligned with `PositionsT0::rows`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct PositionsT1 {
    pub rows: Vec<PositionRowT1>,
    /// Only with `loaded: true`.
    pub totals: Option<Totals>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub enum ConnectionState {
    Connected,
    Reconnecting,
    Disconnected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub enum KeyState {
    Ok,
    Refused,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct AccountStateT0 {
    pub connection: ConnectionState,
    pub key: KeyState,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct AccountStateT1 {
    pub equity: Option<f64>,
    pub margin_ratio: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub enum JobStatus {
    Running,
    Paused,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct AlgoJobT0 {
    pub job_id: String,
    pub algo: AlgoType,
    pub symbol: String,
    pub side: StepSide,
    pub status: JobStatus,
    pub price_decimals: u8,
    pub size_decimals: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub completed_steps: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub total_steps: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub current_step_symbol: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub current_step_side: Option<StepSide>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct AlgoAccountT0 {
    pub account: AccountRef,
    /// Every active job on the account.
    pub job_count: u32,
    /// The first `MAX_ALGO_JOBS_SHOWN` in TEAL-340's order.
    pub jobs: Vec<AlgoJobT0>,
}

/// Owner-level `algos` state; its `stream` carries only the box's `ownerEpoch`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct AlgosT0 {
    /// A complete read; `false` never proves an empty list (§8).
    pub loaded: bool,
    pub accounts: Vec<AlgoAccountT0>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct AlgoJobT1 {
    pub filled: Option<f64>,
    pub target: Option<f64>,
    pub average_price: Option<f64>,
}

/// Index-aligned with `AlgosT0::accounts[*].jobs`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct AlgosT1 {
    pub accounts: Vec<Vec<AlgoJobT1>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct AlgoStartedT0 {
    pub algo: AlgoType,
    pub symbol: String,
    pub side: StepSide,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct AlgoStartedT1 {
    pub target: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub enum AlgoStopCause {
    Finished,
    User,
    Error,
    ServerRestart,
    ModeReleased,
    HostLost,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct AlgoStoppedT0 {
    pub algo: AlgoType,
    pub cause: AlgoStopCause,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub symbol: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub side: Option<StepSide>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct AlgoStoppedT1 {
    pub filled: Option<f64>,
    pub average_price: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct RiskAutoStopFailedT0 {
    pub symbol: String,
    pub side: PositionSide,
    pub reason: ReasonCode,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct RiskAutoStopFailedT1 {
    pub stop_price: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct RiskGateRefusedT0 {
    pub side: OrderSide,
    pub reason: ReasonCode,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct RiskGateRefusedT1 {
    pub requested_size: Option<f64>,
    pub allowed_size: Option<f64>,
}

/// The box's `init_unverified` reason classes (`sdk-rs/hosts/server/CLAUDE.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum KeyReasonClass {
    KeyRejectedIpOrPermissions,
    KeyInvalid,
    VenueUnavailable,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct KeyRefusedT0 {
    pub reason_class: KeyReasonClass,
    /// A signed integer of at most eight digits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub venue_code: Option<i32>,
}

/// Today's retention causes; `serverRestart` stays a diagnostic, never stored or pushed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub enum ShutdownCause {
    #[serde(rename = "noClient48h")]
    NoClient48h,
    #[serde(rename = "proxyTokenExpired")]
    ProxyTokenExpired,
    #[serde(rename = "serverRestart")]
    ServerRestart,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct ShutdownT0 {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub cause: Option<ShutdownCause>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub enum ActionOutcome {
    Placed,
    Applied,
    Started,
    Refused,
    Unknown,
    NotAttempted,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct MarketRef {
    pub venue: String,
    pub symbol: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct TriggerActionT0 {
    pub verb: ReasonCode,
    /// The symbol token as written, pattern-checked like `symbol`.
    pub symbol_input: Option<String>,
    pub market: Option<MarketRef>,
    pub outcome: ActionOutcome,
    pub sized_down: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub reason: Option<ReasonCode>,
    /// With `riskPolicyStale`: the revision the refusal names (§14).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub risk_policy_revision: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct TriggerT0 {
    pub automation_id: String,
    pub actions: Vec<TriggerActionT0>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct TriggerRefusedT0 {
    pub automation_id: String,
    /// A limit, `duplicate`, `noSession`, `accountNotFound`, `ledgerFull`,
    /// `tooLarge`, or the first refused action's reason (§6.3).
    pub reason: ReasonCode,
    pub actions: Vec<TriggerActionT0>,
}

/// A market price is not T1: the fired price and the user's own threshold are T0 (§6.5).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct AlertFiredT0 {
    /// The `price_alert_events` row id.
    pub alert_event_id: String,
    pub alert_id: String,
    pub venue: String,
    pub symbol: String,
    pub condition: ReasonCode,
    pub fired_price: Option<f64>,
    pub threshold: Option<f64>,
}

// ---------------------------------------------------------------------------
// Market plane (§5.2): public, keyed by market, no owner and no tier
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct MarketEventV1 {
    pub v: V1,
    pub market: MarketRef,
    /// A snapshot loads the book but never makes a price current (§5.3).
    pub snapshot: bool,
    #[serde(flatten)]
    pub body: MarketBody,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "kind")]
pub enum MarketBody {
    /// State: latest wins, carries no id.
    #[serde(rename = "market.ticker")]
    Ticker {
        last: Option<f64>,
        #[serde(rename = "changePercent")]
        change_percent: Option<f64>,
        /// When the venue last sent a delta; a stale date counts from it.
        #[serde(rename = "venueDeltaAt")]
        venue_delta_at: Option<u64>,
    },
    /// Transition: id = sha256("market" \0 venue \0 symbol \0 kind \0 interval \0 openTime).
    #[serde(rename = "market.candle")]
    Candle {
        id: String,
        interval: CandleInterval,
        #[serde(rename = "openTime")]
        open_time: u64,
        open: f64,
        high: f64,
        low: f64,
        close: f64,
        volume: f64,
    },
    #[serde(other)]
    #[cfg_attr(feature = "ts", ts(skip))]
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub enum CandleInterval {
    #[serde(rename = "1m")]
    OneMinute,
}

// ---------------------------------------------------------------------------
// Device contract (§19 D1): the widget's registration frames on the gateway
// socket and its one read. Behaviour around these types: WIDGET_DEVICE.md.
// ---------------------------------------------------------------------------

/// What a device reports on the gateway socket at connect and on every change
/// (§18): its active profile's privacy mode and a hash of that profile's name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct PrivacyReport {
    pub privacy_mode: bool,
    /// 64 lowercase hex: SHA-256 of the active profile's name.
    pub profile_hash: String,
}

/// Client frames, after `rpc.auth`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "type")]
pub enum WidgetClientFrame {
    #[serde(rename = "widget.register")]
    Register {
        /// One per app installation: 32 lowercase hex, random, kept by the app.
        #[serde(rename = "widgetId")]
        widget_id: String,
        /// The WidgetKit push token (iOS 26+), lowercase hex; null before iOS 26.
        #[serde(rename = "pushToken")]
        push_token: Option<String>,
        /// The account digests the widget shows (the Phase 0 account join).
        accounts: Vec<String>,
        privacy: PrivacyReport,
        /// Mint a new credential, revoking the old one.
        #[serde(rename = "newCredential", default)]
        #[cfg_attr(feature = "ts", ts(as = "Option<bool>", optional))]
        new_credential: bool,
    },
    #[serde(rename = "widget.unregister")]
    Unregister {
        #[serde(rename = "widgetId")]
        widget_id: String,
    },
    #[serde(rename = "device.privacy")]
    Privacy {
        #[serde(flatten)]
        report: PrivacyReport,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum WidgetErrorCode {
    AuthRequired,
    Invalid,
    Unavailable,
    RateLimited,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "type")]
pub enum WidgetServerFrame {
    #[serde(rename = "widget.registered")]
    Registered {
        #[serde(rename = "widgetId")]
        widget_id: String,
        /// Set only when a credential was minted: on the first registration,
        /// after an owner change, or on `newCredential`. Shown once.
        credential: Option<String>,
    },
    #[serde(rename = "widget.unregistered")]
    Unregistered {
        #[serde(rename = "widgetId")]
        widget_id: String,
    },
    #[serde(rename = "widget.error")]
    Error {
        code: WidgetErrorCode,
        message: String,
        #[serde(rename = "widgetId")]
        widget_id: Option<String>,
    },
}

/// How current one account's last value is, for this widget (§8, §10.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub enum Freshness {
    Fresh,
    /// A frame exists but is past the freshness limit, from an ended epoch or
    /// behind a down link: show it as of `observedAt`, never as flat.
    Delayed,
    /// No frame since the hub started.
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct WidgetAccountV1 {
    pub account: AccountRef,
    pub freshness: Freshness,
    pub observed_at: Option<u64>,
    /// The account's last `positions` value, as the box sent it.
    pub positions: Option<PositionsT0>,
    /// `T1::NotCaptured` (null) under privacy mode or when the box sent no amounts.
    #[serde(default, skip_serializing_if = "T1::is_absent")]
    #[cfg_attr(feature = "ts", ts(optional = nullable))]
    pub amounts: T1<PositionsT1>,
}

/// `GET /widget/v1/summary` with `Authorization: Bearer <credential>`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct WidgetSummaryV1 {
    pub v: V1,
    pub server_time: u64,
    /// True when privacy mode withheld every amount.
    pub privacy_mode: bool,
    /// In the order the registration named them.
    pub accounts: Vec<WidgetAccountV1>,
}

// ---------------------------------------------------------------------------
// Validation: the one check every producer runs before sending and the hub
// runs at ingest (§7, §20 item 5).
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Invalid {
    Id,
    Owner,
    Account,
    Venue,
    Symbol,
    Class,
    UnknownKind,
    Stream,
    Bounds,
    Reason,
    Hex,
}

fn hex(text: &str, len: usize) -> bool {
    text.len() == len
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Today's host-notification symbol rule: never truncated, omitted or refused.
pub fn valid_symbol(symbol: &str) -> bool {
    !symbol.is_empty()
        && symbol.len() <= 40
        && symbol
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_/.:".contains(&b))
}

pub fn valid_venue(venue: &str) -> bool {
    (2..=32).contains(&venue.len())
        && venue
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

pub fn valid_owner(owner: &str) -> bool {
    !owner.is_empty()
        && owner.chars().count() <= MAX_OWNER_CHARS
        && !owner.chars().any(char::is_control)
}

pub fn valid_reason(reason: &str) -> bool {
    let mut bytes = reason.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_lowercase())
        && reason.len() <= 48
        && bytes.all(|b| b.is_ascii_alphanumeric())
}

pub fn valid_digest(digest: &str) -> bool {
    hex(digest, 64)
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_:".contains(&b))
}

fn check(ok: bool, why: Invalid) -> Result<(), Invalid> {
    if ok { Ok(()) } else { Err(why) }
}

impl AccountEventV1 {
    pub fn validate(&self) -> Result<(), Invalid> {
        check(hex(&self.id, 64), Invalid::Id)?;
        check(valid_owner(&self.owner), Invalid::Owner)?;
        let kind = self.body.kind().ok_or(Invalid::UnknownKind)?;
        check(kind.class() == self.class, Invalid::Class)?;
        match &self.account {
            None => check(kind.owner_level(), Invalid::Account)?,
            Some(account) => {
                check(!kind.owner_level(), Invalid::Account)?;
                check(valid_digest(&account.digest), Invalid::Account)?;
                check(valid_venue(&account.venue), Invalid::Venue)?;
            }
        }
        if let Some(stream) = &self.stream {
            check(
                stream.epoch.as_deref().is_none_or(valid_id),
                Invalid::Stream,
            )?;
            let transition = self.class == EventClass::Transition;
            check(
                (transition || stream.seq.is_none()) && (!transition || stream.as_of_seq.is_none()),
                Invalid::Stream,
            )?;
        }
        if let Some(correlation) = &self.correlation {
            for id in [
                &correlation.trigger_id,
                &correlation.automation_id,
                &correlation.job_id,
            ]
            .into_iter()
            .flatten()
            {
                check(valid_id(id), Invalid::Id)?;
            }
        }
        if let Some(key) = &self.collapse_key {
            check(valid_id(key), Invalid::Id)?;
        }
        self.body.validate()
    }
}

impl AccountBody {
    fn validate(&self) -> Result<(), Invalid> {
        let symbol = |s: &str| check(valid_symbol(s), Invalid::Symbol);
        let reason = |r: &str| check(valid_reason(r), Invalid::Reason);
        match self {
            Self::Fill { t0, .. } => {
                symbol(&t0.symbol)?;
                check(hex(&t0.fill_key, 64), Invalid::Hex)?;
                check(t0.fill_tokens.len() <= 16, Invalid::Bounds)?;
                check(t0.fill_tokens.iter().all(|t| hex(t, 32)), Invalid::Hex)
            }
            Self::OrderAccepted { t0, .. } => symbol(&t0.symbol),
            Self::OrderRejected { t0, .. } => {
                symbol(&t0.symbol)?;
                reason(&t0.reason)
            }
            Self::OrderCancelled { t0 } => symbol(&t0.symbol),
            Self::PositionChanged { t0, .. } => symbol(&t0.symbol),
            Self::Positions { t0, t1 } => {
                check(t0.rows.len() <= MAX_POSITION_ROWS, Invalid::Bounds)?;
                check(t0.rows.len() <= t0.row_count as usize, Invalid::Bounds)?;
                for row in &t0.rows {
                    symbol(&row.symbol)?;
                    check(
                        row.upnl_currency.as_deref().is_none_or(valid_currency),
                        Invalid::Symbol,
                    )?;
                }
                if let Some(t1) = t1.present() {
                    check(t1.rows.len() == t0.rows.len(), Invalid::Bounds)?;
                    check(t0.loaded || t1.totals.is_none(), Invalid::Bounds)?;
                }
                Ok(())
            }
            Self::Account { .. } => Ok(()),
            Self::Algos { t0, t1 } => {
                check(t0.accounts.len() <= MAX_ACCOUNTS, Invalid::Bounds)?;
                for entry in &t0.accounts {
                    check(valid_digest(&entry.account.digest), Invalid::Account)?;
                    check(valid_venue(&entry.account.venue), Invalid::Venue)?;
                    check(
                        entry.jobs.len() == (entry.job_count as usize).min(MAX_ALGO_JOBS_SHOWN),
                        Invalid::Bounds,
                    )?;
                    for job in &entry.jobs {
                        check(valid_id(&job.job_id), Invalid::Id)?;
                        symbol(&job.symbol)?;
                        check(
                            job.price_decimals <= 12 && job.size_decimals <= 12,
                            Invalid::Bounds,
                        )?;
                    }
                }
                if let Some(t1) = t1.present() {
                    check(t1.accounts.len() == t0.accounts.len(), Invalid::Bounds)?;
                    for (jobs, entry) in t1.accounts.iter().zip(&t0.accounts) {
                        check(jobs.len() == entry.jobs.len(), Invalid::Bounds)?;
                    }
                }
                Ok(())
            }
            Self::AlgoStarted { t0, .. } => symbol(&t0.symbol),
            Self::AlgoStopped { t0, .. } => t0.symbol.as_deref().map_or(Ok(()), symbol),
            Self::RiskAutoStopFailed { t0, .. } => {
                symbol(&t0.symbol)?;
                reason(&t0.reason)
            }
            Self::RiskGateRefused { t0, .. } => reason(&t0.reason),
            Self::AccountKeyRefused { t0 } => check(
                t0.venue_code
                    .is_none_or(|code| code.unsigned_abs() <= 99_999_999),
                Invalid::Bounds,
            ),
            Self::ShutdownWarning { .. } | Self::Shutdown { .. } => Ok(()),
            Self::TriggerExecuted { t0 } => validate_actions(&t0.automation_id, &t0.actions),
            Self::TriggerRefused { t0 } => {
                reason(&t0.reason)?;
                validate_actions(&t0.automation_id, &t0.actions)
            }
            Self::AlertFired { t0 } => {
                check(
                    valid_id(&t0.alert_event_id) && valid_id(&t0.alert_id),
                    Invalid::Id,
                )?;
                check(valid_venue(&t0.venue), Invalid::Venue)?;
                symbol(&t0.symbol)?;
                reason(&t0.condition)
            }
            Self::Unknown => Err(Invalid::UnknownKind),
        }
    }
}

fn valid_currency(currency: &str) -> bool {
    !currency.is_empty()
        && currency.len() <= 32
        && currency.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn validate_actions(automation: &str, actions: &[TriggerActionT0]) -> Result<(), Invalid> {
    check(valid_id(automation), Invalid::Id)?;
    check(actions.len() <= 16, Invalid::Bounds)?;
    for action in actions {
        check(valid_reason(&action.verb), Invalid::Reason)?;
        check(
            action.reason.as_deref().is_none_or(valid_reason),
            Invalid::Reason,
        )?;
        check(
            action.symbol_input.as_deref().is_none_or(valid_symbol),
            Invalid::Symbol,
        )?;
        if let Some(market) = &action.market {
            check(valid_venue(&market.venue), Invalid::Venue)?;
            check(valid_symbol(&market.symbol), Invalid::Symbol)?;
        }
    }
    Ok(())
}

/// Currencies whose amounts may be summed as one "USD" total.
const USD_CLASS: [&str; 8] = [
    "USD", "USDT", "USDC", "USDE", "FDUSD", "BUSD", "DAI", "TUSD",
];

/// The one rule for summing uPnL across rows or accounts: every summand known
/// and in one currency, or every one in the USD stablecoin class (reported as
/// `USD`). Anything else is `upnl: null`, never a mixed number.
pub fn sum_upnl<'a>(rows: impl IntoIterator<Item = (Option<f64>, Option<&'a str>)>) -> Totals {
    const UNKNOWN: Totals = Totals {
        upnl: None,
        currency: None,
    };
    let in_usd_class = |c: &str| USD_CLASS.iter().any(|usd| usd.eq_ignore_ascii_case(c));
    let (mut total, mut first, mut same, mut usd) = (0.0, None::<String>, true, true);
    for (upnl, currency) in rows {
        let (Some(upnl), Some(currency)) = (upnl.filter(|v| v.is_finite()), currency) else {
            return UNKNOWN;
        };
        total += upnl;
        usd &= in_usd_class(currency);
        match &first {
            None => first = Some(currency.to_ascii_uppercase()),
            Some(seen) => same &= seen.eq_ignore_ascii_case(currency),
        }
    }
    match first {
        None => Totals {
            upnl: Some(0.0),
            currency: None,
        },
        Some(currency) if same => Totals {
            upnl: Some(total),
            currency: Some(currency),
        },
        Some(_) if usd => Totals {
            upnl: Some(total),
            currency: Some("USD".into()),
        },
        Some(_) => UNKNOWN,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn fill() -> AccountEventV1 {
        AccountEventV1 {
            v: V1,
            id: "a".repeat(64),
            class: EventClass::Transition,
            owner: "disrupt:auth0|user".into(),
            account: Some(AccountRef {
                digest: "b".repeat(64),
                venue: "bybit".into(),
            }),
            stream: Some(Stream {
                epoch: Some("exchange-01:boot:7".into()),
                owner_epoch: Some(3),
                seq: Some(1),
                as_of_seq: None,
            }),
            occurred_at: None,
            observed_at: 1,
            source: Source::Manual,
            correlation: None,
            causation: None,
            replayed: false,
            client_present: Some(false),
            collapse_key: None,
            body: AccountBody::Fill {
                t0: FillT0 {
                    symbol: "BTCUSDT".into(),
                    side: OrderSide::Buy,
                    verb: FillVerb::Filled,
                    algo: None,
                    fill_key: "c".repeat(64),
                    placed_here: true,
                    fill_tokens: vec![],
                },
                t1: T1::Absent,
            },
        }
    }

    #[test]
    fn the_envelope_round_trips_with_kind_t0_and_t1_beside_its_fields() {
        let mut event = fill();
        let wire = serde_json::to_value(&event).unwrap();
        assert_eq!(wire["v"], 1);
        assert_eq!(wire["kind"], "fill");
        assert_eq!(wire["t0"]["fillKey"], "c".repeat(64));
        assert!(wire.get("t1").is_none(), "no T1 interest: absent");
        assert_eq!(
            serde_json::from_value::<AccountEventV1>(wire).unwrap(),
            event
        );
        if let AccountBody::Fill { t1, .. } = &mut event.body {
            *t1 = T1::NotCaptured;
        }
        let wire = serde_json::to_value(&event).unwrap();
        assert_eq!(
            wire["t1"],
            Value::Null,
            "asked for, not captured: null, never zeros"
        );
        assert_eq!(
            serde_json::from_value::<AccountEventV1>(wire).unwrap(),
            event
        );
        event.validate().unwrap();
    }

    #[test]
    fn only_version_one_deserializes_and_an_unknown_kind_is_ignorable() {
        let mut wire = serde_json::to_value(fill()).unwrap();
        wire["v"] = json!(2);
        assert!(serde_json::from_value::<AccountEventV1>(wire.clone()).is_err());
        wire["v"] = json!(1);
        wire["kind"] = json!("future.kind");
        wire["t0"] = json!({"anything": 1});
        let event: AccountEventV1 = serde_json::from_value(wire).unwrap();
        assert_eq!(event.body, AccountBody::Unknown);
        assert_eq!(event.validate(), Err(Invalid::UnknownKind));
    }

    #[test]
    fn every_body_tag_is_its_kinds_spelling_and_class() {
        for kind in AccountKind::ALL {
            assert_eq!(serde_json::to_value(kind).unwrap(), kind.wire());
        }
        let body = serde_json::to_value(&fill().body).unwrap();
        assert_eq!(body["kind"], AccountKind::Fill.wire());
        assert_eq!(AccountKind::OrderRejected.id_spelling(), "orderRejected");
        assert_eq!(AccountKind::AlgoStopped.id_spelling(), "algoStopped");
        assert_eq!(AccountKind::Positions.class(), EventClass::State);
    }

    #[test]
    fn validate_admits_the_routers_512_character_owner_and_no_more() {
        let mut event = fill();
        event.owner = format!("disrupt:{}", "x".repeat(MAX_OWNER_CHARS - 8));
        event.validate().unwrap();
        event.owner.push('x');
        assert_eq!(event.validate(), Err(Invalid::Owner));
    }

    #[test]
    fn validate_refuses_owner_level_mismatch_class_mismatch_and_bad_fields() {
        let mut event = fill();
        event.account = None;
        assert_eq!(event.validate(), Err(Invalid::Account));
        let mut event = fill();
        event.class = EventClass::State;
        assert_eq!(event.validate(), Err(Invalid::Class));
        let mut event = fill();
        if let AccountBody::Fill { t0, .. } = &mut event.body {
            t0.symbol = "BTC USDT".into();
        }
        assert_eq!(event.validate(), Err(Invalid::Symbol));
        let mut event = fill();
        event.stream.as_mut().unwrap().as_of_seq = Some(1);
        assert_eq!(
            event.validate(),
            Err(Invalid::Stream),
            "asOfSeq is for state only"
        );
    }

    #[test]
    fn without_t1_marks_asked_sections_null_and_leaves_absent_ones_absent() {
        let body = AccountBody::Positions {
            t0: PositionsT0 {
                loaded: true,
                rows: vec![],
                row_count: 0,
            },
            t1: T1::Present(PositionsT1 {
                rows: vec![],
                totals: Some(Totals {
                    upnl: Some(1.0),
                    currency: None,
                }),
            }),
        };
        assert_eq!(
            serde_json::to_value(body.without_t1()).unwrap()["t1"],
            Value::Null
        );
        let absent = AccountBody::Positions {
            t0: PositionsT0 {
                loaded: true,
                rows: vec![],
                row_count: 0,
            },
            t1: T1::Absent,
        };
        assert!(
            serde_json::to_value(absent.without_t1())
                .unwrap()
                .get("t1")
                .is_none()
        );
    }

    #[test]
    fn upnl_sums_only_one_currency_or_the_usd_class() {
        let usdt = Some("USDT");
        let sum = sum_upnl([(Some(1.0), usdt), (Some(2.0), usdt)]);
        assert_eq!(
            (sum.upnl, sum.currency.as_deref()),
            (Some(3.0), Some("USDT"))
        );
        let mixed = sum_upnl([(Some(1.0), usdt), (Some(2.0), Some("usdc"))]);
        assert_eq!(
            (mixed.upnl, mixed.currency.as_deref()),
            (Some(3.0), Some("USD"))
        );
        let btc = sum_upnl([(Some(1.0), usdt), (Some(0.1), Some("BTC"))]);
        assert_eq!((btc.upnl, btc.currency), (None, None));
        let unknown = sum_upnl([(Some(1.0), usdt), (None, usdt)]);
        assert_eq!(unknown.upnl, None, "an unknown uPnL is no total");
        let empty = sum_upnl(std::iter::empty());
        assert_eq!((empty.upnl, empty.currency), (Some(0.0), None));
    }

    #[test]
    fn widget_frames_use_the_gateway_socket_shape() {
        let register: WidgetClientFrame = serde_json::from_value(json!({
            "type": "widget.register", "widgetId": "0".repeat(32), "pushToken": null,
            "accounts": ["b".repeat(64)], "privacy": {"privacyMode": false, "profileHash": "d".repeat(64)}
        }))
        .unwrap();
        assert!(matches!(
            register,
            WidgetClientFrame::Register {
                new_credential: false,
                ..
            }
        ));
        let privacy: WidgetClientFrame = serde_json::from_value(json!({
            "type": "device.privacy", "privacyMode": true, "profileHash": "d".repeat(64)
        }))
        .unwrap();
        assert!(matches!(privacy, WidgetClientFrame::Privacy { report } if report.privacy_mode));
        let error = serde_json::to_value(WidgetServerFrame::Error {
            code: WidgetErrorCode::RateLimited,
            message: "slow down".into(),
            widget_id: None,
        })
        .unwrap();
        assert_eq!(error["type"], "widget.error");
        assert_eq!(error["code"], "rate_limited");
    }

    #[test]
    fn market_events_carry_no_owner() {
        let event = MarketEventV1 {
            v: V1,
            market: MarketRef {
                venue: "bybit".into(),
                symbol: "BTCUSDT".into(),
            },
            snapshot: false,
            body: MarketBody::Ticker {
                last: Some(1.0),
                change_percent: None,
                venue_delta_at: Some(5),
            },
        };
        let wire = serde_json::to_value(&event).unwrap();
        assert_eq!(wire["kind"], "market.ticker");
        assert!(wire.get("owner").is_none());
        assert_eq!(
            serde_json::from_value::<MarketEventV1>(wire).unwrap(),
            event
        );
    }
}
