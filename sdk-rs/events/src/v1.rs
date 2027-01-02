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

/// The router's owner cap, in UTF-16 code units as its custody validator counts
/// them; the full tenant-prefixed subject, never stripped (§3 rule 7).
pub const MAX_OWNER_UTF16_UNITS: usize = 512;
/// A transition batch on the link (§7).
pub const MAX_EVENTS_PER_FRAME: usize = 50;
/// The jobs an `algos` account entry shows, in TEAL-340's order (§6.3).
pub const MAX_ALGO_JOBS_SHOWN: usize = 2;
/// Rows a `positions` frame carries; `rowCount` stays the true count.
pub const MAX_POSITION_ROWS: usize = 64;
/// Accounts one owner-level frame or one widget may name.
pub const MAX_ACCOUNTS: usize = 64;
/// A fill burst with more than this sends no tokens (TEAL-160).
pub const MAX_FILL_TOKENS: usize = 16;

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
    /// The receiver must know this one before a box may run grids.
    Grid,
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

/// An account digest is this many lowercase hex characters; `valid_digest`
/// and the generated TypeScript `isAccountDigest` both read it.
pub const ACCOUNT_DIGEST_HEX_LEN: usize = 64;

/// The account join (§6.1): the fields the box adds to its
/// `account-signing-mode` acknowledgement so a device can map the digest
/// every event names back to its own account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct AccountJoinV1 {
    pub account_digest: String,
}

impl AccountJoinV1 {
    pub fn validate(&self) -> Result<(), Invalid> {
        check(valid_digest(&self.account_digest), Invalid::Account)
    }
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
#[derive(Clone, PartialEq, Default)]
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

/// Says which state, never the amounts: the T1 types derive no `Debug`.
impl<T> std::fmt::Debug for T1<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            T1::Absent => "Absent",
            T1::NotCaptured => "NotCaptured",
            T1::Present(_) => "Present(..)",
        })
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
// Account plane: the envelope (§6.1) and its projections
// ---------------------------------------------------------------------------

/// Every envelope field except `owner` and the body. Each projection below is
/// this plus what its lane may carry, so a field is declared once.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct EventMeta {
    pub v: V1,
    /// 64 lowercase hex, deterministic (§6.4): `event_id`.
    pub id: String,
    pub class: EventClass,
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
    /// Absent on `risk.*` and on replayed fills.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub client_present: Option<bool>,
    /// Salted per user before any push, as today.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub collapse_key: Option<String>,
}

/// The envelope a producer sends on the link and the hub admits: the only
/// type that holds both `owner` and T1.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct AccountEventV1 {
    /// The full prefixed subject. Never in a consumer payload (`ConsumerEventV1`).
    pub owner: String,
    #[serde(flatten)]
    pub meta: EventMeta,
    /// `kind`, `t0` and `t1`, typed per kind.
    #[serde(flatten)]
    pub body: AccountBody,
    /// Push-only data, a fill's TEAL-160 tokens, for the push adapter, which
    /// reads this type. `ConsumerEventV1` and `StoredEventV1` have no such
    /// field, so a device, a feed or a stored row cannot carry it (§6.5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub push: Option<FillPush>,
}

/// What a device, a feed or a webhook receives: no `owner` (§18). Amounts are
/// whatever `AccountEventV1::for_consumer` let through.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct ConsumerEventV1 {
    #[serde(flatten)]
    pub meta: EventMeta,
    #[serde(flatten)]
    pub body: AccountBody,
}

/// An `account_events` row: T0 only, with no T1 field and no push-only
/// section, so amounts and fill tokens cannot be stored (§6.5).
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct StoredEventV1 {
    pub owner: String,
    #[serde(flatten)]
    pub meta: EventMeta,
    #[serde(flatten)]
    pub body: StoredBody,
}

/// Amounts and the owner never reach a log through `{:?}`.
impl std::fmt::Debug for AccountEventV1 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountEventV1")
            .field("id", &self.meta.id)
            .field("kind", &self.body.kind())
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for AccountBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountBody")
            .field("kind", &self.kind())
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for StoredEventV1 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredEventV1")
            .field("id", &self.meta.id)
            .field("kind", &self.body.kind())
            .finish_non_exhaustive()
    }
}

/// Stands in for a credential or a device address in `Debug` output.
struct Redacted;

impl std::fmt::Debug for Redacted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted>")
    }
}

impl std::fmt::Debug for ConsumerEventV1 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConsumerEventV1")
            .field("id", &self.meta.id)
            .field("kind", &self.body.kind())
            .finish_non_exhaustive()
    }
}

impl AccountEventV1 {
    /// The `account_events` row for this event, or `None` for a live-only one
    /// (§6.3's Stored column).
    pub fn stored(&self) -> Option<StoredEventV1> {
        self.body.stored_body().map(|body| StoredEventV1 {
            owner: self.owner.clone(),
            meta: self.meta.clone(),
            body,
        })
    }

    /// The payload for a consumer. Without `show_amounts` (privacy mode, or a
    /// consumer that shows none) every requested section reads `null` (§6.5).
    pub fn for_consumer(&self, show_amounts: bool) -> ConsumerEventV1 {
        ConsumerEventV1 {
            meta: self.meta.clone(),
            body: if show_amounts {
                self.body.clone()
            } else {
                self.body.without_t1()
            },
        }
    }
}

/// `sha256(owner \0 accountDigest \0 kind \0 key)` as 64 lowercase hex (§6.4).
/// `kind` is `AccountKind::id_spelling`; an owner-level event passes an empty
/// digest. The one construction every producer uses: box, hub and (by the
/// test vector below) the router.
pub fn event_id(owner: &str, account_digest: &str, kind: AccountKind, key: &str) -> String {
    use sha2::Digest;
    let input = [owner, account_digest, kind.id_spelling(), key].join("\0");
    sha2::Sha256::digest(input.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The closed account catalog (§6.3), declared once. Each entry expands into
/// `AccountBody` (the wire body), `StoredBody` (T0 only), `AccountKind` and
/// the maps between them. A kind this build does not know deserializes as
/// `Unknown`, which consumers ignore and the hub never forwards (§6.6).
macro_rules! account_catalog {
    ($(
        $(#[doc = $doc:literal])*
        $variant:ident = $tag:literal { t0: $t0:ty $(, t1: $t1:ty)? }
    ),* $(,)?) => {
        /// The wire body: `kind`, `t0` and the optional `t1`.
        #[derive(Clone, PartialEq, Serialize, Deserialize)]
        #[cfg_attr(feature = "ts", derive(ts_rs::TS))]
        #[serde(tag = "kind")]
        pub enum AccountBody {
            $(
                $(#[doc = $doc])*
                #[serde(rename = $tag)]
                $variant {
                    t0: $t0,
                    $(
                        #[serde(default, skip_serializing_if = "T1::is_absent")]
                        #[cfg_attr(feature = "ts", ts(optional = nullable))]
                        t1: T1<$t1>,
                    )?
                },
            )*
            #[serde(other)]
            #[cfg_attr(feature = "ts", ts(skip))]
            Unknown,
        }

        /// A stored row's body: every kind's T0 and nothing else.
        #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
        #[cfg_attr(feature = "ts", derive(ts_rs::TS))]
        #[serde(tag = "kind")]
        pub enum StoredBody {
            $(
                #[serde(rename = $tag)]
                $variant { t0: $t0 },
            )*
            #[serde(other)]
            #[cfg_attr(feature = "ts", ts(skip))]
            Unknown,
        }

        /// The catalog as a fieldless enum, for subscriptions (§4.4 `selects`),
        /// interest and allowlists.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[cfg_attr(feature = "ts", derive(ts_rs::TS))]
        pub enum AccountKind {
            $(
                #[serde(rename = $tag)]
                $variant,
            )*
        }

        impl AccountKind {
            pub const ALL: &'static [AccountKind] = &[$(Self::$variant),*];

            pub fn wire(self) -> &'static str {
                match self {
                    $(Self::$variant => $tag,)*
                }
            }
        }

        impl AccountBody {
            /// `None` for a kind this build does not know.
            pub fn kind(&self) -> Option<AccountKind> {
                match self {
                    $(Self::$variant { .. } => Some(AccountKind::$variant),)*
                    Self::Unknown => None,
                }
            }

            fn t0_only(&self) -> StoredBody {
                match self {
                    $(Self::$variant { t0, .. } => StoredBody::$variant { t0: t0.clone() },)*
                    Self::Unknown => StoredBody::Unknown,
                }
            }
        }

        impl StoredBody {
            pub fn kind(&self) -> Option<AccountKind> {
                match self {
                    $(Self::$variant { .. } => Some(AccountKind::$variant),)*
                    Self::Unknown => None,
                }
            }
        }
    };
}

account_catalog! {
    Fill = "fill" { t0: FillT0, t1: FillT1 },
    OrderAccepted = "order.accepted" { t0: OrderT0, t1: OrderT1 },
    OrderRejected = "order.rejected" { t0: OrderRejectedT0, t1: OrderT1 },
    OrderCancelled = "order.cancelled" { t0: OrderCancelledT0 },
    PositionChanged = "position.changed" { t0: PositionChangedT0, t1: PositionChangedT1 },
    Positions = "positions" { t0: PositionsT0, t1: PositionsT1 },
    Account = "account" { t0: AccountStateT0, t1: AccountStateT1 },
    Algos = "algos" { t0: AlgosT0, t1: AlgosT1 },
    AlgoStarted = "algo.started" { t0: AlgoStartedT0, t1: AlgoStartedT1 },
    AlgoStopped = "algo.stopped" { t0: AlgoStoppedT0, t1: AlgoStoppedT1 },
    RiskAutoStopFailed = "risk.autoStop.failed" { t0: RiskAutoStopFailedT0, t1: RiskAutoStopFailedT1 },
    RiskAutoStopPaused = "risk.autoStop.paused" { t0: RiskAutoStopPausedT0 },
    RiskAutoStopResumed = "risk.autoStop.resumed" { t0: RiskAutoStopResumedT0 },
    RiskGateRefused = "risk.gate.refused" { t0: RiskGateRefusedT0, t1: RiskGateRefusedT1 },
    AccountKeyRefused = "account.keyRefused" { t0: KeyRefusedT0 },
    ShutdownWarning = "delegated.shutdownWarning" { t0: ShutdownT0 },
    Shutdown = "delegated.shutdown" { t0: ShutdownT0 },
    TriggerExecuted = "trigger.executed" { t0: TriggerT0 },
    TriggerRefused = "trigger.refused" { t0: TriggerRefusedT0 },
    AlertFired = "alert.fired" { t0: AlertFiredT0 },
    StopRefused = "stop.refused" { t0: StopRefusedT0 },
}

impl AccountKind {
    pub fn class(self) -> EventClass {
        match self {
            Self::Positions | Self::Account | Self::Algos => EventClass::State,
            _ => EventClass::Transition,
        }
    }

    /// The catalog's `risk.` kinds: a risk event is about the account's
    /// state, not one device's action, so it never carries `clientPresent`.
    pub fn is_risk(self) -> bool {
        self.wire().starts_with("risk.")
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
}

impl AccountBody {
    /// §6.3's Stored column. `alert.fired` rests in `price_alert_events`, not here.
    pub fn is_stored(&self) -> bool {
        match self {
            Self::Fill { .. }
            | Self::OrderRejected { .. }
            | Self::RiskAutoStopFailed { .. }
            | Self::RiskAutoStopPaused { .. }
            | Self::RiskAutoStopResumed { .. }
            | Self::AccountKeyRefused { .. }
            | Self::TriggerExecuted { .. }
            | Self::TriggerRefused { .. }
            | Self::StopRefused { .. } => true,
            Self::PositionChanged { t0, .. } => t0.verb == PositionVerb::Liquidated,
            Self::AlgoStopped { t0, .. } => {
                !matches!(t0.cause, AlgoStopCause::User | AlgoStopCause::ModeReleased)
            }
            Self::ShutdownWarning { t0 } | Self::Shutdown { t0 } => t0
                .cause
                .is_some_and(|cause| cause != ShutdownCause::ServerRestart),
            Self::OrderAccepted { .. }
            | Self::OrderCancelled { .. }
            | Self::Positions { .. }
            | Self::Account { .. }
            | Self::Algos { .. }
            | Self::AlgoStarted { .. }
            | Self::RiskGateRefused { .. }
            | Self::AlertFired { .. }
            | Self::Unknown => false,
        }
    }

    fn stored_body(&self) -> Option<StoredBody> {
        self.is_stored().then(|| self.t0_only())
    }

    /// Drops every amount, for a consumer that may not show them (§6.5, §18).
    /// A section that was asked for stays marked `null`, never zeros.
    pub fn without_t1(&self) -> Self {
        fn strip<T>(t1: &mut T1<T>) {
            if !t1.is_absent() {
                *t1 = T1::NotCaptured;
            }
        }
        let mut body = self.clone();
        match &mut body {
            Self::Fill { t1, .. } => strip(t1),
            Self::OrderAccepted { t1, .. } | Self::OrderRejected { t1, .. } => strip(t1),
            Self::PositionChanged { t1, .. } => strip(t1),
            Self::Positions { t1, .. } => strip(t1),
            Self::Account { t1, .. } => strip(t1),
            Self::Algos { t1, .. } => strip(t1),
            Self::AlgoStarted { t1, .. } => strip(t1),
            Self::AlgoStopped { t1, .. } => strip(t1),
            Self::RiskAutoStopFailed { t1, .. } => strip(t1),
            Self::RiskGateRefused { t1, .. } => strip(t1),
            Self::OrderCancelled { .. }
            | Self::RiskAutoStopPaused { .. }
            | Self::RiskAutoStopResumed { .. }
            | Self::AccountKeyRefused { .. }
            | Self::ShutdownWarning { .. }
            | Self::Shutdown { .. }
            | Self::TriggerExecuted { .. }
            | Self::TriggerRefused { .. }
            | Self::AlertFired { .. }
            | Self::StopRefused { .. }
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
}

/// What rides a fill's push and its live delivery, and is never stored: the
/// type `StoredBody` has no field for it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct FillPush {
    /// TEAL-160: 32-hex per-fill tokens, at most `MAX_FILL_TOKENS`.
    pub fill_tokens: Vec<String>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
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

#[derive(Clone, PartialEq, Serialize, Deserialize)]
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

#[derive(Clone, PartialEq, Serialize, Deserialize)]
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
    /// The unit T1's `size` is in, as the app's positions list shows it (the
    /// SDK's `getSizeCurrency`): `BTC` for 0.25 BTC. Null: a bare count of the
    /// venue's contracts, not a named asset.
    pub size_currency: Option<String>,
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

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct PositionRowT1 {
    /// Absolute, in the row's `sizeCurrency` (T0), or contracts when that is null.
    pub size: Option<f64>,
    pub entry_price: Option<f64>,
    pub mark_price: Option<f64>,
    pub upnl: Option<f64>,
    pub liquidation_price: Option<f64>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct Totals {
    /// Over every row, not only those shown; null when they cannot be summed.
    pub upnl: Option<f64>,
    pub currency: Option<String>,
}

/// Index-aligned with `PositionsT0::rows`.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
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

#[derive(Clone, PartialEq, Serialize, Deserialize)]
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

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct AlgoJobT1 {
    pub filled: Option<f64>,
    pub target: Option<f64>,
    pub average_price: Option<f64>,
}

/// Index-aligned with `AlgosT0::accounts[*].jobs`.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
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

#[derive(Clone, PartialEq, Serialize, Deserialize)]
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

#[derive(Clone, PartialEq, Serialize, Deserialize)]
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
    /// Closed (`AUTO_STOP_FAILED_REASONS`, `validate` refuses any other).
    pub reason: ReasonCode,
    /// The server found the side so when it started on it: another may have told this already (TEAL-1080).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(optional, type = "true"))]
    pub still_open: bool,
    /// Names the position a past-max-loss reason is about, opaquely: another size or entry price is
    /// another mark, so a `stillOpen` on a new position is never taken for a repeat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub position: Option<String>,
}

/// `risk.autoStop.failed`: the engine proved the stop was never sent.
pub const AUTO_STOP_NOT_SENT: &str = "notSent";
/// `risk.autoStop.failed`: the venue refused the stop and kept no order.
pub const AUTO_STOP_VENUE_REJECTED: &str = "venueRejected";
/// `risk.autoStop.failed`: no answer, an unreadable one, or one that may have rested.
pub const AUTO_STOP_UNCONFIRMED: &str = "unconfirmed";
/// `risk.autoStop.failed`: no stop keeps the trade within its max loss (TEAL-1080).
pub const AUTO_STOP_NO_FIT: &str = "noFit";
/// `risk.autoStop.failed`: the stop the max loss asks for would sit past liquidation (TEAL-1080).
pub const AUTO_STOP_PAST_LIQUIDATION: &str = "pastLiquidation";
/// `risk.autoStop.failed`: the venue took the move, and the stop still rests past the max loss (TEAL-1080).
pub const AUTO_STOP_NOT_MOVED: &str = "notMoved";
/// The reasons news-gateway did not know before TEAL-1080: a box tells one it refuses as `unconfirmed`.
pub const AUTO_STOP_PAST_MAX_LOSS_REASONS: [&str; 3] = [
    AUTO_STOP_NO_FIT,
    AUTO_STOP_PAST_LIQUIDATION,
    AUTO_STOP_NOT_MOVED,
];
/// The closed set of `risk.autoStop.failed` reasons (TEAL-984); consumers' copy keys on these.
pub const AUTO_STOP_FAILED_REASONS: [&str; 6] = [
    AUTO_STOP_NOT_SENT,
    AUTO_STOP_VENUE_REJECTED,
    AUTO_STOP_UNCONFIRMED,
    AUTO_STOP_NO_FIT,
    AUTO_STOP_PAST_LIQUIDATION,
    AUTO_STOP_NOT_MOVED,
];

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct RiskAutoStopFailedT1 {
    pub stop_price: Option<f64>,
}

/// `risk.autoStop.paused`: Auto SL has stopped updating this side's stop for a while, and why.
/// `risk.autoStop.resumed` for the same side follows once it updates it again (TEAL-935).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct RiskAutoStopPausedT0 {
    pub symbol: String,
    pub side: PositionSide,
    /// Closed (`AUTO_STOP_PAUSE_REASONS`, `validate` refuses any other).
    pub reason: ReasonCode,
}

/// `risk.autoStop.paused`: the venue's open-order list can't be confirmed current, so a stop
/// placed or moved now might duplicate or miss one already there.
pub const AUTO_STOP_ORDERS_UNCONFIRMED: &str = "ordersUnconfirmed";
/// The closed set of `risk.autoStop.paused` reasons; consumers' copy keys on these.
pub const AUTO_STOP_PAUSE_REASONS: [&str; 1] = [AUTO_STOP_ORDERS_UNCONFIRMED];

/// `risk.autoStop.resumed`: the side a `risk.autoStop.paused` named is maintained again, or, with a
/// reason, what it names is over.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct RiskAutoStopResumedT0 {
    pub symbol: String,
    pub side: PositionSide,
    /// Absent: the pause. Otherwise closed (`AUTO_STOP_RESUMED_REASONS`, `validate` refuses any other).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub reason: Option<ReasonCode>,
}

/// `risk.autoStop.resumed`: the stop a `noFit`, `pastLiquidation` or `notMoved` spoke of is within the
/// max loss again (TEAL-1080).
pub const AUTO_STOP_WITHIN_MAX_LOSS: &str = "withinMaxLoss";
/// The closed set of `risk.autoStop.resumed` reasons; consumers' copy keys on these.
pub const AUTO_STOP_RESUMED_REASONS: [&str; 1] = [AUTO_STOP_WITHIN_MAX_LOSS];

/// What a refused trigger order was there to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub enum StopKind {
    StopLoss,
    TakeProfit,
}

/// `stop.refused`: the venue accepted a stop or take profit, then refused it as it triggered
/// (TEAL-1318). Once per order, and never for a stop that opens a position. The position may still
/// be open: a box that cannot tell sends it all the same.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct StopRefusedT0 {
    pub symbol: String,
    /// The position it was to close.
    pub side: PositionSide,
    pub stop: StopKind,
    /// Closed (`STOP_REFUSED_REASONS`, `validate` refuses any other); never the venue's own words.
    pub reason: ReasonCode,
    /// `belowMinimum` only: the venue's published minimum order value in USD, the same for everyone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub minimum_value: Option<f64>,
    /// It was Auto SL's own stop, and Auto SL has not put another in its place.
    pub auto_stop: bool,
}

/// `stop.refused`: worth less than the venue's minimum when it triggered.
pub const STOP_BELOW_MINIMUM: &str = "belowMinimum";
/// `stop.refused`: the account had too little free margin.
pub const STOP_INSUFFICIENT_MARGIN: &str = "insufficientMargin";
/// `stop.refused`: any other reason, or none given.
pub const STOP_REFUSED_OTHER: &str = "other";
/// The closed set of `stop.refused` reasons; consumers' copy keys on these. A new one must reach the
/// gateway before any box sends it, or the alert is refused there and nobody is told.
pub const STOP_REFUSED_REASONS: [&str; 3] = [
    STOP_BELOW_MINIMUM,
    STOP_INSUFFICIENT_MARGIN,
    STOP_REFUSED_OTHER,
];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct RiskGateRefusedT0 {
    pub side: OrderSide,
    pub reason: ReasonCode,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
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
    /// `delegated.shutdownWarning` only: when retention will stop the resident (ms).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub deadline: Option<u64>,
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
    /// With `noMarket`, `ambiguousSymbol` or `contractMultiplier`: the account's markets the refusal names,
    /// spelled as `market.symbol` is and at most `MAX_SYMBOL_CHOICES`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub choices: Option<Vec<String>>,
}

/// How many markets a symbol refusal names (`TriggerActionT0::choices`).
pub const MAX_SYMBOL_CHOICES: usize = 5;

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
    /// How many refusals for this reason the event stands for; absent means 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub count: Option<u32>,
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

/// Client frames, after `rpc.auth`. `Debug` never prints the push token.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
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
        /// The accounts the widget shows: the Phase 0 account join's digest and
        /// the venue, so the summary can name an account no box has reported yet.
        accounts: Vec<AccountRef>,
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

/// `Debug` never prints the credential: it is the widget's bearer token.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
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

impl std::fmt::Debug for WidgetClientFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Register {
                widget_id,
                push_token,
                accounts,
                privacy,
                new_credential,
            } => f
                .debug_struct("Register")
                .field("widget_id", widget_id)
                .field("push_token", &push_token.as_ref().map(|_| Redacted))
                .field("accounts", &accounts.len())
                .field("privacy", privacy)
                .field("new_credential", new_credential)
                .finish(),
            Self::Unregister { widget_id } => f
                .debug_struct("Unregister")
                .field("widget_id", widget_id)
                .finish(),
            Self::Privacy { report } => f.debug_struct("Privacy").field("report", report).finish(),
        }
    }
}

impl std::fmt::Debug for WidgetServerFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Registered {
                widget_id,
                credential,
            } => f
                .debug_struct("Registered")
                .field("widget_id", widget_id)
                .field("credential", &credential.as_ref().map(|_| Redacted))
                .finish(),
            Self::Unregistered { widget_id } => f
                .debug_struct("Unregistered")
                .field("widget_id", widget_id)
                .finish(),
            Self::Error {
                code,
                message,
                widget_id,
            } => f
                .debug_struct("Error")
                .field("code", code)
                .field("message", message)
                .field("widget_id", widget_id)
                .finish(),
        }
    }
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

impl WidgetClientFrame {
    /// The shape rules `WIDGET_DEVICE.md` states, checked once here.
    pub fn validate(&self) -> Result<(), Invalid> {
        match self {
            Self::Register {
                widget_id,
                push_token,
                accounts,
                privacy,
                ..
            } => {
                check(hex(widget_id, 32), Invalid::Id)?;
                check(
                    push_token.as_deref().is_none_or(|token| {
                        (16..=512).contains(&token.len()) && hex(token, token.len())
                    }),
                    Invalid::Hex,
                )?;
                check(accounts.len() <= MAX_ACCOUNTS, Invalid::Bounds)?;
                for account in accounts {
                    check(valid_digest(&account.digest), Invalid::Account)?;
                    check(valid_venue(&account.venue), Invalid::Venue)?;
                }
                privacy.validate()
            }
            Self::Unregister { widget_id } => check(hex(widget_id, 32), Invalid::Id),
            Self::Privacy { report } => report.validate(),
        }
    }
}

impl PrivacyReport {
    fn validate(&self) -> Result<(), Invalid> {
        check(hex(&self.profile_hash, 64), Invalid::Hex)
    }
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

/// Today's gateway rule for a venue id (`lighter-robinhood` included).
pub fn valid_venue(venue: &str) -> bool {
    (1..=32).contains(&venue.len())
        && venue
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
}

pub fn valid_owner(owner: &str) -> bool {
    !owner.is_empty()
        && owner.encode_utf16().count() <= MAX_OWNER_UTF16_UNITS
        && !owner.chars().any(char::is_control)
}

/// A camelCase code (`noClient48h`): at most three digits and a letter outside
/// a-f, so a hex id can never pass as one.
pub fn valid_reason(reason: &str) -> bool {
    let bytes = reason.as_bytes();
    bytes.first().is_some_and(u8::is_ascii_lowercase)
        && bytes.len() <= 48
        && bytes.iter().all(u8::is_ascii_alphanumeric)
        && bytes.iter().filter(|b| b.is_ascii_digit()).count() <= 3
        && bytes
            .iter()
            .any(|b| b.is_ascii_alphabetic() && !b.is_ascii_hexdigit())
}

pub fn valid_digest(digest: &str) -> bool {
    hex(digest, ACCOUNT_DIGEST_HEX_LEN)
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_:".contains(&b))
}

/// An epoch id (§6.4): `box:boot:counter`, exactly three parts: the box label
/// (`valid_box`), its boot id (`valid_boot`) and a counter from 1.
pub fn valid_epoch(epoch: &str) -> bool {
    let mut parts = epoch.split(':');
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(box_id), Some(boot), Some(counter), None) => {
            valid_box(box_id)
                && valid_boot(boot)
                && !counter.is_empty()
                && counter.len() <= 20
                && counter.bytes().all(|b| b.is_ascii_digit())
                && !counter.starts_with('0')
        }
        _ => false,
    }
}

/// A box label, as `X-Tealstreet-Box` carries it.
pub fn valid_box(box_id: &str) -> bool {
    (1..=64).contains(&box_id.len())
        && box_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// A process boot id (the box's is a UUID).
pub fn valid_boot(boot: &str) -> bool {
    (1..=40).contains(&boot.len())
        && boot
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
}

fn check(ok: bool, why: Invalid) -> Result<(), Invalid> {
    if ok { Ok(()) } else { Err(why) }
}

impl AccountEventV1 {
    pub fn validate(&self) -> Result<(), Invalid> {
        check(valid_owner(&self.owner), Invalid::Owner)?;
        let kind = self.body.kind().ok_or(Invalid::UnknownKind)?;
        self.meta.validate(kind)?;
        if let Some(push) = &self.push {
            check(kind == AccountKind::Fill, Invalid::Bounds)?;
            check(push.fill_tokens.len() <= MAX_FILL_TOKENS, Invalid::Bounds)?;
            check(push.fill_tokens.iter().all(|t| hex(t, 32)), Invalid::Hex)?;
        }
        self.body.validate()
    }
}

impl EventMeta {
    fn validate(&self, kind: AccountKind) -> Result<(), Invalid> {
        check(hex(&self.id, 64), Invalid::Id)?;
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
                // Any producer's id, as before the link; the link holds box-made
                // frames to the structured form (`BoxFrame::validate`).
                stream
                    .epoch
                    .as_deref()
                    .is_none_or(|epoch| valid_id(epoch) || valid_epoch(epoch)),
                Invalid::Stream,
            )?;
            let transition = self.class == EventClass::Transition;
            check(
                (transition || stream.seq.is_none()) && (!transition || stream.as_of_seq.is_none()),
                Invalid::Stream,
            )?;
            check(stream.seq != Some(0), Invalid::Stream)?;
            // An owner-level frame spans accounts: only its box's `ownerEpoch` (§6.4).
            check(
                !kind.owner_level() || (stream.epoch.is_none() && stream.as_of_seq.is_none()),
                Invalid::Stream,
            )?;
        }
        check(
            !(kind.is_risk() || self.replayed && kind == AccountKind::Fill)
                || self.client_present.is_none(),
            Invalid::Stream,
        )?;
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
        Ok(())
    }
}

impl AccountBody {
    fn validate(&self) -> Result<(), Invalid> {
        let symbol = |s: &str| check(valid_symbol(s), Invalid::Symbol);
        let reason = |r: &str| check(valid_reason(r), Invalid::Reason);
        match self {
            Self::Fill { t0, .. } => {
                symbol(&t0.symbol)?;
                check(hex(&t0.fill_key, 64), Invalid::Hex)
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
                        row.upnl_currency.as_deref().is_none_or(valid_currency)
                            && row.size_currency.as_deref().is_none_or(valid_currency),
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
                check(
                    AUTO_STOP_FAILED_REASONS.contains(&t0.reason.as_str()),
                    Invalid::Reason,
                )?;
                check(
                    t0.position.as_deref().is_none_or(|mark| {
                        mark.len() == 16 && mark.bytes().all(|byte| byte.is_ascii_hexdigit())
                    }),
                    Invalid::Bounds,
                )
            }
            Self::RiskAutoStopPaused { t0 } => {
                symbol(&t0.symbol)?;
                check(
                    AUTO_STOP_PAUSE_REASONS.contains(&t0.reason.as_str()),
                    Invalid::Reason,
                )
            }
            Self::RiskAutoStopResumed { t0 } => {
                symbol(&t0.symbol)?;
                check(
                    t0.reason
                        .as_deref()
                        .is_none_or(|reason| AUTO_STOP_RESUMED_REASONS.contains(&reason)),
                    Invalid::Reason,
                )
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
                check(t0.count != Some(0), Invalid::Bounds)?;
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
            Self::StopRefused { t0 } => {
                symbol(&t0.symbol)?;
                check(
                    STOP_REFUSED_REASONS.contains(&t0.reason.as_str()),
                    Invalid::Reason,
                )?;
                check(
                    t0.minimum_value.is_none_or(|value| {
                        t0.reason == STOP_BELOW_MINIMUM && value.is_finite() && value > 0.0
                    }),
                    Invalid::Bounds,
                )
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
        if let Some(choices) = &action.choices {
            check(choices.len() <= MAX_SYMBOL_CHOICES, Invalid::Bounds)?;
            check(
                choices.iter().all(|choice| valid_symbol(choice)),
                Invalid::Symbol,
            )?;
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
        if !total.is_finite() {
            return UNKNOWN;
        }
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

// ---------------------------------------------------------------------------
// Account plane: the event link (§7) and interest (§8). Box and hub only; no
// device ever sees these frames, so they have no TypeScript.
// ---------------------------------------------------------------------------

/// The link's protocol, sent in `hello`.
pub const LINK_PROTOCOL: u8 = 1;
/// The hub's link endpoint, on the host the box already posts to.
pub const LINK_PATH: &str = "/internal/events";
/// Both ends ping this often, and close a link silent for `LINK_SILENT_MS`.
pub const LINK_PING_MS: u64 = 15_000;
pub const LINK_SILENT_MS: u64 = 45_000;
/// An interest lease lasts at most this long unless renewed (every 60 s).
pub const MAX_INTEREST_LEASE_MS: u64 = 120_000;
/// The fastest and slowest cadence a state stream may be asked for.
pub const MIN_STATE_CADENCE_MS: u64 = 1_000;
pub const MAX_STATE_CADENCE_MS: u64 = 3_600_000;
/// Ids one `ack` may name.
pub const MAX_ACK_IDS: usize = 512;

/// Box to hub (§7's table). A frame type this build does not know fails to
/// parse and is dropped by the hub.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum BoxFrame {
    /// A new link. The hub marks this box's unended epochs ended and re-sends
    /// all interest.
    Hello {
        #[serde(rename = "box")]
        box_id: String,
        /// `state::boot_id`, one per process.
        boot: String,
        protocol: u8,
    },
    /// Transitions, in order per account (Phase 3).
    Events { events: Vec<AccountEventV1> },
    /// One state frame, sent at cadence while interest is live; never acked.
    State { envelope: Box<AccountEventV1> },
    /// Transitions the outbox evicted, named rather than silently lost.
    Gap(LinkGap),
    /// A resident's start, a change of its running jobs, or its end (§7).
    Epoch(LinkEpoch),
    /// Which accounts' stops this box places now (TEAL-1248), repeated every
    /// `WRITERS_REPEAT_MS` and never acked. The hub tells the owner's pages, so
    /// one that cannot see the server leaves those stops to it. An account the
    /// box stops repeating lapses; one named with nothing covered ends at once.
    /// The hub answers each writer that `asks` in `pages`.
    Writers { writers: Vec<StopWriter> },
}

/// How often a box repeats every account in `writers`. The hub keeps one for 8 s.
pub const WRITERS_REPEAT_MS: u64 = 2_000;
/// Accounts one `writers` frame may name.
pub const MAX_WRITERS: usize = 250;

/// The kinds of stop a server places for an account.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StopCover {
    AutoStop,
    /// The stop for the filled part of an entry that is still open.
    FilledPart,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StopWriter {
    pub owner: String,
    /// The opaque key the account's own pages use for it (`valid_lease_key`).
    pub lease: String,
    pub covers: Vec<StopCover>,
    /// The server cannot place its stops now and keeps trying: tell it which
    /// ones a page places, so it stops once one does.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub asks: bool,
}

/// What the page holding an account's lease says it places. `covers` is empty
/// when no page holds it or the holder does not say.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StopPage {
    pub owner: String,
    pub lease: String,
    pub covers: Vec<StopCover>,
    /// How long the page holds the lease unless it renews it.
    pub expires_in_ms: u64,
}

/// The longest hold a `pages` entry may name.
pub const MAX_PAGE_HOLD_MS: u64 = 60_000;

/// Printable ASCII, 1 to 128 bytes.
pub fn valid_lease_key(key: &str) -> bool {
    (1..=128).contains(&key.len()) && key.bytes().all(|b| b.is_ascii_graphic())
}

/// Jobs one `epoch` frame lists; `jobCount` stays the true count.
pub const MAX_EPOCH_JOBS: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EpochStatus {
    Running,
    Ended,
}

/// How a resident ended (§7's table): `stop` and `serverStop` are clean ends
/// from the algo host or a stop site, `fence` and `signerFailure` list the jobs
/// they found before acting, `returned` is an AGT-383 in-place return whose jobs
/// run on under COSIGNED.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EpochEnd {
    Stop,
    ServerStop,
    Fence,
    SignerFailure,
    Returned,
}

/// One running job an `epoch` frame lists: each TWAP once, and each chase that
/// is not a TWAP's slice. `symbol` and `side` are absent when the box cannot
/// read them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EpochJob {
    pub job_id: String,
    pub venue: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side: Option<OrderSide>,
    #[serde(rename = "type")]
    pub algo: AlgoType,
}

/// `epoch {id, owner, account, epoch, ownerEpoch, revision, started, status,
/// endedAt, end, clean, jobs, jobCount}` (§7). `id` hashes owner, account,
/// epoch and the per-epoch `revision`, which every frame of the epoch raises;
/// `ack` names it. `endedAt`, `end` and `clean` are present exactly when ended.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkEpoch {
    pub id: String,
    pub owner: String,
    pub account: AccountRef,
    pub epoch: String,
    pub owner_epoch: Option<u64>,
    pub revision: u64,
    /// When the resident started, on the box's clock (ms).
    pub started: u64,
    pub status: EpochStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<EpochEnd>,
    /// False only when the end's `jobs` names a running job (§7's table).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clean: Option<bool>,
    pub jobs: Vec<EpochJob>,
    pub job_count: u32,
}

impl LinkEpoch {
    /// `sha256(owner \0 digest \0 "epoch" \0 epoch \0 revision)`.
    pub fn frame_id(owner: &str, digest: &str, epoch: &str, revision: u64) -> String {
        use sha2::Digest;
        let key = format!("epoch\0{epoch}\0{revision}");
        let input = [owner, digest, key.as_str()].join("\0");
        sha2::Sha256::digest(input.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    /// A running list, capped at `MAX_EPOCH_JOBS` with the true count kept.
    pub fn running(
        owner: &str,
        account: AccountRef,
        epoch: &str,
        owner_epoch: Option<u64>,
        revision: u64,
        started: u64,
        mut jobs: Vec<EpochJob>,
    ) -> Self {
        let job_count = u32::try_from(jobs.len()).unwrap_or(u32::MAX);
        jobs.truncate(MAX_EPOCH_JOBS);
        Self {
            id: Self::frame_id(owner, &account.digest, epoch, revision),
            owner: owner.to_owned(),
            account,
            epoch: epoch.to_owned(),
            owner_epoch,
            revision,
            started,
            status: EpochStatus::Running,
            ended_at: None,
            end: None,
            clean: None,
            jobs,
            job_count,
        }
    }

    /// This epoch's end at `revision`, listing `jobs` (read before the stop
    /// acted, for a fence or a signer failure).
    pub fn ended(self, revision: u64, ended_at: u64, end: EpochEnd, jobs: Vec<EpochJob>) -> Self {
        let mut frame = Self::running(
            &self.owner,
            self.account,
            &self.epoch,
            self.owner_epoch,
            revision,
            self.started,
            jobs,
        );
        frame.status = EpochStatus::Ended;
        frame.ended_at = Some(ended_at);
        frame.end = Some(end);
        // §7's table: only an end that found running jobs before it acted is unclean.
        frame.clean = Some(
            !(matches!(end, EpochEnd::Fence | EpochEnd::SignerFailure) && frame.job_count > 0),
        );
        frame
    }
}

/// `gap {id, owner, account, epoch, fromSeq, toSeq, reason}` (§7, §10.3): a span
/// of `seq` an epoch lost. One per epoch, from the lowest to the highest
/// evicted, widened in place and resent until acked; each widening is a new `id`.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkGap {
    pub id: String,
    pub owner: String,
    pub account: AccountRef,
    pub epoch: String,
    pub from_seq: u64,
    pub to_seq: u64,
    pub reason: ReasonCode,
}

impl LinkGap {
    /// `id` hashes owner, account, epoch, `fromSeq` and the revision (§7).
    pub fn new(
        owner: &str,
        account: AccountRef,
        epoch: &str,
        from_seq: u64,
        to_seq: u64,
        reason: &str,
        revision: u64,
    ) -> Self {
        use sha2::Digest;
        let key = format!("gap\0{epoch}\0{from_seq}\0{revision}");
        let input = [owner, account.digest.as_str(), key.as_str()].join("\0");
        Self {
            id: sha2::Sha256::digest(input.as_bytes())
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect(),
            owner: owner.to_owned(),
            account,
            epoch: epoch.to_owned(),
            from_seq,
            to_seq,
            reason: reason.to_owned(),
        }
    }
}

/// Hub to box (§7's table). `Unknown` is any frame type this build does not
/// know, which the box ignores.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum HubFrame {
    /// Sent after admission and the durable step, or a dedupe hit: the box
    /// retires every id named.
    Ack {
        ids: Vec<String>,
        #[serde(default)]
        refused: Vec<LinkRefusal>,
    },
    Interest(Interest),
    /// Backpressure: send no state stream faster than this. 0 lifts it.
    Slow {
        #[serde(rename = "stateFloorMs")]
        state_floor_ms: u64,
    },
    /// The answer to every writer of a `writers` frame that `asks` (TEAL-1248).
    Pages {
        pages: Vec<StopPage>,
    },
    /// Re-read the venue's fills for a window an abnormally ended epoch could
    /// not report (§10.4).
    Replay(LinkReplay),
    #[serde(other)]
    Unknown,
}

/// The widest window one `replay` asks for: the venues' fill history goes back
/// about this far, and the hub clamps `fromMs` to it.
pub const MAX_REPLAY_WINDOW_MS: u64 = 7 * 24 * 3_600_000;

/// `replay {owner, account, fromMs, toMs}` (§7, §10.4): the box reads that
/// account's fills between the two venue times and sends each as a replayed `fill`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkReplay {
    pub owner: String,
    /// The account digest; a replay always names one account.
    pub account: String,
    pub from_ms: u64,
    pub to_ms: u64,
}

/// A replayed fill's `event_id` key (§6.4): its order key and execution id
/// under a prefix no live key starts with, since a live key starts with a symbol.
pub fn replayed_fill_key(symbol: &str, order_id: &str, execution_id: &str) -> String {
    format!("replay\0{symbol}\0{order_id}\0{execution_id}")
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkRefusal {
    pub id: String,
    pub reason: ReasonCode,
}

/// `interest {owner, account or *, stream or kinds, cadenceMs, t1, leaseMs}`
/// (§7, §8). It replaces the box's lease for the same owner, account and
/// target; a lease of 0 withdraws it. Leases last at most 2 minutes and the hub
/// renews them every 60 s (§8).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "InterestWire", into = "InterestWire")]
pub struct Interest {
    pub owner: String,
    /// An account digest, or `None` (`*` on the wire) for every account.
    pub account: Option<String>,
    /// `stream` (one state kind) or `kinds` (transitions, Phase 3).
    pub target: InterestTarget,
    pub cadence_ms: u64,
    /// Send the amounts (§6.5). Without it the box sends none.
    pub t1: bool,
    pub lease_ms: u64,
}

/// What an interest asks for: exactly one of `stream` or `kinds` on the wire.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum InterestTarget {
    /// A state kind: `positions`, `account` or `algos` (§8).
    Stream(AccountKind),
    /// Transition kinds whose T1 the hub wants (§6.5, Phase 3).
    Kinds(Vec<AccountKind>),
}

/// `Interest` as JSON: both selectors optional here, so naming both or
/// neither is refused at parse rather than one silently winning.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InterestWire {
    owner: String,
    #[serde(with = "any_account")]
    account: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    stream: Option<AccountKind>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    kinds: Option<Vec<AccountKind>>,
    cadence_ms: u64,
    t1: bool,
    lease_ms: u64,
}

/// A selector key may be absent, never null: null does not parse.
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

impl TryFrom<InterestWire> for Interest {
    type Error = &'static str;
    fn try_from(wire: InterestWire) -> Result<Self, Self::Error> {
        let target = match (wire.stream, wire.kinds) {
            (Some(stream), None) => InterestTarget::Stream(stream),
            (None, Some(kinds)) => InterestTarget::Kinds(kinds),
            (Some(_), Some(_)) => return Err("interest names both stream and kinds"),
            (None, None) => return Err("interest names neither stream nor kinds"),
        };
        Ok(Self {
            owner: wire.owner,
            account: wire.account,
            target,
            cadence_ms: wire.cadence_ms,
            t1: wire.t1,
            lease_ms: wire.lease_ms,
        })
    }
}

impl From<Interest> for InterestWire {
    fn from(interest: Interest) -> Self {
        let (stream, kinds) = match interest.target {
            InterestTarget::Stream(stream) => (Some(stream), None),
            InterestTarget::Kinds(kinds) => (None, Some(kinds)),
        };
        Self {
            owner: interest.owner,
            account: interest.account,
            stream,
            kinds,
            cadence_ms: interest.cadence_ms,
            t1: interest.t1,
            lease_ms: interest.lease_ms,
        }
    }
}

mod any_account {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(account: &Option<String>, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(account.as_deref().unwrap_or("*"))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
        let account = String::deserialize(d)?;
        Ok((account != "*").then_some(account))
    }
}

impl std::fmt::Debug for BoxFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Hello {
                box_id,
                boot,
                protocol,
            } => f
                .debug_struct("Hello")
                .field("box", box_id)
                .field("boot", boot)
                .field("protocol", protocol)
                .finish(),
            Self::Events { events } => f
                .debug_struct("Events")
                .field("count", &events.len())
                .finish(),
            Self::State { envelope } => {
                f.debug_struct("State").field("envelope", envelope).finish()
            }
            Self::Gap(gap) => f.debug_tuple("Gap").field(gap).finish(),
            Self::Epoch(epoch) => f.debug_tuple("Epoch").field(epoch).finish(),
            Self::Writers { writers } => f
                .debug_struct("Writers")
                .field("count", &writers.len())
                .finish(),
        }
    }
}

impl std::fmt::Debug for LinkGap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinkGap")
            .field("id", &self.id)
            .field("from_seq", &self.from_seq)
            .field("to_seq", &self.to_seq)
            .field("reason", &self.reason)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for LinkEpoch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinkEpoch")
            .field("id", &self.id)
            .field("epoch", &self.epoch)
            .field("revision", &self.revision)
            .field("status", &self.status)
            .field("end", &self.end)
            .field("job_count", &self.job_count)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for HubFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ack { ids, refused } => f
                .debug_struct("Ack")
                .field("ids", &ids.len())
                .field("refused", &refused.len())
                .finish(),
            Self::Interest(interest) => f.debug_tuple("Interest").field(interest).finish(),
            Self::Slow { state_floor_ms } => f
                .debug_struct("Slow")
                .field("state_floor_ms", state_floor_ms)
                .finish(),
            Self::Pages { pages } => f
                .debug_struct("Pages")
                .field("count", &pages.len())
                .finish(),
            Self::Replay(replay) => f
                .debug_struct("Replay")
                .field("from_ms", &replay.from_ms)
                .field("to_ms", &replay.to_ms)
                .finish_non_exhaustive(),
            Self::Unknown => f.write_str("Unknown"),
        }
    }
}

impl std::fmt::Debug for Interest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Interest")
            .field("all_accounts", &self.account.is_none())
            .field("target", &self.target)
            .field("cadence_ms", &self.cadence_ms)
            .field("t1", &self.t1)
            .field("lease_ms", &self.lease_ms)
            .finish_non_exhaustive()
    }
}

impl BoxFrame {
    /// The box runs it before sending, the hub at ingest.
    pub fn validate(&self) -> Result<(), Invalid> {
        match self {
            Self::Hello {
                box_id,
                boot,
                protocol,
            } => {
                check(valid_box(box_id) && valid_boot(boot), Invalid::Id)?;
                check(*protocol == LINK_PROTOCOL, Invalid::Bounds)
            }
            Self::Events { events } => {
                check(
                    (1..=MAX_EVENTS_PER_FRAME).contains(&events.len()),
                    Invalid::Bounds,
                )?;
                // A kind this build does not know is skipped, never a reason to
                // refuse its siblings (§6.6); the ingester ignores it.
                for event in events.iter().filter(|e| e.body.kind().is_some()) {
                    check(event.meta.class == EventClass::Transition, Invalid::Class)?;
                    event.validate()?;
                    check(
                        event
                            .meta
                            .stream
                            .as_ref()
                            .and_then(|stream| stream.epoch.as_deref())
                            .is_none_or(valid_epoch),
                        Invalid::Stream,
                    )?;
                }
                Ok(())
            }
            Self::State { envelope } => {
                check(envelope.meta.class == EventClass::State, Invalid::Class)?;
                envelope.validate()?;
                let stream = envelope.meta.stream.as_ref().ok_or(Invalid::Stream)?;
                // A per-account stream is leased: it names its epoch and the lease's
                // `ownerEpoch`, missing or null refused. An owner-level frame names no
                // epoch and its `ownerEpoch` may be null (§6.4).
                check(
                    envelope.meta.account.is_none()
                        || stream.epoch.as_deref().is_some_and(valid_epoch)
                            && stream.owner_epoch.is_some(),
                    Invalid::Stream,
                )
            }
            Self::Writers { writers } => {
                check((1..=MAX_WRITERS).contains(&writers.len()), Invalid::Bounds)?;
                for writer in writers {
                    check(valid_owner(&writer.owner), Invalid::Owner)?;
                    check(valid_lease_key(&writer.lease), Invalid::Account)?;
                }
                Ok(())
            }
            Self::Gap(gap) => {
                check(hex(&gap.id, 64), Invalid::Id)?;
                check(valid_owner(&gap.owner), Invalid::Owner)?;
                check(valid_digest(&gap.account.digest), Invalid::Account)?;
                check(valid_venue(&gap.account.venue), Invalid::Venue)?;
                check(
                    valid_epoch(&gap.epoch) && 1 <= gap.from_seq && gap.from_seq <= gap.to_seq,
                    Invalid::Stream,
                )?;
                check(valid_reason(&gap.reason), Invalid::Reason)
            }
            Self::Epoch(epoch) => {
                check(hex(&epoch.id, 64), Invalid::Id)?;
                check(valid_owner(&epoch.owner), Invalid::Owner)?;
                check(valid_digest(&epoch.account.digest), Invalid::Account)?;
                check(valid_venue(&epoch.account.venue), Invalid::Venue)?;
                let ended = epoch.status == EpochStatus::Ended;
                check(
                    valid_epoch(&epoch.epoch)
                        && epoch.revision >= 1
                        && [
                            epoch.ended_at.is_some(),
                            epoch.end.is_some(),
                            epoch.clean.is_some(),
                        ]
                        .iter()
                        .all(|present| *present == ended),
                    Invalid::Stream,
                )?;
                check(
                    epoch.jobs.len() <= MAX_EPOCH_JOBS
                        && epoch.jobs.len() as u64 <= u64::from(epoch.job_count),
                    Invalid::Bounds,
                )?;
                for job in &epoch.jobs {
                    check(valid_id(&job.job_id), Invalid::Id)?;
                    check(valid_venue(&job.venue), Invalid::Venue)?;
                    check(
                        job.symbol.as_deref().is_none_or(valid_symbol),
                        Invalid::Symbol,
                    )?;
                }
                Ok(())
            }
        }
    }
}

impl HubFrame {
    /// The hub runs it before sending, the box on receipt.
    pub fn validate(&self) -> Result<(), Invalid> {
        match self {
            Self::Ack { ids, refused } => {
                check(ids.len() + refused.len() <= MAX_ACK_IDS, Invalid::Bounds)?;
                check(
                    ids.iter()
                        .chain(refused.iter().map(|r| &r.id))
                        .all(|id| hex(id, 64)),
                    Invalid::Id,
                )?;
                check(
                    refused.iter().all(|r| valid_reason(&r.reason)),
                    Invalid::Reason,
                )
            }
            Self::Interest(interest) => {
                check(valid_owner(&interest.owner), Invalid::Owner)?;
                check(
                    interest.account.as_deref().is_none_or(valid_digest),
                    Invalid::Account,
                )?;
                check(
                    match &interest.target {
                        InterestTarget::Stream(kind) => kind.class() == EventClass::State,
                        InterestTarget::Kinds(kinds) => {
                            !kinds.is_empty()
                                && kinds.len() <= AccountKind::ALL.len()
                                && kinds.iter().all(|k| k.class() == EventClass::Transition)
                        }
                    },
                    Invalid::Class,
                )?;
                check(
                    (MIN_STATE_CADENCE_MS..=MAX_STATE_CADENCE_MS).contains(&interest.cadence_ms)
                        && interest.lease_ms <= MAX_INTEREST_LEASE_MS,
                    Invalid::Bounds,
                )
            }
            Self::Slow { state_floor_ms } => {
                check(*state_floor_ms <= MAX_STATE_CADENCE_MS, Invalid::Bounds)
            }
            Self::Pages { pages } => {
                check((1..=MAX_WRITERS).contains(&pages.len()), Invalid::Bounds)?;
                for page in pages {
                    check(valid_owner(&page.owner), Invalid::Owner)?;
                    check(valid_lease_key(&page.lease), Invalid::Account)?;
                    check(page.expires_in_ms <= MAX_PAGE_HOLD_MS, Invalid::Bounds)?;
                }
                Ok(())
            }
            Self::Replay(replay) => {
                check(valid_owner(&replay.owner), Invalid::Owner)?;
                check(valid_digest(&replay.account), Invalid::Account)?;
                check(
                    replay.from_ms < replay.to_ms
                        && replay.to_ms - replay.from_ms <= MAX_REPLAY_WINDOW_MS,
                    Invalid::Bounds,
                )
            }
            Self::Unknown => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn meta(class: EventClass) -> EventMeta {
        EventMeta {
            v: V1,
            id: "a".repeat(64),
            class,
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
        }
    }

    fn fill() -> AccountEventV1 {
        AccountEventV1 {
            owner: "disrupt:auth0|user".into(),
            meta: meta(EventClass::Transition),
            body: AccountBody::Fill {
                t0: FillT0 {
                    symbol: "BTCUSDT".into(),
                    side: OrderSide::Buy,
                    verb: FillVerb::Filled,
                    algo: None,
                    fill_key: "c".repeat(64),
                    placed_here: true,
                },
                t1: T1::Absent,
            },
            push: None,
        }
    }

    #[test]
    fn a_refusal_without_a_count_reads_and_writes_as_before() {
        let refused = |t0: Value| {
            let mut event = serde_json::to_value(fill()).unwrap();
            event["kind"] = json!("trigger.refused");
            event["t0"] = t0;
            event.as_object_mut().unwrap().remove("t1");
            serde_json::from_value::<AccountEventV1>(event)
        };
        let old = json!({"automationId": "hook", "reason": "paused", "actions": []});
        let event = refused(old.clone()).unwrap();
        event.body.validate().unwrap();
        assert_eq!(serde_json::to_value(&event).unwrap()["t0"], old);

        let mut counted = old;
        counted["count"] = json!(12);
        let event = refused(counted.clone()).unwrap();
        event.body.validate().unwrap();
        let stored = serde_json::to_value(event.stored().unwrap()).unwrap();
        assert_eq!(stored["t0"], counted);

        counted["count"] = json!(0);
        assert_eq!(
            refused(counted).unwrap().body.validate(),
            Err(Invalid::Bounds)
        );
    }

    fn positions(t1: T1<PositionsT1>) -> AccountEventV1 {
        let mut stream = meta(EventClass::State);
        stream.stream = Some(Stream {
            epoch: Some("exchange-01:boot:7".into()),
            owner_epoch: Some(3),
            seq: None,
            as_of_seq: Some(4),
        });
        AccountEventV1 {
            owner: "auth0|user".into(),
            meta: stream,
            body: AccountBody::Positions {
                t0: PositionsT0 {
                    loaded: true,
                    rows: vec![],
                    row_count: 0,
                },
                t1,
            },
            push: None,
        }
    }

    #[test]
    fn the_envelope_round_trips_with_kind_t0_and_t1_beside_its_fields() {
        let mut event = fill();
        let wire = serde_json::to_value(&event).unwrap();
        assert_eq!(wire["v"], 1);
        assert_eq!(wire["owner"], "disrupt:auth0|user");
        assert_eq!(wire["kind"], "fill");
        assert_eq!(wire["t0"]["fillKey"], "c".repeat(64));
        assert!(wire.get("t1").is_none(), "no T1 interest: absent");
        assert!(wire.get("push").is_none());
        assert!(serde_json::from_value::<AccountEventV1>(wire).unwrap() == event);
        if let AccountBody::Fill { t1, .. } = &mut event.body {
            *t1 = T1::NotCaptured;
        }
        let wire = serde_json::to_value(&event).unwrap();
        assert_eq!(
            wire.get("t1"),
            Some(&Value::Null),
            "asked for, not captured: null, never zeros"
        );
        assert!(serde_json::from_value::<AccountEventV1>(wire).unwrap() == event);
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
        assert!(event.body == AccountBody::Unknown);
        assert_eq!(event.validate(), Err(Invalid::UnknownKind));
    }

    #[test]
    fn every_body_tag_is_its_kinds_spelling_and_class() {
        for kind in AccountKind::ALL {
            assert_eq!(serde_json::to_value(kind).unwrap(), kind.wire());
        }
        assert_eq!(AccountKind::ALL.len(), 21);
        let body = serde_json::to_value(&fill().body).unwrap();
        assert_eq!(body["kind"], AccountKind::Fill.wire());
        assert_eq!(AccountKind::OrderRejected.id_spelling(), "orderRejected");
        assert_eq!(AccountKind::AlgoStopped.id_spelling(), "algoStopped");
        assert_eq!(AccountKind::Positions.class(), EventClass::State);
    }

    #[test]
    fn event_ids_match_the_shared_test_vector() {
        // The router (TypeScript) and the hub reproduce this vector (§6.4).
        assert_eq!(
            event_id(
                "auth0|user",
                &"b".repeat(64),
                AccountKind::OrderRejected,
                "BTCUSDT:7"
            ),
            {
                use sha2::Digest;
                let preimage = format!("auth0|user\0{}\0orderRejected\0BTCUSDT:7", "b".repeat(64));
                sha2::Sha256::digest(preimage.as_bytes())
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>()
            }
        );
        assert_eq!(
            event_id("u", "d", AccountKind::Fill, "k"),
            "6e986560d005806e6b0ddfcc3dba70fa52e073ecf8a33dafc41fc690ee1a7d49",
            "pinned vector: sha256(\"u\\0d\\0fill\\0k\")"
        );
    }

    #[test]
    fn validate_admits_the_routers_512_unit_owner_and_no_more() {
        let mut event = fill();
        event.owner = format!("disrupt:{}", "x".repeat(MAX_OWNER_UTF16_UNITS - 8));
        event.validate().unwrap();
        event.owner.push('x');
        assert_eq!(event.validate(), Err(Invalid::Owner));
        // The router counts UTF-16 units, as JavaScript's `length` does.
        event.owner = "é".repeat(MAX_OWNER_UTF16_UNITS);
        event.validate().unwrap();
        event.owner = "😀".repeat(MAX_OWNER_UTF16_UNITS / 2);
        event.validate().unwrap();
        event.owner.push('é');
        assert_eq!(
            event.validate(),
            Err(Invalid::Owner),
            "a surrogate pair is two units"
        );
    }

    #[test]
    fn validate_admits_every_gateway_venue_spelling() {
        for venue in ["bybit", "lighter-robinhood", "hyperliquid.spot", "a_b"] {
            let mut event = fill();
            event.meta.account.as_mut().unwrap().venue = venue.into();
            event.validate().unwrap();
        }
        for venue in ["", "Bybit", "by bit", &"a".repeat(33)] {
            let mut event = fill();
            event.meta.account.as_mut().unwrap().venue = venue.into();
            assert_eq!(event.validate(), Err(Invalid::Venue), "{venue:?}");
        }
    }

    #[test]
    fn validate_refuses_owner_level_mismatch_class_mismatch_and_bad_fields() {
        let mut event = fill();
        event.meta.account = None;
        assert_eq!(event.validate(), Err(Invalid::Account));
        let mut event = fill();
        event.meta.class = EventClass::State;
        assert_eq!(event.validate(), Err(Invalid::Class));
        let mut event = fill();
        if let AccountBody::Fill { t0, .. } = &mut event.body {
            t0.symbol = "BTC USDT".into();
        }
        assert_eq!(event.validate(), Err(Invalid::Symbol));
        let mut event = fill();
        event.meta.stream.as_mut().unwrap().as_of_seq = Some(1);
        assert_eq!(
            event.validate(),
            Err(Invalid::Stream),
            "asOfSeq is for state only"
        );
        let mut event = fill();
        event.meta.stream.as_mut().unwrap().seq = Some(0);
        assert_eq!(event.validate(), Err(Invalid::Stream), "seq starts at 1");
        let mut event = fill();
        event.meta.replayed = true;
        assert_eq!(
            event.validate(),
            Err(Invalid::Stream),
            "no clientPresent on a replay"
        );
        event.meta.client_present = None;
        event.validate().unwrap();
    }

    #[test]
    fn an_owner_level_state_frame_carries_only_its_owner_epoch() {
        let algos = |stream: Stream| AccountEventV1 {
            owner: "auth0|user".into(),
            meta: EventMeta {
                account: None,
                stream: Some(stream),
                ..meta(EventClass::State)
            },
            body: AccountBody::Algos {
                t0: AlgosT0 {
                    loaded: true,
                    accounts: vec![],
                },
                t1: T1::Absent,
            },
            push: None,
        };
        let owner_only = Stream {
            epoch: None,
            owner_epoch: Some(3),
            seq: None,
            as_of_seq: None,
        };
        algos(owner_only.clone()).validate().unwrap();
        let with_epoch = Stream {
            epoch: Some("e".into()),
            ..owner_only.clone()
        };
        assert_eq!(algos(with_epoch).validate(), Err(Invalid::Stream));
        let with_as_of = Stream {
            as_of_seq: Some(1),
            ..owner_only
        };
        assert_eq!(algos(with_as_of).validate(), Err(Invalid::Stream));
        positions(T1::Absent).validate().unwrap();
    }

    #[test]
    fn without_t1_marks_asked_sections_null_and_leaves_absent_ones_absent() {
        let asked = positions(T1::Present(PositionsT1 {
            rows: vec![],
            totals: Some(Totals {
                upnl: Some(1.0),
                currency: None,
            }),
        }));
        let wire = serde_json::to_value(asked.body.without_t1()).unwrap();
        assert_eq!(wire.get("t1"), Some(&Value::Null), "present and null");
        let absent = positions(T1::Absent);
        let wire = serde_json::to_value(absent.body.without_t1()).unwrap();
        assert!(wire.get("t1").is_none());
    }

    #[test]
    fn a_stored_row_holds_no_amounts_no_tokens_and_only_stored_kinds() {
        let mut event = fill();
        if let AccountBody::Fill { t1, .. } = &mut event.body {
            *t1 = T1::Present(FillT1 {
                quantity: Some(2.0),
                average_price: Some(3.0),
                fee: None,
                realized_pnl: None,
            });
        }
        event.push = Some(FillPush {
            fill_tokens: vec!["e".repeat(32)],
        });
        event.validate().unwrap();
        let stored = serde_json::to_value(event.stored().unwrap()).unwrap();
        assert_eq!(stored["kind"], "fill");
        assert_eq!(stored["owner"], "disrupt:auth0|user");
        assert!(stored.get("t1").is_none() && stored.get("push").is_none());
        assert!(
            positions(T1::Absent).stored().is_none(),
            "state is never stored"
        );
        let user_stop = AccountBody::AlgoStopped {
            t0: AlgoStoppedT0 {
                algo: AlgoType::Chase,
                cause: AlgoStopCause::User,
                symbol: None,
                side: None,
            },
            t1: T1::Absent,
        };
        assert!(
            !user_stop.is_stored(),
            "a stop the user caused is live-only"
        );
        let restart = AccountBody::Shutdown {
            t0: ShutdownT0 {
                cause: Some(ShutdownCause::ServerRestart),
                deadline: None,
            },
        };
        assert!(!restart.is_stored(), "serverRestart stays a diagnostic");
    }

    #[test]
    fn a_consumer_payload_has_no_owner_and_amounts_only_when_shown() {
        let event = positions(T1::Present(PositionsT1 {
            rows: vec![],
            totals: None,
        }));
        let hidden = serde_json::to_value(event.for_consumer(false)).unwrap();
        assert!(hidden.get("owner").is_none());
        assert_eq!(hidden.get("t1"), Some(&Value::Null));
        let shown = serde_json::to_value(event.for_consumer(true)).unwrap();
        assert!(shown.get("owner").is_none());
        assert!(shown["t1"].is_object());
        assert!(
            !format!("{event:?}").contains("auth0"),
            "Debug carries no owner"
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
        let overflow = sum_upnl([(Some(f64::MAX), usdt), (Some(f64::MAX), usdt)]);
        assert_eq!(overflow.upnl, None, "an overflowing total is no total");
        let empty = sum_upnl(std::iter::empty());
        assert_eq!((empty.upnl, empty.currency), (Some(0.0), None));
    }

    #[test]
    fn widget_frames_use_the_gateway_socket_shape_and_validate() {
        let register: WidgetClientFrame = serde_json::from_value(json!({
            "type": "widget.register", "widgetId": "0".repeat(32), "pushToken": null,
            "accounts": [{"digest": "b".repeat(64), "venue": "bybit"}], "privacy": {"privacyMode": false, "profileHash": "d".repeat(64)}
        }))
        .unwrap();
        assert!(matches!(
            register,
            WidgetClientFrame::Register {
                new_credential: false,
                ..
            }
        ));
        register.validate().unwrap();
        let bad: WidgetClientFrame = serde_json::from_value(json!({
            "type": "widget.register", "widgetId": "0".repeat(31), "pushToken": null,
            "accounts": [], "privacy": {"privacyMode": false, "profileHash": "d".repeat(64)}
        }))
        .unwrap();
        assert_eq!(bad.validate(), Err(Invalid::Id));
        for (account, refusal) in [
            (
                json!({"digest": "B".repeat(64), "venue": "bybit"}),
                Invalid::Account,
            ),
            (
                json!({"digest": "b".repeat(64), "venue": "Bybit"}),
                Invalid::Venue,
            ),
        ] {
            let frame: WidgetClientFrame = serde_json::from_value(json!({
                "type": "widget.register", "widgetId": "0".repeat(32), "pushToken": null,
                "accounts": [account], "privacy": {"privacyMode": false, "profileHash": "d".repeat(64)}
            }))
            .unwrap();
            assert_eq!(frame.validate(), Err(refusal));
        }
        let privacy: WidgetClientFrame = serde_json::from_value(json!({
            "type": "device.privacy", "privacyMode": true, "profileHash": "d".repeat(64)
        }))
        .unwrap();
        assert!(matches!(&privacy, WidgetClientFrame::Privacy { report } if report.privacy_mode));
        privacy.validate().unwrap();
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

    #[test]
    fn a_reason_code_cannot_be_a_hex_id() {
        for code in ["noClient48h", "proxyTokenExpired", "venueRejected", "x"] {
            assert!(valid_reason(code), "{code}");
        }
        for id in [
            "deadbeefdeadbeefdeadbeefdeadbeef",
            "0a1b2c3d4e5f60718293a4b5c6d7e8f9",
            "abc1234",
            "NoClient",
            "",
        ] {
            assert!(!valid_reason(id), "{id}");
        }
    }

    // TEAL-984: `risk.autoStop.failed` reasons are closed, so consumers' copy can key on them.
    #[test]
    fn an_auto_stop_failure_carries_only_a_closed_reason() {
        let with = |reason: &str| {
            let mut event = fill();
            event.meta.client_present = None;
            event.body = AccountBody::RiskAutoStopFailed {
                t0: RiskAutoStopFailedT0 {
                    symbol: "BTCUSDT".into(),
                    side: PositionSide::Long,
                    reason: reason.into(),
                    still_open: false,
                    position: None,
                },
                t1: T1::Absent,
            };
            event.validate()
        };
        for reason in AUTO_STOP_FAILED_REASONS {
            assert_eq!(with(reason), Ok(()), "{reason}");
        }
        for reason in ["venueRefused", "noClient48h"] {
            assert!(valid_reason(reason));
            assert_eq!(with(reason), Err(Invalid::Reason), "{reason}");
        }
    }

    // TEAL-935: an Auto SL pause names a closed reason; its all-clear names the side alone.
    #[test]
    fn an_auto_stop_pause_carries_only_a_closed_reason() {
        let with = |body: AccountBody| {
            let mut event = fill();
            event.meta.client_present = None;
            event.body = body;
            event.validate()
        };
        let paused = |reason: &str| {
            with(AccountBody::RiskAutoStopPaused {
                t0: RiskAutoStopPausedT0 {
                    symbol: "BTCUSDT".into(),
                    side: PositionSide::Short,
                    reason: reason.into(),
                },
            })
        };
        for reason in AUTO_STOP_PAUSE_REASONS {
            assert_eq!(paused(reason), Ok(()), "{reason}");
        }
        assert_eq!(paused("notSent"), Err(Invalid::Reason));
        let resumed = |reason: Option<&str>| AccountBody::RiskAutoStopResumed {
            t0: RiskAutoStopResumedT0 {
                symbol: "BTCUSDT".into(),
                side: PositionSide::Short,
                reason: reason.map(Into::into),
            },
        };
        assert!(resumed(None).is_stored());
        assert_eq!(with(resumed(None)), Ok(()));
        for reason in AUTO_STOP_RESUMED_REASONS {
            assert_eq!(with(resumed(Some(reason))), Ok(()), "{reason}");
        }
        assert_eq!(with(resumed(Some("notSent"))), Err(Invalid::Reason));
    }

    // TEAL-1080: the new fields are absent unless set, so what was sent before reads as it did.
    #[test]
    fn an_auto_stop_notice_names_its_new_fields_only_when_set() {
        let mut failed = RiskAutoStopFailedT0 {
            symbol: "BTCUSDT".into(),
            side: PositionSide::Long,
            reason: AUTO_STOP_NO_FIT.into(),
            still_open: false,
            position: None,
        };
        let plain = serde_json::json!({ "symbol": "BTCUSDT", "side": "long", "reason": "noFit" });
        assert_eq!(serde_json::to_value(&failed).unwrap(), plain);
        assert_eq!(
            serde_json::from_value::<RiskAutoStopFailedT0>(plain).unwrap(),
            failed
        );
        failed.still_open = true;
        assert_eq!(serde_json::to_value(&failed).unwrap()["stillOpen"], true);
        let resumed = serde_json::json!({ "symbol": "BTCUSDT", "side": "long" });
        let read: RiskAutoStopResumedT0 = serde_json::from_value(resumed.clone()).unwrap();
        assert_eq!(read.reason, None);
        assert_eq!(serde_json::to_value(&read).unwrap(), resumed);
    }

    // TEAL-1318: a refused stop names a closed reason, and the venue's minimum only beside its own.
    #[test]
    fn a_refused_stop_carries_a_closed_reason_and_is_stored_whole() {
        let refused = |reason: &str, minimum_value| AccountBody::StopRefused {
            t0: StopRefusedT0 {
                symbol: "BTC".into(),
                side: PositionSide::Long,
                stop: StopKind::StopLoss,
                reason: reason.into(),
                minimum_value,
                auto_stop: false,
            },
        };
        let with = |body: AccountBody| {
            let mut event = fill();
            event.body = body;
            event
        };
        for reason in STOP_REFUSED_REASONS {
            assert_eq!(with(refused(reason, None)).validate(), Ok(()), "{reason}");
        }
        // The venue's own word is not one of ours.
        for reason in ["minTradeNtlRejected", "venueRejected"] {
            assert!(valid_reason(reason));
            let event = with(refused(reason, None));
            assert_eq!(event.validate(), Err(Invalid::Reason), "{reason}");
        }
        let small = with(refused(STOP_BELOW_MINIMUM, Some(10.0)));
        assert_eq!(small.validate(), Ok(()));
        for (reason, minimum) in [
            (STOP_REFUSED_OTHER, 10.0),
            (STOP_BELOW_MINIMUM, 0.0),
            (STOP_BELOW_MINIMUM, f64::NAN),
        ] {
            let event = with(refused(reason, Some(minimum)));
            assert_eq!(event.validate(), Err(Invalid::Bounds), "{reason} {minimum}");
        }
        let stored = serde_json::to_value(small.stored().expect("stored")).unwrap();
        assert_eq!(stored["kind"], "stop.refused");
        assert_eq!(
            stored["t0"],
            serde_json::json!({"symbol": "BTC", "side": "long", "stop": "stopLoss",
                "reason": "belowMinimum", "minimumValue": 10.0, "autoStop": false})
        );
    }

    #[test]
    fn debug_never_prints_an_amount() {
        let amounts: T1<PositionsT1> = T1::Present(PositionsT1 {
            rows: Vec::new(),
            totals: Some(sum_upnl([(Some(123.45), Some("USDT"))])),
        });
        assert_eq!(format!("{amounts:?}"), "Present(..)");
        assert!(!format!("{:?}", fill()).contains("t1"));
    }

    #[test]
    fn debug_never_prints_a_credential_a_push_token_or_an_owner() {
        let token = "f".repeat(43);
        let registered = WidgetServerFrame::Registered {
            widget_id: "a".repeat(32),
            credential: Some(token.clone()),
        };
        assert!(!format!("{registered:?}").contains(&token));
        assert!(format!("{registered:?}").contains("<redacted>"));
        let push = "0123abcd".repeat(8);
        let register = WidgetClientFrame::Register {
            widget_id: "a".repeat(32),
            push_token: Some(push.clone()),
            accounts: vec![AccountRef {
                digest: "b".repeat(64),
                venue: "bybit".into(),
            }],
            privacy: PrivacyReport {
                privacy_mode: false,
                profile_hash: "c".repeat(64),
            },
            new_credential: false,
        };
        assert!(!format!("{register:?}").contains(&push));
        let stored = fill().stored().expect("a fill is stored");
        assert!(!format!("{stored:?}").contains(&stored.owner));
    }

    #[test]
    fn every_risk_kind_refuses_client_present() {
        let risk: Vec<_> = AccountKind::ALL
            .iter()
            .filter(|kind| kind.is_risk())
            .collect();
        assert_eq!(
            risk,
            [
                &AccountKind::RiskAutoStopFailed,
                &AccountKind::RiskAutoStopPaused,
                &AccountKind::RiskAutoStopResumed,
                &AccountKind::RiskGateRefused
            ]
        );
        for kind in AccountKind::ALL {
            assert_eq!(kind.is_risk(), kind.wire().starts_with("risk."), "{kind:?}");
        }
    }

    #[test]
    fn fill_tokens_reach_the_push_adapter_only() {
        let mut event = fill();
        let token = "e".repeat(32);
        event.push = Some(FillPush {
            fill_tokens: vec![token.clone()],
        });
        event.validate().unwrap();
        let link = serde_json::to_value(&event).unwrap();
        assert_eq!(
            link["push"]["fillTokens"][0], token,
            "the push adapter reads them"
        );
        for show_amounts in [false, true] {
            let consumer = serde_json::to_string(&event.for_consumer(show_amounts)).unwrap();
            assert!(!consumer.contains(&token), "{consumer}");
        }
        let stored = serde_json::to_string(&event.stored().unwrap()).unwrap();
        assert!(!stored.contains(&token));
        let mut not_a_fill = positions(T1::Absent);
        not_a_fill.push = event.push.clone();
        assert_eq!(
            not_a_fill.validate(),
            Err(Invalid::Bounds),
            "only a fill carries push"
        );
    }
}
