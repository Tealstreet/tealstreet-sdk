//! The sans-I/O driver. Hosts feed [`Event`]s in and execute the [`Action`]s
//! that come out; venues never touch sockets, HTTP clients or clocks directly.
#[path = "address_nonce_setup.rs"]
pub(crate) mod address_nonce_setup;
#[cfg(feature = "nonce-handoff")]
#[path = "nonce_handoff_core.rs"]
pub(crate) mod nonce_handoff_core;
#[cfg(feature = "address-nonce")]
pub use address_nonce_setup::{AddressSetupCleanup, AddressSetupProgress, SetupHostSupport};
pub use address_nonce_setup::{AddressSetupSlots, SetupRetirement};

pub use crate::ControlFrame;
use crate::book::{Book, BookSide};
use crate::builder_fee::BuilderFee;
use crate::capabilities::{AccountLookup, Capabilities};
use crate::error::{ErrorKind, VenueError};
use crate::json::{ArrayAt, ArraySplitter, ItemCheck};
use crate::log::{Health, Level, LogEvent, Value, code as log_code};
use crate::model::{
    CancelOrderRef, Candle, Interval, OrderIdentityReceipt, OrderSide, PlaceOrderOpts, PositionSide,
};
use crate::public_feed::{PublicFeedPolicy, PublicFeedUpdate};
use crate::store::Store;
use crate::ticker_interest::TickerInterest;
use crate::wire::{FrameWriter, section};
use std::collections::HashMap;

/// Bounds on a host-scaled poll cadence, beyond a venue's own native cadence.
pub const POLL_POLICY_FLOOR_MS: f64 = 1_000.0;
pub const POLL_POLICY_CAP_MS: f64 = 120_000.0;
/// Close code the default `on_route_exhausted` reports: abnormal closure, no peer frame.
pub const ROUTE_EXHAUSTED_CLOSE: u16 = 1006;

/// Bound a configured absolute cadence; positive infinity explicitly pauses polling.
pub fn bounded_tick_interval(interval_ms: f64) -> f64 {
    if interval_ms.is_finite() {
        interval_ms.clamp(POLL_POLICY_FLOOR_MS, POLL_POLICY_CAP_MS)
    } else {
        f64::INFINITY
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SocketId(pub u64);
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RequestId(pub u64);
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TimerId(pub u64);
/// Explicit limits on a periodic poll, separate from its fallback cadence.
#[derive(Clone, Copy, Debug)]
pub struct PollTimerBounds {
    /// Recurring rate floor, including after configuration changes.
    pub minimum_interval_ms: f64,
    /// Absolute cooldown/backoff deadline; configuration changes never move it.
    pub not_before_ms: f64,
}

impl Default for PollTimerBounds {
    fn default() -> Self {
        Self {
            minimum_interval_ms: 0.,
            not_before_ms: f64::NEG_INFINITY,
        }
    }
}
/// Correlates a [`Command`] with its [`Notice::CommandDone`].
pub type CommandId = u32;

/// A host's send authority for one command (TEAL-872). Each call is one commitment: `Some` is a
/// guard that keeps the authority in force until it drops (the host's revocation refuses `Busy`
/// meanwhile, never waits), `None` refuses the send `notSent`. The engine holds a guard from signing
/// activation until the signature completes, and across each transport claim.
#[cfg(not(target_arch = "wasm32"))]
pub type CommandAuthority = std::sync::Arc<dyn Fn() -> Option<AuthorityGuard> + Send + Sync>;

/// Keeps a `CommandAuthority` in force while it lives.
#[cfg(not(target_arch = "wasm32"))]
pub type AuthorityGuard = Box<dyn std::any::Any + Send>;

/// The guards a signing attempt holds, handed to the host with its work
/// (`Engine::take_signing_authority`): held until the work itself ends.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Default)]
pub struct SigningLease(Vec<AuthorityGuard>);

#[cfg(not(target_arch = "wasm32"))]
impl SigningLease {
    pub fn new(guards: Vec<AuthorityGuard>) -> Self {
        Self(guards)
    }

    /// Whether one of the signing command's authorities issued a `T` guard.
    pub fn holds<T: std::any::Any>(&self) -> bool {
        self.0.iter().any(|guard| (**guard).is::<T>())
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl std::fmt::Debug for SigningLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SigningLease({})", self.0.len())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Put,
    Patch,
    Delete,
}

impl Method {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
        }
    }
}

/// A public request can select a host-owned egress without naming a proxy URL.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestRoute {
    /// A primary-account read must not use the secondary read identity/egress.
    Primary,
    /// A read signed by the secondary key uses the read identity's egress.
    Secondary,
    Direct,
    PublicCors,
}
impl RequestRoute {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Secondary => "secondary",
            Self::Direct => "direct",
            Self::PublicCors => "publicCors",
        }
    }
}

/// Admission hints only; never signing, delivery or reconciliation authority.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum HttpReadClass {
    #[default]
    Normal = 0,
    Critical = 1,
    Bulk = 2,
    Reconciliation = 3,
}

#[derive(Clone, PartialEq)]
pub struct HttpRequest {
    pub id: RequestId,
    pub method: Method,
    pub route: Option<RequestRoute>,
    pub timeout_ms: Option<u32>,
    pub url: String,
    pub headers: Vec<(&'static str, String)>,
    /// Delegated signer headers; fixed venue authentication headers take precedence.
    pub signer_headers: Vec<(String, String)>,
    pub body: Option<String>,
}

impl std::fmt::Debug for HttpRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpRequest")
            .field("id", &self.id)
            .field("method", &self.method)
            .field("route", &self.route)
            .field("timeout_ms", &self.timeout_ms)
            .field("url", &"<redacted>")
            .field("headers", &"<redacted>")
            .field("signer_headers", &"<redacted>")
            .field("body", &"<redacted>")
            .finish()
    }
}

/// Construction-time signer slot, captured before dispatching an account read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CredentialSlot {
    Primary,
    Secondary,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AccountReadScope {
    Account,
    Balance,
    Orders,
    Positions,
    Settings,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AuthOutcome {
    Accepted,
    Rejected,
}

impl AuthOutcome {
    /// Validate a successful account envelope's required list, without decoding
    /// row fields. Call after the venue's typed success/rejection and fence checks.
    /// Row mapping failures do not invalidate credential evidence; a missing or
    /// malformed envelope/list must stay inert before grouped auth state changes.
    pub fn accepted_list(response: &Response<'_>, at: ArrayAt) -> Option<Self> {
        if !(200..300).contains(&response.status) {
            return None;
        }
        let mut list = ArraySplitter::new(at);
        list.feed(response.body.as_bytes(), |_| {});
        list.finished().then_some(Self::Accepted)
    }
}

/// Auth evidence for one scope served by several endpoints (orders as regular,
/// plan and stop reads). A rejection reports at once; an acceptance reports only
/// once no endpoint of the scope still rejects, so a sibling's success cannot
/// reset the streak of a key refused on one endpoint.
#[derive(Debug, Default)]
pub struct MergedScopeAuth(std::cell::Cell<u32>);

impl MergedScopeAuth {
    /// `endpoint` is the endpoint's index within the scope (below 32).
    pub fn report(&self, endpoint: u32, outcome: Option<AuthOutcome>) -> Option<AuthOutcome> {
        let bit = 1 << endpoint;
        match outcome? {
            AuthOutcome::Rejected => {
                self.0.set(self.0.get() | bit);
                Some(AuthOutcome::Rejected)
            }
            AuthOutcome::Accepted => {
                self.0.set(self.0.get() & !bit);
                (self.0.get() == 0).then_some(AuthOutcome::Accepted)
            }
        }
    }
}

// Rule 5 (Sam, 2026-11-20): display wording only; outcome and no-retry checks stay.
#[cfg(test)]
mod merged_scope_auth_tests {
    use super::{AuthOutcome, AuthOutcome::*, MergedScopeAuth, Response};
    use crate::json::ArrayAt;

    #[test]
    fn accepted_list_checks_envelope_shape_without_decoding_row_fields() {
        for (at, body, accepted) in [
            (ArrayAt::Root, "[]", true),
            (ArrayAt::Root, "[false,{},null]", true),
            (ArrayAt::Root, "null", false),
            (ArrayAt::Root, "[false", false),
            (ArrayAt::EnvelopeField("data"), r#"{"data":[false]}"#, true),
            (ArrayAt::EnvelopeField("data"), r#"{"data":null}"#, false),
            (ArrayAt::EnvelopeField("data"), r#"{"data":{}}"#, false),
            (ArrayAt::EnvelopeField("data"), r#"{}"#, false),
            (
                ArrayAt::EnvelopeFieldOrNested("data", "orders"),
                r#"{"data":[]}"#,
                true,
            ),
            (
                ArrayAt::EnvelopeFieldOrNested("data", "orders"),
                r#"{"data":{"orders":[false]}}"#,
                true,
            ),
            (
                ArrayAt::EnvelopeFieldOrNested("data", "orders"),
                r#"{"data":{"orders":null}}"#,
                false,
            ),
            (
                ArrayAt::EnvelopeFieldOrNested("data", "orders"),
                r#"{"data":{"orders":[]},"#,
                false,
            ),
        ] {
            let response = Response {
                status: 200,
                headers: "",
                body,
            };
            assert_eq!(
                AuthOutcome::accepted_list(&response, at),
                accepted.then_some(Accepted),
                "{at:?} {body}"
            );
        }
        let limited = Response {
            status: 429,
            headers: "",
            body: "[]",
        };
        assert_eq!(AuthOutcome::accepted_list(&limited, ArrayAt::Root), None);
    }

    #[test]
    fn missing_list_cannot_clear_a_grouped_endpoint_before_its_sibling_succeeds() {
        let auth = MergedScopeAuth::default();
        assert_eq!(auth.report(0, Some(Rejected)), Some(Rejected));
        let response = Response {
            status: 200,
            headers: "",
            body: "{}",
        };
        assert_eq!(
            auth.report(0, AuthOutcome::accepted_list(&response, ArrayAt::Root)),
            None
        );
        assert_eq!(auth.report(1, Some(Accepted)), None);
        let response = Response {
            body: "[false]",
            ..response
        };
        assert_eq!(
            auth.report(0, AuthOutcome::accepted_list(&response, ArrayAt::Root)),
            Some(Accepted)
        );
    }

    #[test]
    fn a_rejected_endpoint_holds_back_its_siblings_acceptance_until_it_recovers() {
        let auth = MergedScopeAuth::default();
        assert_eq!(auth.report(0, Some(Accepted)), Some(Accepted));
        assert_eq!(auth.report(1, Some(Rejected)), Some(Rejected));
        // Every cycle: regular accepted, plan rejected. The streak can only grow.
        for _ in 0..3 {
            assert_eq!(auth.report(0, Some(Accepted)), None);
            assert_eq!(auth.report(2, None), None);
            assert_eq!(auth.report(1, Some(Rejected)), Some(Rejected));
        }
        assert_eq!(auth.report(0, Some(Accepted)), None);
        assert_eq!(auth.report(1, Some(Accepted)), Some(Accepted));
        assert_eq!(auth.report(0, Some(Accepted)), Some(Accepted));
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Notice {
    /// Pre-context background scheduling; never an HTTP admission grant. Only a
    /// host that answered token 0 receives these; others may ignore them.
    BackgroundRead {
        token: u32,
        weight: u32,
        url: Option<String>,
        core: bool,
    },
    /// Definitive evidence from a credential-bearing private account read.
    AccountAuth {
        credential: CredentialSlot,
        scope: AccountReadScope,
        outcome: AuthOutcome,
    },
    /// Definitive credential rejection; transient failures never deactivate.
    Deactivate,
    Event(LogEvent),
    /// Error diagnostic attributed to a command; completion owns its outcome.
    CommandError {
        command: CommandId,
        message: String,
    },
    /// The command succeeded; `result` is its JSON. Failures arrive as `CommandFailed`.
    CommandDone {
        command: CommandId,
        result: String,
    },
    /// Actual native write identities, emitted before their corresponding I/O.
    CommandProgress {
        command: CommandId,
        receipts: Vec<OrderIdentityReceipt>,
    },
    /// A venue order that an algo order's trigger created (an OKX stop's
    /// child), with every identity the venue gave that algo: its id and client
    /// id. Sent with the child's fills, so a host can tie them to whoever placed
    /// the algo even when no row for the child was ever stored (AGT-196).
    /// Both are on `symbol`: venue ids can repeat across symbols. Native hosts
    /// only: a page needs no claim, so WASM bundles carry none of it.
    #[cfg(not(target_arch = "wasm32"))]
    OrderTriggered {
        symbol: String,
        order_id: String,
        by: Vec<String>,
    },
    /// A client-keyed venue's order and the venue's own id for it, sent with
    /// its fills. Binance spot and portfolio margin key orders by the caller's
    /// client id, which a later order may reuse; a fill's claim keys on the
    /// native id so two orders sharing one client id never share a claim
    /// (AGT-196). Native hosts only, like `OrderTriggered`.
    /// `fill_id` is the fill's own `Fill::id`, so a host can tell apart two
    /// orders' fills under one client id inside one batch of frames.
    #[cfg(not(target_arch = "wasm32"))]
    OrderNativeId {
        symbol: String,
        order_id: String,
        native_id: String,
        fill_id: Option<String>,
    },
    /// The venue acknowledged `command`'s order placed under the caller's
    /// `client_order_id` with its own `native_id`. A reusable client id never
    /// claims an order: the placing host claims this native id instead
    /// (AGT-196). Sent by venues that key orders by client id, whose
    /// completions carry the client id. Native hosts only.
    #[cfg(not(target_arch = "wasm32"))]
    PlacementNativeId {
        command: CommandId,
        symbol: String,
        client_order_id: String,
        native_id: String,
    },
    /// Startup cannot complete without intervention (bad configuration or an
    /// account the venue refuses); hosts fail `start` with it.
    StartupFailed {
        error: VenueError,
        /// Only a refused bootstrap read can recover from later account reads.
        #[cfg(not(target_arch = "wasm32"))]
        read_refusal: bool,
    },
    /// Completes a command with a structured failure; hosts report it like a
    /// `CommandDone` error, plus the detail.
    CommandFailed {
        command: CommandId,
        error: VenueError,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Fill {
    /// Native execution identity, distinct from the order identity when reported.
    pub id: Option<String>,
    pub order_id: String,
    pub symbol: String,
    pub side: OrderSide,
    /// 0 when the venue gave nothing to price it with. The fill still happened, so
    /// it is announced; anything that adds up money must skip its price.
    pub price: f64,
    pub amount: f64,
}

/// Optional financial values for a live execution, in its venue's event
/// convention. This is separate from historical execution PnL normalization.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FillFinancials {
    pub realized_pnl: Option<f64>,
    pub fee: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SocketChannel {
    Public,
    Private,
    Business,
}

/// Stable feed identity and protocol recovery; hosts choose transport routes.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct SocketContext {
    pub feed: String,
    pub recover: bool,
    /// The venue refused the last route's egress: advance exactly one route
    /// candidate for this connect, or report `WsRouteExhausted` without dialling.
    #[serde(rename = "rejectRoute", skip_serializing_if = "std::ops::Not::not")]
    pub reject_route: bool,
}

/// Everything a host needs to open one socket; `Cx::connect` takes it or a bare URL.
#[derive(Clone, Default, PartialEq)]
pub struct SocketSpec {
    pub url: String,
    /// Logical feed role lets hosts route identical venue URLs independently.
    pub channel: Option<SocketChannel>,
    /// This physical socket also carries public topics; routing keeps its primary role.
    pub public_topics: bool,
    pub context: Option<SocketContext>,
    pub headers: Vec<(&'static str, String)>,
    /// Binary protocols still receive text control responses through on_message.
    pub binary: bool,
}

impl std::fmt::Debug for SocketSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SocketSpec { .. }")
    }
}

impl SocketSpec {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            ..Self::default()
        }
    }

    pub fn channel(mut self, channel: SocketChannel) -> Self {
        self.channel = Some(channel);
        self
    }

    pub fn public_topics(mut self, enabled: bool) -> Self {
        self.public_topics = enabled;
        self
    }

    pub fn feed(mut self, feed: impl Into<String>, recover: bool) -> Self {
        self.context = Some(SocketContext {
            feed: feed.into(),
            recover,
            reject_route: false,
        });
        self
    }

    /// Ask the host to leave the current route; needs a `feed` context.
    pub fn reject_route(mut self) -> Self {
        if let Some(context) = self.context.as_mut() {
            context.reject_route = true;
        }
        self
    }

    pub fn headers(mut self, headers: Vec<(&'static str, String)>) -> Self {
        self.headers = headers;
        self
    }

    pub fn binary(mut self) -> Self {
        self.binary = true;
        self
    }
}

impl From<&str> for SocketSpec {
    fn from(url: &str) -> Self {
        Self::new(url)
    }
}

impl From<String> for SocketSpec {
    fn from(url: String) -> Self {
        Self::new(url)
    }
}

impl From<&String> for SocketSpec {
    fn from(url: &String) -> Self {
        Self::new(url.as_str())
    }
}

#[derive(Clone)]
pub enum Action {
    WsConnect {
        /// Preserve application binary frames rather than decoding UTF-8.
        binary: bool,
        socket: SocketId,
        url: String,
        /// Upgrade authentication; hosts must fail closed if headers are unsupported.
        headers: Vec<(&'static str, String)>,
        channel: Option<SocketChannel>,
        public_topics: bool,
        context: Option<SocketContext>,
    },
    WsSend {
        socket: SocketId,
        text: String,
    },
    WsClose {
        socket: SocketId,
    },
    Http(HttpRequest),
    /// Native cleanup: hosts must refuse sends at or after this engine-clock deadline.
    BoundedHttp {
        request: HttpRequest,
        deadline_ms: f64,
    },
    ManagedHttp(Box<crate::request_context::HttpAction>),
    /// Shared outbound envelope. Drain unwraps nonzero signing attempts;
    /// zero carries a `WebSocketWriteBinding` for the host's final write claim.
    SignedOutbound {
        attempt: RequestId,
        outbound: Box<Action>,
    },
    /// Atomic primitive/credential work; hosts never log payload or result bytes.
    Sign {
        attempt: RequestId,
        work: crate::signing::SignRequest,
        timeout_ms: u32,
    },
    SetTimer {
        timer: TimerId,
        at_ms: f64,
    },
    ClearTimer {
        timer: TimerId,
    },
    Notice(Notice),
    RetireAddressSetup {
        task: RequestId,
        token: std::sync::Arc<SetupRetirement>,
    },
}

impl PartialEq for Action {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::RetireAddressSetup { task: a, token: x },
                Self::RetireAddressSetup { task: b, token: y },
            ) => a == b && std::sync::Arc::ptr_eq(x, y),
            (
                Self::WsConnect {
                    binary: a,
                    socket: b,
                    url: c,
                    headers: d,
                    channel: e,
                    context: f,
                    public_topics: m,
                },
                Self::WsConnect {
                    binary: g,
                    socket: h,
                    url: i,
                    headers: j,
                    channel: k,
                    context: l,
                    public_topics: n,
                },
            ) => (a, b, c, d, e, f, m) == (g, h, i, j, k, l, n),
            (Self::WsSend { socket: a, text: b }, Self::WsSend { socket: c, text: d }) => {
                (a, b) == (c, d)
            }
            (Self::WsClose { socket: a }, Self::WsClose { socket: b }) => a == b,
            (Self::Http(a), Self::Http(b)) => a == b,
            (
                Self::BoundedHttp {
                    request: a,
                    deadline_ms: b,
                },
                Self::BoundedHttp {
                    request: c,
                    deadline_ms: d,
                },
            ) => (a, b) == (c, d),
            (Self::ManagedHttp(a), Self::ManagedHttp(b)) => a == b,
            (
                Self::SignedOutbound {
                    attempt: a,
                    outbound: b,
                },
                Self::SignedOutbound {
                    attempt: c,
                    outbound: d,
                },
            ) => (a, b) == (c, d),
            (
                Self::Sign {
                    attempt: a,
                    work: b,
                    timeout_ms: c,
                },
                Self::Sign {
                    attempt: d,
                    work: e,
                    timeout_ms: f,
                },
            ) => (a, b, c) == (d, e, f),
            (Self::SetTimer { timer: a, at_ms: b }, Self::SetTimer { timer: c, at_ms: d }) => {
                (a, b) == (c, d)
            }
            (Self::ClearTimer { timer: a }, Self::ClearTimer { timer: b }) => a == b,
            (Self::Notice(a), Self::Notice(b)) => a == b,
            _ => false,
        }
    }
}

impl std::fmt::Debug for Action {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Notice(notice) => f.debug_tuple("Notice").field(notice).finish(),
            _ => f
                .debug_struct("Action")
                .field("kind", &std::mem::discriminant(self))
                .finish_non_exhaustive(),
        }
    }
}

/// Venue-specific actions outside the shared trading surface.
#[derive(Clone, Debug, PartialEq)]
pub enum VenueAction {
    /// Hyperliquid account-wide absolute UTCms deadline; None clears it.
    ScheduleCancel { time_ms: Option<f64> },
    /// Atomically refresh public instrument discovery without restarting the account.
    RefreshMarkets,
    /// Data source: re-read the account settings a frame-fed engine changed
    /// (position mode, margin, leverage, venue keys), for `symbol` or the account.
    RefreshSettings { symbol: Option<String> },
    /// Data source: a frame-fed engine holds uncertain writes on `symbols`
    /// (`None`: the account) until a read sent after this ask lands
    /// (docs/plans/RUST_FRAME_FED_READ_COVER.md §5.2).
    RefreshOrders { symbols: Option<Vec<String>> },
    RefreshOrdersWithToken {
        symbols: Option<Vec<String>>,
        token: String,
    },
    /// Register native identities for the next source census; never cancels or seals a write.
    #[cfg(feature = "command-bitget")]
    RegisterCancelChecks {
        orders: Vec<crate::model::CancelOrderRef>,
    },
    /// The partly filled entries that `Command::CoverFilledPart` is due for (`cover_due`), on a
    /// venue with `Capabilities::attached_stop_starts_when_whole`.
    FilledPartsDue,
    /// Reads one ticker into the store unless its price is already current
    /// (`Venue::ticker_stale`). Fails when the price could not be read.
    #[cfg(feature = "command-ticker-interest")]
    ReadTicker { symbol: String },
    /// Succeeds only once a positions read issued after this command has
    /// committed to the store; `Capabilities::fresh_positions` advertises it.
    ReadPositions,
    /// Cancels every open order left on the account, known here or not: the exchange's own request,
    /// else the engine's (`Venue::cancels_whole_account`). A nuke sends it after the cancels of each
    /// symbol. `Capabilities::nuke_account_cancel` advertises it.
    CancelAccountOrders,
    /// The same for a plain cancel-all, always from the exchange's list: a stop that appeared
    /// meanwhile stays, which no exchange's own request allows. Without a list of the whole account
    /// (`Venue::lists_whole_account`) nothing is sent.
    CancelLeftOrders,
    /// `CancelAccountOrders` only where the exchange has a request for it. Elsewhere nothing is sent:
    /// for a nuke that still has positions to close, and looks at the list once they are.
    CancelAccountAtOnce,
    /// `Command::CancelSymbolOrders` without the look at the exchange's own list, for the same nuke
    /// (TEAL-1215).
    CancelKnownOrders { symbol: String },
    /// Lighter: the cached account tier as a JSON string, or `null`.
    FetchAccountTier,
    /// Lighter: switch the account tier (`standard`, `premium` or `plus`).
    SetAccountTier { tier: String },
    /// Venue-reported closed positions as the venue's own JSON rows, newest
    /// window first, for hosts that map them with the venue's TS mappers.
    FetchClosedPositions {
        symbol: Option<String>,
        from_ms: Option<f64>,
        to_ms: Option<f64>,
    },
    /// Generated reported closed-PnL rows; raw journal reads use FetchClosedPositions.
    FetchClosedPnl {
        symbol: Option<String>,
        from_ms: Option<f64>,
        to_ms: Option<f64>,
        account: String,
    },
    /// The venue's raw account balance payload as JSON, or `null` before one
    /// is read, for hosts that expose it as `balance.info`.
    FetchBalanceInfo,
    /// Hyperliquid: set Tealstreet's referral code on an account that has none.
    /// Hosts repeat it while it answers `"pending"`, where `Capabilities::referrer` says so.
    #[cfg(feature = "command-referrer")]
    EnsureReferrer,
}

/// The shared rejection for a venue action the venue does not implement.
const UNSUPPORTED_VENUE_ACTION: &str = "This action is not supported on this venue";
/// Unreadable orders told at once; more are still held stale, just not named again.
const UNREADABLE_ORDERS_TOLD: usize = 32;

/// The `orders.unreadable` event for one working order the venue reports but the SDK can't read.
/// Auto SL and risk checks wait on the account's order list until it ends or reads.
fn unreadable_order_event(id: &str, symbol: &str) -> LogEvent {
    let market = if symbol.is_empty() {
        "an unknown market"
    } else {
        symbol
    };
    LogEvent {
        level: Level::Warn,
        code: log_code::ORDERS_UNREADABLE,
        message: format!(
            "Tealstreet can't read order {id} on {market}, so this account's open orders can't be \
             confirmed. Check that order on the exchange."
        ),
        fields: vec![
            ("orderId", Value::from(id)),
            ("symbol", Value::from(symbol)),
        ],
    }
}
/// A repair on a feed that has carried no data this long reconnects it instead.
/// Venue data-silence windows that a repair should agree with use this value.
#[cfg(feature = "managed-sockets")]
pub const REPAIR_SILENCE_MS: f64 = 30_000.0;
/// The same topic repaired again within this window reconnects its feed.
#[cfg(feature = "managed-sockets")]
const REPEAT_REPAIR_WINDOW_MS: f64 = 10.0 * 60_000.0;
#[cfg(feature = "order-locks")]
const UNCERTAIN_PLACEMENT: &str = "An earlier order hasn’t been confirmed. Check your open orders before placing or editing orders.";
#[cfg(feature = "order-locks")]
fn fence_refusal(message: &str, hold: Option<&str>) -> VenueError {
    match hold {
        Some(hold) => VenueError::new(format!("{message}. {hold}")),
        None => VenueError::new(message),
    }
    .outcome(crate::Outcome::NotSent)
    .cause_code(crate::ErrorCause::OrderFenced)
}

// Each warning and terminal detail owns its existing action; summary guidance is a fallback.
fn command_failure_message(summary: &str, detail: &str) -> String {
    if detail.is_empty() {
        return summary.to_owned();
    }
    let summary =
        if detail.contains("Check your open orders") || detail.contains("Check Open Orders") {
            summary
                .strip_suffix(" Check your open orders before trying again.")
                .or_else(|| summary.strip_suffix(" Check Open Orders"))
                .unwrap_or(summary)
        } else {
            summary
        };
    format!("{summary}\nContext: {detail}")
}

/// Every order of this placement is reduce-only and its venue enforces that
/// (`Capabilities::reduce_only_enforced`, the answer hosts read).
#[cfg(feature = "order-locks")]
fn enforced_close<V: Venue>(venue: &V, store: &Store, command: &Command) -> bool {
    let capabilities = venue.capabilities();
    matches!(command, Command::PlaceOrders { orders, .. } if !orders.is_empty()
        && orders.iter().all(|order| capabilities.reduce_only_enforced(store, order)))
}

/// `command` moves, in place, a stop or take profit that only closes, is no larger after it,
/// and is none of the unconfirmed orders (TEAL-1409).
#[cfg(feature = "order-locks")]
fn closing_stop_move<V: Venue>(
    venue: &V,
    store: &Store,
    locks: &crate::order_locks::OrderLocks,
    command: &Command,
) -> bool {
    let Command::AmendOrder { amount, .. } = command else {
        return false;
    };
    let Some(order) = locks.stop_apart(command, store) else {
        return false;
    };
    order.reduce_only
        && order.filled == 0.0
        && (store.market(&order.symbol)).is_some_and(|market| market.is_spot != Some(true))
        && amount.is_none_or(|amount| amount > 0.0 && amount <= order.amount)
        && venue.moves_stop_in_place(
            store,
            order,
            amount.filter(|amount| *amount != order.amount),
        )
}

/// Why the fence refuses `command`. A stop known to be another order says it still stands, and
/// that a new one can be added where the fence lets one through.
#[cfg(feature = "order-locks")]
fn uncertain_placement<V: Venue>(
    venue: &V,
    store: &Store,
    locks: &crate::order_locks::OrderLocks,
    command: &Command,
) -> String {
    let Some(order) = locks.stop_apart(command, store) else {
        return UNCERTAIN_PLACEMENT.into();
    };
    let adds = venue
        .capabilities()
        .plain_closes_enforced(store, &order.symbol);
    kept_stop(order.kind, adds)
}

/// `adds`: a new one can be placed meanwhile.
#[cfg(feature = "order-locks")]
fn kept_stop(kind: crate::model::OrderType, adds: bool) -> String {
    let what = match kind {
        crate::model::OrderType::TakeProfit => "take profit",
        _ => "stop",
    };
    let add = if adds {
        format!(" You can add a new {what}, then cancel the old one.")
    } else {
        String::new()
    };
    format!(
        "Your {what} wasn’t moved, because another order on this coin is still being confirmed. The old {what} is still active.{add}"
    )
}

/// The command and reason when a venue's option record refuses it before I/O.
fn option_refusal(
    options: &crate::capabilities::OptionCapabilities,
    store: &Store,
    command: &Command,
) -> Option<(CommandId, &'static str)> {
    match command {
        Command::FetchOptionChain { command, .. } | Command::FetchOptionChains { command, .. }
            if !options.chain =>
        {
            Some((*command, "publish no option chain"))
        }
        Command::FetchAccountGreeks { command }
            if options.account_greeks != crate::capabilities::OptionGreeksSource::Venue =>
        {
            Some((*command, "report no account greeks"))
        }
        #[cfg(any(test, feature = "product-semantics"))]
        Command::PlaceOrders { command, orders } => orders
            .iter()
            .filter(|order| store.is_option_market(&order.symbol))
            .find_map(|order| options.order_refusal(order))
            .map(|reason| (*command, reason)),
        _ => {
            let _ = store;
            None
        }
    }
}

pub fn unsupported_venue_action<P>(cx: &mut Cx<'_, P>, command: CommandId) {
    cx.fail(command, UNSUPPORTED_VENUE_ACTION);
}

/// One live public stream, named the way hosts subscribe to it.
#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum SubscriptionTopic {
    Candles { symbol: String, interval: Interval },
    OrderBook { symbol: String },
}

impl std::fmt::Display for SubscriptionTopic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Candles { symbol, interval } => write!(f, "candles {symbol} {interval}"),
            Self::OrderBook { symbol } => write!(f, "order book {symbol}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    FetchOptionChain {
        command: CommandId,
        query: crate::model::OptionChainQuery,
    },
    /// Every option chain the catalogue lists, each with its expiries.
    FetchOptionChains {
        command: CommandId,
    },
    FetchAccountGreeks {
        command: CommandId,
    },
    SetTickerSymbols {
        symbols: Vec<String>,
    },
    /// Counts ticker deliveries for these symbols alone (`section::TICKER_RECEIPTS`).
    SetTickerReceipts {
        symbols: Vec<String>,
    },
    /// Which non-option tickers stream (TEAL-943); reaches `Venue::on_ticker_interest`.
    SetTickerInterest {
        interest: TickerInterest,
    },
    /// The account's builder rate, for jobs that have not decided theirs yet
    /// (TEAL-758); reaches `Venue::on_builder_fee`.
    SetBuilderFee {
        fee: BuilderFee,
    },
    SubscribeOrderBook {
        symbol: String,
    },
    UnsubscribeOrderBook {
        symbol: String,
    },
    SubscribeCandles {
        symbol: String,
        interval: Interval,
    },
    UnsubscribeCandles {
        symbol: String,
        interval: Interval,
    },
    /// Re-send the venue's native subscribe for one live topic without
    /// changing subscription intent; replyless, like the subscribe commands.
    RepairSubscription(SubscriptionTopic),
    PlaceOrders {
        command: CommandId,
        orders: Vec<PlaceOrderOpts>,
    },
    /// Orders of which at least one has a size in coins or dollars. The engine turns it into
    /// `PlaceOrders` before anything else reads it (TEAL-1400).
    PlaceSizedOrders {
        command: CommandId,
        orders: Vec<crate::order_size::SizedOrder>,
    },
    /// A resting order's new total size, fills included, and optionally its price. The engine
    /// turns it into the venue's own amend the same way.
    AmendOrderSize {
        command: CommandId,
        id: String,
        symbol: String,
        size: crate::order_size::OrderSize,
        price: Option<f64>,
    },
    CancelOrders {
        command: CommandId,
        ids: Vec<String>,
    },
    /// The trader's own "cancel anyway" after [`crate::error::CANCEL_HELD`]: no stop is placed
    /// for what has filled. Any other venue reads it as `CancelOrders` (TEAL-1267).
    CancelOrdersWithoutStop {
        command: CommandId,
        ids: Vec<String>,
    },
    /// Gives the filled part of a resting entry a stop of its own, or takes those stops back once
    /// the entry's own works. Safe to repeat; only where
    /// `attached_stop_starts_when_whole` (TEAL-1292).
    CoverFilledPart {
        command: CommandId,
        id: String,
    },
    /// Cancel using caller-supplied routing context before Store sees the order.
    CancelOrdersWithSymbols {
        command: CommandId,
        orders: Vec<CancelOrderRef>,
        /// Set only by an algo naming orders it placed, so each symbol is proven: a venue
        /// may cancel an id it holds no row for on that symbol. The wire never sets it (TEAL-23).
        own_orders: bool,
    },
    /// Change an open order's price or amount.
    AmendOrder {
        command: CommandId,
        id: String,
        price: Option<f64>,
        amount: Option<f64>,
    },
    AmendOrderWithSymbol {
        command: CommandId,
        id: String,
        symbol: String,
        price: Option<f64>,
        amount: Option<f64>,
    },
    CancelSymbolOrders {
        command: CommandId,
        symbol: String,
    },
    /// A row from this account's UI, used only by the frame-fed manual writer.
    CancelVisibleOrder {
        command: CommandId,
        order: Box<crate::model::Order>,
    },
    SetLeverage {
        command: CommandId,
        symbol: String,
        leverage: f64,
        side: Option<PositionSide>,
    },
    SetMarginType {
        command: CommandId,
        symbol: String,
        isolated: bool,
    },
    SetPositionMode {
        command: CommandId,
        hedged: bool,
        symbol: Option<String>,
    },
    FetchStpMode {
        command: CommandId,
    },
    FetchAccount {
        command: CommandId,
    },
    FetchOrderBook {
        command: CommandId,
        symbol: String,
        limit: Option<u32>,
    },
    SetStpMode {
        command: CommandId,
        mode: crate::model::StpMode,
    },
    /// A venue-specific action; the engine rejects it unless the venue implements
    /// `Venue::on_venue_action`, so venue `on_command` matches never see it.
    Venue {
        command: CommandId,
        action: VenueAction,
    },
    /// Refresh account-specific leverage rails and margin mode for a symbol.
    FetchLeverage {
        command: CommandId,
        symbol: String,
    },
    /// Refresh the venue/account's maximum leverage without assuming flat leverage.
    FetchMaxLeverage {
        command: CommandId,
        symbol: String,
    },
    /// A rare request/response read (history, income, trades); the result is
    /// JSON in [`Notice::CommandDone`] and never enters the frame.
    Query {
        command: CommandId,
        query: Query,
    },
    FetchCandles {
        command: CommandId,
        symbol: String,
        interval: Interval,
        limit: Option<u32>,
        from_ms: Option<f64>,
        to_ms: Option<f64>,
    },
}

impl Command {
    /// The logical intent a write under this command serves. Venue actions
    /// classify conservatively as placements.
    pub(crate) fn write_intent(&self) -> crate::classify::Intent {
        use crate::classify::Intent;
        match self {
            Self::PlaceOrders { .. } | Self::PlaceSizedOrders { .. } => Intent::Place,
            Self::CancelOrders { .. }
            | Self::CancelOrdersWithoutStop { .. }
            | Self::CoverFilledPart { .. }
            | Self::CancelOrdersWithSymbols { .. }
            | Self::CancelVisibleOrder { .. }
            | Self::CancelSymbolOrders { .. }
            | Self::Venue {
                action:
                    VenueAction::CancelAccountOrders
                    | VenueAction::CancelAccountAtOnce
                    | VenueAction::CancelLeftOrders
                    | VenueAction::CancelKnownOrders { .. },
                ..
            } => Intent::Cancel,
            Self::AmendOrder { .. }
            | Self::AmendOrderSize { .. }
            | Self::AmendOrderWithSymbol { .. } => Intent::Amend,
            Self::SetLeverage { .. }
            | Self::SetMarginType { .. }
            | Self::SetPositionMode { .. }
            | Self::SetStpMode { .. } => Intent::Setting,
            #[cfg(feature = "command-referrer")]
            Self::Venue {
                action: VenueAction::EnsureReferrer,
                ..
            } => Intent::Setting,
            Self::Venue { .. } => Intent::Place,
            Self::FetchOptionChain { .. }
            | Self::FetchOptionChains { .. }
            | Self::FetchAccountGreeks { .. }
            | Self::SetTickerSymbols { .. }
            | Self::SetTickerReceipts { .. }
            | Self::SetTickerInterest { .. }
            | Self::SetBuilderFee { .. }
            | Self::SubscribeOrderBook { .. }
            | Self::UnsubscribeOrderBook { .. }
            | Self::SubscribeCandles { .. }
            | Self::UnsubscribeCandles { .. }
            | Self::RepairSubscription(_)
            | Self::FetchStpMode { .. }
            | Self::FetchAccount { .. }
            | Self::FetchOrderBook { .. }
            | Self::FetchLeverage { .. }
            | Self::FetchMaxLeverage { .. }
            | Self::Query { .. }
            | Self::FetchCandles { .. } => Intent::Read,
        }
    }

    pub fn completion_id(&self) -> Option<CommandId> {
        match self {
            Self::PlaceOrders { command, .. }
            | Self::PlaceSizedOrders { command, .. }
            | Self::AmendOrderSize { command, .. }
            | Self::AmendOrderWithSymbol { command, .. }
            | Self::AmendOrder { command, .. }
            | Self::CancelOrders { command, .. }
            | Self::CancelOrdersWithoutStop { command, .. }
            | Self::CoverFilledPart { command, .. }
            | Self::CancelOrdersWithSymbols { command, .. }
            | Self::CancelVisibleOrder { command, .. }
            | Self::CancelSymbolOrders { command, .. }
            | Self::SetLeverage { command, .. }
            | Self::SetMarginType { command, .. }
            | Self::SetPositionMode { command, .. }
            | Self::SetStpMode { command, .. }
            | Self::FetchStpMode { command }
            | Self::FetchAccount { command }
            | Self::FetchOrderBook { command, .. }
            | Self::FetchLeverage { command, .. }
            | Self::FetchMaxLeverage { command, .. }
            | Self::Query { command, .. }
            | Self::FetchCandles { command, .. }
            | Self::FetchOptionChain { command, .. }
            | Self::FetchOptionChains { command }
            | Self::FetchAccountGreeks { command }
            | Self::Venue { command, .. } => Some(*command),
            _ => None,
        }
    }
}

#[cfg(test)]
mod command_intent_tests {
    use super::Command;
    use crate::classify::Intent;

    #[test]
    fn fetching_leverage_is_a_read() {
        let command = Command::FetchLeverage {
            command: 1,
            symbol: "BTCUSDT".into(),
        };
        assert_eq!(command.write_intent(), Intent::Read);
    }

    #[test]
    fn changing_margin_type_is_a_setting_write() {
        let command = Command::SetMarginType {
            command: 1,
            symbol: "BTCUSDT".into(),
            isolated: true,
        };
        assert_eq!(command.write_intent(), Intent::Setting);
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Query {
    /// Resolve an uncertain placement using the venue-native client ID.
    OrderByClientId {
        symbol: String,
        client_order_id: String,
    },
    /// The account's own executions.
    Fills {
        symbol: Option<String>,
        /// One venue order id. Hyperliquid also takes several joined by commas, one read for all.
        order_id: Option<String>,
        from_ms: Option<f64>,
        to_ms: Option<f64>,
        limit: Option<u32>,
    },
    /// Closed and canceled orders.
    OrderHistory {
        symbol: Option<String>,
        from_ms: Option<f64>,
        to_ms: Option<f64>,
        limit: Option<u32>,
    },
    /// Realized PnL, funding and commission ledger rows.
    Income {
        symbol: Option<String>,
        kind: Option<String>,
        from_ms: Option<f64>,
        to_ms: Option<f64>,
        limit: Option<u32>,
    },
    PublicTrades {
        symbol: String,
        limit: Option<u32>,
    },
}

/// An HTTP response as the host received it.
#[derive(Clone, Copy)]
pub struct Response<'a> {
    pub status: u16,
    /// Raw `name: value` lines separated by `\n`; names in any case.
    pub headers: &'a str,
    pub body: &'a str,
}

impl std::fmt::Debug for Response<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Response")
            .field("status", &self.status)
            .finish_non_exhaustive()
    }
}

impl<'a> Response<'a> {
    pub fn header(&self, name: &str) -> Option<&'a str> {
        self.headers.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.trim().eq_ignore_ascii_case(name).then(|| value.trim())
        })
    }
}

pub enum Event<'a> {
    /// Host issuance scheduling, before a background read owns an HTTP context.
    BackgroundReadAdmission {
        token: u32,
        expires_at: f64,
    },
    /// Host polling policy: a factor on each poll's own cadence (resolved SDK
    /// tick over its metadata tick); infinity pauses optional venue polling.
    PollScaleChanged {
        scale: f64,
    },
    /// Host's absolute bound on slowed polls (its resolved tick); `None` lifts it.
    PollCeilingChanged {
        ceiling_ms: Option<f64>,
    },
    /// The network came back: sockets waiting out backoff redial now.
    NetworkRestored,
    /// Explicit user reconnect retries terminal relay routes; automatic recovery does not.
    ReconnectRoutes,
    WsOpened {
        socket: SocketId,
    },
    WsBinary {
        socket: SocketId,
        data: &'a [u8],
    },
    WsMessage {
        socket: SocketId,
        text: &'a str,
    },
    WsClosed {
        socket: SocketId,
        code: u16,
    },
    /// Host-only: a `reject_route` connect had no route left, so nothing was
    /// dialled. It is that socket's only terminal; no open or close follows.
    WsRouteExhausted {
        socket: SocketId,
    },
    /// A complete response.
    HttpResponse {
        request: RequestId,
        response: Response<'a>,
    },
    /// A response delivered in parts: start, any number of chunks, end.
    HttpStart {
        request: RequestId,
        status: u16,
        headers: &'a str,
    },
    HttpChunk {
        request: RequestId,
        data: &'a [u8],
    },
    HttpEnd {
        request: RequestId,
    },
    HttpFailed {
        request: RequestId,
        error: &'a str,
    },
    Signed {
        attempt: RequestId,
        result: Result<crate::signing::SignResult, crate::signing::SignError>,
    },
    TimerFired {
        timer: TimerId,
    },
    Command(Command),
}

impl std::fmt::Debug for Event<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Events include authenticated payloads and headers.
        f.debug_struct("Event")
            .field("kind", &std::mem::discriminant(self))
            .finish_non_exhaustive()
    }
}

#[path = "request_context_entry.rs"]
mod command_entry;

#[cfg(test)]
#[path = "request_context_entry_tests.rs"]
mod command_entry_tests;
#[cfg(test)]
#[path = "command_wait_tests.rs"]
mod command_wait_tests;
#[cfg(all(test, feature = "order-locks"))]
#[path = "order_lock_capacity_tests.rs"]
mod order_lock_capacity_tests;
#[cfg(test)]
#[path = "pending_drop_tests.rs"]
mod pending_drop_tests;
#[cfg(test)]
#[path = "read_root_expiry_tests.rs"]
mod read_root_expiry_tests;
#[cfg(all(test, feature = "release-domains"))]
#[path = "release_domain_tests.rs"]
mod release_domain_tests;

/// What a venue may do while handling an event.
pub struct Cx<'a, P> {
    pub now: f64,
    pub store: &'a mut Store,
    io: &'a mut Io<P>,
}

/// A response arriving in parts.
struct Incoming {
    status: u16,
    headers: String,
    /// Splits a streamed array out of a successful body.
    splitter: Option<ArraySplitter>,
    /// Everything not streamed: error bodies and unstreamed requests. A
    /// streamed body's envelope is kept by its splitter.
    body: Vec<u8>,
}

/// How much of a streamed envelope is quoted to report a response without its array.
const STREAM_PREVIEW_BYTES: usize = 512;

const REFUSED_KEY_POLL_MS: f64 = 300_000.;

struct PollTimer {
    logical: TimerId,
    default_interval_ms: f64,
    bounds: PollTimerBounds,
    physical: Option<TimerId>,
}

#[derive(Clone, Copy)]
struct ReadAuth {
    credential: CredentialSlot,
    scope: AccountReadScope,
}

#[cfg(not(target_arch = "wasm32"))]
#[path = "native_http_budget.rs"]
mod native_http_budget;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct TimerContext {
    #[cfg(not(target_arch = "wasm32"))]
    budget_write_owned: bool,
}

struct PendingHttp<P> {
    #[cfg(not(target_arch = "wasm32"))]
    budget_write_owned: bool,
    /// When it was made, for a venue whose reads carry no `OrderReadMark`.
    #[cfg(not(feature = "order-locks"))]
    asked: f64,
    startup: crate::startup::Sections,
    value: P,
    auth: Option<ReadAuth>,
}

#[path = "read_root_expiry.rs"]
mod read_root_expiry;
#[cfg(feature = "release-domains")]
#[path = "release_domain.rs"]
mod release_domain;
#[cfg(feature = "repair-mutations")]
#[path = "repair_core.rs"]
mod repair_core;
#[path = "request_context_registry.rs"]
mod request_context_registry;

#[path = "http_lifecycle.rs"]
mod http_lifecycle;

#[path = "execution_cx.rs"]
mod execution_cx;

#[cfg(test)]
#[path = "execution_cx_tests.rs"]
mod execution_cx_tests;
pub use command_entry::{CommandWait, DEFAULT_COMMAND_WAIT_MS, MAX_COMMAND_WAIT_MS};
pub use execution_cx::{ExecutionHandle, Joined, Window};
pub use http_lifecycle::{
    WebSocketCommit, WebSocketHandoff, WebSocketWrite, WebSocketWriteBinding,
};

/// A delivered response whose bytes the engine cannot hand to a codec. The
/// venue answered, so this is never transport loss.
fn malformed_body(message: &str) -> VenueError {
    VenueError::new(message).kind(ErrorKind::Internal)
}

fn observe_account_auth<V: Venue>(
    venue: &V,
    pending: &PendingHttp<V::Pending>,
    response: &Response<'_>,
    expected_list_present: bool,
    now: f64,
    store: &Store,
    actions: &mut Vec<Action>,
) {
    let Some(auth) = pending.auth else { return };
    let Some(outcome) = venue.account_auth_outcome(&pending.value, response, now, store) else {
        return;
    };
    if outcome == AuthOutcome::Accepted && !expected_list_present {
        return;
    }
    actions.push(Action::Notice(Notice::AccountAuth {
        credential: auth.credential,
        scope: auth.scope,
        outcome,
    }));
}

/// Host poll policy and the registered polls. Deliberately not generic over a
/// venue's pending type: every venue in a bundle shares this one copy.
#[derive(Default)]
struct Polls {
    scale: Option<f64>,
    ceiling_ms: Option<f64>,
    /// A key refused at start: polls cannot succeed, so they keep this distance.
    refused_floor_ms: f64,
    /// A venue registers only a few polls, kept in registration order.
    entries: Vec<PollTimer>,
}

/// The engine timer state a poll change writes to.
struct TimerSink<'a> {
    next_id: &'a mut crate::resource_ids::ResourceIds,
    timers: &'a mut crate::IdMap<TimerId, TimerContext>,
    actions: &'a mut Vec<Action>,
}

fn next_engine_id(next_id: &mut crate::resource_ids::ResourceIds) -> u64 {
    next_id.next_or_fatal()
}

#[cfg(test)]
mod resource_identity_regressions {
    use super::*;

    #[test]
    fn physical_engine_allocation_crosses_u32_without_wrapping() {
        let mut next = crate::resource_ids::ResourceIds::starting_at(u64::from(u32::MAX));
        assert_eq!(next_engine_id(&mut next), u64::from(u32::MAX));
        assert_eq!(next_engine_id(&mut next), 1_u64 << 32);
        assert_eq!(next_engine_id(&mut next), (1_u64 << 32) + 1);
    }

    #[test]
    fn later_allocations_never_reissue_a_retired_socket_identity() {
        let retired = SocketId(1);
        let mut next = crate::resource_ids::ResourceIds::starting_at(u64::from(u32::MAX - 3));
        let later: Vec<_> = (0..32)
            .map(|_| SocketId(next_engine_id(&mut next)))
            .collect();
        assert!(
            !later.contains(&retired),
            "retired socket identity was reissued"
        );
        assert!(later.windows(2).all(|pair| pair[0].0 < pair[1].0));
    }

    #[derive(Default)]
    struct Probe {
        socket: Option<SocketId>,
        received: usize,
        exhaust: bool,
        catch_sign_failure: bool,
        caught: bool,
    }
    struct Refused;
    impl crate::SignStep for Refused {
        fn prepare(
            &mut self,
            _: &mut Action,
            _: &crate::DispatchContext<'_>,
        ) -> Result<crate::signing::SignRequest, crate::signing::SignError> {
            Err(crate::signing::SignError::Refused)
        }
        fn apply(
            &mut self,
            _: &mut Action,
            _: &crate::signing::SignResult,
        ) -> Result<(), crate::signing::SignError> {
            unreachable!()
        }
        fn freshness_ms(&self) -> f64 {
            1_000.
        }
    }
    impl Venue for Probe {
        type Pending = ();
        fn start(&mut self, cx: &mut Cx<'_, ()>) {
            if self.catch_sign_failure {
                let request = cx.request(
                    Method::Get,
                    "https://venue.test/read".into(),
                    vec![],
                    None,
                    (),
                );
                cx.sign_http(request, Box::new(Refused));
                return;
            }
            self.socket = Some(cx.connect("wss://venue.test/private".to_owned()));
            if self.exhaust {
                cx.set_timer(1.);
            }
        }
        fn on_open(&mut self, _: &mut Cx<'_, ()>, _: SocketId) {}
        fn on_close(&mut self, _: &mut Cx<'_, ()>, _: SocketId, _: u16) {}
        fn on_message(&mut self, _: &mut Cx<'_, ()>, socket: SocketId, _: &str) {
            if self.socket == Some(socket) {
                self.received += 1;
            }
        }
        fn on_timer(&mut self, _: &mut Cx<'_, ()>, _: TimerId) {}
        fn on_response(&mut self, _: &mut Cx<'_, ()>, _: (), _: Response<'_>) {}
        fn on_request_failed(&mut self, _: &mut Cx<'_, ()>, _: (), _: &str) {}
        fn on_sign_error(&mut self, cx: &mut Cx<'_, ()>, _: (), _: VenueError) {
            use std::panic::{AssertUnwindSafe, catch_unwind};
            cx.request(
                Method::Get,
                "https://venue.test/recover".into(),
                vec![],
                None,
                (),
            );
            self.caught = catch_unwind(AssertUnwindSafe(|| cx.set_timer(1.))).is_err();
        }
        fn on_command(&mut self, _: &mut Cx<'_, ()>, _: Command) {}
        fn book(&self, _: &str) -> Option<&Book> {
            None
        }
        fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
            Box::new(std::iter::empty())
        }
    }

    #[test]
    fn retired_socket_ingress_cannot_alias_after_crossing_old_counter_boundary() {
        let mut engine = crate::test_support::seeded_engine(Probe::default());
        engine.start(0.);
        let retired = engine.venue.socket.unwrap();
        engine.drain_actions().for_each(drop);
        // Simulate the long-lived allocation count without a load test.
        engine.io.core.next_id =
            crate::resource_ids::ResourceIds::starting_at(u64::from(u32::MAX - 3));
        let mut cx = Cx {
            now: 1.,
            store: &mut engine.store,
            io: &mut engine.io,
        };
        cx.close(retired);
        for _ in 0..4 {
            cx.set_timer(1.);
        }
        engine.venue.socket = Some(cx.connect("wss://venue.test/private".to_owned()));
        assert_ne!(engine.venue.socket, Some(retired));
        engine.handle(
            2.,
            Event::WsMessage {
                socket: retired,
                text: "old",
            },
        );
        assert_eq!(engine.venue.received, 0);
        engine.handle(
            2.,
            Event::WsMessage {
                socket: engine.venue.socket.unwrap(),
                text: "new",
            },
        );
        assert_eq!(engine.venue.received, 1);
    }

    #[test]
    fn fatal_legacy_exhaustion_prevents_partial_callback_actions_from_draining() {
        use std::panic::{AssertUnwindSafe, catch_unwind};
        let mut engine = crate::test_support::seeded_engine(Probe {
            exhaust: true,
            ..Probe::default()
        });
        engine.io.core.next_id = crate::resource_ids::ResourceIds::with_ceiling(1);
        assert!(catch_unwind(AssertUnwindSafe(|| engine.start(0.))).is_err());
        assert!(engine.failed());
        assert!(
            !engine.io.core.actions.is_empty(),
            "callback queued an action before exhaustion"
        );
        assert!(
            catch_unwind(AssertUnwindSafe(|| {
                engine.drain_actions().for_each(drop);
            }))
            .is_err()
        );
        assert!(
            catch_unwind(AssertUnwindSafe(|| engine.handle(
                1.,
                Event::WsMessage {
                    socket: SocketId(1),
                    text: "stale"
                }
            )))
            .is_err()
        );
        assert_eq!(engine.venue.received, 0);
    }

    #[test]
    fn finite_poll_reserves_logical_and_physical_ids_before_registration() {
        use crate::resource_ids::{MAX_RESOURCE_ID, ResourceIds};
        use std::panic::{AssertUnwindSafe, catch_unwind};
        let mut polls = Polls::default();
        let mut ids = ResourceIds::starting_at(MAX_RESOURCE_ID);
        let mut timers = crate::IdMap::default();
        let mut actions = Vec::new();
        let mut sink = TimerSink {
            next_id: &mut ids,
            timers: &mut timers,
            actions: &mut actions,
        };
        assert!(
            catch_unwind(AssertUnwindSafe(|| polls.register(
                0.,
                1_000.,
                PollTimerBounds::default(),
                &mut sink
            )))
            .is_err()
        );
        assert!(polls.entries.is_empty());
        assert!(timers.is_empty() && actions.is_empty());
        assert!(ids.failed());
    }

    #[test]
    fn paused_poll_uses_only_its_last_available_logical_id() {
        use crate::resource_ids::{MAX_RESOURCE_ID, ResourceIds};
        let mut polls = Polls {
            scale: Some(f64::INFINITY),
            ..Polls::default()
        };
        let mut ids = ResourceIds::starting_at(MAX_RESOURCE_ID);
        let mut timers = crate::IdMap::default();
        let mut actions = Vec::new();
        let mut sink = TimerSink {
            next_id: &mut ids,
            timers: &mut timers,
            actions: &mut actions,
        };
        assert_eq!(
            polls.register(0., 1_000., PollTimerBounds::default(), &mut sink),
            TimerId(MAX_RESOURCE_ID)
        );
        assert_eq!(polls.entries.len(), 1);
        assert!(timers.is_empty() && actions.is_empty());
        assert!(!ids.failed());
        assert!(!ids.available(1));
    }

    fn assert_unsafe_batch_retires(unsafe_action: Action) {
        use std::panic::{AssertUnwindSafe, catch_unwind};
        let mut engine = crate::test_support::seeded_engine(Probe::default());
        // A valid first packet must not escape before the unsafe later action.
        engine.io.core.actions.push(Action::Http(HttpRequest {
            id: RequestId(4),
            method: Method::Get,
            route: None,
            timeout_ms: None,
            url: "https://venue.test/read".into(),
            headers: vec![],
            signer_headers: vec![],
            body: None,
        }));
        engine.io.core.actions.push(unsafe_action);
        let mut exposed = 0;
        assert!(
            catch_unwind(AssertUnwindSafe(|| {
                for _ in engine.drain_actions() {
                    exposed += 1;
                }
            }))
            .is_err()
        );
        assert_eq!(
            exposed, 0,
            "the entire batch must be checked before yielding its first action"
        );
        assert!(
            engine.failed(),
            "unsafe output must use the sticky terminal path"
        );
    }

    #[test]
    fn unsafe_timer_id_retires_whole_batch_before_any_packet_is_exposed() {
        assert_unsafe_batch_retires(Action::SetTimer {
            timer: TimerId(crate::resource_ids::MAX_RESOURCE_ID + 1),
            at_ms: 1.,
        });
    }

    #[test]
    fn unsafe_held_outbound_id_is_validated_before_dispatch_can_discard_it() {
        assert_unsafe_batch_retires(Action::SignedOutbound {
            attempt: RequestId(1),
            outbound: Box::new(Action::WsSend {
                socket: SocketId(crate::resource_ids::MAX_RESOURCE_ID + 1),
                text: "".into(),
            }),
        });
    }

    #[test]
    fn unsafe_managed_cancel_signing_id_uses_the_same_terminal_boundary() {
        assert_unsafe_batch_retires(Action::ManagedHttp(Box::new(
            crate::request_context::HttpAction::Cancel {
                preparation: crate::request_context::Preparation::from_wire("p2:1:1:1:0").unwrap(),
                signing: Some(RequestId(crate::resource_ids::MAX_RESOURCE_ID + 1)),
            },
        )));
    }

    #[test]
    fn callback_catching_allocation_panic_cannot_publish_its_normal_return_actions() {
        use crate::resource_ids::{MAX_RESOURCE_ID, ResourceIds};
        use std::panic::{AssertUnwindSafe, catch_unwind};
        let mut engine = crate::test_support::seeded_engine(Probe {
            catch_sign_failure: true,
            ..Probe::default()
        });
        engine.start(0.);
        // A failure callback may queue one valid final request, then catch an
        // exhausted timer allocation itself instead of propagating the panic.
        engine.io.core.next_id = ResourceIds::starting_at(MAX_RESOURCE_ID);
        let mut exposed = 0;
        assert!(
            catch_unwind(AssertUnwindSafe(|| {
                for _ in engine.drain_actions() {
                    exposed += 1;
                }
            }))
            .is_err()
        );
        assert!(
            engine.venue.caught,
            "the callback returned normally after catching exhaustion"
        );
        assert!(engine.failed());
        assert_eq!(exposed, 0);
    }
}

impl TimerSink<'_> {
    fn clear(&mut self, timer: TimerId) {
        if self.timers.remove(&timer).is_some() {
            self.actions.push(Action::ClearTimer { timer });
        }
    }
}

/// A poll's own cadence times the host scale. A slowdown never exceeds the
/// host's absolute ceiling unless the native cadence is already slower.
fn poll_interval_for(default_ms: f64, scale: Option<f64>, ceiling_ms: Option<f64>) -> f64 {
    let scale = scale.unwrap_or(1.);
    // Only an explicit infinite scale or native cadence pauses; a huge finite
    // scale overflowing the product is still finite and takes the cap below.
    if scale == f64::INFINITY || default_ms == f64::INFINITY {
        return f64::INFINITY;
    }
    let interval = (default_ms * scale).min(f64::MAX);
    let interval = match ceiling_ms {
        Some(ceiling) if interval.is_finite() && ceiling.is_finite() => {
            interval.min(default_ms.max(ceiling))
        }
        _ => interval,
    };
    // Host policy cannot flood a venue or overflow a timer; infinity pauses.
    if interval.is_finite() {
        interval.clamp(
            default_ms.min(POLL_POLICY_FLOOR_MS),
            default_ms.max(POLL_POLICY_CAP_MS),
        )
    } else {
        interval
    }
}

impl Polls {
    fn interval(&self, default_ms: f64) -> f64 {
        poll_interval_for(default_ms, self.scale, self.ceiling_ms)
    }

    fn current_interval(&self, logical: TimerId) -> Option<f64> {
        let poll = self.entries.iter().find(|poll| poll.logical == logical)?;
        Some(
            self.interval(poll.default_interval_ms)
                .max(poll.bounds.minimum_interval_ms),
        )
    }

    fn deadline(&self, now: f64, interval: f64, bounds: PollTimerBounds) -> Option<f64> {
        if !interval.is_finite()
            || interval <= 0.
            || !bounds.minimum_interval_ms.is_finite()
            || bounds.minimum_interval_ms < 0.
            || bounds.not_before_ms.is_nan()
        {
            return None;
        }
        let at = (now
            + interval
                .max(bounds.minimum_interval_ms)
                .max(self.refused_floor_ms))
        .max(bounds.not_before_ms);
        at.is_finite().then_some(at)
    }

    fn arm(&mut self, now: f64, index: usize, sink: &mut TimerSink<'_>) {
        let poll = &self.entries[index];
        let Some(at_ms) = self.deadline(now, self.interval(poll.default_interval_ms), poll.bounds)
        else {
            return;
        };
        let physical = TimerId(next_engine_id(sink.next_id));
        self.arm_reserved(index, physical, at_ms, sink);
    }

    fn arm_reserved(
        &mut self,
        index: usize,
        physical: TimerId,
        at_ms: f64,
        sink: &mut TimerSink<'_>,
    ) {
        self.entries[index].physical = Some(physical);
        sink.timers.insert(physical, Default::default());
        sink.actions.push(Action::SetTimer {
            timer: physical,
            at_ms,
        });
    }

    fn register(
        &mut self,
        now: f64,
        default_interval_ms: f64,
        bounds: PollTimerBounds,
        sink: &mut TimerSink<'_>,
    ) -> TimerId {
        let deadline = self.deadline(now, self.interval(default_interval_ms), bounds);
        let ids = sink
            .next_id
            .reserve_or_fatal(if deadline.is_some() { 2 } else { 1 });
        let logical = TimerId(ids.start);
        self.entries.push(PollTimer {
            logical,
            default_interval_ms,
            bounds,
            physical: None,
        });
        if let Some(at_ms) = deadline {
            self.arm_reserved(self.entries.len() - 1, TimerId(ids.start + 1), at_ms, sink);
        }
        logical
    }

    /// Removes a registration; false when `logical` is not a poll.
    fn clear(&mut self, logical: TimerId, sink: &mut TimerSink<'_>) -> bool {
        let Some(index) = self.entries.iter().position(|poll| poll.logical == logical) else {
            return false;
        };
        if let Some(physical) = self.entries.remove(index).physical {
            sink.clear(physical);
        }
        true
    }

    /// A fired physical timer ends its one-shot registration; returns the
    /// logical ID the venue knows.
    fn fired(&mut self, physical: TimerId) -> Option<TimerId> {
        let index = self
            .entries
            .iter()
            .position(|poll| poll.physical == Some(physical))?;
        Some(self.entries.remove(index).logical)
    }

    fn hold_off_refused(&mut self, now: f64, sink: &mut TimerSink<'_>) {
        self.refused_floor_ms = REFUSED_KEY_POLL_MS;
        for index in 0..self.entries.len() {
            if let Some(physical) = self.entries[index].physical.take() {
                sink.clear(physical);
            }
            self.arm(now, index, sink);
        }
    }

    fn set_policy(
        &mut self,
        now: f64,
        scale: Option<f64>,
        ceiling_ms: Option<f64>,
        sink: &mut TimerSink<'_>,
    ) {
        let (old_scale, old_ceiling) = (self.scale, self.ceiling_ms);
        if (old_scale, old_ceiling) == (scale, ceiling_ms) {
            return;
        }
        self.scale = scale;
        self.ceiling_ms = ceiling_ms;
        // Registration order keeps action ordering deterministic.
        for index in 0..self.entries.len() {
            let poll = &self.entries[index];
            let old_interval = poll_interval_for(poll.default_interval_ms, old_scale, old_ceiling);
            let new_interval = poll_interval_for(poll.default_interval_ms, scale, ceiling_ms);
            if old_interval.is_finite()
                && old_interval > 0.
                && new_interval.is_finite()
                && old_interval.max(poll.bounds.minimum_interval_ms)
                    == new_interval.max(poll.bounds.minimum_interval_ms)
            {
                // An equivalent cadence must not postpone an already due poll.
                continue;
            }
            if let Some(physical) = self.entries[index].physical.take() {
                sink.clear(physical);
            }
            self.arm(now, index, sink);
        }
    }
}

#[cfg(feature = "managed-sockets")]
#[path = "engine_socket.rs"]
mod managed_sockets;

/// An engine-held action queue: the undrained queue, or the transient
/// dispatch queue. Its actions may hold a Bearer or signed packet, so the
/// engine wipes what it still holds on drop, unwinding included. A drained
/// action is the host's to dispose of, as signer headers are.
#[cfg(feature = "session-bearer")]
struct Wiping<C>(C)
where
    for<'a> &'a mut C: IntoIterator<Item = &'a mut Action>;

#[cfg(feature = "session-bearer")]
type Actions = Wiping<Vec<Action>>;
/// Without `session-bearer` no queued packet carries a Session Bearer.
#[cfg(not(feature = "session-bearer"))]
type Actions = Vec<Action>;

#[cfg(feature = "session-bearer")]
impl Default for Actions {
    fn default() -> Self {
        Self(Vec::new())
    }
}

#[cfg(feature = "session-bearer")]
impl<C> std::ops::Deref for Wiping<C>
where
    for<'a> &'a mut C: IntoIterator<Item = &'a mut Action>,
{
    type Target = C;
    fn deref(&self) -> &C {
        &self.0
    }
}

#[cfg(feature = "session-bearer")]
impl<C> std::ops::DerefMut for Wiping<C>
where
    for<'a> &'a mut C: IntoIterator<Item = &'a mut Action>,
{
    fn deref_mut(&mut self) -> &mut C {
        &mut self.0
    }
}

#[cfg(feature = "session-bearer")]
impl<C> Drop for Wiping<C>
where
    for<'a> &'a mut C: IntoIterator<Item = &'a mut Action>,
{
    fn drop(&mut self) {
        for action in &mut self.0 {
            crate::signing_dispatch::wipe(action);
        }
    }
}

/// Every Io field that does not name the venue's pending type, so engine
/// code that only touches these can be shared across venues.
/// How long a data source's refresh read may stay out before its slot frees.
#[cfg(feature = "order-locks")]
pub(crate) const ORDERS_REFRESH_DEADLINE_MS: f64 = 30_000.;

/// A data source's frame-fed page asks for fresh orders (`RefreshOrders`;
/// docs/plans/RUST_FRAME_FED_READ_COVER.md §5.2): at most one refresh read in
/// flight, and one pending follow-up for every ask it cannot answer.
#[cfg(feature = "order-locks")]
#[derive(Default)]
struct OrdersRefresh {
    in_flight: Option<RefreshRead>,
    /// New asks are coalesced separately from work that already spent its retry.
    pending: Vec<(u64, Option<Vec<String>>)>,
    retries: Vec<(u64, Option<Vec<String>>, f64)>,
}

/// The refresh read out, and what its landed parts have proved so far.
#[cfg(feature = "order-locks")]
struct RefreshRead {
    /// The epoch its ask opened, its scope, and its deadline.
    epoch: u64,
    scope: Option<Vec<String>>,
    deadline: f64,
    retried: bool,
    /// The account scope keys committed (Bybit's categories): an account
    /// read lands only once every key has.
    keys: Vec<String>,
    mutation_at_first_commit: Option<u64>,
    symbols: Vec<(String, Option<u64>)>,
    /// Symbols a commit refused (the stream changed them after the release);
    /// `refused_all` when a whole scope was refused.
    refused: Vec<String>,
    refused_all: bool,
    unproven: bool,
    /// The earliest send and order-lock epoch among the landed parts: a
    /// complete read is only as new as its oldest part (H3).
    sent: f64,
    released: u64,
}

#[cfg(feature = "order-locks")]
impl RefreshRead {
    fn symbol_covered(&self, symbol: &str, revision: &dyn Fn(Option<&str>) -> u64) -> bool {
        self.symbols
            .iter()
            .any(|(name, commit)| name == symbol && *commit == Some(revision(Some(symbol))))
    }

    fn owed_symbols(&self, revision: &dyn Fn(Option<&str>) -> u64) -> Vec<String> {
        self.scope
            .iter()
            .flatten()
            .filter(|symbol| !self.symbol_covered(symbol, revision))
            .cloned()
            .collect()
    }
}

#[cfg(feature = "order-locks")]
impl OrdersRefresh {
    /// `None` reads the account, so it absorbs any symbol list.
    fn merge(a: Option<Vec<String>>, b: Option<Vec<String>>) -> Option<Vec<String>> {
        let (mut a, b) = (a?, b?);
        for symbol in b {
            if !a.contains(&symbol) {
                a.push(symbol);
            }
        }
        Some(a)
    }

    /// Retry attempted scopes without consuming the allowance of pending asks.
    fn demand(&mut self, epoch: u64, scope: Option<Vec<String>>, not_before: f64) {
        self.retries.push((epoch, scope, not_before));
    }

    fn ask(&mut self, epoch: u64, scope: Option<Vec<String>>) {
        self.pending.retain(|(_, pending)| *pending != scope);
        self.pending.push((epoch, scope));
    }

    fn start(&mut self, now: f64) -> Option<Option<Vec<String>>> {
        if self.in_flight.is_some() {
            return None;
        }
        let mut due = None;
        self.retries.retain_mut(|(epoch, scope, at)| {
            if *at > now {
                return true;
            }
            let scope = scope.take();
            due = Some(match due.take() {
                Some((older, pending)) => ((*epoch).max(older), Self::merge(pending, scope)),
                None => (*epoch, scope),
            });
            false
        });
        let (epoch, scope, retried) = if let Some((epoch, scope)) = due {
            (epoch, scope, true)
        } else {
            let mut ready = None;
            self.pending.retain_mut(|(asked, symbols)| {
                let cooling = |symbol: Option<&str>| {
                    self.retries.iter().any(|(epoch, retry, _)| {
                        *asked <= *epoch
                            && retry.as_ref().is_none_or(|covered| {
                                symbol.is_some_and(|symbol| covered.iter().any(|row| row == symbol))
                            })
                    })
                };
                let eligible = if let Some(symbols) = symbols {
                    let mut eligible = Vec::new();
                    symbols.retain(|symbol| {
                        if cooling(Some(symbol)) {
                            return true;
                        }
                        eligible.push(symbol.clone());
                        false
                    });
                    if eligible.is_empty() {
                        return !symbols.is_empty();
                    }
                    Some(eligible)
                } else {
                    if cooling(None) {
                        return true;
                    }
                    None
                };
                ready = Some(match ready.take() {
                    Some((epoch, pending)) => ((*asked).max(epoch), Self::merge(pending, eligible)),
                    None => (*asked, eligible),
                });
                symbols.as_ref().is_some_and(|symbols| !symbols.is_empty())
            });
            let (epoch, scope) = ready?;
            (epoch, scope, false)
        };
        self.in_flight = Some(RefreshRead {
            epoch,
            scope: scope.clone(),
            deadline: now + ORDERS_REFRESH_DEADLINE_MS,
            retried,
            keys: Vec::new(),
            mutation_at_first_commit: None,
            symbols: Vec::new(),
            refused: Vec::new(),
            refused_all: false,
            unproven: false,
            sent: f64::INFINITY,
            released: u64::MAX,
        });
        Some(scope)
    }

    /// One commit of a read released at `epoch` (and `sent`) landed. Once the
    /// read out has landed whole, it answers every ask opened by its release
    /// but for the symbols it refused: the scope still owed, and when.
    #[inline(never)]
    fn landed(
        &mut self,
        epoch: u64,
        sent: f64,
        scope: crate::order_read_cover::OrderReadScope<'_>,
        refused: Option<&[String]>,
        unproven: &[String],
        revision: &dyn Fn(Option<&str>) -> u64,
    ) -> Option<(Option<Vec<String>>, f64)> {
        use crate::order_read_cover::OrderReadScope;
        let read = self.in_flight.as_mut().filter(|read| read.epoch <= epoch)?;
        if let OrderReadScope::Symbols(symbols) = scope {
            let asked = read.scope.as_ref()?;
            if !symbols
                .iter()
                .any(|symbol| asked.iter().any(|wanted| wanted == symbol))
            {
                return None;
            }
            for &symbol in symbols {
                let accepted = refused.is_some_and(|rows| !rows.iter().any(|row| row == symbol))
                    && !unproven.iter().any(|row| row.is_empty() || row == symbol);
                let revision = accepted.then(|| revision(Some(symbol)));
                if let Some((_, latest)) = read.symbols.iter_mut().find(|(name, _)| name == symbol)
                {
                    *latest = revision;
                } else {
                    read.symbols.push((symbol.to_owned(), revision));
                }
            }
        }
        let account_landed = matches!(scope, OrderReadScope::Account { .. });
        if account_landed {
            let last_mutation = revision(None);
            let first_mutation = *read.mutation_at_first_commit.get_or_insert(last_mutation);
            read.refused_all |= first_mutation != last_mutation || refused.is_none();
            read.unproven |= !unproven.is_empty();
            if let Some(refused) = refused {
                for symbol in refused {
                    if !read.refused.contains(symbol) {
                        read.refused.push(symbol.clone());
                    }
                }
            }
        }
        read.sent = read.sent.min(sent);
        read.released = read.released.min(epoch);
        if let OrderReadScope::Account { key, account: keys } = scope {
            if !read.keys.iter().any(|landed| landed == key) {
                read.keys.push(key.to_owned());
            }
            if !keys
                .iter()
                .all(|key| read.keys.iter().any(|landed| landed == key))
            {
                return None;
            }
        }
        if !account_landed
            && !read.scope.as_ref().is_some_and(|asked| {
                asked
                    .iter()
                    .all(|symbol| read.symbols.iter().any(|(landed, _)| landed == symbol))
            })
        {
            return None;
        }
        let read = self.in_flight.take().expect("checked above");
        let owed = if account_landed {
            (read.unproven || read.refused_all || !read.refused.is_empty())
                .then(|| read.scope.clone())
        } else {
            let symbols = read.owed_symbols(revision);
            (!symbols.is_empty()).then_some(Some(symbols))
        };
        let clean = owed.is_none();
        self.pending.retain_mut(|(asked, pending)| {
            if *asked > read.released {
                return true;
            }
            if account_landed {
                return !clean;
            }
            let Some(symbols) = pending else {
                return true;
            };
            symbols.retain(|symbol| !read.symbol_covered(symbol, revision));
            !symbols.is_empty()
        });
        self.retries.retain_mut(|(epoch, scope, _)| {
            if *epoch > read.released {
                return true;
            }
            if account_landed {
                return !clean;
            }
            let Some(symbols) = scope else {
                return true;
            };
            symbols.retain(|symbol| !read.symbol_covered(symbol, revision));
            !symbols.is_empty()
        });
        if read.retried {
            return None;
        }
        Some((owed?, read.sent + crate::frame_fed::REFRESH_FOLLOW_UP_MS))
    }

    /// A read out past its deadline frees its slot: its asks wait again, to
    /// be re-read once; after that only a new ask starts another.
    fn expire(&mut self, now: f64, revision: &dyn Fn(Option<&str>) -> u64) {
        if self
            .in_flight
            .as_ref()
            .is_none_or(|read| read.deadline > now)
        {
            return;
        }
        let read = self.in_flight.take().expect("checked above");
        if !read.retried {
            let scope = read.scope.as_ref().map(|_| read.owed_symbols(revision));
            if scope.as_ref().is_none_or(|symbols| !symbols.is_empty()) {
                self.demand(read.epoch, scope, f64::NEG_INFINITY);
            }
        }
    }

    /// When the reconcile timer must wake: the read out's deadline, or a
    /// follow-up waiting for its time.
    fn deadline(&self) -> Option<f64> {
        self.in_flight
            .as_ref()
            .map(|read| read.deadline)
            .or_else(|| {
                self.retries
                    .iter()
                    .map(|(.., at)| *at)
                    .filter(|at| at.is_finite())
                    .min_by(f64::total_cmp)
            })
    }
}

struct IoCore {
    websocket_write_host: bool,
    independent_write_plans: bool,
    native_independent_write_plans: bool,
    /// `Venue::fences_command_writes`: no command write of this venue may escape the
    /// command's host authority, so the unguarded write paths refuse (TEAL-872).
    fences_command_writes: bool,
    websocket_write_issuer: u64,
    write_failure_text: Option<fn(&VenueError) -> String>,
    unknown_outcome_telemetry: Option<crate::UnknownOutcomeTelemetry>,
    /// Journal-only Unknowns, published at drain unless their venue reported.
    journal_unknowns: Vec<(CommandId, LogEvent)>,
    /// Commands whose venue emitted `order.outcome_unknown`, pruned at drain.
    venue_unknown_reports: Vec<CommandId>,
    command_failure_summary: fn(&VenueError) -> Option<String>,
    startup_causes: crate::startup_causes::Causes,
    startup_delivery: crate::startup_causes::Delivery,
    #[cfg(feature = "address-nonce")]
    address_setup: address_nonce_setup::AddressNonceSetup,
    nonce_unscheduled: bool,
    #[cfg(feature = "dispatch-nonce")]
    nonce_enabled: bool,
    /// `V::managed_sockets()`, copied by `Engine::new` for registration in `Cx`.
    #[cfg(feature = "managed-sockets")]
    managed_sockets_declared: bool,
    /// `V::http_mutation_barriers()`, copied by `Engine::new` for admission in `Cx`.
    #[cfg(feature = "http-mutation-barriers")]
    mutation_barriers_declared: bool,
    /// `V::http_plans()`, copied by `Engine::new` for Preflight admission in `Cx`.
    #[cfg(feature = "http-plans")]
    http_plans_declared: bool,
    request_contexts: request_context_registry::ContextRegistry,
    http_delivery: Option<request_context_registry::Delivery>,
    #[cfg(not(target_arch = "wasm32"))]
    budget_write_delivery: bool,
    #[cfg(feature = "http-plans")]
    http_history_failure: Option<crate::request_context::Attempt>,
    // Typed cause of the HttpFailed being delivered: Network from the host,
    // Timeout when the engine expires a released request at its deadline.
    http_failure_kind: ErrorKind,
    // Status and headers of the managed write reply being delivered.
    http_write_reply: Option<(u16, String)>,
    #[cfg(feature = "repair-mutations")]
    repairs: repair_core::Repairs,
    // Reconcile reads the engine owes the venue, one per uncertain seal: the
    // symbols (`None` = all) and the earliest time to ask.
    #[cfg(feature = "order-locks")]
    reconcile_due: Vec<(Option<Vec<String>>, f64)>,
    /// An opted-in placement fence re-asks its reconcile read until a fresh read
    /// clears it: the next re-ask and how many have run (bounded backoff).
    #[cfg(feature = "order-locks")]
    fence_reread: Option<(f64, u32)>,
    /// Why a fresh orders read cannot lift a fence, for the refusal to say.
    #[cfg(feature = "order-locks")]
    fence_hold: Option<String>,
    /// The `reconcile_uncertain` call in progress is a backoff re-ask.
    #[cfg(feature = "order-locks")]
    reconcile_reask: bool,
    command_entry: Option<command_entry::Entry>,
    /// Caller waits stamped at each external command receipt.
    command_waits: command_entry::Waits,
    #[cfg(feature = "http-plans")]
    http_plan_ready: Option<crate::request_context::Plan>,
    #[cfg(feature = "http-plans")]
    http_plan_expiring: Option<crate::request_context::Plan>,
    #[cfg(feature = "http-plans")]
    http_preflight_ready: Option<crate::request_context::Preflight>,
    http_owner_poison: bool,
    #[cfg(feature = "http-plans")]
    http_plan_poison: bool,
    managed_http: crate::IdMap<RequestId, http_lifecycle::Managed>,
    /// Managed requests bound to each Session generation's Bearer. At most a
    /// few live Sessions, so a scan beats another map type in every build.
    #[cfg(feature = "session-bearer")]
    bearer_bound: Vec<(u64, Vec<RequestId>)>,
    /// Bound preparations a Session retire fenced, failed after the callback.
    #[cfg(feature = "session-bearer")]
    bearer_fenced: Vec<crate::request_context::Preparation>,
    /// Unreleased Bearer calls parked on (generation, request), in park order.
    #[cfg(feature = "session-bearer")]
    bearer_parked: Vec<(u64, RequestId)>,
    /// Generations whose venue announced a bundle; drained after the callback.
    #[cfg(feature = "session-bearer")]
    bearer_woken: Vec<u64>,
    http_pacing: crate::request_context::SendPacing,
    pub(crate) order_pace: crate::order_pace::OrderPace,
    http_responses: crate::request_context::ReconciliationResponses,
    http_write_revision: u64,
    entropy: Option<crate::entropy::Entropy>,
    #[cfg(feature = "order-locks")]
    order_locks: crate::order_locks::OrderLocks,
    /// Setting commands in flight: a venue may issue its request after the dispatch window,
    /// so the request registry alone cannot say a command was a setting.
    setting_commands: std::collections::HashSet<CommandId>,
    held_openings: crate::held_openings::HeldOpenings,
    untold_sizes: crate::order_size::UntoldSizes,
    /// Writes no user asked for (Hyperliquid's setReferrer): their terminal is silent.
    #[cfg(feature = "command-referrer")]
    background_writes: std::collections::HashSet<CommandId>,
    #[cfg(feature = "order-locks")]
    active_commands: std::collections::HashSet<CommandId>,
    #[cfg(feature = "cancel-split")]
    cancel_splits: crate::cancel_split::Splits,
    /// Symbols (empty: the account) that the commit of this response's order list could not prove.
    #[cfg(feature = "cancel-split")]
    orders_read_short: Vec<String>,
    /// A fixture whose tests are about something else leaves out a cancel-all's look beyond our own
    /// list (`Cx::cancel_all_looks_beyond`).
    #[cfg(any(test, feature = "test-support"))]
    cancel_all_stays_home: bool,
    #[cfg(feature = "order-locks")]
    /// Each order read's order-lock epoch and its release (row sequence, send).
    order_read_tokens: crate::IdMap<RequestId, (u64, crate::order_read_cover::OrderReadMark)>,
    #[cfg(feature = "order-locks")]
    order_response_token: Option<u64>,
    /// The release of the read this response answers, with its epoch: it
    /// authorizes a commit only while `order_response_token` is that epoch.
    #[cfg(feature = "order-locks")]
    order_response_read: Option<(u64, crate::order_read_cover::OrderReadMark)>,
    /// Data source: a frame-fed page's asks for fresh orders.
    #[cfg(feature = "order-locks")]
    orders_refresh: OrdersRefresh,
    /// Frame-fed: a plain Unknown cancel owes a source read even without a fence.
    #[cfg(feature = "order-locks")]
    cancel_refresh: Option<(Option<Vec<String>>, f64)>,
    actions: Actions,
    placement_acks: crate::placement_acks::PlacementAcks,
    #[cfg(feature = "command-cover-filled-part")]
    cover_due: crate::cover_due::CoverDue,
    /// One engine timer for the earliest execution-group deadline.
    execution_timer: Option<(TimerId, f64)>,
    /// Tracked caller-wait Read roots: (deadline, command, generation).
    /// Preallocated to owner capacity so tracking never allocates.
    read_roots: Vec<(f64, CommandId, u64, TimerId)>,
    read_roots_expiring: bool,
    /// The venue's FIFO release domain, its accepted members in order, and
    /// the Bind each non-head member holds.
    #[cfg(feature = "release-domains")]
    release_domain: Option<crate::request_context::ReleaseDomain>,
    #[cfg(feature = "release-domains")]
    domain_queue: std::collections::VecDeque<RequestId>,
    #[cfg(feature = "release-domains")]
    domain_held: Vec<(RequestId, release_domain::Held)>,
    /// Parked WriteAfterReads Preflights bounded by their caller's receipt:
    /// (cap, owner, its timer).
    #[cfg(feature = "write-preflight-wait")]
    write_preflight_waits: Vec<(f64, crate::request_context::Preflight, TimerId)>,
    /// Action capacity right after the sweep's reservation, for tests.
    #[cfg(test)]
    read_root_sweep_capacity: Option<usize>,
    public_feed_policy: PublicFeedPolicy,
    public_feed_watch: PublicFeedWatch,
    private_feed_policy: crate::signing_policy::PrivateFeedPolicy,
    /// A frame-fed engine (`crate::frame_fed`): its account state arrives as
    /// frames from a data source; it opens no socket and makes no account read.
    frame_fed: bool,
    visible_cancel_commands: Vec<CommandId>,
    /// Frame-fed: settings this engine confirmed, kept over the source's frames.
    setting_holds: crate::setting_holds::SettingHolds,
    /// Frame-fed: the source's VENUE_STATE in the frame being applied was
    /// unreadable, and whether that outage has already warned.
    venue_state_unreadable: bool,
    venue_state_warned: bool,
    /// Frame-fed, during `on_frame_ingested`: see `Cx::source_orders_covers`.
    pub(crate) source_orders_covers: Option<crate::ingest::ReadCovers>,
    /// Attempts a Session resume selected with no delivery in this event: the
    /// resume is their issue custody until the outer Plan flush. Reserved at
    /// park, so a resume never allocates.
    #[cfg(feature = "http-plans")]
    session_resumed: Vec<RequestId>,
    signing: crate::signing_dispatch::Dispatch,
    protocol_clock: crate::protocol_clock::ProtocolClock,
    signer: Option<crate::signing::Provider>,
    #[cfg(feature = "nonce-handoff")]
    nonce_handoff_issuer: Option<std::sync::Arc<()>>,
    /// Trusted-construction refs per slot, used only for capability admission.
    identities: crate::signing::Identities,
    /// Algorithms a host-fulfilled (Action::Sign) signer declared at install.
    host_algorithms: Option<Vec<crate::signing::Algorithm>>,
    dispatch_now: f64,
    signing_admission: Vec<(Action, crate::signing::SignError)>,
    signing_latch: SigningLatch,
    streams: crate::IdMap<RequestId, (ArrayAt, ItemCheck)>,
    incoming: crate::IdMap<RequestId, Incoming>,
    timers: crate::IdMap<TimerId, TimerContext>,
    polls: Polls,
    next_id: crate::resource_ids::ResourceIds,
    /// Retained symbol buffers; only the active prefix belongs to the next frame.
    changed_books: Vec<String>,
    changed_books_active: usize,
    candles: Vec<(String, Interval, Candle)>,
    fills: Vec<(Fill, Option<FillFinancials>)>,
    frame: Vec<u8>,
    snapshot: Vec<u8>,
    min_level: Level,
    health: Health,
    sockets: SocketRoles,
    /// One rejection often arrives as an auth-kind failure plus `deactivate`.
    auth_failure_counted: bool,
    /// A refused key already ended this start.
    startup_refused: bool,
    unsupported_route_reported: bool,
    /// Hosts opt in when the account can sign; public-only engines have no account sections.
    account_startup: bool,
    /// Socket reconnects waiting out plain backoff, with no venue-imposed floor.
    socket_backoffs: Vec<TimerId>,
    /// The slot that signed the read being delivered.
    delivered_slot: Option<CredentialSlot>,
    /// Each retried read's latest Error time and digit-normalised text, by call site.
    retried_failures: HashMap<&'static str, (f64, String)>,
    /// Orders last reported by `Cx::order_accepted`, newest last.
    accepted_orders: std::collections::VecDeque<String>,
    /// Working orders reported `orders.unreadable` and not yet cleared: (id, symbol).
    unreadable_orders: Vec<(String, String)>,
    /// More were reported than `UNREADABLE_ORDERS_TOLD`, so `unreadable_orders` misses some.
    unreadable_orders_cut: bool,
    exchange_cancels: crate::exchange_cancel::Reported,
    /// Cancels whose success waits for how an already-gone order ended (TEAL-1262).
    #[cfg(feature = "gone-orders")]
    gone_orders: crate::gone_order::GoneOrders,
    #[cfg(feature = "managed-sockets")]
    socket_driver: crate::socket_driver::Driver,
    #[cfg(feature = "managed-sockets")]
    socket_message: Option<(crate::socket_lifecycle::Epoch, f64)>,
    #[cfg(feature = "managed-sockets")]
    socket_stats_message: Option<(crate::socket_lifecycle::Epoch, f64)>,
    /// Interest keys repaired recently, and when: a second repair soon after reconnects.
    #[cfg(feature = "managed-sockets")]
    repaired: Vec<(String, f64)>,
    #[cfg(feature = "managed-sockets")]
    managed_sockets: bool,
    /// `V::socket_capabilities()`, copied once by `Engine::new` for admission in
    /// `Cx`, which does not know the venue type. Never reassigned.
    #[cfg(feature = "managed-sockets")]
    socket_capabilities: crate::socket_lifecycle::SocketCapabilities,
    #[cfg(feature = "managed-sockets")]
    socket_failed: bool,
    #[cfg(feature = "managed-sockets")]
    socket_effects: std::collections::VecDeque<crate::socket_driver::Effect>,
    #[cfg(feature = "managed-sockets")]
    socket_proposal_bytes: usize,
    #[cfg(feature = "managed-sockets")]
    socket_proposal_next: u64,
    #[cfg(feature = "managed-sockets")]
    socket_after: std::collections::VecDeque<(crate::socket_lifecycle::Epoch, String)>,
    #[cfg(feature = "managed-sockets")]
    socket_continuation_bytes: usize,
}

impl IoCore {
    /// The host answers with `refreshAccountOrders`; `None` is the account. Pushed past the
    /// host's diagnostic log filter, which a control ask must survive.
    fn ask_source_orders(&mut self, symbols: Option<Vec<String>>, message: &str) {
        let named = symbols.map(|s| s.join(",")).unwrap_or_default();
        self.actions.push(Action::Notice(Notice::Event(LogEvent {
            level: Level::Info,
            code: crate::log::code::ORDERS_REFRESH,
            message: message.into(),
            fields: vec![("symbols", Value::Str(named))],
        })));
    }
}

impl IoCore {
    // Keep common completion bookkeeping out of every Engine<V> instance.
    // Managed delivery and legacy failures still return to the venue caller.
    #[inline(never)]
    fn finish_signing(
        &mut self,
        now: f64,
        attempt: RequestId,
        result: Result<crate::signing::SignResult, crate::signing::SignError>,
    ) -> Option<crate::signing_dispatch::Completion> {
        use crate::signing_dispatch::Completion;
        let completion =
            self.signing
                .finish(attempt, now, self.protocol_clock.revision(), result)?;
        if match &completion {
            Completion::Ready(pending, _)
            | Completion::Stale(pending)
            | Completion::NonceStale(pending)
            | Completion::Failed(pending, _) => pending.managed,
        } {
            return Some(completion);
        }
        match completion {
            Completion::Ready(pending, outbound) => {
                if pending.timer.0 != 0 {
                    self.actions.push(Action::ClearTimer {
                        timer: pending.timer,
                    });
                }
                self.signing.ready(attempt, pending);
                self.actions.push(Action::SignedOutbound {
                    attempt,
                    outbound: Box::new(outbound),
                });
            }
            Completion::Stale(mut pending) | Completion::NonceStale(mut pending) => {
                if pending.timer.0 != 0 {
                    self.actions.push(Action::ClearTimer {
                        timer: pending.timer,
                    });
                    pending.timer = TimerId(0);
                }
                // New identity invalidates every late completion from the old attempt.
                let next = self.signing.next_id();
                self.signing.retry(next, pending);
                self.actions.push(Action::Sign {
                    attempt: next,
                    work: crate::signing::SignRequest {
                        receipt: Default::default(),
                        operations: Vec::new(),
                        context: Default::default(),
                    },
                    timeout_ms: 0,
                });
            }
            Completion::Failed(pending, error) => {
                if pending.timer.0 != 0 {
                    self.actions.push(Action::ClearTimer {
                        timer: pending.timer,
                    });
                }
                return Some(Completion::Failed(pending, error));
            }
        }
        None
    }

    /// A trusted local seal, read only under the provider that sealed it.
    fn verified_public_key(
        &self,
        slot: CredentialSlot,
        algorithm: crate::signing::Algorithm,
    ) -> Result<[u8; 32], crate::signing::SignError> {
        let identity = match slot {
            CredentialSlot::Primary => self.identities.primary.as_ref(),
            CredentialSlot::Secondary => self.identities.secondary.as_ref(),
        }
        .ok_or(crate::signing::SignError::MissingKey)?;
        let installed = self
            .signer
            .as_deref()
            .and_then(|signer| signer.incarnation());
        identity.public_key_sealed_by(algorithm, installed)
    }
}

struct Io<P> {
    core: IoCore,
    startup_reads: fn(&P) -> crate::startup::Sections,
    /// Managed close, installed by `Engine::new` only for venues that declare
    /// managed sockets, so other venues never reference the managed retire path.
    #[cfg(feature = "managed-sockets")]
    managed_close: Option<for<'a> fn(&mut Cx<'a, P>, SocketId)>,
    pending: crate::IdMap<RequestId, PendingHttp<P>>,
    session_waits: request_context_registry::session::Waits<P>,
    #[cfg(feature = "managed-sockets")]
    socket_proposals: std::collections::VecDeque<managed_sockets::Proposal<P>>,
    #[cfg(feature = "managed-sockets")]
    socket_continuations: std::collections::VecDeque<managed_sockets::Continuation<P>>,
}

impl Default for IoCore {
    // One caller per venue engine: inline it, so a family pays no extra call or copy.
    #[inline]
    fn default() -> Self {
        Self {
            websocket_write_host: false,
            independent_write_plans: false,
            native_independent_write_plans: false,
            fences_command_writes: false,
            websocket_write_issuer: 0,
            write_failure_text: None,
            unknown_outcome_telemetry: None,
            journal_unknowns: Vec::new(),
            venue_unknown_reports: Vec::new(),
            command_failure_summary: |_| None,
            #[cfg(feature = "address-nonce")]
            address_setup: Default::default(),
            nonce_unscheduled: false,
            #[cfg(feature = "dispatch-nonce")]
            nonce_enabled: false,
            #[cfg(feature = "managed-sockets")]
            managed_sockets_declared: false,
            #[cfg(feature = "http-mutation-barriers")]
            mutation_barriers_declared: false,
            #[cfg(feature = "http-plans")]
            http_plans_declared: true,
            request_contexts: Default::default(),
            http_delivery: None,
            #[cfg(not(target_arch = "wasm32"))]
            budget_write_delivery: false,
            #[cfg(feature = "http-plans")]
            http_history_failure: None,
            startup_causes: Default::default(),
            startup_delivery: Default::default(),
            http_failure_kind: ErrorKind::Network,
            http_write_reply: None,
            #[cfg(feature = "repair-mutations")]
            repairs: Default::default(),
            #[cfg(feature = "order-locks")]
            reconcile_due: Vec::new(),
            #[cfg(feature = "order-locks")]
            fence_reread: None,
            #[cfg(feature = "order-locks")]
            fence_hold: None,
            #[cfg(feature = "order-locks")]
            reconcile_reask: false,
            command_entry: None,
            command_waits: Default::default(),
            #[cfg(feature = "http-plans")]
            http_plan_ready: None,
            #[cfg(feature = "http-plans")]
            http_plan_expiring: None,
            #[cfg(feature = "http-plans")]
            http_preflight_ready: None,
            http_owner_poison: false,
            #[cfg(feature = "http-plans")]
            http_plan_poison: false,
            http_responses: Default::default(),
            http_write_revision: 0,
            managed_http: Default::default(),
            #[cfg(feature = "session-bearer")]
            bearer_bound: Vec::new(),
            #[cfg(feature = "session-bearer")]
            bearer_fenced: Vec::new(),
            #[cfg(feature = "session-bearer")]
            bearer_parked: Vec::new(),
            #[cfg(feature = "session-bearer")]
            bearer_woken: Vec::new(),
            http_pacing: Default::default(),
            order_pace: Default::default(),
            entropy: None,
            #[cfg(feature = "order-locks")]
            order_locks: crate::order_locks::OrderLocks::default(),
            setting_commands: Default::default(),
            held_openings: Default::default(),
            untold_sizes: Default::default(),
            #[cfg(feature = "command-referrer")]
            background_writes: Default::default(),
            #[cfg(feature = "order-locks")]
            active_commands: Default::default(),
            #[cfg(feature = "cancel-split")]
            cancel_splits: Default::default(),
            #[cfg(feature = "cancel-split")]
            orders_read_short: Vec::new(),
            #[cfg(any(test, feature = "test-support"))]
            cancel_all_stays_home: false,
            #[cfg(feature = "order-locks")]
            order_read_tokens: Default::default(),
            #[cfg(feature = "order-locks")]
            order_response_token: None,
            #[cfg(feature = "order-locks")]
            order_response_read: None,
            #[cfg(feature = "order-locks")]
            orders_refresh: OrdersRefresh::default(),
            #[cfg(feature = "order-locks")]
            cancel_refresh: None,
            actions: Actions::default(),
            placement_acks: Default::default(),
            #[cfg(feature = "command-cover-filled-part")]
            cover_due: Default::default(),
            execution_timer: None,
            read_roots: Vec::with_capacity(256),
            #[cfg(feature = "write-preflight-wait")]
            write_preflight_waits: Vec::new(),
            read_roots_expiring: false,
            #[cfg(feature = "release-domains")]
            release_domain: None,
            #[cfg(feature = "release-domains")]
            domain_queue: std::collections::VecDeque::new(),
            #[cfg(feature = "release-domains")]
            domain_held: Vec::new(),
            #[cfg(test)]
            read_root_sweep_capacity: None,
            public_feed_policy: PublicFeedPolicy::Direct,
            public_feed_watch: PublicFeedWatch::default(),
            private_feed_policy: Default::default(),
            frame_fed: false,
            visible_cancel_commands: Vec::new(),
            setting_holds: Default::default(),
            venue_state_unreadable: false,
            venue_state_warned: false,
            source_orders_covers: None,
            #[cfg(feature = "http-plans")]
            session_resumed: Vec::new(),
            signing: Default::default(),
            protocol_clock: Default::default(),
            signer: None,
            #[cfg(feature = "nonce-handoff")]
            nonce_handoff_issuer: None,
            identities: Default::default(),
            host_algorithms: None,
            dispatch_now: 0.,
            signing_admission: Vec::new(),
            signing_latch: SigningLatch::default(),
            streams: Default::default(),
            incoming: Default::default(),
            timers: Default::default(),
            polls: Polls::default(),
            next_id: Default::default(),
            changed_books: Vec::new(),
            changed_books_active: 0,
            candles: Vec::new(),
            fills: Vec::new(),
            frame: Vec::new(),
            snapshot: Vec::new(),
            min_level: Level::Info,
            health: Health::default(),
            sockets: SocketRoles::default(),
            auth_failure_counted: false,
            startup_refused: false,
            unsupported_route_reported: false,
            account_startup: false,
            socket_backoffs: Vec::new(),
            delivered_slot: None,
            retried_failures: HashMap::new(),
            accepted_orders: Default::default(),
            unreadable_orders: Vec::new(),
            unreadable_orders_cut: false,
            exchange_cancels: Default::default(),
            #[cfg(feature = "gone-orders")]
            gone_orders: Default::default(),
            #[cfg(feature = "managed-sockets")]
            socket_driver: Default::default(),
            #[cfg(feature = "managed-sockets")]
            socket_message: None,
            #[cfg(feature = "managed-sockets")]
            socket_stats_message: None,
            #[cfg(feature = "managed-sockets")]
            repaired: Vec::new(),
            #[cfg(feature = "managed-sockets")]
            managed_sockets: false,
            #[cfg(feature = "managed-sockets")]
            socket_capabilities: crate::socket_lifecycle::SocketCapabilities::FULL,
            #[cfg(feature = "managed-sockets")]
            socket_failed: false,
            #[cfg(feature = "managed-sockets")]
            socket_effects: Default::default(),
            #[cfg(feature = "managed-sockets")]
            socket_proposal_bytes: 0,
            #[cfg(feature = "managed-sockets")]
            socket_proposal_next: 0,
            #[cfg(feature = "managed-sockets")]
            socket_after: Default::default(),
            #[cfg(feature = "managed-sockets")]
            socket_continuation_bytes: 0,
        }
    }
}

/// Drops a managed call's pending without naming the venue's type. The drop
/// happens synchronously, at the same point the typed removal did.
trait PendingDiscard {
    fn discard(&mut self, request: RequestId) -> bool;
}

impl<P> PendingDiscard for crate::IdMap<RequestId, PendingHttp<P>> {
    fn discard(&mut self, request: RequestId) -> bool {
        self.remove(&request).is_some()
    }
}

/// The venue-independent view of `Io<P>`. Engine code that needs only this is
/// compiled once, instead of once per venue.
struct CoreIo<'a> {
    core: &'a mut IoCore,
    pending: &'a mut dyn PendingDiscard,
}

/// The venue-independent view of `Cx<P>`; see `CoreIo`.
pub(crate) struct CoreCx<'a> {
    pub(crate) now: f64,
    #[cfg(any(feature = "metadata-freshness", feature = "cancel-split"))]
    store: &'a mut Store,
    io: CoreIo<'a>,
}

impl<P> Io<P> {
    fn startup_issued(&mut self, pending: &P) -> crate::startup::Sections {
        let sections = (self.startup_reads)(pending);
        self.core.startup_causes.started(sections);
        sections
    }

    #[inline]
    fn core_io(&mut self) -> CoreIo<'_> {
        CoreIo {
            core: &mut self.core,
            pending: &mut self.pending,
        }
    }
}

impl<P> Cx<'_, P> {
    #[inline]
    pub(crate) fn core(&mut self) -> CoreCx<'_> {
        CoreCx {
            now: self.now,
            #[cfg(any(feature = "metadata-freshness", feature = "cancel-split"))]
            store: &mut *self.store,
            io: self.io.core_io(),
        }
    }
}

/// The shared-borrow form of `CoreIo`, so venue-independent `&self` checks
/// are compiled once.
struct CoreIoRef<'a> {
    core: &'a IoCore,
}

/// The shared-borrow form of `CoreCx`; see `CoreIoRef`.
struct CoreRef<'a> {
    #[allow(dead_code)]
    now: f64,
    io: CoreIoRef<'a>,
}

impl<P> Io<P> {
    #[inline]
    fn core_ref(&self) -> CoreIoRef<'_> {
        CoreIoRef { core: &self.core }
    }
}

impl<P> Cx<'_, P> {
    /// The public key trusted local setup sealed for `slot`, read only while
    /// the provider that sealed it is the one installed.
    pub fn verified_public_key(
        &self,
        slot: CredentialSlot,
        algorithm: crate::signing::Algorithm,
    ) -> Result<[u8; 32], crate::signing::SignError> {
        self.io.core.verified_public_key(slot, algorithm)
    }
}

#[cfg(feature = "order-locks")]
impl<P> Cx<'_, P> {
    /// The refusal for an edit of a stop or take profit that is not made in place, while another
    /// order on `symbol` is unconfirmed; `adds`: a new one can be placed meanwhile.
    pub fn stop_edit_held(
        &self,
        symbol: &str,
        kind: crate::model::OrderType,
        adds: bool,
    ) -> Option<VenueError> {
        let locks = &self.io.core.order_locks;
        (locks.holds(symbol))
            .then(|| fence_refusal(&kept_stop(kind, adds), self.io.core.fence_hold.as_deref()))
    }
}

impl<P> Cx<'_, P> {
    #[inline]
    fn core_ref(&self) -> CoreRef<'_> {
        CoreRef {
            now: self.now,
            io: self.io.core_ref(),
        }
    }
}

impl CoreIo<'_> {
    #[inline]
    fn core_ref(&self) -> CoreIoRef<'_> {
        CoreIoRef { core: &*self.core }
    }
}

impl CoreCx<'_> {
    #[inline]
    fn core_ref(&self) -> CoreRef<'_> {
        CoreRef {
            now: self.now,
            io: self.io.core_ref(),
        }
    }
}

impl<P> Default for Io<P> {
    fn default() -> Self {
        Self {
            core: IoCore::default(),
            startup_reads: |_| crate::startup::Sections::NONE,
            #[cfg(feature = "managed-sockets")]
            managed_close: None,
            pending: Default::default(),
            session_waits: Default::default(),
            #[cfg(feature = "managed-sockets")]
            socket_proposals: Default::default(),
            #[cfg(feature = "managed-sockets")]
            socket_continuations: Default::default(),
        }
    }
}

/// The delivery that may authorize or forbid a command's completion. A
/// session delivery is no command's, so its callbacks settle like a
/// delivery-less (socket or timer) callback; it does not bind waiters.
fn completion_delivery(
    delivery: &Option<request_context_registry::Delivery>,
) -> Option<&request_context_registry::Delivery> {
    delivery.as_ref().filter(|delivery| {
        !matches!(
            delivery.context.owner(),
            crate::request_context::Owner::Session { .. }
        )
    })
}

impl<P> Io<P> {
    #[cfg(feature = "order-locks")]
    #[inline]
    // Only some feature combinations call this.
    #[cfg_attr(feature = "order-locks", allow(dead_code))]
    fn queue_reconcile(&mut self, symbols: Option<Vec<String>>, at: f64) {
        self.core_io().queue_reconcile(symbols, at)
    }

    fn managed_socket_active(&self) -> bool {
        #[cfg(feature = "managed-sockets")]
        {
            self.core.managed_sockets
        }
        #[cfg(not(feature = "managed-sockets"))]
        {
            false
        }
    }
    #[inline]
    fn next(&mut self) -> u64 {
        self.core_io().next()
    }

    #[inline]
    fn reserve_ids(&mut self, count: u64) -> Option<std::ops::Range<u64>> {
        self.core_io().reserve_ids(count)
    }

    #[inline]
    fn assert_action_safe(&mut self, action: &Action) {
        self.core_io().assert_action_safe(action)
    }

    #[inline]
    fn assert_actions_safe(&mut self) {
        self.core_io().assert_actions_safe()
    }

    /// Splits the poll registry from the timer state it writes to.
    fn polls(&mut self) -> (&mut Polls, TimerSink<'_>) {
        poll_timers(&mut self.core)
    }
}

impl crate::engine::CoreIo<'_> {
    /// Bounded: past the cap, coalesce into one full read that waits for the
    /// latest merged deadline, so no rate or credential wait is cut short.
    #[cfg(feature = "order-locks")]
    #[inline(never)]
    fn queue_reconcile(&mut self, symbols: Option<Vec<String>>, at: f64) {
        const RECONCILE_QUEUE: usize = 64;
        // A seal at a non-finite clock is due at the next drain.
        let at = if at.is_finite() { at } else { 0. };
        if self.core.reconcile_due.len() < RECONCILE_QUEUE {
            self.core.reconcile_due.push((symbols, at));
            return;
        }
        let latest = self
            .core
            .reconcile_due
            .iter()
            .map(|(_, at)| *at)
            .fold(at, f64::max);
        self.core.reconcile_due = vec![(None, latest)];
    }

    fn next(&mut self) -> u64 {
        next_engine_id(&mut self.core.next_id)
    }

    fn reserve_ids(&mut self, count: u64) -> Option<std::ops::Range<u64>> {
        self.core.next_id.reserve(count)
    }

    fn assert_action_safe(&mut self, action: &Action) {
        assert!(
            !self.core.next_id.failed() && !self.core.signing.failed(),
            "engine resource identities exhausted"
        );
        if !crate::resource_ids::action_ids_safe(action) {
            self.core.next_id.invalidate();
        }
    }

    fn assert_actions_safe(&mut self) {
        assert!(
            !self.core.next_id.failed() && !self.core.signing.failed(),
            "engine resource identities exhausted"
        );
        if self
            .core
            .actions
            .iter()
            .any(|a| !crate::resource_ids::action_ids_safe(a))
            || self
                .core
                .signing_admission
                .iter()
                .any(|(a, _)| !crate::resource_ids::action_ids_safe(a))
        {
            self.core.next_id.invalidate();
        }
    }
}

impl<P> Cx<'_, P> {
    #[cfg(not(feature = "managed-sockets"))]
    fn managed_send_allowed(&self, _socket: SocketId) -> bool {
        true
    }
    /// Admission check for a command that releases several signed requests:
    /// every need must be supported before the first release, so a refusal
    /// is a whole-command NotSent rather than a partial effect.
    pub fn can_sign(
        &self,
        slot: CredentialSlot,
        needs: &[crate::signing::Need],
    ) -> Result<(), crate::signing::SignError> {
        use crate::signing::{Capability, KeyUse, SignError};
        let identity = match slot {
            CredentialSlot::Primary => self.io.core.identities.primary.as_ref(),
            CredentialSlot::Secondary => self.io.core.identities.secondary.as_ref(),
        }
        .ok_or(SignError::InvalidRequest)?;
        // A malformed command is InvalidRequest before an absent signing ref is
        // MissingKey, regardless of the order of its needs.
        if needs.iter().any(
            |need| matches!(need.key, KeyUse::Extra(extra) if !identity.extra.contains_key(&extra)),
        ) {
            return Err(SignError::InvalidRequest);
        }
        let keys = needs
            .iter()
            .map(|need| match need.key {
                KeyUse::Signing => identity.signing_ref(),
                KeyUse::Extra(extra) => Ok(&identity.extra[&extra]),
            })
            .collect::<Result<Vec<_>, _>>()?;
        for (need, key) in needs.iter().zip(keys) {
            let capability = match (&self.io.core.signer, &self.io.core.host_algorithms) {
                (Some(signer), _) => signer.can_sign(key, need.algorithm),
                (None, Some(declared)) if declared.contains(&need.algorithm) => {
                    Capability::Supported
                }
                (None, Some(_)) => Capability::Unsupported,
                // No Rust provider means the host fulfils Action::Sign; undeclared is unknown.
                (None, None) => Capability::Unknown,
            };
            if capability != Capability::Supported {
                return Err(SignError::Unsupported);
            }
        }
        Ok(())
    }

    /// The installed provider holds its key in this process and signs inline (a
    /// local or resident key). False for a host- or device-fulfilled signer, whose
    /// signature a person's device would be asked for.
    pub fn signs_locally(&self) -> bool {
        self.io
            .core
            .signer
            .as_ref()
            .is_some_and(|signer| signer.immediate())
    }

    /// Calibrated venue UTC for outbound timestamps, absolute expiry and
    /// time-based nonces. Timers, deadlines and emitted data retain `self.now`.
    pub fn protocol_now(&self) -> f64 {
        self.io.core.protocol_clock.at(self.now)
    }

    /// Integer calibrated Unix milliseconds for outbound protocol fields.
    /// Scheduling time and fractional calibration are unchanged.
    pub fn protocol_stamp_ms(&self) -> f64 {
        crate::time::wire_stamp_ms(self.protocol_now())
    }

    /// Feed a server-time observation captured at this callback's raw host time.
    /// Replaces the per-engine correction; invalid observations preserve it.
    pub fn observe_protocol_time(&mut self, server_ms: f64) -> bool {
        self.io.core.protocol_clock.observe(self.now, server_ms)
    }

    pub fn public_feed_policy(&self) -> PublicFeedPolicy {
        self.io.core.public_feed_policy
    }

    pub fn private_feed_policy(&self) -> crate::signing_policy::PrivateFeedPolicy {
        self.io.core.private_feed_policy
    }

    /// Frame-fed: load only public instrument metadata; no account reads, no
    /// polls, no post-write reads (account state arrives as frames).
    pub fn frame_fed(&self) -> bool {
        self.io.core.frame_fed
    }

    /// Frame-fed, in `on_frame_ingested` for a frame carrying ORDERS: the host
    /// times up to which those orders speak (`ReadCovers::cover`), less the
    /// fence grace: the frame's stamp for every symbol, or, from a source with
    /// read covers, its covers alone. A write sent before a symbol's cover that
    /// its orders do not show never landed.
    pub fn source_orders_covers(&self) -> Option<&crate::ingest::ReadCovers> {
        self.io.core.source_orders_covers.as_ref()
    }

    /// Frame-fed: keep a settings write this engine confirmed over the data
    /// source's frames until the source agrees (`crate::setting_holds`). The
    /// host asks the source to re-read on the `settings.held` event. A no-op on
    /// an engine that is not frame-fed.
    pub fn hold_setting(&mut self, key: crate::setting_holds::SettingKey) {
        if !self.io.core.frame_fed {
            return;
        }
        let symbol = key.symbol().map(str::to_owned);
        self.io.core.setting_holds.hold(key, self.now);
        self.event(
            Level::Info,
            crate::log::code::SETTINGS_HELD,
            "Holding a confirmed setting until the data source re-reads it",
            symbol
                .map(|symbol| ("symbol", Value::Str(symbol)))
                .into_iter()
                .collect(),
        );
    }

    pub fn setting_held(&self, key: &crate::setting_holds::SettingKey) -> bool {
        self.io.core.setting_holds.held(key)
    }

    /// Frame-fed, in `apply_venue_state`: the source's VENUE_STATE could not be
    /// read, so this engine keeps its last state. Warns once, until a readable
    /// one arrives.
    pub fn venue_state_unreadable(&mut self, message: &str) {
        self.io.core.venue_state_unreadable = true;
        if !std::mem::replace(&mut self.io.core.venue_state_warned, true) {
            self.notice(Level::Warn, crate::log::code::STREAM_MALFORMED, message);
        }
    }

    pub fn release_setting(&mut self, key: &crate::setting_holds::SettingKey) {
        self.io.core.setting_holds.release(key);
    }

    /// `SocketId(0)` stands for a connect the engine suppressed.
    fn inert_socket(&self, socket: SocketId) -> bool {
        self.core_ref().inert_socket(socket)
    }

    pub fn connect(&mut self, spec: impl Into<SocketSpec>) -> SocketId {
        let spec = spec.into();
        if self.io.managed_socket_active()
            || self.io.core.frame_fed
            || spec.channel == Some(SocketChannel::Public)
                && self.io.core.public_feed_policy != PublicFeedPolicy::Direct
            || self.io.core.signing_latch.blocks(spec.channel.as_ref())
        {
            return SocketId(0);
        }
        let socket = SocketId(self.io.next());
        self.queue_socket_transport(socket, spec);
        socket
    }
    #[inline]
    fn queue_socket_transport(&mut self, socket: SocketId, spec: SocketSpec) {
        self.core().queue_socket_transport(socket, spec)
    }

    /// Create an unsigned upgrade and stage it through the shared signing queue.
    /// Public-role suppression and socket metadata are identical to `connect`.
    pub fn connect_signed(
        &mut self,
        spec: impl Into<SocketSpec>,
        step: Box<dyn crate::SignStep>,
    ) -> SocketId {
        let socket = self.connect(spec);
        if socket.0 == 0 {
            return socket;
        }
        self.sign_socket_upgrade(socket, step);
        socket
    }
    fn sign_socket_upgrade(&mut self, socket: SocketId, step: Box<dyn crate::SignStep>) {
        let index = self
            .io
            .core
            .actions
            .iter()
            .position(
                |action| matches!(action, Action::WsConnect { socket: id, .. } if *id == socket),
            )
            .expect("connect queued its upgrade");
        let outbound = self.io.core.actions.remove(index);
        self.stage_signed(index, outbound, step);
    }

    /// Send explicitly typed control traffic (subscriptions, authentication and heartbeats).
    /// Order and setting mutations must use `websocket_write` and
    /// `send_websocket_write`, including when the wire protocol signs them.
    pub fn send(&mut self, socket: SocketId, frame: ControlFrame) {
        if !self.managed_send_allowed(socket) {
            return;
        }
        if self.inert_socket(socket) {
            return;
        }
        self.io.opaque_entry_activity();
        let action = Action::WsSend {
            socket,
            text: frame.into_text(),
        };
        if self.io.core.signing.has_socket(socket) {
            if self.io.core.signing.hold(action.clone()).is_err() {
                self.io
                    .core
                    .signing_admission
                    .push((action, crate::signing::SignError::Unavailable));
            }
        } else {
            self.io.core.actions.push(action);
        }
    }

    pub fn close(&mut self, socket: SocketId) {
        #[cfg(feature = "managed-sockets")]
        if self.io.managed_socket_active()
            && let Some(close) = self.io.managed_close
        {
            close(self, socket);
            return;
        }
        self.close_socket_transport(socket);
    }

    #[cfg(feature = "managed-sockets")]
    fn managed_close(cx: &mut Cx<'_, P>, socket: SocketId) {
        cx.io.opaque_entry_activity();
        if let Some(epoch) = cx.io.core.socket_driver.state.socket_epoch(socket) {
            cx.retire_socket(epoch.feed(), crate::socket_lifecycle::RetireReason::Stopped);
        }
    }

    /// Physical close and signing cancellation only. Managed lifecycle effects
    /// use this after revoking the epoch, before native invalidation; public
    /// close can then enter retirement without recursively invoking itself.
    fn close_socket_transport(&mut self, socket: SocketId) {
        self.core().close_socket_transport(socket)
    }

    /// For a venue that sends `command`'s orders through `request`, which the engine cannot
    /// hold: whether the next one may go, waits, or is never sent.
    pub fn order_turn(&mut self, command: CommandId) -> crate::OrderTurn {
        match self.io.core.order_pace.take_turn(command, self.now) {
            crate::OrderTurn::Go => crate::OrderTurn::Go,
            crate::OrderTurn::Stop(reason) => crate::OrderTurn::Stop(reason),
            crate::OrderTurn::Wait(ms) => {
                let timer = self.set_timer(ms);
                self.io.core.order_pace.turn = Some(timer);
                crate::OrderTurn::Wait(timer)
            }
        }
    }

    /// Whether `command` is a spaced placement of several orders. A venue that runs one job at a
    /// time must let every other command run between two of its orders.
    pub fn is_ladder(&self, command: CommandId) -> bool {
        self.io.core_ref().core.order_pace.is_ladder(command)
    }

    /// Whether a cancel-all waits for the exchange's order list.
    pub fn cancel_all_awaits_list(&self) -> bool {
        #[cfg(feature = "cancel-split")]
        return (self.io.core_ref().core.cancel_splits.lists_asked())
            .next()
            .is_some();
        #[cfg(not(feature = "cancel-split"))]
        false
    }

    /// Whether a cancel of a whole symbol also reaches for orders that our own list lacks. Always,
    /// but in a fixture whose tests are about something else.
    pub fn cancel_all_looks_beyond(&self) -> bool {
        #[cfg(any(test, feature = "test-support"))]
        return !self.io.core_ref().core.cancel_all_stays_home;
        #[cfg(not(any(test, feature = "test-support")))]
        true
    }

    /// Why `command`, a placement still queued, may send nothing (`stopped_early`).
    pub fn placement_over(&self, command: CommandId) -> Option<&'static str> {
        let pace = &self.io.core_ref().core.order_pace;
        pace.over(command, self.now)
    }

    /// Why `command`, a placement that has sent nothing yet, may send nothing at all: the trader
    /// cancelled everything after it. Its own deadline counts for several orders (`placement_over`).
    pub fn placement_dropped(&self, command: CommandId) -> Option<&'static str> {
        let pace = &self.io.core_ref().core.order_pace;
        pace.dropped(command)
            .or_else(|| pace.over(command, self.now))
    }

    /// The trader cancelled one of `command`'s orders: its unsent ones are never sent.
    pub fn stop_ladder(&mut self, command: CommandId) {
        self.io.core.order_pace.stop(command);
        self.io.core.wake_order_turns(self.now);
    }

    /// When `command`'s caller stops waiting for it.
    pub fn command_deadline(&self, command: CommandId) -> Option<f64> {
        let waits = &self.io.core_ref().core.command_waits;
        waits.stamp(command).map(|(_, at)| at)
    }

    /// Issue a request; `pending` comes back with its response.
    pub fn request(
        &mut self,
        method: Method,
        url: String,
        headers: Vec<(&'static str, String)>,
        body: Option<String>,
        pending: P,
    ) -> RequestId {
        let startup = self.io.startup_issued(&pending);
        let id = RequestId(self.io.next());
        #[cfg(feature = "order-locks")]
        {
            if method != Method::Get {
                self.io.core.order_locks.note_write();
            }
            let read = crate::order_read_cover::OrderReadMark {
                seq: self.store.order_read_sequence(),
                sent: self.now,
                epoch: self.io.core.order_locks.token(),
            };
            self.io
                .core
                .order_read_tokens
                .insert(id, (self.io.core.order_locks.token(), read));
        }
        self.io.pending.insert(
            id,
            PendingHttp {
                #[cfg(not(target_arch = "wasm32"))]
                budget_write_owned: self.io.core.budget_write_owned(),
                #[cfg(not(feature = "order-locks"))]
                asked: self.now,
                startup,
                value: pending,
                auth: None,
            },
        );
        self.io.core.actions.push(Action::Http(HttpRequest {
            id,
            method,
            route: None,
            timeout_ms: None,
            url,
            headers,
            signer_headers: Vec::new(),
            body,
        }));
        id
    }

    /// Tag only credential-bearing private account reads, after signer selection.
    pub fn tag_account_read(
        &mut self,
        request: RequestId,
        credential: CredentialSlot,
        scope: AccountReadScope,
    ) {
        if let Some(pending) = self.io.pending.get_mut(&request) {
            pending.auth = Some(ReadAuth { credential, scope });
        }
    }

    /// Issue a request whose successful body holds a large array: each element
    /// goes to [`Venue::on_item`] as it arrives, then [`Venue::on_response`]
    /// receives the envelope with its array emptied. Error bodies arrive whole.
    pub fn request_streamed(
        &mut self,
        method: Method,
        url: String,
        headers: Vec<(&'static str, String)>,
        at: ArrayAt,
        pending: P,
    ) -> RequestId {
        self.request_streamed_body(method, url, headers, None, at, pending)
    }

    /// Attach a venue's unsigned HTTP recipe. Preparation happens at dispatch.
    pub fn sign_http(&mut self, request: RequestId, step: Box<dyn crate::SignStep>) {
        let Some(index) = self
            .io
            .core
            .actions
            .iter()
            .position(|a| matches!(a, Action::Http(http) if http.id == request))
        else {
            return;
        };
        let outbound = self.io.core.actions.remove(index);
        self.stage_signed(index, outbound, step);
    }

    /// WS authentication uses the same deadline/freshness/generation service.
    /// Mutations use `send_websocket_write` with a signing recipe instead.
    pub fn send_signed(
        &mut self,
        socket: SocketId,
        frame: ControlFrame,
        step: Box<dyn crate::SignStep>,
    ) {
        if !self.managed_send_allowed(socket) {
            return;
        }
        let index = self.io.core.actions.len();
        self.stage_signed(
            index,
            Action::WsSend {
                socket,
                text: frame.into_text(),
            },
            step,
        );
    }

    #[inline]
    fn stage_signed(&mut self, index: usize, outbound: Action, step: Box<dyn crate::SignStep>) {
        self.core().stage_signed(index, outbound, step)
    }

    /// Stream a POSTed read while retaining its typed request body.
    pub fn request_streamed_body(
        &mut self,
        method: Method,
        url: String,
        headers: Vec<(&'static str, String)>,
        body: Option<String>,
        at: ArrayAt,
        pending: P,
    ) -> RequestId {
        let id = self.request(method, url, headers, body, pending);
        self.io.core.streams.insert(id, (at, ItemCheck::Splitter));
        id
    }

    /// Stream the response of an already-issued request, including signed POST reads.
    pub fn stream_response(&mut self, request: RequestId, at: ArrayAt) {
        self.io
            .core
            .streams
            .insert(request, (at, ItemCheck::Splitter));
    }

    /// Skip the splitter's per-element syntax pass for a streamed request
    /// whose venue deserializes every element with serde_json and fails the
    /// request on any error.
    pub fn venue_parses_items(&mut self, request: RequestId) {
        if let Some((_, check)) = self.io.core.streams.get_mut(&request) {
            *check = ItemCheck::Venue;
        }
    }

    /// Set host policy on an outbound action before the host drains it.
    pub fn route_request(&mut self, id: RequestId, route: RequestRoute) {
        if let Some(request) = self.io.core.signing.request_mut(id) {
            request.route = Some(route);
            return;
        }
        if let Some(request) = self
            .io
            .core
            .actions
            .iter_mut()
            .rev()
            .find_map(|action| match action {
                Action::Http(request) if request.id == id => Some(request),
                _ => None,
            })
        {
            request.route = Some(route);
        }
    }

    /// Bound the whole host operation, including route setup and response body.
    pub fn request_timeout(&mut self, id: RequestId, timeout_ms: u32) {
        if let Some((timer, at_ms)) = self.io.core.signing.timeout_request(id, timeout_ms) {
            if timer.0 != 0 {
                self.io
                    .core
                    .actions
                    .retain(|a| !matches!(a,Action::SetTimer {timer:old,..} if *old==timer));
                self.io.core.actions.push(Action::SetTimer { timer, at_ms });
            }
            return;
        }
        if let Some(request) = self
            .io
            .core
            .actions
            .iter_mut()
            .rev()
            .find_map(|action| match action {
                Action::Http(request) if request.id == id => Some(request),
                _ => None,
            })
        {
            request.timeout_ms = Some(timeout_ms.max(1));
        }
    }

    pub fn fill_entropy(&self, bytes: &mut [u8]) -> Result<(), String> {
        self.core_ref().fill_entropy(bytes)
    }
    pub fn fill_signing_entropy(&self, bytes: &mut [u8]) -> Result<(), String> {
        self.io
            .core
            .entropy
            .as_ref()
            .ok_or("Engine entropy providers are required")?
            .signing(bytes)
    }

    /// Spreads a failed-request retry delay into `[0.75, 1.0] * delay_ms` so
    /// clients do not retry in lockstep. Apply rate-limit minimums afterwards.
    /// Non-finite and non-positive delays pass through unchanged.
    pub fn jittered(&mut self, delay_ms: f64) -> f64 {
        self.core().jittered(delay_ms)
    }

    /// The host rearms a timer id in place, so a due backoff fires as usual.
    fn redial_waiting_sockets(&mut self) {
        let now = self.now;
        let core = &mut self.io.core;
        for timer in std::mem::take(&mut core.socket_backoffs) {
            if core.timers.contains_key(&timer) {
                core.actions.push(Action::SetTimer { timer, at_ms: now });
            }
        }
    }

    pub fn set_timer(&mut self, delay_ms: f64) -> TimerId {
        self.core().set_timer(delay_ms)
    }

    /// Register one periodic-poll wakeup. The configured positive interval
    /// replaces this fallback cadence; Infinity pauses without losing it.
    /// Rearm from the venue callback or read completion for the next cycle.
    pub fn set_poll_timer(&mut self, default_interval_ms: f64) -> TimerId {
        self.set_poll_timer_with_bounds(default_interval_ms, PollTimerBounds::default())
    }
    /// The interval a registered poll is armed with under the current host
    /// policy (bounded, and infinite while paused).
    pub fn poll_interval(&self, timer: TimerId) -> Option<f64> {
        self.io.core.polls.current_interval(timer)
    }

    /// Configuration changes rearm from change-time, honoring both the recurring
    /// minimum and the unchanged absolute deadline. Backoff should therefore be
    /// an absolute `not_before_ms`, not the fallback cadence. Invalid bounds or
    /// nonfinite due times stay parked rather than reaching a host timer.
    pub fn set_poll_timer_with_bounds(
        &mut self,
        default_interval_ms: f64,
        bounds: PollTimerBounds,
    ) -> TimerId {
        let now = self.now;
        let (polls, mut sink) = self.io.polls();
        polls.register(now, default_interval_ms, bounds, &mut sink)
    }

    pub fn clear_timer(&mut self, timer: TimerId) {
        self.core().clear_timer(timer)
    }

    pub fn book_changed(&mut self, symbol: &str) {
        let active = self.io.core.changed_books_active;
        if !self.io.core.changed_books[..active]
            .iter()
            .any(|s| s == symbol)
        {
            if let Some(slot) = self.io.core.changed_books.get_mut(active) {
                slot.clear();
                slot.push_str(symbol);
            } else {
                self.io.core.changed_books.push(symbol.to_owned());
            }
            self.io.core.changed_books_active += 1;
        }
    }

    /// Whether an event at `level` reaches the host; check before formatting
    /// an expensive Debug message.
    pub fn logs(&self, level: Level) -> bool {
        level >= self.io.core.min_level
    }

    #[inline]
    pub fn notice(&mut self, level: Level, code: &'static str, message: impl Into<String>) {
        let message = message.into();
        // A read the key's IP whitelist refuses is shown at the retried-failure pace.
        let level = if level == Level::Warn
            && code == log_code::REQUEST_FAILED
            && crate::error::ip_whitelist_text(&message, None).is_some_and(|(_, named)| named)
        {
            self.retried_failure_level("ip.whitelist", &message)
        } else {
            level
        };
        self.core().notice(level, code, message)
    }

    /// A `request.failed` read the venue retries on its own schedule. A repeat
    /// of the same failure inside [`RETRIED_FAILURE_ERROR_EVERY_MS`] of the site's
    /// last Error is a warning; otherwise, and whenever the failure text changes,
    /// it is an Error. The app's auth badge and reload latch need an Error at
    /// least that often while a key stays rejected.
    pub fn retried_failure(&mut self, site: &'static str, message: impl Into<String>) {
        let message = message.into();
        let level = self.retried_failure_level(site, &message);
        self.core().notice(level, log_code::REQUEST_FAILED, message);
    }

    /// [`Self::retried_failure`] with a diagnostic `detail` appended after the
    /// level is chosen from `message` alone, so varying detail never escalates.
    pub fn retried_failure_detail(&mut self, site: &'static str, message: &str, detail: &str) {
        let level = self.retried_failure_level(site, message);
        self.core().notice(
            level,
            log_code::REQUEST_FAILED,
            format!("{message} ({detail})"),
        );
    }

    /// [`Self::retried_failure`] for a classified read failure, carrying the
    /// error's fields ([`Self::notice_error`]). A private read the venue refused
    /// for the key itself (an auth kind, such as a Bybit 10010 IP mismatch) is
    /// `auth.rejected`, so hosts show the account's auth failure instead of
    /// silently empty balances; every other failure stays `request.failed`.
    pub fn retried_failure_error(&mut self, site: &'static str, error: &VenueError) {
        let level = self.retried_failure_level(site, &error.message);
        let code = if matches!(
            error.kind,
            Some(ErrorKind::AuthInvalid | ErrorKind::AuthExpired | ErrorKind::AuthPermission)
        ) {
            log_code::AUTH_REJECTED
        } else {
            log_code::REQUEST_FAILED
        };
        self.notice_error(level, code, error);
    }

    /// A notice for a classified failure under the caller's `code`. Like
    /// `startup.degraded`, the event carries `kind`, `venueCode`, `venueMessage`
    /// and `retryAfterMs` when the error has them. It keeps the caller's code:
    /// only a caller passing `auth.rejected` (as [`Self::retried_failure_error`]
    /// does for an auth-kind read refusal) counts an auth failure.
    #[inline]
    pub fn notice_error(&mut self, level: Level, code: &'static str, error: &VenueError) {
        self.core().notice_error(level, code, error)
    }

    /// The exchange itself said that order `id` has ended, so nothing of it is open. Never for an
    /// order that was only replaced, left out of a list or assumed to be cancelled.
    pub fn order_ended(&mut self, _id: &str) {
        #[cfg(feature = "cancel-split")]
        self.io.core.cancel_splits.over(_id);
    }

    /// The venue took this acknowledged order. A venue that decides after its placement
    /// answer reports each order's decision here or through [`Self::exchange_cancelled`], so a
    /// host can wait for it; an undecided row is reported through neither. Call it for every
    /// decided row: only an order's first one is reported.
    pub fn order_accepted(&mut self, id: &str) {
        const KEPT: usize = 64;
        let accepted = &mut self.io.core.accepted_orders;
        if accepted.iter().any(|known| known == id) {
            return;
        }
        accepted.push_back(id.into());
        if accepted.len() > KEPT {
            accepted.pop_front();
        }
        self.event(
            Level::Info,
            log_code::ORDER_ACCEPTED,
            "Order accepted",
            vec![("orderId", id.into())],
        );
    }

    /// The account's order stream is subscribed: decisions on orders sent from here on arrive.
    pub fn order_stream_live(&mut self) {
        self.event(
            Level::Info,
            log_code::ORDER_STREAM_LIVE,
            "Order updates connected",
            Vec::new(),
        );
    }

    /// The venue dropped this acknowledged leg because its entry ended. Only a host waiting on
    /// the placement needs it; the user is told about the entry, so it is `Info`.
    pub fn leg_dropped(&mut self, leg: &crate::model::Order, error: &VenueError) {
        let fields = vec![
            ("orderId", leg.id.as_str().into()),
            ("orderType", leg.kind.as_str().into()),
        ];
        self.core()
            .notice_error_with(Level::Info, log_code::ORDER_REJECTED, error, fields)
    }

    #[inline]
    fn retried_failure_level(&mut self, site: &'static str, message: &str) -> Level {
        self.core().retried_failure_level(site, message)
    }

    #[inline]
    pub fn event(
        &mut self,
        level: Level,
        code: &'static str,
        message: impl Into<String>,
        fields: Vec<(&'static str, Value)>,
    ) {
        self.core().event(level, code, message, fields)
    }

    pub fn background_read(&mut self, token: u32, weight: u32, url: Option<String>, core: bool) {
        self.io
            .core
            .actions
            .push(Action::Notice(Notice::BackgroundRead {
                token,
                weight,
                url,
                core,
            }));
    }

    pub fn deactivate(&mut self) {
        count_auth_failure(&mut self.io.core, None);
        self.io
            .core
            .actions
            .push(Action::Notice(Notice::Deactivate));
    }

    /// Legacy numeric finalization. Managed commands use `done_context`.
    pub fn done(&mut self, command: CommandId, result: String) {
        let _ = self.finish_command(command, Ok(result), None);
    }

    #[inline]
    pub fn command_progress(&mut self, command: CommandId, receipts: Vec<OrderIdentityReceipt>) {
        self.core().command_progress(command, receipts)
    }

    #[cfg(feature = "gone-orders")]
    pub(crate) fn gone_orders(&mut self) -> &mut crate::gone_order::GoneOrders {
        &mut self.io.core.gone_orders
    }

    /// `Notice::PlacementNativeId`; nothing is sent when an identity is empty.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn placement_native_id(
        &mut self,
        command: CommandId,
        symbol: &str,
        client_order_id: &str,
        native_id: &str,
    ) {
        if !symbol.is_empty() && !client_order_id.is_empty() && !native_id.is_empty() {
            self.io
                .core
                .actions
                .push(Action::Notice(Notice::PlacementNativeId {
                    command,
                    symbol: symbol.to_owned(),
                    client_order_id: client_order_id.to_owned(),
                    native_id: native_id.to_owned(),
                }));
        }
    }

    /// `Notice::OrderNativeId`: `order_id` (a client id) is the venue's order
    /// `native_id`. Nothing is sent when they are equal or either is empty.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn order_native_id(
        &mut self,
        symbol: &str,
        order_id: &str,
        native_id: &str,
        fill_id: Option<&str>,
    ) {
        if !symbol.is_empty()
            && !order_id.is_empty()
            && !native_id.is_empty()
            && order_id != native_id
        {
            self.io
                .core
                .actions
                .push(Action::Notice(Notice::OrderNativeId {
                    symbol: symbol.to_owned(),
                    order_id: order_id.to_owned(),
                    native_id: native_id.to_owned(),
                    fill_id: fill_id.map(str::to_owned),
                }));
        }
    }

    /// `Notice::OrderTriggered`; empty identities are dropped, and nothing is
    /// sent when none remain. A no-op on WASM, which has no such notice.
    #[cfg(target_arch = "wasm32")]
    #[inline(always)]
    pub fn order_triggered<'a>(
        &mut self,
        _symbol: &str,
        _order_id: &str,
        _by: impl IntoIterator<Item = &'a str>,
    ) {
    }

    /// `Notice::OrderTriggered`; empty identities are dropped, and nothing is
    /// sent when none remain.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn order_triggered<'a>(
        &mut self,
        symbol: &str,
        order_id: &str,
        by: impl IntoIterator<Item = &'a str>,
    ) {
        let by: Vec<String> = by
            .into_iter()
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .collect();
        if !symbol.is_empty() && !order_id.is_empty() && !by.is_empty() {
            self.io
                .core
                .actions
                .push(Action::Notice(Notice::OrderTriggered {
                    symbol: symbol.to_owned(),
                    order_id: order_id.to_owned(),
                    by,
                }));
        }
    }

    #[inline]
    pub fn command_error(&mut self, command: CommandId, message: impl Into<String>) {
        self.core().command_error(command, message)
    }

    /// A write no user asked for (Hyperliquid's setReferrer): its terminal emits no
    /// Unknown-outcome event, queues no order reconcile and is no credential evidence.
    #[cfg(feature = "command-referrer")]
    pub fn background_write(&mut self, command: CommandId) {
        self.io.core.background_writes.insert(command);
    }

    /// A native startup failure with explicit section membership; no error text is retained.
    pub fn startup_read_failure(&mut self, sections: crate::startup::Sections, error: &VenueError) {
        if self.io.core.startup_delivery.sections == sections {
            self.io.core.startup_causes.failed(
                &mut self.io.core.startup_delivery,
                error,
                error.outcome == Some(crate::Outcome::NotSent),
            );
        } else {
            self.io.core.startup_causes.failed(
                &mut crate::startup_causes::Delivery::new(sections, None),
                error,
                error.outcome == Some(crate::Outcome::NotSent),
            );
        }
    }

    /// A declared startup read denied before an HTTP request could be issued.
    pub fn startup_admission_refused(
        &mut self,
        sections: crate::startup::Sections,
        error: &VenueError,
    ) {
        self.io.core.startup_causes.failed(
            &mut crate::startup_causes::Delivery::new(sections, None),
            error,
            true,
        );
    }

    fn with_startup_delivery<R>(
        &mut self,
        sections: crate::startup::Sections,
        callback: impl FnOnce(&mut Self) -> R,
    ) -> R {
        let previous = std::mem::replace(
            &mut self.io.core.startup_delivery,
            crate::startup_causes::Delivery::new(sections, None),
        );
        let result = callback(self);
        self.io.core.startup_delivery = previous;
        result
    }

    /// Keep a child read's local failure handling and logging separate from its parent callback.
    pub fn with_startup_request<R>(
        &mut self,
        pending: P,
        callback: impl FnOnce(&mut Self, P) -> R,
    ) -> R {
        let sections = (self.io.startup_reads)(&pending);
        self.with_startup_delivery(sections, |cx| callback(cx, pending))
    }

    /// Scope a pre-send failure, including its native cleanup and legacy failure notices.
    pub fn with_startup_request_failure<R>(
        &mut self,
        pending: P,
        error: VenueError,
        callback: impl FnOnce(&mut Self, P, VenueError) -> R,
    ) -> R {
        self.with_startup_request(pending, |cx, pending| {
            cx.io
                .core
                .startup_causes
                .failed(&mut cx.io.core.startup_delivery, &error, true);
            callback(cx, pending, error)
        })
    }

    /// A private read the venue refused over the key, before the account
    /// loaded: ends the start once with that reason instead of retrying unseen.
    /// True when it reported, so a venue's own log of the refusal can stand aside.
    pub fn startup_read_refused(&mut self, error: &VenueError) -> bool {
        let loaded = self.store.loaded();
        let refused = matches!(
            error.kind,
            Some(ErrorKind::AuthInvalid | ErrorKind::AuthExpired | ErrorKind::AuthPermission)
        );
        // A separate read key recovers on the primary; only the primary ends a start.
        if !refused
            || self.io.core.delivered_slot == Some(CredentialSlot::Secondary)
            || loaded.balance && loaded.orders && loaded.positions
            || std::mem::replace(&mut self.io.core.startup_refused, true)
        {
            return false;
        }
        self.notice_error(Level::Error, log_code::for_startup_error(error), error);
        self.push_startup_failure(error.clone(), true);
        let now = self.now;
        let (polls, mut sink) = self.io.polls();
        polls.hold_off_refused(now, &mut sink);
        true
    }

    /// A deterministic relay refusal is terminal for reads on that route.
    /// Keep reporting account-scoped; venue owners stop their affected read clocks.
    pub fn unsupported_route_refused(&mut self, error: &VenueError) -> bool {
        if error.cause_code != Some(crate::ErrorCause::UnsupportedVenueRoute) {
            return false;
        }
        if !std::mem::replace(&mut self.io.core.unsupported_route_reported, true) {
            if startup_sections(
                self.store.loaded(),
                self.io.core.account_startup,
                self.io.core.public_feed_policy,
            )
            .into_iter()
            .all(|(_, done, required)| !required || done)
            {
                self.notice_error(Level::Error, log_code::REQUEST_FAILED, error);
            } else {
                self.startup_failed(error.clone());
            }
        }
        true
    }

    pub fn startup_failed(&mut self, error: impl Into<VenueError>) {
        self.push_startup_failure(error.into(), false);
    }

    fn push_startup_failure(&mut self, error: VenueError, read_refusal: bool) {
        let error = error.with_ip_whitelist_hint();
        count_auth_failure(&mut self.io.core, Some(&error));
        #[cfg(target_arch = "wasm32")]
        let _ = read_refusal;
        self.io
            .core
            .actions
            .push(Action::Notice(Notice::StartupFailed {
                error,
                #[cfg(not(target_arch = "wasm32"))]
                read_refusal,
            }));
    }

    /// Legacy numeric finalization. Managed commands use `fail_context`.
    pub fn fail(&mut self, command: CommandId, error: impl Into<VenueError>) {
        let _ = self.finish_command(command, Err(error.into()), None);
    }

    #[inline]
    fn finish_command(
        &mut self,
        command: CommandId,
        result: Result<String, VenueError>,
        authority: Option<&crate::request_context::Context>,
    ) -> Result<(), crate::request_context::Error> {
        self.core().finish_command(command, result, authority)
    }

    #[inline]
    fn finish_sealed_command(
        &mut self,
        command: CommandId,
        success: Option<String>,
        seal: request_context_registry::Seal,
    ) -> Result<(), crate::request_context::Error> {
        self.core().finish_sealed_command(command, success, seal)
    }

    /// Every placement in this response is proven accepted or explicitly rejected.
    pub fn placement_resolved(&mut self, command: CommandId) {
        #[cfg(feature = "order-locks")]
        self.io.core.order_locks.resolved(command);
        #[cfg(not(feature = "order-locks"))]
        let _ = command;
    }

    /// A fresh authoritative single-order read proves the original command's state.
    /// Lift only its exclusive symbol fence; retain other uncertainty and its journal.
    pub fn order_command_reconciled(&mut self, command: CommandId, symbol: &str) {
        #[cfg(feature = "order-command-proofs")]
        if let Some(token) = self.io.core.order_response_token {
            self.io
                .core
                .order_locks
                .reconciled_command(command, symbol, token);
        }
        #[cfg(not(feature = "order-command-proofs"))]
        let _ = (command, symbol);
    }

    /// True inside `reconcile_uncertain` when the engine re-asks with backoff and
    /// no write has turned uncertain since its last ask: join any read already
    /// running or owed rather than starting (or owing) another.
    pub fn reconcile_reask(&self) -> bool {
        #[cfg(feature = "order-locks")]
        return self.io.core.reconcile_reask;
        #[cfg(not(feature = "order-locks"))]
        false
    }

    /// A source refresh ask is outstanding. Join an older census and owe one
    /// successor rather than starting a competing read; its cover must still
    /// come from a release after the ask. This grants no commit authority.
    pub fn orders_refresh_pending(&self) -> bool {
        #[cfg(feature = "order-locks")]
        return self.io.core.orders_refresh.in_flight.is_some();
        #[cfg(not(feature = "order-locks"))]
        false
    }

    /// Frame-fed: ask the data source, which owns the rows, for a fresh orders read of the
    /// account. A no-op on an engine that is not frame-fed; it grants no authority.
    pub fn ask_source_orders(&mut self, message: &str) {
        if self.frame_fed() {
            self.io.core.ask_source_orders(None, message);
        }
    }

    /// Forward bounded cancel targets before the ordinary source refresh ask.
    /// This grants no read-cover, write or reconciliation authority.
    #[cfg(feature = "command-bitget")]
    pub fn source_cancel_checks(&mut self, orders: &[crate::model::CancelOrderRef]) {
        if !self.frame_fed() || orders.is_empty() || orders.len() > 64 {
            return;
        }
        if orders.iter().any(|o| {
            o.id.is_empty() || o.id.len() > 128 || o.symbol.is_empty() || o.symbol.len() > 128
        }) {
            return;
        }
        if let Ok(targets) = serde_json::to_string(orders) {
            self.io
                .core
                .actions
                .push(Action::Notice(Notice::Event(LogEvent {
                    level: Level::Info,
                    code: "orders.cancel_check",
                    message: "Register native targets before the source orders refresh".into(),
                    fields: vec![("targets", Value::Str(targets))],
                })));
        }
    }

    /// The order-uncertainty epoch now. A read that spans several contexts (a
    /// paged census) records it before its first page and reports through
    /// `orders_reconciled_since`, so it clears only marks its first page saw.
    pub fn order_read_epoch(&self) -> u64 {
        #[cfg(feature = "order-locks")]
        return self.io.core.order_locks.token();
        #[cfg(not(feature = "order-locks"))]
        0
    }

    /// `orders_reconciled` for a read that began at `epoch` (`order_read_epoch`):
    /// a mark made after its first page was sent survives this answer.
    /// A fresh orders read could not speak for every row, so a fence stays up until
    /// the row is gone; a refusal says why. `None` once a read speaks for every row.
    pub fn orders_fence_held(&mut self, reason: Option<&str>) {
        #[cfg(feature = "order-locks")]
        {
            self.io.core.fence_hold = reason.map(str::to_owned);
        }
        #[cfg(not(feature = "order-locks"))]
        let _ = reason;
    }

    pub fn orders_reconciled_since(&mut self, symbol: Option<&str>, epoch: u64) {
        #[cfg(feature = "order-locks")]
        if let Some(token) = self.io.core.order_response_token {
            self.io
                .core
                .order_locks
                .reconciled(symbol, token.min(epoch));
            #[cfg(feature = "cancel-split")]
            self.cancel_all_list_read(symbol, &[], token.min(epoch));
        }
        #[cfg(not(feature = "order-locks"))]
        let _ = (symbol, epoch);
    }

    /// `orders_reconciled_since(None, epoch)` for a read that skipped rows, keeping
    /// the fences of `unproven` symbols whose skipped row could be the uncertain
    /// write. An empty symbol is a row naming no market and keeps every fence.
    pub fn orders_reconciled_except(&mut self, unproven: &[String], epoch: u64) {
        #[cfg(feature = "order-locks")]
        if let Some(token) = self.io.core.order_response_token {
            self.io
                .core
                .order_locks
                .reconciled_except(unproven, token.min(epoch));
            #[cfg(feature = "cancel-split")]
            self.cancel_all_list_read(None, unproven, token.min(epoch));
        }
        #[cfg(not(feature = "order-locks"))]
        let _ = (unproven, epoch);
    }

    /// The same for a list the exchange may have cut short: it lifts those fences, but a cancel-all
    /// that waits for the whole list goes on waiting.
    pub fn orders_reconciled_cut(&mut self, unproven: &[String], epoch: u64) {
        #[cfg(feature = "cancel-split")]
        self.io.core.orders_read_short.push(String::new());
        self.orders_reconciled_except(unproven, epoch);
    }

    /// The order list committed in this response is whole but for `unproven`, though its commit named
    /// more: the stream lost rows since, which says nothing of what the list showed when it was read.
    pub fn orders_list_lacks_only(&mut self, unproven: &[String]) {
        #[cfg(feature = "cancel-split")]
        {
            self.io.core.orders_read_short = unproven.to_vec();
        }
        #[cfg(not(feature = "cancel-split"))]
        let _ = unproven;
    }

    /// Tells a cancel-all that waits for it of this order list on `symbol` (`None`: the account) but
    /// `unproven`. What the commit of the same answer could not prove is left out too.
    #[cfg(feature = "cancel-split")]
    fn cancel_all_list_read(&mut self, symbol: Option<&str>, unproven: &[String], at: u64) {
        let core = &mut self.io.core;
        let short = || unproven.iter().chain(&core.orders_read_short);
        let whole = |own: &str| match own {
            "" => symbol.is_none() && short().next().is_none(),
            own => {
                symbol.is_none_or(|read| read == own)
                    && !short().any(|name| name.is_empty() || name == own)
            }
        };
        core.cancel_splits.lists_read(at, self.now, whole);
    }

    /// Commit the rows of the order read this response answers, atomically with
    /// the cover it proves (docs/plans/RUST_FRAME_FED_READ_COVER.md §4.1). Rows
    /// changed after the read was released are kept, and an account scope
    /// committed since refuses it whole (`None`). Outside a read response
    /// nothing is committed.
    #[cfg(feature = "order-locks")]
    pub fn commit_orders_read(
        &mut self,
        scope: crate::order_read_cover::OrderReadScope<'_>,
        in_scope: impl Fn(&str) -> bool,
        rows: Vec<crate::model::Order>,
        unproven: &[String],
    ) -> Option<Vec<String>> {
        // Only inside the response event that answered this read: a boundary
        // that takes the token, or any later event, leaves no authority.
        let (epoch, read) = self.io.core.order_response_read?;
        if self.io.core.order_response_token != Some(epoch) {
            return None;
        }
        let committed = self
            .store
            .commit_orders_read(read, scope, in_scope, rows, unproven);
        self.orders_read_landed(read, scope, committed.as_deref(), unproven);
        committed
    }

    /// An orders read commit landed, committed or refused (`None`: the whole
    /// scope). A refresh read answers the asks opened by its release once it
    /// has landed whole, but not for the symbols it refused: those are asked
    /// again under a newer epoch, after `REFRESH_FOLLOW_UP_MS`.
    #[cfg(feature = "order-locks")]
    fn orders_read_landed(
        &mut self,
        read: crate::order_read_cover::OrderReadMark,
        scope: crate::order_read_cover::OrderReadScope<'_>,
        refused: Option<&[String]>,
        unproven: &[String],
    ) {
        let core = &mut self.io.core;
        #[cfg(feature = "cancel-split")]
        {
            core.orders_read_short.extend_from_slice(unproven);
            match refused {
                Some(refused) => core.orders_read_short.extend_from_slice(refused),
                None => core.orders_read_short.push(String::new()),
            }
        }
        if let Some((owed, not_before)) =
            core.orders_refresh
                .landed(read.epoch, read.sent, scope, refused, unproven, &|symbol| {
                    self.store.orders_coverage_revision(symbol)
                })
        {
            let epoch = core.order_locks.advance();
            core.orders_refresh.demand(epoch, owed, not_before);
        }
        if let Some(scope) = self.io.core.orders_refresh.start(self.now) {
            self.io.queue_reconcile(scope, self.now);
        }
    }

    /// The release of the read this response answers, only inside that response.
    /// A venue whose census spans independent reads keeps the earliest of its
    /// legs' marks and commits from it (`commit_orders_read_from`).
    #[cfg(feature = "order-locks")]
    pub fn order_read_mark(&self) -> Option<crate::order_read_cover::OrderReadMark> {
        let (epoch, read) = self.io.core.order_response_read?;
        (self.io.core.order_response_token == Some(epoch)).then_some(read)
    }

    /// Orders are delivered again from now. A venue whose order topics come back only after its
    /// socket opens says so, or a list read in between would end the stream gap too early.
    /// Positions still stale from the same gap come back with them.
    pub fn orders_stream_resumed(&mut self) {
        self.io.core.sockets.orders_stale = true;
        self.io.core.sockets.positions_stale |= self.store.loaded().positions_stale;
        self.store.renew_currency_balances_gap(self.now);
    }

    /// The venue refuses this account's streams, or sends nothing on them. Its lists stay out of
    /// date until `false`, whatever a read shows: nobody would hear of the next change.
    pub fn set_account_stream_refused(&mut self, refused: bool) {
        self.io.core.sockets.account_refused = refused;
    }

    /// A working order the venue reported but the SDK cannot read: the account's order list
    /// stays stale while it rests, so the user is told once, naming it (TEAL-935).
    pub fn order_unreadable(&mut self, id: &str, symbol: &str) {
        let known = &mut self.io.core.unreadable_orders;
        if known.iter().any(|(known, _)| known == id) {
            return;
        }
        if known.len() >= UNREADABLE_ORDERS_TOLD {
            self.io.core.unreadable_orders_cut = true;
            return;
        }
        known.push((id.to_owned(), symbol.to_owned()));
        let event = unreadable_order_event(id, symbol);
        self.event(event.level, event.code, event.message, event.fields);
    }

    /// `id` ended or became readable: clears its `orders.unreadable` notice; true when it had one.
    pub fn order_readable(&mut self, id: &str) -> bool {
        let known = &mut self.io.core.unreadable_orders;
        let Some(index) = known.iter().position(|(known, _)| known == id) else {
            return false;
        };
        let (id, symbol) = known.remove(index);
        self.orders_readable_notice(&id, &symbol);
        true
    }

    /// A complete listing of the account's orders: every told order not in `still` is gone.
    pub fn unreadable_orders_listed(&mut self, still: &[&str]) {
        let known = std::mem::take(&mut self.io.core.unreadable_orders);
        for (id, symbol) in known {
            if still.contains(&id.as_str()) {
                self.io.core.unreadable_orders.push((id, symbol));
            } else {
                self.orders_readable_notice(&id, &symbol);
            }
        }
        let known = &self.io.core.unreadable_orders;
        let untold = |id: &&str| !known.iter().any(|(known, _)| known == id);
        self.io.core.unreadable_orders_cut = still.iter().any(untold);
    }

    /// Whether an `orders.unreadable` order is still outstanding.
    pub fn has_unreadable_orders(&self) -> bool {
        !self.io.core.unreadable_orders.is_empty()
    }

    fn orders_readable_notice(&mut self, id: &str, symbol: &str) {
        self.event(
            Level::Info,
            log_code::ORDERS_READABLE,
            format!("Tealstreet can read this account's order {id} again."),
            vec![
                ("orderId", Value::from(id)),
                ("symbol", Value::from(symbol)),
            ],
        );
    }

    /// Retain the order freshness marker after a venue publishes an incomplete list.
    pub fn hold_order_coverage(&mut self) {
        self.store.mark_orders_stale(self.now);
    }

    /// A working order on `symbol` can't be read: only that symbol's rows go stale (TEAL-992).
    /// With no market of that name, the whole list does.
    pub fn hold_order_coverage_on(&mut self, symbol: &str) {
        if self.store.market(symbol).is_none() {
            self.hold_order_coverage();
        } else {
            self.store.mark_orders_stale_on(symbol);
        }
    }

    /// The whole account was just listed by a read sent at `sent`, but for orders on `symbols` the
    /// SDK can't read. A gap since `sent`, or a symbol naming no market, holds the whole list.
    pub fn hold_order_coverage_only_on(&mut self, sent: f64, symbols: &[String]) {
        let named = symbols.iter().all(|s| self.store.market(s).is_some());
        if !named || !self.store.orders_listed_except(sent, symbols) {
            self.hold_order_coverage();
        }
    }

    /// On a stream with no gap since: a symbol none of whose told orders is still unreadable is
    /// current again. Does nothing from when one went untold until a listing shows none did.
    pub fn release_readable_symbols(&mut self) {
        let told = &self.io.core.unreadable_orders;
        if !self.io.core.unreadable_orders_cut {
            self.store
                .retain_orders_stale_symbols(|symbol| told.iter().any(|(_, held)| held == symbol));
        }
    }

    /// `commit_orders_read` for rows drawn from several independent reads: the
    /// cover and the refusals go by the earliest of `earliest` and this
    /// response's own release, never the last leg's alone (H9).
    #[cfg(feature = "order-locks")]
    pub fn commit_orders_read_from(
        &mut self,
        earliest: crate::order_read_cover::OrderReadMark,
        scope: crate::order_read_cover::OrderReadScope<'_>,
        in_scope: impl Fn(&str) -> bool,
        rows: Vec<crate::model::Order>,
        unproven: &[String],
    ) -> Option<Vec<String>> {
        let read = self.order_read_mark()?.earliest(earliest);
        let committed = self
            .store
            .commit_orders_read(read, scope, in_scope, rows, unproven);
        self.orders_read_landed(read, scope, committed.as_deref(), unproven);
        committed
    }

    /// `orders_read_refusals` for rows drawn from several independent reads.
    #[cfg(feature = "order-locks")]
    pub fn orders_read_refusals_from(
        &self,
        earliest: crate::order_read_cover::OrderReadMark,
        scope: crate::order_read_cover::OrderReadScope<'_>,
        in_scope: impl Fn(&str) -> bool,
        rows: &[crate::model::Order],
    ) -> Option<Vec<String>> {
        let read = self.order_read_mark()?.earliest(earliest);
        self.store.orders_read_refusals(read, scope, in_scope, rows)
    }

    /// What `commit_orders_read` with these rows would refuse, without changing
    /// anything (`None`: the whole read, or no read response to commit). A venue
    /// updates its own per-order state only for the symbols this admits.
    #[cfg(feature = "order-locks")]
    pub fn orders_read_refusals(
        &self,
        scope: crate::order_read_cover::OrderReadScope<'_>,
        in_scope: impl Fn(&str) -> bool,
        rows: &[crate::model::Order],
    ) -> Option<Vec<String>> {
        let (epoch, read) = self.io.core.order_response_read?;
        if self.io.core.order_response_token != Some(epoch) {
            return None;
        }
        self.store.orders_read_refusals(read, scope, in_scope, rows)
    }

    /// Call only after accepting a complete, fresh authoritative order read.
    /// A read started before an uncertain placement cannot clear its fence.
    pub fn orders_reconciled(&mut self, symbol: Option<&str>) {
        #[cfg(feature = "order-locks")]
        if let Some(token) = self.io.core.order_response_token {
            self.io.core.order_locks.reconciled(symbol, token);
            #[cfg(feature = "cancel-split")]
            self.cancel_all_list_read(symbol, &[], token);
        }
        #[cfg(not(feature = "order-locks"))]
        let _ = symbol;
    }

    /// Queue a live candle for the next frame; a newer update of the same
    /// candle replaces the queued one.
    pub fn candle(&mut self, symbol: &str, interval: Interval, candle: Candle) {
        let same = self
            .io
            .core
            .candles
            .iter_mut()
            .find(|(s, i, c)| s == symbol && *i == interval && c.timestamp == candle.timestamp);
        match same {
            Some(queued) => queued.2 = candle,
            None => self
                .io
                .core
                .candles
                .push((symbol.to_owned(), interval, candle)),
        }
    }

    /// Queue an execution for the next frame.
    pub fn fill(&mut self, fill: Fill) {
        self.store.note_filled(&fill.order_id, f64::INFINITY);
        self.io.core.fills.push((fill, None));
    }

    /// `fill`, whose price was taken from its order's rounded average. No fill is past its
    /// order's `limit`. Up to one price step past it is rounding, so the price is the limit;
    /// further past it, the price is not this fill's. Never for a price that is sent for the
    /// fill or follows exactly from two totals: the limit may have been changed since.
    pub fn within_limit(&self, fill: Fill, limit: Option<f64>) -> Fill {
        let Some(limit) = limit else {
            return fill;
        };
        let past = match fill.side {
            OrderSide::Buy => fill.price - limit,
            OrderSide::Sell => limit - fill.price,
        };
        if fill.price <= 0.0 || past <= 0.0 {
            return fill;
        }
        let step = self.store.market(&fill.symbol).map(|m| m.precision.price);
        let rounding = step.is_some_and(|step| past <= step * (1.0 + 1e-9));
        let price = if rounding { limit } else { 0.0 };
        Fill { price, ..fill }
    }

    /// A fill held back because the price it states is no price. A corrected report announces it.
    pub fn fill_price_refused(&mut self, order_id: &str, symbol: &str) {
        self.notice(
            Level::Warn,
            log_code::ROW_SKIPPED,
            format!("A fill of order {order_id} on {symbol} is held back: its price is not valid."),
        );
    }

    /// Preserve optional per-execution financials without inventing values for
    /// cumulative/order-derived fills. Missing/nonfinite values stay absent.
    pub fn fill_with_financials(&mut self, fill: Fill, mut financials: FillFinancials) {
        financials.realized_pnl = financials.realized_pnl.filter(|v| v.is_finite());
        financials.fee = financials.fee.filter(|v| v.is_finite());
        let financials =
            (financials.realized_pnl.is_some() || financials.fee.is_some()).then_some(financials);
        self.store.note_filled(&fill.order_id, f64::INFINITY);
        self.io.core.fills.push((fill, financials));
    }
}

impl crate::engine::CoreCx<'_> {
    fn queue_socket_transport(&mut self, socket: SocketId, spec: SocketSpec) {
        let SocketSpec {
            url,
            channel,
            context,
            headers,
            binary,
            public_topics,
        } = spec;
        if let Some(channel) = &channel {
            self.io
                .core
                .sockets
                .connected(socket, channel, &mut self.io.core.health);
            if *channel == SocketChannel::Public {
                self.io.core.public_feed_watch.attempted(socket);
            }
        }
        self.io.core.actions.push(Action::WsConnect {
            binary,
            public_topics,
            socket,
            url,
            headers,
            channel,
            context,
        });
    }

    fn stage_signed(&mut self, index: usize, outbound: Action, step: Box<dyn crate::SignStep>) {
        if step.nonce_claim().is_some() {
            self.io
                .core
                .signing_admission
                .push((outbound, crate::signing::SignError::InvalidRequest));
            return;
        }
        self.io.opaque_entry_activity();
        self.io.assert_action_safe(&outbound);
        let attempt = self.io.core.signing.next_id();
        // Exhaustion is handled through the same asynchronous failure event.
        let timer = if self.io.core.signer.as_ref().is_some_and(|s| s.immediate()) {
            TimerId(0)
        } else {
            TimerId(self.io.next())
        };
        let staged = self
            .io
            .core
            .signing
            .stage(attempt, outbound.clone(), step, timer, self.now);
        if let Err(error) = staged {
            // Retain the continuation even when admission fails, so the engine
            // reports a typed pre-dispatch failure instead of silently dropping
            // it. Only a latched missing key keeps its own kind.
            let error = if error == crate::signing::SignError::MissingKey {
                error
            } else {
                crate::signing::SignError::Unavailable
            };
            self.io.core.signing_admission.push((outbound, error));
            return;
        }
        if timer.0 != 0 {
            self.io.core.actions.push(Action::SetTimer {
                timer,
                at_ms: staged.expect("checked admission"),
            });
        }
        self.io.core.actions.insert(
            index,
            Action::Sign {
                attempt,
                work: crate::signing::SignRequest {
                    receipt: Default::default(),
                    operations: Vec::new(),
                    context: Default::default(),
                },
                timeout_ms: 0,
            },
        );
    }

    // Shared across venue pending types; no diagnostic work needs typed custody.
    #[inline(never)]
    fn notice_error(&mut self, level: Level, code: &'static str, error: &VenueError) {
        self.notice_error_with(level, code, error, Vec::new())
    }

    pub(crate) fn exchange_cancels(&mut self) -> &mut crate::exchange_cancel::Reported {
        &mut self.io.core.exchange_cancels
    }

    #[cfg(feature = "gone-orders")]
    pub(crate) fn gone_orders(&mut self) -> &mut crate::gone_order::GoneOrders {
        &mut self.io.core.gone_orders
    }

    /// The terminal a held cancel owes. Its physical write ended when it was held.
    #[cfg(feature = "gone-orders")]
    pub(crate) fn publish_gone_cancel(
        &mut self,
        command: CommandId,
        result: Result<String, VenueError>,
    ) {
        #[cfg(feature = "cancel-split")]
        {
            let named = self.io.core.cancel_splits.named_gone(command);
            self.publish_joined_cancels(command, &named, &result);
        }
        #[cfg(feature = "cancel-split")]
        let result = match self.io.core.cancel_splits.proven(
            command,
            result,
            self.store,
            &self.io.core.order_locks,
        ) {
            crate::cancel_split::Proven::Whole(result) => result,
            crate::cancel_split::Proven::Part(crate::cancel_split::Terminal::Held) => return,
            crate::cancel_split::Proven::Part(crate::cancel_split::Terminal::Ends(result)) => {
                return self.publish_kept_cancel(command, result);
            }
        };
        self.publish_cancel(command, result);
    }

    /// The terminal of a cancel that kept its wait and send authority until now.
    #[cfg(feature = "cancel-split")]
    fn publish_kept_cancel(&mut self, command: CommandId, result: Result<String, VenueError>) {
        self.io.finish_command_wait(command);
        #[cfg(not(target_arch = "wasm32"))]
        self.io.core.request_contexts.clear_authority(command);
        self.io.core.active_commands.remove(&command);
        self.publish_cancel(command, result);
    }

    /// Ends the cancels that waited only for `command`, which had `named` orders.
    #[cfg(feature = "cancel-split")]
    fn publish_joined_cancels(
        &mut self,
        command: CommandId,
        named: &[String],
        result: &Result<String, VenueError>,
    ) {
        for (command, result) in self.io.core.cancel_splits.ended(
            command,
            named,
            result,
            self.store,
            &self.io.core.order_locks,
        ) {
            self.publish_kept_cancel(command, result);
        }
        self.date_cancel_doubts();
    }

    /// An order list asked for from now on settles what a cancel-all could not be sure of.
    #[cfg(feature = "cancel-split")]
    fn date_cancel_doubts(&mut self) {
        let core = &mut *self.io.core;
        if core.cancel_splits.wants_newer(core.order_locks.token()) {
            core.order_locks.advance();
        }
    }

    /// `command` gives up its orders with `result`, its own part's where it goes out in parts.
    #[cfg(feature = "cancel-split")]
    pub(crate) fn cancel_names_ended(
        &mut self,
        command: CommandId,
        result: &Result<String, VenueError>,
    ) {
        let core = &mut *self.io.core;
        let named = core.order_locks.named_by(command);
        #[cfg(feature = "gone-orders")]
        if result.is_ok() && core.gone_orders.found(command) {
            // `publish_gone_cancel` says how its orders ended.
            return core.cancel_splits.keep_named(command, named);
        }
        self.publish_joined_cancels(command, &named, result);
    }

    #[cfg(any(feature = "gone-orders", feature = "cancel-split"))]
    fn publish_cancel(&mut self, command: CommandId, result: Result<String, VenueError>) {
        let unknown =
            matches!(&result, Err(error) if error.outcome == Some(crate::Outcome::Unknown));
        self.io.core.actions.push(Action::Notice(match result {
            Ok(result) => Notice::CommandDone { command, result },
            Err(error) => Notice::CommandFailed { command, error },
        }));
        if unknown {
            self.event(
                Level::Warn,
                unknown_outcome::OUTCOME_UNKNOWN,
                unknown_outcome::UNKNOWN_OUTCOME_TEXT,
                vec![
                    ("command", command.into()),
                    ("outcome", Value::StaticStr("unknown")),
                ],
            );
        }
    }

    /// [`Self::notice_error`] whose event also carries `fields`, first.
    #[inline(never)]
    pub(crate) fn notice_error_with(
        &mut self,
        level: Level,
        code: &'static str,
        error: &VenueError,
        mut fields: Vec<(&'static str, Value)>,
    ) {
        let protective_refusal = error.cause_code
            == Some(crate::ErrorCause::ProtectiveAmendRefused)
            && error.unsent_without_effects();
        let level = if protective_refusal {
            Level::Warn
        } else {
            level
        };
        let cause = match error.cause_code {
            Some(crate::ErrorCause::UnsupportedVenueRoute) => Some("UNSUPPORTED_VENUE_ROUTE"),
            Some(crate::ErrorCause::ProtectiveAmendRefused) if protective_refusal => {
                Some("PROTECTIVE_AMEND_REFUSED")
            }
            Some(cause) => cause.order_refusal_str(),
            None => None,
        };
        if let Some(cause) = cause {
            fields.push(("causeCode", cause.into()));
        }
        if protective_refusal {
            fields.push(("outcome", "notSent".into()));
        }
        if let Some(kind) = error.kind {
            fields.push(("kind", kind.as_str().into()));
        }
        if let Some(venue_code) = &error.venue_code {
            fields.push(("venueCode", venue_code.as_str().into()));
        }
        if let Some(venue_message) = &error.venue_message {
            fields.push(("venueMessage", venue_message.as_ref().into()));
        }
        if let Some(retry_after_ms) = error.retry_after_ms {
            fields.push(("retryAfterMs", retry_after_ms.into()));
        }
        self.event(level, code, error.message.clone(), fields);
    }

    #[inline(never)]
    fn retried_failure_level(&mut self, site: &'static str, message: &str) -> Level {
        let shape: String = message
            .chars()
            .map(|c| if c.is_ascii_digit() { '#' } else { c })
            .collect();
        let now = self.now;
        match self.io.core.retried_failures.get(site) {
            Some((at, last)) if *last == shape && now - at < RETRIED_FAILURE_ERROR_EVERY_MS => {
                Level::Warn
            }
            _ => {
                self.io.core.retried_failures.insert(site, (now, shape));
                Level::Error
            }
        }
    }

    /// [`Cx::event`] without fields.
    pub fn notice(&mut self, level: Level, code: &'static str, message: impl Into<String>) {
        self.event(level, code, message, Vec::new());
    }

    /// Counted in [`Health`] whatever the host's minimum level.
    pub fn event(
        &mut self,
        level: Level,
        mut code: &'static str,
        message: impl Into<String>,
        mut fields: Vec<(&'static str, Value)>,
    ) {
        let mut message = message.into();
        if level >= Level::Warn {
            let kind = fields.iter().find_map(|(name, value)| match (name, value) {
                (&"kind", value) => value.as_str().and_then(auth_kind),
                _ => None,
            });
            if let Some((hinted, named)) = crate::error::ip_whitelist_text(&message, kind) {
                message = hinted;
                // A read the key's IP whitelist refuses is the account's auth failure.
                // A site that classified the failure itself keeps its code.
                let classified = fields.iter().any(|(name, _)| *name == "kind");
                if named && code == log_code::REQUEST_FAILED && !classified {
                    code = log_code::AUTH_REJECTED;
                    fields.push(("kind", ErrorKind::AuthPermission.as_str().into()));
                }
            }
        }
        if matches!(
            code,
            log_code::REQUEST_FAILED | log_code::AUTH_REJECTED | log_code::STARTUP_DEGRADED
        ) {
            let mut error = VenueError::new("");
            for (key, value) in &fields {
                if let Some(value) = value.as_str() {
                    if *key == "kind" {
                        error.kind = crate::startup_causes::error_kind(value);
                    }
                    if *key == "venueCode" {
                        error.venue_code = crate::startup_causes::venue_code(value);
                    }
                }
            }
            self.io
                .core
                .startup_causes
                .failed(&mut self.io.core.startup_delivery, &error, false);
        }
        // A rejection often also arrives as an auth-kind failure or `deactivate`.
        if code == log_code::AUTH_REJECTED {
            count_auth_failure(self.io.core, None);
        }
        if code == unknown_outcome::OUTCOME_UNKNOWN
            && let Some(command) =
                unknown_outcome::reported_command(&fields).or_else(|| {
                    match self.io.core.http_delivery.as_ref()?.context.owner() {
                        crate::request_context::Owner::Command { id, .. } => Some(id),
                        _ => None,
                    }
                })
            && !self.io.core.venue_unknown_reports.contains(&command)
        {
            self.io.core.venue_unknown_reports.push(command);
        }
        push_event(
            &mut self.io.core.actions,
            &mut self.io.core.health,
            self.io.core.min_level,
            LogEvent {
                level,
                code,
                message,
                fields,
            },
        );
    }

    pub fn command_progress(&mut self, command: CommandId, receipts: Vec<OrderIdentityReceipt>) {
        if !receipts.is_empty() {
            self.io
                .core
                .actions
                .push(Action::Notice(Notice::CommandProgress {
                    command,
                    receipts,
                }));
        }
    }

    pub fn command_error(&mut self, command: CommandId, message: impl Into<String>) {
        let mut message = message.into();
        // A setting's interim warning names the setting, like its terminal (TEALSTREET-NEXT-ESS).
        if self.io.core.setting_commands.contains(&command) {
            message = unknown_outcome::setting_guidance(&message);
        }
        if command == 0 {
            self.notice(Level::Error, log_code::COMMAND_FAILED, message);
        } else {
            self.io
                .core
                .actions
                .push(Action::Notice(Notice::CommandError { command, message }));
        }
    }

    /// The terminal the caller gets for `command`; `None` when it was one part of a split
    /// cancel, whose next part keeps the command, its wait and its send authority.
    #[cfg(feature = "cancel-split")]
    fn cancel_part_ended(
        &mut self,
        command: CommandId,
        result: Result<String, VenueError>,
    ) -> Option<Result<String, VenueError>> {
        let terminal = self.io.core.cancel_splits.terminal(
            command,
            result,
            self.store,
            &self.io.core.order_locks,
        );
        self.date_cancel_doubts();
        match terminal {
            crate::cancel_split::Terminal::Ends(result) => Some(result),
            crate::cancel_split::Terminal::Held => {
                #[cfg(not(target_arch = "wasm32"))]
                self.io.core.request_contexts.unbind_authority(command);
                None
            }
        }
    }

    /// Whether this part of a split cancel found an order gone: the part then ends with
    /// that order's proof in `publish_gone_cancel`, and the next one waits for it.
    #[cfg(all(feature = "cancel-split", feature = "gone-orders"))]
    fn cancel_part_proves(
        &mut self,
        command: CommandId,
        result: &Result<String, VenueError>,
    ) -> bool {
        let core = &mut *self.io.core;
        if result.is_err() || !core.gone_orders.found(command) || !core.cancel_splits.prove(command)
        {
            return false;
        }
        #[cfg(not(target_arch = "wasm32"))]
        core.request_contexts.unbind_authority(command);
        true
    }

    #[cfg(all(feature = "cancel-split", not(feature = "gone-orders")))]
    fn cancel_part_proves(&mut self, _: CommandId, _: &Result<String, VenueError>) -> bool {
        false
    }

    // One non-generic seal/retire/publish path, including success conversion.
    #[inline(never)]
    fn finish_command(
        &mut self,
        command: CommandId,
        result: Result<String, VenueError>,
        authority: Option<&crate::request_context::Context>,
    ) -> Result<(), crate::request_context::Error> {
        self.finish_command_as(command, result, authority, false)
    }

    fn finish_command_as(
        &mut self,
        command: CommandId,
        result: Result<String, VenueError>,
        authority: Option<&crate::request_context::Context>,
        observer: bool,
    ) -> Result<(), crate::request_context::Error> {
        #[cfg(feature = "http-plans")]
        if self.io.core.http_preflight_ready.as_ref().is_some_and(|ready| {
            !matches!(ready.owner(), crate::request_context::Owner::Command { id, .. } if id == command)
        }) {
            return Err(crate::request_context::Error::Revoked);
        }
        if authority.is_none() && !self.io.numeric_entry_completion_allowed(command) {
            return Err(crate::request_context::Error::Revoked);
        }
        let (success, error) = match result {
            Ok(result) => (Some(result), None),
            Err(error) => (None, Some(error)),
        };
        let delivery = if observer {
            None
        } else {
            completion_delivery(&self.io.core.http_delivery)
        };
        let seal = self
            .io
            .core
            .request_contexts
            .seal_as(command, delivery, authority, error, observer);
        self.finish_sealed_command(command, success, seal)
    }

    // Validated Context, Plan and execution-observer seals share one terminal
    // cleanup/publication path without lending physical delivery authority.
    #[inline(never)]
    fn finish_sealed_command(
        &mut self,
        command: CommandId,
        success: Option<String>,
        seal: request_context_registry::Seal,
    ) -> Result<(), crate::request_context::Error> {
        let mut write_sealed = false;
        let sealed_failure = matches!(seal, request_context_registry::Seal::Failure(..));
        let mut reports = Vec::new();
        let mut result = match seal {
            request_context_registry::Seal::Stale => {
                return Err(crate::request_context::Error::Revoked);
            }
            request_context_registry::Seal::Legacy(Some(error)) => Err(error),
            request_context_registry::Seal::Legacy(None) => Ok(success.unwrap_or_default()),
            request_context_registry::Seal::Success => {
                write_sealed = true;
                Ok(success.unwrap_or_default())
            }
            request_context_registry::Seal::Failure(error, rejections) => {
                write_sealed = true;
                for message in rejections {
                    let message = match self.io.core.write_failure_text {
                        Some(present) => {
                            let mut warning = error.clone();
                            warning.message = message;
                            present(&warning)
                        }
                        None => message,
                    };
                    reports.push(message);
                }
                Err(error)
            }
        };
        #[cfg(feature = "cancel-split")]
        let part = (self.io.core.cancel_splits.has(command)).then(|| result.clone());
        // The caller hears only the last part of a split cancel (TEAL-1306).
        #[cfg(feature = "cancel-split")]
        let held = if self.cancel_part_proves(command, &result) {
            true
        } else if let Some(joined) = self.cancel_part_ended(command, result.clone()) {
            result = joined;
            false
        } else {
            true
        };
        #[cfg(not(feature = "cancel-split"))]
        let held = false;
        if sealed_failure
            && let Err(error) = &mut result
            && let Some(present) = self.io.core.write_failure_text
        {
            error.message = present(error);
        }
        // Presentation sees the final journal outcome, including engine-owned
        // failures; it cannot change evidence, partial IDs or reconciliation.
        if let Err(error) = &mut result
            && let Some(summary) = (self.io.core.command_failure_summary)(error)
        {
            error.message = command_failure_message(&summary, &error.message);
            for report in &mut reports {
                *report = command_failure_message(&summary, report);
            }
        }
        // A setting is no order: its Unknown guidance names the setting (TEALSTREET-NEXT-ESS).
        if self.io.core.setting_commands.remove(&command) {
            if let Err(error) = &mut result {
                unknown_outcome::apply_setting_guidance(error);
            }
            for report in &mut reports {
                *report = unknown_outcome::setting_guidance(report);
            }
        }
        for message in reports {
            self.command_error(command, message);
        }
        #[cfg(feature = "command-referrer")]
        let background = self.io.core.background_writes.remove(&command);
        #[cfg(not(feature = "command-referrer"))]
        let background = false;
        // A credential-free route's auth-kind refusal is no credential evidence.
        let engine_unknown = self.io.core.request_contexts.engine_unknown(command);
        let credential_evidence =
            !background && self.io.core.request_contexts.owner_credentialed(command);
        #[cfg(feature = "order-locks")]
        let cancel = self.io.core.request_contexts.owner_intent(command)
            == Some(crate::classify::Intent::Cancel);
        self.io
            .core
            .visible_cancel_commands
            .retain(|id| *id != command);
        if let Some(timer) = self.io.core.request_contexts.independent_timer(command) {
            self.io.core.actions.push(Action::ClearTimer { timer });
        }
        #[cfg(feature = "gone-orders")]
        let gone_deadline = {
            let bound = self.now + crate::gone_order::GONE_BOUND_MS;
            // The caller's own wait may end sooner.
            let wait = self.io.core.command_waits.stamp(command);
            wait.map_or(bound, |(_, at)| at.min(bound))
        };
        if !held {
            self.io.finish_command_wait(command);
        }
        self.io.retire_http_command(command);
        if !self.io.core.request_contexts.finish(command) {
            self.io.core.http_owner_poison = true;
            panic!("HTTP owner retirement bookkeeping failed");
        }
        self.io.untrack_read_root(command);
        #[cfg(feature = "metadata-freshness")]
        self.store.metadata_write_finished(command);
        #[cfg(feature = "order-locks")]
        {
            if write_sealed
                && result
                    .as_ref()
                    .err()
                    .is_none_or(|error| error.outcome != Some(crate::Outcome::Unknown))
            {
                self.io.core.order_locks.managed_resolved(command);
            }
            let scope = self.io.core.order_locks.reconcile_scope(command);
            let absent = self.io.core.order_locks.absent_pending(command);
            let unknown = result
                .as_ref()
                .err()
                .is_some_and(|error| error.outcome == Some(crate::Outcome::Unknown));
            let unscoped = self.io.core.order_locks.settle_mark(command, unknown);
            #[cfg(feature = "cancel-split")]
            self.cancel_names_ended(command, part.as_ref().unwrap_or(&result));
            let marked = self.io.core.order_locks.finish(command, result.is_err());
            // Every uncertain seal asks again, even for an already-uncertain
            // symbol: an earlier in-flight read may predate this write.
            // A managed write the lock never held still reconciles: a full read.
            let scope = scope
                .or(unscoped)
                .or_else(|| (write_sealed && unknown && !background).then_some(None));
            if let Some(scope) = scope.filter(|_| unknown || absent || !marked.is_empty()) {
                // A rate limit or credential refusal must not fan out reads now.
                let delay = match result.as_ref().err().and_then(|error| error.kind) {
                    Some(ErrorKind::RateLimited) => result
                        .as_ref()
                        .err()
                        .and_then(|error| error.retry_after_ms)
                        .unwrap_or(crate::classify::DEFAULT_RATE_LIMIT_DEFERRAL_MS),
                    Some(
                        ErrorKind::AuthInvalid | ErrorKind::AuthExpired | ErrorKind::AuthPermission,
                    ) => crate::classify::DEFAULT_RATE_LIMIT_DEFERRAL_MS,
                    _ => 0.,
                };
                let delay = delay.clamp(0., crate::startup::MAX_RATE_LIMIT_PAUSE_MS);
                if self.io.core.frame_fed && unknown && cancel {
                    let at = if self.now.is_finite() {
                        self.now + delay
                    } else {
                        0.
                    };
                    let (symbols, due) = match self.io.core.cancel_refresh.take() {
                        Some((pending, due)) => {
                            (OrdersRefresh::merge(pending, scope.clone()), due.max(at))
                        }
                        None => (scope.clone(), at),
                    };
                    // A long rate-limit wait cannot accumulate unbounded symbol names.
                    self.io.core.cancel_refresh = Some((symbols.filter(|s| s.len() <= 64), due));
                }
                self.io.queue_reconcile(scope, self.now + delay);
            }
            self.io.core.active_commands.remove(&command);
        }
        #[cfg(not(feature = "order-locks"))]
        let _ = write_sealed;
        #[cfg(feature = "gone-orders")]
        let result = match result {
            Ok(result) => match self.gone_orders().hold(command, result, gone_deadline) {
                // Published by `settle_gone_orders`, inside the bound.
                Ok(()) => {
                    self.io.entry_completed(command);
                    return Ok(());
                }
                Err(result) => Ok(result),
            },
            Err(error) => Err(error),
        };
        #[cfg(feature = "gone-orders")]
        self.gone_orders().forget(command);
        let result = self.io.core.held_openings.finish(command, result);
        // Still untold: the engine refused the command, so its sizes never went out.
        self.io.core.untold_sizes.take(Some(command));
        let notice = match result {
            Ok(result) => Notice::CommandDone { command, result },
            Err(error) => {
                let mut error = error.with_ip_whitelist_hint();
                error.clear_unsafe_protective_refusal();
                if error.outcome == Some(crate::Outcome::Unknown) {
                    error.cause_code = engine_unknown
                        .and_then(|source| source.cause)
                        .or(error.cause_code);
                }
                error.clear_unsafe_expected_refusal();
                if credential_evidence {
                    count_auth_failure(self.io.core, Some(&error));
                }
                Notice::CommandFailed { command, error }
            }
        };
        #[cfg(feature = "command-cover-filled-part")]
        if let Notice::CommandDone { .. } | Notice::CommandFailed { .. } = &notice {
            let error = match &notice {
                Notice::CommandFailed { error, .. } => Some(error),
                _ => None,
            };
            self.io.core.cover_due.finished(command, error, self.now);
        }
        self.io.entry_completed(command);
        let event = match (
            &notice,
            engine_unknown,
            self.io.core.unknown_outcome_telemetry,
        ) {
            (Notice::CommandFailed { error, .. }, Some(source), telemetry)
                if !background
                    && error.outcome == Some(crate::Outcome::Unknown)
                    && (telemetry.is_some() || source.journal && !source.projected) =>
            {
                let facts = crate::EngineUnknownOutcome {
                    now: self.now,
                    command,
                    request: source.request,
                    status: source.status,
                    error,
                };
                let event = telemetry.unwrap_or(unknown_outcome::closed_event)(&facts);
                if source.journal {
                    // The venue saw a definite terminal and may report it itself.
                    self.io.core.journal_unknowns.push((command, event));
                    None
                } else {
                    Some(event)
                }
            }
            _ => None,
        };
        if !held {
            self.io.core.actions.push(Action::Notice(notice));
        }
        if let Some(event) = event {
            push_event(
                &mut self.io.core.actions,
                &mut self.io.core.health,
                self.io.core.min_level,
                event,
            );
        }
        Ok(())
    }
}

/// A final fresh signing release. No clock, I/O or credential values are exposed.
pub enum SigningTarget<'a, P> {
    Http {
        request: RequestId,
        pending: &'a mut P,
    },
    Socket {
        socket: SocketId,
    },
}

/// Exactly one final HTTP admission mode, fixed at engine construction.
/// Mutable scheduler admission cannot participate in an atomic nonce release.
pub enum HttpRelease<V: Venue> {
    Mutable(
        fn(
            &mut V,
            &mut V::Pending,
            &crate::request_context::HttpRelease,
        ) -> Result<crate::request_context::Admission, crate::request_context::Error>,
    ),
    NonceUnscheduled(
        fn(
            &V,
            &V::Pending,
            &crate::request_context::HttpRelease,
        ) -> Result<(), crate::request_context::Error>,
    ),
}

impl<V: Venue> Copy for HttpRelease<V> {}
impl<V: Venue> Clone for HttpRelease<V> {
    fn clone(&self) -> Self {
        *self
    }
}

/// One exchange implementation. All methods are synchronous and must not block.
const PUBLIC_FEED_UNAVAILABLE_TEXT: &str = "Live market data couldn’t connect; charts and order books aren’t updating. We’re still trying. If this continues, your network or region may be blocking the exchange.";
const PUBLIC_FEED_RECOVERED_TEXT: &str = "Live market data reconnected";

/// One notice per outage when no public socket opens. A connect timeout or a backoff
/// timer always delivers an event while a feed is failing, so `is_due` needs no timer.
#[derive(Default)]
struct PublicFeedWatch {
    attempts: std::collections::HashSet<SocketId>,
    serial: u64,
    seen_serial: u64,
    last_attempt: f64,
    last_check: Option<f64>,
    deadline: Option<f64>,
    noticed: bool,
}
impl PublicFeedWatch {
    const WAIT_MS: f64 = 20_000.;
    /// Longer than any public feed's backoff, so a feed retired on purpose stays quiet.
    const STILL_TRYING_MS: f64 = 17_000.;
    /// A silence this long is a suspension. A failing feed's own events can be 45 s apart
    /// (Kraken's public connect timeout; 30 s backoff caps) and a hidden tab's timers run once
    /// a minute, so anything shorter mistook a real outage for a wake and re-armed forever.
    const SUSPENDED_MS: f64 = 120_000.;

    fn attempted(&mut self, socket: SocketId) {
        self.attempts.insert(socket);
        self.serial += 1;
    }
    /// True when this open ends an outage that was noticed.
    fn opened(&mut self, socket: SocketId) -> bool {
        if !self.attempts.remove(&socket) {
            return false;
        }
        self.deadline = None;
        std::mem::take(&mut self.noticed)
    }
    fn closed(&mut self, socket: SocketId) {
        self.attempts.remove(&socket);
    }
    fn is_due(&mut self, now: f64) -> bool {
        if !now.is_finite() {
            return false;
        }
        // A silence longer than any failing feed's own event spacing means the engine was
        // suspended (a sleeping laptop): the feed has had no time to recover.
        let suspended = self
            .last_check
            .is_some_and(|last| now - last > Self::SUSPENDED_MS);
        self.last_check = Some(now);
        if suspended && self.deadline.is_some() {
            self.deadline = Some(now + Self::WAIT_MS);
        }
        if self.serial != self.seen_serial {
            self.seen_serial = self.serial;
            self.last_attempt = now;
            // Attempts made outside `handle` reach here late; one that already opened arms nothing.
            if self.deadline.is_none() && !self.noticed && !self.attempts.is_empty() {
                self.deadline = Some(now + Self::WAIT_MS);
            }
        }
        if self.deadline.is_none_or(|deadline| now < deadline) {
            return false;
        }
        self.deadline = None;
        self.noticed = !self.attempts.is_empty() || now - self.last_attempt < Self::STILL_TRYING_MS;
        self.noticed
    }
}

#[cfg(test)]
mod public_feed_watch_tests {
    use super::{PublicFeedWatch, SocketId};

    /// TEALSTREET-NEXT-ECW: `handle_command` and `start` open sockets without `is_due`,
    /// so the first `is_due` can follow that socket's own open. A later connect must
    /// still get the full wait rather than the remainder of that stale deadline.
    #[test]
    fn a_connect_that_opened_before_the_first_check_arms_no_deadline() {
        let mut watch = PublicFeedWatch::default();
        watch.attempted(SocketId(1));
        assert!(!watch.opened(SocketId(1)), "nothing was noticed");
        assert!(!watch.is_due(300.));
        watch.attempted(SocketId(2));
        assert!(!watch.is_due(19000.));
        assert!(
            !watch.is_due(20500.),
            "socket 2 had been connecting for 1.5 s"
        );
        assert!(!watch.is_due(38900.));
        assert!(
            watch.is_due(39000.),
            "socket 2 never opened in the full wait"
        );
    }

    #[test]
    fn a_connect_that_never_opens_is_noticed_once_after_the_wait() {
        let mut watch = PublicFeedWatch::default();
        watch.attempted(SocketId(1));
        assert!(!watch.is_due(0.));
        assert!(!watch.is_due(19900.));
        assert!(watch.is_due(20000.));
        watch.attempted(SocketId(1));
        assert!(!watch.is_due(45000.), "one notice per outage");
        assert!(watch.opened(SocketId(1)), "the noticed outage is over");
        watch.attempted(SocketId(1));
        assert!(!watch.is_due(50000.));
        assert!(
            watch.is_due(70000.),
            "a fresh outage after recovery is noticed again"
        );
    }

    /// TEALSTREET-NEXT-ECK/EDX: a laptop asleep past the wait woke and noticed the feed in
    /// the same second, before its reconnect had run. A silence longer than the wait means
    /// the engine was not running, so the feed gets the full wait after it resumes.
    #[test]
    fn a_wait_that_elapsed_while_the_engine_was_suspended_starts_again() {
        let mut watch = PublicFeedWatch::default();
        watch.attempted(SocketId(1));
        assert!(!watch.is_due(0.));
        assert!(!watch.is_due(8_000.));
        let woke = 8_000. + 8. * 3_600_000.;
        assert!(!watch.is_due(woke), "the wait ran out while suspended");
        assert!(!watch.is_due(woke + 19_900.));
        assert!(
            watch.is_due(woke + 20_000.),
            "still failing a full wait after waking"
        );

        let mut recovered = PublicFeedWatch::default();
        recovered.attempted(SocketId(1));
        assert!(!recovered.is_due(0.));
        assert!(!recovered.is_due(woke));
        recovered.opened(SocketId(1));
        assert!(
            !recovered.is_due(woke + 20_000.),
            "reconnected after waking"
        );
    }

    /// A blackholed feed's only events are its own timers. Review of #3922: when they are
    /// further apart than the wait (Kraken's 45 s public connect timeout, a 22.5-30 s capped
    /// backoff, a hidden tab's once-a-minute timers) each one looked like a wake.
    #[test]
    fn a_feed_whose_own_events_are_slower_than_the_wait_is_still_noticed() {
        for spacing in [45_000., 25_000., 60_000.] {
            let mut watch = PublicFeedWatch::default();
            let mut now = 0.;
            let mut noticed = false;
            for socket in 1..=10 {
                watch.attempted(SocketId(socket));
                noticed |= watch.is_due(now);
                now += spacing;
                noticed |= watch.is_due(now);
                now += 10.;
                watch.closed(SocketId(socket));
                noticed |= watch.is_due(now);
            }
            assert!(noticed, "events {spacing} ms apart were never noticed");
        }
    }
}

#[path = "unknown_outcome.rs"]
mod unknown_outcome;
pub use unknown_outcome::{
    EngineUnknownOutcome, SETTING_GUIDANCE, UNKNOWN_HTTP_OUTCOME_TEXT, UNKNOWN_OUTCOME_TEXT,
    UnknownOutcomeTelemetry,
};

pub trait Venue {
    /// Optional summary after outcome projection, preceding the command failure
    /// and its warnings. Their original detail remains as context; facts are read-only.
    fn command_failure_summary(_error: &VenueError) -> Option<String>
    where
        Self: Sized,
    {
        None
    }

    /// Optional static telemetry for an engine-sealed Unknown. Receives no venue,
    /// Cx, Store, Context or journal authority; returns only a bounded log event.
    fn unknown_outcome_telemetry() -> Option<UnknownOutcomeTelemetry>
    where
        Self: Sized,
    {
        None
    }

    fn address_nonce_domain(&self) -> Option<&'static crate::nonce::NonceDomain> {
        None
    }
    fn public_address_slots(&self) -> AddressSetupSlots {
        AddressSetupSlots::None
    }
    /// Slots whose public key a host-answered provider binds at setup, in place
    /// of an address; a venue declares at most one of the two.
    fn public_key_setup(&self) -> Option<(AddressSetupSlots, crate::signing::Algorithm)> {
        None
    }
    /// Read-only native evidence from an unproven managed mutation envelope.
    /// Exact SDK identity namespaces must be validated by the native codec.
    fn unproven_http_evidence(
        &self,
        _pending: &Self::Pending,
        _response: Response<'_>,
        _evidence: &mut crate::request_context::UnprovenEvidence,
    ) {
    }

    /// Rate-limit bookkeeping for a validated delivery, before its Unknown seal.
    /// Use raw `now` for scheduling, calibrated `protocol_now` for absolute dates.
    /// No Cx: this cannot send, publish financial rows or complete a command.
    fn observe_unproven_http_response(
        &mut self,
        _now: f64,
        _protocol_now: f64,
        _pending: &Self::Pending,
        _response: Response<'_>,
    ) {
    }

    /// Drop only this generation's native command planning after the engine
    /// has sealed and retired it. No Store, response or completion authority.
    fn discard_unproven_http_command(&mut self, _owner: crate::request_context::Owner) {}

    /// Link bounded independent cancellation cleanup only for adopting venues.
    fn independent_write_plans() -> bool
    where
        Self: Sized,
    {
        false
    }

    /// Native queues need their own retirement adapter; other venues omit it.
    fn native_independent_write_plans() -> bool
    where
        Self: Sized,
    {
        false
    }

    /// Compose unresolved leg warnings at expiry; the view cannot send.
    fn independent_write_expired(
        &mut self,
        _cx: &Cx<'_, Self::Pending>,
        _owner: crate::request_context::Owner,
        error: VenueError,
    ) -> VenueError {
        error
    }

    /// Finish retained queues outside another command's HTTP delivery.
    /// Context validation and journal projection still govern every completion.
    fn finish_deferred_commands(&mut self, _cx: &mut Cx<'_, Self::Pending>) {}

    /// The engine retired this tracked Read root at its deadline. `pending`
    /// holds the continuations of its outstanding requests, already discarded
    /// from transport. Drop them and any queued continuation for `owner`; the
    /// engine seals the command itself. No Cx: no completion, send or Store.
    fn read_root_retired(
        &mut self,
        _owner: crate::request_context::Owner,
        _pending: Vec<Self::Pending>,
    ) {
    }

    /// Discard only continuation state matching this exact retired generation.
    /// This cleanup hook has no Store, response, command or I/O authority.
    #[cfg(feature = "http-plans")]
    fn on_http_owner_retired(&mut self, _owner: &crate::request_context::HttpOwnerRetirement) {}

    /// Cleanup may return one already-parked successor, without Cx authority.
    /// The engine validates it only after this exact retirement completes.
    #[cfg(feature = "http-plans")]
    fn on_http_owner_retired_preflight(
        &mut self,
        owner: &crate::request_context::HttpOwnerRetirement,
    ) -> Option<crate::request_context::Preflight> {
        self.on_http_owner_retired(owner);
        None
    }

    /// One exact retained owner is active after the outer event has unwound.
    /// Returning without a terminal, submitted read or Plan fails that owner.
    #[cfg(feature = "http-plans")]
    fn on_http_preflight_ready(
        &mut self,
        _cx: &mut Cx<'_, Self::Pending>,
        _preflight: &crate::request_context::Preflight,
    ) {
    }

    /// Typed readiness after actual HTTP scope exit. The engine marks due slots
    /// once before this callback; no delivery/publication authority is lent.
    #[cfg(feature = "http-plans")]
    fn on_http_plan_ready(
        &mut self,
        _cx: &mut Cx<'_, Self::Pending>,
        _plan: &crate::request_context::Plan,
    ) {
    }

    /// An engine-bounded condition wait expired, in failure custody. Fail the
    /// owner here; returning without a terminal seals it once as NotSent.
    #[cfg(feature = "condition-waits")]
    fn on_condition_wait_expired(
        &mut self,
        _cx: &mut Cx<'_, Self::Pending>,
        _owner: &crate::request_context::ConditionOwner,
        _error: VenueError,
    ) {
    }

    fn http_read_class(&self, _pending: &Self::Pending) -> HttpReadClass {
        HttpReadClass::Normal
    }

    /// Bounded native correlation metadata only. No credential, outbound packet
    /// or recipe may be retained here. Managed mutations require this codec.
    fn capture_http_reconciliation(
        &self,
        _pending: &Self::Pending,
    ) -> Result<crate::request_context::ReconciliationData, crate::request_context::Error> {
        Err(crate::request_context::Error::Invalid)
    }

    /// Pure late response codec, separate from ordinary reducers. Immutable
    /// venue access and the restricted view cannot reopen a command or publish
    /// authentication/retry/scheduler state or clear an order-lock fence.
    fn reconcile_http(
        &self,
        _cx: &mut crate::request_context::Reconciliation<'_>,
        _data: &crate::request_context::ReconciliationData,
        _response: Response<'_>,
    ) {
    }

    /// Called only while preparing a Session-bound managed request: the one
    /// place the session headers (an `Authorization`, or a session id plus its
    /// cookie) are copied. No I/O, `Cx` or state change.
    fn session_bearer(&self, _generation: u64) -> crate::request_context::SessionBearer {
        crate::request_context::SessionBearer::NotReady
    }

    /// The current revision only, or `None` when not ready: the claim-time
    /// fence, and the signed path's readiness check before provider work. It
    /// must not touch, clone or allocate the session headers; one revision
    /// covers the whole header set.
    fn session_bearer_revision(&self, _generation: u64) -> Option<u64> {
        None
    }

    /// Fixed per-engine send-group floors; individual attempts may only extend
    /// the gap following their physical transport handoff.
    fn http_pacing(&self) -> &[crate::request_context::Pacing] {
        &[]
    }
    /// The exchange's documented order limit, when one order goes per request. The engine
    /// spaces every placement of several orders inside it (`order_pace`).
    fn order_limit(&self) -> Option<crate::OrderLimit> {
        None
    }
    /// Flat immutable sets share the registered primitive clocks.
    fn http_pacing_sets(&self) -> &[crate::request_context::PacingSet] {
        &[]
    }

    /// Whether a Business socket carries account orders, so that losing it leaves the order list
    /// stale as losing a Private one does.
    fn business_carries_orders() -> bool
    where
        Self: Sized,
    {
        false
    }

    /// Whether this venue uses managed sockets. Engine<V> reads it statically,
    /// so a venue that does not declare it compiles every managed path out.
    #[inline]
    fn managed_sockets() -> bool
    where
        Self: Sized,
    {
        false
    }

    /// Whether this venue uses HTTP mutation barrier groups. Engine<V> reads it
    /// statically, so a venue that does not declare it compiles group paths out.
    #[inline]
    fn http_mutation_barriers() -> bool
    where
        Self: Sized,
    {
        false
    }

    /// Whether placement sends a stop-loss or take-profit whose `price` differs from its
    /// `triggerPrice` as a native stop-limit (TEAL-1178). The engine refuses that order
    /// `NotSent` elsewhere; a declaring venue formats `PlaceOrderOpts::stop_limit_price`.
    #[inline]
    fn places_stop_limits(&self) -> bool {
        false
    }

    /// How placement takes a limit or market order carrying a `triggerPrice` (TEAL-1194). An
    /// adapter that ignores the trigger would put it straight on the book, so the default refuses.
    #[inline]
    fn trigger_entries(&self) -> crate::model::TriggerEntries {
        crate::model::TriggerEntries::Unsupported
    }

    /// Whether every write a command makes is a managed request owned by that command's entry
    /// (or an execution it joins), so a host send authority reaches it (TEAL-872). A venue with
    /// any unmanaged command write (`Cx::request` plus a legacy signing selection) keeps false,
    /// and `Engine::set_command_authority` refuses it: a host cannot fence that venue's writes.
    /// A venue declaring it cannot mint command repairs or admit native independent writes.
    #[inline]
    fn fences_command_writes() -> bool
    where
        Self: Sized,
    {
        false
    }

    /// The fee this account's orders add to the market's maker and taker rates, as a fraction of
    /// notional: a builder fee. Fixed at construction.
    fn added_fee_rate(&self) -> f64 {
        0.0
    }

    /// Whether every working order this venue reports but cannot read reaches the user as
    /// `orders.unreadable` while it keeps the order list stale (`Cx::order_unreadable`, TEAL-935).
    /// Only such a venue's stale list holds the hosted resident Auto SL: elsewhere it would wait
    /// silently, so it keeps reading a loaded list.
    #[inline]
    fn reports_unreadable_orders() -> bool
    where
        Self: Sized,
    {
        false
    }

    /// Notices told once whose cause still stands, each naming its order in `orderId`. A native host
    /// replays one to a joining client until some client has heard it (TEAL-1424).
    fn standing_notices(&self) -> Vec<LogEvent> {
        Vec::new()
    }

    /// Whether this venue may open HTTP Preflights (and so Plans). Engine<V> reads
    /// it statically: a venue declaring false compiles the per-event Plan sweeps
    /// out and cannot open a Preflight. Plan adopters keep the default.
    #[inline]
    fn http_plans() -> bool
    where
        Self: Sized,
    {
        true
    }

    /// Retire native deferred/queued cancellation state after its engine bound.
    /// Physical requests have already been retired; this cannot extend the lease.
    fn on_native_independent_expired(
        &mut self,
        _cx: &mut Cx<'_, Self::Pending>,
        _owner: crate::request_context::Owner,
        _error: VenueError,
    ) {
    }

    /// Render a journal-classified write failure and its warnings at publication.
    /// The callback sees the final outcome and can change only text; reads and
    /// successful writes do not call it. No I/O or completion authority is lent.
    fn write_failure_text() -> Option<fn(&VenueError) -> String>
    where
        Self: Sized,
    {
        None
    }

    /// The venue's one FIFO release domain, if any. Its group must be registered
    /// in `http_pacing`; the engine stamps it onto every member Context.
    #[cfg(feature = "release-domains")]
    #[inline]
    fn http_release_domain() -> Option<crate::request_context::ReleaseDomain>
    where
        Self: Sized,
    {
        None
    }
    /// Immutable nonce capability; the engine captures its permission at construction.
    /// This selector grants no claim or release authority.
    #[inline]
    fn dispatch_nonce() -> bool
    where
        Self: Sized,
    {
        false
    }

    /// Captured once at engine construction; the two admission modes are exclusive.
    fn http_release() -> HttpRelease<Self>
    where
        Self: Sized,
    {
        HttpRelease::Mutable(|_, _, _| Ok(crate::request_context::Admission::Unscheduled))
    }

    /// Pure veto at a single request's final claim; reads current Store only.
    /// No I/O, interior mutation or scheduling; Err must name a NotSent cause.
    /// A refusal follows normal claim cleanup before any physical release.
    fn http_release_veto(
        &self,
        _store: &Store,
        _pending: &Self::Pending,
        _release: &crate::request_context::HttpRelease,
    ) -> Result<(), VenueError> {
        Ok(())
    }

    /// Explicit pure group admission; the default refuses group support.
    /// Implementations must not mutate state, schedule work or use interior
    /// mutability here. This first contract accepts only Unscheduled.
    #[cfg(feature = "http-mutation-barriers")]
    fn prepare_group_http_release(
        &self,
        _pending: &Self::Pending,
        _release: &crate::request_context::HttpRelease,
    ) -> Result<crate::request_context::Admission, crate::request_context::Error> {
        Err(crate::request_context::Error::Invalid)
    }

    /// Typed setup/bind/denial failures are pre-send facts, distinct from a
    /// transport failure after release. Read schedulers can retire denied work
    /// neutrally rather than count another network/authentication failure.
    fn on_http_preparation_failed(
        &mut self,
        cx: &mut Cx<'_, Self::Pending>,
        pending: Self::Pending,
        _reason: crate::request_context::Error,
        error: VenueError,
    ) {
        cx.with_startup_request_failure(pending, error, |cx, pending, error| {
            self.on_sign_error(cx, pending, error);
        });
    }

    /// Reconcile writes whose outcome is unknown: issue a fresh order read for
    /// these symbols (`None`: all) and report it through `orders_reconciled`.
    /// The engine asks once per uncertain seal, after any rate-limit wait, and
    /// re-asks with backoff while a fence stands (`Cx::reconcile_reask`).
    fn reconcile_uncertain(
        &mut self,
        _cx: &mut Cx<'_, Self::Pending>,
        _symbols: Option<&[String]>,
    ) {
    }

    /// Every complete orders read commits its covers through
    /// `Cx::commit_orders_read*`, so a data source answers `RefreshOrders` by
    /// reading through `reconcile_uncertain` (the page's bounded ask).
    /// Read-only targets retained by a retired cancel owner, before its source ask.
    #[cfg(feature = "command-bitget")]
    fn take_source_cancel_checks(&mut self) -> Vec<crate::model::CancelOrderRef> {
        vec![]
    }

    fn refreshes_orders(&self) -> bool {
        false
    }

    /// Read one gone order's own final status and answer `Cx::gone_order_read` with the
    /// read's token, whatever happens to the read. Called outside any command entry, one
    /// order at a time (`crate::gone_order`).
    #[cfg(feature = "gone-orders")]
    fn read_gone_order(
        &mut self,
        cx: &mut Cx<'_, Self::Pending>,
        read: crate::gone_order::GoneRead,
    ) {
        cx.gone_order_read(read.token, None);
    }

    /// A `RefreshOrders` ask at a source whose reads prove no cover
    /// (`refreshes_orders` false): read soon if it can, bounding its own rate.
    /// It opens no epoch, grants no authority, and the ask is answered at once.
    fn refresh_uncovered_orders(&mut self, _cx: &mut Cx<'_, Self::Pending>) {}

    /// Whether an explicit symbol belongs to this source's orders census.
    fn refreshes_orders_symbol(&self, _symbol: &str) -> bool {
        true
    }

    /// Whether a tokenized refresh can prove an account-wide orders census.
    fn refreshes_account_orders(&self) -> bool {
        self.refreshes_orders()
    }

    /// A repair root ended or a snapshot mint was refused. Runs outside any
    /// command entry, like `reconcile_uncertain`; it grants no new authority.
    #[cfg(feature = "repair-mutations")]
    fn on_repair_notice(
        &mut self,
        _cx: &mut Cx<'_, Self::Pending>,
        _notice: crate::repair::RepairNotice<'_>,
    ) {
    }

    /// A Plan Slot parked on a Session ended unissued because the Session was
    /// retired or failed. This runs in that Plan's ready custody: re-park the Slot
    /// on another live Session, or fail the Plan. Nothing was sent for it.
    #[cfg(feature = "http-plans")]
    fn on_plan_session_wait_ended(
        &mut self,
        cx: &mut Cx<'_, Self::Pending>,
        plan: &crate::request_context::Plan,
        pending: Self::Pending,
        error: VenueError,
    ) {
        let _ = plan;
        self.on_session_wait_expired(cx, pending, error);
    }

    /// A retained Preflight read parked on a Session ended unissued because the
    /// Session was retired or failed. This runs in that Preflight's ready
    /// custody: re-park on another live Session, or finish or fail the Preflight.
    #[cfg(feature = "http-plans")]
    fn on_preflight_session_wait_ended(
        &mut self,
        cx: &mut Cx<'_, Self::Pending>,
        preflight: &crate::request_context::Preflight,
        pending: Self::Pending,
        error: VenueError,
    ) {
        let _ = preflight;
        self.on_session_wait_expired(cx, pending, error);
    }

    /// A session waiter reached its owner's original deadline before the venue
    /// drained it. Nothing was sent for that owner.
    fn on_session_wait_expired(
        &mut self,
        cx: &mut Cx<'_, Self::Pending>,
        pending: Self::Pending,
        error: VenueError,
    ) {
        self.on_http_preparation_failed(
            cx,
            pending,
            crate::request_context::Error::TimedOut,
            error,
        );
    }

    /// Defer symbol cancellation until placement native identities are known.
    fn guard_pending_placements(&self) -> bool {
        false
    }
    /// Prevent overlapping precomputed amendments and cancellations.
    fn guard_order_mutations(&self) -> bool {
        false
    }
    /// `on_command` answers `CancelOrdersWithSymbols`, planning or refusing it. A
    /// venue that would drop it unanswered gets it refused before it takes a lock:
    /// a dropped one held the order lock, blocking cancel-all until restart (#3850).
    fn answers_cancel_with_symbols(&self) -> bool {
        self.capabilities().cancel_with_symbols
    }
    /// The engine gives this venue a cancel of several orders in parts, so a refusal about
    /// one order never keeps another from its cancel (TEAL-1306). Only for a venue that
    /// refuses with `NotSent` before anything went out.
    #[cfg(feature = "cancel-split")]
    fn splits_cancels() -> bool
    where
        Self: Sized,
    {
        false
    }
    /// Which cancels may share one part. The default sends each order on its own.
    #[cfg(feature = "cancel-split")]
    fn cancel_group(&self, _order: &crate::model::Order) -> crate::cancel_split::CancelGroup {
        crate::cancel_split::CancelGroup::ALONE
    }
    /// Whether a part of which nothing could leave is tried again in halves rather than each family
    /// alone. Only for a venue whose shared cancel treats every order as its own cancel would.
    #[cfg(feature = "cancel-split")]
    fn halves_unsent_cancels() -> bool
    where
        Self: Sized,
    {
        false
    }
    /// An unclear answer about one order leaves the cancels after it unsent.
    #[cfg(feature = "cancel-split")]
    fn unclear_cancel_stops_the_rest() -> bool
    where
        Self: Sized,
    {
        false
    }
    /// What an entry shares with the stop-loss and take-profit orders its cancel also ends, for
    /// a venue that links them by client ID. They then stay in one part, as `parent_id` rows do.
    #[cfg(feature = "cancel-split")]
    fn cancel_family(&self, _order: &crate::model::Order) -> Option<String> {
        None
    }
    /// The same for an order whose placement the venue accepted but whose row has not arrived,
    /// when it can be cancelled by this ID. `None` for any other ID.
    #[cfg(feature = "cancel-split")]
    fn acknowledged_cancel_family(&self, _id: &str) -> Option<String> {
        None
    }
    /// A symbol's cancel ends well while a late row still lists an order that is already cancelled:
    /// the exchange has a request for the whole symbol, or the venue's own list leaves such an order
    /// out or goes on past it. Elsewhere the engine names only the orders that are left, by ID.
    fn symbol_cancel_passes_cancelled(&self) -> bool {
        false
    }
    /// A symbol's cancel built from the venue's own rows (`symbol_cancel_misses_unseen`) also names
    /// every accepted order without one. Elsewhere the engine cancels such an order by its ID.
    fn symbol_cancel_names_accepted(&self) -> bool {
        false
    }
    /// A symbol's cancel leaves an open order that our own list lacks: it is built from that list, or
    /// the exchange's request leaves stops. The engine then has the list read (`reconcile_uncertain`)
    /// after it, cancels what that adds and looks again; `orders_reconciled` must follow each whole read.
    fn symbol_cancel_needs_list(&self) -> bool {
        false
    }
    /// The engine can have the open orders of the whole account read at once.
    fn lists_whole_account(&self) -> bool {
        true
    }
    /// The exchange has a request that cancels every order of the account (`CancelAccountOrders`).
    /// Elsewhere the engine answers that from the whole order list, where `nuke_account_cancel` says it
    /// can: `orders_reconciled` must then follow each whole read of the account.
    fn cancels_whole_account(&self) -> bool {
        false
    }
    /// The venue puts a cancel-all ahead of its own queued placements and waits for those under way
    /// itself, so it always gets one as it came. Such a venue needs no `cancel-split`, but a build
    /// with others has it.
    fn runs_own_cancel_all(&self) -> bool {
        false
    }
    /// `asked` cancels an order that the cancel `running` already has, and gets its answer. If
    /// `running` still waits in the venue's own queue, it belongs where `asked` would now stand.
    fn cancel_asked_again(
        &mut self,
        _cx: &mut Cx<'_, Self::Pending>,
        _running: CommandId,
        _asked: &Command,
    ) where
        Self: Sized,
    {
    }
    /// `guard_order_mutations` for one command, for a venue that serializes only
    /// the mutations whose own steps (such as a cancel-then-replace) must not overlap.
    fn guards_order_mutation(&self, _store: &Store, _command: &Command) -> bool {
        false
    }
    /// Data source: the venue-private state a frame-fed engine's writes need and
    /// the store does not hold (the VENUE_STATE frame section), in the venue's
    /// own compact encoding. `None` when the venue needs none.
    fn export_venue_state(&self) -> Option<Vec<u8>> {
        None
    }
    /// [`Venue::export_venue_state`] for a venue that exports only the rows
    /// the source's store still needs, such as those of open orders.
    fn export_venue_state_for(&self, _store: &crate::store::Store) -> Option<Vec<u8>> {
        self.export_venue_state()
    }
    /// Frame-fed: apply a data source's VENUE_STATE section.
    fn apply_venue_state(&mut self, _cx: &mut Cx<'_, Self::Pending>, _state: &[u8]) {}
    /// Venue state the host keeps across an engine restart and gives the next
    /// engine for the same account (`crate::restart_state`). `None` when the
    /// venue keeps none.
    fn export_restart_state(&mut self, _store: &crate::store::Store) -> Option<Vec<u8>> {
        None
    }
    /// Restore [`Venue::export_restart_state`]'s payload, already checked to
    /// belong to this engine's account. A refusal applies nothing.
    fn restore_restart_state(
        &mut self,
        _store: &crate::store::Store,
        _state: &[u8],
    ) -> Result<(), crate::restart_state::Refusal> {
        Err(crate::restart_state::Refusal::Malformed)
    }
    /// How many restart links this engine holds now, for diagnostics only.
    fn restart_link_count(&self) -> Option<u32> {
        None
    }
    /// How many restart links were dropped for room while maybe still in use.
    fn restart_links_dropped(&self) -> Option<u32> {
        None
    }
    /// Host scheduling reply for an unissued background intent; zero negotiates support.
    fn on_background_read_admission(
        &mut self,
        _cx: &mut Cx<'_, Self::Pending>,
        _token: u32,
        _expires_at: f64,
    ) {
    }
    /// Frame-fed: after each ingested frame, derive or prune venue state from
    /// the store (orders, positions, loaded flags).
    fn on_frame_ingested(&mut self, _cx: &mut Cx<'_, Self::Pending>) {}
    /// Data source: re-read the settings a frame-fed engine changed, for
    /// `symbol` or (`None`) the account, through the venue's own config reads.
    fn refresh_settings(&mut self, _cx: &mut Cx<'_, Self::Pending>, _symbol: Option<&str>) {}
    /// Cancel and amend route only through stored orders: hold one naming an
    /// acknowledged placement until the store has it (`placement_acks`).
    fn cancel_needs_stored_order(&self) -> bool {
        false
    }
    /// A placement may answer with its client id, so a cancel or amend may name one. It is
    /// swapped for the listed row's id before any check, lock or venue sees it (TEAL-1124).
    fn orders_named_by_client_id(&self) -> bool {
        false
    }
    /// The venue judges this stop or take profit edit's trigger itself: it may turn
    /// the order into the other kind by where the new price lies, or check a native
    /// kind the stored one does not show. The engine then keeps only its implausible-price guard.
    fn judges_protective_amend(&self, _store: &Store, _order: &crate::model::Order) -> bool {
        false
    }
    /// Whether this edit of a stop or take profit leaves as one request that changes the order in
    /// place, or keeps the old stop until the new one is listed. The engine lets only such an
    /// edit go while another order on the symbol is unconfirmed: one that cancels first could
    /// lose the stop with its answer (TEAL-1409). `order.reduce_only` must be the exchange's own
    /// word where this says `true`, never worked out from the order's side.
    fn moves_stop_in_place(
        &self,
        _store: &Store,
        _order: &crate::model::Order,
        _amount: Option<f64>,
    ) -> bool {
        false
    }

    /// Whether the stop or take profit attached to entry `order` covers the whole position. No
    /// stop is known to be another order than such an entry while it is unconfirmed.
    fn entry_stop_covers_position(
        &self,
        _store: &Store,
        _order: &crate::model::PlaceOrderOpts,
    ) -> bool {
        false
    }

    /// Refuse a placement or amend on a symbol whose earlier placement is
    /// Unknown until a fresh order read resolves it. Opt in only when
    /// `reconcile_uncertain` starts that read at once, so the fence is short-lived.
    fn fence_uncertain_placements(&self) -> bool {
        false
    }

    /// The venue's name in refusals the engine words for it ("below Bybit's minimum").
    fn display_name(&self) -> Option<&str> {
        None
    }

    /// The stored price may be old because nothing streams this ticker
    /// (`ticker_interest`). It is read again before an order is priced from it.
    fn ticker_stale(&self, _store: &Store, _symbol: &str, _now: f64) -> bool {
        false
    }

    /// The smallest order on `market`, in this venue's order-amount units. The
    /// engine refuses a placement or amend whose rounded size is below it.
    fn order_minimum(
        &self,
        market: &crate::model::Market,
        _kind: crate::model::OrderType,
    ) -> crate::order_minimum::OrderMinimum {
        crate::order_minimum::OrderMinimum::of_market(market)
    }

    /// Whether the engine rounds opening orders down to [`Self::order_minimum`]'s step
    /// (TEAL-1400). Off only where that step is not known to be in the order's own unit.
    fn rounds_openings_down(&self) -> bool {
        true
    }

    /// What the engine's size checks need to know of this venue.
    fn size_rules(&self) -> crate::order_minimum::SizeRules<'_> {
        crate::order_minimum::SizeRules {
            rounds_down: self.rounds_openings_down(),
            sizeless_close: self.closes_whole_without_size(),
            close_stops_ignore_size: self.close_stops_ignore_size(),
            in_coins: &[],
            venue: self.display_name(),
        }
    }

    /// Whether a typed size of 0 on a plain order marked `close` closes the whole position
    /// here. The engine refuses it elsewhere (TEAL-1400).
    fn closes_whole_without_size(&self) -> bool {
        false
    }

    /// Whether a stop loss or take profit marked `close` closes the whole position here whatever
    /// its size says, so that a size too small to send does not refuse it.
    fn close_stops_ignore_size(&self) -> bool {
        false
    }

    /// What this venue answers beyond the common commands; the engine gates
    /// option and symbol-routed commands from it.
    fn capabilities(&self) -> Capabilities {
        Capabilities::BASE
    }

    /// Conservative account subscription capacity for hosts that accept several
    /// clients. A host must refuse a larger configured account limit before
    /// startup; None leaves its deployment limit unchanged. This does not
    /// enlarge any managed feed's frame or interest budget.
    fn max_account_subscriptions() -> Option<usize>
    where
        Self: Sized,
    {
        None
    }
    /// Per-request continuation: what to do with the response.
    type Pending;
    /// Native accounting only: queued jobs and shared session authentication can name
    /// write prerequisites. This grants no execution or signing authority.
    #[cfg(not(target_arch = "wasm32"))]
    fn http_budget_write_owned(&self, _pending: &Self::Pending) -> Option<bool> {
        None
    }
    /// The command whose venue change an unmanaged request carries, so a host can keep
    /// that command's send authority. `None` for reads and shared prerequisites.
    fn http_write_command(&self, _pending: &Self::Pending) -> Option<CommandId> {
        None
    }
    /// Observe typed final authentication evidence without changing retry or state.
    /// Unknown, malformed, stale and intermediate retry responses return `None`.
    fn account_auth_outcome(
        &self,
        _pending: &Self::Pending,
        _response: &Response<'_>,
        _now: f64,
        _store: &Store,
    ) -> Option<AuthOutcome> {
        None
    }
    /// Update only pending metadata using the actual stamp/expiry released.
    /// This is not evidence of transport delivery or venue acceptance.
    fn on_signing_receipt(
        &mut self,
        _target: SigningTarget<'_, Self::Pending>,
        _receipt: crate::signing::SignReceipt,
    ) {
    }
    /// Observe exact final-release clock metadata; this grants no transport right.
    fn on_signing_release(
        &mut self,
        target: SigningTarget<'_, Self::Pending>,
        release: crate::SigningRelease,
    ) {
        self.on_signing_receipt(target, release.receipt());
    }
    /// The host proved this released request never reached the venue: it never left the host
    /// (`Engine::http_not_sent`), or our own proxy refused it before forwarding. Its slot is free.
    /// Undo what `on_signing_release` recorded; `on_http_preparation_failed` follows.
    fn on_release_withdrawn(&mut self, _request: RequestId, _pending: &mut Self::Pending) {}
    /// Shared dispatch signing failure, typed before transport. Composite jobs
    /// retain earlier attempt outcomes when projecting this attempted notSent.
    fn on_sign_error(
        &mut self,
        cx: &mut Cx<'_, Self::Pending>,
        pending: Self::Pending,
        error: VenueError,
    ) {
        cx.with_startup_request_failure(pending, error, |cx, pending, error| {
            self.on_sign_failed(cx, pending, &error.message);
        });
    }
    /// Delegated signing failed before an HTTP write could reach the venue.
    fn on_sign_failed(
        &mut self,
        cx: &mut Cx<'_, Self::Pending>,
        pending: Self::Pending,
        error: &str,
    ) {
        self.on_request_failed(cx, pending, error);
    }

    #[cfg(feature = "managed-sockets")]
    fn socket_control(
        &self,
        _store: &Store,
        _feed: crate::socket_lifecycle::FeedId,
        _authenticated: bool,
        _text: &str,
    ) -> crate::socket_lifecycle::Control {
        crate::socket_lifecycle::Control::Other
    }
    /// Optional managed-socket behaviour this venue uses; FULL unless narrowed.
    #[cfg(feature = "managed-sockets")]
    /// An associated function, not a const, so `Venue` stays dyn compatible.
    #[inline]
    fn socket_capabilities() -> crate::socket_lifecycle::SocketCapabilities
    where
        Self: Sized,
    {
        crate::socket_lifecycle::SocketCapabilities::FULL
    }
    #[cfg(feature = "managed-sockets")]
    fn socket_startup_ready(&self, _store: &Store) -> bool {
        false
    }
    #[cfg(feature = "managed-sockets")]
    fn on_socket_event(
        &mut self,
        _cx: &mut Cx<'_, Self::Pending>,
        _event: crate::socket_lifecycle::LifecycleEvent,
    ) -> Result<(), crate::socket_lifecycle::SocketError> {
        Err(crate::socket_lifecycle::SocketError::NotPermitted)
    }
    #[cfg(feature = "managed-sockets")]
    fn on_socket_interests_released(
        &mut self,
        _cx: &mut Cx<'_, Self::Pending>,
        _epoch: crate::socket_lifecycle::Epoch,
        _pending: Self::Pending,
    ) -> Result<(), crate::socket_lifecycle::SocketError> {
        Ok(())
    }
    #[cfg(feature = "managed-sockets")]
    fn encode_socket_interests(
        &self,
        _store: &Store,
        _feed: crate::socket_lifecycle::FeedId,
        _subscribe: bool,
        _items: &[crate::socket_lifecycle::Interest],
        _emit: &mut dyn FnMut(
            crate::socket_lifecycle::EncodedBatch,
        ) -> Result<(), crate::socket_lifecycle::SocketError>,
    ) -> Result<(), crate::socket_lifecycle::SocketError> {
        Err(crate::socket_lifecycle::SocketError::NotPermitted)
    }
    /// The managed feed and interest key this venue streams `topic` on, for
    /// `Command::RepairSubscription`. `None` means the venue cannot name it.
    #[cfg(feature = "managed-sockets")]
    fn subscription_interest(
        &self,
        _store: &Store,
        _topic: &SubscriptionTopic,
    ) -> Option<(crate::socket_lifecycle::FeedId, String)> {
        None
    }
    /// Every managed feed and interest key `topic` streams on, for a venue
    /// whose one topic subscribes several native streams.
    #[cfg(feature = "managed-sockets")]
    fn subscription_interests(
        &self,
        store: &Store,
        topic: &SubscriptionTopic,
    ) -> Vec<(crate::socket_lifecycle::FeedId, String)> {
        self.subscription_interest(store, topic)
            .into_iter()
            .collect()
    }
    /// Repair an unmanaged or withdrawn managed topic, or defer/explain an
    /// unnamed managed topic.
    /// Intent stays unchanged. `None` uses the engine's default refusal;
    /// `Some(Err)` names why this repair was refused.
    fn repair_subscription(
        &mut self,
        _cx: &mut Cx<'_, Self::Pending>,
        _topic: &SubscriptionTopic,
    ) -> Option<Result<(), String>> {
        None
    }
    fn start(&mut self, cx: &mut Cx<'_, Self::Pending>);
    /// Resume read lifecycles held by a deterministic relay-route refusal.
    fn on_reconnect_routes(&mut self, _cx: &mut Cx<'_, Self::Pending>) {}
    fn on_open(&mut self, cx: &mut Cx<'_, Self::Pending>, socket: SocketId);
    fn on_binary(&mut self, _cx: &mut Cx<'_, Self::Pending>, _socket: SocketId, _data: &[u8]) {}
    fn on_message(&mut self, cx: &mut Cx<'_, Self::Pending>, socket: SocketId, text: &str);
    fn on_close(&mut self, cx: &mut Cx<'_, Self::Pending>, socket: SocketId, code: u16);
    /// Opts in to `on_route_exhausted`; every other venue sees today's close.
    #[inline]
    fn route_exhaustion() -> bool
    where
        Self: Sized,
    {
        false
    }
    /// Every route was refused, so the host dialled nothing. Called only when
    /// `route_exhaustion` returns true.
    fn on_route_exhausted(&mut self, _cx: &mut Cx<'_, Self::Pending>, _socket: SocketId) {}
    fn on_response(
        &mut self,
        cx: &mut Cx<'_, Self::Pending>,
        pending: Self::Pending,
        response: Response<'_>,
    );
    /// One element of a streamed response's array (see [`Cx::request_streamed`]).
    fn on_item(
        &mut self,
        _cx: &mut Cx<'_, Self::Pending>,
        _pending: &mut Self::Pending,
        _item: &str,
    ) {
    }
    /// A complete envelope arrived without its expected streamed list. Venues
    /// may recognize business errors; successful missing lists still fail.
    fn on_stream_error(
        &mut self,
        cx: &mut Cx<'_, Self::Pending>,
        pending: Self::Pending,
        response: Response<'_>,
    ) {
        self.on_request_failed(
            cx,
            pending,
            &format!(
                "response did not contain the expected list: {}",
                response.body
            ),
        );
    }
    /// The streamed envelope itself was malformed. Kept distinct from transport
    /// failures so public startup reporting need not expose a raw body preview.
    fn on_stream_malformed(
        &mut self,
        cx: &mut Cx<'_, Self::Pending>,
        pending: Self::Pending,
        _status: u16,
        _headers: &str,
        error: &str,
    ) {
        // The venue answered but the stream broke (or is not UTF-8): a
        // malformed reply, never transport loss. Defaults reach on_request_failed.
        self.on_http_failed(cx, pending, malformed_body(error));
    }
    fn on_request_failed(
        &mut self,
        cx: &mut Cx<'_, Self::Pending>,
        pending: Self::Pending,
        error: &str,
    );
    /// A request that may have reached the venue failed without a usable
    /// response. `error.kind` is `Timeout` for engine deadline expiry,
    /// `Internal` for a delivered body (or managed write reply) the engine cannot
    /// decode, including a stream that breaks mid-array (the default
    /// `on_stream_malformed` forwards here), else `Network`.
    fn on_http_failed(
        &mut self,
        cx: &mut Cx<'_, Self::Pending>,
        pending: Self::Pending,
        error: VenueError,
    ) {
        self.on_request_failed(cx, pending, &error.message);
    }
    /// Exact native startup-set membership, sampled at issuance, never inferred
    /// from a URL or a missing section. Commands and metadata return NONE.
    fn startup_reads(_pending: &Self::Pending) -> crate::startup::Sections
    where
        Self: Sized,
    {
        crate::startup::Sections::NONE
    }

    /// Optional public stage facts for the nonterminal startup watchdog.
    fn startup_diagnostics(&self, _store: &Store) -> Vec<(&'static str, Value)> {
        Vec::new()
    }
    /// Native recovery may retry bootstrap reads, never commands or timers.
    /// Opt in only with a read-only implementation; false stops host rechecks.
    #[cfg(not(target_arch = "wasm32"))]
    fn rechecks_startup_reads() -> bool
    where
        Self: Sized,
    {
        false
    }
    #[cfg(not(target_arch = "wasm32"))]
    fn recheck_startup_reads(&mut self, _cx: &mut Cx<'_, Self::Pending>) -> bool {
        false
    }
    fn on_poll_scale(&mut self, _cx: &mut Cx<'_, Self::Pending>, _scale: f64) {}
    /// The host named the tickers it reads. A venue that streams by interest must add
    /// every symbol the account holds, works or has a feed open on; others ignore it.
    fn on_ticker_interest(&mut self, _cx: &mut Cx<'_, Self::Pending>, _interest: TickerInterest) {}
    /// The host learned the trader's builder rate. Only venues with per-trader rates act.
    fn on_builder_fee(&mut self, _fee: BuilderFee) {}
    /// Whether this symbol's stored `last` is a trade print. A venue that ever fills it
    /// with a mid or mark must say so; a price trigger never acts on one (TEAL-750).
    fn last_is_trade(&self, _store: &Store, _symbol: &str) -> bool {
        true
    }
    /// Revalue account-derived state after host-owned public prices change.
    fn on_public_feed(&mut self, _cx: &mut Cx<'_, Self::Pending>) {}
    fn on_timer(&mut self, cx: &mut Cx<'_, Self::Pending>, timer: TimerId);
    fn on_command(&mut self, cx: &mut Cx<'_, Self::Pending>, command: Command);
    /// Venue-specific actions; the engine never passes `Command::Venue` to `on_command`.
    fn on_venue_action(
        &mut self,
        cx: &mut Cx<'_, Self::Pending>,
        command: CommandId,
        _action: VenueAction,
    ) {
        unsupported_venue_action(cx, command);
    }
    fn book(&self, symbol: &str) -> Option<&Book>;
    /// Every subscribed book, including unsynchronized subscriptions.
    /// Snapshot frames clear subscriptions for which `book` returns `None`.
    fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_>;
}

/// Startup never hangs silently: sections still unloaded after this are named
/// in a visible notice, repeated on a slow cadence until they load (non-terminal).
const STARTUP_WATCH_MS: f64 = 60_000.0;
const EMPTY_CATALOGUE_WARNING: &str = "Venue returned an empty market catalogue; it was not applied and the previous catalogue is kept";
const STARTUP_REPEAT_MS: f64 = 300_000.0;

fn startup_sections(
    loaded: crate::model::Loaded,
    account: bool,
    public_feed: PublicFeedPolicy,
) -> [(&'static str, bool, bool); 5] {
    [
        ("markets", loaded.markets, true),
        (
            "tickers",
            loaded.tickers,
            !account && public_feed != PublicFeedPolicy::Disabled,
        ),
        ("balance", loaded.balance, account),
        ("orders", loaded.orders, account),
        ("positions", loaded.positions, account),
    ]
}

fn watch_startup<P>(
    cx: &mut Cx<'_, P>,
    started_at: Option<f64>,
    mut fields: Vec<(&'static str, Value)>,
) -> bool {
    let missing: Vec<&str> = startup_sections(
        cx.store.loaded(),
        cx.io.core.account_startup,
        cx.io.core.public_feed_policy,
    )
    .into_iter()
    .filter_map(|(name, done, required)| (required && !done).then_some(name))
    .collect();
    if missing.is_empty() {
        return false;
    }
    // Missing prices do not invalidate the loaded market identities.
    let level = if missing == ["tickers"] {
        Level::Warn
    } else {
        Level::Error
    };
    if let Some(started_at) = started_at {
        let elapsed = cx.now - started_at;
        if started_at.is_finite() && cx.now.is_finite() && elapsed.is_finite() && elapsed >= 0.0 {
            fields.push(("elapsedMs", elapsed.into()));
        }
    }
    fields.push(("deadlineMs", STARTUP_WATCH_MS.into()));
    cx.io.core.startup_causes.fields(&missing, &mut fields);
    cx.event(
        level,
        log_code::STARTUP_INCOMPLETE,
        format!(
            "Startup incomplete: still waiting for {}",
            missing.join(", ")
        ),
        fields,
    );
    true
}

pub struct Engine<V: Venue> {
    venue: V,
    http_release: HttpRelease<V>,
    store: Store,
    io: Io<V::Pending>,
    started: bool,
    /// Checked on handled events, so it adds no timer of its own.
    startup_watch_at: Option<f64>,
    startup_started_at: Option<f64>,
    /// Engine-owned wake-up for commands held by `placement_acks`, and its time.
    ack_timer: Option<(TimerId, f64)>,
    #[cfg(feature = "order-locks")]
    reconcile_timer: Option<(TimerId, f64)>,
    /// The next status read or bound of a held cancel.
    #[cfg(feature = "gone-orders")]
    gone_timer: Option<(TimerId, f64)>,
    /// Set while dispatching released commands, which must not be held again.
    releasing: bool,
    /// Frame-fed: the data source's market table, between ingested frames.
    ingest: crate::ingest::IngestState,
    /// Frame-fed: when each uncertain fence was raised, as (order-lock epoch,
    /// host time); a source frame lifts it only once written well after.
    #[cfg(feature = "order-locks")]
    fence_marks: Vec<(u64, f64)>,
    /// Frame-fed: holds taken over from an earlier engine, by symbol: the epoch
    /// each was sealed at, and when it ends even if no read ever covers it.
    #[cfg(feature = "order-locks")]
    carried_holds: Vec<(String, u64, f64)>,
    /// Frame-fed: the uncertain symbols `orders.held` last named.
    #[cfg(feature = "order-locks")]
    orders_held: Vec<String>,
    /// Frame-fed: the data source's clock minus this host's, in ms, as the
    /// host measured it (`None` until it has).
    source_clock_offset: Option<f64>,
    /// Frame-fed: the source's last snapshot advertised `order_read_covers`,
    /// so only its read covers lift a fence, never a frame's stamp.
    source_read_covers: bool,
    /// Data source: the VENUE_STATE bytes last sent, so unchanged state is not resent.
    venue_state_sent: Option<Vec<u8>>,
    shared_books: HashMap<String, Book>,
    shared_tickers: HashMap<String, crate::public_feed::PublicTicker>,
    shared_ticker_revision: u64,
    #[cfg(feature = "command-tracking")]
    commands_received: bool,
    #[cfg(feature = "book-deltas")]
    book_deltas: bool,
    #[cfg(feature = "book-deltas")]
    book_baselines: HashMap<String, BookBaseline>,
    #[cfg(feature = "book-deltas")]
    book_market_rows: Vec<(String, String)>,
}

#[cfg(feature = "book-deltas")]
struct BookBaseline {
    market: u32,
    id: String,
    book: Book,
}

/// The venue's declarations `Engine::new` needs, read once so the rest of
/// construction compiles once for every venue.
struct CoreSpec<'a> {
    quantity_units: crate::QuantityUnits,
    http_pacing: &'a [crate::request_context::Pacing],
    http_pacing_sets: &'a [crate::request_context::PacingSet],
    nonce_unscheduled: bool,
    #[cfg(feature = "order-locks")]
    fence_uncertain_placements: bool,
    #[cfg(feature = "release-domains")]
    release_domain: Option<crate::request_context::ReleaseDomain>,
    #[cfg(feature = "dispatch-nonce")]
    dispatch_nonce: bool,
    #[cfg(feature = "http-mutation-barriers")]
    http_mutation_barriers: bool,
    #[cfg(feature = "http-plans")]
    http_plans: bool,
    #[cfg(feature = "managed-sockets")]
    managed_sockets: bool,
    #[cfg(feature = "managed-sockets")]
    socket_capabilities: crate::socket_lifecycle::SocketCapabilities,
}

/// The venue-independent half of `Engine::new`: validated pacing, store and I/O core.
fn new_core(
    entropy: Option<crate::entropy::Entropy>,
    spec: CoreSpec<'_>,
) -> Result<(Store, IoCore), VenueError> {
    let entropy = entropy.ok_or_else(|| {
        VenueError::new("Engine entropy providers are required").kind(ErrorKind::InvalidInput)
    })?;
    let mut store = Store::default();
    store.set_quantity_units(spec.quantity_units);
    let http_pacing =
        crate::request_context::SendPacing::with_sets(spec.http_pacing, spec.http_pacing_sets)
            .map_err(|_| {
                VenueError::new("Invalid HTTP pacing policy").kind(ErrorKind::InvalidInput)
            })?;
    #[cfg(feature = "order-locks")]
    let order_locks =
        crate::order_locks::OrderLocks::fencing_placements(spec.fence_uncertain_placements);
    #[cfg(feature = "release-domains")]
    let release_domain = spec.release_domain;
    #[cfg(feature = "release-domains")]
    if let Some(domain) = release_domain {
        release_domain::validate(domain, &http_pacing).map_err(|_| {
            VenueError::new("Invalid HTTP release domain").kind(ErrorKind::InvalidInput)
        })?;
    }
    #[cfg(feature = "release-domains")]
    let (domain_queue, domain_held) = release_domain::reserve(release_domain.is_some())
        .map_err(|_| VenueError::new("HTTP release domain capacity unavailable"))?;
    let core = IoCore {
        entropy: Some(entropy),
        http_pacing,
        #[cfg(feature = "release-domains")]
        release_domain,
        #[cfg(feature = "release-domains")]
        domain_queue,
        #[cfg(feature = "release-domains")]
        domain_held,
        nonce_unscheduled: spec.nonce_unscheduled,
        #[cfg(feature = "dispatch-nonce")]
        nonce_enabled: spec.dispatch_nonce,
        #[cfg(feature = "http-mutation-barriers")]
        mutation_barriers_declared: spec.http_mutation_barriers,
        #[cfg(feature = "http-plans")]
        http_plans_declared: spec.http_plans,
        #[cfg(feature = "managed-sockets")]
        managed_sockets_declared: spec.managed_sockets,
        #[cfg(feature = "managed-sockets")]
        socket_capabilities: spec.socket_capabilities,
        #[cfg(feature = "order-locks")]
        order_locks,
        ..IoCore::default()
    };
    Ok((store, core))
}

impl<V: Venue> Engine<V> {
    /// `new`, held on the heap. The venue registry has one branch per venue, and a debug build
    /// keeps every branch's engine in that one frame: by value they filled a 2 MiB test stack.
    #[inline(never)]
    pub fn boxed(
        venue: V,
        entropy: Option<crate::entropy::Entropy>,
    ) -> Result<Box<Self>, VenueError> {
        Ok(Box::new(Self::new(venue, entropy)?))
    }

    pub fn new(venue: V, entropy: Option<crate::entropy::Entropy>) -> Result<Self, VenueError> {
        let http_release = V::http_release();
        let (store, mut core) = new_core(
            entropy,
            CoreSpec {
                quantity_units: venue.capabilities().quantity_units,
                http_pacing: venue.http_pacing(),
                http_pacing_sets: venue.http_pacing_sets(),
                nonce_unscheduled: matches!(http_release, HttpRelease::NonceUnscheduled(_)),
                #[cfg(feature = "order-locks")]
                fence_uncertain_placements: venue.fence_uncertain_placements(),
                #[cfg(feature = "release-domains")]
                release_domain: V::http_release_domain(),
                #[cfg(feature = "dispatch-nonce")]
                dispatch_nonce: V::dispatch_nonce(),
                #[cfg(feature = "http-mutation-barriers")]
                http_mutation_barriers: V::http_mutation_barriers(),
                #[cfg(feature = "http-plans")]
                http_plans: V::http_plans(),
                #[cfg(feature = "managed-sockets")]
                managed_sockets: V::managed_sockets(),
                #[cfg(feature = "managed-sockets")]
                socket_capabilities: V::socket_capabilities(),
            },
        )?;
        core.sockets.business_orders = V::business_carries_orders();
        core.order_pace.limit = venue.order_limit();
        core.independent_write_plans = V::independent_write_plans();
        core.native_independent_write_plans = V::native_independent_write_plans();
        core.fences_command_writes = V::fences_command_writes();
        core.write_failure_text = V::write_failure_text();
        core.unknown_outcome_telemetry = V::unknown_outcome_telemetry();
        core.command_failure_summary = V::command_failure_summary;
        Ok(Self {
            venue,
            http_release,
            store,
            io: Io {
                core,
                startup_reads: V::startup_reads,
                #[cfg(feature = "managed-sockets")]
                managed_close: V::managed_sockets().then_some(
                    Cx::<V::Pending>::managed_close
                        as for<'a> fn(&mut Cx<'a, V::Pending>, SocketId),
                ),
                ..Io::default()
            },
            started: false,
            startup_watch_at: None,
            startup_started_at: None,
            ack_timer: None,
            #[cfg(feature = "order-locks")]
            reconcile_timer: None,
            #[cfg(feature = "gone-orders")]
            gone_timer: None,
            releasing: false,
            ingest: Default::default(),
            #[cfg(feature = "order-locks")]
            fence_marks: Vec::new(),
            #[cfg(feature = "order-locks")]
            carried_holds: Vec::new(),
            #[cfg(feature = "order-locks")]
            orders_held: Vec::new(),
            source_clock_offset: None,
            source_read_covers: false,
            venue_state_sent: None,
            shared_books: HashMap::new(),
            shared_tickers: HashMap::new(),
            shared_ticker_revision: 0,
            #[cfg(feature = "command-tracking")]
            commands_received: false,
            #[cfg(feature = "book-deltas")]
            book_deltas: false,
            #[cfg(feature = "book-deltas")]
            book_baselines: HashMap::new(),
            #[cfg(feature = "book-deltas")]
            book_market_rows: Vec::new(),
        })
    }

    /// Trusted construction installs the provider handle; no key material enters the engine.
    /// Replacing it retires queued signing and unclaimed signed packets.
    pub fn set_signer(
        &mut self,
        signer: Option<crate::signing::Provider>,
    ) -> Result<(), VenueError> {
        if self.started {
            return Err(VenueError::new("Signer must be configured before startup")
                .kind(ErrorKind::InvalidInput));
        }
        #[cfg(feature = "address-nonce")]
        self.invalidate_address_setup()?;
        #[cfg(feature = "nonce-handoff")]
        self.invalidate_nonce_handoff();
        let changed = match (&self.io.core.signer, &signer) {
            (Some(previous), Some(next)) => !std::sync::Arc::ptr_eq(previous, next),
            (None, None) => false,
            _ => true,
        };
        if changed {
            self.io.core.signing.replace_provider();
        }
        self.io.core.signer = signer;
        Ok(())
    }
    pub fn signer(&self) -> Option<crate::signing::Provider> {
        self.io.core.signer.clone()
    }

    /// Trusted construction registers the same refs the venue holds, so
    /// command admission can resolve a slot without trusting the venue's claim.
    pub fn set_identities(
        &mut self,
        identities: crate::signing::Identities,
    ) -> Result<(), VenueError> {
        if self.started {
            return Err(
                VenueError::new("Identities must be configured before startup")
                    .kind(ErrorKind::InvalidInput),
            );
        }
        #[cfg(feature = "address-nonce")]
        self.invalidate_address_setup()?;
        #[cfg(feature = "address-nonce")]
        let identities = {
            let mut identities = identities;
            for identity in [&mut identities.primary, &mut identities.secondary]
                .into_iter()
                .flatten()
            {
                identity.address = Default::default();
            }
            identities
        };
        #[cfg(feature = "nonce-handoff")]
        let identities = {
            self.invalidate_nonce_handoff();
            let mut identities = identities;
            for id in [&mut identities.primary, &mut identities.secondary]
                .into_iter()
                .flatten()
            {
                id.nonce_owner = None;
            }
            identities
        };
        self.io.core.identities = identities;
        Ok(())
    }
    /// The same read `Cx::verified_public_key` makes, for installation controls.
    #[cfg(any(test, feature = "test-support"))]
    pub fn verified_public_key(
        &self,
        slot: CredentialSlot,
        algorithm: crate::signing::Algorithm,
    ) -> Result<[u8; 32], crate::signing::SignError> {
        self.io.core.verified_public_key(slot, algorithm)
    }
    pub fn identities(&self) -> &crate::signing::Identities {
        &self.io.core.identities
    }

    /// A host signer fulfilling Action::Sign declares what it can sign; undeclared is unknown.
    pub fn set_host_algorithms(
        &mut self,
        algorithms: Option<Vec<crate::signing::Algorithm>>,
    ) -> Result<(), VenueError> {
        if self.started {
            return Err(VenueError::new("Signer must be configured before startup")
                .kind(ErrorKind::InvalidInput));
        }
        #[cfg(feature = "address-nonce")]
        self.invalidate_address_setup()?;
        self.io.core.host_algorithms = algorithms;
        Ok(())
    }

    /// Delegated REST-only intent does not disable account reads or writes.
    pub fn set_private_feed_policy(
        &mut self,
        policy: crate::signing_policy::PrivateFeedPolicy,
    ) -> Result<(), VenueError> {
        if self.started {
            return Err(
                VenueError::new("Private feed policy must be configured before startup")
                    .kind(ErrorKind::InvalidInput),
            );
        }
        self.io.core.private_feed_policy = policy;
        Ok(())
    }

    /// Read the same calibrated protocol view and revision used by dispatch,
    /// without starting the venue or changing its raw scheduling clock.
    pub fn signing_clock(&self, host_now: f64) -> (f64, u64) {
        (
            self.io.core.protocol_clock.at(host_now),
            self.io.core.protocol_clock.revision(),
        )
    }

    /// Synchronize protocol UTC without moving scheduling time. Small host updates
    /// preserve venue calibration; a >1 s host discontinuity invalidates its old
    /// baseline (e.g. suspend). Host deadlines stay on `host_now`.
    pub fn sync_host_time(&mut self, host_now: f64, utc_now: f64) -> bool {
        self.assert_live();
        self.io.core.protocol_clock.observe_host(host_now, utc_now)
    }

    /// Host configuration is immutable once startup begins.
    pub fn set_entropy(&mut self, fill: crate::entropy::Fill) -> Result<(), VenueError> {
        if self.started {
            return Err(VenueError::new("Entropy must be configured before startup")
                .kind(ErrorKind::InvalidInput));
        }
        self.io
            .core
            .entropy
            .as_mut()
            .expect("validated construction")
            .set_identity(fill);
        Ok(())
    }
    /// Independent explicit injection; identity seeds never affect signing.
    pub fn set_signing_entropy(&mut self, fill: crate::entropy::Fill) -> Result<(), VenueError> {
        if self.started {
            return Err(
                VenueError::new("Signing entropy must be configured before startup")
                    .kind(ErrorKind::InvalidInput),
            );
        }
        self.io
            .core
            .entropy
            .as_mut()
            .expect("validated construction")
            .set_signing(fill);
        Ok(())
    }

    /// Feed ownership is fixed before startup; a disconnected provider never falls back.
    pub fn set_public_feed_policy(&mut self, policy: PublicFeedPolicy) -> Result<(), &'static str> {
        if self.started {
            return Err("public feed policy must be configured before startup");
        }
        self.io.core.public_feed_policy = policy;
        self.store.export_ticker_observations =
            policy == PublicFeedPolicy::Shared || !self.io.core.account_startup;
        Ok(())
    }

    /// A frame-fed engine (`crate::frame_fed`); fixed before startup. It implies
    /// no public feed and no account startup.
    pub fn set_frame_fed(&mut self) -> Result<(), &'static str> {
        if self.started {
            return Err("frameFed must be configured before startup");
        }
        self.io.core.frame_fed = true;
        self.io.core.public_feed_policy = PublicFeedPolicy::Disabled;
        self.io.core.account_startup = false;
        Ok(())
    }

    pub fn frame_fed(&self) -> bool {
        self.io.core.frame_fed
    }

    /// Frame-fed: the data source's clock minus this host's clock, in ms (0 for
    /// a same-machine worker; the measured server offset for an exchange
    /// server). Fences then lift on one clock; until it is set they wait
    /// `frame_fed::UNSYNCED_FENCE_GRACE_MS`.
    pub fn set_source_clock_offset(&mut self, offset_ms: Option<f64>) {
        self.source_clock_offset = offset_ms.filter(|offset| offset.is_finite());
    }

    /// Frame-fed: apply a data source's SCXF frame (`crate::ingest`). A
    /// snapshot replaces the account sections. On `Err` the store may be
    /// partly applied: the host asks its source for a re-snapshot.
    pub fn apply_frame(
        &mut self,
        now: f64,
        frame: &[u8],
        snapshot: bool,
    ) -> Result<(), crate::ingest::IngestError> {
        self.assert_live();
        if !self.io.core.frame_fed {
            return Err(crate::ingest::IngestError(
                "frame ingest requires a frameFed engine",
            ));
        }
        self.expire_read_roots(now);
        #[cfg(feature = "order-locks")]
        self.end_carried_holds(now);
        self.store.set_clock(now);
        let parsed = match crate::ingest::parse(frame) {
            Ok(parsed) => parsed,
            Err(error) => {
                self.ingest.positions_decoded = false;
                self.store.invalidate_positions();
                if snapshot {
                    crate::ingest::unload_account(&mut self.store);
                }
                return Err(error);
            }
        };
        self.ingest.frame_written_at = self.source_clock_offset.and_then(|offset| {
            let stamp = f64::from_le_bytes(frame[8..16].try_into().expect("parsed header"));
            stamp.is_finite().then_some(stamp - offset)
        });
        let expired = self.io.core.setting_holds.expire(now);
        let kept = self.io.core.setting_holds.keep(&self.store);
        let applied =
            match crate::ingest::apply(&mut self.store, &mut self.ingest, &parsed, snapshot) {
                Ok(applied) => applied,
                Err(error) => {
                    crate::setting_holds::SettingHolds::reimpose(&mut self.store, kept);
                    return Err(error);
                }
            };
        // Only a frame carrying CAPABILITIES (a snapshot) says; others keep it.
        if let Some(read_covers) = applied.read_covers {
            self.source_read_covers = read_covers;
        }
        // A snapshot replaces both sections, so it speaks for them even if absent.
        self.io.core.setting_holds.restore(
            &mut self.store,
            kept,
            applied.status || snapshot,
            applied.settings || snapshot,
        );
        self.io.core.dispatch_now = now;
        self.begin_event_scope();
        let mut cx = Cx {
            now,
            store: &mut self.store,
            io: &mut self.io,
        };
        for key in expired {
            cx.notice(
                Level::Warn,
                crate::log::code::SETTINGS_HOLD_EXPIRED,
                format!("The data source never confirmed {key:?}; its value now applies"),
            );
        }
        if let Some(state) = &applied.venue_state {
            cx.io.core.venue_state_unreadable = false;
            self.venue.apply_venue_state(&mut cx, state);
            cx.io.core.venue_state_warned = cx.io.core.venue_state_unreadable;
            cx.io.core.setting_holds.dispute_venue_keys();
        }
        // The source's orders are the reconcile, but only for a write sent well
        // before the source wrote them: a frame written right after a lost
        // write can predate the venue showing it, and acting then would let a
        // retry place twice. On this host's clock when the offset is known;
        // otherwise a grace long enough to absorb the unmeasured skew.
        // A source with read covers speaks only through them: a frame's stamp
        // is not when its rows were read (docs/plans/RUST_FRAME_FED_READ_COVER.md §9).
        let offset = self.source_clock_offset;
        let host_time = move |sent: f64| match offset {
            Some(offset) => sent - offset - crate::frame_fed::FENCE_GRACE_MS,
            None => sent - crate::frame_fed::UNSYNCED_FENCE_GRACE_MS,
        };
        let read_covers = self.source_read_covers;
        let covers = applied.orders.then(|| {
            if read_covers {
                let read = applied.orders_read.as_ref()?;
                Some(crate::ingest::ReadCovers {
                    from_reads: true,
                    account: read.account.map(host_time),
                    symbols: (read.symbols.iter())
                        .map(|(symbol, sent)| (symbol.clone(), host_time(*sent)))
                        .collect(),
                })
            } else {
                let stamp = f64::from_le_bytes(frame[8..16].try_into().expect("parsed header"));
                Some(crate::ingest::ReadCovers {
                    from_reads: false,
                    account: Some(host_time(stamp)),
                    symbols: Vec::new(),
                })
            }
        });
        let covers = covers.flatten();
        #[cfg(feature = "order-locks")]
        let cover = covers.as_ref().and_then(|covers| covers.account);
        cx.io.core.source_orders_covers = covers;
        self.venue.on_frame_ingested(&mut cx);
        cx.io.core.source_orders_covers = None;
        if applied.orders {
            #[cfg(feature = "order-locks")]
            if read_covers {
                match &applied.orders_read {
                    Some(covers) => {
                        self.lift_on_read_covers(covers, host_time, now);
                        #[cfg(feature = "cancel-split")]
                        self.note_lists_read(now, covers);
                    }
                    // A hold older than the first snapshot could not be asked for before it.
                    None => self.announce_orders_held(now),
                }
            } else if let Some(cover) = cover {
                let lifted = self
                    .fence_marks
                    .iter()
                    .take_while(|(_, at)| *at <= cover)
                    .last()
                    .map(|(token, _)| *token);
                if let Some(token) = lifted {
                    self.io.core.order_locks.reconciled(None, token);
                    self.fence_marks.retain(|(mark, _)| *mark > token);
                }
            }
            // Holds waiting for an acknowledged order may now release.
            self.release_held(now);
        }
        self.finish_event_scope(now);
        Ok(())
    }

    /// Lift each uncertain symbol whose own read (or the account's) was sent
    /// well after its fence was marked; `""` (every symbol) only on the
    /// account's. Marks no standing fence still needs are dropped.
    #[cfg(feature = "order-locks")]
    fn lift_on_read_covers(
        &mut self,
        covers: &crate::ingest::ReadCovers,
        host_time: impl Fn(f64) -> f64,
        now: f64,
    ) {
        let marks = &self.fence_marks;
        let lifts: Vec<(String, u64)> = self
            .io
            .core
            .order_locks
            .uncertain_epochs()
            .filter_map(|(symbol, epoch)| {
                let marked = marks.iter().find(|(token, _)| *token >= epoch)?.1;
                let sent = covers.cover(symbol)?;
                (host_time(sent) >= marked).then(|| (symbol.to_owned(), epoch))
            })
            .collect();
        if !lifts.is_empty() {
            // What still stands is announced afresh, timed for its own marks.
            self.orders_held.clear();
        }
        let locks = &mut self.io.core.order_locks;
        for (symbol, epoch) in lifts {
            // The account cover speaks for every symbol fenced up to `epoch`.
            locks.reconciled((!symbol.is_empty()).then_some(symbol.as_str()), epoch);
        }
        match locks.uncertain_epochs().map(|(_, epoch)| epoch).min() {
            Some(oldest) => self.fence_marks.retain(|(token, _)| *token >= oldest),
            None => self.fence_marks.clear(),
        }
        self.announce_orders_held(now);
    }

    /// Frame-fed, from a source with read covers: a source sees none of this
    /// engine's writes, so it is asked to read (`orders.held`) whenever a
    /// symbol not yet named turns uncertain, timed for when a read could lift
    /// the oldest standing fence.
    #[cfg(feature = "order-locks")]
    fn announce_orders_held(&mut self, now: f64) {
        if !self.source_read_covers {
            return;
        }
        let Some((named, lift_after_ms)) = orders_held_notice(
            &self.io.core.order_locks,
            &mut self.orders_held,
            &self.fence_marks,
            self.source_clock_offset.is_some(),
            now,
        ) else {
            return;
        };
        Cx {
            now,
            store: &mut self.store,
            io: &mut self.io,
        }
        .event(
            Level::Info,
            crate::log::code::ORDERS_HELD,
            "Holding an uncertain write until the data source reads its orders",
            vec![
                ("symbols", Value::Str(named)),
                ("liftAfterMs", Value::Num(lift_after_ms)),
            ],
        );
    }

    /// Account sections (balance, orders, positions) are expected at startup only
    /// for an account that can sign, matching the SDK's readiness rule.
    pub fn set_account_startup(&mut self, account: bool) {
        self.io.core.account_startup = account;
        self.store.export_ticker_observations =
            !account || self.public_feed_policy() == PublicFeedPolicy::Shared;
    }

    /// Whether startup expects the account sections (`set_account_startup`).
    #[cfg(not(target_arch = "wasm32"))]
    pub fn account_startup(&self) -> bool {
        self.io.core.account_startup
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn private_startup_pending(&self) -> bool {
        self.started
            && self.io.core.account_startup
            && !self.frame_fed()
            && !self.private_startup_complete()
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn private_startup_complete(&self) -> bool {
        let loaded = self.store.loaded();
        self.started
            && self.io.core.account_startup
            && !self.frame_fed()
            && !self.failed()
            && !self.io.core.signing.refused()
            && loaded.markets
            && loaded.balance
            && loaded.orders
            && loaded.positions
    }

    /// Trusted native-host ingress; no command receipt or mutation authority.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn recheck_startup_reads(&mut self, now: f64) -> bool {
        self.assert_live();
        if !V::rechecks_startup_reads() || !now.is_finite() || !self.private_startup_pending() {
            return false;
        }
        self.begin_event_scope();
        self.store.set_clock(now);
        self.io.core.dispatch_now = now;
        let supported = self.venue.recheck_startup_reads(&mut Cx {
            now,
            store: &mut self.store,
            io: &mut self.io,
        });
        self.finish_event_scope(now);
        supported
    }

    pub fn public_feed_policy(&self) -> PublicFeedPolicy {
        self.io.core.public_feed_policy
    }

    /// Apply an explicitly shared public feed without admitting any account fields.
    pub fn apply_public_feed(
        &mut self,
        now: f64,
        update: PublicFeedUpdate,
    ) -> Result<(), &'static str> {
        self.assert_live();
        self.expire_read_roots(now);
        self.store.set_clock(now);
        if self.public_feed_policy() != PublicFeedPolicy::Shared {
            return Err("publicFeedUpdate requires shared public feed policy");
        }
        // Validate the complete update before changing state.
        update.validate()?;
        if let Some(stats) = update.message_handler_stats {
            self.store.set_public_message_stats(stats, now);
        }
        let mut accepted_tickers = false;
        for ticker in update.tickers {
            if !ticker.has_values() || self.store.market(&ticker.symbol).is_none() {
                continue;
            }
            accepted_tickers = true;
            match self.shared_tickers.entry(ticker.symbol.clone()) {
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    entry.get_mut().merge(ticker)
                }
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(ticker);
                }
            }
        }
        // Book/candle traffic must not replay quote-dependent account updates.
        // Still restore independently changed native ticker revisions.
        self.restore_shared_tickers(accepted_tickers, now);
        let mut cx = Cx {
            now,
            store: &mut self.store,
            io: &mut self.io,
        };
        for update in update.books {
            if cx.store.market(&update.symbol).is_none() {
                continue;
            }
            let book = self.shared_books.entry(update.symbol.clone()).or_default();
            book.clear();
            for (side, levels) in [(BookSide::Bids, update.bids), (BookSide::Asks, update.asks)] {
                for (price, amount) in levels {
                    book.apply(side, price, amount);
                }
            }
            cx.book_changed(&update.symbol);
        }
        for update in update.candles {
            if cx.store.market(&update.symbol).is_some() {
                cx.candle(&update.symbol, update.interval, update.candle());
            }
        }
        Ok(())
    }

    #[inline]
    fn restore_shared_tickers(&mut self, force: bool, now: f64) {
        if self.public_feed_policy() != PublicFeedPolicy::Shared
            || (!force && self.shared_ticker_revision == self.store.ticker_revision())
        {
            return;
        }
        self.apply_shared_tickers(now);
    }

    fn apply_shared_tickers(&mut self, now: f64) {
        copy_shared_tickers(&mut self.store, &self.shared_tickers);
        // A venue may have revalued its account using REST prices before restoration.
        let mut cx = Cx {
            now,
            store: &mut self.store,
            io: &mut self.io,
        };
        self.venue.on_public_feed(&mut cx);
        self.flush_http_owner_retirements();
        self.shared_ticker_revision = self.store.ticker_revision();
    }

    /// Events below `level` are dropped before they are built; defaults to Info.
    pub fn set_log_level(&mut self, level: Level) {
        self.io.core.min_level = level;
    }

    pub fn health(&self) -> &Health {
        &self.io.core.health
    }

    /// The `orders.unreadable` notices still outstanding, for a host to replay to a client that
    /// joins after they were told: the live event is told once, the state outlasts it.
    pub fn unreadable_order_events(&self) -> Vec<LogEvent> {
        self.io
            .core
            .unreadable_orders
            .iter()
            .map(|(id, symbol)| unreadable_order_event(id, symbol))
            .collect()
    }

    /// `Venue::standing_notices`, for a host to replay until a client has heard them.
    pub fn standing_notices(&self) -> Vec<LogEvent> {
        self.venue.standing_notices()
    }

    /// Native hosts surface a rejected trusted-provider update as an ordinary notice.
    pub fn report_public_feed_error(&mut self, error: &str) {
        push_event(
            &mut self.io.core.actions,
            &mut self.io.core.health,
            self.io.core.min_level,
            LogEvent {
                level: Level::Error,
                code: log_code::PUBLIC_FEED_REJECTED,
                message: error.to_owned(),
                fields: Vec::new(),
            },
        );
    }

    fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
        self.assert_retirement_safe();
        self.assert_command_entry_safe();
        if self.public_feed_policy() == PublicFeedPolicy::Shared {
            Box::new(
                self.shared_books
                    .iter()
                    .map(|(symbol, book)| (symbol.as_str(), book)),
            )
        } else {
            self.venue.books()
        }
    }

    /// The symbols a frame-fed engine's uncertain writes still hold, comma-joined as
    /// `orders.held` names them (`""`: the account); `None` once every hold is lifted.
    pub fn held_orders(&self) -> Option<String> {
        #[cfg(feature = "order-locks")]
        if self.source_read_covers {
            let standing = (self.io.core.order_locks.uncertain_epochs())
                .map(|(symbol, _)| symbol.to_owned())
                .collect();
            return held_symbols(standing).map(|(_, named)| named);
        }
        None
    }

    /// What the engine replacing this frame-fed one must hold: every symbol with a
    /// placement or amend in flight or Unknown, named as [`Engine::held_orders`] does,
    /// whether or not the source has read covers.
    pub fn unanswered_orders(&self) -> Option<String> {
        #[cfg(feature = "order-locks")]
        if self.io.core.frame_fed {
            let mut symbols = self.io.core.order_locks.unanswered();
            symbols.sort();
            symbols.dedup();
            return held_symbols(symbols).map(|(_, named)| named);
        }
        None
    }

    /// The coins (`""`: the account) with a placement or amend that has no answer yet, or whose
    /// answer was lost and no fresh order read has settled it, each with the side of those orders
    /// where all of them are known to share one. So is a coin whose accepted order has no row yet, and
    /// one whose cancel-all ended Unknown, both from the record that cancel-all itself decides by.
    /// `None` where this venue's engine cannot tell.
    pub fn unconfirmed_orders(&self) -> Option<Vec<(String, Option<crate::model::OrderSide>)>> {
        #[cfg(feature = "order-locks")]
        {
            let known = self.io.core.order_locks.unconfirmed();
            #[cfg(feature = "cancel-split")]
            let known = {
                let core = &self.io.core;
                let more = core
                    .cancel_splits
                    .unconfirmed(&self.store, &core.order_locks);
                crate::order_locks::with_symbols(known, more)
            };
            known
        }
        #[cfg(not(feature = "order-locks"))]
        None
    }

    /// Stops and take profits on `symbol` that are none of its unanswered orders, comma-joined:
    /// the engine replacing this frame-fed one lets only these move (TEAL-1409).
    pub fn stops_apart(&self, symbol: &str) -> String {
        #[cfg(feature = "order-locks")]
        return self.io.core.order_locks.apart(symbol).join(",");
        #[cfg(not(feature = "order-locks"))]
        {
            let _ = symbol;
            String::new()
        }
    }

    /// When fence `token` was raised, never earlier than the one before it: a symbol sealed
    /// again keeps waiting until its carried order can no longer land.
    #[cfg(feature = "order-locks")]
    fn mark_fence(&mut self, token: u64, at: f64) {
        let before = self.fence_marks.last().map_or(at, |(_, before)| *before);
        self.fence_marks.push((token, at.max(before)));
    }

    /// Hold `symbol` (`""`: the account) for an order an earlier engine left without an
    /// answer. It may still land until `lands_by`, so only a read sent after both that
    /// and this call lifts it. At `ends_at` it ends unread: no read may ever cover it.
    /// `apart` is that engine's [`Engine::stops_apart`], empty when it named none.
    pub fn hold_orders(
        &mut self,
        now: f64,
        symbol: &str,
        lands_by: f64,
        ends_at: f64,
        apart: &str,
    ) {
        #[cfg(feature = "order-locks")]
        if self.io.core.frame_fed {
            let locks = &mut self.io.core.order_locks;
            let standing = (locks.uncertain_epochs())
                .find(|(name, _)| *name == symbol)
                .map(|(_, epoch)| epoch);
            let carried = (self.carried_holds.iter())
                .position(|(name, ..)| name == symbol)
                .map(|at| self.carried_holds.swap_remove(at));
            let apart: Vec<String> = apart.split(',').map(str::to_owned).collect();
            locks.fence_apart(Some(&[symbol.to_owned()]), &apart);
            let token = locks.token();
            // This engine's own unanswered write waits for its read, however long.
            if standing.is_none() || standing == carried.as_ref().map(|(_, epoch, _)| *epoch) {
                let ends_at = carried.map_or(ends_at, |(.., end)| end.max(ends_at));
                self.carried_holds.push((symbol.to_owned(), token, ends_at));
            }
            self.mark_fence(token, now.max(lands_by));
            self.reconcile_uncertain(now);
        }
        #[cfg(not(feature = "order-locks"))]
        let _ = (now, symbol, lands_by, ends_at, apart);
    }

    /// End each carried hold whose time is up. One a newer fence sealed again stands.
    #[cfg(feature = "order-locks")]
    fn end_carried_holds(&mut self, now: f64) {
        let locks = &mut self.io.core.order_locks;
        self.carried_holds.retain(|(symbol, epoch, ends_at)| {
            if *ends_at <= now {
                locks.lift(Some(symbol), *epoch);
            }
            locks
                .uncertain_epochs()
                .any(|(name, sealed)| name == symbol && sealed == *epoch)
        });
    }

    /// The venue's restart state sealed for the host's account `scope`
    /// (`crate::restart_state`); `None` when the venue keeps none.
    pub fn export_restart_state(&mut self, scope: &str) -> Option<Vec<u8>> {
        let payload = self.venue.export_restart_state(&self.store)?;
        crate::restart_state::seal(scope, &payload)
    }

    /// Merge in a record [`Engine::export_restart_state`] sealed for this same
    /// `scope`, by an earlier engine or another tab's. A refusal (another scope,
    /// version, a malformed record) applies nothing.
    pub fn restore_restart_state(
        &mut self,
        scope: &str,
        record: &[u8],
    ) -> Result<(), crate::restart_state::Refusal> {
        let payload = crate::restart_state::open(scope, record)?;
        self.venue.restore_restart_state(&self.store, payload)
    }

    /// [`Venue::restart_link_count`].
    pub fn restart_link_count(&self) -> Option<u32> {
        self.venue.restart_link_count()
    }

    /// [`Venue::restart_links_dropped`].
    pub fn restart_links_dropped(&self) -> Option<u32> {
        self.venue.restart_links_dropped()
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    pub fn store_mut(&mut self) -> &mut Store {
        &mut self.store
    }

    pub fn venue(&self) -> &V {
        self.assert_retirement_safe();
        self.assert_command_entry_safe();
        &self.venue
    }

    /// Networked hosts opt into level deltas. Browser consumers retain full
    /// books by default. Switching modes starts a fresh full-book baseline.
    #[cfg(feature = "book-deltas")]
    pub fn set_book_deltas(&mut self, enabled: bool) {
        self.assert_retirement_safe();
        self.assert_command_entry_safe();
        if self.book_deltas != enabled {
            self.book_deltas = enabled;
            self.book_baselines.clear();
            self.book_market_rows.clear();
            let symbols: Vec<_> = self.books().map(|(symbol, _)| symbol.to_owned()).collect();
            for symbol in symbols {
                self.request_book_resync(&symbol);
            }
        }
    }

    /// Force a full BOOK on the next flush, including when another client
    /// joins an existing upstream subscription.
    #[cfg(feature = "book-deltas")]
    pub fn request_book_resync(&mut self, symbol: &str) {
        self.assert_live();
        self.book_baselines.remove(symbol);
        let mut cx = Cx {
            now: 0.0,
            store: &mut self.store,
            io: &mut self.io,
        };
        cx.book_changed(symbol);
    }

    /// Hosts that allocate command IDs require a fresh command boundary.
    #[cfg(feature = "command-tracking")]
    pub fn has_received_commands(&self) -> bool {
        self.commands_received
    }

    /// `Venue::added_fee_rate`.
    pub fn added_fee_rate(&self) -> f64 {
        self.venue.added_fee_rate()
    }

    /// `Venue::reports_unreadable_orders` (TEAL-935).
    pub fn reports_unreadable_orders(&self) -> bool {
        V::reports_unreadable_orders()
    }

    /// `Venue::lists_whole_account`.
    pub fn lists_whole_account(&self) -> bool {
        self.venue.lists_whole_account()
    }

    pub fn capabilities(&self) -> Capabilities {
        self.assert_retirement_safe();
        self.assert_command_entry_safe();
        self.venue.capabilities()
    }

    /// [`Venue::ticker_stale`], for a host about to price an order.
    pub fn ticker_stale(&self, symbol: &str, now: f64) -> bool {
        self.venue.ticker_stale(&self.store, symbol, now)
    }

    /// Every [`Venue::ticker_stale`] row, for hosts whose algos price orders.
    pub fn stale_tickers(&self, now: f64) -> Vec<String> {
        let rows = self.store.tickers().iter().map(|ticker| &ticker.symbol);
        rows.filter(|symbol| self.ticker_stale(symbol, now))
            .cloned()
            .collect()
    }

    /// The venue's [`Venue::order_minimum`], for hosts whose algos size orders
    /// before the engine sees them. It can read venue state (Binance's LOT_SIZE).
    pub fn order_minimum(
        &self,
        market: &crate::model::Market,
        kind: crate::model::OrderType,
    ) -> crate::order_minimum::OrderMinimum {
        self.venue.order_minimum(market, kind)
    }

    /// Whether the venue start boundary has already run.
    pub fn has_started(&self) -> bool {
        self.started
    }

    pub fn start(&mut self, now: f64) {
        self.assert_live();
        self.io.core.dispatch_now = now;
        self.expire_read_roots(now);
        if std::mem::replace(&mut self.started, true) {
            return;
        }
        #[cfg(feature = "address-nonce")]
        self.seal_address_setup();
        let mut cx = Cx {
            now,
            store: &mut self.store,
            io: &mut self.io,
        };
        self.venue.start(&mut cx);
        self.process_socket_work(now);
        self.flush_http_owner_retirements();
        self.flush_http_plans(now);
        self.startup_started_at = now.is_finite().then_some(now);
        self.startup_watch_at = Some(now + STARTUP_WATCH_MS);
        self.restore_shared_tickers(false, now);
        self.flush_http_owner_retirements();
    }

    pub fn handle(&mut self, now: f64, event: Event<'_>) {
        let event = match event {
            Event::Command(command) => Event::Command(self.without_look(command)),
            event => event,
        };
        // A poisoned engine traps before any expiry cleanup; then a due root
        // is sealed before this receipt can find it still live.
        self.assert_live();
        if self.io.core.frame_fed
            && matches!(
                &event,
                Event::Command(
                    Command::CancelSymbolOrders { .. }
                        | Command::Venue {
                            action: VenueAction::CancelAccountOrders
                                | VenueAction::CancelLeftOrders,
                            ..
                        }
                )
            )
        {
            self.preempt_visible_cancels(now);
        }
        self.expire_read_roots(now);
        #[cfg(feature = "order-locks")]
        self.end_carried_holds(now);
        // An external command receipt gets the SDK default caller wait.
        if let Event::Command(command) = &event
            && let Some(id) = command.completion_id()
        {
            let deadline = command_entry::wait_deadline(now, command_entry::default_wait(command));
            self.io.receive_command_wait(id, deadline, now);
            self.io.note_placement(id, command);
        }
        match &event {
            Event::WsOpened { socket } => {
                if self.io.core.public_feed_watch.opened(*socket) {
                    // Pushed like the notice it ends, so no log level can hide one of the pair.
                    self.io
                        .core
                        .actions
                        .push(Action::Notice(Notice::Event(LogEvent {
                            level: Level::Info,
                            code: log_code::PUBLIC_FEED_RECOVERED,
                            message: PUBLIC_FEED_RECOVERED_TEXT.to_owned(),
                            fields: Vec::new(),
                        })));
                }
            }
            Event::WsClosed { socket, .. } | Event::WsRouteExhausted { socket } => {
                self.io.core.public_feed_watch.closed(*socket)
            }
            _ => {}
        }
        self.handle_received(now, event);
        self.settle_store();
        if self.io.core.public_feed_watch.is_due(now) {
            let core = &mut self.io.core;
            core.actions
                .push(Action::Notice(Notice::Event(crate::log::LogEvent {
                    level: Level::Error,
                    code: log_code::PUBLIC_FEED_UNAVAILABLE,
                    message: PUBLIC_FEED_UNAVAILABLE_TEXT.to_owned(),
                    fields: Vec::new(),
                })));
        }
        self.io.core.command_waits.end_receipt();
        #[cfg(feature = "repair-mutations")]
        self.flush_repair_notices(now);
    }

    /// Dispatch one host command with the caller's own wait. A non-finite
    /// clock, an out-of-range wait or a deadline that does not advance is
    /// refused with nothing dispatched.
    pub fn handle_command(
        &mut self,
        now: f64,
        command: Command,
        wait_ms: Option<u32>,
    ) -> Result<(), crate::request_context::Error> {
        let command = self.without_look(command);
        let wait_ms = wait_ms.unwrap_or_else(|| command_entry::default_wait(&command));
        if !(1..=command_entry::MAX_COMMAND_WAIT_MS).contains(&wait_ms) {
            return Err(crate::request_context::Error::Invalid);
        }
        let deadline = command_entry::wait_deadline(now, wait_ms)
            .ok_or(crate::request_context::Error::Invalid)?;
        self.assert_live();
        if self.io.core.frame_fed
            && matches!(
                &command,
                Command::CancelSymbolOrders { .. }
                    | Command::Venue {
                        action: VenueAction::CancelAccountOrders | VenueAction::CancelLeftOrders,
                        ..
                    }
            )
        {
            self.preempt_visible_cancels(now);
        }
        self.expire_read_roots(now);
        #[cfg(feature = "order-locks")]
        self.end_carried_holds(now);
        if let Some(id) = command.completion_id() {
            self.io.receive_command_wait(id, Some(deadline), now);
            self.io.note_placement(id, &command);
        }
        self.handle_received(now, Event::Command(command));
        self.settle_store();
        self.io.core.command_waits.end_receipt();
        #[cfg(feature = "repair-mutations")]
        self.flush_repair_notices(now);
        Ok(())
    }

    /// Retire every active extra cancel before a bulk cancel: unsent ones NotSent,
    /// sent ones Unknown. One with no retirable phase keeps its pin until it runs,
    /// so it never runs without its row.
    fn preempt_visible_cancels(&mut self, now: f64) {
        let pending = std::mem::take(&mut self.io.core.visible_cancel_commands);
        let mut kept = Vec::new();
        for command in pending {
            let authority = self.io.core.request_contexts.cancel_authority(command);
            let mut cx = Cx {
                now,
                store: &mut self.store,
                io: &mut self.io,
            };
            let error = VenueError::new("Extra cancellation interrupted by a bulk cancel");
            let retired = match authority {
                Some(request_context_registry::CancelAuthority::Context(context)) => {
                    cx.fail_context(&context, error)
                }
                #[cfg(feature = "http-plans")]
                Some(request_context_registry::CancelAuthority::Preflight(preflight)) => {
                    // A read before the first send (Lighter's nextNonce) would refuse the seal.
                    cx.io.core_io().discard_unsent_preflight_reads(&preflight);
                    cx.fail_preflight(&preflight, error)
                }
                #[cfg(feature = "http-plans")]
                Some(request_context_registry::CancelAuthority::Plan(plan)) => {
                    cx.fail_plan_owned(&plan, error)
                }
                None => Err(crate::request_context::Error::State),
            };
            if retired.is_err() {
                kept.push(command);
            }
        }
        self.io.core.visible_cancel_commands.extend(kept);
        self.flush_http_owner_retirements();
        self.settle_store();
    }

    /// What an entry point owes the store once its event is handled.
    fn settle_store(&mut self) {
        #[cfg(feature = "cancel-split")]
        self.note_sent_cancel_alls();
        self.store
            .retain_visible_cancels(&self.io.core.visible_cancel_commands);
        self.settle_stream_gap();
    }

    /// A venue may keep a cancel-all queued behind earlier orders: what those answered before its
    /// first request left is covered by it.
    #[cfg(feature = "cancel-split")]
    fn note_sent_cancel_alls(&mut self) {
        for id in self.io.core.cancel_splits.unsent() {
            let managed = (self.io.core.managed_http.values()).any(|own| own.is_for(id));
            let sent = managed
                || (self.io.pending.values())
                    .any(|own| self.venue.http_write_command(&own.value) == Some(id));
            if sent {
                self.io.core.cancel_splits.sent(id);
            }
        }
    }

    fn settle_stream_gap(&mut self) {
        let sockets = &mut self.io.core.sockets;
        if sockets.account_refused {
            sockets.orders_stale |= !self.store.orders_stale_everywhere();
            sockets.positions_stale |= !self.store.loaded().positions_stale;
        }
        if std::mem::take(&mut self.io.core.sockets.orders_stale) {
            self.store.mark_orders_stale(self.io.core.dispatch_now);
        }
        // Frame-fed, the source's STATUS says it, whatever this engine's own sockets do.
        if std::mem::take(&mut self.io.core.sockets.positions_stale) && !self.io.core.frame_fed {
            self.store.mark_positions_stale(self.io.core.dispatch_now);
            self.store
                .mark_currency_balances_stale(self.io.core.dispatch_now);
        }
    }

    /// Turns a nuke's first cancel into the cancel of its symbol, and notes that it takes no look.
    fn without_look(&mut self, command: Command) -> Command {
        match command {
            Command::Venue {
                command,
                action: VenueAction::CancelKnownOrders { symbol },
            } => {
                #[cfg(feature = "cancel-split")]
                {
                    self.io.core.cancel_splits.known_only = Some(command);
                }
                Command::CancelSymbolOrders { command, symbol }
            }
            Command::Venue {
                command,
                action: VenueAction::CancelAccountAtOnce,
            } if self.venue.cancels_whole_account() => Command::Venue {
                command,
                action: VenueAction::CancelAccountOrders,
            },
            command => command,
        }
    }

    fn handle_received(&mut self, now: f64, event: Event<'_>) {
        self.assert_live();
        #[cfg(feature = "cancel-split")]
        {
            self.io.core.cancel_splits.now = now;
        }
        self.expire_independent_writes(now);
        self.io.core.dispatch_now = now;
        #[cfg(feature = "cancel-split")]
        self.io.core.orders_read_short.clear();
        if let Event::TimerFired { timer } = &event
            && let Some(at_ms) = self
                .io
                .core
                .request_contexts
                .independent_timer_deadline(*timer)
            && now < at_ms
        {
            self.io.core.actions.push(Action::SetTimer {
                timer: *timer,
                at_ms,
            });
            return;
        }
        #[cfg(feature = "address-nonce")]
        {
            self.poll_address_setup(
                now,
                &mut std::task::Context::from_waker(std::task::Waker::noop()),
            );
            if let Event::Signed { attempt, result } = &event
                && self.address_setup_signed(now, *attempt, result.clone())
            {
                return;
            }
            if let Event::TimerFired { timer } = &event
                && self.address_setup_timer(now, *timer)
            {
                return;
            }
        }
        self.expire_read_roots(now);
        if let Event::TimerFired { timer } = &event
            && self.io.read_root_timer(*timer, now)
        {
            return;
        }
        #[cfg(feature = "write-preflight-wait")]
        if let Event::TimerFired { timer } = &event
            && self.io.write_preflight_timer(*timer, now)
        {
            return;
        }
        self.process_socket_work(now);
        self.io.core.http_responses.prune(now);
        // Expired observers detach before any delivery can project to them.
        self.sweep_executions(now);
        if self.expire_plan_timer(now, &event) {
            self.flush_preflight_readiness(now);
            return;
        }
        if self.expire_http_timer(now, &event) {
            self.sweep_executions(now);
            if self.venue.cancel_needs_stored_order() {
                self.release_held(now);
            }
            self.flush_preflight_readiness(now);
            return;
        }
        if let Event::TimerFired { timer } = &event
            && self
                .io
                .core
                .execution_timer
                .is_some_and(|(own, _)| own == *timer)
        {
            self.io.core.execution_timer = None;
            self.sweep_executions(now);
            self.flush_preflight_readiness(now);
            return;
        }
        let admitted = self.admit_http_event(now, &event);
        if self.collect_write_response(now, &event, admitted) {
            self.flush_preflight_readiness(now);
            return;
        }
        if !admitted {
            if self.venue.cancel_needs_stored_order() {
                self.release_held(now);
            }
            self.flush_preflight_readiness(now);
            return;
        }
        let completed_http = match &event {
            Event::HttpResponse { request, .. }
            | Event::HttpEnd { request }
            | Event::HttpFailed { request, .. } => Some(*request),
            _ => None,
        };
        if let Event::Signed { attempt, result } = event {
            if !self.io.core.signing.is_managed(attempt) || self.signing_pending(attempt) {
                self.sign_completed(now, attempt, result);
            }
            if self.venue.cancel_needs_stored_order() {
                self.release_held(now);
            }
            #[cfg(feature = "order-locks")]
            self.reconcile_uncertain(now);
            self.flush_preflight_readiness(now);
            return;
        }
        if let Event::TimerFired { timer } = &event
            && let Some((_, pending)) = self.io.core.signing.expire(*timer)
        {
            self.sign_failed(now, pending.outbound, crate::signing::SignError::TimedOut);
            if self.venue.cancel_needs_stored_order() {
                self.release_held(now);
            }
            #[cfg(feature = "order-locks")]
            self.reconcile_uncertain(now);
            self.flush_preflight_readiness(now);
            return;
        }
        #[cfg(feature = "order-locks")]
        if let Event::TimerFired { timer } = &event
            && self.reconcile_timer.is_some_and(|(own, _)| own == *timer)
        {
            self.reconcile_timer = None;
            // The full end-of-event path: deferred commands, the reconcile
            // drain itself and shared tickers.
            self.finish_event_scope(now);
            if self.venue.cancel_needs_stored_order() {
                self.release_held(now);
            }
            self.flush_preflight_readiness(now);
            return;
        }
        #[cfg(feature = "gone-orders")]
        if let Event::TimerFired { timer } = &event
            && self.gone_timer.is_some_and(|(own, _)| own == *timer)
        {
            self.gone_timer = None;
            self.finish_event_scope(now);
            if self.venue.cancel_needs_stored_order() {
                self.release_held(now);
            }
            self.flush_preflight_readiness(now);
            return;
        }
        if let Event::TimerFired { timer } = &event
            && self.ack_timer.is_some_and(|(own, _)| own == *timer)
        {
            self.ack_timer = None;
        } else {
            self.handle_event(now, event);
        }
        if self.venue.cancel_needs_stored_order() {
            self.release_held(now);
        }
        if let Some(request) = completed_http {
            self.settle_http_event(request);
            self.sweep_executions(now);
        }
        self.flush_preflight_readiness(now);
    }

    fn sweep_executions(&mut self, now: f64) {
        let mut cx = Cx {
            now,
            store: &mut self.store,
            io: &mut self.io,
        };
        cx.sweep_executions();
        #[cfg(feature = "http-plans")]
        cx.fail_orphaned_plans();
    }

    /// Dispatch held cancellations whose acknowledged ids are now stored, or
    /// whose wait expired, then re-arm the wake-up for the remaining ones.
    fn release_held(&mut self, now: f64) {
        // Bookkeeping reads this event's outcomes here rather than in `Cx`, so
        // venues that do not opt in compile none of it.
        let io = &mut self.io;
        io.core
            .placement_acks
            .observe(&io.core.actions, &io.core.fills, now);
        let released = self.io.core.placement_acks.release(&self.store, now);
        if !released.is_empty() {
            // A nested release (order-lock `ready` re-entering `handle`) keeps the flag.
            let was_releasing = std::mem::replace(&mut self.releasing, true);
            for (_, receipt) in &released {
                self.io.core.command_waits.batch(*receipt);
            }
            for (command, receipt) in released {
                let carried = command.completion_id().map(|id| (id, receipt));
                let outer = self.io.core.command_waits.carry(carried);
                self.handle_event(now, Event::Command(command));
                self.io.core.command_waits.carry(outer);
            }
            self.releasing = was_releasing;
        }
        let next = self.io.core.placement_acks.next_deadline(&self.store, now);
        if self.ack_timer.map(|(_, at)| at) == next {
            return;
        }
        if let Some((timer, _)) = self.ack_timer.take() {
            self.io.core.actions.push(Action::ClearTimer { timer });
        }
        if let Some(at_ms) = next {
            let timer = TimerId(self.io.next());
            self.io.core.actions.push(Action::SetTimer { timer, at_ms });
            self.ack_timer = Some((timer, at_ms));
        }
    }

    // Managed and legacy text use the same native callback boundary.
    #[cfg(feature = "managed-sockets")]
    #[inline(never)]
    fn deliver_socket_message(
        venue: &mut V,
        cx: &mut Cx<'_, V::Pending>,
        socket: SocketId,
        text: &str,
    ) {
        venue.on_message(cx, socket, text);
    }

    fn handle_event(&mut self, now: f64, event: Event<'_>) {
        self.handle_event_with_read_timeout(now, event, false);
    }

    fn handle_event_with_read_timeout(
        &mut self,
        now: f64,
        event: Event<'_>,
        physical_timeout: bool,
    ) {
        #[cfg(feature = "http-plans")]
        {
            self.io.core.http_history_failure = None;
        }
        let request = match &event {
            Event::HttpResponse { request, .. }
            | Event::HttpStart { request, .. }
            | Event::HttpChunk { request, .. }
            | Event::HttpEnd { request }
            | Event::HttpFailed { request, .. } => Some(*request),
            _ => None,
        };
        let delivery = request
            .and_then(|request| self.io.core.managed_http.get(&request))
            .map(|managed| managed.delivery());
        // Recorded with or without a venue hook: it is the engine-owned
        // source, and only its publication needs the hook.
        let released_unknown = matches!(event, Event::HttpFailed { .. })
            .then_some(delivery.as_ref())
            .flatten()
            .filter(|delivery| {
                delivery.context.operation() == crate::request_context::Operation::Mutation
                    && request.is_some_and(|request| {
                        self.io
                            .core
                            .managed_http
                            .get(&request)
                            .is_some_and(|managed| managed.released_delivery(delivery))
                    })
            })
            .is_some();
        if let Event::HttpFailed { error, .. } = &event
            && let Some(delivery) = delivery.as_ref()
            && delivery.context.operation() == crate::request_context::Operation::Mutation
        {
            let kind = self.io.core.http_failure_kind;
            let failure = VenueError::http_failure(error, kind);
            let cause = failure
                .cause_code
                .unwrap_or_else(|| crate::ErrorCause::interrupted_write(kind));
            let recorded = self.io.core.request_contexts.result(
                delivery,
                crate::request_context::WriteResult::Failed(failure),
            );
            if recorded.is_ok() && released_unknown {
                self.io
                    .core
                    .request_contexts
                    .remember_engine_unknown(delivery, None, Some(cause));
            }
        }
        if let Some(delivery) = delivery.as_ref() {
            self.io.core.request_contexts.enter_delivery(delivery);
        }
        let sections = request
            .and_then(|id| self.io.pending.get(&id))
            .map_or(crate::startup::Sections::NONE, |p| p.startup);
        let status = match &event {
            Event::HttpResponse { response, .. } => Some(response.status),
            Event::HttpStart { status, .. } => Some(*status),
            _ => request
                .and_then(|id| self.io.core.incoming.get(&id))
                .map(|r| r.status),
        };
        let previous_startup = std::mem::replace(
            &mut self.io.core.startup_delivery,
            crate::startup_causes::Delivery::new(sections, status),
        );
        #[cfg(not(target_arch = "wasm32"))]
        let previous_budget = {
            let write_owned = request
                .and_then(|id| self.io.pending.get(&id))
                .map(|pending| pending.budget_write_owned)
                .or_else(|| match &event {
                    Event::TimerFired { timer } => self
                        .io
                        .core
                        .timers
                        .get(timer)
                        .map(|timer| timer.budget_write_owned),
                    _ => None,
                })
                .unwrap_or(false);
            std::mem::replace(&mut self.io.core.budget_write_delivery, write_owned)
        };
        let previous = std::mem::replace(&mut self.io.core.http_delivery, delivery.clone());
        #[cfg(feature = "managed-sockets")]
        let socket_message = self.io.core.socket_message.take();
        #[cfg(feature = "repair-mutations")]
        let previous_data = self.begin_repair_data(match (&event, &delivery) {
            (Event::HttpResponse { request, .. } | Event::HttpEnd { request }, Some(_)) => {
                Some(*request)
            }
            _ => None,
        });
        self.handle_event_scoped(now, event, physical_timeout);
        self.io.core.startup_delivery = previous_startup;
        #[cfg(feature = "repair-mutations")]
        self.end_repair_data(previous_data);
        #[cfg(feature = "http-plans")]
        {
            self.io.core.http_history_failure = None;
        }
        self.io.core.http_delivery = previous;
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.io.core.budget_write_delivery = previous_budget;
        }
        #[cfg(feature = "managed-sockets")]
        {
            self.io.core.socket_message = socket_message;
        }
        if let Some(delivery) = delivery.as_ref() {
            self.io.core.request_contexts.exit_delivery(delivery);
        }
        #[cfg(feature = "repair-mutations")]
        if let Some(delivery) = delivery.as_ref() {
            self.repair_delivered(delivery, now);
        }
        self.flush_http_plans(now);
    }

    fn duplicate_command(&mut self) {
        push_event(
            &mut self.io.core.actions,
            &mut self.io.core.health,
            self.io.core.min_level,
            LogEvent {
                level: Level::Error,
                code: log_code::COMMAND_DUPLICATE,
                message: "Command ID is already in flight".into(),
                fields: Vec::new(),
            },
        );
    }

    #[inline(never)]
    fn settle_size(&mut self, command: &mut Command) -> Option<SettledSizes> {
        let venue = &self.venue;
        let capabilities = venue.capabilities();
        let rules = crate::order_size::Rules {
            minimum: &|market, kind| venue.order_minimum(market, kind),
            sizes: venue.size_rules(),
            quantity_units: capabilities.quantity_units as u32,
        };
        settle_size(
            &rules,
            &self.store,
            command,
            capabilities.amend_with_symbol,
            &mut self.io.core.untold_sizes,
        )
    }

    /// Ends the long placements a cancel-all covers and names those it must wait for.
    #[inline(never)]
    fn stop_covered_ladders(&mut self, now: f64, command: &Command) -> Option<Vec<CommandId>> {
        let symbol = match command {
            Command::CancelSymbolOrders { symbol, .. } => symbol.as_str(),
            Command::Venue {
                action: VenueAction::CancelAccountOrders | VenueAction::CancelLeftOrders,
                ..
            } => "",
            _ => return None,
        };
        let core = &mut self.io.core;
        core.order_pace.limit?;
        core.wake_order_turns(now);
        let waits = &core.command_waits;
        let behind = core
            .order_pace
            .stop_covered(symbol, |id| waits.stamp(id).is_some());
        (!behind.is_empty()).then_some(behind)
    }

    #[cfg(not(feature = "cancel-split"))]
    fn cancel_split_waits(&self, _: CommandId) -> bool {
        false
    }

    #[cfg(feature = "cancel-split")]
    fn cancel_split_waits(&self, command: CommandId) -> bool {
        self.io.core.cancel_splits.waits(command)
    }

    /// Asks for the exchange's own order list that a cancel-all waits for. False when none does.
    #[cfg(feature = "cancel-split")]
    fn ask_cancel_all_list(&mut self, now: f64) -> bool {
        let apart = self.venue.refreshes_orders() && !self.venue.refreshes_account_orders();
        let core = &mut self.io.core;
        let (splits, locks) = (&mut core.cancel_splits, &mut core.order_locks);
        let new = splits.note_owed(now, locks);
        let symbols = splits.lists_to_ask(now, locks, apart);
        if symbols.is_empty() {
            if new {
                self.reconcile_uncertain(now);
            }
            return new;
        }
        // A page reads through its source, and only one with read covers says when it read.
        let asks = !core.frame_fed || self.source_read_covers;
        let at = asks.then(|| locks.advance());
        splits.asked_lists(&symbols, at, now, core.frame_fed, locks);
        if !asks {
            return true;
        }
        let scope = (!symbols.iter().any(String::is_empty)).then_some(symbols);
        if core.frame_fed {
            core.ask_source_orders(scope, "A cancel of every order asks what is still open");
        } else {
            self.io.queue_reconcile(scope, now);
        }
        self.reconcile_uncertain(now);
        true
    }

    /// Frame-fed: the source's reads that answer what a cancel-all asked for.
    #[cfg(feature = "cancel-split")]
    fn note_lists_read(&mut self, now: f64, covers: &crate::ingest::ReadCovers) {
        let Some(offset) = self.source_clock_offset else {
            return;
        };
        let splits = &mut self.io.core.cancel_splits;
        let read: Vec<(String, u64)> = (splits.lists_asked())
            .filter(|(symbol, _, until)| {
                let asked = until - crate::cancel_split::LIST_WAIT_MS;
                (covers.cover(symbol)).is_some_and(|sent| sent - offset >= asked)
            })
            .map(|(symbol, since, _)| (symbol.to_owned(), since))
            .collect();
        for (symbol, since) in read {
            splits.lists_read(since, now, |own| own == symbol);
        }
    }

    /// When the next of those lists is given up, or the user is told that it is waited for.
    #[cfg(feature = "order-locks")]
    fn cancel_all_list_deadline(&mut self, now: f64) -> Option<f64> {
        #[cfg(feature = "cancel-split")]
        {
            let splits = &mut self.io.core.cancel_splits;
            splits.expire_lists(now);
            let slow = splits.slow_lists(now);
            splits.lists_again(now);
            let due = splits.lists_due(now);
            for symbol in slow {
                Cx {
                    now,
                    store: &mut self.store,
                    io: &mut self.io,
                }
                .core()
                .notice(
                    Level::Info,
                    log_code::ORDERS_CHECKING,
                    crate::error::looking_after_cancel_all(&symbol),
                );
            }
            due
        }
        #[cfg(not(feature = "cancel-split"))]
        {
            let _ = now;
            None
        }
    }

    /// Gives a venue the next part of a split cancel: the same command, with the caller
    /// wait it arrived with. False when none is due.
    #[cfg(feature = "cancel-split")]
    fn send_next_cancel_part(&mut self) -> bool {
        let now = self.io.core.dispatch_now;
        if self.ask_cancel_all_list(now) {
            return true;
        }
        let core = &mut self.io.core;
        let command = match core.cancel_splits.next(&self.store, &core.order_locks) {
            None => return false,
            Some(crate::cancel_split::Next::Send(command)) => command,
            Some(crate::cancel_split::Next::Ends(command, result)) => {
                let mut cx = Cx {
                    now,
                    store: &mut self.store,
                    io: &mut self.io,
                };
                cx.core().publish_kept_cancel(command, result);
                return true;
            }
        };
        let id = command.completion_id();
        if let Some(id) = id {
            core.active_commands.remove(&id);
        }
        // Its host took the command's send authority back between two parts (TEAL-872).
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(id) = id
            && self.io.core.cancel_splits.fenced(id)
            && self
                .io
                .core
                .request_contexts
                .command_authority(id)
                .is_none()
        {
            Cx {
                now,
                store: &mut self.store,
                io: &mut self.io,
            }
            .refuse_before_entry(id, crate::cancel_split::withdrawn());
            self.io.core.cancel_splits.dispatched();
            return true;
        }
        let carried = id.map(|id| {
            let wait = self.io.core.command_waits.stamp(id);
            (id, wait.map(|(receipt, _)| receipt))
        });
        let outer = self.io.core.command_waits.carry(carried);
        let core = &mut self.io.core;
        for id in core.cancel_splits.renamed() {
            if self.venue.cancel_needs_stored_order() && self.store.order(&id).is_none() {
                core.placement_acks.expect(id, now);
            }
        }
        // Entry held it for the orders it named then; an edit's new ID may still have to arrive.
        let waits = (core.placement_acks).awaits(&self.store, &command, now);
        let was_releasing = std::mem::replace(&mut self.releasing, !waits);
        self.handle_received(now, Event::Command(command));
        self.releasing = was_releasing;
        self.io.core.command_waits.carry(outer);
        self.io.core.cancel_splits.dispatched();
        self.settle_store();
        true
    }

    fn handle_event_scoped(&mut self, now: f64, mut event: Event<'_>, _physical_timeout: bool) {
        self.store.set_clock(now);
        // A new event cannot borrow an in-flight managed command's generation.
        // Sibling legs originate under Cx authority, not a repeated wire command.
        // TEAL-872: nor a pruned command's authority, which its host has not cleared yet
        if let Event::Command(command) = &event
            && let Some(id) = command.completion_id()
            && (self.io.core.request_contexts.command_live(id, now)
                || self.io.core.request_contexts.holds_bound_authority(id)
                || self.cancel_split_waits(id))
        {
            self.duplicate_command();
            return;
        }
        let mut sized = None;
        if let Event::Command(
            command @ (Command::PlaceSizedOrders { .. } | Command::AmendOrderSize { .. }),
        ) = &mut event
        {
            sized = self.settle_size(command);
        }
        if self.venue.cancel_needs_stored_order() && !self.releasing {
            if let Event::Command(Command::PlaceOrders { command, .. }) = &event {
                self.io.core.placement_acks.placing(*command);
            } else if matches!(
                &event,
                Event::Command(
                    Command::CancelOrders { .. }
                        | Command::CancelOrdersWithoutStop { .. }
                        | Command::CoverFilledPart { .. }
                        | Command::AmendOrder { .. }
                )
            ) {
                // Moved, not cloned, into the hold.
                let Event::Command(command) = event else {
                    unreachable!()
                };
                let receipt = self.io.core.command_waits.receipt_of(&command);
                match self
                    .io
                    .core
                    .placement_acks
                    .hold(&self.store, command, receipt, now)
                {
                    Ok(()) => {
                        self.release_held(now);
                        return;
                    }
                    Err(command) => event = Event::Command(command),
                }
            }
        }
        if self.venue.orders_named_by_client_id()
            && let Event::Command(command) = &mut event
        {
            crate::placement_acks::resolve_client_ids(&self.store, command);
        }
        if self.public_feed_policy() != PublicFeedPolicy::Direct
            && matches!(&event, Event::WsOpened { socket } | Event::WsBinary { socket, .. }
            | Event::WsMessage { socket, .. } | Event::WsClosed { socket, .. }
            | Event::WsRouteExhausted { socket } if socket.0 == 0)
        {
            return;
        }
        #[cfg(feature = "order-locks")]
        if self.venue.guard_order_mutations()
            && let Event::Command(command) = &event
            && let Some(id) = command.completion_id()
            && !self.io.core.active_commands.insert(id)
        {
            self.duplicate_command();
            return;
        }
        if let Event::Command(command) = &event
            && let Some(behind) = self.stop_covered_ladders(now, command)
            // Where orders are locked, `cancel_split` waits for the ladder itself, and lets the
            // other orders go first.
            && !(cfg!(feature = "cancel-split")
                && self.venue.guard_order_mutations()
                && matches!(command, Command::CancelSymbolOrders { .. }))
        {
            let Event::Command(command) = event else {
                unreachable!()
            };
            let receipt = self.io.core.command_waits.receipt_of(&command);
            self.io.core.order_pace.hold(command, receipt, behind);
            return;
        }
        self.begin_event_scope();
        #[cfg(feature = "command-tracking")]
        if matches!(&event, Event::Command(_)) {
            self.commands_received = true;
        }
        #[cfg(feature = "book-deltas")]
        match &event {
            Event::Command(Command::SubscribeOrderBook { symbol }) => {
                self.request_book_resync(symbol);
            }
            Event::Command(Command::UnsubscribeOrderBook { symbol }) => {
                self.book_baselines.remove(symbol);
            }
            _ => {}
        }
        if self.public_feed_policy() != PublicFeedPolicy::Direct {
            match &event {
                // It opens no feed there: it says which prices its source streams.
                Event::Command(Command::SetTickerInterest { .. }) if self.io.core.frame_fed => {}
                Event::Command(Command::UnsubscribeOrderBook { symbol }) => {
                    self.shared_books.remove(symbol);
                    return;
                }
                Event::Command(Command::SetTickerReceipts { symbols }) => {
                    if !symbols.is_empty() {
                        let mut cx = Cx {
                            now,
                            store: &mut self.store,
                            io: &mut self.io,
                        };
                        cx.notice(
                            Level::Warn,
                            log_code::TICKER_RECEIPTS_UNSUPPORTED,
                            "Ticker receipts are not supported on an account without its own price feed",
                        );
                    }
                    return;
                }
                Event::Command(
                    Command::SetTickerSymbols { .. }
                    | Command::SetTickerInterest { .. }
                    | Command::SubscribeOrderBook { .. }
                    | Command::SubscribeCandles { .. }
                    | Command::UnsubscribeCandles { .. },
                ) => return,
                _ => {}
            }
        }

        let mut cx = Cx {
            now,
            store: &mut self.store,
            io: &mut self.io,
        };
        if !cx.io.core.unsupported_route_reported
            && let Some(at) = self.startup_watch_at
            && now >= at
        {
            let fields = self.venue.startup_diagnostics(cx.store);
            self.startup_watch_at = watch_startup(&mut cx, self.startup_started_at, fields)
                .then_some(now + STARTUP_REPEAT_MS);
        }
        #[cfg(feature = "managed-sockets")]
        if V::managed_sockets() && self.io.managed_socket_active() {
            // Managed ingress shares the ordinary event prelude and epilogue.
            // In particular health accounting is reset once per host event.
            if self.handle_managed_socket(now, &event) {
                self.finish_event_scope(now);
                return;
            }
        }
        let mut cx = Cx {
            now,
            store: &mut self.store,
            io: &mut self.io,
        };
        match event {
            Event::BackgroundReadAdmission { token, expires_at } => self
                .venue
                .on_background_read_admission(&mut cx, token, expires_at),
            Event::Command(Command::RepairSubscription(topic)) => {
                self.repair_subscription(now, &topic);
            }
            Event::Command(Command::SetTickerReceipts { symbols }) => {
                cx.store.set_ticker_receipts(symbols);
            }
            Event::Command(Command::SetTickerInterest { interest }) => {
                self.venue.on_ticker_interest(&mut cx, interest)
            }
            Event::Command(Command::SetBuilderFee { fee }) => self.venue.on_builder_fee(fee),
            // Before the frame-fed refusal: an unimplemented read is Unsupported there too.
            Event::Command(Command::Venue {
                command,
                action: VenueAction::ReadPositions,
            }) if cx.io.core.frame_fed || !self.venue.capabilities().fresh_positions => {
                cx.refuse_before_entry(
                    command,
                    VenueError::new(UNSUPPORTED_VENUE_ACTION)
                        .kind(ErrorKind::Unsupported)
                        .outcome(crate::Outcome::NotSent),
                );
            }
            Event::Command(command)
                if cx.io.core.frame_fed
                    && crate::frame_fed::refusal(&command, cx.store.loaded().markets).is_some() =>
            {
                let message = crate::frame_fed::refusal(&command, cx.store.loaded().markets)
                    .expect("checked by the guard");
                if let Some(id) = command.completion_id() {
                    cx.refuse_before_entry(
                        id,
                        VenueError::new(message).outcome(crate::Outcome::NotSent),
                    );
                }
            }
            Event::PollScaleChanged { scale } => {
                if scale.is_nan() || scale <= 0. {
                    return;
                }
                let (polls, mut sink) = cx.io.polls();
                let ceiling = polls.ceiling_ms;
                polls.set_policy(now, Some(scale), ceiling, &mut sink);
                self.venue.on_poll_scale(&mut cx, scale)
            }
            Event::NetworkRestored => cx.redial_waiting_sockets(),
            Event::ReconnectRoutes => {
                if std::mem::take(&mut cx.io.core.unsupported_route_reported) {
                    self.startup_started_at = Some(now);
                    self.startup_watch_at = Some(now + STARTUP_WATCH_MS);
                    self.venue.on_reconnect_routes(&mut cx);
                }
            }
            Event::PollCeilingChanged { ceiling_ms } => {
                let ceiling_ms = ceiling_ms.filter(|ms| ms.is_finite() && *ms > 0.);
                let (polls, mut sink) = cx.io.polls();
                let scale = polls.scale;
                polls.set_policy(now, scale, ceiling_ms, &mut sink);
            }
            Event::WsOpened { socket } => {
                cx.io.core.sockets.opened(socket);
                cx.io.core.health.ws_opened = cx.io.core.health.ws_opened.saturating_add(1);
                self.venue.on_open(&mut cx, socket)
            }
            Event::WsBinary { socket, data } => {
                cx.io
                    .core
                    .sockets
                    .received(socket, now, &mut cx.io.core.health);
                self.venue.on_binary(&mut cx, socket, data)
            }
            Event::WsMessage { socket, text } => {
                cx.io
                    .core
                    .sockets
                    .received(socket, now, &mut cx.io.core.health);
                // Only managed venues pay for the shared non-inlined delivery boundary.
                #[cfg(feature = "managed-sockets")]
                if V::managed_sockets() {
                    Self::deliver_socket_message(&mut self.venue, &mut cx, socket, text);
                } else {
                    self.venue.on_message(&mut cx, socket, text);
                }
                #[cfg(not(feature = "managed-sockets"))]
                self.venue.on_message(&mut cx, socket, text);
            }
            // One terminal body for both: exhaustion is a close unless the venue opts in.
            Event::WsClosed { socket, .. } | Event::WsRouteExhausted { socket } => {
                let (code, exhausted) = match event {
                    Event::WsClosed { code, .. } => (code, false),
                    _ => (ROUTE_EXHAUSTED_CLOSE, true),
                };
                for timer in cx.io.core.signing.close_socket(socket) {
                    if timer.0 != 0 {
                        cx.io.core.actions.push(Action::ClearTimer { timer });
                    }
                }
                cx.io.core.sockets.closed(socket, true);
                if !exhausted {
                    cx.io.core.health.count(log_code::WS_CLOSED);
                }
                if exhausted && V::route_exhaustion() {
                    self.venue.on_route_exhausted(&mut cx, socket)
                } else {
                    self.venue.on_close(&mut cx, socket, code)
                }
            }
            Event::HttpResponse { request, response } => {
                self.http_start(now, request, response.status, response.headers);
                self.http_chunk(now, request, response.body.as_bytes());
                self.http_end(now, request);
            }
            Event::HttpStart {
                request,
                status,
                headers,
            } => self.http_start(now, request, status, headers),
            Event::HttpChunk { request, data } => self.http_chunk(now, request, data),
            Event::HttpEnd { request } => self.http_end(now, request),
            Event::Signed { .. } => unreachable!("handled before venue dispatch"),
            Event::HttpFailed { request, error } => {
                #[cfg(feature = "order-locks")]
                cx.io.core.order_read_tokens.remove(&request);
                if let Some(pending) = cx.io.core.signing.remove_request(request)
                    && pending.timer.0 != 0
                {
                    cx.io.core.actions.push(Action::ClearTimer {
                        timer: pending.timer,
                    });
                }
                cx.io.core.streams.remove(&request);
                cx.io.core.incoming.remove(&request);
                if let Some(pending) = cx.io.pending.remove(&request) {
                    cx.store.record_request_outcome(None);
                    cx.io.core.health.count(log_code::HTTP_FAILED);
                    let kind = cx.io.core.http_failure_kind;
                    let make_failure = || VenueError::http_failure(error, kind);
                    cx.io.core.startup_causes.failed(
                        &mut cx.io.core.startup_delivery,
                        &make_failure(),
                        false,
                    );
                    let independent = if V::independent_write_plans() {
                        cx.io.core.http_delivery.as_ref().and_then(|delivery| {
                            cx.io.core.request_contexts.independent_failure(delivery)
                        })
                    } else {
                        None
                    };
                    if let Some(failure) = independent {
                        cx.with_independent_write_failure(failure, |cx, failure| {
                            self.venue.on_http_failed(cx, pending.value, failure)
                        });
                    } else {
                        #[cfg(feature = "http-plans")]
                        {
                            use request_context_registry::ReleasedReadFailure;
                            let origin = if kind == ErrorKind::Network {
                                Some(ReleasedReadFailure::Network)
                            } else if _physical_timeout && kind == ErrorKind::Timeout {
                                Some(ReleasedReadFailure::PhysicalTimeout)
                            } else {
                                None
                            };
                            cx.with_read_plan_failure_origin(origin, make_failure, |cx| {
                                self.venue.on_http_failed(cx, pending.value, make_failure());
                            });
                        }
                        #[cfg(not(feature = "http-plans"))]
                        cx.with_owned_read_failure(make_failure, |cx| {
                            self.venue.on_http_failed(cx, pending.value, make_failure());
                        });
                    }
                }
            }
            Event::TimerFired { timer } => {
                if cx.io.core.timers.remove(&timer).is_some() {
                    let logical = cx.io.core.polls.fired(timer).unwrap_or(timer);
                    self.venue.on_timer(&mut cx, logical);
                }
            }
            Event::Command(Command::Venue {
                command,
                action: VenueAction::RefreshOrdersWithToken { ref symbols, .. },
            }) if !cfg!(feature = "order-locks")
                || cx.io.core.frame_fed
                || !self.venue.refreshes_orders()
                || symbols.as_ref().map_or_else(
                    || !self.venue.refreshes_account_orders(),
                    |symbols| {
                        !symbols
                            .iter()
                            .any(|symbol| self.venue.refreshes_orders_symbol(symbol))
                    },
                ) =>
            {
                cx.refuse_before_entry(
                    command,
                    VenueError::new("This source cannot refresh orders for the requested scope")
                        .kind(ErrorKind::Unsupported)
                        .outcome(crate::Outcome::NotSent),
                );
            }
            Event::Command(Command::Venue {
                command,
                action:
                    VenueAction::RefreshOrders {
                        symbols: Some(ref symbols),
                    },
            }) if symbols.iter().all(String::is_empty) => {
                cx.done(command, "null".into());
            }
            Event::Command(Command::Venue {
                command,
                action: VenueAction::RefreshOrders { symbols: None },
            }) if self.venue.refreshes_orders() && !self.venue.refreshes_account_orders() => {
                if !cx.io.core.frame_fed {
                    self.venue.reconcile_uncertain(&mut cx, None);
                }
                cx.done(command, "null".into());
            }
            Event::Command(Command::Venue {
                command,
                action:
                    _action @ (VenueAction::RefreshOrders { .. }
                    | VenueAction::RefreshOrdersWithToken { .. }),
            }) => {
                // Every ask opens a newer epoch, so only a read released after
                // it answers it; one read in flight at a time (H3, H7).
                #[cfg(feature = "order-locks")]
                if !cx.io.core.frame_fed && self.venue.refreshes_orders() {
                    let epoch = cx.io.core.order_locks.advance();
                    let symbols = match _action {
                        VenueAction::RefreshOrdersWithToken { mut symbols, token } => {
                            // A symbol this source cannot read never stops the others.
                            if let Some(symbols) = &mut symbols {
                                symbols.retain(|symbol| {
                                    symbol.is_empty() || self.venue.refreshes_orders_symbol(symbol)
                                });
                            }
                            if !cx
                                .store
                                .set_orders_read_token(epoch, token, symbols.as_deref())
                            {
                                cx.refuse_before_entry(
                                    command,
                                    VenueError::new(
                                        "Orders refresh token is invalid or the source is busy",
                                    )
                                    .outcome(crate::Outcome::NotSent),
                                );
                                return;
                            }
                            symbols
                        }
                        VenueAction::RefreshOrders { symbols } => symbols.map(|mut symbols| {
                            symbols.retain(|symbol| !symbol.is_empty());
                            symbols
                        }),
                        _ => unreachable!(),
                    };
                    let refresh = &mut cx.io.core.orders_refresh;
                    refresh.ask(epoch, symbols);
                    if let Some(scope) = refresh.start(now) {
                        cx.io.queue_reconcile(scope, now);
                    }
                }
                if !cx.io.core.frame_fed && !self.venue.refreshes_orders() {
                    self.venue.refresh_uncovered_orders(&mut cx);
                }
                cx.done(command, "null".into());
            }
            Event::Command(Command::Venue {
                command,
                action: VenueAction::RefreshSettings { symbol },
            }) => {
                // A data source re-reads what a frame-fed engine just changed.
                self.venue.refresh_settings(&mut cx, symbol.as_deref());
                cx.done(command, "null".into());
            }
            #[cfg(feature = "command-cover-filled-part")]
            Event::Command(Command::Venue {
                command,
                action: VenueAction::FilledPartsDue,
            }) if self.venue.capabilities().attached_stop_starts_when_whole => {
                let due = cx.io.core.cover_due.answer(cx.store, now);
                cx.done(command, due);
            }
            Event::Command(Command::Venue {
                command,
                action: VenueAction::CancelAccountAtOnce,
            }) => cx.done(command, "[]".into()),
            Event::Command(Command::Venue {
                command,
                action: VenueAction::CancelLeftOrders,
            }) if !self.venue.capabilities().nuke_account_cancel
                || !self.venue.lists_whole_account() =>
            {
                cx.done(command, "[]".into());
            }
            #[cfg(feature = "cancel-split")]
            Event::Command(Command::Venue {
                command,
                action: action @ (VenueAction::CancelAccountOrders | VenueAction::CancelLeftOrders),
            }) if action == VenueAction::CancelLeftOrders
                || self.venue.capabilities().nuke_account_cancel
                    && !self.venue.cancels_whole_account() =>
            {
                #[cfg(not(target_arch = "wasm32"))]
                let fenced = (cx.io.core.request_contexts)
                    .command_authority(command)
                    .is_some();
                #[cfg(target_arch = "wasm32")]
                let fenced = false;
                let shape = cancel_shape(&self.venue, fenced, true);
                let misses = self.venue.capabilities().symbol_cancel_misses_unseen;
                let core = &mut cx.io.core;
                let locks = &core.order_locks;
                let plain = action == VenueAction::CancelLeftOrders;
                (core.cancel_splits).begin_account(command, cx.store, locks, &shape, misses, plain);
            }
            Event::Command(Command::Venue { command, action }) => {
                cx.io.begin_command_entry(Some(command));
                // A venue action is never a setting; a reused id drops an earlier label.
                cx.io.core.setting_commands.remove(&command);
                #[cfg(feature = "command-referrer")]
                cx.io.core.background_writes.remove(&command);
                let intent = Command::Venue {
                    command,
                    action: action.clone(),
                }
                .write_intent();
                #[cfg(feature = "gone-orders")]
                if action == VenueAction::CancelAccountOrders {
                    cx.plain_cancel(command, String::new(), None);
                }
                #[cfg(feature = "cancel-split")]
                if action == VenueAction::CancelAccountOrders {
                    let misses = self.venue.capabilities().symbol_cancel_misses_unseen;
                    let locks = &cx.io.core.order_locks;
                    (cx.io.core.cancel_splits).begin_whole(command, "", cx.store, locks, misses);
                }
                cx.io.core.request_contexts.dispatch = Some((command, intent));
                cx.io.core.request_contexts.dispatch_class =
                    crate::request_budget::RequestClass::venue_action(&action);
                #[cfg(not(target_arch = "wasm32"))]
                {
                    cx.io.core.request_contexts.budget_read_only_dispatch = !matches!(
                        action,
                        VenueAction::ScheduleCancel { .. }
                            | VenueAction::CancelAccountOrders
                            | VenueAction::SetAccountTier { .. }
                    );
                    #[cfg(feature = "command-referrer")]
                    if action == VenueAction::EnsureReferrer {
                        cx.io.core.request_contexts.budget_read_only_dispatch = false;
                    }
                }
                self.venue.on_venue_action(&mut cx, command, action);
                #[cfg(not(target_arch = "wasm32"))]
                {
                    cx.io.core.request_contexts.budget_read_only_dispatch = false;
                }
                cx.io.core.request_contexts.dispatch_class = Default::default();
                cx.io.core.request_contexts.dispatch = None;
                cx.io.end_command_entry();
            }
            Event::Command(Command::FetchAccount { command })
                if self.venue.capabilities().account == AccountLookup::Unsupported =>
            {
                cx.refuse_before_entry(command, UNSUPPORTED_VENUE_ACTION);
            }
            Event::Command(Command::CancelOrdersWithSymbols { command, .. })
                if !self.venue.answers_cancel_with_symbols() =>
            {
                cx.refuse_before_entry(
                    command,
                    VenueError::new("symbol-routed cancellation is unsupported by this venue")
                        .kind(ErrorKind::Unsupported)
                        .outcome(crate::Outcome::NotSent),
                );
            }
            Event::Command(Command::AmendOrderWithSymbol { command, .. })
                if !self.venue.capabilities().amend_with_symbol =>
            {
                cx.refuse_before_entry(
                    command,
                    "symbol-aware amendment is unsupported by this venue",
                );
            }
            // A stop or take profit edit that cannot stand: refused before its cancel.
            Event::Command(Command::AmendOrder {
                command,
                ref id,
                price,
                ..
            }) if crate::protective_amend::refusal(cx.store, id, price, now, |store, order| {
                self.venue.judges_protective_amend(store, order)
            })
            .is_some() =>
            {
                let reason =
                    crate::protective_amend::refusal(cx.store, id, price, now, |store, order| {
                        self.venue.judges_protective_amend(store, order)
                    });
                cx.refuse_before_entry(command, crate::protective_amend::refused(reason));
            }
            #[cfg(feature = "command-kucoinspot")]
            Event::Command(Command::AmendOrderWithSymbol {
                command,
                ref id,
                price,
                ..
            }) if crate::protective_amend::refusal(cx.store, id, price, now, |store, order| {
                self.venue.judges_protective_amend(store, order)
            })
            .is_some() =>
            {
                let reason =
                    crate::protective_amend::refusal(cx.store, id, price, now, |store, order| {
                        self.venue.judges_protective_amend(store, order)
                    });
                cx.refuse_before_entry(command, crate::protective_amend::refused(reason));
            }
            // One that can be sent is a plain command by now.
            Event::Command(
                command @ (Command::PlaceSizedOrders { .. } | Command::AmendOrderSize { .. }),
            ) => {
                if let Some(Err(error)) = sized {
                    cx.refuse_before_entry(command.completion_id().unwrap_or_default(), error);
                }
            }
            Event::Command(command) => {
                let command = if let Command::CancelVisibleOrder { command, order } = command {
                    // Only opted-in venues: a row decoded from JSON loses Rust-only routing
                    // evidence (Binance's `native_algo`), so no other route may be guessed.
                    if !cx.io.core.frame_fed
                        || !self.venue.capabilities().symbol_cancel_misses_unseen
                        || !cx.store.keep_visible_cancel_order(command, &order)
                    {
                        cx.refuse_before_entry(
                            command,
                            VenueError::new(
                                "Visible order cancellation requires this page's open row",
                            )
                            .outcome(crate::Outcome::NotSent),
                        );
                        return;
                    }
                    cx.io.core.visible_cancel_commands.push(command);
                    Command::CancelOrders {
                        command,
                        ids: vec![order.id],
                    }
                } else if let Command::CancelOrdersWithoutStop { command, ids } = command {
                    match self.venue.capabilities().attached_stop_starts_when_whole {
                        true => Command::CancelOrdersWithoutStop { command, ids },
                        false => Command::CancelOrders { command, ids },
                    }
                } else {
                    command
                };
                if let Command::CoverFilledPart { command, .. } = &command
                    && !self.venue.capabilities().attached_stop_starts_when_whole
                {
                    cx.refuse_before_entry(
                        *command,
                        VenueError::new("A partly filled order's own stop already works here")
                            .kind(ErrorKind::Unsupported)
                            .outcome(crate::Outcome::NotSent),
                    );
                    return;
                }
                #[cfg(feature = "command-cover-filled-part")]
                if let Command::CoverFilledPart { command, id } = &command {
                    cx.io.core.cover_due.asked(*command, id);
                }
                // TEAL-1285: a pair the venue can't link must never become two separate orders.
                if let Command::PlaceOrders { command, orders } = &command
                    && orders.iter().any(PlaceOrderOpts::linked_exit_pair)
                    && let Some(refusal) = orders.iter().find_map(|order| {
                        order.linked_exit_refusal(
                            self.venue.capabilities().linked_sell_exits,
                            self.venue.capabilities().links_resting_exits,
                            self.venue.display_name(),
                        )
                    })
                {
                    cx.refuse_before_entry(
                        *command,
                        VenueError::new(refusal).outcome(crate::Outcome::NotSent),
                    );
                    return;
                }
                #[cfg(feature = "cancel-split")]
                let command = {
                    let looks_beyond = cx.cancel_all_looks_beyond();
                    let venue = &self.venue;
                    let group = |order: &crate::model::Order| venue.cancel_group(order);
                    #[cfg(not(target_arch = "wasm32"))]
                    let fenced = command.completion_id().is_some_and(|id| {
                        let contexts = &cx.io.core.request_contexts;
                        contexts.command_authority(id).is_some()
                    });
                    #[cfg(target_arch = "wasm32")]
                    let fenced = false;
                    use crate::cancel_split::Begun;
                    let locks = &cx.io.core.order_locks;
                    let splits = &mut cx.io.core.cancel_splits;
                    let locked = |command: &Command| {
                        venue.guard_order_mutations()
                            || venue.guards_order_mutation(cx.store, command)
                    };
                    let misses = venue.capabilities().symbol_cancel_misses_unseen;
                    let held = locked(&command);
                    let looks = looks_beyond && command.completion_id() != splits.known_only;
                    let shape = cancel_shape(venue, fenced, looks);
                    let all = match &command {
                        Command::CancelSymbolOrders { command, symbol }
                            if venue.runs_own_cancel_all() =>
                        {
                            splits.begin_whole(*command, symbol, cx.store, locks, misses);
                            Begun::Whole
                        }
                        _ => splits.begin_all(&command, cx.store, locks, held, &shape, misses),
                    };
                    let asked = command;
                    let command = match &all {
                        Begun::Part(free) => free.clone(),
                        _ => asked.clone(),
                    };
                    let locked = locked(&command);
                    let busy = |id: &str, symbol: &str| {
                        locks.busy(id, symbol, cx.store).filter(|_| locked)
                    };
                    let family = |id: &str, row: Option<&crate::model::Order>| match row {
                        Some(order) => venue.cancel_family(order),
                        None => venue.acknowledged_cancel_family(id),
                    };
                    let begun = match all {
                        Begun::Waits => Begun::Waits,
                        _ => splits.begin(&command, cx.store, shape, busy, group, family),
                    };
                    let shared = command.completion_id().map(|id| splits.shared(id));
                    // Known to wait for them first: the venue may end one at once.
                    for running in shared.unwrap_or_default() {
                        self.venue.cancel_asked_again(&mut cx, running, &asked);
                    }
                    match begun {
                        Begun::Whole => command,
                        Begun::Part(first) => first,
                        Begun::Waits => return,
                    }
                };
                #[cfg(feature = "gone-orders")]
                match &command {
                    Command::CancelOrders { command, ids } => {
                        let ids = ids.iter().map(|id| (id.clone(), String::new())).collect();
                        cx.plain_cancel(*command, String::new(), Some(ids));
                    }
                    Command::CancelOrdersWithSymbols {
                        command, orders, ..
                    } => {
                        let ids = orders
                            .iter()
                            .map(|order| (order.id.clone(), order.symbol.clone()))
                            .collect();
                        cx.plain_cancel(*command, String::new(), Some(ids));
                    }
                    Command::CancelSymbolOrders { command, symbol } => {
                        cx.plain_cancel(*command, symbol.clone(), None);
                    }
                    _ => {}
                }
                // AGT-120: legs on an order that can only reduce would outlive the position,
                // so the whole command is refused before any lock, fence or venue sees it.
                // A linked pair has no entry to outlive: its two sides are the order.
                if let Command::PlaceOrders { command, orders } = &command
                    && orders.iter().any(|order| {
                        order.reduce_only_with_attached_legs() && !order.linked_exit_pair()
                    })
                {
                    cx.refuse_before_entry(
                        *command,
                        VenueError::new(crate::model::REDUCE_ONLY_LEGS_REFUSAL)
                            .outcome(crate::Outcome::NotSent),
                    );
                    return;
                }
                // TEAL-1255: Spot has no short, so such a buy would spend cash; nothing is sent.
                if let Command::PlaceOrders { command, orders } = &command
                    && let Some((index, order, reason)) =
                        orders.iter().enumerate().find_map(|(index, order)| {
                            let spot = cx.store.market(&order.symbol)?.is_spot == Some(true);
                            let reason = order.position_only_buy().filter(|_| spot)?;
                            Some((index, order, reason))
                        })
                {
                    // The whole batch is refused, so say which order caused it.
                    let message = if orders.len() == 1 {
                        reason.to_owned()
                    } else {
                        format!(
                            "Order {} of {} ({} buy): {reason}",
                            index + 1,
                            orders.len(),
                            order.symbol
                        )
                    };
                    cx.refuse_before_entry(
                        *command,
                        VenueError::new(message)
                            .kind(ErrorKind::InvalidInput)
                            .outcome(crate::Outcome::NotSent),
                    );
                    return;
                }
                // TEAL-1181, TEAL-1285: the legs are not tied to the entry's fill, so nothing is sent.
                let capabilities = self.venue.capabilities();
                if let Command::PlaceOrders { command, orders } = &command
                    && capabilities.refuses_resting_entry_legs
                    && orders.iter().any(|order| {
                        order.limit_with_untied_legs(capabilities.enforces_reduce_only)
                    })
                {
                    cx.refuse_before_entry(
                        *command,
                        VenueError::new(crate::model::resting_entry_legs_refusal(
                            self.venue.display_name(),
                            capabilities.enforces_reduce_only,
                        ))
                        .outcome(crate::Outcome::NotSent),
                    );
                    return;
                }
                let mut command = command;
                // TEAL-1370: `close` only ever reduces a position, so every venue gets it as
                // reduce-only. Spot has no position; an unlisted market is not taken for Spot.
                if let Command::PlaceOrders { orders, .. } = &mut command {
                    for order in orders.iter_mut().filter(|o| o.close == Some(true)) {
                        let market = cx.store.market(&order.symbol);
                        if market.is_none_or(|market| market.is_spot != Some(true)) {
                            order.reduce_only = Some(true);
                        }
                    }
                }
                if let Command::PlaceOrders { command, orders } = &mut command
                    && let Some(reason) = orders.iter_mut().find_map(|order| {
                        order.settle_trigger(
                            self.venue.display_name(),
                            self.venue.places_stop_limits(),
                            self.venue.trigger_entries(),
                        )
                    })
                {
                    cx.refuse_before_entry(
                        *command,
                        VenueError::new(reason).outcome(crate::Outcome::NotSent),
                    );
                    return;
                }
                let minimum =
                    |market: &crate::model::Market, kind| self.venue.order_minimum(market, kind);
                // One that had to wait comes back as a plain command.
                let mut settled = sized.and_then(Result::ok);
                let sized = match &settled {
                    Some(settled) => settled.sized.clone(),
                    None => (cx.io.core.untold_sizes.sized(command.completion_id())).to_vec(),
                };
                let size_rules = crate::order_minimum::SizeRules {
                    in_coins: &sized,
                    ..self.venue.size_rules()
                };
                let checked = crate::order_minimum::settle_command(
                    cx.store,
                    &mut command,
                    &minimum,
                    &size_rules,
                );
                let mut held = match checked {
                    Ok((held, rounded)) => {
                        if let (Some(held), Some(settled)) = (&held, &mut settled) {
                            settled.told.retain(|size| !held.holds(size.index));
                            settled.sized = held.places_left(&settled.sized);
                        }
                        let core = &mut cx.io.core;
                        tell_rounded_sizes(
                            command.completion_id().unwrap_or_default(),
                            rounded,
                            &mut core.actions,
                            &mut core.health,
                            core.min_level,
                        );
                        held
                    }
                    Err(error) => {
                        cx.refuse_before_entry(command.completion_id().unwrap_or_default(), error);
                        return;
                    }
                };
                #[cfg(feature = "order-locks")]
                let admission = crate::order_locks::Admission {
                    only_closes: enforced_close(&self.venue, cx.store, &command)
                        || closing_stop_move(
                            &self.venue,
                            cx.store,
                            &cx.io.core.order_locks,
                            &command,
                        ),
                    covers_position: matches!(&command, Command::PlaceOrders { orders, .. }
                    if orders.iter().any(|order| {
                        order.has_attached_legs()
                            && self.venue.entry_stop_covers_position(cx.store, order)
                    })),
                };
                #[cfg(feature = "order-locks")]
                let guarded = self.venue.guard_order_mutations()
                    || self.venue.guards_order_mutation(cx.store, &command);
                // Kept only once this command is known not to repeat a live one's ID.
                #[cfg(feature = "order-locks")]
                let unchecked = !guarded;
                #[cfg(not(feature = "order-locks"))]
                let unchecked = true;
                if unchecked {
                    cx.io.core.held_openings.keep(held.take());
                    if let Some(settled) = settled.take() {
                        cx.io.core.untold_sizes.keep(settled);
                    }
                }
                #[cfg(feature = "order-locks")]
                if guarded {
                    let locked = match &command {
                        Command::PlaceOrders { command, .. }
                        | Command::AmendOrder { command, .. }
                        | Command::AmendOrderWithSymbol { command, .. }
                        | Command::CancelOrders { command, .. }
                        | Command::CancelOrdersWithoutStop { command, .. }
                        | Command::CoverFilledPart { command, .. }
                        | Command::CancelOrdersWithSymbols { command, .. }
                        | Command::CancelSymbolOrders { command, .. } => Some(*command),
                        _ => None,
                    };
                    if locked.is_some_and(|id| cx.io.core.order_locks.contains(id)) {
                        cx.notice(
                            Level::Error,
                            log_code::COMMAND_DUPLICATE,
                            "Order command ID is already in flight",
                        );
                        return;
                    }
                    cx.io.core.held_openings.keep(held.take());
                    if let Some(settled) = settled.take() {
                        cx.io.core.untold_sizes.keep(settled);
                    }
                    if cx
                        .io
                        .core
                        .order_locks
                        .defer(&command, cx.io.core.command_waits.receipt_of(&command))
                    {
                        return;
                    }
                    if (!matches!(command, Command::PlaceOrders { .. })
                        || self.venue.guard_pending_placements())
                        && let Err(refusal) = cx
                            .io
                            .core
                            .order_locks
                            .acquire_admitting(&command, cx.store, admission)
                    {
                        let error = match refusal {
                            crate::order_locks::Refusal::Capacity(_) => {
                                VenueError::new(crate::order_locks::CAPACITY_REACHED)
                                    .kind(ErrorKind::Internal)
                                    .outcome(crate::Outcome::NotSent)
                            }
                            crate::order_locks::Refusal::Uncertain(_) => fence_refusal(
                                &uncertain_placement(
                                    &self.venue,
                                    cx.store,
                                    &cx.io.core.order_locks,
                                    &command,
                                ),
                                cx.io.core.fence_hold.as_deref(),
                            ),
                            // Refused before entry, so nothing went out (EKT).
                            crate::order_locks::Refusal::Conflict(_) => VenueError::new(
                                "Order amendment or cancellation is already in flight",
                            )
                            .outcome(crate::Outcome::NotSent),
                        };
                        let (crate::order_locks::Refusal::Conflict(id)
                        | crate::order_locks::Refusal::Capacity(id)
                        | crate::order_locks::Refusal::Uncertain(id)) = refusal;
                        cx.refuse_before_entry(id, error);
                        return;
                    }
                }
                // A command no lock scope holds is still fenced, and a placement or amend is
                // marked so its own Unknown outcome fences its symbols.
                #[cfg(feature = "order-locks")]
                if !(guarded
                    && (!matches!(command, Command::PlaceOrders { .. })
                        || self.venue.guard_pending_placements()))
                    && let Err(id) =
                        (cx.io.core.order_locks).admit_unscoped(&command, cx.store, admission)
                {
                    let message = uncertain_placement(
                        &self.venue,
                        cx.store,
                        &cx.io.core.order_locks,
                        &command,
                    );
                    cx.refuse_before_entry(
                        id,
                        fence_refusal(&message, cx.io.core.fence_hold.as_deref()),
                    );
                    return;
                }
                let options = self.venue.capabilities().options;
                if options.is_none() {
                    let unsupported = match &command {
                        Command::FetchOptionChain { command, .. }
                        | Command::FetchOptionChains { command }
                        | Command::FetchAccountGreeks { command } => Some(*command),
                        Command::PlaceOrders { command, orders }
                            if orders
                                .iter()
                                .any(|order| order.implied_volatility.is_some()) =>
                        {
                            Some(*command)
                        }
                        _ => None,
                    };
                    if let Some(command) = unsupported {
                        cx.refuse_before_entry(command, "Options are not enabled on this account");
                        return;
                    }
                }
                if let Some((command, reason)) =
                    options.and_then(|options| option_refusal(&options, cx.store, &command))
                {
                    let message = match self.venue.display_name() {
                        Some(venue) => format!("{venue} options {reason}"),
                        None => format!("Options on this venue {reason}"),
                    };
                    cx.refuse_before_entry(
                        command,
                        VenueError::new(message)
                            .kind(ErrorKind::Unsupported)
                            .outcome(crate::Outcome::NotSent),
                    );
                    return;
                }
                #[cfg(feature = "cancel-split")]
                cx.io.core.cancel_splits.admitted(&command, cx.store);
                cx.io.begin_command_entry(command.completion_id());
                let core = &mut cx.io.core;
                tell_sent_sizes(
                    command.completion_id(),
                    &mut core.untold_sizes,
                    &mut core.actions,
                    &mut core.health,
                    core.min_level,
                );
                // The classifier takes intent from the command, never the venue
                // (an amend's cancel leg is still an amend).
                cx.io.core.request_contexts.dispatch = command
                    .completion_id()
                    .map(|id| (id, command.write_intent()));
                // A reused id never inherits an earlier setting's label.
                match cx.io.core.request_contexts.dispatch {
                    Some((id, crate::classify::Intent::Setting)) => {
                        cx.io.core.setting_commands.insert(id);
                    }
                    Some((id, _)) => {
                        cx.io.core.setting_commands.remove(&id);
                    }
                    None => {}
                }
                cx.io.core.request_contexts.dispatch_class =
                    crate::request_budget::RequestClass::command(&command);
                self.venue.on_command(&mut cx, command);
                cx.io.core.request_contexts.dispatch_class = Default::default();
                cx.io.core.request_contexts.dispatch = None;
                cx.io.end_command_entry();
            }
        }
        self.finish_event_scope(now);
    }

    /// Re-sends the venue's native subscribe for one live topic; every
    /// refusal is a visible `subscription.rejected` warning, never a panic.
    #[inline(never)]
    fn repair_subscription(&mut self, now: f64, topic: &SubscriptionTopic) {
        let Err(reason) = self.try_repair_subscription(now, topic) else {
            return;
        };
        let venue = std::any::type_name::<V>()
            .rsplit("::")
            .next()
            .unwrap_or_default();
        Cx {
            now,
            store: &mut self.store,
            io: &mut self.io,
        }
        .event(
            Level::Warn,
            log_code::SUBSCRIPTION_REJECTED,
            format!("{venue} cannot repair the {topic} subscription: {reason}"),
            vec![("venue", venue.into()), ("topic", topic.to_string().into())],
        );
    }

    fn try_repair_subscription(
        &mut self,
        now: f64,
        topic: &SubscriptionTopic,
    ) -> Result<(), String> {
        if self.io.core.frame_fed || self.public_feed_policy() != PublicFeedPolicy::Direct {
            return Err("public data comes from the host feed".into());
        }
        #[cfg(feature = "managed-sockets")]
        if V::managed_sockets() {
            let interests = self.venue.subscription_interests(&self.store, topic);
            if interests.is_empty() {
                let mut cx = Cx {
                    now,
                    store: &mut self.store,
                    io: &mut self.io,
                };
                return self
                    .venue
                    .repair_subscription(&mut cx, topic)
                    .unwrap_or_else(|| {
                        Err("the venue cannot name its stream for this topic".into())
                    });
            }
            // An optional stream that is not live is skipped; the rest still repair.
            let mut by_feed: Vec<(crate::socket_lifecycle::FeedId, Vec<String>)> = Vec::new();
            let mut skipped = Vec::new();
            for (feed, key) in interests {
                if !self.io.core.socket_driver.state.desires(feed, &key) {
                    skipped.push(key);
                } else if let Some((_, keys)) = by_feed.iter_mut().find(|(f, _)| *f == feed) {
                    keys.push(key);
                } else {
                    by_feed.push((feed, vec![key]));
                }
            }
            if by_feed.is_empty() {
                // A stream the venue itself withdrew (a refused subscribe) is its to retry.
                let mut cx = Cx {
                    now,
                    store: &mut self.store,
                    io: &mut self.io,
                };
                if let Some(result) = self.venue.repair_subscription(&mut cx, topic) {
                    return result;
                }
                return Err(format!("{} is not subscribed", skipped.join(", ")));
            }
            let mut cx = Cx {
                now,
                store: &mut self.store,
                io: &mut self.io,
            };
            cx.io
                .core
                .repaired
                .retain(|(_, at)| now - *at < REPEAT_REPAIR_WINDOW_MS);
            for (feed, keys) in by_feed {
                let silent = cx.io.core.socket_driver.data_silent_for(feed, now);
                // A topic repaired again so soon did not come back: its socket, not its
                // subscription, is at fault (the venue stopped one stream on a live socket).
                let repeat = keys
                    .iter()
                    .any(|key| cx.io.core.repaired.iter().any(|(held, _)| held == key));
                // Resubscribing on a socket that has carried no data cannot revive it.
                let reconnect = repeat || silent.is_some_and(|silent| silent >= REPAIR_SILENCE_MS);
                let last_data_ms =
                    silent.or_else(|| cx.io.core.socket_driver.received_age(feed, now));
                if reconnect {
                    cx.reconnect_silent_feed(feed);
                } else {
                    cx.repair_socket_interests(feed, keys.clone())
                        .map_err(|error| format!("repair refused: {error:?}"))?;
                }
                for key in &keys {
                    cx.io.core.repaired.retain(|(held, _)| held != key);
                    cx.io.core.repaired.push((key.clone(), now));
                }
                let outcome = if reconnect {
                    "reconnected"
                } else {
                    "resubscribed"
                };
                cx.event(
                    Level::Info,
                    log_code::SUBSCRIPTION_REPAIRED,
                    format!(
                        "{topic} repair {outcome}{}",
                        last_data_ms
                            .map(|ms| format!(" (feed last received {:.0} s ago)", ms / 1_000.))
                            .unwrap_or_default()
                    ),
                    vec![
                        ("topic", topic.to_string().into()),
                        ("outcome", outcome.into()),
                    ],
                );
            }
            return Ok(());
        }
        let mut cx = Cx {
            now,
            store: &mut self.store,
            io: &mut self.io,
        };
        self.venue
            .repair_subscription(&mut cx, topic)
            .unwrap_or_else(|| Err("the venue has no managed sockets".into()))
    }

    fn begin_event_scope(&mut self) {
        #[cfg(feature = "order-locks")]
        {
            self.io.core.order_response_token = None;
            self.io.core.order_response_read = None;
        }
        self.store.note_read_landing(None);
        self.io.core.auth_failure_counted = false;
    }

    fn count_http_status(&mut self, status: u16) {
        self.store.record_request_outcome(Some(status));
        if status == 429 {
            self.io.core.health.count(log_code::RATE_LIMITED);
        } else if status >= 500 {
            self.io.core.health.count(log_code::HTTP_FAILED);
        }
    }

    fn finish_event_scope(&mut self, now: f64) {
        #[cfg(feature = "http-plans")]
        if V::http_plans() {
            self.io.core.request_contexts.end_preflight_admission();
        }
        self.io.core.request_contexts.end_plan_admission();
        self.flush_bearer_fences(now);
        self.flush_http_owner_retirements();
        self.finish_deferred_commands(now);
        self.restore_shared_tickers(false, now);
        self.flush_http_owner_retirements();
        self.flush_http_plans(now);
    }

    #[inline(never)]
    fn finish_deferred_commands(&mut self, now: f64) {
        // Deferred commands are engine-owned work, not part of the HTTP codec
        // whose callback just released the lock. Do not lend that codec's
        // attempt authority to an unrelated internal finalization.
        #[cfg(feature = "http-plans")]
        {
            self.io.core.http_history_failure = None;
        }
        let delivery = self.io.core.http_delivery.take();
        let entry = self.io.core.command_entry.take();
        #[cfg(not(target_arch = "wasm32"))]
        let budget_delivery = std::mem::take(&mut self.io.core.budget_write_delivery);
        #[cfg(feature = "order-locks")]
        let order_response = self.io.core.order_response_token.take();
        self.venue.finish_deferred_commands(&mut Cx {
            now,
            store: &mut self.store,
            io: &mut self.io,
        });
        #[cfg(feature = "order-locks")]
        let ready = self.io.core.order_locks.ready();
        #[cfg(feature = "order-locks")]
        for (.., receipt) in &ready {
            self.io.core.command_waits.batch(*receipt);
        }
        #[cfg(feature = "order-locks")]
        for (command, receipt) in ready {
            let carried = command.completion_id().map(|id| (id, receipt));
            let outer = self.io.core.command_waits.carry(carried);
            if let Some(id) = command.completion_id() {
                self.io.core.active_commands.remove(&id);
            }
            // Not a new receipt: it keeps the receipt it was deferred with.
            self.handle_received(now, Event::Command(command));
            self.io.core.command_waits.carry(outer);
        }
        let core = &mut self.io.core;
        let waits = &core.command_waits;
        let ready = core.order_pace.ready(|id| waits.stamp(id).is_some());
        for (_, receipt) in &ready {
            self.io.core.command_waits.batch(*receipt);
        }
        for (command, receipt) in ready {
            let carried = command.completion_id().map(|id| (id, receipt));
            let outer = self.io.core.command_waits.carry(carried);
            #[cfg(feature = "order-locks")]
            if let Some(id) = command.completion_id() {
                self.io.core.active_commands.remove(&id);
            }
            self.handle_received(now, Event::Command(command));
            self.io.core.command_waits.carry(outer);
        }
        #[cfg(feature = "gone-orders")]
        self.read_gone_orders(now);
        self.process_socket_work(now);
        self.io.core.http_delivery = delivery;
        self.io.core.command_entry = entry;
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.io.core.budget_write_delivery = budget_delivery;
        }
        #[cfg(feature = "order-locks")]
        {
            self.io.core.order_response_token = order_response;
        }
        #[cfg(feature = "order-locks")]
        self.reconcile_uncertain(now);
        self.restore_shared_tickers(false, now);
    }

    /// Publish settled cancels, ask the venue for the next gone order's status and re-arm
    /// the wake-up. Runs with no delivery, command entry or order-read authority.
    #[cfg(feature = "gone-orders")]
    #[inline(never)]
    fn read_gone_orders(&mut self, now: f64) {
        use crate::gone_order::Step;
        let next = loop {
            let mut cx = Cx {
                now,
                store: &mut self.store,
                io: &mut self.io,
            };
            cx.core().settle_gone_orders();
            match cx.gone_orders().step(now) {
                Step::Read(read) => self.venue.read_gone_order(&mut cx, read),
                Step::Wait(at) => break Some(at),
                Step::Idle => break None,
            }
        };
        if self.gone_timer.map(|(_, at)| at) == next {
            return;
        }
        if let Some((timer, _)) = self.gone_timer.take() {
            self.io.core.actions.push(Action::ClearTimer { timer });
        }
        if let Some(at_ms) = next {
            let timer = TimerId(self.io.next());
            self.io.core.actions.push(Action::SetTimer { timer, at_ms });
            self.gone_timer = Some((timer, at_ms));
        }
    }

    /// Ask the venue once for each due uncertain-write reconcile read, then
    /// re-arm one wake-up for deferred ones. A fresh read the venue reports
    /// through `orders_reconciled` clears the order-lock fence as before.
    // Out of line: its callers share one copy (wasm size budget).
    #[cfg(feature = "order-locks")]
    #[inline(never)]
    fn reconcile_uncertain(&mut self, now: f64) {
        // Never inside a command entry; the hook runs with no HTTP delivery
        // or order-read authority of its own.
        if self.io.core.command_entry.is_some() {
            return;
        }
        // Frame-fed census reconciliation belongs to the source's read covers.
        // Owned single-order proofs can lift only their exclusive command fence.
        if self.io.core.frame_fed {
            self.io.core.reconcile_due.clear();
            let token = self.io.core.order_locks.token();
            if self
                .fence_marks
                .last()
                .is_none_or(|(mark, _)| *mark < token)
            {
                self.mark_fence(token, now);
            }
            self.announce_orders_held(now);
            let next = if self.venue.refreshes_orders() {
                let due = self.io.core.cancel_refresh.as_ref().map(|(_, at)| *at);
                if due.is_some_and(|at| at <= now || !now.is_finite()) {
                    let (symbols, _) = self
                        .io
                        .core
                        .cancel_refresh
                        .take()
                        .expect("due cancel refresh");
                    #[cfg(feature = "command-bitget")]
                    {
                        let targets = self.venue.take_source_cancel_checks();
                        let mut cx = Cx {
                            now,
                            store: &mut self.store,
                            io: &mut self.io,
                        };
                        cx.source_cancel_checks(&targets);
                    }
                    self.io.core.ask_source_orders(
                        symbols,
                        "An unknown cancel requests a fresh source orders read",
                    );
                    None
                } else {
                    due
                }
            } else {
                self.io.core.cancel_refresh = None;
                None
            };
            let lists = self.cancel_all_list_deadline(now);
            self.arm_reconcile_timer(next.into_iter().chain(lists).min_by(f64::total_cmp));
            return;
        }
        // A refresh read that never landed frees its slot; its asks retry once.
        // A refused read's follow-up starts once its time comes.
        let refresh = &mut self.io.core.orders_refresh;
        refresh.expire(now, &|symbol| self.store.orders_coverage_revision(symbol));
        if let Some(scope) = refresh.start(now) {
            self.io.queue_reconcile(scope, now);
        }
        let (mut any, mut all, mut symbols) = (false, false, Vec::<String>::new());
        self.io.core.reconcile_due.retain_mut(|(scope, at)| {
            if *at > now && now.is_finite() {
                return true;
            }
            any = true;
            match scope.take() {
                None => all = true,
                Some(scope) => {
                    for symbol in scope {
                        if !symbols.contains(&symbol) {
                            symbols.push(symbol);
                        }
                    }
                }
            }
            false
        });
        if any {
            #[cfg(feature = "http-plans")]
            {
                self.io.core.http_history_failure = None;
            }
            let delivery = self.io.core.http_delivery.take();
            let token = self.io.core.order_response_token.take();
            let mut cx = Cx {
                now,
                store: &mut self.store,
                io: &mut self.io,
            };
            self.venue
                .reconcile_uncertain(&mut cx, (!all).then_some(symbols.as_slice()));
            self.io.core.http_delivery = delivery;
            self.io.core.order_response_token = token;
        }
        // A failed or lost reconcile read must not leave the fence standing: re-ask
        // with bounded backoff (1 s doubling to 30 s) until a fresh read clears it.
        // A new seal restarts the backoff, since its own read has just been asked for.
        match self.io.core.order_locks.fence_reread() {
            None => self.io.core.fence_reread = None,
            Some(scope) => {
                let (at, attempts) = self.io.core.fence_reread.unwrap_or((f64::NEG_INFINITY, 0));
                let attempts = if any { 0 } else { attempts };
                if any || at <= now {
                    if !any {
                        let delivery = self.io.core.http_delivery.take();
                        let token = self.io.core.order_response_token.take();
                        let mut cx = Cx {
                            now,
                            store: &mut self.store,
                            io: &mut self.io,
                        };
                        cx.io.core.reconcile_reask = true;
                        self.venue.reconcile_uncertain(&mut cx, scope.as_deref());
                        self.io.core.reconcile_reask = false;
                        self.io.core.http_delivery = delivery;
                        self.io.core.order_response_token = token;
                    }
                    let delay = (1_000. * f64::from(1u32 << attempts.min(5))).min(30_000.);
                    self.io.core.fence_reread = Some((now + delay, attempts.saturating_add(1)));
                }
            }
        }
        let lists = self.cancel_all_list_deadline(now);
        let next = self
            .io
            .core
            .reconcile_due
            .iter()
            .map(|(_, at)| *at)
            .chain(self.io.core.fence_reread.map(|(at, _)| at))
            .chain(self.io.core.orders_refresh.deadline())
            .chain(lists)
            .min_by(f64::total_cmp);
        self.arm_reconcile_timer(next);
    }

    #[cfg(feature = "order-locks")]
    fn arm_reconcile_timer(&mut self, next: Option<f64>) {
        if self.reconcile_timer.map(|(_, at)| at) == next {
            return;
        }
        if let Some((timer, _)) = self.reconcile_timer.take() {
            self.io.core.actions.push(Action::ClearTimer { timer });
        }
        if let Some(at_ms) = next {
            let timer = TimerId(self.io.next());
            self.io.core.actions.push(Action::SetTimer { timer, at_ms });
            self.reconcile_timer = Some((timer, at_ms));
        }
    }

    fn http_start(&mut self, _now: f64, request: RequestId, status: u16, headers: &str) {
        if !self.io.pending.contains_key(&request) {
            return;
        }
        let stream = self.io.core.streams.remove(&request);
        let splitter = stream
            .filter(|_| (200..300).contains(&status))
            .map(|(at, check)| ArraySplitter::with_item_check(at, check));
        self.io.core.incoming.insert(
            request,
            Incoming {
                status,
                headers: headers.to_owned(),
                splitter,
                body: Vec::new(),
            },
        );
    }

    fn http_chunk(&mut self, now: f64, request: RequestId, data: &[u8]) {
        let managed = self.io.managed_preparation(request);
        let Some(incoming) = self.io.core.incoming.get_mut(&request) else {
            return;
        };
        let Some(splitter) = incoming.splitter.as_mut() else {
            incoming.body.extend_from_slice(data);
            return;
        };
        // The continuation leaves the map while the venue holds it.
        let Some(mut pending) = self.io.pending.remove(&request) else {
            return;
        };
        let mut splitter = std::mem::replace(splitter, ArraySplitter::new(ArrayAt::Root));
        let mut cx = Cx {
            now,
            store: &mut self.store,
            io: &mut self.io,
        };
        let venue = &mut self.venue;
        splitter.feed(data, |item| {
            if managed.is_none_or(|token| cx.io.managed_response_live(request, token, now)) {
                venue.on_item(&mut cx, &mut pending.value, item)
            }
        });
        if managed.is_none_or(|token| self.io.managed_response_live(request, token, now)) {
            self.io.pending.insert(request, pending);
            if let Some(incoming) = self.io.core.incoming.get_mut(&request) {
                incoming.splitter = Some(splitter);
            }
        }
    }

    fn http_end(&mut self, now: f64, request: RequestId) {
        #[cfg(feature = "order-locks")]
        {
            let read = self.io.core.order_read_tokens.remove(&request);
            self.io.core.order_response_token = read.map(|(epoch, _)| epoch);
            self.io.core.order_response_read = read;
            self.store
                .note_read_landing(read.map(|(_, read)| read.sent));
        }
        let (Some(incoming), Some(pending)) = (
            self.io.core.incoming.remove(&request),
            self.io.pending.remove(&request),
        ) else {
            return;
        };
        #[cfg(not(feature = "order-locks"))]
        self.store.note_read_landing(Some(pending.asked));
        self.count_http_status(incoming.status);
        if incoming.status >= 400 {
            let kind = match incoming.status {
                401 => ErrorKind::AuthInvalid,
                403 => ErrorKind::AuthPermission,
                408 | 504 => ErrorKind::Timeout,
                418 | 429 => ErrorKind::RateLimited,
                _ => ErrorKind::VenueUnavailable,
            };
            self.io.core.startup_causes.failed(
                &mut self.io.core.startup_delivery,
                &VenueError::new("").kind(kind),
                false,
            );
        }

        let mut cx = Cx {
            now,
            store: &mut self.store,
            io: &mut self.io,
        };
        // A 2xx without the expected array (an error envelope, a truncated
        // body) must never read as an authoritative empty list.
        if let Some(splitter) = &incoming.splitter {
            let outside = splitter.outside();
            if !splitter.finished() {
                cx.io.core.startup_causes.failed(
                    &mut cx.io.core.startup_delivery,
                    &VenueError::new("").kind(ErrorKind::Internal),
                    false,
                );
                let body = splitter.envelope();
                if serde_json::from_str::<serde::de::IgnoredAny>(body).is_ok() {
                    let response = Response {
                        status: incoming.status,
                        headers: &incoming.headers,
                        body,
                    };
                    cx.io.core.delivered_slot = pending.auth.map(|auth| auth.credential);
                    observe_account_auth(
                        &self.venue,
                        &pending,
                        &response,
                        false,
                        now,
                        cx.store,
                        &mut cx.io.core.actions,
                    );
                    cx.with_owned_read_failure(
                        || {
                            VenueError::new("Response did not contain the expected list")
                                .kind(ErrorKind::Internal)
                        },
                        |cx| self.venue.on_stream_error(cx, pending.value, response),
                    );
                    return;
                }
                let preview = &outside[..outside.len().min(STREAM_PREVIEW_BYTES)];
                let preview = String::from_utf8_lossy(preview);
                let message = format!("response did not contain the expected list: {preview}");
                cx.with_owned_read_failure(
                    || VenueError::new(&message).kind(ErrorKind::Internal),
                    |cx| {
                        self.venue.on_stream_malformed(
                            cx,
                            pending.value,
                            incoming.status,
                            &incoming.headers,
                            &message,
                        )
                    },
                );
                return;
            }
            // Every selector retains the fully validated envelope, with its array emptied.
            let body = match std::str::from_utf8(outside) {
                Ok(body) => body,
                Err(_) => {
                    let make_failure = || malformed_body("stream envelope is not UTF-8");
                    cx.io.core.startup_causes.failed(
                        &mut cx.io.core.startup_delivery,
                        &make_failure(),
                        false,
                    );
                    cx.with_owned_read_failure(make_failure, |cx| {
                        self.venue.on_http_failed(cx, pending.value, make_failure());
                    });
                    return;
                }
            };
            let response = Response {
                status: incoming.status,
                headers: &incoming.headers,
                body,
            };
            cx.io.core.delivered_slot = pending.auth.map(|auth| auth.credential);
            observe_account_auth(
                &self.venue,
                &pending,
                &response,
                true,
                now,
                cx.store,
                &mut cx.io.core.actions,
            );
            self.venue.on_response(&mut cx, pending.value, response);
            return;
        }
        match std::str::from_utf8(&incoming.body) {
            Ok(body) => {
                let response = Response {
                    status: incoming.status,
                    headers: &incoming.headers,
                    body,
                };
                cx.io.core.delivered_slot = pending.auth.map(|auth| auth.credential);
                observe_account_auth(
                    &self.venue,
                    &pending,
                    &response,
                    true,
                    now,
                    cx.store,
                    &mut cx.io.core.actions,
                );
                // Session writes skip the journaled collector, so expose the
                // reply metadata the write classifier reads during this callback.
                let session_write = cx.io.core.http_delivery.as_ref().is_some_and(|delivery| {
                    delivery.context.operation() == crate::request_context::Operation::Mutation
                        && matches!(
                            delivery.context.owner(),
                            crate::request_context::Owner::Session { .. }
                        )
                });
                if session_write {
                    cx.io.core.http_write_reply =
                        Some((response.status, response.headers.to_owned()));
                }
                self.venue.on_response(&mut cx, pending.value, response);
                if session_write {
                    cx.io.core.http_write_reply = None;
                }
            }
            Err(_) => {
                let make_failure = || malformed_body("response body is not UTF-8");
                cx.with_owned_read_failure(make_failure, |cx| {
                    self.venue.on_http_failed(cx, pending.value, make_failure());
                });
            }
        }
    }

    /// The local signer's missing key on primary material latches signing
    /// (`SigningLatch`). An asynchronous result fails only its own request:
    /// no host reports `MissingKey`, and none may stop the account if one did.
    fn provider_refused(
        &mut self,
        work: &crate::signing::SignRequest,
        result: &Result<crate::signing::SignResult, crate::signing::SignError>,
    ) {
        if let Err(crate::signing::SignError::MissingKey) = result {
            let startup = self.startup_watch_at.is_some();
            let io = &mut self.io;
            let primary = io.core.identities.primary_owns(work);
            SigningLatch::missing_key(
                &mut io.core.signing,
                primary,
                startup,
                &mut io.core.actions,
                &mut io.core.health,
                io.core.min_level,
            );
        }
    }

    fn sign_failed(&mut self, now: f64, outbound: Action, error: crate::signing::SignError) {
        let mut cx = Cx {
            now,
            store: &mut self.store,
            io: &mut self.io,
        };
        match outbound {
            Action::Http(http) => {
                #[cfg(feature = "order-locks")]
                cx.io.core.order_read_tokens.remove(&http.id);
                cx.io.core.streams.remove(&http.id);
                if let Some(pending) = cx.io.pending.remove(&http.id) {
                    cx.with_startup_delivery(pending.startup, |cx| {
                        let error = error.venue_error();
                        cx.io.core.startup_causes.failed(
                            &mut cx.io.core.startup_delivery,
                            &error,
                            true,
                        );
                        self.venue.on_sign_error(cx, pending.value, error);
                    });
                }
            }
            Action::WsSend { socket, .. } | Action::WsConnect { socket, .. } => {
                let io = &mut *cx.io;
                // Records the role; managed feeds also stop on it.
                #[cfg_attr(not(feature = "managed-sockets"), allow(unused_variables))]
                let refused =
                    io.core
                        .signing_latch
                        .socket_failed(&io.core.signing, &io.core.sockets, socket);
                #[cfg(feature = "managed-sockets")]
                if refused
                    && V::managed_sockets()
                    && cx.io.managed_socket_active()
                    && let Some(epoch) = cx.io.core.socket_driver.state.socket_epoch(socket)
                {
                    cx.stop_socket_feed(epoch.feed());
                    self.flush_http_owner_retirements();
                    return;
                }
                if V::managed_sockets() && cx.io.managed_socket_active() {
                    cx.close(socket);
                } else {
                    cx.close(socket);
                    self.venue.on_close(&mut cx, socket, 1006);
                }
            }
            _ => {}
        }
        self.flush_http_owner_retirements();
    }

    fn sign_completed(
        &mut self,
        now: f64,
        attempt: RequestId,
        result: Result<crate::signing::SignResult, crate::signing::SignError>,
    ) {
        use crate::signing_dispatch::Completion;
        #[cfg(feature = "managed-sockets")]
        if let Some((socket, connect)) = self.io.core.signing.outbound_socket(attempt)
            && !self.socket_gate(now, socket, connect)
        {
            return;
        }
        if let Some(completion) = self.io.core.finish_signing(now, attempt, result) {
            match completion {
                Completion::Failed(pending, error) if !pending.managed => {
                    self.sign_failed(now, pending.outbound, error);
                }
                completion => self.managed_sign_completed(now, completion),
            }
        }
    }

    /// Hosts call this with their canonical engine clock immediately before a
    /// delayed drain. Normal event-driven drains use the current event time.
    /// Provider work may have been drained before its owner was retired.
    /// Hosts check this before starting any delayed primitive operation.
    /// A fatal allocator failure permanently retires this engine.
    pub fn failed(&self) -> bool {
        self.io.core.http_owner_poison
            || self.plan_callback_failed()
            || self.io.core.command_entry.is_some()
            || self.io.core.next_id.failed()
            || self.io.core.signing.failed()
    }

    fn plan_callback_failed(&self) -> bool {
        #[cfg(feature = "http-plans")]
        {
            self.io.core.http_plan_poison
        }
        #[cfg(not(feature = "http-plans"))]
        {
            false
        }
    }

    /// Outer paths without `finish_event_scope` (start, delivery exit,
    /// `drain_actions`) still deliver a retire's Bearer fences.
    #[cfg(not(feature = "http-plans"))]
    fn flush_http_plans(&mut self, now: f64) {
        self.flush_bearer_fences(now);
    }

    #[cfg(not(feature = "http-plans"))]
    fn expire_plan_timer(&mut self, _now: f64, _event: &Event<'_>) -> bool {
        false
    }

    #[cfg(not(feature = "http-plans"))]
    fn flush_http_owner_retirements(&mut self) {
        self.assert_live();
    }

    fn assert_retirement_safe(&self) {
        assert!(
            !self.io.core.http_owner_poison && !self.plan_callback_failed(),
            "engine HTTP owner callback or cleanup failed"
        );
    }

    fn assert_command_entry_safe(&self) {
        assert!(
            self.io.core.command_entry.is_none(),
            "engine command callback did not return"
        );
    }

    fn assert_live(&self) {
        self.assert_retirement_safe();
        self.assert_command_entry_safe();
        assert!(!self.failed(), "engine resource identities exhausted");
    }

    /// Test-only counter of Plan scheduling cells visited by this engine.
    #[cfg(all(feature = "test-support", feature = "http-plans"))]
    #[doc(hidden)]
    pub fn plan_scan_visits(&self) -> usize {
        self.io.core.request_contexts.plan_scan_visits()
    }

    /// A Plan-ready callback, the Plan timer, delivery exit and
    /// `drain_actions` run no `finish_event_scope`: a retire there is fenced
    /// at this tail, not left queued for a later event.
    #[cfg(feature = "http-plans")]
    fn flush_http_plans(&mut self, now: f64) {
        // A venue without Preflights has no Plan state: the plan-less tail.
        if !V::http_plans() {
            self.flush_bearer_fences(now);
            return;
        }
        #[cfg(all(feature = "serial-plans", feature = "session-bearer"))]
        self.flush_keyless_session_roots(now);
        if self.io.core.request_contexts.has_plans() {
            self.flush_live_http_plans(now);
        }
        // Bearer fences first, then parked Slots (which drain fences per pass).
        self.flush_bearer_fences(now);
        #[cfg(all(feature = "serial-plans", feature = "session-bearer"))]
        self.flush_keyless_session_roots(now);
        // Last, at every outer Plan flush, including after the final Plan
        // sealed: parked Slots whose Session ended or whose Plan sealed.
        self.flush_plan_session_waits(now);
        // A no-delivery resume's custody ends with its event; every outer
        // path ends here, after any callback in this flush could resume.
        self.io.core.session_resumed.clear();
    }

    #[inline(never)]
    #[cfg(feature = "http-plans")]
    fn flush_live_http_plans(&mut self, now: f64) {
        self.io.core.request_contexts.end_plan_admission();
        if !now.is_finite()
            || self.io.core.http_delivery.is_some()
            || self.io.core.http_plan_ready.is_some()
            || self.io.core.http_plan_expiring.is_some()
            || self.io.core.http_preflight_ready.is_some()
            || !self.io.core.request_contexts.plan_scope_clear()
        {
            return;
        }
        let mut advanced = false;
        while let Some(plan) = self.io.core.request_contexts.next_plan_ready(now) {
            advanced = true;
            if now >= plan.deadline() {
                self.expire_plan_calls(now, &plan);
                Cx {
                    now,
                    store: &mut self.store,
                    io: &mut self.io,
                }
                .fail_plan_owned(
                    &plan,
                    VenueError::new("HTTP plan timed out").kind(ErrorKind::Timeout),
                )
                .expect("current expired plan");
            } else {
                self.io.core.http_plan_ready = Some(plan.clone());
                self.io.core.http_plan_poison = true;
                #[cfg(feature = "order-locks")]
                let order_response = self.io.core.order_response_token.take();
                self.io.core.http_history_failure = None;
                self.venue.on_http_plan_ready(
                    &mut Cx {
                        now,
                        store: &mut self.store,
                        io: &mut self.io,
                    },
                    &plan,
                );
                #[cfg(feature = "order-locks")]
                {
                    self.io.core.order_response_token = order_response;
                }
                self.io.core.http_plan_ready = None;
                self.io.core.http_plan_poison = false;
                self.assert_live();
                request_context_registry::ContextRegistry::rearm_live_plan(&mut self.io, &plan);
            }
            self.flush_http_owner_retirements();
        }
        // A root timeout or a readiness queue refusal can release placement
        // locks. Wake their deferred commands after all readiness callbacks
        // return, without recursively invoking finish_event_scope here.
        if advanced {
            self.finish_deferred_commands(now);
        }
    }

    #[cfg(feature = "http-plans")]
    fn expire_plan_timer(&mut self, now: f64, event: &Event<'_>) -> bool {
        if !V::http_plans() {
            return false;
        }
        let Event::TimerFired { timer } = event else {
            return false;
        };
        let Some(plan) = self.io.core.request_contexts.plan_for_timer(*timer) else {
            #[cfg(feature = "condition-waits")]
            return self.expire_preflight_condition(now, *timer);
            #[cfg(not(feature = "condition-waits"))]
            return false;
        };
        #[cfg(feature = "condition-waits")]
        self.expire_plan_condition(now, &plan);
        self.flush_http_plans(now);
        request_context_registry::ContextRegistry::rearm_live_plan(&mut self.io, &plan);
        true
    }

    #[cfg(feature = "http-plans")]
    fn flush_http_owner_retirements(&mut self) {
        if !V::http_plans() {
            self.assert_live();
            return;
        }
        self.io.core.request_contexts.end_plan_admission();
        self.assert_live();
        if self.io.core.request_contexts.has_retirements() {
            self.flush_pending_http_owner_retirements();
        }
    }

    #[inline(never)]
    #[cfg(feature = "http-plans")]
    fn flush_pending_http_owner_retirements(&mut self) {
        while let Some(token) = self.io.core.request_contexts.next_retirement() {
            self.assert_live();
            if !self.io.core.request_contexts.retirement_current(&token) {
                self.io.core.http_owner_poison = true;
                panic!("invalid HTTP owner retirement token");
            }
            // A caught hook panic permanently fences the engine. No unwind
            // reset guard or fabricated allocator failure is used.
            self.io.core.http_owner_poison = true;
            let wake = self.venue.on_http_owner_retired_preflight(&token);
            assert!(
                self.io.core.request_contexts.complete_retirement(&token),
                "HTTP owner retirement changed during cleanup"
            );
            if let Some(wake) = wake {
                let _ = self.io.core.request_contexts.queue_preflight_ready(&wake);
            }
            self.io.core.http_owner_poison = false;
            self.assert_live();
        }
    }

    pub fn signing_pending(&self, attempt: RequestId) -> bool {
        !self.failed()
            && (self.io.core.signing.signature_pending(attempt) || {
                #[cfg(feature = "address-nonce")]
                {
                    self.io.core.address_setup.current_meta(attempt).is_some()
                }
                #[cfg(not(feature = "address-nonce"))]
                {
                    false
                }
            })
    }

    /// The latest event time, for fixtures that prepare after `handle`.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn dispatch_now(&self) -> f64 {
        self.io.core.dispatch_now
    }

    /// Whether a cancel-all looks beyond our own list, as it always does outside tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn look_beyond_own_orders(&mut self, looks: bool) {
        self.io.core.cancel_all_stays_home = !looks;
    }

    /// As if the venue had accepted order `id` on `symbol` and no row shows it yet.
    #[cfg(all(feature = "cancel-split", any(test, feature = "test-support")))]
    pub(crate) fn accept_unlisted(&mut self, symbol: &str, id: &str) {
        let core = &mut self.io.core;
        (core.cancel_splits).accept_unlisted(symbol, id, &core.order_locks);
    }

    /// Whether a cancel-all under way has asked for the exchange's order list.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn cancel_all_looked(&self) -> bool {
        #[cfg(feature = "cancel-split")]
        return self.io.core.cancel_splits.looked();
        #[cfg(not(feature = "cancel-split"))]
        false
    }

    /// Whether placements wait inside the venue's `order_limit`; an immediate fixture cannot.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn space_orders(&mut self, spaced: bool) {
        self.io.core.order_pace.limit =
            (self.venue.order_limit()).filter(|limit| spaced || !limit.spaces());
    }

    pub fn prepare_dispatch(&mut self, now: f64) {
        self.assert_live();
        self.expire_independent_writes(now);
        #[cfg(feature = "address-nonce")]
        self.poll_address_setup(
            now,
            &mut std::task::Context::from_waker(std::task::Waker::noop()),
        );
        self.expire_read_roots(now);
        self.flush_http_owner_retirements();
        self.io.core.dispatch_now = now;
        self.flush_http_plans(now);
        self.flush_preflight_readiness(now);
    }

    /// Callback actions must traverse the same queue as the original event.
    /// In particular, an empty signing marker is internal preparation work.
    fn queue_dispatch_callback_actions(
        &mut self,
        queued: &mut std::collections::VecDeque<Action>,
        emitted: usize,
    ) {
        self.assert_live();
        self.flush_http_owner_retirements();
        self.apply_account_read_budgets(self.io.core.dispatch_now, emitted);
        for action in self.io.core.actions.split_off(emitted).into_iter().rev() {
            queued.push_front(action);
        }
    }

    #[inline(always)]
    fn dispatch_actions(&mut self, now: f64) {
        self.assert_live();
        self.apply_account_read_budgets(now, 0);
        if self.io.core.actions.is_empty()
            && self.io.core.signing_admission.is_empty()
            && self.io.core.signing.is_empty()
        {
            return;
        }
        self.dispatch_queued_actions(now);
    }

    #[inline(never)]
    fn dispatch_queued_actions(&mut self, now: f64) {
        use crate::signing_dispatch::Completion;
        let revoked = self.io.core.signing.take_revoked();
        if !revoked.is_empty() {
            self.io.core.actions.retain(|action| !matches!(action,
                Action::Sign { attempt, .. } if revoked.binary_search_by_key(&attempt.0, |id| id.0).is_ok()));
        }
        for attempt in revoked {
            self.sign_completed(now, attempt, Err(crate::signing::SignError::Refused));
            self.assert_live();
        }
        for (outbound, error) in std::mem::take(&mut self.io.core.signing_admission) {
            self.sign_failed(now, outbound, error);
            self.assert_live();
        }
        #[cfg(feature = "session-bearer")]
        let mut queued = Wiping(std::collections::VecDeque::from(std::mem::take(
            &mut *self.io.core.actions,
        )));
        #[cfg(not(feature = "session-bearer"))]
        let mut queued =
            std::collections::VecDeque::from(std::mem::take(&mut self.io.core.actions));
        loop {
            self.assert_live();
            while let Some(action) = queued.pop_front() {
                self.io.assert_action_safe(&action);
                let emitted = self.io.core.actions.len();
                #[cfg(not(feature = "managed-sockets"))]
                let live = true;
                #[cfg(feature = "managed-sockets")]
                let live = if !(V::managed_sockets() && self.io.managed_socket_active()) {
                    true
                } else {
                    match &action {
                        Action::Sign { attempt, .. } => {
                            self.io.core.signing.outbound_socket(*attempt).is_none_or(
                                |(socket, connect)| self.socket_gate(now, socket, connect),
                            )
                        }
                        Action::SignedOutbound { outbound, .. } => {
                            self.gate_socket_action(now, outbound)
                        }
                        _ => self.gate_socket_action(now, &action),
                    }
                };
                self.queue_dispatch_callback_actions(&mut queued, emitted);
                if !live {
                    continue;
                }
                let Some(action) = self.dispatch_websocket_write_action(now, action) else {
                    self.queue_dispatch_callback_actions(&mut queued, emitted);
                    continue;
                };
                self.queue_dispatch_callback_actions(&mut queued, emitted);
                match action {
                    action @ Action::SignedOutbound {
                        attempt: RequestId(0),
                        ..
                    } => {
                        // Reserved mutation marker: the host still owes its
                        // synchronous write claim immediately before sending.
                        self.io.core.actions.push(action);
                    }
                    Action::SignedOutbound { attempt, outbound } => {
                        match self.io.core.signing.release(
                            attempt,
                            *outbound,
                            now,
                            self.io.core.protocol_clock.revision(),
                        ) {
                            Some(Completion::Ready(mut pending, mut outbound)) => {
                                let time = crate::request_context::ReleaseTime {
                                    raw_ms: now,
                                    protocol_ms: self.io.core.protocol_clock.at(now),
                                    revision: self.io.core.protocol_clock.revision(),
                                };
                                let release =
                                    match crate::SigningRelease::new(pending.receipt, time) {
                                        Ok(release) => release,
                                        Err(crate::request_context::Error::Stale) => {
                                            crate::signing_dispatch::wipe(&mut outbound);
                                            pending.timer = TimerId(0);
                                            let next = self.io.core.signing.next_id();
                                            self.io.core.signing.retry(next, pending);
                                            continue;
                                        }
                                        Err(_) => {
                                            crate::signing_dispatch::wipe(&mut outbound);
                                            let emitted = self.io.core.actions.len();
                                            self.sign_failed(
                                                now,
                                                pending.outbound,
                                                crate::signing::SignError::InvalidRequest,
                                            );
                                            self.queue_dispatch_callback_actions(
                                                &mut queued,
                                                emitted,
                                            );
                                            continue;
                                        }
                                    };
                                match &outbound {
                                    Action::Http(http) => {
                                        if let Some(value) = self.io.pending.get_mut(&http.id) {
                                            self.venue.on_signing_release(
                                                SigningTarget::Http {
                                                    request: http.id,
                                                    pending: &mut value.value,
                                                },
                                                release,
                                            );
                                        }
                                    }
                                    Action::WsConnect { socket, .. }
                                    | Action::WsSend { socket, .. } => {
                                        self.venue.on_signing_release(
                                            SigningTarget::Socket { socket: *socket },
                                            release,
                                        );
                                    }
                                    _ => {}
                                }
                                self.io.core.actions.push(outbound);
                            }
                            Some(
                                Completion::Stale(mut pending)
                                | Completion::NonceStale(mut pending),
                            ) => {
                                pending.timer = TimerId(0);
                                let next = self.io.core.signing.next_id();
                                self.io.core.signing.retry(next, pending);
                            }
                            Some(Completion::Failed(pending, error)) => {
                                let emitted = self.io.core.actions.len();
                                self.sign_failed(now, pending.outbound, error);
                                self.queue_dispatch_callback_actions(&mut queued, emitted);
                            }
                            None => {}
                        }
                    }
                    Action::Sign {
                        attempt,
                        work,
                        timeout_ms,
                    } => {
                        if !work.operations.is_empty() {
                            self.io.core.actions.push(Action::Sign {
                                attempt,
                                work,
                                timeout_ms,
                            });
                            continue;
                        }
                        if !self.io.core.signing.can_prepare(attempt) {
                            continue;
                        }
                        let work = match self.io.core.signing.prepare(
                            attempt,
                            now,
                            &crate::DispatchContext::new(
                                self.io.core.protocol_clock.at(now),
                                self.io.core.entropy.as_ref(),
                            ),
                            self.io.core.protocol_clock.revision(),
                            &self.io.core.identities,
                        ) {
                            Ok(work) => work,
                            Err(error) => {
                                let emitted = self.io.core.actions.len();
                                if let Some(primary) =
                                    self.io.core.signing.take_credential_refusal()
                                {
                                    let startup = self.startup_watch_at.is_some();
                                    let io = &mut self.io;
                                    SigningLatch::missing_key(
                                        &mut io.core.signing,
                                        primary,
                                        startup,
                                        &mut io.core.actions,
                                        &mut io.core.health,
                                        io.core.min_level,
                                    );
                                }
                                self.sign_completed(now, attempt, Err(error));
                                self.queue_dispatch_callback_actions(&mut queued, emitted);
                                continue;
                            }
                        };
                        if let Some(result) = self
                            .io
                            .core
                            .signer
                            .as_ref()
                            .and_then(|s| s.sign_ready(&work))
                        {
                            let emitted = self.io.core.actions.len();
                            self.provider_refused(&work, &result);
                            self.sign_completed(now, attempt, result);
                            // Inline local completion retains original mixed action order.
                            self.queue_dispatch_callback_actions(&mut queued, emitted);
                        } else {
                            if self.io.core.signer.as_ref().is_some_and(|s| s.immediate()) {
                                let emitted = self.io.core.actions.len();
                                self.sign_completed(
                                    now,
                                    attempt,
                                    Err(crate::signing::SignError::Unavailable),
                                );
                                self.queue_dispatch_callback_actions(&mut queued, emitted);
                                continue;
                            }
                            if !self.io.core.signing.is_managed(attempt)
                                && self
                                    .io
                                    .core
                                    .signing
                                    .timer(attempt)
                                    .is_some_and(|t| t.0 == 0)
                            {
                                let timer = TimerId(self.io.next());
                                if let Some(at_ms) = self.io.core.signing.arm(attempt, timer) {
                                    self.io.core.actions.push(Action::SetTimer { timer, at_ms });
                                }
                            }
                            let timeout_ms = self.io.core.signing.timeout_ms(attempt, now);
                            self.io.core.actions.push(Action::Sign {
                                attempt,
                                work,
                                timeout_ms,
                            });
                        }
                    }
                    action => self.io.core.actions.push(action),
                }
            }
            self.assert_live();
            if let Some(action) = self.io.core.signing.take_plain() {
                queued.push_back(action);
                continue;
            }
            if let Some(attempt) = self.io.core.signing.next_work() {
                queued.push_back(Action::Sign {
                    attempt,
                    work: crate::signing::SignRequest {
                        receipt: Default::default(),
                        operations: vec![],
                        context: Default::default(),
                    },
                    timeout_ms: 0,
                });
                continue;
            }
            break;
        }
    }

    #[cfg(not(feature = "managed-sockets"))]
    fn process_socket_work(&mut self, _now: f64) {}
    #[cfg(not(feature = "managed-sockets"))]
    fn has_socket_work(&self) -> bool {
        false
    }

    /// Gives `command` a send authority before it is handled (TEAL-872). It binds to the command
    /// entry the command's handling creates, and every managed request that entry owns, or every
    /// physical execution the command joins, sends only under one of its guards. False when
    /// `command` already has an authority or is still live at `now`: a duplicate never replaces
    /// another's, and the engine refuses that command as a duplicate too.
    /// Legacy unmanaged requests carry no owner, so it cannot reach them: false on a venue that
    /// does not declare `Venue::fences_command_writes`, and the host refuses that command.
    /// `now` is the time the command will be handled at.
    ///
    /// The contract a revocation gets: once it returns, nothing of the command is claimed and no
    /// signing of it starts. Signing already running ends first only while its guards are held:
    /// a host signing apart from the engine keeps each attempt's `SigningLease`
    /// (`take_signing_authority`) with that work until it completes or is dropped; guards left
    /// here go when the engine discards the attempt (its deadline, a group sibling's failure).
    /// The claim is the commitment: a request claimed before it may still reach the wire, since
    /// its transport runs after the claim and holds no guard. A held guard makes the revocation
    /// refuse (`Busy`), never wait.
    ///
    /// A pruned entry's command keeps its authority for its own later contexts. A fresh command
    /// with that id is refused at receipt as a duplicate, before the venue sees it, until the
    /// binding is cleared: a direct engine consumer clears (`clear_command_authority`) a
    /// command's binding itself once that command is over, or its id stays refused. Nor may it
    /// reuse an id before that command's `CommandDone`/`CommandFailed`: a command the engine
    /// still holds unbound (a cancel held for a placement's acknowledgement) would take the
    /// authority set for the reuse.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn set_command_authority(
        &mut self,
        now: f64,
        command: CommandId,
        authority: CommandAuthority,
    ) -> bool {
        V::fences_command_writes()
            && self
                .io
                .core
                .request_contexts
                .set_authority(command, authority, now)
    }

    /// Drops `command`'s authority. Its entry's retirement drops it too, but a pruned entry
    /// keeps it: the host clears that once its command is over.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn clear_command_authority(&mut self, command: CommandId) {
        self.io.core.request_contexts.clear_authority(command);
    }

    /// Drops every command's authority, for a host draining all its commands.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn clear_command_authorities(&mut self) {
        self.io.core.request_contexts.clear_authorities();
    }

    #[cfg(all(not(target_arch = "wasm32"), any(test, feature = "test-support")))]
    pub fn has_command_authority(&self, command: CommandId) -> bool {
        self.io.core.request_contexts.has_authority(command)
    }

    /// Actions produced since the previous drain, in order.
    pub fn drain_actions(&mut self) -> std::vec::Drain<'_, Action> {
        self.settle_actions();
        #[cfg(feature = "cancel-split")]
        while self.send_next_cancel_part() {
            self.settle_actions();
        }
        self.io.core.actions.drain(..)
    }

    fn settle_actions(&mut self) {
        self.assert_live();
        // No clock here: the last observed engine time, never a wall clock.
        self.expire_read_roots(self.io.core.dispatch_now);
        self.flush_http_plans(self.io.core.dispatch_now);
        self.flush_http_owner_retirements();
        self.io.assert_actions_safe();
        self.process_socket_work(self.io.core.dispatch_now);
        self.io.assert_actions_safe();
        self.dispatch_actions(self.io.core.dispatch_now);
        self.process_socket_work(self.io.core.dispatch_now);
        #[cfg(feature = "managed-sockets")]
        if V::managed_sockets() && self.io.managed_socket_active() {
            self.fence_socket_actions(self.io.core.dispatch_now);
            self.dispatch_actions(self.io.core.dispatch_now);
            self.drain_socket_frames(self.io.core.dispatch_now);
            self.process_socket_work(self.io.core.dispatch_now);
            self.dispatch_actions(self.io.core.dispatch_now);
            self.fence_socket_actions(self.io.core.dispatch_now);
        }
        self.flush_preflight_readiness(self.io.core.dispatch_now);
        // Draining can itself retire a socket.
        self.settle_stream_gap();
        if self.store.take_rejected_empty_catalogue() {
            push_event(
                &mut self.io.core.actions,
                &mut self.io.core.health,
                self.io.core.min_level,
                LogEvent {
                    level: Level::Warn,
                    code: log_code::SNAPSHOT_DISCARDED,
                    message: EMPTY_CATALOGUE_WARNING.to_owned(),
                    fields: Vec::new(),
                },
            );
        }
        self.flush_http_owner_retirements();
        self.assert_live();
        self.io.assert_actions_safe();
        #[cfg(feature = "managed-sockets")]
        if V::socket_capabilities().handoff && !self.io.socket_continuations.is_empty() {
            self.arm_socket_continuations(self.io.core.dispatch_now);
            self.io.assert_actions_safe();
        }
        self.flush_journal_unknowns();
        if V::native_independent_write_plans() {
            // Retirement callbacks can leave packets in dispatch's local queue.
            let pending = &self.io.pending;
            self.io.core.actions.retain_mut(|action| {
                if matches!(action, Action::Http(request) if !pending.contains_key(&request.id)) {
                    crate::signing_dispatch::wipe(action);
                    return false;
                }
                true
            });
            for action in self.io.core.actions.iter_mut() {
                if let Action::Http(request) = action
                    && let Some(deadline_ms) = self
                        .io
                        .core
                        .request_contexts
                        .native_request_deadline(request.id)
                {
                    let Action::Http(request) =
                        std::mem::replace(action, Action::ClearTimer { timer: TimerId(0) })
                    else {
                        unreachable!()
                    };
                    *action = Action::BoundedHttp {
                        request,
                        deadline_ms,
                    };
                }
            }
        }
    }

    /// Publish each journal-only Unknown its venue did not report, exactly once.
    fn flush_journal_unknowns(&mut self) {
        let core = &mut self.io.core;
        for (command, event) in std::mem::take(&mut core.journal_unknowns) {
            if !core.venue_unknown_reports.contains(&command) {
                push_event(&mut core.actions, &mut core.health, core.min_level, event);
            }
        }
        let contexts = &core.request_contexts;
        core.venue_unknown_reports
            .retain(|command| contexts.owns_command(*command));
    }

    pub fn has_actions(&self) -> bool {
        #[cfg(feature = "cancel-split")]
        if (self.io.core.cancel_splits).ready(&self.io.core.order_locks) {
            return true;
        }
        !self.io.core.actions.is_empty()
            || !self.io.core.signing_admission.is_empty()
            || self.has_socket_work()
            || self.io.core.signing.next_work().is_some()
            || self.store.rejected_empty_catalogue()
    }

    /// The venue's synchronized book for `symbol`, if any.
    pub fn book(&self, symbol: &str) -> Option<&Book> {
        self.assert_retirement_safe();
        self.assert_command_entry_safe();
        if self.public_feed_policy() == PublicFeedPolicy::Shared {
            self.shared_books.get(symbol)
        } else {
            self.venue.book(symbol)
        }
    }

    /// The whole current state as one frame, for a consumer that starts late
    /// or skipped frames (a new tab, a throttled hidden tab). Frames taken
    /// afterwards still apply on top: every value in them is absolute. Delta
    /// hosts must flush their existing stream before snapshotting a new client;
    /// this method deliberately leaves the stream's baseline untouched.
    pub fn snapshot_frame(&mut self, now: f64) -> &[u8] {
        self.assert_live();
        self.store.set_clock(now);
        self.expire_read_roots(now);
        #[cfg(feature = "managed-sockets")]
        self.io.core.socket_driver.state.prepare_stats();
        let buffer = std::mem::take(&mut self.io.core.snapshot);
        let mut w = FrameWriter::new(buffer, now);
        #[cfg(feature = "managed-sockets")]
        self.io
            .core
            .socket_driver
            .state
            .write_stats(&mut w, now, true);
        let everything = self.store.everything();
        self.store.write(&everything, &mut w);
        if let Some(state) = self.venue.export_venue_state_for(&self.store) {
            w.venue_state(&state);
        }
        self.venue.capabilities().write(&mut w);
        for (symbol, book) in self.books() {
            if let Some(market) = self.store.market_index(symbol) {
                // Recovering consumers may have missed the original invalidation frame.
                if self.book(symbol).is_some() {
                    crate::book_output::write(book, market, &mut w);
                } else {
                    crate::book_output::write(&Book::default(), market, &mut w);
                }
            }
        }
        self.io.core.snapshot = w.finish();
        &self.io.core.snapshot
    }

    /// Full private sections and any unflushed market catalog, without consuming
    /// changes, queued events or public stream baselines.
    pub fn account_snapshot_frame(&mut self, now: f64) -> &[u8] {
        self.assert_live();
        self.expire_read_roots(now);
        let buffer = std::mem::take(&mut self.io.core.snapshot);
        let mut writer = FrameWriter::new(buffer, now);
        self.store
            .write(&self.store.account_snapshot(), &mut writer);
        writer.begin(section::ACCOUNT_READ);
        writer.end();
        self.io.core.snapshot = writer.finish();
        &self.io.core.snapshot
    }

    /// Transfer a late-subscriber frame to a host that appends native sections.
    /// This leaves the stream baseline untouched, like `snapshot_frame`.
    pub fn snapshot_frame_owned(&mut self, now: f64) -> Vec<u8> {
        self.snapshot_frame(now);
        std::mem::take(&mut self.io.core.snapshot)
    }

    /// Transfer a private read frame without consuming stream changes or events.
    pub fn account_snapshot_frame_owned(&mut self, now: f64) -> Vec<u8> {
        self.account_snapshot_frame(now);
        std::mem::take(&mut self.io.core.snapshot)
    }

    /// Transfer a flush frame instead of retaining a second host-side copy.
    pub fn take_frame_owned(&mut self, now: f64, market_only: bool) -> Option<Vec<u8>> {
        if market_only {
            self.take_market_frame(now)
        } else {
            self.take_frame(now)
        }?;
        Some(std::mem::take(&mut self.io.core.frame))
    }

    /// Write everything that changed since the previous call as one flush
    /// frame. Returns `None` when nothing changed.
    pub fn take_frame(&mut self, now: f64) -> Option<&[u8]> {
        self.assert_live();
        self.expire_read_roots(now);
        self.write_frame(now, true)
    }

    /// Like [`take_frame`](Self::take_frame) but only books, candles and
    /// fills, which consumers want at the venue's book cadence; store
    /// sections wait for the next full frame unless fills are pending, which
    /// travel with the orders they belong to.
    pub fn take_market_frame(&mut self, now: f64) -> Option<&[u8]> {
        self.assert_live();
        self.expire_read_roots(now);
        self.write_frame(now, false)
    }

    fn write_frame(&mut self, now: f64, store: bool) -> Option<&[u8]> {
        self.store.set_clock(now);
        // A fill must not reach a consumer before its order: a book-cadence
        // flush carrying fills writes the store sections with them.
        let store = store || !self.io.core.fills.is_empty();
        if !store && self.store.markets_pending() {
            return None;
        }
        #[cfg(feature = "book-deltas")]
        let write_books = {
            let markets_match = !self.book_deltas
                || (self.book_market_rows.len() == self.store.markets().len()
                    && self.book_market_rows.iter().zip(self.store.markets()).all(
                        |((symbol, id), market)| symbol == &market.symbol && id == &market.id,
                    ));
            if self.book_deltas {
                self.book_baselines.retain(|symbol, _| {
                    (if self.io.core.public_feed_policy == PublicFeedPolicy::Shared {
                        self.shared_books.contains_key(symbol)
                    } else {
                        self.venue.book(symbol).is_some()
                    }) && self.store.market_index(symbol).is_some()
                });
                if store && !markets_match {
                    self.book_market_rows = self
                        .store
                        .markets()
                        .iter()
                        .map(|market| (market.symbol.clone(), market.id.clone()))
                        .collect();
                    let symbols: Vec<_> = self
                        .books()
                        .filter_map(|(symbol, _)| {
                            let market = self.store.market_index(symbol)?;
                            let id = &self.store.markets()[market as usize].id;
                            self.book_baselines
                                .get(symbol)
                                .is_none_or(|baseline| {
                                    baseline.market != market || &baseline.id != id
                                })
                                .then(|| symbol.to_owned())
                        })
                        .collect();
                    for symbol in symbols {
                        self.request_book_resync(&symbol);
                    }
                }
            }
            // A market-only flush must not publish row indexes ahead of MARKETS.
            !self.book_deltas || store || markets_match
        };
        let pending = store.then(|| self.store.take_pending());
        let (bytes, strings) = pending.as_ref().map_or((0, 0), |pending| {
            self.store.frame_table_reservation(pending)
        });
        #[cfg(feature = "managed-sockets")]
        let publish_stats = store && self.io.core.socket_driver.state.stats_due(now);
        #[cfg(feature = "managed-sockets")]
        if publish_stats {
            self.io.core.socket_driver.state.prepare_stats();
        }
        #[cfg(feature = "managed-sockets")]
        let (bytes, strings) = if publish_stats {
            let (stats_bytes, stats_strings) = self
                .io
                .core
                .socket_driver
                .state
                .stats_frame_reservation(false);
            (bytes + stats_bytes, strings + stats_strings)
        } else {
            (bytes, strings)
        };
        // Allocate the startup output before its temporary interning tables.
        // Growing it around those tables leaves holes in WASM's linear heap.
        let buffer = std::mem::take(&mut self.io.core.frame);
        let mut w = FrameWriter::new(buffer, now);
        w.reserve_tables(bytes, strings);
        #[cfg(feature = "managed-sockets")]
        if publish_stats {
            self.io
                .core
                .socket_driver
                .state
                .write_stats(&mut w, now, false);
        }
        if let Some(pending) = &pending {
            self.store.write(pending, &mut w);
            self.store.write_ticker_receipts(pending, &mut w, |symbol| {
                self.venue.last_is_trade(&self.store, symbol)
            });
            if let Some(state) = self.venue.export_venue_state_for(&self.store)
                && self.venue_state_sent.as_deref() != Some(state.as_slice())
            {
                w.venue_state(&state);
                self.venue_state_sent = Some(state);
            }
        }
        let books = self.io.core.changed_books[..self.io.core.changed_books_active].iter();
        #[cfg(feature = "book-deltas")]
        let books = books.filter(|_| write_books);
        for symbol in books {
            let Some(market) = self.store.market_index(symbol) else {
                continue;
            };
            if let Some(book) = if self.io.core.public_feed_policy == PublicFeedPolicy::Shared {
                self.shared_books.get(symbol)
            } else {
                self.venue.book(symbol)
            } {
                #[cfg(feature = "book-deltas")]
                if self.book_deltas {
                    let id = &self.store.markets()[market as usize].id;
                    match self.book_baselines.get_mut(symbol) {
                        Some(baseline)
                            if baseline.market == market
                                && &baseline.id == id
                                && baseline.book.reset_generation() == book.reset_generation() =>
                        {
                            crate::book_output::write_delta(book, &baseline.book, market, &mut w);
                            baseline.book.clone_from(book);
                        }
                        baseline => {
                            crate::book_output::write(book, market, &mut w);
                            if let Some(baseline) = baseline {
                                baseline.market = market;
                                baseline.id.clone_from(id);
                                baseline.book.clone_from(book);
                            } else {
                                self.book_baselines.insert(
                                    symbol.clone(),
                                    BookBaseline {
                                        market,
                                        id: id.clone(),
                                        book: book.clone(),
                                    },
                                );
                            }
                        }
                    }
                    continue;
                }
                crate::book_output::write(book, market, &mut w);
            } else {
                // A lost sequence makes the old consumer book unusable immediately.
                crate::book_output::write(&Book::default(), market, &mut w);
                #[cfg(feature = "book-deltas")]
                self.book_baselines.remove(symbol);
            }
        }
        let candles: Vec<_> = self
            .io
            .core
            .candles
            .iter()
            .filter_map(|(symbol, interval, candle)| {
                Some((self.store.market_index(symbol)?, interval.as_str(), *candle))
            })
            .collect();
        crate::candle_output::write(&mut w, &candles);
        let mut fills = std::mem::take(&mut self.io.core.fills);
        crate::fill_output::write_fills(&mut w, &fills, |symbol| self.store.market_index(symbol));
        let empty = w.is_empty();
        let frame = w.finish();
        #[cfg(feature = "book-deltas")]
        if write_books {
            self.io.core.changed_books_active = 0;
        }
        #[cfg(not(feature = "book-deltas"))]
        {
            self.io.core.changed_books_active = 0;
        }
        if let Some(pending) = pending {
            self.store.recycle_pending(pending);
        }
        fills.clear();
        self.io.core.fills = fills;
        drop(candles);
        self.io.core.candles.clear();
        #[cfg(feature = "managed-sockets")]
        if publish_stats {
            self.io.core.socket_driver.state.stats_published();
        }
        self.io.core.frame = frame;
        (!empty).then_some(self.io.core.frame.as_slice())
    }
}

impl CoreRef<'_> {
    fn inert_socket(&self, socket: SocketId) -> bool {
        socket.0 == 0
            && (self.io.core.public_feed_policy != PublicFeedPolicy::Direct
                || self.io.core.signing_latch.roles != 0
                || self.io.core.frame_fed)
    }
}

impl CoreCx<'_> {
    pub(crate) fn fill_entropy(&self, bytes: &mut [u8]) -> Result<(), String> {
        self.core_ref().fill_entropy(bytes)
    }
    pub(crate) fn jittered(&mut self, delay_ms: f64) -> f64 {
        if !(delay_ms.is_finite() && delay_ms > 0.0) {
            return delay_ms;
        }
        let mut bytes = [0; 8];
        if self.fill_entropy(&mut bytes).is_err() {
            return delay_ms;
        }
        crate::backoff::jitter(delay_ms, u64::from_le_bytes(bytes))
    }
    pub(crate) fn note_socket_backoff(&mut self, timer: TimerId) {
        let core = &mut self.io.core;
        let timers = &core.timers;
        core.socket_backoffs
            .retain(|waiting| timers.contains_key(waiting));
        core.socket_backoffs.push(timer);
    }
    pub(crate) fn set_timer(&mut self, delay_ms: f64) -> TimerId {
        let timer = TimerId(self.io.next());
        #[cfg(target_arch = "wasm32")]
        let context = TimerContext::default();
        #[cfg(not(target_arch = "wasm32"))]
        let context = TimerContext {
            budget_write_owned: self.io.core.budget_write_owned(),
        };
        self.io.core.timers.insert(timer, context);
        self.io.core.actions.push(Action::SetTimer {
            timer,
            at_ms: self.now + delay_ms,
        });
        timer
    }
    pub(crate) fn clear_timer(&mut self, timer: TimerId) {
        let (polls, mut sink) = poll_timers(self.io.core);
        if !polls.clear(timer, &mut sink) {
            sink.clear(timer);
        }
    }
    pub(crate) fn close_socket_transport(&mut self, socket: SocketId) {
        if self.core_ref().inert_socket(socket) {
            return;
        }
        self.io.opaque_entry_activity();
        for timer in self.io.core.signing.close_socket(socket) {
            if timer.0 != 0 {
                self.io.core.actions.push(Action::ClearTimer { timer });
            }
        }
        // The host drops engine-initiated closes without reporting them back.
        // They are deliberate, so they never make the next connect a reconnect.
        if self.io.core.sockets.closed(socket, false) {
            self.io.core.health.count(log_code::WS_CLOSED);
        }
        self.io.core.actions.push(Action::WsClose { socket });
    }
}

fn poll_timers(core: &mut IoCore) -> (&mut Polls, TimerSink<'_>) {
    (
        &mut core.polls,
        TimerSink {
            next_id: &mut core.next_id,
            timers: &mut core.timers,
            actions: &mut core.actions,
        },
    )
}

impl CoreRef<'_> {
    fn fill_entropy(&self, bytes: &mut [u8]) -> Result<(), String> {
        self.io
            .core
            .entropy
            .as_ref()
            .ok_or("Engine entropy providers are required")?
            .identity(bytes)
    }
}

/// The longest a repeating retried-read failure goes without an Error. Below the
/// app's 120 s auth-badge expiry, so a key that stays rejected keeps its badge.
pub const RETRIED_FAILURE_ERROR_EVERY_MS: f64 = 90_000.0;

/// The latch notice, `SignError::MissingKey`'s text after a fixed prefix.
const MISSING_KEY_NOTICE: &str =
    "Signing cannot succeed with the installed credentials: Signing key is not installed";

/// Credential-level signing refusal. Non-generic, so the combined build holds
/// one copy rather than one per venue engine.
#[derive(Default)]
struct SigningLatch {
    /// Socket roles whose signing was refused; they are never reconnected.
    roles: u8,
}

impl SigningLatch {
    #[inline(never)]
    fn blocks(&self, channel: Option<&SocketChannel>) -> bool {
        channel.is_some_and(|channel| self.roles & (1 << SocketRoles::role(channel)) != 0)
    }

    /// Whether signing is latched; if so, the failed socket's role is too.
    #[inline(never)]
    fn socket_failed(
        &mut self,
        signing: &crate::signing_dispatch::Dispatch,
        sockets: &SocketRoles,
        socket: SocketId,
    ) -> bool {
        if !signing.refused() {
            return false;
        }
        if let Some(role) = sockets.role_of(socket) {
            self.roles |= 1 << role;
        }
        true
    }

    /// A key missing from primary material can never sign: fail once,
    /// visibly, and during startup fail `start` (`Identities::primary_owns`).
    #[inline(never)]
    fn missing_key(
        signing: &mut crate::signing_dispatch::Dispatch,
        primary: bool,
        startup: bool,
        actions: &mut Vec<Action>,
        health: &mut Health,
        min_level: Level,
    ) {
        if !primary || !signing.refuse() {
            return;
        }
        let error = crate::signing::SignError::MissingKey;
        push_event(
            actions,
            health,
            min_level,
            LogEvent {
                level: Level::Error,
                code: log_code::CONFIG_INVALID,
                message: MISSING_KEY_NOTICE.into(),
                fields: Vec::new(),
            },
        );
        if startup {
            actions.push(Action::Notice(Notice::StartupFailed {
                error: error.venue_error(),
                #[cfg(not(target_arch = "wasm32"))]
                read_refusal: false,
            }));
        }
    }
}

/// Shared provider quotes into the Store: a placeholder row for each missing
/// ticker, then every quote. Venue-independent, so one copy serves every family.
#[inline(never)]
fn copy_shared_tickers(
    store: &mut Store,
    shared: &HashMap<String, crate::public_feed::PublicTicker>,
) {
    let mut added = false;
    for ticker in shared.values() {
        if store.ticker(&ticker.symbol).is_none() && store.ensure_ticker(&ticker.symbol).is_some() {
            added = true;
        }
    }
    if added {
        store.set_loaded(|loaded| loaded.tickers = true);
    }
    // Venue REST seeds may fill omitted fields, but cannot overwrite provider quotes.
    for ticker in shared.values() {
        if store.market(&ticker.symbol).is_some() {
            store.apply_shared_ticker(ticker);
        }
    }
}

/// How `venue` takes a cancel's orders.
#[cfg(feature = "cancel-split")]
fn cancel_shape<V: Venue>(
    venue: &V,
    fenced: bool,
    looks_beyond: bool,
) -> crate::cancel_split::Shape {
    crate::cancel_split::Shape {
        fenced,
        halts_unclear: V::unclear_cancel_stops_the_rest(),
        halves: V::halves_unsent_cancels(),
        parts: V::splits_cancels(),
        passes_cancelled: venue.symbol_cancel_passes_cancelled(),
        names_accepted: venue.symbol_cancel_names_accepted(),
        needs_row: venue.cancel_needs_stored_order(),
        needs_list: looks_beyond && venue.symbol_cancel_needs_list(),
    }
}

/// The `orders.held` notice's symbols and `liftAfterMs`, or None when every
/// standing fence is already named or none has a mark. Records what it names.
#[cfg(feature = "order-locks")]
#[inline(never)]
fn orders_held_notice(
    locks: &crate::order_locks::OrderLocks,
    held: &mut Vec<String>,
    marks: &[(u64, f64)],
    synced: bool,
    now: f64,
) -> Option<(String, f64)> {
    let standing: Vec<(String, u64)> = locks
        .uncertain_epochs()
        .map(|(symbol, epoch)| (symbol.to_owned(), epoch))
        .collect();
    held.retain(|named| standing.iter().any(|(symbol, _)| symbol == named));
    if standing.iter().all(|(symbol, _)| held.contains(symbol)) {
        return None;
    }
    let oldest = standing
        .iter()
        .filter_map(|(_, epoch)| marks.iter().find(|(token, _)| token >= epoch))
        .map(|(_, at)| *at)
        .min_by(f64::total_cmp)?;
    let grace = if synced {
        crate::frame_fed::FENCE_GRACE_MS
    } else {
        crate::frame_fed::UNSYNCED_FENCE_GRACE_MS
    };
    let (symbols, named) = held_symbols(standing.into_iter().map(|(symbol, _)| symbol).collect())?;
    *held = symbols;
    Some((named, (oldest + grace - now).max(0.)))
}

/// Held symbols sorted, and as `orders.held` names them; `None` when nothing is held.
#[cfg(feature = "order-locks")]
fn held_symbols(mut symbols: Vec<String>) -> Option<(Vec<String>, String)> {
    symbols.sort();
    let named = match symbols.first()?.as_str() {
        "" => String::new(),
        _ => symbols.join(","),
    };
    Some((symbols, named))
}

/// Live sockets that declared a role, for reconnect and private-traffic counts.
#[derive(Default)]
struct SocketRoles {
    live: Vec<(SocketId, u8, bool)>,
    /// Private sockets alone, so the per-frame check scans one or two ids.
    private: Vec<SocketId>,
    /// Closes per role whose replacement connect has not happened yet.
    awaiting_reconnect: [u32; 3],
    /// `V::business_carries_orders()`, copied once by `Engine::new`.
    business_orders: bool,
    /// Per role, sockets that closed, for any reason, and have not been reopened.
    gaps: [u32; 3],
    /// The store has yet to be told its orders may miss what a gap hid.
    orders_stale: bool,
    /// The same of its positions, which only a Private socket carries.
    positions_stale: bool,
    /// `CoreCx::set_account_stream_refused`.
    account_refused: bool,
}

impl SocketRoles {
    fn role(channel: &SocketChannel) -> u8 {
        match channel {
            SocketChannel::Public => 0,
            SocketChannel::Private => 1,
            SocketChannel::Business => 2,
        }
    }

    fn role_of(&self, socket: SocketId) -> Option<u8> {
        self.live
            .iter()
            .find_map(|(id, role, _)| (*id == socket).then_some(*role))
    }

    fn opened(&mut self, socket: SocketId) {
        if let Some((_, _, opened)) = self.live.iter_mut().find(|(id, _, _)| *id == socket) {
            *opened = true;
        }
        self.end_gap(socket);
    }

    fn carries_orders(&self, role: u8) -> bool {
        role == 1 || role == 2 && self.business_orders
    }

    /// A list read while the stream was down misses what changed before it came back, so the
    /// reopened stream marks the lists stale again.
    fn end_gap(&mut self, socket: SocketId) {
        if let Some(role) = self.role_of(socket)
            && self.carries_orders(role)
            && self.gaps[role as usize] > 0
        {
            self.gaps[role as usize] -= 1;
            self.orders_stale = true;
            self.positions_stale |= role == 1;
        }
    }

    fn is_open(&self, socket: SocketId) -> bool {
        self.live
            .iter()
            .any(|(id, _, opened)| *id == socket && *opened)
    }

    fn connected(&mut self, socket: SocketId, channel: &SocketChannel, health: &mut Health) {
        let role = Self::role(channel);
        let awaiting = &mut self.awaiting_reconnect[role as usize];
        if *awaiting > 0 {
            *awaiting -= 1;
            health.reconnects = health.reconnects.saturating_add(1);
        }
        self.live.push((socket, role, false));
        if role == 1 {
            self.private.push(socket);
        }
    }

    /// Whether `socket` was a live role socket. Only an unexpected close makes
    /// the role's next connect a reconnect.
    fn closed(&mut self, socket: SocketId, unexpected: bool) -> bool {
        let Some(index) = self.live.iter().position(|(id, _, _)| *id == socket) else {
            return false;
        };
        let (_, role, _) = self.live.swap_remove(index);
        if unexpected {
            self.awaiting_reconnect[role as usize] =
                self.awaiting_reconnect[role as usize].saturating_add(1);
        }
        self.private.retain(|id| *id != socket);
        if self.carries_orders(role) {
            self.gaps[role as usize] = self.gaps[role as usize].saturating_add(1);
            self.orders_stale = true;
            self.positions_stale |= role == 1;
        }
        true
    }

    fn received(&self, socket: SocketId, now: f64, health: &mut Health) {
        if self.private.contains(&socket) {
            health.last_private_message_ms = Some(now);
        }
    }
}

/// At most one per engine event; `error: None` is a definitive deactivation.
fn count_auth_failure(io: &mut IoCore, error: Option<&VenueError>) {
    let auth = error.is_none_or(|error| {
        matches!(
            error.kind,
            Some(ErrorKind::AuthInvalid | ErrorKind::AuthExpired | ErrorKind::AuthPermission)
        )
    });
    if auth && !io.auth_failure_counted {
        io.auth_failure_counted = true;
        io.health.count(log_code::AUTH_REJECTED);
    }
}

#[inline(never)]
fn auth_kind(kind: &str) -> Option<ErrorKind> {
    [
        ErrorKind::AuthInvalid,
        ErrorKind::AuthExpired,
        ErrorKind::AuthPermission,
    ]
    .into_iter()
    .find(|auth| auth.as_str() == kind)
}

/// What the sized orders of a command go out as, or why it can't be sent.
type SettledSizes = Result<crate::order_size::Settled, VenueError>;

/// Turns a sized command into the plain one it means, or says why it can't be sent. What the sizes
/// go out as is told when the venue gets the command (`UntoldSizes`); a placement's are noted later,
/// once it is known which of its orders go out. Shared by the venues, as everything below, to keep
/// each build small.
#[inline(never)]
fn settle_size(
    rules: &crate::order_size::Rules,
    store: &Store,
    command: &mut Command,
    by_symbol: bool,
    untold: &mut crate::order_size::UntoldSizes,
) -> Option<SettledSizes> {
    let sized = match command {
        Command::PlaceSizedOrders { orders, .. } => (orders.iter().enumerate())
            .filter(|(_, order)| order.size.is_some())
            .map(|(index, _)| index)
            .collect(),
        _ => vec![0],
    };
    let settled = rules.plain(store, command, by_symbol)?;
    Some(settled.map(|(plain, told)| {
        *command = plain;
        let mut settled = crate::order_size::Settled {
            command: command.completion_id().unwrap_or_default(),
            sized,
            told,
        };
        if !matches!(command, Command::PlaceOrders { .. }) {
            // An edit may have to wait before the engine looks at it any further.
            untold.keep(crate::order_size::Settled {
                sized: settled.sized.clone(),
                told: std::mem::take(&mut settled.told),
                ..settled
            });
        }
        settled
    }))
}

/// Tells which sizes were rounded.
#[inline(never)]
fn tell_rounded_sizes(
    id: CommandId,
    rounded: Vec<crate::order_minimum::RoundedSize>,
    actions: &mut Vec<Action>,
    health: &mut Health,
    min_level: Level,
) {
    for size in rounded {
        let event = LogEvent {
            level: Level::Info,
            code: log_code::ORDER_SIZE_ROUNDED,
            message: size.to_string(),
            fields: vec![
                ("command", id.into()),
                ("index", (size.index as u32).into()),
                ("symbol", size.symbol.into()),
                ("entered", size.entered.into()),
                ("rounded", size.rounded.into()),
            ],
        };
        push_event(actions, health, min_level, event);
    }
}

/// Tells what each size of `command` goes out as, now that the venue gets it.
#[inline(never)]
fn tell_sent_sizes(
    command: Option<CommandId>,
    untold: &mut crate::order_size::UntoldSizes,
    actions: &mut Vec<Action>,
    health: &mut Health,
    min_level: Level,
) {
    let id = command.unwrap_or_default();
    for size in untold.take(command) {
        let mut fields: Vec<(&'static str, Value)> = vec![
            ("command", id.into()),
            ("index", (size.index as u32).into()),
            ("symbol", size.symbol.into()),
            ("unit", size.unit.into()),
            ("sent", size.sent.into()),
        ];
        fields.extend(size.entered.map(|entered| ("entered", entered.into())));
        let event = LogEvent {
            level: Level::Info,
            code: log_code::ORDER_SIZE_SENT,
            message: "Order size in coins or dollars, as sent".into(),
            fields,
        };
        push_event(actions, health, min_level, event);
    }
}

fn push_event(
    actions: &mut Vec<Action>,
    health: &mut Health,
    min_level: Level,
    mut event: LogEvent,
) {
    if event.code != log_code::AUTH_REJECTED {
        health.count(event.code);
    }
    // Both are part of a command's result contract, even when logs at their level are hidden.
    let is_result = matches!(
        event.code,
        log_code::HISTORY_INCOMPLETE | log_code::ORDER_SIZE_ROUNDED | log_code::ORDER_SIZE_SENT
    );
    if event.level < min_level && !is_result {
        return;
    }
    event.message = crate::log::cap(event.message);
    for (_, value) in &mut event.fields {
        match value {
            Value::Str(text) => *text = crate::log::cap(std::mem::take(text)),
            Value::StaticStr(text) if text.len() > crate::log::MAX_LOG_BYTES => {
                *value = Value::Str(crate::log::cap((*text).to_owned()));
            }
            _ => {}
        }
    }
    actions.push(Action::Notice(Notice::Event(event)));
}

#[cfg(test)]
mod streaming_tests {
    use super::*;

    fn execution() -> Fill {
        Fill {
            id: None,
            order_id: "9007199254740995".into(),
            symbol: "A".into(),
            side: OrderSide::Buy,
            price: 99.,
            amount: 1.,
        }
    }

    #[test]
    fn owned_host_frames_transfer_buffers_without_consuming_snapshot_baselines() {
        let mut borrowed = frame_engine();
        let mut owned = frame_engine();
        borrowed.store.set_markets(vec![market("A")]);
        owned.store.set_markets(vec![market("A")]);
        assert_eq!(owned.snapshot_frame_owned(1.), borrowed.snapshot_frame(1.));
        assert_eq!(
            owned.io.core.snapshot.capacity(),
            0,
            "owned snapshot transfers its allocation"
        );
        assert_eq!(
            owned.account_snapshot_frame_owned(2.),
            borrowed.account_snapshot_frame(2.)
        );
        assert_eq!(
            owned.io.core.snapshot.capacity(),
            0,
            "owned account read transfers its allocation"
        );
        assert_eq!(
            owned.take_frame_owned(3., false).as_deref(),
            borrowed.take_frame(3.)
        );
        assert_eq!(
            owned.io.core.frame.capacity(),
            0,
            "owned flush transfers its allocation"
        );
        assert!(owned.take_frame_owned(4., false).is_none());
        assert!(borrowed.take_frame(4.).is_none());
        assert_eq!(
            owned.take_frame_owned(5., true).as_deref(),
            borrowed.take_market_frame(5.)
        );
    }
    #[test]
    fn revision_two_fills_emit_public_identity_and_absent_financial_values() {
        for financials in [
            None,
            Some(FillFinancials::default()),
            Some(FillFinancials {
                realized_pnl: Some(f64::NAN),
                fee: Some(f64::INFINITY),
            }),
        ] {
            let mut engine = frame_engine();
            engine.store.set_markets(vec![market("A")]);
            engine.take_frame(0.);
            let mut cx = Cx {
                now: 1.,
                store: &mut engine.store,
                io: &mut engine.io,
            };
            if let Some(financials) = financials {
                cx.fill_with_financials(execution(), financials);
            } else {
                cx.fill(execution());
            }
            let frame = engine.take_frame(1.).unwrap();
            let fills = crate::wire::sections(frame)
                .find(|(kind, _)| *kind == section::FILLS)
                .unwrap()
                .1;
            let mut expected = Vec::new();
            for word in [1u32, 0, 0, OrderSide::Buy as u32] {
                expected.extend(word.to_le_bytes());
            }
            for value in [99f64, 1.] {
                expected.extend(value.to_le_bytes());
            }
            expected.extend(1u32.to_le_bytes()); // Stable raw symbol reference.
            expected.extend(0u32.to_le_bytes()); // Native-computed public event identity.
            expected.extend(f64::NAN.to_le_bytes());
            expected.extend(f64::NAN.to_le_bytes());
            assert_eq!(
                fills, expected,
                "revision two represents public identity and absent financials explicitly"
            );
            assert_eq!(
                crate::wire::fills(frame),
                Some(vec![Fill {
                    id: Some("9007199254740995".into()),
                    ..execution()
                }]),
                "the native reader returns what the writer wrote"
            );
            assert!(engine.take_frame(1.).is_none(), "fill must flush once");
        }
    }

    #[test]
    fn fill_financial_columns_preserve_missing_zero_and_negative_values_once() {
        let mut engine = frame_engine();
        engine.store.set_markets(vec![market("A")]);
        engine.take_frame(0.);
        {
            let mut cx = Cx {
                now: 1.,
                store: &mut engine.store,
                io: &mut engine.io,
            };
            cx.fill(execution());
            cx.fill_with_financials(
                execution(),
                FillFinancials {
                    realized_pnl: Some(0.),
                    fee: Some(0.),
                },
            );
            cx.fill_with_financials(
                execution(),
                FillFinancials {
                    realized_pnl: Some(-3.5),
                    fee: Some(f64::NAN),
                },
            );
        }
        assert!(
            crate::wire::sections(engine.account_snapshot_frame(1.))
                .all(|(kind, _)| kind != section::FILLS)
        );
        let frame = engine.take_market_frame(1.).unwrap();
        let fills = crate::wire::sections(frame)
            .find(|(kind, _)| *kind == section::FILLS)
            .unwrap()
            .1;
        assert_eq!(u32::from_le_bytes(fills[..4].try_into().unwrap()), 3);
        assert_eq!(fills.len(), 160);
        let rows: Vec<_> = fills[40..88]
            .as_chunks::<8>()
            .0
            .iter()
            .map(|value| f64::from_le_bytes(*value))
            .collect();
        assert_eq!(rows, [99., 1., 99., 1., 99., 1.]);
        assert_eq!(&fills[88..100], &[1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0]);
        assert_eq!(&fills[100..112], &[0; 12]);
        let floats: Vec<_> = fills[112..]
            .as_chunks::<8>()
            .0
            .iter()
            .map(|value| f64::from_le_bytes(*value))
            .collect();
        assert!(floats[0].is_nan());
        assert_eq!(&floats[1..3], &[0., -3.5]);
        assert!(floats[3].is_nan());
        assert_eq!(floats[4], 0.);
        assert!(floats[5].is_nan());
        assert!(engine.take_market_frame(1.).is_none());
        assert!(engine.take_frame(1.).is_none());
    }

    #[test]
    fn legacy_completions_drop_expected_refusal_causes_after_effects_or_uncertainty() {
        for outcome in [
            None,
            Some(crate::Outcome::Unknown),
            Some(crate::Outcome::NotSent),
            Some(crate::Outcome::Rejected),
        ] {
            let mut engine = frame_engine();
            let mut cx = Cx {
                now: 1.,
                store: &mut engine.store,
                io: &mut engine.io,
            };
            let mut error =
                VenueError::new("native").cause_code(crate::ErrorCause::PostOnlyWouldTake);
            error.outcome = outcome;
            cx.fail(9, error);
            let error = engine
                .drain_actions()
                .find_map(|action| match action {
                    Action::Notice(Notice::CommandFailed { error, .. }) => Some(error),
                    _ => None,
                })
                .unwrap();
            assert_eq!(
                error.cause_code.is_some(),
                outcome == Some(crate::Outcome::Rejected)
            );
        }
    }

    #[test]
    fn a_gone_order_keeps_its_cause_unsent_only_without_effects() {
        let gone = || VenueError::new("gone").cause_code(crate::ErrorCause::OrderGone);
        for (error, kept) in [
            (gone().outcome(crate::Outcome::NotSent), true),
            (gone().outcome(crate::Outcome::Rejected), true),
            (gone().outcome(crate::Outcome::Unknown), false),
            (gone(), false),
            (
                gone()
                    .outcome(crate::Outcome::NotSent)
                    .partial_ids(&["1".to_owned()]),
                false,
            ),
        ] {
            let outcome = error.outcome;
            let mut engine = frame_engine();
            let mut cx = Cx {
                now: 1.,
                store: &mut engine.store,
                io: &mut engine.io,
            };
            cx.fail(9, error);
            let error = engine
                .drain_actions()
                .find_map(|action| match action {
                    Action::Notice(Notice::CommandFailed { error, .. }) => Some(error),
                    _ => None,
                })
                .unwrap();
            assert_eq!(error.cause_code.is_some(), kept, "{outcome:?}");
        }
    }

    #[test]
    fn command_errors_are_attributed_before_done_but_replyless_errors_stay_visible() {
        let mut engine = frame_engine();
        let before = engine.snapshot_frame(0.).to_vec();
        {
            let mut cx = Cx {
                now: 1.,
                store: &mut engine.store,
                io: &mut engine.io,
            };
            cx.command_error(0, "background error");
            cx.command_error(7, "command error");
            cx.fail(7, "command error");
        }
        let actions = engine.drain_actions().collect::<Vec<_>>();
        assert!(matches!(actions.as_slice(), [
            Action::Notice(Notice::Event(crate::log::LogEvent { level: Level::Error, message: background, code: log_code::COMMAND_FAILED, .. })),
            Action::Notice(Notice::CommandError { command: 7, message }),
            Action::Notice(Notice::CommandFailed { command: 7, error: result }),
        ] if background == "background error" && message == "command error" && result.legacy_text() == *message));
        assert_eq!(before, engine.snapshot_frame(0.));
    }

    #[test]
    fn write_failure_presentation_uses_final_classification_for_terminal_and_warnings() {
        use crate::request_context::{CommandWrites, WriteResult};
        let mut engine = frame_engine();
        engine.io.core.write_failure_text =
            Some(|error| format!("{:?}: {}", error.outcome.unwrap(), error.message));
        let mut writes = CommandWrites::new(2).unwrap();
        writes.register(RequestId(1), 1).unwrap();
        writes.released(RequestId(1)).unwrap();
        writes
            .result(
                RequestId(1),
                WriteResult::Rejected(
                    VenueError::new("known first refusal")
                        .kind(ErrorKind::Rejected)
                        .venue_code("native-refusal")
                        .venue_message("native diagnostic"),
                ),
            )
            .unwrap();
        writes.register(RequestId(2), 2).unwrap();
        writes.released(RequestId(2)).unwrap();
        writes
            .result(
                RequestId(2),
                WriteResult::Failed(
                    VenueError::new("later response lost").kind(ErrorKind::Network),
                ),
            )
            .unwrap();
        let expected = writes.fail(VenueError::new("callback fallback")).unwrap();
        assert_eq!(expected.outcome, Some(crate::Outcome::Unknown));
        let reports = writes.reports().map(str::to_owned).collect();
        Cx {
            now: 1.,
            store: &mut engine.store,
            io: &mut engine.io,
        }
        .core()
        .finish_sealed_command(
            7,
            None,
            request_context_registry::Seal::Failure(expected.clone(), reports),
        )
        .unwrap();
        let actions = engine.drain_actions().collect::<Vec<_>>();
        assert!(matches!(actions.as_slice(), [
            Action::Notice(Notice::CommandError { command: 7, message }),
            Action::Notice(Notice::CommandFailed { command: 7, error }),
        ] if message == "Unknown: known first refusal" && {
            let mut presented = expected.clone();
            presented.message = format!("Unknown: {}", expected.message);
            *error == presented
        }));
        Cx {
            now: 2.,
            store: &mut engine.store,
            io: &mut engine.io,
        }
        .core()
        .finish_sealed_command(
            8,
            None,
            request_context_registry::Seal::Legacy(Some(VenueError::new("read response lost"))),
        )
        .unwrap();
        assert!(matches!(engine.drain_actions().next(), Some(Action::Notice(
            Notice::CommandFailed { command: 8, error }
        )) if error.message == "read response lost" && error.outcome.is_none()));
    }

    #[test]
    fn write_failure_text_and_summary_compose_once_without_changing_facts() {
        let mut engine = frame_engine();
        engine.io.core.write_failure_text = Some(|error| format!("MASTER: {}", error.message));
        engine.io.core.command_failure_summary =
            |error| (error.outcome == Some(crate::Outcome::Unknown)).then(|| "SUMMARY".to_owned());
        let expected = VenueError::new("journal failure")
            .kind(ErrorKind::Network)
            .outcome(crate::Outcome::Unknown)
            .venue_code("native-code")
            .venue_message("native diagnostic");
        Cx {
            now: 1.,
            store: &mut engine.store,
            io: &mut engine.io,
        }
        .core()
        .finish_sealed_command(
            7,
            None,
            request_context_registry::Seal::Failure(
                expected.clone(),
                vec!["journal warning".into()],
            ),
        )
        .unwrap();
        let mut presented = expected;
        presented.message = "SUMMARY\nContext: MASTER: journal failure".into();
        assert!(
            matches!(engine.drain_actions().collect::<Vec<_>>().as_slice(), [
            Action::Notice(Notice::CommandError { command: 7, message }),
            Action::Notice(Notice::CommandFailed { command: 7, error }),
        ] if message == "SUMMARY\nContext: MASTER: journal warning" && *error == presented)
        );
    }

    // Rule 5 (#3726): terminal errors and each warning retain their own single action.
    #[test]
    fn summary_keeps_guidance_once_and_retains_context() {
        let summary =
            "Bitunix couldn’t confirm this change. Check your open orders before trying again.";
        for detail in [
            "The exchange reply didn’t confirm this change. Check your open orders before trying again.",
            "A previous change is unknown. Check Open Orders",
        ] {
            let message = command_failure_message(summary, detail);
            assert_eq!(
                message,
                format!("Bitunix couldn’t confirm this change.\nContext: {detail}")
            );
            assert_eq!(
                message.matches("Check your open orders").count()
                    + message.matches("Check Open Orders").count(),
                1
            );
        }
    }
    #[test]
    fn summary_guides_unguided_details_and_keeps_empty_details() {
        let summary =
            "Bitunix couldn’t confirm this change. Check your open orders before trying again.";
        assert_eq!(
            command_failure_message(summary, "native diagnostic"),
            format!("{summary}\nContext: native diagnostic")
        );
        assert_eq!(command_failure_message(summary, ""), summary);
        assert_eq!(
            command_failure_message("SUMMARY", "detail"),
            "SUMMARY\nContext: detail"
        );
    }

    #[test]
    fn guided_summary_preserves_native_error_and_warning_facts() {
        let mut engine = frame_engine();
        engine.io.core.command_failure_summary = |error| {
            (error.outcome == Some(crate::Outcome::Unknown))
            .then(|| "Bitunix couldn’t confirm this change. Check your open orders before trying again.".to_owned())
        };
        let detail = "The exchange reply didn’t confirm this change. Check your open orders before trying again.";
        let expected = VenueError::new(detail)
            .kind(ErrorKind::Network)
            .outcome(crate::Outcome::Unknown)
            .venue_code("native-code")
            .venue_message("native diagnostic");
        Cx {
            now: 1.,
            store: &mut engine.store,
            io: &mut engine.io,
        }
        .core()
        .finish_sealed_command(
            7,
            None,
            request_context_registry::Seal::Failure(
                expected.clone(),
                vec![detail.into(), "raw warning".into()],
            ),
        )
        .unwrap();
        let mut presented = expected;
        presented.message = format!("Bitunix couldn’t confirm this change.\nContext: {detail}");
        let guided = presented.message.clone();
        let raw = "Bitunix couldn’t confirm this change. Check your open orders before trying again.\nContext: raw warning";
        assert!(
            matches!(engine.drain_actions().collect::<Vec<_>>().as_slice(), [
            Action::Notice(Notice::CommandError { command: 7, message: first }),
            Action::Notice(Notice::CommandError { command: 7, message: second }),
            Action::Notice(Notice::CommandFailed { command: 7, error }),
        ] if first == &guided && second == raw && *error == presented)
        );
    }

    #[test]
    fn command_progress_skips_empty_batches_and_precedes_io_without_store_changes() {
        let mut engine = frame_engine();
        let before = engine.snapshot_frame(0.).to_vec();
        let receipts = vec![OrderIdentityReceipt {
            symbol: "BTC-USD".into(),
            kind: crate::OrderIdentityKind::ClientOrderId,
            identity: "actual-native-id".into(),
        }];
        {
            let mut cx = Cx {
                now: 1.,
                store: &mut engine.store,
                io: &mut engine.io,
            };
            cx.command_progress(7, Vec::new());
            cx.command_progress(7, receipts.clone());
            cx.request(
                Method::Post,
                "https://example.test/orders".into(),
                vec![],
                None,
                Vec::new(),
            );
        }
        let actions = engine.drain_actions().collect::<Vec<_>>();
        assert!(matches!(actions.as_slice(), [
            Action::Notice(Notice::CommandProgress { command: 7, receipts: actual }),
            Action::Http(_),
        ] if actual == &receipts));
        assert_eq!(before, engine.snapshot_frame(0.));
    }

    struct StreamVenue {
        at: ArrayAt,
        rows: Vec<String>,
        body: Option<String>,
        failure: Option<String>,
        book: Option<Book>,
        empty_book: Book,
        book_subscribers: u32,
        symbol_amend: bool,
        moves_in_place: bool,
        entry_stop_covers: bool,
        enforces_reduce_only: bool,
        closing_orders_only_close: bool,
        /// Placements and amends hold lock scopes (both guard flags).
        scoped: bool,
        needs_stored: bool,
        passes_cancelled: bool,
        names_accepted: bool,
        needs_list: bool,
        /// Its list misses something it knows to be there.
        #[cfg_attr(not(feature = "order-locks"), allow(dead_code))]
        short: bool,
        /// One list shows the whole account; `Some(false)`: each coin has its own.
        whole: Option<bool>,
        /// It has no room for another request.
        full: bool,
        commands: Vec<Command>,
    }

    impl Venue for StreamVenue {
        fn fences_command_writes() -> bool {
            true
        }
        fn cancel_needs_stored_order(&self) -> bool {
            self.needs_stored
        }
        fn symbol_cancel_passes_cancelled(&self) -> bool {
            self.passes_cancelled
        }
        fn symbol_cancel_names_accepted(&self) -> bool {
            self.names_accepted
        }
        fn symbol_cancel_needs_list(&self) -> bool {
            self.needs_list
        }
        fn reconcile_uncertain(
            &mut self,
            cx: &mut Cx<'_, Self::Pending>,
            symbols: Option<&[String]>,
        ) {
            let coins = match (self.whole, symbols) {
                (None | Some(false), Some(coins)) => coins,
                _ => &[String::new()],
            };
            for coin in coins.iter().filter(|_| self.needs_list) {
                cx.request(
                    Method::Get,
                    "https://example.test/orders".into(),
                    Vec::new(),
                    None,
                    vec![format!("reconcile:{coin}")],
                );
            }
        }
        fn refreshes_orders(&self) -> bool {
            self.whole.is_some()
        }
        fn refreshes_account_orders(&self) -> bool {
            self.whole == Some(true)
        }
        fn answers_cancel_with_symbols(&self) -> bool {
            true
        }
        fn guard_pending_placements(&self) -> bool {
            self.scoped
        }
        fn entry_stop_covers_position(
            &self,
            _store: &Store,
            _order: &crate::model::PlaceOrderOpts,
        ) -> bool {
            self.entry_stop_covers
        }
        fn guard_order_mutations(&self) -> bool {
            self.scoped
        }
        fn moves_stop_in_place(
            &self,
            _store: &Store,
            _order: &crate::model::Order,
            _amount: Option<f64>,
        ) -> bool {
            self.moves_in_place
        }
        fn fence_uncertain_placements(&self) -> bool {
            true
        }
        type Pending = Vec<String>;
        fn start(&mut self, cx: &mut Cx<'_, Self::Pending>) {
            cx.request_streamed(
                Method::Get,
                "https://example.test/list".into(),
                Vec::new(),
                self.at,
                Vec::new(),
            );
        }
        fn on_open(&mut self, _cx: &mut Cx<'_, Self::Pending>, _socket: SocketId) {}
        fn on_message(&mut self, cx: &mut Cx<'_, Self::Pending>, _socket: SocketId, text: &str) {
            #[cfg(feature = "order-locks")]
            if let Some(completion) = text.strip_prefix("complete:") {
                let (id, status) = completion.split_once(':').unwrap();
                let id = id.parse().unwrap();
                #[cfg(feature = "gone-orders")]
                if let Some((end, order)) = status
                    .split_once(' ')
                    .filter(|own| matches!(own.0, "gone" | "filled"))
                {
                    use crate::gone_order::OrderEnd;
                    let end = match end {
                        "filled" => OrderEnd::Filled(None),
                        _ => OrderEnd::Cancelled,
                    };
                    cx.cancel_found_gone(id, order, Some(end));
                    cx.done(id, "[]".into());
                    return;
                }
                if status == "ok" {
                    cx.done(id, "[]".into());
                } else if let Some(now) = status.strip_prefix("now ") {
                    cx.done(id, format!("[\"{now}\"]"));
                } else if status.starts_with('[') {
                    cx.done(id, status.into());
                } else if status == "unsent" {
                    cx.fail(id, VenueError::new("No").outcome(crate::Outcome::NotSent));
                } else if status == "refused" {
                    cx.fail(id, VenueError::new("No").outcome(crate::Outcome::Rejected));
                } else if status == "unknown" {
                    cx.fail(
                        id,
                        VenueError::new("Lost write reply").outcome(crate::Outcome::Unknown),
                    );
                } else {
                    cx.fail(id, "Lost write reply");
                }
                return;
            }
            #[cfg(feature = "order-locks")]
            if let Some(symbol) = text.strip_prefix("read-orders:") {
                cx.request(
                    Method::Get,
                    "https://example.test/orders".into(),
                    Vec::new(),
                    None,
                    vec![format!("reconcile:{symbol}")],
                );
                return;
            }
            if let Some(id) = text.strip_prefix("ended:") {
                cx.order_ended(id);
                return;
            }
            #[cfg(feature = "order-locks")]
            if text == "write-order" {
                cx.request(
                    Method::Post,
                    "https://example.test/orders".into(),
                    Vec::new(),
                    Some("{}".into()),
                    Vec::new(),
                );
                return;
            }
            for symbol in text.split(',') {
                cx.book_changed(symbol);
            }
        }
        fn on_close(&mut self, _cx: &mut Cx<'_, Self::Pending>, _socket: SocketId, _code: u16) {}
        fn on_response(
            &mut self,
            _cx: &mut Cx<'_, Self::Pending>,
            pending: Self::Pending,
            response: Response<'_>,
        ) {
            #[cfg(feature = "order-locks")]
            if let Some(symbol) = pending.first().and_then(|s| s.strip_prefix("reconcile:")) {
                if self.short {
                    _cx.orders_list_lacks_only(&[symbol.to_owned()]);
                }
                _cx.orders_reconciled(Some(symbol).filter(|own| !own.is_empty()));
                return;
            }
            self.rows = pending;
            self.body = Some(response.body.to_owned());
        }
        fn on_item(
            &mut self,
            _cx: &mut Cx<'_, Self::Pending>,
            pending: &mut Self::Pending,
            item: &str,
        ) {
            pending.push(item.to_owned());
        }
        fn on_request_failed(
            &mut self,
            _cx: &mut Cx<'_, Self::Pending>,
            _pending: Self::Pending,
            error: &str,
        ) {
            self.failure = Some(error.to_owned());
        }
        fn on_timer(&mut self, _cx: &mut Cx<'_, Self::Pending>, _timer: TimerId) {}
        fn capabilities(&self) -> Capabilities {
            Capabilities {
                amend_with_symbol: self.symbol_amend,
                symbol_cancel_misses_unseen: true,
                nuke_account_cancel: self.needs_list,
                enforces_reduce_only: self.enforces_reduce_only,
                closing_orders_only_close: self.closing_orders_only_close,
                ..Capabilities::BASE
            }
        }
        fn on_command(&mut self, cx: &mut Cx<'_, Self::Pending>, command: Command) {
            if self.full {
                use crate::request_context::{Error, Operation};
                let _ = cx.reject_command_entry(Operation::Mutation, Error::Capacity);
                return;
            }
            match &command {
                Command::SubscribeOrderBook { .. } => self.book_subscribers += 1,
                Command::UnsubscribeOrderBook { .. } => {
                    self.book_subscribers = self.book_subscribers.saturating_sub(1)
                }
                _ => {}
            }
            self.commands.push(command);
        }
        fn book(&self, _symbol: &str) -> Option<&Book> {
            self.book.as_ref()
        }
        fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
            Box::new(
                self.book
                    .as_ref()
                    .or((self.book_subscribers > 0).then_some(&self.empty_book))
                    .into_iter()
                    .map(|book| ("A", book)),
            )
        }
    }

    #[cfg(feature = "order-locks")]
    #[test]
    fn order_mutation_guard_holds_until_completion_and_normalizes_virtual_ids() {
        let mut engine = frame_engine();
        // This test venue holds commands until its scripted completion event.
        for (command, id) in [(1, "native__stop_loss"), (2, "native"), (3, "other")] {
            engine.handle(
                0.,
                Event::Command(Command::AmendOrder {
                    command,
                    id: id.into(),
                    price: Some(5.),
                    amount: None,
                }),
            );
        }
        assert_eq!(
            engine.venue.commands.len(),
            2,
            "overlapping native mutation must not dispatch"
        );
        assert!(
            engine
                .drain_actions()
                .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 2, .. })))
        );
        // Duplicate IDs cannot release the first operation's lock.
        engine.handle(
            0.,
            Event::Command(Command::CancelOrders {
                command: 1,
                ids: vec!["native".into()],
            }),
        );
        engine.handle(
            0.,
            Event::Command(Command::CancelOrders {
                command: 4,
                ids: vec!["native".into()],
            }),
        );
        assert_eq!(engine.venue.commands.len(), 2);
        engine.io.core.order_locks.finish(1, false);
        engine.handle(
            0.,
            Event::Command(Command::CancelOrders {
                command: 5,
                ids: vec!["native".into()],
            }),
        );
        assert_eq!(engine.venue.commands.len(), 3);
        let mut cx = Cx {
            now: 0.,
            store: &mut engine.store,
            io: &mut engine.io,
        };
        cx.fail(5, "lost response");
        engine.handle(
            0.,
            Event::Command(Command::CancelOrders {
                command: 6,
                ids: vec!["native".into()],
            }),
        );
        assert_eq!(
            engine.venue.commands.len(),
            4,
            "failed completion must also release"
        );
    }

    #[cfg(feature = "order-locks")]
    #[test]
    fn cancel_symbol_guards_every_order_in_its_scope_but_allows_other_markets() {
        let mut engine = frame_engine();
        engine.handle(
            0.,
            Event::Command(Command::CancelSymbolOrders {
                command: 1,
                symbol: "A".into(),
            }),
        );
        for (command, symbol) in [(2, "A"), (3, "B")] {
            engine.handle(
                0.,
                Event::Command(Command::CancelOrdersWithSymbols {
                    command,
                    orders: vec![crate::model::CancelOrderRef {
                        id: "x".into(),
                        symbol: symbol.into(),
                    }],
                    own_orders: false,
                }),
            );
        }
        assert_eq!(engine.venue.commands.len(), 2);
        engine.handle(
            0.,
            Event::Command(Command::CancelSymbolOrders {
                command: 4,
                symbol: String::new(),
            }),
        );
        assert_eq!(
            engine.venue.commands.len(),
            2,
            "global cancel-all conflicts with either symbol"
        );
    }

    #[cfg(feature = "order-locks")]
    fn held_place(command: u32, symbol: &str) -> Command {
        let order = serde_json::from_str(&format!(
            r#"{{"symbol":"{symbol}","type":"limit","side":"buy","price":100,"amount":1}}"#
        ))
        .unwrap();
        Command::PlaceOrders {
            command,
            orders: vec![order],
        }
    }

    #[cfg(feature = "order-locks")]
    fn complete_held(engine: &mut Engine<StreamVenue>, command: u32, failed: bool) {
        engine.handle(
            1.,
            Event::WsMessage {
                socket: SocketId(1),
                text: &format!("complete:{command}:{}", if failed { "error" } else { "ok" }),
            },
        );
    }

    /// What reached the venue since the last look: `c3:1,2` cancels by ID, `a4:9` edits and
    /// `s5:A` cancels a whole symbol.
    #[cfg(feature = "cancel-split")]
    fn sent(engine: &mut Engine<StreamVenue>) -> Vec<String> {
        let _ = engine.has_actions();
        let sent = std::mem::take(&mut engine.venue.commands);
        (sent.into_iter())
            .map(|command| match command {
                Command::CancelOrders { command, ids } => format!("c{command}:{}", ids.join(",")),
                Command::AmendOrder { command, id, .. } => format!("a{command}:{id}"),
                Command::CancelSymbolOrders { command, symbol } => format!("s{command}:{symbol}"),
                command => format!("{command:?}"),
            })
            .collect()
    }

    /// The commands that ended since the last look, with their outcome.
    #[cfg(feature = "cancel-split")]
    fn ended(engine: &mut Engine<StreamVenue>) -> Vec<(CommandId, String)> {
        let actions: Vec<_> = engine.drain_actions().collect();
        (actions.into_iter())
            .filter_map(|action| match action {
                Action::Notice(Notice::CommandDone { command, .. }) => {
                    Some((command, "done".into()))
                }
                Action::Notice(Notice::CommandFailed { command, error }) => {
                    let outcome = error
                        .outcome
                        .map_or("partial".into(), |own| format!("{own:?}"));
                    Some((command, outcome))
                }
                _ => None,
            })
            .collect()
    }

    #[cfg(feature = "cancel-split")]
    fn answer(engine: &mut Engine<StreamVenue>, command: CommandId, how: &str) {
        let text = format!("complete:{command}:{how}");
        let socket = SocketId(1);
        engine.handle(
            1.,
            Event::WsMessage {
                socket,
                text: &text,
            },
        );
    }

    #[cfg(feature = "cancel-split")]
    fn with_orders(ids: &[&str]) -> Engine<StreamVenue> {
        let mut engine = frame_engine();
        let row = |id: &&str| {
            serde_json::from_value(serde_json::json!({
                "id": id, "status": "open", "symbol": "A", "type": "limit", "side": "buy",
                "price": 90, "amount": 1, "filled": 0, "remaining": 1, "reduceOnly": false,
                "lastUpdate": 0
            }))
            .unwrap()
        };
        engine.store.set_orders(ids.iter().map(row).collect());
        engine
    }

    #[cfg(feature = "cancel-split")]
    fn cancel(engine: &mut Engine<StreamVenue>, command: CommandId, ids: &[&str]) {
        let ids = ids.iter().map(|id| (*id).to_owned()).collect();
        engine.handle(0., Event::Command(Command::CancelOrders { command, ids }));
    }

    #[cfg(feature = "cancel-split")]
    fn cancel_all(engine: &mut Engine<StreamVenue>, command: CommandId) {
        let symbol = "A".into();
        engine.handle(
            0.,
            Event::Command(Command::CancelSymbolOrders { command, symbol }),
        );
    }

    #[cfg(feature = "cancel-split")]
    fn amend(engine: &mut Engine<StreamVenue>, command: CommandId, id: &str) {
        let amend = Command::AmendOrder {
            command,
            id: id.into(),
            price: Some(91.),
            amount: None,
        };
        engine.handle(0., Event::Command(amend));
    }

    /// Places one order on A, given its fields but the size.
    #[cfg(feature = "cancel-split")]
    fn place(engine: &mut Engine<StreamVenue>, command: CommandId, fields: &str) {
        let order = format!(r#"{{"symbol":"A","price":80,"amount":1,{fields}}}"#);
        let orders = vec![serde_json::from_str(&order).unwrap()];
        engine.handle(0., Event::Command(Command::PlaceOrders { command, orders }));
    }

    /// The venue lists this order as cancelled.
    #[cfg(feature = "cancel-split")]
    fn end_row(engine: &mut Engine<StreamVenue>, id: &str) {
        engine.store.update_order(id, |row| {
            row.status = crate::model::OrderStatus::Canceled;
        });
    }

    /// The venue lists an order like `place`'s.
    #[cfg(feature = "cancel-split")]
    fn list(engine: &mut Engine<StreamVenue>, id: &str, fields: &str) {
        let mut row = String::from(
            r#"{"status":"open","symbol":"A","price":80,"amount":1,"filled":0,"remaining":1,"lastUpdate":0"#,
        );
        if !fields.contains("reduceOnly") {
            row.push_str(r#","reduceOnly":false"#);
        }
        row.push_str(&format!(r#","id":"{id}",{fields}}}"#));
        engine
            .store
            .upsert_order(serde_json::from_str(&row).unwrap());
    }

    /// TEAL-1426: the free orders go out at once, the coin-wide cancel once the busy one has
    /// answered, and the caller hears one end.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_all_goes_out_beside_a_cancel_or_an_edit() {
        // How the other command ends, and then the cancel-all.
        for (edit, how, end) in [
            (false, "ok", "done"),
            (false, "error", "done"),
            (false, "unknown", "done"),
            (true, "now 1", "done"),
            (true, "now 4", "done"),
            (true, "refused", "done"),
            (true, "ok", "Unknown"),
            (true, "unknown", "Unknown"),
        ] {
            let case = format!("edit {edit}, {how}");
            let mut engine = with_orders(&["1", "2", "3"]);
            if edit {
                amend(&mut engine, 1, "1");
            } else {
                cancel(&mut engine, 1, &["1"]);
            }
            sent(&mut engine);
            cancel_all(&mut engine, 2);
            assert_eq!(sent(&mut engine), ["c2:2,3"], "{case}");
            answer(&mut engine, 2, "ok");
            assert!(ended(&mut engine).is_empty(), "{case}: it still waits");
            assert!(sent(&mut engine).is_empty(), "{case}");
            if how == "now 4" {
                end_row(&mut engine, "1");
            }
            answer(&mut engine, 1, how);
            assert_eq!(ended(&mut engine)[0].0, 1, "{case}");
            // The venue's cancel-all would miss an order whose new ID is not listed yet.
            let last = if how == "now 4" { "c2:4" } else { "s2:A" };
            assert_eq!(sent(&mut engine), [last], "{case}");
            answer(&mut engine, 2, "ok");
            assert_eq!(ended(&mut engine), [(2, end.to_owned())], "{case}");
            // Nothing is left behind: the next one goes straight out.
            cancel(&mut engine, 3, &["2"]);
            assert_eq!(sent(&mut engine), ["c3:2"], "{case}");
        }
    }

    /// A stop or closing order placed while cancel-all waits stays, and the caller hears it; an
    /// opening one goes, by its ID.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_all_leaves_a_stop_placed_while_it_waits() {
        for before in ["edit", "cancel", "place"] {
            for (new, end, last) in [
                (
                    r#""type":"stop_market","side":"sell","reduceOnly":true"#,
                    "partial",
                    "",
                ),
                (
                    r#""type":"limit","side":"sell","reduceOnly":true"#,
                    "partial",
                    "",
                ),
                (r#""type":"limit","side":"buy""#, "done", "9"),
            ] {
                let case = format!("{before}, {new}");
                let mut engine = with_orders(&["1", "2"]);
                match before {
                    "edit" => amend(&mut engine, 1, "1"),
                    "cancel" => cancel(&mut engine, 1, &["1"]),
                    _ => engine.handle(0., Event::Command(held_place(1, "A"))),
                }
                cancel_all(&mut engine, 2);
                answer(&mut engine, 2, "ok");
                place(&mut engine, 3, new);
                sent(&mut engine);
                list(&mut engine, "9", new);
                answer(&mut engine, 3, "now 9");
                let own = if before == "place" {
                    "refused"
                } else {
                    "now 1"
                };
                answer(&mut engine, 1, own);
                let mut all = ended(&mut engine);
                // Order 1 was changed, so nobody has cancelled it yet; order 2 is gone.
                let left: Vec<&str> = [if before == "edit" { "1" } else { "" }, last]
                    .into_iter()
                    .filter(|id| !id.is_empty())
                    .collect();
                let asked = sent(&mut engine);
                if left.is_empty() {
                    assert!(asked.is_empty(), "{case}: {asked:?}");
                } else {
                    assert_eq!(asked, [format!("c2:{}", left.join(","))], "{case}");
                    assert_eq!(all.len(), 2, "{case}");
                    answer(&mut engine, 2, "ok");
                    all.extend(ended(&mut engine));
                }
                assert_eq!(all.last(), Some(&(2, end.to_owned())), "{case}");
            }
        }
    }

    /// What an answer confirmed isn't asked for again, though its row still says open.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_all_does_not_ask_again_for_what_it_cancelled() {
        let mut engine = with_orders(&["1", "2"]);
        amend(&mut engine, 1, "1");
        cancel_all(&mut engine, 2);
        answer(&mut engine, 2, "ok");
        // Something new, so the rest goes by ID.
        place(&mut engine, 3, r#""type":"limit","side":"buy""#);
        answer(&mut engine, 3, "now 9");
        sent(&mut engine);
        answer(&mut engine, 1, "now 1");
        ended(&mut engine);
        assert_eq!(
            sent(&mut engine),
            ["c2:1,9"],
            "9 may still have to be listed"
        );
        answer(&mut engine, 2, "ok");
        assert_eq!(ended(&mut engine), [(2, "done".into())]);
    }

    /// The same for what a placement under way at the start turns out to be, and for a row
    /// somebody else placed.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_all_tells_an_opening_order_from_a_stop_that_arrives() {
        let stop = r#""type":"stop_market","side":"sell","reduceOnly":true"#;
        let entry = r#""type":"limit","side":"buy""#;
        for own in [true, false] {
            for (new, end) in [(stop, "partial"), (entry, "done")] {
                let mut engine = with_orders(&["1"]);
                if own {
                    place(&mut engine, 1, new);
                } else {
                    amend(&mut engine, 1, "1");
                }
                cancel_all(&mut engine, 2);
                if own {
                    // Order 1 was free.
                    answer(&mut engine, 2, "ok");
                }
                list(&mut engine, "9", new);
                answer(&mut engine, 1, if own { "now 9" } else { "now 1" });
                let mut all = ended(&mut engine);
                let last = sent(&mut engine).pop().unwrap();
                match (own, end) {
                    // Nothing else came, and the coin's own cancel takes the entry too.
                    (true, "done") => assert_eq!(last, "s2:A"),
                    (_, "done") => assert_eq!(last, "c2:1,9"),
                    // Order 1 went with the first request, and the stop stays.
                    (true, _) => assert_eq!(all.len(), 2),
                    _ => assert_eq!(last, "c2:1"),
                }
                if all.len() < 2 {
                    answer(&mut engine, 2, "ok");
                    all.extend(ended(&mut engine));
                }
                assert_eq!(all[1], (2, end.to_owned()), "own {own}, {new}");
            }
        }
    }

    /// One that starts while cancel-all waits counts too.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_all_counts_what_starts_while_it_waits() {
        for (how, end) in [("unknown", "Unknown"), ("now 7", "done")] {
            let mut engine = with_orders(&["1", "2"]);
            cancel(&mut engine, 1, &["1", "2"]);
            cancel_all(&mut engine, 2);
            // Another order arrives and is changed meanwhile.
            list(&mut engine, "6", r#""type":"limit","side":"buy""#);
            amend(&mut engine, 3, "6");
            answer(&mut engine, 3, how);
            if how == "now 7" {
                end_row(&mut engine, "6");
            }
            sent(&mut engine);
            // Refused, so they are still to be cancelled.
            answer(&mut engine, 1, "refused");
            ended(&mut engine);
            let last = sent(&mut engine);
            let own = if how == "now 7" { "7" } else { "6" };
            // The one that cancel stopped at goes last.
            assert_eq!(last, [format!("c2:2,{own},1")], "{how}");
            answer(&mut engine, 2, "ok");
            assert_eq!(ended(&mut engine), [(2, end.to_owned())], "{how}");
        }
        // A placement of its own without an answer may still open an order.
        let mut engine = with_orders(&["1"]);
        cancel(&mut engine, 1, &["1"]);
        cancel_all(&mut engine, 2);
        place(&mut engine, 3, r#""type":"limit","side":"buy""#);
        answer(&mut engine, 1, "ok");
        assert_eq!(ended(&mut engine)[1], (2, "Unknown".to_owned()));
        assert_eq!(sent(&mut engine).len(), 2, "order 1 is asked for once");
    }

    /// Everything at once: a cancelled order, an answered and an unanswered edit, an order being
    /// placed and a free one.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_all_beside_everything_ends_once_and_by_the_worst() {
        for (lost, end) in [("unknown", "Unknown"), ("now 3", "done")] {
            let mut engine = with_orders(&["1", "2", "3", "4"]);
            cancel(&mut engine, 1, &["1"]);
            amend(&mut engine, 2, "2");
            amend(&mut engine, 3, "3");
            engine.handle(0., Event::Command(held_place(4, "A")));
            sent(&mut engine);
            cancel_all(&mut engine, 5);
            assert_eq!(sent(&mut engine), ["c5:4"]);
            end_row(&mut engine, "2");
            for (command, how) in [(5, "ok"), (1, "ok"), (2, "now 8"), (3, lost)] {
                answer(&mut engine, command, how);
                ended(&mut engine);
                assert!(sent(&mut engine).is_empty(), "{command} is not the last");
            }
            answer(&mut engine, 4, "now 9");
            assert_eq!(ended(&mut engine), [(4, "done".to_owned())]);
            assert_eq!(sent(&mut engine), ["c5:8,3,9"]);
            answer(&mut engine, 5, "ok");
            assert_eq!(ended(&mut engine), [(5, end.to_owned())]);
        }
    }

    /// Where a venue does not lock its orders, the cancel-all itself goes first, and what a
    /// command under way leaves after it goes by ID. Beside a stop still being placed, which it
    /// could catch, it goes by ID from the start.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn an_unlocked_cancel_all_goes_first_and_then_cancels_what_arrived() {
        let entry = r#""type":"limit","side":"buy""#;
        let stop = r#""type":"stop_market","side":"sell","reduceOnly":true"#;
        for (new, how, then, end) in [
            (entry, "now 9", Some("c2:9"), "done"),
            (stop, "now 9", None, "partial"),
            (entry, "refused", None, "done"),
            (entry, "unknown", None, "Unknown"),
        ] {
            let mut engine = with_orders(&["1"]);
            engine.venue.scoped = false;
            place(&mut engine, 1, new);
            sent(&mut engine);
            cancel_all(&mut engine, 2);
            let first = if new == stop { "c2:1" } else { "s2:A" };
            assert_eq!(sent(&mut engine), [first]);
            answer(&mut engine, 2, "ok");
            assert!(ended(&mut engine).is_empty(), "{how}");
            answer(&mut engine, 1, how);
            let mut all = ended(&mut engine);
            assert_eq!(sent(&mut engine), Vec::from_iter(then), "{new}, {how}");
            if then.is_some() {
                answer(&mut engine, 2, "ok");
                all.extend(ended(&mut engine));
            }
            assert_eq!(all[1], (2, end.to_owned()), "{new}, {how}");
        }
    }

    /// A batch on two coins names its orders, not their coins. A cancel-all of one coin asks only for
    /// an order whose row shows that coin.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_all_leaves_an_order_on_another_coin_alone() {
        let batch = |command| {
            let order = |symbol: &str| serde_json::json!({"symbol": symbol, "type": "limit", "side": "buy", "price": 80, "amount": 1});
            Event::Command(Command::PlaceOrders {
                command,
                orders: serde_json::from_value(serde_json::json!([order("A"), order("B")]))
                    .unwrap(),
            })
        };
        let entry = r#""type":"limit","side":"buy""#;
        for (before, listed, last, end) in [
            // This venue's request for the whole coin misses an order without a row.
            (true, false, Some("s2:A"), "Unknown"),
            (true, true, Some("s2:A"), "done"),
            (false, false, None, "Unknown"),
            (false, true, Some("c2:8"), "done"),
        ] {
            let case = format!("before {before}, listed {listed}");
            let mut engine = with_orders(&["1"]);
            if before {
                engine.handle(0., batch(3));
            } else {
                amend(&mut engine, 1, "1");
            }
            cancel_all(&mut engine, 2);
            if !before {
                engine.handle(0., batch(3));
            }
            sent(&mut engine);
            if before {
                answer(&mut engine, 2, "ok");
            }
            if listed {
                list(&mut engine, "8", entry);
                let mut other = engine.store.order("8").unwrap().clone();
                other.id = "9".into();
                other.symbol = "B".into();
                engine.store.upsert_order(other);
            }
            answer(&mut engine, 3, r#"["8","9"]"#);
            end_row(&mut engine, "1");
            if !before {
                answer(&mut engine, 1, "refused");
            }
            let mut ends = ended(&mut engine);
            let asked = sent(&mut engine);
            assert_eq!(asked, Vec::from_iter(last.map(str::to_owned)), "{case}");
            if last.is_some() {
                answer(&mut engine, 2, "ok");
                ends.extend(ended(&mut engine));
            }
            assert_eq!(ends.last(), Some(&(2, end.into())), "{case}");
        }
    }

    /// An order whose row arrives while the last request is out was not in it, so it is cancelled by ID
    /// before the whole is done.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_all_asks_for_an_order_whose_row_arrives_during_its_last_request() {
        for over in [false, true] {
            let mut engine = with_orders(&["1"]);
            let order = |symbol: &str| serde_json::json!({"symbol": symbol, "type": "limit", "side": "buy", "price": 80, "amount": 1});
            let orders = serde_json::json!([order("A"), order("B")]);
            engine.handle(
                0.,
                Event::Command(Command::PlaceOrders {
                    command: 1,
                    orders: serde_json::from_value(orders).unwrap(),
                }),
            );
            cancel_all(&mut engine, 2);
            answer(&mut engine, 2, "ok");
            answer(&mut engine, 1, r#"["8","9"]"#);
            assert_eq!(ended(&mut engine), [(1, "done".into())]);
            assert_eq!(sent(&mut engine).last().unwrap(), "s2:A");
            list(&mut engine, "8", r#""type":"limit","side":"buy""#);
            let mut other = engine.store.order("8").unwrap().clone();
            other.id = "9".into();
            other.symbol = "B".into();
            engine.store.upsert_order(other);
            if over {
                end_row(&mut engine, "8");
            }
            answer(&mut engine, 2, "ok");
            if !over {
                assert!(ended(&mut engine).is_empty(), "8 may still be open");
                assert_eq!(sent(&mut engine), ["c2:8"]);
                answer(&mut engine, 2, "ok");
            }
            assert_eq!(ended(&mut engine), [(2, "done".into())], "over {over}");
            assert!(sent(&mut engine).is_empty());
        }
    }

    /// A batch of an entry and a stop names both IDs, not which is which. Only a row tells: the entry is
    /// cancelled, the stop stays, and until then neither is told as either.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_all_tells_the_entry_from_the_stop_of_one_batch_by_their_rows() {
        let entry = r#""type":"limit","side":"buy""#;
        let stop = r#""type":"stop_market","side":"sell","reduceOnly":true"#;
        for listed in [true, false] {
            let mut engine = with_orders(&["1"]);
            let order = |fields: &str| -> crate::model::PlaceOrderOpts {
                serde_json::from_str(&format!(
                    r#"{{"symbol":"A","price":80,"amount":1,{fields}}}"#
                ))
                .unwrap()
            };
            amend(&mut engine, 1, "1");
            engine.handle(
                0.,
                Event::Command(Command::PlaceOrders {
                    command: 3,
                    orders: vec![order(entry), order(stop)],
                }),
            );
            cancel_all(&mut engine, 2);
            answer(&mut engine, 3, r#"["8","9"]"#);
            if listed {
                list(&mut engine, "8", entry);
                list(&mut engine, "9", stop);
            }
            sent(&mut engine);
            answer(&mut engine, 1, "now 1");
            ended(&mut engine);
            let last = if listed { "c2:1,8" } else { "c2:1" };
            assert_eq!(sent(&mut engine), [last]);
            answer(&mut engine, 2, "ok");
            let end = if listed { "partial" } else { "Unknown" };
            assert_eq!(ended(&mut engine).last(), Some(&(2, end.into())));
        }
    }

    /// It ends well only once a row, or a complete list, speaks for every order it may reach.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_all_wants_proof_for_every_order() {
        let entry = r#""type":"limit","side":"buy""#;
        let stop = r#""type":"stop_market","side":"sell","reduceOnly":true"#;
        // The rows that arrive, a complete list read since, the last request and the end.
        for (rows, listed, last, end) in [
            (vec![("9", stop)], false, None, "Unknown"),
            (vec![("8", entry)], false, Some("c2:8"), "Unknown"),
            (vec![], false, None, "Unknown"),
            (
                vec![("8", entry), ("9", stop)],
                true,
                Some("c2:8"),
                "partial",
            ),
            (vec![], true, Some("s2:A"), "done"),
        ] {
            let case = format!("{rows:?}, listed {listed}");
            let mut engine = with_orders(&["1"]);
            let order = |fields: &str| -> crate::model::PlaceOrderOpts {
                serde_json::from_str(&format!(
                    r#"{{"symbol":"A","price":80,"amount":1,{fields}}}"#
                ))
                .unwrap()
            };
            engine.handle(
                0.,
                Event::Command(Command::PlaceOrders {
                    command: 1,
                    orders: vec![order(entry), order(stop)],
                }),
            );
            cancel_all(&mut engine, 2);
            answer(&mut engine, 2, "ok");
            end_row(&mut engine, "1");
            for (id, fields) in rows {
                list(&mut engine, id, fields);
            }
            if listed {
                let core = &mut engine.io.core;
                (core.cancel_splits).accepted(1, || core.order_locks.advance());
                let after = core.order_locks.token();
                core.order_locks.reconciled(Some("A"), after);
            }
            sent(&mut engine);
            answer(&mut engine, 1, "ok");
            let mut all = ended(&mut engine);
            assert_eq!(
                sent(&mut engine),
                Vec::from_iter(last.map(str::to_owned)),
                "{case}"
            );
            if last.is_some() {
                answer(&mut engine, 2, "ok");
                all.extend(ended(&mut engine));
            }
            assert_eq!(all.last(), Some(&(2, end.to_owned())), "{case}");
        }
    }

    /// The answer of an order may come before its row. A cancel-all then cancels it by its ID, beside
    /// a stop that is still being placed, and ends well only once the exchange said how it stands.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn cancel_all_says_when_an_accepted_order_is_still_being_confirmed() {
        let stop = r#""type":"stop_market","side":"sell","reduceOnly":true"#;
        let limit = r#""type":"limit","side":"buy""#;
        let market = r#""type":"market","side":"buy""#;
        let fast = r#""type":"limit","side":"buy","timeInForce":"ImmediateOrCancel""#;
        // The order, what is known of it when the cancel-all begins, the answer to its cancel, the end.
        for (order, known, how, end) in [
            (limit, "nothing", Some("ok"), "partial"),
            (limit, "nothing", Some("filled 8"), "partial"),
            (limit, "nothing", Some("unknown"), "Unknown"),
            (limit, "nothing", Some("unsent"), "Unknown"),
            (limit, "its end", None, "partial"),
            (limit, "a later list", None, "partial"),
            (limit, "an earlier list", Some("ok"), "partial"),
            (limit, "its cancel", None, "partial"),
            (limit, "nothing for an hour", Some("ok"), "partial"),
            (limit, "a row of its stop", Some("ok"), "partial"),
            (market, "nothing", None, "partial"),
            (fast, "nothing", None, "partial"),
        ] {
            if how == Some("filled 8") && !cfg!(feature = "gone-orders") {
                continue;
            }
            let case = format!("{order}, {known}, {how:?}");
            let mut engine = with_orders(&["1"]);
            // Only a venue that locks its orders notes which ones a cancel named.
            engine.venue.scoped = known == "its cancel";
            let early = engine.io.core.order_locks.token();
            place(&mut engine, 1, order);
            let core = &mut engine.io.core;
            (core.cancel_splits).accepted(1, || core.order_locks.advance());
            answer(&mut engine, 1, "now 8");
            let locks = &mut engine.io.core.order_locks;
            let later = locks.token();
            match known {
                "a later list" => locks.reconciled(Some("A"), later),
                "an earlier list" => locks.reconciled(Some("A"), early),
                "its end" => {
                    list(&mut engine, "8", order);
                    end_row(&mut engine, "8");
                }
                "a row of its stop" => {
                    list(&mut engine, "7", stop);
                    engine
                        .store
                        .update_order("7", |row| row.parent_id = Some("8".into()));
                }
                "its cancel" => {
                    cancel(&mut engine, 5, &["8"]);
                    answer(&mut engine, 5, "ok");
                }
                _ => {}
            }
            place(&mut engine, 2, stop);
            let at = if known == "nothing for an hour" {
                3_600_000.
            } else {
                2.
            };
            let (command, symbol) = (3, "A".into());
            engine.handle(
                at,
                Event::Command(Command::CancelSymbolOrders { command, symbol }),
            );
            answer(&mut engine, 3, "ok");
            answer(&mut engine, 2, "now 9");
            list(&mut engine, "9", stop);
            let mut all = ended(&mut engine);
            let last = sent(&mut engine).pop().unwrap();
            assert_eq!(last, if how.is_some() { "c3:8" } else { "c3:1" }, "{case}");
            for _ in 0..2 {
                if let Some(how) = how.filter(|_| !all.iter().any(|own| own.0 == 3)) {
                    answer(&mut engine, 3, how);
                    all.extend(ended(&mut engine));
                }
            }
            assert_eq!(all.last(), Some(&(3, end.to_owned())), "{case}");
            assert!(engine.store.order("9").is_some());
        }
    }

    /// What makes a cancel-all end Unknown is in the list of coins to check, before it and after.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn the_coin_of_an_accepted_order_without_a_row_is_listed_as_unconfirmed() {
        let limit = r#""type":"limit","side":"buy""#;
        let coin = |name: &str| Some(vec![(name.to_owned(), None)]);
        // What the exchange says of the order next, and whether the coin is still listed then.
        for (known, still) in [
            ("nothing", true),
            ("its row", false),
            ("its fill at once", false),
            ("an earlier list", true),
            ("a later list", false),
        ] {
            let mut engine = with_orders(&["1"]);
            assert_eq!(engine.unconfirmed_orders(), Some(vec![]));
            let early = engine.io.core.order_locks.token();
            place(&mut engine, 1, limit);
            let core = &mut engine.io.core;
            (core.cancel_splits).accepted(1, || core.order_locks.advance());
            answer(&mut engine, 1, "now 8");
            ended(&mut engine);
            assert_eq!(engine.unconfirmed_orders(), coin("A"), "{known}");
            let locks = &mut engine.io.core.order_locks;
            let later = locks.token();
            match known {
                "its row" => list(&mut engine, "8", limit),
                "its fill at once" => {
                    list(&mut engine, "8", limit);
                    engine.store.update_order("8", |row| {
                        row.status = crate::model::OrderStatus::Closed;
                    });
                }
                "an earlier list" => locks.reconciled(Some("A"), early),
                "a later list" => locks.reconciled(Some("A"), later),
                _ => {}
            }
            let listed = if still { coin("A") } else { Some(vec![]) };
            assert_eq!(engine.unconfirmed_orders(), listed, "{known}");
        }
    }

    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_all_that_ends_unknown_leaves_its_coin_listed_until_a_newer_list() {
        let limit = r#""type":"limit","side":"buy""#;
        let mut engine = with_orders(&["1"]);
        place(&mut engine, 1, limit);
        let core = &mut engine.io.core;
        (core.cancel_splits).accepted(1, || core.order_locks.advance());
        answer(&mut engine, 1, "now 8");
        place(
            &mut engine,
            2,
            r#""type":"stop_market","side":"sell","reduceOnly":true"#,
        );
        cancel_all(&mut engine, 3);
        answer(&mut engine, 3, "ok");
        answer(&mut engine, 2, "refused");
        let mut all = ended(&mut engine);
        while !all.iter().any(|own| own.0 == 3) {
            answer(&mut engine, 3, "unknown");
            all.extend(ended(&mut engine));
        }
        assert_eq!(all.last(), Some(&(3, "Unknown".to_owned())));
        // Even once the order itself is known to have ended.
        list(&mut engine, "8", limit);
        end_row(&mut engine, "8");
        let coin = Some(vec![("A".to_owned(), None)]);
        assert_eq!(engine.unconfirmed_orders(), coin);
        let locks = &mut engine.io.core.order_locks;
        let newer = locks.token();
        locks.reconciled(Some("A"), newer - 1);
        assert_eq!(engine.unconfirmed_orders(), coin, "asked for too early");
        engine.io.core.order_locks.reconciled(Some("A"), newer);
        assert_eq!(engine.unconfirmed_orders(), Some(vec![]));
    }

    /// The same for the ID an edit gave: its old row may still be listed, and is not asked for.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn cancel_all_cancels_an_edited_order_under_its_new_id() {
        let stop = r#""type":"stop_market","side":"sell","reduceOnly":true"#;
        for replaced in [true, false] {
            let mut engine = with_orders(&["1", "2"]);
            engine.venue.scoped = false;
            amend(&mut engine, 1, "1");
            answer(&mut engine, 1, "now 8");
            place(&mut engine, 2, stop);
            cancel_all(&mut engine, 3);
            assert_eq!(sent(&mut engine).last().unwrap(), "c3:2");
            answer(&mut engine, 3, "ok");
            answer(&mut engine, 2, "refused");
            ended(&mut engine);
            assert_eq!(sent(&mut engine), ["c3:8"]);
            if replaced {
                end_row(&mut engine, "1");
            }
            answer(&mut engine, 3, "ok");
            let end = if replaced { "done" } else { "Unknown" };
            assert_eq!(ended(&mut engine), [(3, end.into())]);
        }
    }

    /// An answer may name a batch's orders in any order, so any of them may be the one that rests.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn cancel_all_asks_for_every_order_of_a_mixed_batch() {
        for (ids, asked) in [
            (r#"["8","9"]"#, "c2:8,9"),
            (r#"["quick","slow"]"#, "c2:slow"),
        ] {
            let mut engine = with_orders(&["1"]);
            let orders = serde_json::json!([
                {"symbol": "A", "type": "limit", "side": "buy", "price": 80, "amount": 1,
                    "clientOrderId": "slow"},
                {"symbol": "A", "type": "market", "side": "buy", "amount": 2,
                    "clientOrderId": "quick"}
            ]);
            let orders = serde_json::from_value(orders).unwrap();
            engine.handle(
                0.,
                Event::Command(Command::PlaceOrders { command: 1, orders }),
            );
            answer(&mut engine, 1, ids);
            cancel_all(&mut engine, 2);
            answer(&mut engine, 2, "ok");
            ended(&mut engine);
            assert_eq!(sent(&mut engine).last().unwrap(), asked);
            answer(&mut engine, 2, "ok");
            assert_eq!(ended(&mut engine), [(2, "done".into())]);
        }
    }

    /// An order that was listed and then filled, or was cancelled elsewhere, is no longer asked for,
    /// also where the exchange does not report its end. Hosts take the actions after every event.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn cancel_all_does_not_ask_for_an_order_that_was_listed_and_ended() {
        use crate::model::OrderStatus;
        let limit = r#""type":"limit","side":"buy""#;
        let stop = r#""type":"stop_market","side":"sell","reduceOnly":true"#;
        let event = |engine: &mut Engine<StreamVenue>| {
            let (socket, text) = (SocketId(1), "x");
            engine.handle(1., Event::WsMessage { socket, text });
            ended(engine);
        };
        for end in [Some(OrderStatus::Closed), Some(OrderStatus::Canceled), None] {
            // Alone, or beside a stop that is still being placed, so by ID.
            for beside in [false, true] {
                let case = format!("{end:?}, beside {beside}");
                let mut engine = with_orders(&["1"]);
                engine.venue.scoped = false;
                place(&mut engine, 1, limit);
                answer(&mut engine, 1, "now 8");
                event(&mut engine);
                list(&mut engine, "8", limit);
                event(&mut engine);
                match end {
                    Some(status) => {
                        engine.store.update_order("8", |row| row.status = status);
                    }
                    None => engine.store.remove_orders(&["8"]),
                }
                event(&mut engine);
                engine.store.remove_orders(&["8"]);
                event(&mut engine);
                if beside {
                    place(&mut engine, 3, stop);
                }
                sent(&mut engine);
                cancel_all(&mut engine, 2);
                let first = if beside { "c2:1" } else { "s2:A" };
                assert_eq!(sent(&mut engine), [first], "{case}");
                answer(&mut engine, 2, "ok");
                if beside {
                    // Nothing is left to spare, so the coin's own request goes last.
                    answer(&mut engine, 3, "refused");
                    ended(&mut engine);
                    assert_eq!(sent(&mut engine), ["s2:A"], "{case}");
                    answer(&mut engine, 2, "ok");
                }
                assert_eq!(ended(&mut engine), [(2, "done".into())], "{case}");
                assert!(sent(&mut engine).is_empty(), "{case}");
            }
        }
    }

    /// The exchange may say that an order ended before or after it answers for it, or while the
    /// cancel-all runs. A removed row alone says nothing of the kind.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn cancel_all_does_not_ask_for_an_order_the_exchange_ended() {
        let limit = r#""type":"limit","side":"buy""#;
        let say = |engine: &mut Engine<StreamVenue>, text: &str| {
            let socket = SocketId(1);
            engine.handle(1., Event::WsMessage { socket, text });
        };
        for (told, asked) in [
            ("before", false),
            ("after", false),
            ("meanwhile", false),
            ("beside", false),
            ("another", true),
            ("removed", true),
            ("a list dropped its row", true),
        ] {
            let mut engine = with_orders(&["1"]);
            engine.venue.scoped = false;
            place(&mut engine, 1, limit);
            match told {
                "before" => say(&mut engine, "ended:8"),
                "beside" => {
                    cancel_all(&mut engine, 2);
                    say(&mut engine, "ended:8");
                }
                _ => {}
            }
            answer(&mut engine, 1, "now 8");
            match told {
                "after" => say(&mut engine, "ended:8"),
                "another" => say(&mut engine, "ended:7"),
                "removed" => {
                    engine.store.remove_orders(&["8"]);
                    say(&mut engine, "x");
                }
                "a list dropped its row" => {
                    let rows = engine.store.orders().to_vec();
                    list(&mut engine, "8", limit);
                    say(&mut engine, "x");
                    engine.store.set_orders(rows);
                    say(&mut engine, "x");
                }
                _ => {}
            }
            if told != "beside" {
                cancel_all(&mut engine, 2);
            }
            if told == "meanwhile" {
                say(&mut engine, "ended:8");
            }
            answer(&mut engine, 2, "ok");
            let mut all = ended(&mut engine);
            let last = sent(&mut engine).pop().unwrap();
            assert_eq!(last, if asked { "c2:8" } else { "s2:A" }, "{told}");
            if asked {
                answer(&mut engine, 2, "ok");
                all.extend(ended(&mut engine));
            }
            assert_eq!(all.last(), Some(&(2, "done".into())), "{told}");
        }
    }

    /// The same with nothing else under way, where the exchange builds that request from its rows.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn cancel_all_alone_also_cancels_an_accepted_order_without_a_row() {
        let limit = r#""type":"limit","side":"buy""#;
        // Whether part of it filled, and the answer to the order's own cancel.
        for (filled, how, end) in [
            (false, "ok", "done"),
            (false, "filled 8", "done"),
            (false, "unknown", "Unknown"),
            (false, "unsent", "Unknown"),
            // A fill may be in coins, more of them than the order has contracts.
            (true, "ok", "done"),
        ] {
            if how == "filled 8" && !cfg!(feature = "gone-orders") {
                continue;
            }
            for scoped in [true, false] {
                let case = format!("{filled}, {how}, scoped {scoped}");
                let mut engine = with_orders(&["1"]);
                engine.venue.scoped = scoped;
                let mut own = market("A");
                own.contract_size = Some(10.);
                engine.store.set_markets(vec![own]);
                place(&mut engine, 1, limit);
                answer(&mut engine, 1, "now 8");
                if filled {
                    let mut cx = Cx {
                        now: 1.,
                        store: &mut engine.store,
                        io: &mut engine.io,
                    };
                    cx.fill(Fill {
                        id: None,
                        order_id: "8".into(),
                        symbol: "A".into(),
                        side: OrderSide::Buy,
                        price: 80.,
                        amount: 4.,
                    });
                }
                ended(&mut engine);
                sent(&mut engine);
                cancel_all(&mut engine, 2);
                assert_eq!(sent(&mut engine), ["s2:A"], "{case}");
                answer(&mut engine, 2, "ok");
                assert!(ended(&mut engine).is_empty(), "{case}");
                assert_eq!(sent(&mut engine), ["c2:8"], "{case}");
                answer(&mut engine, 2, how);
                assert_eq!(ended(&mut engine), [(2, end.into())], "{case}");
                assert!(sent(&mut engine).is_empty(), "{case}");
            }
        }
        // An exchange that names such an order itself needs no second cancel, unless it may take the
        // row of the order's stop for its own.
        let stop = r#""type":"stop_market","side":"sell","reduceOnly":true"#;
        for leg in [false, true] {
            let mut engine = with_orders(&["1"]);
            engine.venue.names_accepted = true;
            place(&mut engine, 1, limit);
            answer(&mut engine, 1, "now 8");
            if leg {
                list(&mut engine, "7", stop);
                engine
                    .store
                    .update_order("7", |row| row.parent_id = Some("8".into()));
            }
            cancel_all(&mut engine, 2);
            answer(&mut engine, 2, "ok");
            ended(&mut engine);
            let last = if leg { "c2:8" } else { "s2:A" };
            assert_eq!(sent(&mut engine).last().unwrap(), last);
        }
    }

    /// An exchange may answer with our own ID for an order it lists under another one.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn cancel_all_cancels_an_order_named_by_our_own_id() {
        let limit = r#""type":"limit","side":"buy""#;
        let mut engine = with_orders(&["1"]);
        engine.venue.scoped = false;
        place(&mut engine, 1, limit);
        cancel_all(&mut engine, 2);
        answer(&mut engine, 2, "ok");
        list(
            &mut engine,
            "9",
            r#""type":"limit","side":"buy","clientOrderId":"own""#,
        );
        sent(&mut engine);
        answer(&mut engine, 1, "now own");
        assert_eq!(ended(&mut engine), [(1, "done".into())]);
        assert_eq!(sent(&mut engine), ["c2:own"]);
    }

    /// An order of another coin is never named, and one that may be on either coin leaves it open.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn cancel_all_names_no_accepted_order_of_another_coin() {
        let stop = r#""type":"stop_market","side":"sell","reduceOnly":true"#;
        for (ids, last, end) in [
            // By our own ID; or by the exchange's, which may come in any order.
            (r#"["other","own"]"#, "c3:own", "done"),
            (r#"["8","9"]"#, "s3:A", "Unknown"),
        ] {
            let mut engine = with_orders(&["1"]);
            engine.venue.scoped = false;
            let order = |symbol: &str, id: &str| {
                serde_json::json!({"symbol": symbol, "type": "limit", "side": "buy",
                    "price": 80, "amount": 1, "clientOrderId": id})
            };
            let orders = serde_json::json!([order("A", "own"), order("B", "other")]);
            engine.handle(
                0.,
                Event::Command(Command::PlaceOrders {
                    command: 1,
                    orders: serde_json::from_value(orders).unwrap(),
                }),
            );
            answer(&mut engine, 1, ids);
            place(&mut engine, 2, stop);
            cancel_all(&mut engine, 3);
            answer(&mut engine, 3, "ok");
            answer(&mut engine, 2, "refused");
            let mut all = ended(&mut engine);
            assert_eq!(sent(&mut engine).last().unwrap(), last);
            answer(&mut engine, 3, "ok");
            all.extend(ended(&mut engine));
            assert_eq!(all.last(), Some(&(3, end.into())), "{ids}");
        }
    }

    /// An order that starts while the last cancels by ID are on their way counts, whatever its answer.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn cancel_all_counts_an_order_accepted_beside_its_last_cancels() {
        let entry = r#""type":"limit","side":"buy""#;
        for (how, asked, end) in [
            ("now 9", true, "done"),
            ("ok", false, "Unknown"),
            ("refused", false, "done"),
        ] {
            let mut engine = with_orders(&["1"]);
            engine.venue.scoped = false;
            place(
                &mut engine,
                1,
                r#""type":"stop_market","side":"sell","reduceOnly":true"#,
            );
            cancel_all(&mut engine, 2);
            answer(&mut engine, 2, "ok");
            place(&mut engine, 5, entry);
            answer(&mut engine, 5, "refused");
            list(&mut engine, "2", entry);
            answer(&mut engine, 1, "refused");
            ended(&mut engine);
            assert_eq!(sent(&mut engine).last().unwrap(), "c2:2", "{how}");
            place(&mut engine, 3, entry);
            answer(&mut engine, 3, how);
            answer(&mut engine, 2, "ok");
            let mut all = ended(&mut engine);
            assert_eq!(
                sent(&mut engine).contains(&"c2:9".to_owned()),
                asked,
                "{how}"
            );
            if asked {
                answer(&mut engine, 2, "ok");
                all.extend(ended(&mut engine));
            }
            assert_eq!(all.last(), Some(&(2, end.into())), "{how}");
        }
    }

    /// Each stop that was accepted without an ID needs a row of its own.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn cancel_all_counts_every_stop_without_a_name() {
        let stop = r#""type":"stop_market","side":"sell","reduceOnly":true"#;
        for (listed, over, end) in [
            (&["8"][..], false, "Unknown"),
            (&["8"], true, "Unknown"),
            (&["8", "9"], false, "partial"),
        ] {
            let mut engine = with_orders(&["1"]);
            let order: crate::model::PlaceOrderOpts =
                serde_json::from_str(&format!(r#"{{"symbol":"A","price":80,"amount":1,{stop}}}"#))
                    .unwrap();
            let orders = vec![order.clone(), order];
            engine.handle(
                0.,
                Event::Command(Command::PlaceOrders { command: 1, orders }),
            );
            cancel_all(&mut engine, 2);
            answer(&mut engine, 2, "ok");
            end_row(&mut engine, "1");
            for id in listed {
                list(&mut engine, id, stop);
            }
            answer(&mut engine, 1, "ok");
            if over {
                end_row(&mut engine, "8");
            }
            let all = ended(&mut engine);
            assert_eq!(all.last(), Some(&(2, end.to_owned())), "{listed:?}, {over}");
        }
    }

    /// A stop that has a name does not stand for another one that was accepted without.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_named_stop_does_not_hide_one_without_a_name() {
        let stop = r#""type":"stop_market","side":"sell","reduceOnly":true"#;
        let mut engine = with_orders(&["1"]);
        amend(&mut engine, 1, "1");
        cancel_all(&mut engine, 2);
        place(&mut engine, 3, stop);
        place(&mut engine, 4, stop);
        answer(&mut engine, 3, "now 9");
        answer(&mut engine, 4, "ok");
        answer(&mut engine, 1, "now 1");
        ended(&mut engine);
        assert_eq!(sent(&mut engine).last().unwrap(), "c2:1");
        answer(&mut engine, 2, "ok");
        assert_eq!(ended(&mut engine), [(2, "Unknown".into())]);
    }

    /// Nobody knows the symbol of this order, so a cancel of one symbol under way does not answer for
    /// it: it gets a cancel of its own after that.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_of_an_order_on_an_unknown_symbol_goes_out_itself() {
        let mut engine = with_orders(&["1"]);
        cancel_all(&mut engine, 1);
        cancel(&mut engine, 2, &["7"]);
        assert_eq!(sent(&mut engine), ["s1:A"]);
        answer(&mut engine, 1, "ok");
        assert_eq!(ended(&mut engine), [(1, "done".into())]);
        assert_eq!(sent(&mut engine), ["c2:7"]);
        answer(&mut engine, 2, "ok");
        assert_eq!(ended(&mut engine), [(2, "done".into())]);
    }

    /// The same the other way round: each gets the answer to its own request.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_all_beside_a_cancel_on_an_unknown_symbol_keeps_its_own_answer() {
        for (how, own) in [("ok", "done"), ("refused", "Rejected")] {
            let mut engine = with_orders(&["1"]);
            cancel(&mut engine, 1, &["7"]);
            cancel_all(&mut engine, 2);
            assert_eq!(sent(&mut engine), ["c1:7", "c2:1"], "{how}");
            answer(&mut engine, 2, "ok");
            assert!(ended(&mut engine).is_empty(), "{how}");
            answer(&mut engine, 1, how);
            assert_eq!(ended(&mut engine), [(1, own.into())], "{how}");
            assert_eq!(sent(&mut engine), ["s2:A"], "{how}");
            answer(&mut engine, 2, "ok");
            assert_eq!(ended(&mut engine), [(2, "done".into())], "{how}");
        }
    }

    /// The last request had no room, but nothing was left for it: the whole is done, and says so once.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_all_whose_last_request_has_no_room_still_ends() {
        for left in [false, true] {
            let mut engine = with_orders(&["1", "2"]);
            amend(&mut engine, 1, "1");
            cancel_all(&mut engine, 2);
            answer(&mut engine, 2, "ok");
            if !left {
                end_row(&mut engine, "1");
            }
            engine.venue.full = true;
            answer(&mut engine, 1, "now 1");
            let ends: Vec<_> = (ended(&mut engine).into_iter())
                .filter(|own| own.0 == 2)
                .collect();
            let end = if left { "Unknown" } else { "done" };
            assert_eq!(ends, [(2, end.into())], "left {left}");
        }
    }

    /// A stop beside the cancel-all that never had an answer may be there, so no request for the whole
    /// symbol goes out.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_all_beside_a_stop_without_an_answer_spares_it() {
        for scoped in [true, false] {
            let mut engine = with_orders(&["1"]);
            engine.venue.scoped = scoped;
            place(
                &mut engine,
                1,
                r#""type":"stop_market","side":"sell","reduceOnly":true"#,
            );
            cancel_all(&mut engine, 2);
            assert_eq!(sent(&mut engine).last().unwrap(), "c2:1");
            answer(&mut engine, 2, "ok");
            answer(&mut engine, 1, "unknown");
            assert_eq!(ended(&mut engine).last(), Some(&(2, "Unknown".into())));
            assert!(sent(&mut engine).is_empty(), "scoped {scoped}");
        }
    }

    /// A stop placed while the symbol's own cancel-all is on its way may have been taken by it.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_stop_placed_beside_a_symbol_wide_request_is_not_told_as_open() {
        let stop = r#""type":"stop_market","side":"sell","reduceOnly":true"#;
        for (during, over, end) in [
            (true, false, "Unknown"),
            (true, true, "done"),
            (false, false, "partial"),
        ] {
            let mut engine = with_orders(&["1"]);
            engine.venue.scoped = false;
            place(&mut engine, 1, r#""type":"limit","side":"buy""#);
            cancel_all(&mut engine, 2);
            assert_eq!(sent(&mut engine).last().unwrap(), "s2:A");
            if !during {
                answer(&mut engine, 2, "ok");
                sent(&mut engine);
            }
            place(&mut engine, 3, stop);
            answer(&mut engine, 3, "now 9");
            if during {
                answer(&mut engine, 2, "ok");
            }
            list(&mut engine, "9", stop);
            if over {
                end_row(&mut engine, "9");
            }
            answer(&mut engine, 1, "refused");
            let ends = ended(&mut engine);
            assert_eq!(
                ends.last(),
                Some(&(2, end.into())),
                "during {during}, over {over}"
            );
        }
    }

    /// An opening order that arrived beside the last request for the whole symbol may have missed it.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn an_order_opened_beside_the_last_symbol_wide_request_is_cancelled_too() {
        let mut engine = with_orders(&["1"]);
        engine.venue.scoped = false;
        place(
            &mut engine,
            1,
            r#""type":"stop_market","side":"sell","reduceOnly":true"#,
        );
        cancel_all(&mut engine, 2);
        assert_eq!(sent(&mut engine).last().unwrap(), "c2:1");
        answer(&mut engine, 2, "ok");
        answer(&mut engine, 1, "refused");
        ended(&mut engine);
        assert_eq!(sent(&mut engine), ["s2:A"]);
        place(&mut engine, 3, r#""type":"limit","side":"buy""#);
        answer(&mut engine, 3, "now 9");
        answer(&mut engine, 2, "ok");
        assert_eq!(ended(&mut engine), [(3, "done".into())]);
        assert_eq!(sent(&mut engine).last().unwrap(), "c2:9");
        answer(&mut engine, 2, "ok");
        assert_eq!(ended(&mut engine), [(2, "done".into())]);
    }

    /// The resting orders do not wait for a placement under way.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_all_beside_a_placement_cancels_the_resting_orders_at_once() {
        for (how, end) in [
            ("refused", "done"),
            ("now 9", "done"),
            ("error", "Unknown"),
            ("unknown", "Unknown"),
        ] {
            let case = how;
            let mut engine = with_orders(&["1", "2"]);
            engine.handle(0., Event::Command(held_place(1, "A")));
            sent(&mut engine);
            cancel_all(&mut engine, 2);
            assert_eq!(sent(&mut engine), ["c2:1,2"], "{case}");
            answer(&mut engine, 2, "ok");
            assert!(ended(&mut engine).is_empty(), "{case}");
            assert!(
                sent(&mut engine).is_empty(),
                "{case}: the order is not there"
            );
            answer(&mut engine, 1, how);
            let mut all = ended(&mut engine);
            assert_eq!(sent(&mut engine), ["s2:A"], "{case}");
            answer(&mut engine, 2, "ok");
            all.extend(ended(&mut engine));
            assert_eq!(all.len(), 2, "{case}: {all:?}");
            assert_eq!(all[1], (2, end.to_owned()), "{case}");
            cancel(&mut engine, 3, &["2"]);
            assert_eq!(sent(&mut engine), ["c3:2"], "{case}");
        }
    }

    /// Where the last request is refused or never sent, the free orders are gone by then: the whole
    /// says how many are left, or is done when their rows show them ended.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_all_whose_rest_is_refused_tells_what_is_left() {
        for how in ["unsent", "refused"] {
            for over in [true, false] {
                let mut engine = with_orders(&["1", "2", "3"]);
                amend(&mut engine, 1, "1");
                cancel_all(&mut engine, 2);
                assert_eq!(sent(&mut engine), ["a1:1", "c2:2,3"]);
                answer(&mut engine, 2, "ok");
                answer(&mut engine, 1, "now 1");
                assert_eq!(ended(&mut engine), [(1, "done".into())]);
                assert_eq!(sent(&mut engine), ["s2:A"]);
                if over {
                    end_row(&mut engine, "1");
                }
                answer(&mut engine, 2, how);
                let end = engine.drain_actions().find_map(|action| match action {
                    Action::Notice(Notice::CommandDone { command: 2, .. }) => Some(Ok(())),
                    Action::Notice(Notice::CommandFailed { command: 2, error }) => Some(Err(error)),
                    _ => None,
                });
                let case = format!("{how}, over {over}");
                match end.expect("it ended") {
                    Ok(()) => assert!(over, "{case}"),
                    Err(error) => {
                        assert!(!over, "{case}");
                        assert_eq!(error.outcome, Some(crate::Outcome::Unknown), "{case}");
                        assert_eq!(
                            error.message,
                            "We couldn’t confirm the cancel of your A order, so it may still be open. Check your open orders and fills before trying again."
                        );
                    }
                }
            }
        }
    }

    /// A cancel that began after the cancel-all proves its order cancelled as well.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_all_hears_a_cancel_that_began_after_it() {
        let mut engine = with_orders(&["1", "2"]);
        amend(&mut engine, 1, "1");
        cancel_all(&mut engine, 2);
        answer(&mut engine, 2, "refused");
        cancel(&mut engine, 3, &["2"]);
        answer(&mut engine, 3, "ok");
        // Something new, so the rest goes by ID.
        place(&mut engine, 4, r#""type":"limit","side":"buy""#);
        answer(&mut engine, 4, "now 9");
        assert_eq!(sent(&mut engine)[..3], ["a1:1", "c2:2", "c3:2"]);
        answer(&mut engine, 1, "now 1");
        assert_eq!(ended(&mut engine).len(), 3);
        assert_eq!(sent(&mut engine), ["c2:1,9"]);
        answer(&mut engine, 2, "ok");
        assert_eq!(ended(&mut engine), [(2, "done".into())]);
    }

    /// The proof of a gone order ends one request of a cancel-all, never the whole while an order is
    /// still to be cancelled.
    #[cfg(all(feature = "cancel-split", feature = "gone-orders"))]
    #[test]
    fn a_cancel_all_ends_once_when_an_order_was_already_gone() {
        for how in ["gone 2", "filled 2"] {
            let mut engine = with_orders(&["1", "2"]);
            amend(&mut engine, 1, "1");
            cancel_all(&mut engine, 2);
            assert_eq!(sent(&mut engine), ["a1:1", "c2:2"]);
            answer(&mut engine, 2, how);
            assert!(ended(&mut engine).is_empty(), "{how}");
            answer(&mut engine, 1, "now 1");
            assert_eq!(ended(&mut engine), [(1, "done".into())], "{how}");
            assert_eq!(sent(&mut engine), ["s2:A"], "{how}");
            answer(&mut engine, 2, "ok");
            assert_eq!(ended(&mut engine), [(2, "done".into())], "{how}");
        }
    }

    /// One that a cancel beside it ended counts, when the rest is refused.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_all_refused_after_a_cancel_beside_it_is_not_told_as_refused() {
        let mut engine = with_orders(&["1", "2"]);
        cancel(&mut engine, 1, &["1"]);
        amend(&mut engine, 2, "2");
        cancel_all(&mut engine, 3);
        assert_eq!(sent(&mut engine), ["c1:1", "a2:2"]);
        answer(&mut engine, 1, "ok");
        answer(&mut engine, 2, "now 2");
        assert_eq!(ended(&mut engine).len(), 2);
        assert_eq!(sent(&mut engine), ["s3:A"]);
        answer(&mut engine, 3, "refused");
        assert_eq!(ended(&mut engine), [(3, "Unknown".into())]);
    }

    /// A cancel that joined the last request hears what the exchange said of its order, not what
    /// the cancel-all tells of others.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_beside_the_last_request_hears_its_own_order() {
        let mut engine = with_orders(&["1"]);
        amend(&mut engine, 1, "1");
        cancel_all(&mut engine, 2);
        place(
            &mut engine,
            3,
            r#""type":"stop_market","side":"sell","reduceOnly":true"#,
        );
        answer(&mut engine, 3, "now 9");
        answer(&mut engine, 1, "now 1");
        assert_eq!(ended(&mut engine).len(), 2);
        assert_eq!(sent(&mut engine).last().unwrap(), "c2:1");
        cancel(&mut engine, 4, &["1"]);
        answer(&mut engine, 2, "ok");
        let ends = ended(&mut engine);
        assert!(ends.contains(&(4, "done".into())), "{ends:?}");
        assert!(!ends.contains(&(2, "done".into())), "{ends:?}");
    }

    /// An opening order accepted while the last request by ID runs is cancelled before the whole ends.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_all_takes_an_order_that_opened_during_its_last_request() {
        let mut engine = with_orders(&["1", "2"]);
        amend(&mut engine, 1, "1");
        cancel_all(&mut engine, 2);
        answer(&mut engine, 2, "ok");
        place(&mut engine, 3, r#""type":"limit","side":"buy""#);
        answer(&mut engine, 3, "now 9");
        answer(&mut engine, 1, "now 1");
        assert_eq!(ended(&mut engine).len(), 2);
        assert_eq!(sent(&mut engine).last().unwrap(), "c2:1,9");
        place(&mut engine, 4, r#""type":"limit","side":"buy""#);
        answer(&mut engine, 4, "now 10");
        answer(&mut engine, 2, "ok");
        assert_eq!(ended(&mut engine).len(), 1);
        assert_eq!(sent(&mut engine).last().unwrap(), "c2:10");
        answer(&mut engine, 2, "ok");
        assert_eq!(ended(&mut engine), [(2, "done".into())]);
    }

    /// A cancel-all on an exchange whose cancel names our own rows, which are `ids`.
    #[cfg(feature = "cancel-split")]
    fn listing(ids: &[&str]) -> Engine<StreamVenue> {
        let mut engine = with_orders(ids);
        engine.venue.needs_list = true;
        engine.look_beyond_own_orders(true);
        cancel_all(&mut engine, 5);
        assert_eq!(sent(&mut engine), ["s5:A"]);
        engine
    }

    /// The order list asked for since the last look, and the commands that ended.
    #[cfg(feature = "cancel-split")]
    fn asked(engine: &mut Engine<StreamVenue>) -> (Vec<RequestId>, Vec<(CommandId, String)>) {
        let _ = engine.has_actions();
        let actions: Vec<_> = engine.drain_actions().collect();
        let reads = actions.iter().filter_map(|action| match action {
            Action::Http(request) => Some(request.id),
            _ => None,
        });
        let reads = reads.collect();
        let ends = actions.iter().filter_map(|action| match action {
            Action::Notice(Notice::CommandDone { command, .. }) => Some((*command, "done".into())),
            Action::Notice(Notice::CommandFailed { command, error }) => {
                Some((*command, error.message.clone()))
            }
            _ => None,
        });
        (reads, ends.collect())
    }

    /// The exchange answers `request` with a list that also shows `found`, each with its type.
    #[cfg(feature = "cancel-split")]
    fn lists(engine: &mut Engine<StreamVenue>, request: RequestId, found: &[(&str, &str)]) {
        for (id, kind) in found {
            let row = serde_json::json!({
                "id": id, "status": "open", "symbol": "A", "type": kind, "side": "sell",
                "price": 90, "amount": 1, "filled": 0, "remaining": 1,
                "reduceOnly": *kind == "stop_market", "lastUpdate": 0
            });
            let row = serde_json::from_value(row).unwrap();
            engine.store.upsert_order(row);
        }
        let response = Response {
            status: 200,
            headers: "",
            body: "[]",
        };
        engine.handle(2., Event::HttpResponse { request, response });
    }

    /// TEAL-1215: an order our list lacks is found in the exchange's own list and cancelled, a stop
    /// too, and only a list without another one makes it done.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_all_cancels_what_only_the_exchange_lists() {
        for known in [&[][..], &["1"]] {
            let mut engine = listing(known);
            answer(&mut engine, 5, "ok");
            let (reads, ends) = asked(&mut engine);
            assert!(reads.len() == 1 && ends.is_empty(), "{ends:?}");
            lists(
                &mut engine,
                reads[0],
                &[("7", "limit"), ("8", "stop_market")],
            );
            assert_eq!(asked(&mut engine), (vec![], vec![]));
            assert_eq!(sent(&mut engine), ["c5:7,8"]);
            answer(&mut engine, 5, "ok");
            let (reads, ends) = asked(&mut engine);
            assert!(reads.len() == 1 && ends.is_empty(), "{ends:?}");
            lists(&mut engine, reads[0], &[]);
            assert_eq!(asked(&mut engine), (vec![], vec![(5, "done".into())]));
            assert!(sent(&mut engine).is_empty());
        }
    }

    /// A list asked for before the cancel-all says nothing, and one that never comes ends it.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_all_without_the_exchanges_list_is_not_confirmed() {
        let mut engine = with_orders(&["1"]);
        engine.venue.needs_list = true;
        engine.look_beyond_own_orders(true);
        let (socket, text) = (SocketId(1), "read-orders:A");
        engine.handle(0., Event::WsMessage { socket, text });
        let (early, _) = asked(&mut engine);
        // The last timer set, and what the user is told.
        let heard = |engine: &mut Engine<StreamVenue>| {
            let _ = engine.has_actions();
            let (mut timer, mut told) = (None, Vec::new());
            for action in engine.drain_actions() {
                match action {
                    Action::SetTimer { timer: id, at_ms } => timer = Some((id, at_ms)),
                    Action::Notice(Notice::Event(e)) if e.code == log_code::ORDERS_CHECKING => {
                        told.push(e.message)
                    }
                    _ => {}
                }
            }
            (timer.expect("a timer for the list"), told)
        };
        cancel_all(&mut engine, 5);
        answer(&mut engine, 5, "ok");
        let (timer, told) = heard(&mut engine);
        assert_eq!(timer.1, 1. + crate::cancel_split::SAY_AFTER_MS);
        assert!(told.is_empty(), "{told:?}");
        engine.handle(timer.1, Event::TimerFired { timer: timer.0 });
        let (timer, told) = heard(&mut engine);
        assert_eq!(told, ["Still checking whether other A orders are open."]);
        assert_eq!(timer.1, 1. + crate::cancel_split::LIST_WAIT_MS);
        lists(&mut engine, early[0], &[]);
        assert!(asked(&mut engine).1.is_empty());
        engine.handle(timer.1, Event::TimerFired { timer: timer.0 });
        let text = "1 A order was cancelled, but the exchange didn’t confirm that none is left, so others may still be open. Check your open orders.";
        assert_eq!(asked(&mut engine).1, [(5, text.to_owned())]);
        assert_eq!(engine.unconfirmed_orders().unwrap(), [("A".into(), None)]);
    }

    /// An entry that fills before its cancel arrives leaves a position whose stop only the first list
    /// shows: that stop stays. Without a fill, a stop only the list shows is an old one and goes.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_all_keeps_the_stop_of_an_entry_that_filled_meanwhile() {
        // Its row may still show the fill, or be gone with the same list read that shows the stop.
        for (fills, goes, moves) in [
            (true, false, false),
            (true, true, false),
            (false, false, true),
            (false, true, false),
        ] {
            let mut engine = listing(&["1"]);
            if fills {
                engine.store.update_order("1", |row| {
                    row.filled = 1.;
                    row.remaining = 0.;
                    row.status = crate::model::OrderStatus::Closed;
                });
            }
            if moves {
                engine.store.set_positions(vec![crate::model::Position {
                    id: "A:long".into(),
                    symbol: "A".into(),
                    side: crate::model::PositionSide::Long,
                    entry_price: 10.,
                    notional: 20.,
                    leverage: 2.,
                    margin_type: None,
                    position_mode: None,
                    unrealized_pnl: 0.,
                    realized_pnl: None,
                    contracts: 2.,
                    liquidation_price: 0.,
                    margin_size: None,
                    last_update: None,
                }]);
            }
            answer(&mut engine, 5, "ok");
            let (reads, _) = asked(&mut engine);
            if goes {
                engine.store.set_orders(Vec::new());
            }
            lists(&mut engine, reads[0], &[("8", "stop_market")]);
            let ends = asked(&mut engine).1;
            if fills || moves {
                assert_eq!(ends, [(5, crate::error::KEPT_AFTER_CANCEL_ALL.to_owned())]);
                assert!(sent(&mut engine).is_empty());
                // Pressed again, nothing filled since, so the stop goes too.
                cancel_all(&mut engine, 6);
                assert_eq!(sent(&mut engine), ["s6:A"]);
                answer(&mut engine, 6, "ok");
                let (reads, _) = asked(&mut engine);
                lists(&mut engine, reads[0], &[]);
                assert_eq!(asked(&mut engine).1, [(6, "done".into())]);
            } else {
                assert!(ends.is_empty(), "{ends:?}");
                assert_eq!(sent(&mut engine), ["c5:8"]);
            }
        }
    }

    /// An order the exchange accepted and no list shows yet is cancelled by its ID before the list is
    /// read: that list may not have it either, and would wrongly say that it has ended.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_all_cancels_an_accepted_order_that_no_list_shows_yet() {
        let mut engine = with_orders(&["1"]);
        engine.venue.needs_list = true;
        engine.look_beyond_own_orders(true);
        place(&mut engine, 4, r#""type":"stop_market","side":"sell""#);
        answer(&mut engine, 4, "now 10");
        asked(&mut engine);
        sent(&mut engine);
        cancel_all(&mut engine, 5);
        assert_eq!(sent(&mut engine), ["s5:A"]);
        answer(&mut engine, 5, "ok");
        assert_eq!(asked(&mut engine), (vec![], vec![]));
        assert_eq!(sent(&mut engine), ["c5:10"]);
        answer(&mut engine, 5, "ok");
        let (reads, ends) = asked(&mut engine);
        assert!(reads.len() == 1 && ends.is_empty(), "{ends:?}");
        lists(&mut engine, reads[0], &[]);
        assert_eq!(asked(&mut engine), (vec![], vec![(5, "done".into())]));
    }

    /// Where that cancel is not answered, or takes the row the order still lacks, a list without the
    /// order doesn't make it done. Pressed again, it is cancelled once its row is there.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_all_tries_again_for_an_order_it_could_not_cancel() {
        for answered in ["refused", "unsent", "unknown"] {
            let mut engine = with_orders(&[]);
            engine.venue.needs_list = true;
            engine.look_beyond_own_orders(true);
            engine.accept_unlisted("A", "10");
            cancel_all(&mut engine, 5);
            answer(&mut engine, 5, "ok");
            let mut ends = Vec::new();
            for _ in 0..6 {
                let (reads, ended) = asked(&mut engine);
                ends.extend(ended);
                if reads.is_empty() && !sent(&mut engine).is_empty() {
                    answer(&mut engine, 5, answered);
                }
                for read in reads {
                    lists(&mut engine, read, &[]);
                }
            }
            let text = crate::error::UNHEARD_AFTER_CANCEL_ALL.to_owned();
            assert_eq!(ends, [(5, text)], "{answered}");
            list(&mut engine, "10", r#""type":"limit","side":"buy""#);
            sent(&mut engine);
            cancel_all(&mut engine, 6);
            assert_eq!(sent(&mut engine), ["s6:A"], "{answered}");
            answer(&mut engine, 6, "ok");
            let (reads, _) = asked(&mut engine);
            lists(&mut engine, reads[0], &[]);
            assert_eq!(asked(&mut engine).1, [(6, "done".into())], "{answered}");
        }
    }

    /// A nuke's first cancel ends with the answer to the orders we know, so no close waits for a list.
    /// The one after it looks again.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_of_known_orders_waits_for_no_list() {
        for answered in ["ok", "unknown"] {
            let mut engine = with_orders(&["1"]);
            engine.venue.needs_list = true;
            engine.look_beyond_own_orders(true);
            let known = r#"{"op":"cancelSymbolOrders","command":5,"symbol":"A","known":true}"#;
            let known = crate::command::decode_command(known).unwrap();
            engine.handle(0., Event::Command(known));
            assert_eq!(sent(&mut engine), ["s5:A"]);
            answer(&mut engine, 5, answered);
            let (reads, ends) = asked(&mut engine);
            // A lost answer has the list read as always, but the cancel does not wait for it.
            assert!(answered != "ok" || reads.is_empty());
            assert_eq!(ends.len(), 1, "{answered} {ends:?}");
            assert_eq!(ends[0].1 == "done", answered == "ok");
            cancel_all(&mut engine, 6);
            answer(&mut engine, 6, "ok");
            assert_eq!(asked(&mut engine).0.len(), 1, "{answered}");
        }
    }

    /// Cancels all orders of 20 coins at once. The venue answers one coin each 50 ms and a list after
    /// 100 ms; a list asked for after `late` also shows one more order. Returns the reads, the most that
    /// waited together, and how each cancel ended.
    #[cfg(feature = "cancel-split")]
    fn cancel_twenty_coins(
        engine: &mut Engine<StreamVenue>,
        late: f64,
    ) -> (usize, usize, Vec<(CommandId, String)>) {
        const COINS: u32 = 20;
        let coin = |n: u32| if n == 0 { "A".into() } else { format!("C{n}") };
        let row = |id: String, symbol: String| {
            serde_json::from_value(serde_json::json!({
                "id": id, "status": "open", "symbol": symbol, "type": "limit", "side": "buy",
                "price": 90, "amount": 1, "filled": 0, "remaining": 1, "reduceOnly": false, "lastUpdate": 0
            }))
            .unwrap()
        };
        let rows = (0..COINS).map(|n| row(n.to_string(), coin(n))).collect();
        engine.store.set_orders(rows);
        engine.venue.needs_list = true;
        engine.look_beyond_own_orders(true);
        for n in 0..COINS {
            let (command, symbol) = (100 + n, coin(n));
            engine.handle(
                0.,
                Event::Command(Command::CancelSymbolOrders { command, symbol }),
            );
        }
        let (mut cancels, mut lists) = (
            std::collections::VecDeque::new(),
            Vec::<(f64, f64, RequestId)>::new(),
        );
        let (mut reads, mut together, mut ends, mut shown) = (0, 0, Vec::new(), false);
        let (mut closed, mut timers) = (false, Vec::<(TimerId, f64)>::new());
        let mut found = false;
        for step in 0..1_000 {
            let now = f64::from(step) * 10.;
            while let Some(at) = timers.iter().position(|(_, at)| *at <= now) {
                let (timer, _) = timers.swap_remove(at);
                engine.handle(now, Event::TimerFired { timer });
            }
            if step % 5 == 4
                && let Some(command) = cancels.pop_front()
            {
                let (socket, text) = (SocketId(1), format!("complete:{command}:ok"));
                engine.handle(
                    now,
                    Event::WsMessage {
                        socket,
                        text: &text,
                    },
                );
            }
            while let Some(at) = lists.iter().position(|(_, due, _)| *due <= now) {
                let (asked, _, request) = lists.remove(at);
                if asked >= late && !shown {
                    shown = true;
                    engine.store.upsert_order(row("late".into(), coin(15)));
                }
                let (status, headers, body) = (200, "", "[]");
                let response = Response {
                    status,
                    headers,
                    body,
                };
                engine.handle(now, Event::HttpResponse { request, response });
            }
            // A close pressed while a list is on its way leaves at once.
            if !closed && !lists.is_empty() {
                closed = true;
                let close =
                    r#"{"symbol":"A","type":"market","side":"sell","amount":1,"reduceOnly":true}"#;
                let orders = vec![serde_json::from_str(close).unwrap()];
                engine.handle(
                    now,
                    Event::Command(Command::PlaceOrders { command: 9, orders }),
                );
                let _ = engine.has_actions();
                let close = |own: &Command| own.completion_id() == Some(9);
                assert!(engine.venue.commands.iter().any(close), "the close waited");
            }
            let _ = engine.has_actions();
            for action in engine.drain_actions().collect::<Vec<_>>() {
                match action {
                    Action::Http(request) => {
                        reads += 1;
                        lists.push((now, now + 100., request.id));
                    }
                    Action::SetTimer { timer, at_ms } => timers.push((timer, at_ms)),
                    Action::ClearTimer { timer } => timers.retain(|(own, _)| *own != timer),
                    Action::Notice(Notice::CommandDone { command, .. }) => {
                        ends.push((command, "done".into()));
                    }
                    Action::Notice(Notice::CommandFailed { command, error }) => {
                        ends.push((command, error.message));
                    }
                    _ => {}
                }
            }
            together = together.max(lists.len());
            let sent = std::mem::take(&mut engine.venue.commands);
            found |= (sent.iter()).any(|own| {
                matches!(own, Command::CancelOrders { command: 115, ids } if ids == &["late"])
            });
            cancels.extend(sent.iter().filter_map(Command::completion_id));
        }
        assert!(closed && found == shown, "the late order was not cancelled");
        (reads, together, ends)
    }

    /// The coins of one cancel-all share their lists, and an order that arrived late is still found.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn twenty_coins_share_the_lists_of_the_account() {
        let mut engine = with_orders(&[]);
        engine.venue.whole = Some(true);
        let (reads, together, ends) = cancel_twenty_coins(&mut engine, 500.);
        // A, coin 100, has the close beside its cancel, whose answer names no order.
        let done = (ends.iter()).filter(|(id, how)| *id > 100 && how == "done");
        assert_eq!((done.count(), ends.len()), (19, 21), "{ends:?}");
        assert!(engine.store.order("late").is_some());
        assert_eq!((reads, together), (2, 1));
    }

    /// Where each coin has a list of its own, only a few are read at once.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn twenty_coins_read_their_own_lists_a_few_at_a_time() {
        let mut engine = with_orders(&[]);
        engine.venue.whole = Some(false);
        let (reads, together, ends) = cancel_twenty_coins(&mut engine, 500.);
        // A, coin 100, has the close beside its cancel, whose answer names no order.
        let done = (ends.iter()).filter(|(id, how)| *id > 100 && how == "done");
        assert_eq!((done.count(), ends.len()), (19, 21), "{ends:?}");
        assert_eq!((reads, together), (21, crate::cancel_split::LISTS_AT_ONCE));
    }

    /// A list that is never whole is read a few times, each time later, and then it is not confirmed.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_list_that_is_never_whole_is_read_only_a_few_times() {
        let mut engine = with_orders(&[]);
        engine.venue.whole = Some(true);
        engine.venue.short = true;
        let (reads, together, ends) = cancel_twenty_coins(&mut engine, f64::INFINITY);
        assert!(
            ends.iter().all(|(id, how)| *id < 100 || how != "done"),
            "{ends:?}"
        );
        assert_eq!(ends.iter().filter(|(id, _)| *id >= 100).count(), 20);
        let most = usize::from(crate::cancel_split::MAX_READS);
        assert!(
            reads <= most && together == 1,
            "{reads} reads, {together} at once"
        );
    }

    /// TEAL-1469: whole lists without an order prove that it has ended only a minute after it was
    /// accepted, or sent without an answer. Until then a second press isn't done either.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_second_cancel_all_waits_a_minute_for_an_order_no_list_shows() {
        let press = |engine: &mut Engine<StreamVenue>, at: f64, command: CommandId| {
            let symbol = "A".into();
            let all = Command::CancelSymbolOrders { command, symbol };
            engine.handle(at, Event::Command(all));
            let mut ends = Vec::new();
            for _ in 0..8 {
                let (reads, ended) = asked(engine);
                ends.extend(ended);
                for cancel in sent(engine) {
                    let named = cancel.starts_with('c');
                    answer(engine, command, if named { "unsent" } else { "ok" });
                }
                for read in reads {
                    lists(engine, read, &[]);
                }
            }
            ends
        };
        for lost in [false, true] {
            for (at, end) in [
                (59_000., crate::error::UNHEARD_AFTER_CANCEL_ALL),
                (61_000., "done"),
            ] {
                let mut engine = with_orders(&[]);
                engine.venue.needs_list = true;
                engine.look_beyond_own_orders(true);
                if lost {
                    place(&mut engine, 4, r#""type":"limit","side":"buy""#);
                    sent(&mut engine);
                    answer(&mut engine, 4, "unknown");
                    asked(&mut engine);
                } else {
                    engine.accept_unlisted("A", "10");
                }
                let unheard = crate::error::UNHEARD_AFTER_CANCEL_ALL.to_owned();
                assert_eq!(press(&mut engine, 2., 5), [(5, unheard)], "{lost}");
                assert_eq!(press(&mut engine, at, 6), [(6, end.into())], "{lost} {at}");
            }
        }
    }

    /// The exchange's list may lag: while it is not whole it is read again, within the same 5 s.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_all_reads_a_lagging_list_again() {
        let mut engine = listing(&["1"]);
        answer(&mut engine, 5, "ok");
        let (reads, _) = asked(&mut engine);
        engine.venue.short = true;
        lists(&mut engine, reads[0], &[]);
        let _ = engine.has_actions();
        let mut timers = engine.drain_actions().filter_map(|action| match action {
            Action::SetTimer { timer, at_ms } => Some((timer, at_ms)),
            _ => None,
        });
        let (timer, at) = timers.next_back().expect("a timer for the next read");
        drop(timers);
        assert_eq!(at, 2. + crate::cancel_split::AGAIN_AFTER_MS);
        engine.venue.short = false;
        engine.handle(at, Event::TimerFired { timer });
        let (mut reads, mut ends) = asked(&mut engine);
        // The engine's own timer may fire once more before the read leaves.
        if reads.is_empty() {
            engine.handle(at, Event::TimerFired { timer });
            (reads, ends) = asked(&mut engine);
        }
        assert!(reads.len() == 1 && ends.is_empty(), "{ends:?}");
        lists(&mut engine, reads[0], &[]);
        assert_eq!(asked(&mut engine).1, [(5, "done".into())]);
    }

    /// The second list may show a stop placed since: it protects a position, so it stays.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_all_keeps_a_stop_that_only_a_later_list_shows() {
        let mut engine = listing(&["1"]);
        answer(&mut engine, 5, "ok");
        let (reads, _) = asked(&mut engine);
        lists(&mut engine, reads[0], &[("7", "limit")]);
        asked(&mut engine);
        answer(&mut engine, 5, "ok");
        let (reads, _) = asked(&mut engine);
        lists(&mut engine, reads[0], &[("8", "stop_market")]);
        let text = crate::error::KEPT_AFTER_CANCEL_ALL.to_owned();
        assert_eq!(asked(&mut engine).1, [(5, text)]);
        assert_eq!(sent(&mut engine), ["c5:7"]);
    }

    #[cfg(feature = "cancel-split")]
    fn cancel_account(engine: &mut Engine<StreamVenue>, command: CommandId) {
        let action = VenueAction::CancelAccountOrders;
        engine.handle(0., Event::Command(Command::Venue { command, action }));
    }

    /// The cancel of what is left on the account lets the others end, reads the whole list, cancels what
    /// it shows, a stop too, and looks again. It never asks twice for what another cancel took.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_of_the_account_takes_what_the_others_left() {
        let mut engine = with_orders(&["1"]);
        engine.venue.needs_list = true;
        cancel(&mut engine, 5, &["1"]);
        cancel_account(&mut engine, 6);
        assert_eq!(asked(&mut engine), (vec![], vec![]));
        assert_eq!(sent(&mut engine), ["c5:1"]);
        answer(&mut engine, 5, "ok");
        let (reads, ends) = asked(&mut engine);
        assert_eq!((reads.len(), &ends[..]), (1, &[(5, "done".into())][..]));
        lists(
            &mut engine,
            reads[0],
            &[("7", "limit"), ("8", "stop_market")],
        );
        asked(&mut engine);
        assert_eq!(sent(&mut engine), ["c6:7,8"]);
        answer(&mut engine, 6, "ok");
        let (reads, ends) = asked(&mut engine);
        assert!(reads.len() == 1 && ends.is_empty(), "{ends:?}");
        lists(&mut engine, reads[0], &[]);
        assert_eq!(asked(&mut engine).1, [(6, "done".into())]);
    }

    /// A plain cancel-all keeps the stop of an entry that filled meanwhile, and a nuke takes it.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn only_a_nuke_of_the_account_takes_the_stop_of_an_entry_that_filled() {
        for action in [
            VenueAction::CancelLeftOrders,
            VenueAction::CancelAccountOrders,
        ] {
            let plain = action == VenueAction::CancelLeftOrders;
            let mut engine = with_orders(&["1"]);
            engine.venue.needs_list = true;
            cancel(&mut engine, 5, &["1"]);
            let command = 6;
            engine.handle(0., Event::Command(Command::Venue { command, action }));
            engine.store.update_order("1", |row| {
                row.filled = 1.;
                row.status = crate::model::OrderStatus::Closed;
            });
            answer(&mut engine, 5, "ok");
            sent(&mut engine);
            let (reads, _) = asked(&mut engine);
            lists(&mut engine, reads[0], &[("8", "stop_market")]);
            let ends = asked(&mut engine).1;
            if plain {
                assert_eq!(ends, [(6, crate::error::KEPT_AFTER_CANCEL_ALL.to_owned())]);
                assert!(sent(&mut engine).is_empty());
            } else {
                assert!(ends.is_empty(), "{ends:?}");
                assert_eq!(sent(&mut engine), ["c6:8"]);
            }
        }
    }

    /// Before a nuke's closes the account's cancel reads no list, so where the exchange has no request
    /// for it nothing is sent.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_of_the_account_at_once_waits_for_no_list() {
        let mut engine = with_orders(&["1"]);
        engine.venue.needs_list = true;
        engine.look_beyond_own_orders(true);
        let asked_for = r#"{"op":"cancelAccountOrders","command":6,"known":true}"#;
        let asked_for = crate::command::decode_command(asked_for).unwrap();
        engine.handle(0., Event::Command(asked_for));
        assert!(sent(&mut engine).is_empty());
        assert_eq!(asked(&mut engine), (vec![], vec![(6, "done".into())]));
    }

    /// A list of one coin says nothing of the account, so without the whole one it is not confirmed.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_of_the_account_needs_the_whole_list() {
        let mut engine = with_orders(&[]);
        engine.venue.needs_list = true;
        cancel_account(&mut engine, 6);
        let _ = engine.has_actions();
        let actions: Vec<_> = engine.drain_actions().collect();
        let mut timers = actions.iter().filter_map(|action| match action {
            Action::SetTimer { timer, at_ms } => Some((*timer, *at_ms)),
            _ => None,
        });
        let (timer, at) = timers.next_back().expect("a deadline for the list");
        let (socket, text) = (SocketId(1), "read-orders:A");
        engine.handle(1., Event::WsMessage { socket, text });
        let (reads, _) = asked(&mut engine);
        lists(&mut engine, reads[0], &[]);
        assert!(asked(&mut engine).1.is_empty());
        // Its first timer only tells the user that it still looks.
        let at = at + crate::cancel_split::LIST_WAIT_MS;
        engine.handle(at, Event::TimerFired { timer });
        let text = crate::error::unlisted_after_cancel_all("", 0);
        assert_eq!(asked(&mut engine).1, [(6, text)]);
    }

    /// Bitget lists what stays of a pair under the order's own ID (TEAL-1540). A cancel-all that began
    /// while the other half was being cancelled still takes it.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_all_takes_the_other_half_of_a_pair_under_its_new_id() {
        let mut engine = with_orders(&[]);
        engine.venue.needs_list = true;
        engine.look_beyond_own_orders(true);
        let stop = |id: &str| -> crate::model::Order {
            serde_json::from_value(serde_json::json!({
                "id": id, "status": "open", "symbol": "A", "type": "stop_market", "side": "sell",
                "price": 90, "amount": 1, "filled": 0, "remaining": 1, "reduceOnly": true,
                "lastUpdate": 0
            }))
            .unwrap()
        };
        let pair = ["1__stop_loss", "1__take_profit"];
        engine.store.set_orders(pair.map(stop).to_vec());
        cancel(&mut engine, 1, &pair[1..]);
        assert_eq!(sent(&mut engine), ["c1:1__take_profit"]);
        cancel_all(&mut engine, 5);
        assert!(sent(&mut engine).is_empty());
        engine.store.set_orders(vec![stop("1")]);
        answer(&mut engine, 1, "ok");
        let (mut named, mut ends) = (Vec::new(), Vec::new());
        for _ in 0..8 {
            let (reads, ended) = asked(&mut engine);
            ends.extend(ended);
            for cancel in sent(&mut engine) {
                named.push(cancel);
                engine.store.remove_orders(&["1"]);
                answer(&mut engine, 5, "ok");
            }
            for read in reads {
                lists(&mut engine, read, &[]);
            }
        }
        assert_eq!(named, ["c5:1"], "{ends:?}");
        assert_eq!(ends, [(1, "done".into()), (5, "done".into())]);
    }

    /// Two kept ones are counted, and the next press takes what the first one left.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_all_counts_the_stops_it_keeps_and_the_next_one_takes_them() {
        let mut engine = listing(&["1"]);
        answer(&mut engine, 5, "ok");
        let (reads, _) = asked(&mut engine);
        lists(&mut engine, reads[0], &[("7", "limit")]);
        asked(&mut engine);
        answer(&mut engine, 5, "ok");
        let (reads, _) = asked(&mut engine);
        let stops = [("8", "stop_market"), ("9", "stop_market")];
        lists(&mut engine, reads[0], &stops);
        let text = "Your other orders were cancelled. 2 stops or closing orders that appeared meanwhile are still open.";
        assert_eq!(asked(&mut engine).1, [(5, text.to_owned())]);
        assert_eq!(sent(&mut engine), ["c5:7"]);
        cancel_all(&mut engine, 6);
        assert_eq!(sent(&mut engine), ["s6:A"]);
        answer(&mut engine, 6, "ok");
        let (reads, _) = asked(&mut engine);
        lists(&mut engine, reads[0], &[]);
        assert_eq!(asked(&mut engine).1, [(6, "done".into())]);
    }

    /// Orders that keep appearing end it as not confirmed.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_all_does_not_look_for_ever() {
        let mut engine = listing(&[]);
        answer(&mut engine, 5, "ok");
        for id in ["7", "8", "9"] {
            let (reads, ends) = asked(&mut engine);
            assert!(reads.len() == 1 && ends.is_empty(), "{ends:?}");
            lists(&mut engine, reads[0], &[(id, "limit")]);
            asked(&mut engine);
            answer(&mut engine, 5, "ok");
        }
        let (reads, ends) = asked(&mut engine);
        let text = crate::error::unlisted_after_cancel_all("A", 3);
        // It ends here, whatever the engine reads to settle what it could not confirm.
        assert_eq!(ends, [(5, text)], "{reads:?}");
    }

    /// Where the coin's own cancel would name a cancelled order whose row is late, only what is left
    /// goes, by ID.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_all_never_names_a_cancelled_order_through_a_late_row() {
        for passes in [true, false] {
            let mut engine = with_orders(&["1", "2"]);
            engine.venue.passes_cancelled = passes;
            amend(&mut engine, 1, "1");
            cancel_all(&mut engine, 2);
            assert_eq!(sent(&mut engine), ["a1:1", "c2:2"]);
            answer(&mut engine, 2, "ok");
            answer(&mut engine, 1, "now 1");
            assert_eq!(ended(&mut engine), [(1, "done".into())]);
            let last = if passes { "s2:A" } else { "c2:1" };
            assert_eq!(sent(&mut engine), [last]);
            answer(&mut engine, 2, "ok");
            assert_eq!(ended(&mut engine), [(2, "done".into())]);
        }
    }

    /// Where an earlier order may still arrive, one that never went out says so.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_all_not_sent_beside_an_unconfirmed_order_is_not_confirmed() {
        let mut engine = with_orders(&["1"]);
        amend(&mut engine, 1, "1");
        cancel_all(&mut engine, 2);
        answer(&mut engine, 1, "unknown");
        ended(&mut engine);
        assert_eq!(sent(&mut engine), ["a1:1", "s2:A"]);
        answer(&mut engine, 2, "unsent");
        let actions: Vec<_> = engine.drain_actions().collect();
        let error = (actions.iter())
            .find_map(|action| match action {
                Action::Notice(Notice::CommandFailed { command: 2, error }) => Some(error),
                _ => None,
            })
            .expect("it ended");
        assert_eq!(error.outcome, Some(crate::Outcome::Unknown));
        assert_eq!(error.message, crate::error::UNCERTAIN_AFTER_CANCEL_ALL);
    }

    /// A cancel without an answer isn't asked for again by ID: only the order's row ends it.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_all_looks_up_an_order_whose_cancel_had_no_answer() {
        for own in [true, false] {
            for over in [true, false] {
                let case = format!("own {own}, over {over}");
                let mut engine = with_orders(&["1", "2"]);
                if own {
                    amend(&mut engine, 1, "1");
                } else {
                    cancel(&mut engine, 1, &["1"]);
                }
                cancel_all(&mut engine, 2);
                assert_eq!(sent(&mut engine)[1], "c2:2");
                // Something new, so the rest goes by ID.
                place(&mut engine, 3, r#""type":"limit","side":"buy""#);
                answer(&mut engine, 3, "now 9");
                sent(&mut engine);
                answer(&mut engine, 2, if own { "unknown" } else { "ok" });
                answer(&mut engine, 1, if own { "now 1" } else { "unknown" });
                ended(&mut engine);
                let last = if own { "c2:1,9" } else { "c2:9" };
                assert_eq!(sent(&mut engine), [last], "{case}");
                if over {
                    end_row(&mut engine, if own { "2" } else { "1" });
                }
                answer(&mut engine, 2, "ok");
                let end = if over { "done" } else { "Unknown" };
                assert_eq!(ended(&mut engine), [(2, end.to_owned())], "{case}");
            }
        }
    }

    /// An accepted order nobody named: a complete list read since shows whether one is open.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_all_takes_a_later_order_list_for_an_answer_without_an_id() {
        let stop = r#""type":"stop_market","side":"sell","reduceOnly":true"#;
        for (list_read, open, end) in [
            ("after", false, "done"),
            ("after", true, "partial"),
            ("before", false, "Unknown"),
            ("expired hold", false, "Unknown"),
            ("none", false, "Unknown"),
        ] {
            let case = format!("{list_read}, open {open}");
            let mut engine = with_orders(&["1"]);
            place(&mut engine, 1, stop);
            cancel_all(&mut engine, 2);
            answer(&mut engine, 2, "ok");
            end_row(&mut engine, "1");
            let core = &mut engine.io.core;
            let before = core.order_locks.token();
            (core.cancel_splits).accepted(1, || core.order_locks.advance());
            let after = core.order_locks.token();
            if open {
                list(&mut engine, "9", stop);
            }
            let locks = &mut engine.io.core.order_locks;
            match list_read {
                "after" => locks.reconciled(Some("A"), after),
                "before" => locks.reconciled(Some("A"), before),
                "expired hold" => locks.lift(Some("A"), after),
                _ => {}
            }
            sent(&mut engine);
            answer(&mut engine, 1, "ok");
            let mut all = ended(&mut engine);
            if sent(&mut engine) == ["s2:A"] {
                answer(&mut engine, 2, "ok");
                all.extend(ended(&mut engine));
            }
            assert_eq!(all.last(), Some(&(2, end.to_owned())), "{case}");
        }
    }

    /// The order an edit replaced has to be listed before a venue that needs its row can cancel it.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_waits_for_the_row_of_an_edits_new_id() {
        for all in [false, true] {
            let mut engine = with_orders(&["1"]);
            engine.venue.needs_stored = true;
            amend(&mut engine, 1, "1");
            if all {
                cancel_all(&mut engine, 2);
            } else {
                cancel(&mut engine, 2, &["1"]);
            }
            sent(&mut engine);
            answer(&mut engine, 1, "now 4");
            assert_eq!(ended(&mut engine), [(1, "done".into())]);
            assert!(sent(&mut engine).is_empty(), "{all}: its row is not there");
            let mut row = engine.store.order("1").unwrap().clone();
            row.id = "4".into();
            engine.store.set_orders(vec![row]);
            let (socket, text) = (SocketId(1), "x");
            engine.handle(2., Event::WsMessage { socket, text });
            assert!(ended(&mut engine).is_empty(), "{all}");
            assert_eq!(sent(&mut engine), ["c2:4"], "{all}");
            answer(&mut engine, 2, "ok");
            assert_eq!(ended(&mut engine), [(2, "done".into())]);
        }
    }

    /// The other command may answer first, and may have every order.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_all_waits_for_no_answer_it_does_not_need() {
        let mut engine = with_orders(&["1", "2"]);
        cancel(&mut engine, 1, &["1"]);
        cancel_all(&mut engine, 2);
        answer(&mut engine, 1, "ok");
        assert_eq!(ended(&mut engine), [(1, "done".into())]);
        assert_eq!(sent(&mut engine), ["c1:1", "c2:2"]);
        answer(&mut engine, 2, "error");
        assert!(ended(&mut engine).is_empty());
        assert_eq!(
            sent(&mut engine),
            ["s2:A"],
            "it covers the refused one again"
        );
        answer(&mut engine, 2, "ok");
        assert_eq!(ended(&mut engine), [(2, "done".into())]);

        let mut engine = with_orders(&["1"]);
        cancel_all(&mut engine, 1);
        cancel_all(&mut engine, 2);
        assert_eq!(sent(&mut engine), ["s1:A"]);
        answer(&mut engine, 1, "ok");
        assert_eq!(ended(&mut engine), [(1, "done".into())]);
        assert_eq!(sent(&mut engine), ["s2:A"]);
        answer(&mut engine, 2, "ok");
        assert_eq!(ended(&mut engine), [(2, "done".into())]);
    }

    /// One order cancelled twice is one request, and both hear how it ended.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_repeated_cancel_ends_as_the_first() {
        for (how, end) in [("ok", "done"), ("error", "partial"), ("unknown", "Unknown")] {
            let mut engine = with_orders(&["1", "2"]);
            cancel(&mut engine, 1, &["1"]);
            cancel(&mut engine, 2, &["1"]);
            cancel(&mut engine, 3, &["1"]);
            assert_eq!(sent(&mut engine), ["c1:1"], "{how}");
            assert!(ended(&mut engine).is_empty(), "{how}");
            answer(&mut engine, 1, how);
            let mut all = ended(&mut engine);
            all.sort();
            let same = [1, 2, 3].map(|command| (command, end.to_owned()));
            assert_eq!(all, same, "{how}");
            assert!(sent(&mut engine).is_empty(), "{how}");
            cancel(&mut engine, 2, &["1"]);
            assert_eq!(sent(&mut engine), ["c2:1"], "{how}: its ID is free again");
        }
    }

    /// Only the busy order is taken out of a cancel of several.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_of_several_sends_the_free_ones_in_one_request() {
        let mut engine = with_orders(&["1", "2", "3", "4"]);
        cancel(&mut engine, 1, &["1"]);
        amend(&mut engine, 2, "2");
        cancel(&mut engine, 3, &["1", "2", "3", "4"]);
        assert_eq!(sent(&mut engine), ["c1:1", "a2:2", "c3:3,4"]);
        answer(&mut engine, 3, "ok");
        answer(&mut engine, 1, "ok");
        assert_eq!(ended(&mut engine), [(1, "done".into())]);
        end_row(&mut engine, "2");
        answer(&mut engine, 2, "now 5");
        assert_eq!(ended(&mut engine), [(2, "done".into())]);
        assert_eq!(sent(&mut engine), ["c3:5"], "under its new ID");
        answer(&mut engine, 3, "ok");
        assert_eq!(ended(&mut engine), [(3, "done".into())]);
    }

    /// Done only where the edit named the order it left and the one it replaced is gone.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_after_an_edit_is_done_only_when_the_edit_is_clear() {
        for (how, old_gone, sends, end) in [
            ("now 1", false, "c2:1", "done"),
            ("refused", false, "c2:1", "done"),
            ("now 5", true, "c2:5", "done"),
            ("now 5", false, "c2:5", "Unknown"),
            ("ok", true, "c2:1", "Unknown"),
            ("ok", false, "c2:1", "Unknown"),
            ("unknown", false, "c2:1", "Unknown"),
        ] {
            let case = format!("{how}, old gone {old_gone}");
            let mut engine = with_orders(&["1"]);
            amend(&mut engine, 1, "1");
            cancel(&mut engine, 2, &["1"]);
            assert_eq!(sent(&mut engine), ["a1:1"]);
            answer(&mut engine, 1, how);
            assert_eq!(ended(&mut engine).len(), 1, "{case}");
            assert_eq!(sent(&mut engine), [sends], "{case}");
            if old_gone {
                end_row(&mut engine, "1");
            }
            answer(&mut engine, 2, "ok");
            assert_eq!(ended(&mut engine), [(2, end.to_owned())], "{case}");
            // Edits keep their lock.
            amend(&mut engine, 3, "1");
            amend(&mut engine, 4, "1");
            assert_eq!(ended(&mut engine).last().unwrap().0, 4);
        }
    }

    /// A cancel follows its own order through an edit, never another one of its family.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_follows_its_own_order_when_that_order_is_changed() {
        let (entry, stop) = ("1", "1__stop_loss");
        // What is edited, what is cancelled, the edit's answer, and the cancel's order and end.
        for (edited, own, how, sends, end) in [
            (stop, entry, "now 1__stop_loss", entry, "done"),
            (stop, entry, "now 7", entry, "done"),
            (stop, entry, "ok", entry, "done"),
            (entry, stop, "now 1", stop, "done"),
            (entry, stop, "now 7", stop, "Unknown"),
            (entry, stop, "ok", stop, "Unknown"),
            (stop, stop, "now 1__stop_loss", stop, "done"),
            (entry, entry, "now 1", entry, "done"),
        ] {
            let case = format!("edit {edited} {how}, cancel {own}");
            let mut engine = with_orders(&[entry, stop]);
            amend(&mut engine, 1, edited);
            cancel(&mut engine, 2, &[own]);
            assert_eq!(sent(&mut engine), [format!("a1:{edited}")], "{case}");
            answer(&mut engine, 1, how);
            assert_eq!(ended(&mut engine).len(), 1, "{case}");
            assert_eq!(sent(&mut engine), [format!("c2:{sends}")], "{case}");
            answer(&mut engine, 2, "ok");
            assert_eq!(ended(&mut engine), [(2, end.to_owned())], "{case}");
        }
        // The same for legs with IDs of their own, whose rows name the entry.
        for (how, end) in [
            ("now 1", "done"),
            ("now 7", "Unknown"),
            ("ok", "Unknown"),
            ("unknown", "Unknown"),
            ("refused", "done"),
        ] {
            let mut engine = with_orders(&["1"]);
            let leg = r#""type":"stop_market","side":"sell","reduceOnly":true,"parentId":"1""#;
            list(&mut engine, "own", leg);
            amend(&mut engine, 1, "1");
            cancel(&mut engine, 2, &["own"]);
            assert_eq!(sent(&mut engine), ["a1:1"], "{how}");
            answer(&mut engine, 1, how);
            ended(&mut engine);
            assert_eq!(sent(&mut engine), ["c2:own"], "{how}");
            answer(&mut engine, 2, "ok");
            assert_eq!(ended(&mut engine), [(2, end.to_owned())], "{how}");
        }
        // A cancel of the stop alone does not end the entry's, nor name it.
        let mut engine = with_orders(&[entry, stop]);
        cancel(&mut engine, 1, &[stop]);
        cancel(&mut engine, 2, &[entry]);
        answer(&mut engine, 1, "now 1__stop_loss");
        ended(&mut engine);
        assert_eq!(sent(&mut engine), ["c1:1__stop_loss", "c2:1"]);
    }

    /// Legs with IDs of their own go with their entry, also when it has another ID now: they are
    /// neither asked for beside it nor told as a stop that stays.
    #[cfg(feature = "cancel-split")]
    #[test]
    fn a_cancel_all_takes_the_legs_of_a_changed_entry_with_it() {
        let leg = |parent: &str| {
            format!(r#""type":"stop_market","side":"sell","reduceOnly":true,"parentId":"{parent}""#)
        };
        for old_leg_ends in [true, false] {
            let mut engine = with_orders(&["1"]);
            list(&mut engine, "own", &leg("1"));
            amend(&mut engine, 1, "1");
            cancel_all(&mut engine, 2);
            assert_eq!(sent(&mut engine), ["a1:1"]);
            end_row(&mut engine, "1");
            if old_leg_ends {
                end_row(&mut engine, "own");
            }
            list(&mut engine, "4", r#""type":"limit","side":"buy""#);
            list(&mut engine, "new", &leg("4"));
            answer(&mut engine, 1, "now 4");
            assert_eq!(ended(&mut engine), [(1, "done".into())]);
            assert_eq!(sent(&mut engine), ["s2:A"]);
            answer(&mut engine, 2, "ok");
            assert_eq!(ended(&mut engine), [(2, "done".into())]);
        }
    }

    /// A hosted cancel that waits still needs its host's authority when its turn comes.
    #[cfg(all(feature = "cancel-split", not(target_arch = "wasm32")))]
    #[test]
    fn a_waiting_cancel_asks_for_its_authority_when_its_turn_comes() {
        for all in [false, true] {
            for withdrawn in [false, true] {
                let case = format!("all {all}, withdrawn {withdrawn}");
                let mut engine = with_orders(&["1"]);
                amend(&mut engine, 1, "1");
                let host = crate::test_support::Revocable::default();
                assert!(engine.set_command_authority(0., 2, host.authority()));
                if all {
                    cancel_all(&mut engine, 2);
                } else {
                    cancel(&mut engine, 2, &["1"]);
                }
                sent(&mut engine);
                assert!(
                    engine.has_command_authority(2),
                    "{case}: kept while it waits"
                );
                if withdrawn {
                    engine.clear_command_authority(2);
                }
                answer(&mut engine, 1, "now 1");
                let last = ended(&mut engine);
                let expected: &[&str] = match (withdrawn, all) {
                    (true, _) => &[],
                    (_, true) => &["s2:A"],
                    _ => &["c2:1"],
                };
                assert_eq!(sent(&mut engine), expected, "{case}");
                let end = last.iter().find(|(id, _)| *id == 2);
                let end = end.map(|(_, end)| end.as_str());
                assert_eq!(end, withdrawn.then_some("NotSent"), "{case}");
            }
        }
    }

    /// TEAL-488: a reduce-only order passes the uncertain-placement fence exactly
    /// where the published record says the venue keeps its shape from opening, for
    /// every order kind, and never on a spot or unknown market. `closing_orders_only_close`
    /// covers the plain shapes alone (TEAL-1409).
    #[cfg(feature = "order-locks")]
    #[test]
    fn the_fence_admits_a_reduce_only_order_exactly_where_the_capability_says() {
        use crate::model::OrderType;
        let kinds = [
            (OrderType::Market, "market"),
            (OrderType::Limit, "limit"),
            (OrderType::Conditional, "conditional"),
            (OrderType::StopLoss, "stop_market"),
            (OrderType::TakeProfit, "take_profit_market"),
            (OrderType::TrailingStopLoss, "trailing_stop_market"),
        ];
        for (enforces, closes) in [(false, false), (true, false), (false, true)] {
            for scoped in [false, true] {
                for (kind, wire) in kinds {
                    for (symbol, is_spot) in [("A", Some(false)), ("S", Some(true)), ("U", None)] {
                        let mut engine = frame_engine();
                        engine.venue.enforces_reduce_only = enforces;
                        engine.venue.closing_orders_only_close = closes;
                        engine.venue.scoped = scoped;
                        let mut markets = Vec::new();
                        if let Some(is_spot) = is_spot {
                            let mut market: crate::model::Market =
                                serde_json::from_value(serde_json::json!({
                                    "id": symbol, "symbol": symbol, "base": symbol, "quote": "USD",
                                    "active": true,
                                    "precision": {"amount": 1, "price": 1},
                                    "limits": {"amount": {"min": 1, "max": 100},
                                               "leverage": {"min": 1, "max": 10}}
                                }))
                                .unwrap();
                            market.is_spot = Some(is_spot);
                            markets.push(market);
                        }
                        engine.store.set_markets(markets);
                        engine.handle(0., Event::Command(held_place(1, symbol)));
                        engine.handle(
                            1.,
                            Event::WsMessage {
                                socket: SocketId(1),
                                text: "complete:1:unknown",
                            },
                        );
                        assert!(engine.io.core.order_locks.uncertain(symbol));
                        engine.drain_actions().for_each(drop);
                        let mut close: crate::model::PlaceOrderOpts =
                            serde_json::from_value(serde_json::json!({
                                "symbol": symbol, "type": wire, "side": "sell", "amount": 1,
                                "price": 90, "triggerPrice": 90, "reduceOnly": true
                            }))
                            .unwrap();
                        // This venue takes no triggered entries: one is refused before the fence.
                        if matches!(kind, OrderType::Market | OrderType::Limit) {
                            close.trigger_price = None;
                        }
                        assert_eq!(close.kind, kind);
                        let published = engine
                            .capabilities()
                            .reduce_only_enforced(&engine.store, &close);
                        let plain =
                            !matches!(kind, OrderType::Conditional | OrderType::TrailingStopLoss);
                        assert_eq!(
                            published,
                            (enforces || closes && plain) && is_spot == Some(false)
                        );
                        engine.handle(
                            0.,
                            Event::Command(Command::PlaceOrders {
                                command: 2,
                                orders: vec![close],
                            }),
                        );
                        let refusals: Vec<_> = engine
                            .drain_actions()
                            .filter_map(|a| match a {
                                Action::Notice(Notice::CommandFailed { command: 2, error }) => {
                                    Some((error.outcome, error.legacy_text().to_string()))
                                }
                                _ => None,
                            })
                            .collect();
                        let case = format!(
                            "{kind:?} on {symbol}, enforces {enforces}, closes {closes}, scoped {scoped}"
                        );
                        // Any other refusal would pass for an admitted order without testing the fence.
                        assert_eq!(refusals.is_empty(), published, "{case}: {refusals:?}");
                        assert!(
                            refusals.iter().all(|(outcome, text)| {
                                *outcome == Some(crate::Outcome::NotSent)
                                    && text.contains("An earlier order hasn’t been confirmed")
                            }),
                            "{case}: {refusals:?}"
                        );
                    }
                }
            }
        }
    }

    #[cfg(feature = "order-locks")]
    #[test]
    fn an_unknown_write_fences_its_symbols_on_a_venue_without_lock_scopes() {
        let mut engine = frame_engine();
        engine.venue.scoped = false;
        engine.venue.symbol_amend = true;
        // Rule 5: pin the new display prefix; NotSent and zero venue dispatch remain required.
        let refused = |engine: &mut Engine<StreamVenue>, id: u32| {
            engine.drain_actions().any(|a| {
                matches!(a, Action::Notice(Notice::CommandFailed { command, error })
                    if command == id
                        && error.outcome == Some(crate::Outcome::NotSent)
                        && error.legacy_text().contains("An earlier order hasn’t been confirmed"))
            })
        };
        let unknown = |engine: &mut Engine<StreamVenue>, id: u32| {
            engine.handle(
                1.,
                Event::WsMessage {
                    socket: SocketId(1),
                    text: &format!("complete:{id}:unknown"),
                },
            );
        };
        // A placement refused later in admission (options) leaves no mark.
        let mut options = held_place(9, "A");
        if let Command::PlaceOrders { orders, .. } = &mut options {
            orders[0].implied_volatility = Some(0.5);
        }
        engine.handle(0., Event::Command(options));
        engine.drain_actions().for_each(drop);
        assert_eq!(engine.io.core.order_locks.marked(), 0);
        assert!(!engine.io.core.order_locks.uncertain("A"));
        let stale = engine.io.core.order_locks.token();
        engine.handle(0., Event::Command(held_place(1, "A")));
        unknown(&mut engine, 1);
        assert!(engine.io.core.order_locks.uncertain("A"));
        assert!(
            !engine.io.core.order_locks.uncertain("B"),
            "only the placement's own symbols"
        );
        assert!(
            engine.reconcile_timer.is_some(),
            "the Unknown write queues its reconcile at once"
        );
        engine.drain_actions().for_each(drop);
        let admitted = engine.venue.commands.len();
        // A retry on the symbol is refused NotSent and never reaches the venue.
        engine.handle(0., Event::Command(held_place(2, "A")));
        assert!(refused(&mut engine, 2));
        assert_eq!(engine.venue.commands.len(), admitted);
        // Neither a cancel by ID nor cancel-all can place an order: both are admitted.
        let cancel_all = Command::CancelSymbolOrders {
            command: 12,
            symbol: "A".into(),
        };
        engine.handle(
            0.,
            Event::Command(Command::CancelOrders {
                command: 11,
                ids: vec!["resting".into()],
            }),
        );
        assert!(!refused(&mut engine, 11));
        engine.handle(0., Event::Command(cancel_all));
        assert!(!refused(&mut engine, 12));
        assert_eq!(
            engine.venue.commands.len(),
            admitted + 2,
            "both cancels reach the venue"
        );
        let admitted = engine.venue.commands.len();
        // Another symbol is admitted; a definitive failure marks nothing.
        engine.handle(0., Event::Command(held_place(3, "B")));
        complete_held(&mut engine, 3, true);
        assert!(!engine.io.core.order_locks.uncertain("B"));
        // An amend whose outcome is Unknown fences its symbol too.
        engine.handle(
            0.,
            Event::Command(Command::AmendOrderWithSymbol {
                command: 4,
                id: "resting".into(),
                symbol: "C".into(),
                price: Some(101.),
                amount: None,
            }),
        );
        unknown(&mut engine, 4);
        assert!(engine.io.core.order_locks.uncertain("C"));
        // A stale read cannot release; a fresh read can, and the retry is admitted.
        engine.io.core.order_locks.reconciled(None, stale);
        engine.drain_actions().for_each(drop);
        engine.handle(0., Event::Command(held_place(5, "A")));
        assert!(refused(&mut engine, 5), "a stale read does not release");
        let fresh = engine.io.core.order_locks.token();
        engine.io.core.order_locks.reconciled(None, fresh);
        engine.handle(0., Event::Command(held_place(6, "A")));
        assert!(!refused(&mut engine, 6));
        assert_eq!(engine.venue.commands.len(), admitted + 3);
    }

    #[cfg(feature = "order-locks")]
    #[test]
    fn cancel_all_waits_for_overlapping_places_and_duplicate_ids_do_not_unlock() {
        let mut engine = frame_engine();
        engine.handle(0., Event::Command(held_place(1, "A")));
        engine.handle(
            0.,
            Event::Command(Command::CancelSymbolOrders {
                command: 2,
                symbol: "A".into(),
            }),
        );
        assert_eq!(
            engine.venue.commands.len(),
            1,
            "cancel-all cannot miss in-flight placement"
        );
        engine.handle(
            0.,
            Event::Command(Command::CancelOrders {
                command: 1,
                ids: vec!["unrelated".into()],
            }),
        );
        engine.handle(
            0.,
            Event::Command(Command::CancelSymbolOrders {
                command: 2,
                symbol: "B".into(),
            }),
        );
        engine.handle(0., Event::Command(held_place(3, "B")));
        assert_eq!(
            engine.venue.commands.len(),
            2,
            "unrelated market may place while cancellation waits"
        );
        complete_held(&mut engine, 1, false);
        engine.drain_actions().for_each(drop);
        assert_eq!(
            engine.venue.commands.len(),
            3,
            "waiting cancel-all dispatches after ACK"
        );
        engine.handle(0., Event::Command(held_place(4, "A")));
        assert_eq!(
            engine.venue.commands.len(),
            3,
            "replacement placement cannot escape active cancel-all scope"
        );
        complete_held(&mut engine, 2, false);
        engine.handle(0., Event::Command(held_place(5, "A")));
        assert_eq!(engine.venue.commands.len(), 4);
    }

    #[cfg(feature = "order-locks")]
    #[test]
    fn a_resent_batch_leaves_nothing_behind_of_the_orders_it_would_not_send() {
        let mut engine = frame_engine();
        let market: crate::model::Market = serde_json::from_value(serde_json::json!({
            "id": "A", "symbol": "A", "base": "A", "quote": "USD", "active": true,
            "precision": {"amount": 1, "price": 1},
            "limits": {"amount": {"min": 2, "max": 100}, "leverage": {"min": 1, "max": 10}}
        }))
        .unwrap();
        engine.store.set_markets(vec![market]);
        let batch = || {
            let orders = serde_json::json!([
                {"symbol": "A", "type": "market", "side": "sell", "amount": 5, "reduceOnly": true},
                {"symbol": "A", "type": "limit", "side": "buy", "amount": 1, "price": 100}
            ]);
            Event::Command(Command::PlaceOrders {
                command: 1,
                orders: serde_json::from_value(orders).unwrap(),
            })
        };
        engine.handle(0., batch());
        assert_eq!(engine.io.core.held_openings.len(), 1);
        engine.handle(0., batch());
        assert_eq!(engine.venue.commands.len(), 1, "the live command goes on");
        assert_eq!(engine.io.core.held_openings.len(), 1);
        complete_held(&mut engine, 1, false);
        assert_eq!(engine.io.core.held_openings.len(), 0);
    }

    /// The `order.size_sent` events of `engine`, and whether `command` was refused.
    #[cfg(feature = "order-locks")]
    fn sizes_told(engine: &mut Engine<StreamVenue>, command: u32) -> (usize, bool) {
        let actions: Vec<_> = engine.drain_actions().collect();
        let told = |action: &&Action| {
            matches!(action, Action::Notice(Notice::Event(event))
                if event.code == log_code::ORDER_SIZE_SENT)
        };
        let refused = actions.iter().any(|action| {
            matches!(action, Action::Notice(Notice::CommandFailed { command: id, .. }) if *id == command)
        });
        (actions.iter().filter(told).count(), refused)
    }

    /// TEAL-1400: an order or edit the engine refuses has no sent size.
    #[cfg(feature = "order-locks")]
    #[test]
    fn a_size_is_told_only_when_the_venue_gets_the_command() {
        let sized = |command: u32, symbol: &str| {
            crate::command::decode_command(&format!(
                r#"{{"op":"placeOrders","command":{command},"orders":[{{"symbol":"{symbol}","type":"limit","side":"buy","price":100,"size":{{"unit":"base","value":5}}}}]}}"#
            ))
            .unwrap()
        };
        let mut engine = frame_engine();
        let listed = |symbol: &str| -> crate::model::Market {
            serde_json::from_value(serde_json::json!({
                "id": symbol, "symbol": symbol, "base": symbol, "quote": "USD", "active": true,
                "precision": {"amount": 1, "price": 1},
                "limits": {"amount": {"min": 1, "max": 100}, "leverage": {"min": 1, "max": 10}}
            }))
            .unwrap()
        };
        engine.store.set_markets(vec![listed("A"), listed("B")]);
        engine.handle(0., Event::Command(held_place(1, "A")));
        engine.io.core.order_locks.note_write();
        complete_held(&mut engine, 1, true);
        assert!(engine.io.core.order_locks.uncertain("A"));
        let _ = engine.drain_actions().count();

        engine.handle(0., Event::Command(sized(2, "A")));
        assert_eq!(
            sizes_told(&mut engine, 2),
            (0, true),
            "refused by the fence"
        );
        engine.handle(0., Event::Command(sized(3, "B")));
        assert_eq!(sizes_told(&mut engine, 3), (1, false), "the venue has it");

        complete_held(&mut engine, 3, false);

        // A stop is not moved to where the market already is.
        engine.store.set_tickers(vec![crate::model::Ticker {
            id: "B".into(),
            symbol: "B".into(),
            last: 75.,
            mark: 75.,
            index: 75.,
            ..Default::default()
        }]);
        engine.store.upsert_order(crate::model::Order {
            id: "stop".into(),
            parent_id: None,
            status: crate::model::OrderStatus::Open,
            symbol: "B".into(),
            kind: crate::model::OrderType::StopLoss,
            side: crate::model::OrderSide::Sell,
            price: 70.,
            amount: 5.,
            filled: 0.,
            remaining: 5.,
            reduce_only: true,
            close: None,
            client_order_id: None,
            time_in_force: None,
            last_update: 0.,
            trigger_type: None,
            take_profit: None,
            stop_loss: None,
            extra: None,
        });
        let amend = r#"{"op":"amendOrderSize","command":4,"id":"stop","symbol":"B","price":80,"size":{"unit":"base","value":3}}"#;
        engine.handle(
            0.,
            Event::Command(crate::command::decode_command(amend).unwrap()),
        );
        let actions: Vec<_> = engine.drain_actions().collect();
        assert!(
            actions.iter().any(|action| matches!(action,
                Action::Notice(Notice::CommandFailed { command: 4, error })
                    if error.cause_code == Some(crate::ErrorCause::ProtectiveAmendRefused))),
            "{actions:?}"
        );
        assert!(
            !format!("{actions:?}").contains("order.size_sent"),
            "{actions:?}"
        );
        assert!(engine.io.core.untold_sizes.is_empty());
    }

    #[cfg(feature = "cancel-split")]
    #[test]
    fn cancel_all_after_a_failed_sent_place_goes_out_and_says_what_it_cannot_reach() {
        let mut engine = frame_engine();
        let cancel_all = |engine: &mut Engine<StreamVenue>, command| {
            let symbol = "A".into();
            let cancel = Command::CancelSymbolOrders { command, symbol };
            engine.handle(0., Event::Command(cancel));
        };
        // Commands that ended "not confirmed" for this reason, and those that ended done.
        let ended = |engine: &mut Engine<StreamVenue>| {
            let (mut unconfirmed, mut done) = (Vec::new(), Vec::new());
            for action in engine.drain_actions() {
                match action {
                    Action::Notice(Notice::CommandFailed { command, error })
                        if error.message == crate::error::UNCERTAIN_AFTER_CANCEL_ALL =>
                    {
                        assert_eq!(error.outcome, Some(crate::Outcome::Unknown));
                        unconfirmed.push(command);
                    }
                    Action::Notice(Notice::CommandDone { command, .. }) => done.push(command),
                    _ => {}
                }
            }
            (unconfirmed, done)
        };
        engine.handle(0., Event::Command(held_place(1, "A")));
        engine.io.core.order_locks.note_write();
        let stale_read = engine.io.core.order_locks.token();
        cancel_all(&mut engine, 2);
        assert_eq!(engine.venue.commands.len(), 1, "it waits for the placement");
        // A snapshot while the write is still in flight cannot prove absence.
        engine.io.core.order_locks.reconciled(Some("A"), stale_read);
        complete_held(&mut engine, 1, true);
        // The placement's own end.
        engine.drain_actions().for_each(drop);
        assert_eq!(engine.venue.commands.len(), 2, "the queued one goes out");
        complete_held(&mut engine, 2, false);
        cancel_all(&mut engine, 3);
        assert_eq!(engine.venue.commands.len(), 3, "and so does a later one");
        complete_held(&mut engine, 3, false);
        assert_eq!(ended(&mut engine), (vec![2, 3], vec![]));
        assert!(
            engine.io.core.order_locks.uncertain("A"),
            "a cancel-all proves nothing about the unconfirmed order"
        );
        engine
            .io
            .core
            .order_locks
            .reconciled(Some("B"), engine.io.core.order_locks.token());
        assert!(engine.io.core.order_locks.uncertain("A"));
        engine.io.core.order_locks.reconciled(Some("A"), stale_read);
        assert!(
            engine.io.core.order_locks.uncertain("A"),
            "pre-write snapshot cannot clear uncertainty"
        );
        // A read that lifts the fence while it runs may show the order open.
        cancel_all(&mut engine, 6);
        engine
            .io
            .core
            .order_locks
            .reconciled(Some("A"), engine.io.core.order_locks.token());
        complete_held(&mut engine, 6, false);
        assert_eq!(ended(&mut engine), (vec![6], vec![]));
        cancel_all(&mut engine, 4);
        complete_held(&mut engine, 4, false);
        assert_eq!(ended(&mut engine), (vec![], vec![4]), "nothing is left");
        // A preflight failure without a dispatched write does not poison its market.
        engine.handle(0., Event::Command(held_place(5, "B")));
        complete_held(&mut engine, 5, true);
        assert!(!engine.io.core.order_locks.uncertain("B"));
    }

    /// An engine with a reduce-only sell stop `one` of size 2 on perp `A`, `change`d first.
    #[cfg(feature = "order-locks")]
    fn engine_with_stop(change: impl Fn(&mut crate::model::Order)) -> Engine<StreamVenue> {
        engine_with_stop_on(false, change)
    }

    #[cfg(feature = "order-locks")]
    fn engine_with_stop_on(
        spot: bool,
        change: impl Fn(&mut crate::model::Order),
    ) -> Engine<StreamVenue> {
        let mut engine = frame_engine();
        engine.store.set_markets(vec![
            serde_json::from_value(serde_json::json!({
                "id": "A", "symbol": "A", "base": "A", "quote": "USD", "active": true,
                "isSpot": spot,
                "precision": {"amount": 1, "price": 1},
                "limits": {"amount": {"min": 1, "max": 100}, "leverage": {"min": 1, "max": 10}}
            }))
            .unwrap(),
        ]);
        let mut stop = serde_json::from_value(serde_json::json!({
            "id": "one", "status": "open", "symbol": "A", "type": "stop_market", "side": "sell",
            "price": 90, "amount": 2, "filled": 0, "remaining": 2, "reduceOnly": true,
            "lastUpdate": 0
        }))
        .expect("stop fixture");
        change(&mut stop);
        engine.store.set_orders(vec![stop]);
        engine
    }

    /// Place command 1 on `A` and lose its answer.
    #[cfg(feature = "order-locks")]
    fn lose(engine: &mut Engine<StreamVenue>, command: Command) {
        let id = command.completion_id().unwrap();
        engine.handle(0., Event::Command(command));
        engine.handle(
            1.,
            Event::WsMessage {
                socket: SocketId(1),
                text: &format!("complete:{id}:unknown"),
            },
        );
        assert!(engine.io.core.order_locks.uncertain("A"));
        engine.drain_actions().for_each(drop);
    }

    /// Move stop `id` as command 9: `None` when it reached the venue, else its refusal.
    #[cfg(feature = "order-locks")]
    fn move_stop(
        engine: &mut Engine<StreamVenue>,
        id: &str,
        amount: Option<f64>,
    ) -> Option<String> {
        let sent = engine.venue.commands.len();
        engine.handle(
            2.,
            Event::Command(Command::AmendOrder {
                command: 9,
                id: id.into(),
                price: Some(91.),
                amount,
            }),
        );
        let refusal = engine.drain_actions().find_map(|action| match action {
            Action::Notice(Notice::CommandFailed { command: 9, error }) => {
                assert_eq!(error.outcome, Some(crate::Outcome::NotSent));
                assert_eq!(error.cause_code, Some(crate::ErrorCause::OrderFenced));
                Some(error.legacy_text().to_string())
            }
            _ => None,
        });
        assert_eq!(refusal.is_none(), engine.venue.commands.len() > sent);
        refusal
    }

    /// TEAL-1409: a stop that only closes moves while another order is unconfirmed; every
    /// condition it needs is refused on its own.
    #[cfg(feature = "order-locks")]
    #[test]
    fn a_closing_stop_moves_while_another_order_is_unconfirmed() {
        use crate::model::{Order, OrderType};
        type Change = fn(&mut Order);
        let same: Change = |_| {};
        let whole: Change = |stop| (stop.amount, stop.remaining) = (0., 0.);
        let part_filled: Change = |stop| (stop.filled, stop.remaining) = (1., 1.);
        let cases: [(Change, Option<f64>, bool, &str); 11] = [
            (same, None, true, "a price move"),
            (
                |stop| stop.kind = OrderType::TakeProfit,
                None,
                true,
                "a take profit",
            ),
            (whole, None, true, "a whole-position stop"),
            (same, Some(1.), true, "a smaller size"),
            (same, Some(3.), false, "a larger size"),
            (whole, Some(1.), false, "a size for a whole stop"),
            (
                |stop| stop.reduce_only = false,
                None,
                false,
                "a stop not proven to close",
            ),
            (part_filled, None, false, "a stop that has begun filling"),
            (|stop| stop.kind = OrderType::Limit, None, false, "a limit"),
            (
                |stop| stop.kind = OrderType::TrailingStopLoss,
                None,
                false,
                "a trailing stop",
            ),
            (
                |stop| stop.parent_id = Some("entry".into()),
                None,
                false,
                "an attached leg",
            ),
        ];
        for scoped in [false, true] {
            for (change, amount, moves, what) in &cases {
                let mut engine = engine_with_stop(change);
                engine.venue.scoped = scoped;
                lose(&mut engine, held_place(1, "A"));
                let refusal = move_stop(&mut engine, "one", *amount);
                assert_eq!(refusal.is_none(), *moves, "{what}, {scoped}: {refusal:?}");
            }
            let mut engine = engine_with_stop_on(true, same);
            engine.venue.scoped = scoped;
            lose(&mut engine, held_place(1, "A"));
            assert!(move_stop(&mut engine, "one", None).is_some(), "a spot stop");
            let mut engine = engine_with_stop(same);
            engine.venue.scoped = scoped;
            engine.venue.moves_in_place = false;
            lose(&mut engine, held_place(1, "A"));
            assert!(
                move_stop(&mut engine, "one", None).is_some(),
                "the venue cancels first"
            );
        }
    }

    /// Orders that may be the unconfirmed one never move, and a move that loses its own
    /// answer becomes one of them.
    #[cfg(feature = "order-locks")]
    #[test]
    fn a_stop_that_may_be_the_unconfirmed_order_does_not_move() {
        let stop = |id: &str, engine: &Engine<StreamVenue>| {
            let mut stop = engine.store.orders()[0].clone();
            stop.id = id.into();
            stop
        };
        let mut engine = engine_with_stop(|_| {});
        let other = stop("other", &engine);
        engine.store.set_orders(vec![stop("one", &engine), other]);
        let edit = Command::AmendOrder {
            command: 1,
            id: "one".into(),
            price: Some(92.),
            amount: None,
        };
        lose(&mut engine, edit);
        assert!(move_stop(&mut engine, "one", None).is_some(), "itself");
        assert_eq!(move_stop(&mut engine, "other", None), None);
        // Its answer is lost too: now neither can be told apart, and one listed only since
        // the hold began never could.
        complete_unknown(&mut engine, 9);
        engine.drain_actions().for_each(drop);
        let late = stop("late", &engine);
        engine
            .store
            .set_orders(vec![stop("one", &engine), stop("other", &engine), late]);
        for id in ["one", "other", "late"] {
            let refusal = move_stop(&mut engine, id, None).expect(id);
            assert!(refusal.starts_with("An earlier order"), "{id}: {refusal}");
        }
        // A whole-position stop may replace the one already there.
        let mut engine = engine_with_stop(|stop| (stop.amount, stop.remaining) = (0., 0.));
        let whole = serde_json::from_value(serde_json::json!({
            "symbol": "A", "type": "stop_market", "side": "sell", "amount": 0, "price": 80,
            "reduceOnly": true
        }));
        let place = Command::PlaceOrders {
            command: 1,
            orders: vec![whole.unwrap()],
        };
        lose(&mut engine, place);
        assert!(move_stop(&mut engine, "one", None).is_some());
        // Nor beside an entry whose own stop covers the position.
        for (stop_loss, covers, moves) in [
            (Some(80.), true, false),
            (Some(80.), false, true),
            (None, true, true),
        ] {
            let mut engine = engine_with_stop(|_| {});
            engine.venue.entry_stop_covers = covers;
            let mut place = held_place(1, "A");
            let Command::PlaceOrders { orders, .. } = &mut place else {
                unreachable!()
            };
            orders[0].stop_loss = stop_loss;
            lose(&mut engine, place);
            let refusal = move_stop(&mut engine, "one", None);
            assert_eq!(
                refusal.is_none(),
                moves,
                "{stop_loss:?} {covers}: {refusal:?}"
            );
        }
    }

    #[cfg(feature = "cancel-split")]
    #[test]
    fn cancel_all_reports_when_an_order_is_still_being_confirmed() {
        use crate::model::OrderStatus;
        for symbol in ["A", ""] {
            // `answer`: what the placement hears before the cancel-all ends.
            // `row`: the status its order has by then.
            let accepted = Some(r#"["9"]"#);
            for (answer, row, confirmed) in [
                // It waits for the placement.
                (None, None, None),
                (Some("unknown"), None, Some(false)),
                (Some("error"), None, Some(false)),
                (Some("refused"), None, Some(true)),
                (Some("ok"), None, Some(false)),
                // Cancelled by its ID.
                (accepted, None, Some(true)),
                (accepted, Some(OrderStatus::Open), Some(true)),
                (accepted, Some(OrderStatus::Canceled), Some(true)),
                (accepted, Some(OrderStatus::Closed), Some(true)),
            ] {
                let mut engine = engine_with_stop(|stop| stop.id = "9".into());
                let mut rows = engine.store.orders().to_vec();
                rows.retain_mut(|own| {
                    row.is_some_and(|status| {
                        own.status = status;
                        true
                    })
                });
                engine.store.set_orders(rows);
                engine.venue.scoped = false;
                engine.handle(0., Event::Command(held_place(1, "A")));
                engine.handle(0., Event::Command(held_place(2, "B")));
                complete_held(&mut engine, 2, false);
                let cancel = Command::CancelSymbolOrders {
                    command: 3,
                    symbol: symbol.into(),
                };
                engine.handle(0., Event::Command(cancel));
                if let Some(answer) = answer {
                    engine.handle(
                        1.,
                        Event::WsMessage {
                            socket: SocketId(1),
                            text: &format!("complete:1:{answer}"),
                        },
                    );
                }
                engine.drain_actions().for_each(drop);
                complete_held(&mut engine, 3, false);
                let first = engine.venue.commands.len();
                let _ = engine.has_actions();
                let mut out: Vec<_> = engine.drain_actions().collect();
                if engine.venue.commands.len() > first {
                    let last = engine.venue.commands.last();
                    assert!(
                        matches!(last, Some(Command::CancelOrders { ids, .. }) if ids == &["9"])
                    );
                    complete_held(&mut engine, 3, false);
                    out.extend(engine.drain_actions());
                }
                let ended = out.into_iter().find_map(|action| match action {
                    Action::Notice(Notice::CommandDone { command: 3, .. }) => Some(true),
                    Action::Notice(Notice::CommandFailed { command: 3, error }) => {
                        assert_eq!(error.message, crate::error::UNCERTAIN_AFTER_CANCEL_ALL);
                        assert_eq!(error.outcome, Some(crate::Outcome::Unknown));
                        Some(false)
                    }
                    _ => None,
                });
                assert_eq!(ended, confirmed, "{symbol:?}, {answer:?}, {row:?}");
            }
        }
    }

    #[cfg(feature = "order-locks")]
    fn complete_unknown(engine: &mut Engine<StreamVenue>, command: u32) {
        engine.handle(
            3.,
            Event::WsMessage {
                socket: SocketId(1),
                text: &format!("complete:{command}:unknown"),
            },
        );
    }

    /// The refusal says the old stop stands, and offers a second one only where the fence
    /// would let it through.
    #[cfg(feature = "order-locks")]
    #[test]
    fn a_refused_stop_move_says_what_the_trader_still_has() {
        for (kind, what) in [
            (crate::model::OrderType::StopLoss, "stop"),
            (crate::model::OrderType::TakeProfit, "take profit"),
        ] {
            for (enforces, closes) in [(false, false), (true, false), (false, true)] {
                let mut engine = engine_with_stop(|stop| stop.kind = kind);
                engine.venue.moves_in_place = false;
                engine.venue.enforces_reduce_only = enforces;
                engine.venue.closing_orders_only_close = closes;
                lose(&mut engine, held_place(1, "A"));
                let add = if enforces || closes {
                    format!(" You can add a new {what}, then cancel the old one.")
                } else {
                    String::new()
                };
                assert_eq!(
                    move_stop(&mut engine, "one", None).unwrap(),
                    format!(
                        "Your {what} wasn’t moved, because another order on this coin is still being confirmed. The old {what} is still active.{add}"
                    )
                );
            }
        }
    }

    #[cfg(feature = "order-locks")]
    #[test]
    fn complete_known_partial_outcome_does_not_poison_or_clear_older_uncertainty() {
        let mut engine = frame_engine();
        engine.handle(0., Event::Command(held_place(1, "A")));
        engine.io.core.order_locks.note_write();
        complete_held(&mut engine, 1, true);
        assert!(engine.io.core.order_locks.uncertain("A"));
        // A later placement on the ambiguous symbol is refused at entry, so it
        // can neither duplicate nor clear the earlier one.
        engine.handle(0., Event::Command(held_place(2, "A")));
        assert_eq!(engine.venue.commands.len(), 1);
        engine.handle(0., Event::Command(held_place(3, "B")));
        engine.io.core.order_locks.note_write();
        // Every batch row has either an exact native identity or a definite rejection.
        engine.io.core.order_locks.resolved(3);
        complete_held(&mut engine, 3, true);
        assert!(
            engine.io.core.order_locks.uncertain("A"),
            "known later error cannot clear earlier ambiguous placement"
        );
        assert!(
            !engine.io.core.order_locks.uncertain("B"),
            "definite rejection or complete partial ACK is safe"
        );
        engine.handle(
            0.,
            Event::Command(Command::CancelSymbolOrders {
                command: 4,
                symbol: "B".into(),
            }),
        );
        assert_eq!(engine.venue.commands.len(), 3);
    }

    #[cfg(feature = "order-locks")]
    #[test]
    fn an_uncertain_placement_fences_later_placements_and_amends_until_reconciled() {
        let mut engine = frame_engine();
        let message = |engine: &mut Engine<StreamVenue>, text| {
            engine.handle(
                0.,
                Event::WsMessage {
                    socket: SocketId(1),
                    text,
                },
            );
        };
        let request = |engine: &mut Engine<StreamVenue>| {
            engine
                .drain_actions()
                .find_map(|a| match a {
                    Action::Http(request) => Some(request.id),
                    _ => None,
                })
                .unwrap()
        };
        // Rule 5: pin the new display prefix; NotSent and zero venue dispatch remain required.
        let refused = |engine: &mut Engine<StreamVenue>, id: u32| {
            engine.drain_actions().any(|a| {
                matches!(a, Action::Notice(Notice::CommandFailed { command, error })
                    if command == id
                        && error.outcome == Some(crate::Outcome::NotSent)
                        && error.legacy_text().contains("An earlier order hasn’t been confirmed"))
            })
        };
        engine.handle(0., Event::Command(held_place(1, "A")));
        message(&mut engine, "write-order");
        request(&mut engine);
        complete_held(&mut engine, 1, true);
        assert!(engine.io.core.order_locks.uncertain("A"));
        assert!(
            !engine.io.core.reconcile_due.is_empty() || engine.drain_actions().count() > 0,
            "the Unknown placement queues its reconcile at once"
        );
        engine.drain_actions().for_each(drop);
        let admitted = engine.venue.commands.len();

        // A retry on the uncertain symbol is refused NotSent, never sent.
        engine.handle(0., Event::Command(held_place(2, "A")));
        assert!(refused(&mut engine, 2), "a placement retry is fenced");
        // An unroutable amend may target the uncertain symbol.
        let amend = Command::AmendOrder {
            command: 3,
            id: "resting".into(),
            price: Some(101.),
            amount: None,
        };
        engine.handle(0., Event::Command(amend));
        assert!(refused(&mut engine, 3), "an amend is fenced");
        assert_eq!(engine.venue.commands.len(), admitted);

        // Another symbol, and cancels on this one, are unaffected.
        engine.handle(0., Event::Command(held_place(4, "B")));
        complete_held(&mut engine, 4, false);
        engine.handle(
            0.,
            Event::Command(Command::CancelOrders {
                command: 5,
                ids: vec!["resting".into()],
            }),
        );
        complete_held(&mut engine, 5, false);
        engine.handle(
            0.,
            Event::Command(Command::CancelSymbolOrders {
                command: 6,
                symbol: "A".into(),
            }),
        );
        complete_held(&mut engine, 6, false);
        assert_eq!(engine.venue.commands.len(), admitted + 3);
        engine.drain_actions().for_each(drop);

        // The first successful fresh order read clears the fence.
        message(&mut engine, "read-orders:A");
        let fresh = request(&mut engine);
        engine.handle(
            1.,
            Event::HttpResponse {
                request: fresh,
                response: Response {
                    status: 200,
                    headers: "",
                    body: "[]",
                },
            },
        );
        assert!(!engine.io.core.order_locks.uncertain("A"));
        engine.handle(0., Event::Command(held_place(7, "A")));
        assert_eq!(engine.venue.commands.len(), admitted + 4);
    }

    #[cfg(feature = "order-locks")]
    #[test]
    fn authoritative_order_read_carries_its_dispatch_epoch_through_the_response() {
        let mut engine = frame_engine();
        let message = |engine: &mut Engine<StreamVenue>, text| {
            engine.handle(
                0.,
                Event::WsMessage {
                    socket: SocketId(1),
                    text,
                },
            );
        };
        let request = |engine: &mut Engine<StreamVenue>| {
            engine
                .drain_actions()
                .find_map(|a| match a {
                    Action::Http(request) => Some(request.id),
                    _ => None,
                })
                .unwrap()
        };
        engine.handle(0., Event::Command(held_place(1, "A")));
        message(&mut engine, "write-order");
        request(&mut engine);
        message(&mut engine, "read-orders:A");
        let stale = request(&mut engine);
        complete_held(&mut engine, 1, true);
        let respond = |engine: &mut Engine<StreamVenue>, request| {
            engine.handle(
                1.,
                Event::HttpResponse {
                    request,
                    response: Response {
                        status: 200,
                        headers: "",
                        body: "[]",
                    },
                },
            );
        };
        respond(&mut engine, stale);
        assert!(engine.io.core.order_locks.uncertain("A"));
        engine.handle(0., Event::Command(held_place(2, "A")));
        assert_eq!(engine.venue.commands.len(), 1);
        message(&mut engine, "read-orders:A");
        let fresh = request(&mut engine);
        respond(&mut engine, fresh);
        assert!(!engine.io.core.order_locks.uncertain("A"));
        engine.handle(0., Event::Command(held_place(3, "A")));
        assert_eq!(engine.venue.commands.len(), 2);
    }

    #[cfg(feature = "order-locks")]
    #[test]
    fn symbol_cancel_conflicts_with_uncached_alias_and_unknown_native_ids() {
        let mut engine = frame_engine();
        engine.store.set_markets(vec![market("A"), market("B")]);
        let order = crate::model::Order {
            id: "native".into(),
            parent_id: None,
            status: crate::model::OrderStatus::Open,
            symbol: "A".into(),
            kind: crate::model::OrderType::Limit,
            side: crate::model::OrderSide::Buy,
            price: 100.,
            amount: 1.,
            filled: 0.,
            remaining: 1.,
            reduce_only: false,
            close: None,
            client_order_id: None,
            time_in_force: None,
            last_update: 0.,
            trigger_type: None,
            take_profit: None,
            stop_loss: None,
            extra: None,
        };
        engine.store.upsert_order(order);
        engine.handle(
            0.,
            Event::Command(Command::AmendOrder {
                command: 1,
                id: "native__stop_loss".into(),
                price: Some(101.),
                amount: None,
            }),
        );
        engine.handle(
            0.,
            Event::Command(Command::CancelSymbolOrders {
                command: 2,
                symbol: "A".into(),
            }),
        );
        assert_eq!(
            engine.venue.commands.len(),
            1,
            "virtual alias must inherit underlying order's market"
        );
        engine.handle(
            0.,
            Event::Command(Command::CancelSymbolOrders {
                command: 3,
                symbol: "B".into(),
            }),
        );
        assert_eq!(
            engine.venue.commands.len(),
            2,
            "known alias does not block unrelated market"
        );
        complete_held(&mut engine, 1, false);
        complete_held(&mut engine, 3, false);
        engine.drain_actions().for_each(drop);
        engine.venue.commands.truncate(2);
        engine.handle(
            0.,
            Event::Command(Command::CancelOrders {
                command: 4,
                ids: vec!["uncached".into()],
            }),
        );
        engine.handle(
            0.,
            Event::Command(Command::CancelSymbolOrders {
                command: 5,
                symbol: "B".into(),
            }),
        );
        assert_eq!(
            engine.venue.commands.len(),
            3,
            "unresolved native identity overlaps every symbol-wide mutation"
        );
    }

    #[cfg(feature = "command-tracking")]
    #[test]
    fn command_boundary_allows_startup_but_records_commands_before_dispatch() {
        let mut engine = frame_engine();
        assert!(!engine.has_received_commands());
        engine.start(0.);
        assert!(
            !engine.has_received_commands(),
            "startup is outside the command ID domain"
        );
        engine.handle(
            1.,
            Event::WsOpened {
                socket: SocketId(999),
            },
        );
        assert!(!engine.has_received_commands());
        engine.handle(
            1.,
            Event::PollScaleChanged {
                scale: f64::INFINITY,
            },
        );
        assert!(
            !engine.has_received_commands(),
            "host configuration is outside the command ID domain"
        );
        engine.handle(
            2.,
            Event::Command(Command::SubscribeOrderBook { symbol: "A".into() }),
        );
        assert!(
            engine.has_received_commands(),
            "subscription commands also close the boundary"
        );
        engine.start(3.);
        assert!(
            engine.has_received_commands(),
            "start never resets prior command history"
        );
    }

    fn stream(at: ArrayAt, body: &[u8]) -> StreamVenue {
        let mut engine = crate::test_support::seeded_engine(StreamVenue {
            at,
            rows: Vec::new(),
            body: None,
            failure: None,
            book: None,
            empty_book: Book::default(),
            book_subscribers: 0,
            symbol_amend: false,
            moves_in_place: true,
            entry_stop_covers: false,
            enforces_reduce_only: false,
            closing_orders_only_close: false,
            scoped: true,
            needs_stored: false,
            passes_cancelled: true,
            names_accepted: false,
            needs_list: false,
            short: false,
            whole: None,
            full: false,
            commands: Vec::new(),
        });
        engine.start(0.0);
        let request = engine
            .drain_actions()
            .find_map(|action| match action {
                Action::Http(request) => Some(request.id),
                _ => None,
            })
            .unwrap();
        engine.handle(
            1.0,
            Event::HttpStart {
                request,
                status: 200,
                headers: "",
            },
        );
        for data in body.chunks(1) {
            engine.handle(1.0, Event::HttpChunk { request, data });
        }
        engine.handle(1.0, Event::HttpEnd { request });
        engine.venue
    }

    fn frame_engine() -> Engine<StreamVenue> {
        crate::test_support::seeded_engine(StreamVenue {
            at: ArrayAt::Root,
            rows: Vec::new(),
            body: None,
            failure: None,
            book: Some(Book::default()),
            empty_book: Book::default(),
            book_subscribers: 0,
            symbol_amend: false,
            moves_in_place: true,
            entry_stop_covers: false,
            enforces_reduce_only: false,
            closing_orders_only_close: false,
            scoped: true,
            needs_stored: false,
            passes_cancelled: true,
            names_accepted: false,
            needs_list: false,
            short: false,
            whole: None,
            full: false,
            commands: Vec::new(),
        })
    }

    #[cfg(feature = "order-command-proofs")]
    #[test]
    fn command_fence_lift_requires_a_fresh_read_response() {
        for frame_fed in [false, true] {
            let mut engine = frame_engine();
            if frame_fed {
                engine.set_frame_fed().unwrap();
            }
            let locks = &mut engine.io.core.order_locks;
            locks
                .admit_unscoped(
                    &Command::AmendOrderWithSymbol {
                        command: 7,
                        id: "order".into(),
                        symbol: "A".into(),
                        price: Some(1.),
                        amount: None,
                    },
                    &engine.store,
                    crate::order_locks::Admission::default(),
                )
                .unwrap();
            locks.settle_mark(7, true);
            let epoch = locks.token();
            for token in [None, Some(epoch - 1)] {
                engine.io.core.order_response_token = token;
                Cx {
                    now: 1.,
                    store: &mut engine.store,
                    io: &mut engine.io,
                }
                .order_command_reconciled(7, "A");
                assert!(engine.io.core.order_locks.uncertain("A"));
            }
            engine.io.core.order_response_token = Some(epoch);
            Cx {
                now: 1.,
                store: &mut engine.store,
                io: &mut engine.io,
            }
            .order_command_reconciled(7, "A");
            assert!(!engine.io.core.order_locks.uncertain("A"));
        }
    }

    /// This venue holds a command with no retirable phase. A bulk cancel cannot
    /// retire it, so it keeps its pinned row: it must never run without that row.
    #[test]
    fn a_bulk_cancel_keeps_the_row_of_an_extra_cancel_it_cannot_retire() {
        let mut engine = frame_engine();
        engine.set_frame_fed().unwrap();
        engine.store.set_markets(vec![market("A")]);
        let row = crate::model::Order {
            id: "ui".into(),
            parent_id: None,
            status: crate::model::OrderStatus::Open,
            symbol: "A".into(),
            kind: crate::model::OrderType::Limit,
            side: crate::model::OrderSide::Buy,
            price: 1.,
            amount: 1.,
            filled: 0.,
            remaining: 1.,
            reduce_only: false,
            close: None,
            client_order_id: None,
            time_in_force: None,
            last_update: 0.,
            trigger_type: None,
            take_profit: None,
            stop_loss: None,
            extra: None,
        };
        engine.handle(
            0.,
            Event::Command(Command::CancelVisibleOrder {
                command: 1,
                order: Box::new(row),
            }),
        );
        assert!(matches!(
            engine.venue.commands.last(),
            Some(Command::CancelOrders { command: 1, .. })
        ));
        assert!(engine.store.lost_order("ui").is_some());
        engine.handle(
            0.,
            Event::Command(Command::CancelSymbolOrders {
                command: 2,
                symbol: "A".into(),
            }),
        );
        assert!(
            engine.store.lost_order("ui").is_some(),
            "the held cancel keeps its row"
        );
        assert!(
            !engine
                .drain_actions()
                .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 1, .. })))
        );
    }

    #[test]
    fn account_snapshot_has_complete_empty_private_sections_without_public_tables() {
        let mut engine = frame_engine();
        engine.store.set_markets(vec![market("A")]);
        engine.take_frame(0.);
        engine.store.set_balance(crate::model::Balance {
            used: 1.,
            free: 2.,
            total: 3.,
            upnl: 4.,
        });
        let snapshot = engine.account_snapshot_frame(1.).to_vec();
        let sections = crate::wire::sections(&snapshot).collect::<Vec<_>>();
        // Rule 5: 7b723d8837 adds native requestStats section 35 to snapshots.
        assert_eq!(
            sections.iter().map(|(kind, _)| *kind).collect::<Vec<_>>(),
            [
                section::ORDERS,
                section::POSITIONS,
                section::BALANCE,
                section::SETTINGS,
                section::STATUS,
                section::REQUEST_STATS,
                section::ACCOUNT_READ
            ]
        );
        for kind in [section::ORDERS, section::POSITIONS, section::SETTINGS] {
            let payload = sections.iter().find(|(id, _)| *id == kind).unwrap().1;
            assert_eq!(u32::from_le_bytes(payload[..4].try_into().unwrap()), 0);
        }
        let balance = sections
            .iter()
            .find(|(id, _)| *id == section::BALANCE)
            .unwrap()
            .1;
        assert_eq!(
            balance[..32]
                .as_chunks::<8>()
                .0
                .iter()
                .map(|row| f64::from_le_bytes(*row))
                .collect::<Vec<_>>(),
            [1., 2., 3., 4.]
        );
        assert_eq!(engine.account_snapshot_frame(1.), snapshot);
        assert!(
            engine.take_frame(1.).is_some(),
            "snapshot must leave dirty private state for the stream"
        );
        assert!(engine.take_frame(1.).is_none());
        assert_eq!(
            engine.account_snapshot_frame(1.),
            snapshot,
            "clean state remains readable"
        );
    }

    #[test]
    fn account_snapshot_carries_unflushed_catalog_reordering_before_private_indexes() {
        let mut engine = frame_engine();
        engine.store.set_markets(vec![market("A"), market("B")]);
        engine.take_frame(0.);
        engine.store.set_positions(vec![crate::model::Position {
            id: "A:long".into(),
            symbol: "A".into(),
            side: crate::model::PositionSide::Long,
            entry_price: 10.,
            notional: 20.,
            leverage: 2.,
            margin_type: None,
            position_mode: None,
            unrealized_pnl: 0.,
            realized_pnl: None,
            contracts: 2.,
            liquidation_price: 0.,
            margin_size: None,
            last_update: None,
        }]);
        engine.store.set_markets(vec![market("B"), market("A")]);
        let snapshot = engine.account_snapshot_frame(1.).to_vec();
        let sections = crate::wire::sections(&snapshot).collect::<Vec<_>>();
        assert_eq!(sections[0].0, section::MARKETS);
        let positions = sections
            .iter()
            .find(|(kind, _)| *kind == section::POSITIONS)
            .unwrap()
            .1;
        assert_eq!(u32::from_le_bytes(positions[4..8].try_into().unwrap()), 1);
        assert!(sections.iter().all(|(kind, _)| !matches!(
            *kind,
            section::TICKERS
                | section::TICKER_DELTAS
                | section::BOOK
                | section::CANDLES
                | section::FILLS
        )));
        assert_eq!(engine.account_snapshot_frame(1.), snapshot);
        let normal = engine.take_frame(1.).unwrap().to_vec();
        for kind in [section::MARKETS, section::POSITIONS] {
            assert_eq!(
                crate::wire::sections(&normal)
                    .find(|(id, _)| *id == kind)
                    .unwrap()
                    .1,
                sections.iter().find(|(id, _)| *id == kind).unwrap().1,
                "account read must leave the catalog and private changes pending"
            );
        }
        assert!(engine.take_frame(1.).is_none());
        assert!(
            crate::wire::sections(engine.account_snapshot_frame(1.))
                .all(|(kind, _)| kind != section::MARKETS)
        );
    }

    #[test]
    fn account_snapshot_leaves_public_events_and_ticker_deltas_for_their_normal_flushes() {
        let mut engine = frame_engine();
        engine.store.set_markets(vec![market("A")]);
        engine.store.set_tickers(vec![crate::model::Ticker {
            symbol: "A".into(),
            ..Default::default()
        }]);
        engine.take_frame(0.);
        engine.store.update_ticker("A", |ticker| ticker.last = 99.);
        engine.store.set_balance(crate::model::Balance {
            free: 10.,
            ..Default::default()
        });
        {
            let mut cx = Cx {
                now: 1.,
                store: &mut engine.store,
                io: &mut engine.io,
            };
            cx.book_changed("A");
            cx.candle(
                "A",
                Interval::M1,
                crate::model::Candle {
                    timestamp: 1.,
                    open: 98.,
                    high: 100.,
                    low: 97.,
                    close: 99.,
                    volume: 2.,
                },
            );
            cx.fill(Fill {
                id: None,
                order_id: "9007199254740995".into(),
                symbol: "A".into(),
                side: OrderSide::Buy,
                price: 99.,
                amount: 1.,
            });
        }
        let snapshot = engine.account_snapshot_frame(1.).to_vec();
        assert!(crate::wire::sections(&snapshot).all(|(kind, _)| !matches!(
            kind,
            section::MARKETS
                | section::TICKERS
                | section::TICKER_DELTAS
                | section::BOOK
                | section::BOOK_DELTA
                | section::CANDLES
                | section::FILLS
        )));
        let market = engine.take_market_frame(1.).unwrap().to_vec();
        let kinds = crate::wire::sections(&market)
            .map(|(kind, _)| kind)
            .collect::<Vec<_>>();
        // A fill travels with the store sections, so its flush carries them too.
        for kind in [
            section::BOOK,
            section::CANDLES,
            section::FILLS,
            section::TICKER_DELTAS,
            section::BALANCE,
        ] {
            assert!(kinds.contains(&kind));
        }
        assert!(
            engine.take_market_frame(1.).is_none(),
            "events must flush exactly once"
        );
        assert!(engine.take_frame(1.).is_none());
    }

    #[cfg(feature = "book-deltas")]
    #[test]
    fn account_snapshots_do_not_advance_or_reset_the_book_delta_baseline() {
        use crate::book::BookSide::Bids;
        let mut engine = frame_engine();
        engine.set_book_deltas(true);
        engine.store.set_markets(vec![market("A")]);
        change_book(&mut engine, Bids, 100., 1.);
        engine.take_frame(0.);
        change_book(&mut engine, Bids, 100., 2.);
        engine.account_snapshot_frame(1.);
        let rows = book_sections(engine.take_market_frame(1.).unwrap());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, section::BOOK_DELTA);
        change_book(&mut engine, Bids, 100., 3.);
        engine.account_snapshot_frame(2.);
        change_book(&mut engine, Bids, 100., 2.);
        assert!(
            engine.take_market_frame(2.).is_none(),
            "baseline must remain the last flushed size"
        );
    }

    #[test]
    fn account_identity_on_a_venue_without_it_fails_at_once() {
        let mut engine = frame_engine();
        engine.handle(0.0, Event::Command(Command::FetchAccount { command: 8 }));
        let result = engine.drain_actions().find_map(|action| match action {
            Action::Notice(Notice::CommandFailed { command: 8, error }) => Some(error.message),
            _ => None,
        });
        assert_eq!(
            result.as_deref(),
            Some("This action is not supported on this venue")
        );
    }

    #[test]
    fn venue_actions_default_to_one_shared_rejection() {
        let mut engine = frame_engine();
        engine.handle(
            0.0,
            Event::Command(Command::Venue {
                command: 9,
                action: VenueAction::FetchAccountTier,
            }),
        );
        let error = engine.drain_actions().find_map(|action| match action {
            Action::Notice(Notice::CommandFailed { command: 9, error }) => Some(error.message),
            _ => None,
        });
        assert_eq!(
            error.as_deref(),
            Some("This action is not supported on this venue")
        );
    }

    #[test]
    fn market_only_frames_wait_for_pending_market_identity_without_dropping_events() {
        use crate::model::Candle;
        let mut engine = frame_engine();
        engine.store.set_markets(vec![market("A"), market("B")]);
        engine.take_frame(0.);
        engine.store.set_markets(vec![market("B"), market("A")]);
        engine.handle(
            1.,
            Event::WsMessage {
                socket: SocketId(1),
                text: "A",
            },
        );
        engine.io.core.candles.push((
            "A".into(),
            Interval::M1,
            Candle {
                timestamp: 1.,
                open: 2.,
                high: 3.,
                low: 1.,
                close: 2.5,
                volume: 4.,
            },
        ));
        assert!(engine.take_market_frame(1.).is_none());
        assert_eq!(engine.io.core.changed_books_active, 1);
        assert_eq!(engine.io.core.candles.len(), 1);
        // A pending fill would promote the flush to a full frame (MARKETS first).
        engine.io.core.fills.push((
            Fill {
                id: None,
                order_id: "filled-order".into(),
                symbol: "ORPHAN".into(),
                side: OrderSide::Buy,
                price: 7.,
                amount: 0.25,
            },
            None,
        ));
        let frame = engine.take_frame(2.).unwrap().to_vec();
        let sections: Vec<_> = crate::wire::sections(&frame).collect();
        assert!(sections.iter().any(|(kind, _)| *kind == section::MARKETS));
        assert_eq!(book_markets(&frame), [1]);
        let candles = sections
            .iter()
            .find(|(kind, _)| *kind == section::CANDLES)
            .unwrap()
            .1;
        assert_eq!(u32::from_le_bytes(candles[4..8].try_into().unwrap()), 1);
        let fills = sections
            .iter()
            .find(|(kind, _)| *kind == section::FILLS)
            .unwrap()
            .1;
        assert_eq!(
            u32::from_le_bytes(fills[8..12].try_into().unwrap()),
            crate::wire::NONE
        );
        assert_eq!(
            fills.len(),
            56,
            "one revision-two fill includes identity and financial columns"
        );
        let reference = u32::from_le_bytes(fills[32..36].try_into().unwrap()) as usize;
        let strings = sections
            .iter()
            .find(|(kind, _)| *kind == section::STRINGS)
            .unwrap()
            .1;
        let count = u32::from_le_bytes(strings[..4].try_into().unwrap()) as usize;
        let at = 4 + reference * 4;
        let start = u32::from_le_bytes(strings[at..at + 4].try_into().unwrap()) as usize;
        let end = u32::from_le_bytes(strings[at + 4..at + 8].try_into().unwrap()) as usize;
        let data = 4 + (count + 1) * 4;
        assert_eq!(&strings[data + start..data + end], b"ORPHAN");
        assert!(engine.io.core.fills.is_empty());
        assert!(engine.io.core.candles.is_empty());
        assert_eq!(engine.io.core.changed_books_active, 0);
        assert!(engine.take_market_frame(3.).is_none());
    }

    #[test]
    fn symbol_amend_defaults_to_one_unsupported_reply_without_dispatch_or_state_changes() {
        let mut engine = frame_engine();
        engine.store.set_markets(vec![market("BTC-USDT")]);
        let before = engine.snapshot_frame(1.).to_vec();
        engine.handle(
            1.,
            Event::Command(Command::AmendOrderWithSymbol {
                command: 31,
                id: "unseen".into(),
                symbol: "BTC-USDT".into(),
                price: Some(100.),
                amount: Some(2.),
            }),
        );
        assert!(engine.venue.commands.is_empty());
        let actions = engine.drain_actions().collect::<Vec<_>>();
        assert!(
            matches!(actions.as_slice(), [Action::Notice(Notice::CommandFailed { command: 31, error })] if error.legacy_text().contains("unsupported"))
        );
        assert_eq!(engine.snapshot_frame(1.), before);
        let legacy = Command::SetTickerSymbols {
            symbols: vec!["BTC-USDT".into()],
        };
        engine.handle(1., Event::Command(legacy.clone()));
        assert_eq!(engine.venue.commands, [legacy]);
        assert!(!engine.has_actions());
    }

    #[test]
    fn symbol_amend_opt_in_forwards_the_complete_original_command() {
        let mut engine = frame_engine();
        engine.venue.symbol_amend = true;
        let command = Command::AmendOrderWithSymbol {
            command: 32,
            id: "unseen".into(),
            symbol: "BTC-USDT".into(),
            price: Some(100.),
            amount: Some(2.),
        };
        engine.handle(1., Event::Command(command.clone()));
        assert_eq!(engine.venue.commands, [command]);
        assert!(!engine.has_actions());
    }

    #[test]
    fn unsupported_options_complete_without_reaching_the_venue() {
        let mut engine = frame_engine();
        let query = serde_json::from_str(r#"{"underlying":"BTC","right":"call"}"#).unwrap();
        let commands = [
            Command::FetchOptionChain { command: 1, query },
            Command::FetchOptionChains { command: 2 },
            Command::FetchAccountGreeks { command: 3 },
            Command::PlaceOrders { command: 4, orders: vec![
                serde_json::from_str(r#"{"symbol":"BTCUSDT","type":"market","side":"buy","amount":1}"#).unwrap(),
                serde_json::from_str(r#"{"symbol":"BTC-option","type":"limit","side":"buy","amount":1,"impliedVolatility":0.5}"#).unwrap(),
            ] },
        ];
        for command in commands {
            engine.handle(0.0, Event::Command(command));
        }
        let actions: Vec<_> = engine.drain_actions().collect();
        assert_eq!(actions.len(), 4, "no order or query I/O may escape");
        assert!(engine.venue.commands.is_empty());
        for (index, action) in actions.iter().enumerate() {
            assert!(
                matches!(action, Action::Notice(Notice::CommandFailed { command, error })
                if *command == index as u32 + 1 && error.message.contains("Options are not enabled"))
            );
        }
    }

    pub(super) fn market(symbol: &str) -> crate::model::Market {
        use crate::model::{Limits, Market, MinMax, Precision};
        Market {
            id: symbol.into(),
            symbol: symbol.into(),
            pretty_symbol: None,
            base: symbol.into(),
            quote: "USD".into(),
            active: true,
            precision: Precision {
                amount: 1.,
                price: 1.,
            },
            limits: Limits {
                amount: MinMax { min: 1., max: 100. },
                leverage: MinMax { min: 1., max: 10. },
                price: None,
            },
            contract_size: None,
            is_expiring: None,
            is_inverse: None,
            is_spot: None,
            is_perpetual: None,
            is_read_only: None,
            isolated_only: None,
            reduce_only_market: false,
            taker_fee: None,
            maker_fee: None,
        }
    }

    fn book_markets(frame: &[u8]) -> Vec<u32> {
        crate::wire::sections(frame)
            .filter(|(kind, _)| *kind == section::BOOK)
            .map(|(_, row)| u32::from_le_bytes(row[..4].try_into().unwrap()))
            .collect()
    }

    #[cfg(feature = "book-deltas")]
    fn change_book(
        engine: &mut Engine<StreamVenue>,
        side: crate::book::BookSide,
        price: f64,
        amount: f64,
    ) {
        engine
            .venue
            .book
            .as_mut()
            .unwrap()
            .apply(side, price, amount);
        engine.handle(
            1.,
            Event::WsMessage {
                socket: SocketId(1),
                text: "A",
            },
        );
    }

    #[cfg(feature = "book-deltas")]
    fn book_sections(frame: &[u8]) -> Vec<(u16, Vec<u8>)> {
        crate::wire::sections(frame)
            .filter(|(kind, _)| matches!(*kind, section::BOOK | section::BOOK_DELTA))
            .map(|(kind, payload)| (kind, payload.to_vec()))
            .collect()
    }

    #[cfg(feature = "book-deltas")]
    #[test]
    fn deltas_coalesce_net_changes_and_snapshots_do_not_consume_the_baseline() {
        use crate::book::BookSide::{Asks, Bids};
        let mut engine = frame_engine();
        engine.set_book_deltas(true);
        engine.store.set_markets(vec![market("A")]);
        change_book(&mut engine, Bids, 100., 1.);
        change_book(&mut engine, Asks, 101., 2.);
        assert_eq!(
            book_sections(engine.take_frame(1.).unwrap())[0].0,
            section::BOOK
        );
        change_book(&mut engine, Bids, 100., 3.);
        change_book(&mut engine, Bids, 99., 4.);
        change_book(&mut engine, Asks, 101., 0.);
        assert_eq!(book_sections(engine.snapshot_frame(2.))[0].0, section::BOOK);
        let sections = book_sections(engine.take_market_frame(2.).unwrap());
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].0, section::BOOK_DELTA);
        let payload = &sections[0].1;
        assert_eq!(
            &payload[..16],
            &[0, 0, 0, 0, 2, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0]
        );
        let rows: Vec<_> = payload[16..]
            .as_chunks::<8>()
            .0
            .iter()
            .map(|row| f64::from_le_bytes(*row))
            .collect();
        assert_eq!(rows, [100., 3., 99., 4., 101., 0.]);
        change_book(&mut engine, Bids, 100., 7.);
        engine.snapshot_frame(3.);
        change_book(&mut engine, Bids, 100., 3.);
        // Mid-interval snapshots cannot be used as a new stream boundary.
        // The global baseline remains the previously flushed value, 3.
        assert!(engine.take_market_frame(3.).is_none());
        assert!(engine.take_frame(3.).is_none());
    }

    #[cfg(feature = "book-deltas")]
    #[test]
    fn deltas_resync_on_book_reset_subscription_and_market_identity_changes() {
        use crate::book::BookSide::Bids;
        let mut engine = frame_engine();
        engine.set_book_deltas(true);
        engine.store.set_markets(vec![market("A")]);
        change_book(&mut engine, Bids, 100., 1.);
        engine.take_frame(0.).unwrap();
        for reset in 0..5 {
            match reset {
                0 => engine.venue.book.as_mut().unwrap().clear(),
                1 => engine
                    .venue
                    .book
                    .as_mut()
                    .unwrap()
                    .load_sorted(Bids, [(100., 1.)]),
                2 => engine
                    .venue
                    .book
                    .as_mut()
                    .unwrap()
                    .load_sorted_owned(Bids, vec![(100., 1.)]),
                3 => engine.venue.book = Some(Book::default()),
                _ => engine.handle(
                    1.,
                    Event::Command(Command::SubscribeOrderBook { symbol: "A".into() }),
                ),
            }
            change_book(&mut engine, Bids, 100., 1.);
            assert_eq!(
                book_sections(engine.take_frame(1.).unwrap())[0].0,
                section::BOOK
            );
        }
        let mut renamed = market("A");
        renamed.id = "new-native-id".into();
        engine.store.set_markets(vec![market("B"), renamed]);
        change_book(&mut engine, Bids, 100., 2.);
        assert!(
            engine.take_market_frame(2.).is_none(),
            "new market indexes wait for MARKETS"
        );
        assert_eq!(book_markets(engine.take_frame(2.).unwrap()), [1]);
        engine.store.set_markets(vec![market("A")]);
        assert_eq!(
            book_markets(engine.take_frame(3.).unwrap()),
            [0],
            "identity changes resync even without a dirty notification"
        );
    }

    #[cfg(feature = "book-deltas")]
    #[test]
    fn delta_baselines_are_removed_with_books_and_markets_and_modes_can_switch() {
        use crate::book::BookSide::Bids;
        let mut engine = frame_engine();
        engine.set_book_deltas(true);
        engine.store.set_markets(vec![market("A")]);
        change_book(&mut engine, Bids, 100., 1.);
        engine.take_frame(0.).unwrap();
        assert_eq!(engine.book_baselines.len(), 1);
        engine.handle(
            1.,
            Event::Command(Command::UnsubscribeOrderBook { symbol: "A".into() }),
        );
        assert!(engine.book_baselines.is_empty());
        engine.venue.book = None;
        assert!(engine.take_frame(1.).is_none());
        engine.venue.book = Some(Book::default());
        change_book(&mut engine, Bids, 100., 1.);
        assert_eq!(
            book_sections(engine.take_frame(2.).unwrap())[0].0,
            section::BOOK
        );
        engine.store.set_markets(vec![market("B")]);
        engine.take_frame(3.).unwrap();
        assert!(engine.book_baselines.is_empty());
        engine.store.set_markets(vec![market("A")]);
        assert_eq!(
            book_sections(engine.take_frame(4.).unwrap())[0].0,
            section::BOOK
        );
        engine.set_book_deltas(false);
        change_book(&mut engine, Bids, 100., 2.);
        assert_eq!(
            book_sections(engine.take_frame(5.).unwrap())[0].0,
            section::BOOK
        );
        assert!(engine.book_baselines.is_empty());
        engine.set_book_deltas(true);
        assert_eq!(
            book_sections(engine.take_frame(6.).unwrap())[0].0,
            section::BOOK
        );
        change_book(&mut engine, Bids, 100., 3.);
        assert_eq!(
            book_sections(engine.take_frame(7.).unwrap())[0].0,
            section::BOOK_DELTA
        );
    }

    #[test]
    fn invalidated_book_emits_clear_and_recovered_one_sided_book_is_preserved() {
        for deltas in [false, true] {
            let mut engine = frame_engine();
            #[cfg(feature = "book-deltas")]
            engine.set_book_deltas(deltas);
            #[cfg(not(feature = "book-deltas"))]
            let _ = deltas;
            engine.store.set_markets(vec![market("A")]);
            engine
                .venue
                .book
                .as_mut()
                .unwrap()
                .apply(crate::book::BookSide::Bids, 100., 2.);
            engine.handle(
                1.,
                Event::WsMessage {
                    socket: SocketId(1),
                    text: "A",
                },
            );
            engine.take_frame(1.).unwrap();
            engine.venue.book = None;
            engine.handle(
                2.,
                Event::WsMessage {
                    socket: SocketId(1),
                    text: "A",
                },
            );
            let frame = engine
                .take_market_frame(2.)
                .expect("consumer must clear stale levels");
            let (_, payload) = crate::wire::sections(frame)
                .find(|(kind, _)| *kind == section::BOOK)
                .unwrap();
            assert_eq!(payload, [0; 16]);
            engine.venue.book = Some(Book::default());
            engine
                .venue
                .book
                .as_mut()
                .unwrap()
                .apply(crate::book::BookSide::Asks, 101., 3.);
            engine.handle(
                3.,
                Event::WsMessage {
                    socket: SocketId(1),
                    text: "A",
                },
            );
            let frame = engine.take_market_frame(3.).unwrap();
            let (_, payload) = crate::wire::sections(frame)
                .find(|(kind, _)| *kind == section::BOOK)
                .unwrap();
            assert_eq!(u32::from_le_bytes(payload[4..8].try_into().unwrap()), 0);
            assert_eq!(u32::from_le_bytes(payload[8..12].try_into().unwrap()), 1);
            assert_eq!(
                f64::from_le_bytes(payload[16..24].try_into().unwrap()),
                101.
            );
        }
    }

    #[test]
    fn snapshot_clears_subscribed_resync_book_even_when_the_clear_frame_was_missed() {
        for deltas in [false, true] {
            let mut engine = frame_engine();
            #[cfg(feature = "book-deltas")]
            engine.set_book_deltas(deltas);
            #[cfg(not(feature = "book-deltas"))]
            let _ = deltas;
            engine.store.set_markets(vec![market("A")]);
            for _ in 0..2 {
                engine.handle(
                    0.,
                    Event::Command(Command::SubscribeOrderBook { symbol: "A".into() }),
                );
            }
            engine
                .venue
                .book
                .as_mut()
                .unwrap()
                .apply(crate::book::BookSide::Bids, 100., 2.);
            engine.handle(
                1.,
                Event::WsMessage {
                    socket: SocketId(1),
                    text: "A",
                },
            );
            engine.take_frame(1.).unwrap();
            engine.venue.book = None;
            engine
                .venue
                .empty_book
                .apply(crate::book::BookSide::Bids, 99., 7.);
            engine.handle(
                2.,
                Event::WsMessage {
                    socket: SocketId(1),
                    text: "A",
                },
            );
            // The worker flushed this frame, but a suspended consumer lost it.
            engine.take_frame(2.).unwrap();
            let frame = engine.snapshot_frame(3.);
            let (_, payload) = crate::wire::sections(frame)
                .find(|(kind, _)| *kind == section::BOOK)
                .expect("resync snapshot must overwrite stale consumer levels");
            assert_eq!(payload, [0; 16]);
            engine.venue.book = Some(Book::default());
            engine
                .venue
                .book
                .as_mut()
                .unwrap()
                .apply(crate::book::BookSide::Asks, 101., 3.);
            let (_, payload) = crate::wire::sections(engine.snapshot_frame(4.))
                .find(|(kind, _)| *kind == section::BOOK)
                .unwrap();
            assert_eq!(u32::from_le_bytes(payload[8..12].try_into().unwrap()), 1);
            engine.venue.book = None;
            engine.handle(
                5.,
                Event::Command(Command::UnsubscribeOrderBook { symbol: "A".into() }),
            );
            assert!(
                crate::wire::sections(engine.snapshot_frame(5.))
                    .any(|(kind, _)| kind == section::BOOK),
                "another subscriber is still recovering"
            );
            engine.handle(
                6.,
                Event::Command(Command::UnsubscribeOrderBook { symbol: "A".into() }),
            );
            assert!(
                !crate::wire::sections(engine.snapshot_frame(6.))
                    .any(|(kind, _)| kind == section::BOOK),
                "last unsubscribe removes the recovery snapshot entry"
            );
        }
    }

    #[test]
    fn book_flushes_preserve_first_change_order_and_resolve_current_market_identity() {
        let mut engine = frame_engine();
        engine.store.set_markets(vec![market("A"), market("B")]);
        engine.take_frame(0.).unwrap();
        engine.handle(
            1.,
            Event::WsMessage {
                socket: SocketId(1),
                text: "B,A,B",
            },
        );
        engine.snapshot_frame(1.);
        assert_eq!(book_markets(engine.take_market_frame(1.).unwrap()), [1, 0]);
        assert!(engine.take_market_frame(1.).is_none());

        engine.handle(
            2.,
            Event::WsMessage {
                socket: SocketId(1),
                text: "A,A,B",
            },
        );
        engine.store.set_markets(vec![market("B"), market("A")]);
        assert_eq!(book_markets(engine.take_frame(2.).unwrap()), [1, 0]);
        assert!(engine.take_frame(2.).is_none());

        engine.handle(
            3.,
            Event::WsMessage {
                socket: SocketId(1),
                text: "missing",
            },
        );
        assert!(engine.take_market_frame(3.).is_none());
        engine
            .store
            .set_markets(vec![market("missing"), market("A")]);
        assert!(book_markets(engine.take_frame(3.).unwrap()).is_empty());
        engine.handle(
            4.,
            Event::WsMessage {
                socket: SocketId(1),
                text: "missing,A,missing",
            },
        );
        assert_eq!(book_markets(engine.take_market_frame(4.).unwrap()), [0, 1]);
    }

    #[test]
    fn ticker_flushes_do_not_replay_deltas_or_consume_them_during_snapshots() {
        use crate::model::Ticker;
        let mut engine = frame_engine();
        let tickers = || {
            ["A", "B"]
                .into_iter()
                .map(|symbol| Ticker {
                    symbol: symbol.into(),
                    ..Ticker::default()
                })
                .collect()
        };
        engine.store.set_tickers(tickers());
        engine.take_frame(0.).unwrap();
        engine.store.update_ticker("B", |t| t.last = 1.);
        assert!(engine.take_market_frame(1.).is_none());
        engine.snapshot_frame(1.);
        let deltas = |frame: &[u8]| -> Vec<f64> {
            crate::wire::sections(frame)
                .filter(|(kind, _)| *kind == section::TICKER_DELTAS)
                .flat_map(|(_, row)| row.as_chunks::<8>().0)
                .map(|value| f64::from_le_bytes(*value))
                .collect()
        };
        assert_eq!(deltas(engine.take_frame(1.).unwrap()), [1., 4., 1.]);
        assert!(engine.take_frame(1.).is_none());
        engine.store.update_ticker("A", |t| t.bid = 2.);
        engine.store.update_ticker("A", |t| t.bid = 3.);
        assert_eq!(deltas(engine.take_frame(2.).unwrap()), [0., 1., 3.]);

        engine.store.update_ticker("A", |t| t.last = 9.);
        engine.store.set_tickers(vec![Ticker {
            symbol: "B".into(),
            ..Ticker::default()
        }]);
        engine.store.update_ticker("B", |t| t.volume = 3.);
        assert!(deltas(engine.take_frame(3.).unwrap()).is_empty());
        engine.store.update_ticker("B", |t| t.ask = 4.);
        assert_eq!(deltas(engine.take_frame(4.).unwrap()), [0., 2., 4.]);
        assert!(engine.take_frame(4.).is_none());
    }

    #[test]
    fn streamed_completion_preserves_bybit_cursor_and_bingx_alias_envelopes() {
        for (at, body) in [
            (ArrayAt::Root, "[1]"),
            (ArrayAt::Field("symbols"), r#"{"symbols":[1]}"#),
            (
                ArrayAt::Path(&["result", "list"]),
                r#"{"list":[9],"retCode":0,"result":{"list":[1],"nextPageCursor":"next"}}"#,
            ),
            (ArrayAt::EnvelopeField("data"), r#"{"data":[1],"code":0}"#),
            (
                ArrayAt::EnvelopeFieldOrNested("data", "orders"),
                r#"{"data":{"orders":[1]},"code":0}"#,
            ),
            (
                ArrayAt::EnvelopeFieldOrNestedAny("data", &["fill_orders", "fill_history_orders"]),
                r#"{"data":{"fill_orders":[1]},"code":0}"#,
            ),
            (
                ArrayAt::EnvelopeFieldOrNestedAny("data", &["fill_orders", "fill_history_orders"]),
                r#"{"data":{"fill_history_orders":[1]},"code":0}"#,
            ),
        ] {
            let venue = stream(at, body.as_bytes());
            assert_eq!(venue.failure, None, "{at:?}");
            assert_eq!(venue.rows, ["1"]);
            let expected = body.replace("[1]", "[]");
            assert_eq!(venue.body.as_deref(), Some(expected.as_str()));
        }
    }

    #[test]
    fn invalid_utf8_truncated_lists_and_oversized_metadata_discard_staged_rows() {
        let oversized = format!(r#"{{"data":[1]}}{}garbage"#, " ".repeat(1024 * 1024));
        for body in [
            b"{\"data\":[1],\"msg\":\"\xff\"}".as_slice(),
            b"{\"data\":[1,\"\xff\"]}".as_slice(),
            br#"{"data":[1,"#,
            oversized.as_bytes(),
        ] {
            let venue = stream(ArrayAt::EnvelopeField("data"), body);
            assert!(venue.failure.is_some());
            assert!(venue.rows.is_empty());
            assert!(venue.body.is_none());
        }
    }
}

#[cfg(test)]
mod request_route_tests {
    use super::*;
    #[test]
    fn route_hints_mark_only_the_requested_outbound_action() {
        let mut store = Store::default();
        let mut io = Io::<()> {
            core: IoCore {
                entropy: Some(crate::test_support::seeded_entropy(17)),
                ..IoCore::default()
            },
            ..Io::default()
        };
        let mut cx = Cx {
            now: 0.0,
            store: &mut store,
            io: &mut io,
        };
        let normal = cx.request(
            Method::Post,
            "https://venue.test/order".into(),
            vec![],
            None,
            (),
        );
        let direct = cx.request(
            Method::Get,
            "https://venue.test/time".into(),
            vec![],
            None,
            (),
        );
        let cors = cx.request(
            Method::Get,
            "https://venue.test/time".into(),
            vec![],
            None,
            (),
        );
        cx.route_request(direct, RequestRoute::Direct);
        cx.route_request(cors, RequestRoute::PublicCors);
        cx.request_timeout(direct, 5_000);
        cx.request_timeout(cors, 0);
        cx.route_request(RequestId(999), RequestRoute::Direct);
        let requests = io
            .core
            .actions
            .iter()
            .filter_map(|a| {
                if let Action::Http(r) = a {
                    Some(r)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        assert_eq!(
            requests.iter().map(|r| (r.id, r.route)).collect::<Vec<_>>(),
            vec![
                (normal, None),
                (direct, Some(RequestRoute::Direct)),
                (cors, Some(RequestRoute::PublicCors))
            ]
        );
        assert!(requests.iter().all(|r| r.headers.is_empty()));
        assert_eq!(
            requests.iter().map(|r| r.timeout_ms).collect::<Vec<_>>(),
            vec![None, Some(5_000), Some(1)]
        );
    }
}

#[cfg(all(test, feature = "order-locks"))]
mod signing_tests {
    use super::*;
    #[derive(Default)]
    struct SigningVenue {
        signing_failures: Vec<(u32, String)>,
        transport_failures: Vec<(u32, String)>,
        responses: Vec<(u32, Option<u64>)>,
    }
    impl Venue for SigningVenue {
        fn guard_order_mutations(&self) -> bool {
            true
        }
        type Pending = u32;
        fn start(&mut self, _cx: &mut Cx<'_, u32>) {}
        fn on_open(&mut self, _cx: &mut Cx<'_, u32>, _socket: SocketId) {}
        fn on_message(&mut self, _cx: &mut Cx<'_, u32>, _socket: SocketId, _text: &str) {}
        fn on_close(&mut self, _cx: &mut Cx<'_, u32>, _socket: SocketId, _code: u16) {}
        fn on_response(&mut self, cx: &mut Cx<'_, u32>, pending: u32, _response: Response<'_>) {
            self.responses
                .push((pending, cx.io.core.order_response_token));
        }
        fn on_sign_failed(&mut self, _cx: &mut Cx<'_, u32>, pending: u32, error: &str) {
            self.signing_failures.push((pending, error.to_owned()));
        }
        fn on_request_failed(&mut self, _cx: &mut Cx<'_, u32>, pending: u32, error: &str) {
            self.transport_failures.push((pending, error.to_owned()));
        }
        fn on_timer(&mut self, _cx: &mut Cx<'_, u32>, _timer: TimerId) {}
        fn on_command(&mut self, _cx: &mut Cx<'_, u32>, _command: Command) {}
        fn book(&self, _symbol: &str) -> Option<&Book> {
            None
        }
        fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
            Box::new(std::iter::empty())
        }
    }

    #[test]
    fn duplicate_unsupported_symbol_amend_cannot_complete_or_release_an_existing_mutation() {
        let mut engine = crate::test_support::seeded_engine(SigningVenue::default());
        engine.handle(
            0.,
            Event::Command(Command::AmendOrder {
                command: 1,
                id: "native".into(),
                price: Some(100.),
                amount: None,
            }),
        );
        assert!(engine.io.core.order_locks.contains(1));
        engine.handle(
            1.,
            Event::Command(Command::AmendOrderWithSymbol {
                command: 1,
                id: "native".into(),
                symbol: "BTCUSDT".into(),
                price: Some(101.),
                amount: None,
            }),
        );
        assert!(engine.io.core.active_commands.contains(&1));
        assert!(engine.io.core.order_locks.contains(1));
        let actions: Vec<_> = engine.drain_actions().collect();
        assert!(matches!(
            actions.as_slice(),
            [Action::Notice(Notice::Event(crate::log::LogEvent {
                level: Level::Error,
                ..
            }))]
        ));
        // A newly added read must not complete an older write with the same ID.
        engine.handle(
            1.5,
            Event::Command(Command::FetchMaxLeverage {
                command: 1,
                symbol: "BTCUSDT".into(),
            }),
        );
        assert!(matches!(
            engine.drain_actions().collect::<Vec<_>>().as_slice(),
            [Action::Notice(Notice::Event(crate::log::LogEvent {
                level: Level::Error,
                ..
            }))]
        ));
        assert!(engine.io.core.active_commands.contains(&1));
        assert!(engine.io.core.order_locks.contains(1));
        engine.handle(
            2.,
            Event::Command(Command::CancelOrders {
                command: 2,
                ids: vec!["native".into()],
            }),
        );
        // The edit still has the order: its cancel waits, or is refused without splitting.
        let refused = engine
            .drain_actions()
            .any(|a| matches!(a, Action::Notice(Notice::CommandFailed { command: 2, .. })));
        assert_eq!(refused, cfg!(not(feature = "cancel-split")));
        assert!(engine.io.core.order_locks.contains(1));
        engine.handle(
            3.,
            Event::Command(Command::AmendOrderWithSymbol {
                command: 3,
                id: "other".into(),
                symbol: "ETHUSDT".into(),
                price: Some(101.),
                amount: None,
            }),
        );
        assert!(!engine.io.core.active_commands.contains(&3));
        assert!(engine.io.core.order_locks.contains(1));
    }
}

#[cfg(test)]
mod security_debug {
    use super::*;

    #[test]
    fn transport_and_signing_debug_never_render_authentication_material() {
        let sentinel = "credential-sentinel-never-log";
        let http = HttpRequest {
            id: RequestId(17),
            method: Method::Post,
            route: None,
            timeout_ms: Some(5_000),
            url: format!("https://venue.test/private?signature={sentinel}"),
            headers: vec![("Authorization", sentinel.into())],
            signer_headers: vec![("X-Proof".into(), sentinel.into())],
            body: Some(sentinel.into()),
        };
        let debug = format!("{http:?}");
        assert!(!debug.contains(sentinel));
        assert!(!debug.contains("https://venue.test"));
        assert!(debug.contains("RequestId(17)"));
    }
}

#[cfg(test)]
mod jitter_tests {
    use super::*;

    fn draws(clocks: &[f64], delay: f64) -> Vec<f64> {
        let mut io = Io::<()> {
            core: IoCore {
                entropy: Some(crate::test_support::seeded_entropy(17)),
                ..IoCore::default()
            },
            ..Io::default()
        };
        let mut store = Store::default();
        clocks
            .iter()
            .map(|&now| {
                Cx {
                    now,
                    store: &mut store,
                    io: &mut io,
                }
                .jittered(delay)
            })
            .collect()
    }

    #[test]
    fn retry_jitter_stays_in_the_last_quarter_and_replays() {
        let clocks: Vec<f64> = (0..64).map(|i| f64::from(i) * 250.0).collect();
        let first = draws(&clocks, 4_000.0);
        assert!(first.iter().all(|d| (3_000.0..=4_000.0).contains(d)));
        assert_eq!(first, draws(&clocks, 4_000.0));
        // Same clock, successive calls: the state advances, so draws differ.
        let same_clock = draws(&[0.0; 8], 4_000.0);
        assert!(same_clock.windows(2).all(|pair| pair[0] != pair[1]));
        // Host entropy, rather than the clock, now controls reproducibility.
        assert_eq!(first[..8], draws(&[1.0; 8], 4_000.0)[..]);
    }

    #[test]
    fn failed_entropy_uses_the_nominal_delay() {
        let mut io = Io::<()> {
            core: IoCore {
                entropy: Some(crate::entropy::Entropy::new(
                    Box::new(|bytes| {
                        bytes.fill(99);
                        Err("unavailable".into())
                    }),
                    Box::new(|_| panic!("jitter must not consume signing entropy")),
                )),
                ..IoCore::default()
            },
            ..Io::default()
        };
        let mut store = Store::default();
        let mut cx = Cx {
            now: 0.,
            store: &mut store,
            io: &mut io,
        };
        assert_eq!(cx.jittered(4_000.), 4_000.);
    }

    #[test]
    fn retry_jitter_passes_through_unschedulable_delays() {
        let draws = draws(&[0.0; 4], f64::INFINITY);
        assert!(draws.iter().all(|d| *d == f64::INFINITY));
        let mut io = Io::<()> {
            core: IoCore {
                entropy: Some(crate::test_support::seeded_entropy(17)),
                ..IoCore::default()
            },
            ..Io::default()
        };
        let mut store = Store::default();
        let mut cx = Cx {
            now: 0.0,
            store: &mut store,
            io: &mut io,
        };
        assert_eq!(cx.jittered(0.0), 0.0);
        assert_eq!(cx.jittered(-5.0), -5.0);
        assert!(cx.jittered(f64::NAN).is_nan());
        let mut actual = [0; 8];
        cx.fill_entropy(&mut actual).unwrap();
        let mut expected = [0; 8];
        crate::test_support::seeded_entropy(17)
            .identity(&mut expected)
            .unwrap();
        assert_eq!(actual, expected, "pass-through draws nothing");
    }
}

#[cfg(test)]
mod startup_tests {
    use super::*;
    use crate::startup::{Backoff, number_or_zero};

    fn assert_jittered(actual: f64, nominal: f64) {
        assert!(
            (0.75 * nominal..=nominal).contains(&actual),
            "{actual} outside jittered [0.75, 1.0] x {nominal}"
        );
    }

    #[test]
    fn discovery_retry_jitters_but_never_undercuts_a_rate_limit_minimum() {
        let mut io = Io::<()> {
            core: IoCore {
                entropy: Some(crate::test_support::seeded_entropy(17)),
                ..IoCore::default()
            },
            ..Io::default()
        };
        let mut store = Store::default();
        let mut cx = Cx {
            now: 0.0,
            store: &mut store,
            io: &mut io,
        };
        let mut retry = Backoff::default();
        let keys = ["a", "b", "c", "d", "e", "f", "g", "h"];
        for key in keys {
            retry.failed(&mut cx, key);
        }
        // A 1 s Retry-After equals the nominal first delay, so jitter cannot shorten it.
        retry.failed_after(&mut cx, "limited", 1_000.0);
        let delays: Vec<_> = cx
            .io
            .core
            .actions
            .drain(..)
            .filter_map(|a| match a {
                Action::SetTimer { at_ms, .. } => Some(at_ms),
                _ => None,
            })
            .collect();
        let (jittered, limited) = delays.split_at(keys.len());
        for delay in jittered {
            assert_jittered(*delay, 1_000.0);
        }
        assert!(jittered.iter().any(|delay| *delay < 1_000.0));
        assert!(limited.iter().all(|delay| *delay == 1_000.0));
    }

    #[test]
    fn discovery_retry_waits_out_a_rate_limit_window() {
        use crate::startup::rate_limit_pause_ms;
        let mut io = Io::<()> {
            core: IoCore {
                entropy: Some(crate::test_support::seeded_entropy(17)),
                ..IoCore::default()
            },
            ..Io::default()
        };
        let mut store = Store::default();
        let mut cx = Cx {
            now: 0.0,
            store: &mut store,
            io: &mut io,
        };
        let mut retry = Backoff::default();
        retry.failed_after(&mut cx, "markets", 120_000.0);
        retry.failed_after(&mut cx, "tickers", 10.0);
        let delays: Vec<_> = cx
            .io
            .core
            .actions
            .drain(..)
            .filter_map(|a| match a {
                Action::SetTimer { at_ms, .. } => Some(at_ms),
                _ => None,
            })
            .collect();
        // A read failing during the ban waits it out too, whatever its own minimum.
        assert_eq!(delays, [120_000.0, 120_000.0]);
        // A later, shorter ban neither shortens the window nor reschedules reads already due.
        retry.failed_after(&mut cx, "premium", 90_000.0);
        let actions = std::mem::take(&mut cx.io.core.actions);
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, Action::ClearTimer { .. }))
        );
        let delays: Vec<_> = actions
            .iter()
            .filter_map(|a| match a {
                Action::SetTimer { at_ms, .. } => Some(*at_ms),
                _ => None,
            })
            .collect();
        assert_eq!(delays, [120_000.0]);
        // A longer ban still pushes back every waiting read.
        retry.failed_after(&mut cx, "funding", 150_000.0);
        let actions = std::mem::take(&mut cx.io.core.actions);
        let delays: Vec<_> = actions
            .iter()
            .filter_map(|a| match a {
                Action::SetTimer { at_ms, .. } => Some(*at_ms),
                _ => None,
            })
            .collect();
        assert_eq!(delays, [150_000.0; 4]);
        let response = |status, headers| Response {
            status,
            headers,
            body: "",
        };
        assert_eq!(
            rate_limit_pause_ms(&response(429, "Retry-After: 30"), 5_000.0),
            30_000.0
        );
        assert_eq!(rate_limit_pause_ms(&response(418, ""), 5_000.0), 5_000.0);
        assert_eq!(
            rate_limit_pause_ms(&response(429, "retry-after: soon"), 5_000.0),
            5_000.0
        );
        assert_eq!(
            rate_limit_pause_ms(&response(503, "Retry-After: 30"), 5_000.0),
            0.0
        );
    }

    #[test]
    fn discovery_backoff_caps_deduplicates_and_resets_independent_reads() {
        let mut io = Io::<()> {
            core: IoCore {
                entropy: Some(crate::test_support::seeded_entropy(17)),
                ..IoCore::default()
            },
            ..Io::default()
        };
        let mut store = Store::default();
        let mut cx = Cx {
            now: 0.0,
            store: &mut store,
            io: &mut io,
        };
        let mut retry = Backoff::default();
        for expected in [1000., 2000., 4000., 8000., 16000., 30000., 30000.] {
            retry.failed(&mut cx, "markets");
            retry.failed(&mut cx, "markets");
            let timers: Vec<_> = cx
                .io
                .core
                .actions
                .drain(..)
                .filter_map(|a| match a {
                    Action::SetTimer { timer, at_ms } => Some((timer, at_ms)),
                    _ => None,
                })
                .collect();
            assert_eq!(timers.len(), 1);
            assert_jittered(timers[0].1, expected);
            assert_eq!(retry.on_timer(timers[0].0), Some("markets"));
            assert_eq!(retry.on_timer(timers[0].0), None);
        }
        retry.failed(&mut cx, "tickers");
        retry.succeeded(&mut cx, &"markets");
        retry.failed(&mut cx, "markets");
        let timers: Vec<_> = cx
            .io
            .core
            .actions
            .drain(..)
            .filter_map(|a| match a {
                Action::SetTimer { timer, at_ms } => Some((timer, at_ms)),
                _ => None,
            })
            .collect();
        assert_eq!(timers.len(), 2);
        for (_, at) in &timers {
            assert_jittered(*at, 1_000.0);
        }
        retry.succeeded(&mut cx, &"tickers");
        assert_eq!(retry.on_timer(timers[0].0), None);
        assert!(
            cx.io
                .core
                .actions
                .iter()
                .any(|a| matches!(a, Action::ClearTimer { timer } if *timer == timers[0].0))
        );
    }

    #[test]
    fn public_blank_coercion_rejects_nonfinite_or_garbage_numbers() {
        for blank in ["", " ", "\t"] {
            assert_eq!(number_or_zero(blank), Some(0.));
        }
        assert_eq!(number_or_zero("-2.5"), Some(-2.5));
        for bad in ["NaN", "inf", "oops", "1x"] {
            assert_eq!(number_or_zero(bad), None);
        }
    }
}

#[cfg(test)]
mod public_retry_tests {
    use super::*;
    use crate::startup::{DiscoveryRead, PublicRetries, public_response_error};

    fn count(out: &[Action], code: &str) -> usize {
        out.iter()
            .filter(|a| matches!(a, Action::Notice(Notice::Event(e)) if e.code == code))
            .count()
    }
    fn last_timer(out: &[Action]) -> (TimerId, f64) {
        out.iter()
            .rev()
            .find_map(|a| match a {
                Action::SetTimer { timer, at_ms } => Some((*timer, *at_ms)),
                _ => None,
            })
            .unwrap()
    }
    fn cause() -> VenueError {
        VenueError::new("latest outage cause").kind(ErrorKind::Network)
    }

    #[test]
    fn public_retry_deduplicates_ban_extensions_recovers_and_keeps_repairs_running() {
        let mut io = Io::<()> {
            core: IoCore {
                entropy: Some(crate::test_support::seeded_entropy(17)),
                ..IoCore::default()
            },
            ..Io::default()
        };
        let mut store = Store::default();
        let mut cx = Cx {
            now: 0.0,
            store: &mut store,
            io: &mut io,
        };
        let mut retry = PublicRetries::default();
        let mut waiting = None;
        for attempt in 1..=6 {
            retry.failed_after(&mut cx, DiscoveryRead::Markets, 0.0, cause());
            let out = std::mem::take(&mut cx.io.core.actions);
            assert_eq!(count(&out, log_code::REQUEST_FAILED), 1);
            assert_eq!(
                count(&out, log_code::STARTUP_DEGRADED),
                usize::from(attempt == 6)
            );
            let (old, old_at) = last_timer(&out);
            // Extending an armed timer must not spend another attempt or re-report.
            retry.failed_after(&mut cx, DiscoveryRead::Markets, 120_000.0, cause());
            let out = std::mem::take(&mut cx.io.core.actions);
            assert_eq!(count(&out, log_code::REQUEST_FAILED), 0);
            assert_eq!(count(&out, log_code::STARTUP_DEGRADED), 0);
            assert!(
                out.iter()
                    .any(|a| matches!(a, Action::ClearTimer { timer } if *timer == old))
            );
            let (timer, at) = last_timer(&out);
            assert!(at >= old_at && at >= cx.now + 120_000.0);
            assert_eq!(retry.on_timer(old), None);
            if attempt < 6 {
                cx.now = at;
                assert_eq!(retry.on_timer(timer), Some(DiscoveryRead::Markets));
            } else {
                waiting = Some(timer);
            }
        }
        cx.store
            .set_markets(vec![super::streaming_tests::market("BTC")]);
        retry.ready(&mut cx);
        assert_eq!(count(&cx.io.core.actions, log_code::STARTUP_RECOVERED), 0);
        cx.store.set_tickers(Vec::new());
        retry.ready(&mut cx);
        retry.ready(&mut cx);
        assert_eq!(count(&cx.io.core.actions, log_code::STARTUP_RECOVERED), 1);
        // Becoming ready must not retire an incomplete catalogue's repair timer.
        assert_eq!(
            retry.on_timer(waiting.unwrap()),
            Some(DiscoveryRead::Markets)
        );
        cx.io.core.actions.clear();
        for _ in 0..8 {
            retry.failed_after(&mut cx, DiscoveryRead::Markets, 0.0, cause());
            let out = std::mem::take(&mut cx.io.core.actions);
            assert_eq!(count(&out, log_code::STARTUP_DEGRADED), 0);
            assert_eq!(count(&out, log_code::REQUEST_FAILED), 1);
            let (timer, at) = last_timer(&out);
            cx.now = at;
            assert_eq!(retry.on_timer(timer), Some(DiscoveryRead::Markets));
        }
    }

    #[test]
    fn classified_notices_carry_the_startup_degraded_fields_under_the_callers_code() {
        let mut io = Io::<()>::default();
        let mut store = Store::default();
        let mut cx = Cx {
            now: 0.0,
            store: &mut store,
            io: &mut io,
        };
        let event = |out: Vec<Action>| {
            out.into_iter()
                .find_map(|action| match action {
                    Action::Notice(Notice::Event(event)) => Some(event),
                    _ => None,
                })
                .unwrap()
        };
        for cause in [
            crate::ErrorCause::ReduceOnlyNoPosition,
            crate::ErrorCause::PostOnlyWouldTake,
        ] {
            cx.notice_error(
                Level::Error,
                log_code::ORDER_REJECTED,
                &VenueError::new("native").cause_code(cause),
            );
            let notice = event(std::mem::take(&mut cx.io.core.actions));
            assert!(
                notice
                    .fields
                    .contains(&("causeCode", cause.order_refusal_str().unwrap().into()))
            );
        }
        let guard =
            crate::protective_amend::refused(Some("the last price reference is stale".into()));
        cx.notice_error(Level::Error, log_code::ORDER_REJECTED, &guard);
        let notice = event(std::mem::take(&mut cx.io.core.actions));
        assert_eq!(notice.level, Level::Warn);
        assert!(
            notice
                .fields
                .contains(&("causeCode", "PROTECTIVE_AMEND_REFUSED".into()))
        );
        assert!(notice.fields.contains(&("outcome", "notSent".into())));
        let mut unprotected = guard;
        unprotected.protection = Some(crate::error::Protection::Unprotected);
        cx.notice_error(Level::Error, log_code::ORDER_REJECTED, &unprotected);
        let notice = event(std::mem::take(&mut cx.io.core.actions));
        assert_eq!(notice.level, Level::Error);
        assert!(!notice.fields.iter().any(|(key, _)| *key == "causeCode"));
        let balance = VenueError {
            venue_code: Some("-2019".into()),
            venue_message: Some("Margin is insufficient.".into()),
            ..VenueError::new("Margin is insufficient.").kind(ErrorKind::InsufficientBalance)
        };
        cx.notice_error(Level::Warn, log_code::ORDER_REJECTED, &balance);
        let notice = event(std::mem::take(&mut cx.io.core.actions));
        assert_eq!(notice.code, log_code::ORDER_REJECTED);
        assert_eq!(notice.message, "Margin is insufficient.");
        assert_eq!(
            notice.fields,
            vec![
                ("kind", "insufficientBalance".into()),
                ("venueCode", "-2019".into()),
                ("venueMessage", "Margin is insufficient.".into()),
            ]
        );
        let limited = VenueError {
            retry_after_ms: Some(1_000.0),
            ..VenueError::new("Too many requests").kind(ErrorKind::RateLimited)
        };
        cx.notice_error(Level::Warn, log_code::ORDER_REJECTED, &limited);
        let notice = event(std::mem::take(&mut cx.io.core.actions));
        assert!(notice.fields.contains(&("retryAfterMs", 1_000.0.into())));
        // An auth kind keeps the caller's code and counts no auth failure.
        let scoped =
            VenueError::new("No permission to trade this symbol").kind(ErrorKind::AuthPermission);
        cx.notice_error(Level::Warn, log_code::ORDER_REJECTED, &scoped);
        let notice = event(std::mem::take(&mut cx.io.core.actions));
        assert_eq!(notice.code, log_code::ORDER_REJECTED);
        assert_eq!(notice.fields, vec![("kind", "authPermission".into())]);
        assert!(
            !cx.io.core.auth_failure_counted,
            "an order refusal is no auth evidence"
        );
        // A private read refused for the key is a visible auth.rejected Error,
        // with retried_failure's cadence.
        let rejected = VenueError::new("API-key format invalid.").kind(ErrorKind::AuthInvalid);
        cx.retried_failure_error("site", &rejected);
        let first = event(std::mem::take(&mut cx.io.core.actions));
        assert_eq!(
            (first.code, first.level),
            (log_code::AUTH_REJECTED, Level::Error)
        );
        assert_eq!(first.fields, vec![("kind", "authInvalid".into())]);
        cx.retried_failure_error("site", &rejected);
        assert_eq!(
            event(std::mem::take(&mut cx.io.core.actions)).level,
            Level::Warn
        );
        let plain = VenueError::new("Binance account: network error");
        cx.retried_failure_error("other", &plain);
        let other = event(std::mem::take(&mut cx.io.core.actions));
        assert_eq!(other.code, log_code::REQUEST_FAILED);
        assert!(
            other.fields.is_empty(),
            "an unclassified error adds no fields"
        );
    }

    #[test]
    fn public_retry_counts_reads_independently_and_reports_only_one_outage() {
        let mut io = Io::<()> {
            core: IoCore {
                entropy: Some(crate::test_support::seeded_entropy(17)),
                ..IoCore::default()
            },
            ..Io::default()
        };
        let mut store = Store::default();
        let mut cx = Cx {
            now: 0.0,
            store: &mut store,
            io: &mut io,
        };
        let mut retry = PublicRetries::default();
        for attempt in 1..=6 {
            for read in [DiscoveryRead::Markets, DiscoveryRead::Tickers] {
                let error = public_response_error(429, Some("busy"), Some("maintenance"));
                retry.failed_after(&mut cx, read, 10_000.0, error);
                let out = std::mem::take(&mut cx.io.core.actions);
                assert_eq!(
                    count(&out, log_code::STARTUP_DEGRADED),
                    usize::from(attempt == 6 && read == DiscoveryRead::Markets)
                );
                if attempt == 6 && read == DiscoveryRead::Markets {
                    let event = out
                        .iter()
                        .find_map(|a| match a {
                            Action::Notice(Notice::Event(e))
                                if e.code == log_code::STARTUP_DEGRADED =>
                            {
                                Some(e)
                            }
                            _ => None,
                        })
                        .unwrap();
                    assert!(event.fields.contains(&("kind", "rateLimited".into())));
                    assert!(event.fields.contains(&("venueCode", "busy".into())));
                    assert!(
                        event
                            .fields
                            .contains(&("venueMessage", "maintenance".into()))
                    );
                    assert!(event.fields.contains(&("retryAfterMs", 10_000.0.into())));
                }
                let (timer, at) = last_timer(&out);
                cx.now = at;
                assert_eq!(retry.on_timer(timer), Some(read));
            }
        }
        retry.succeeded(&mut cx, DiscoveryRead::Markets);
        assert_eq!(count(&cx.io.core.actions, log_code::STARTUP_RECOVERED), 0);
    }

    #[test]
    fn public_response_causes_are_typed_and_do_not_require_raw_bodies() {
        assert_eq!(
            public_response_error(429, None, None).kind,
            Some(ErrorKind::RateLimited)
        );
        let malformed = public_response_error(200, None, None);
        assert_eq!(malformed.kind, Some(ErrorKind::VenueUnavailable));
        assert_eq!(malformed.message, "Malformed public discovery response");
        for kind in [
            ErrorKind::Rejected,
            ErrorKind::InvalidInput,
            ErrorKind::InsufficientBalance,
            ErrorKind::AuthInvalid,
            ErrorKind::AuthExpired,
            ErrorKind::AuthPermission,
            ErrorKind::RateLimited,
            ErrorKind::Network,
            ErrorKind::Timeout,
            ErrorKind::VenueUnavailable,
            ErrorKind::Unsupported,
            ErrorKind::Internal,
        ] {
            assert_eq!(
                serde_json::to_string(&kind).unwrap(),
                format!("\"{}\"", kind.as_str())
            );
        }
    }
}

#[cfg(test)]
mod startup_watch_tests {
    use super::streaming_tests::market;
    use super::*;

    struct Idle;
    impl Venue for Idle {
        type Pending = ();
        fn start(&mut self, _cx: &mut Cx<'_, ()>) {}
        fn on_open(&mut self, _cx: &mut Cx<'_, ()>, _socket: SocketId) {}
        fn on_message(&mut self, _cx: &mut Cx<'_, ()>, _socket: SocketId, _text: &str) {}
        fn on_close(&mut self, _cx: &mut Cx<'_, ()>, _socket: SocketId, _code: u16) {}
        fn on_response(&mut self, _cx: &mut Cx<'_, ()>, _pending: (), _response: Response<'_>) {}
        fn on_request_failed(&mut self, _cx: &mut Cx<'_, ()>, _pending: (), _error: &str) {}
        fn on_timer(&mut self, _cx: &mut Cx<'_, ()>, _timer: TimerId) {
            panic!("the idle venue sets no timers");
        }
        fn on_command(&mut self, _cx: &mut Cx<'_, ()>, _command: Command) {}
        fn book(&self, _symbol: &str) -> Option<&Book> {
            None
        }
        fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
            Box::new(std::iter::empty())
        }
    }

    fn notices(engine: &mut Engine<Idle>, now: f64) -> Vec<(Level, String)> {
        engine.handle(now, Event::PollScaleChanged { scale: 1.0 });
        engine
            .drain_actions()
            .filter_map(|action| match action {
                Action::Notice(Notice::Event(crate::log::LogEvent { level, message, .. })) => {
                    Some((level, message))
                }
                _ => None,
            })
            .collect()
    }

    /// A venue with one 2 s native poll, so a scale is the host interval / 2000.
    struct PollVenue;
    impl crate::Venue for PollVenue {
        type Pending = ();
        fn start(&mut self, cx: &mut crate::Cx<'_, ()>) {
            cx.set_poll_timer(2_000.0);
        }
        fn on_open(&mut self, _: &mut crate::Cx<'_, ()>, _: crate::SocketId) {}
        fn on_message(&mut self, _: &mut crate::Cx<'_, ()>, _: crate::SocketId, _: &str) {}
        fn on_close(&mut self, _: &mut crate::Cx<'_, ()>, _: crate::SocketId, _: u16) {}
        fn on_response(&mut self, _: &mut crate::Cx<'_, ()>, _: (), _: crate::Response<'_>) {}
        fn on_request_failed(&mut self, _: &mut crate::Cx<'_, ()>, _: (), _: &str) {}
        fn on_timer(&mut self, _: &mut crate::Cx<'_, ()>, _: crate::TimerId) {}
        fn on_command(&mut self, _: &mut crate::Cx<'_, ()>, _: crate::Command) {}
        fn book(&self, _: &str) -> Option<&crate::book::Book> {
            None
        }
        fn books(&self) -> Box<dyn Iterator<Item = (&str, &crate::book::Book)> + '_> {
            Box::new(std::iter::empty())
        }
    }
    /// The effective poll deadline after a policy change on a fresh engine:
    /// the last one armed, counting the native arm at startup.
    fn armed_after(change: impl FnOnce(&mut crate::Engine<PollVenue>)) -> Vec<f64> {
        let mut engine = crate::test_support::seeded_engine(PollVenue);
        engine.start(0.0);
        change(&mut engine);
        let armed: Vec<_> = engine
            .drain_actions()
            .filter_map(|action| match action {
                crate::Action::SetTimer { at_ms, .. } => Some(at_ms),
                _ => None,
            })
            .collect();
        armed.last().copied().into_iter().collect()
    }

    // Port of #1351: typed native policy events obey the same bounds as host
    // commands, and invalid typed inputs retain the last policy.
    #[test]
    fn typed_native_tick_events_obey_the_same_bounds_as_host_commands() {
        for (input, expected) in [(0.00001, 1_000.0), (1e300, 120_000.0)] {
            let scale = input / 2_000.0;
            let typed = armed_after(|engine| {
                engine.handle(0.0, Event::PollScaleChanged { scale });
            });
            assert_eq!(typed, [expected]);
            #[cfg(feature = "polling-control")]
            {
                let json = format!(r#"{{"op":"setPollScale","scale":{scale}}}"#);
                let crate::command::HostInput::PollScaleChanged { scale: decoded, .. } =
                    crate::command::decode_host_input(&json).unwrap()
                else {
                    panic!("{json} must decode as a polling control")
                };
                let commanded = armed_after(|engine| {
                    engine.handle(0.0, Event::PollScaleChanged { scale: decoded });
                });
                assert_eq!(typed, commanded, "typed and host-command bounds agree");
            }
        }
        let mut engine = crate::test_support::seeded_engine(PollVenue);
        engine.start(0.0);
        engine.handle(
            0.0,
            Event::PollScaleChanged {
                scale: f64::INFINITY,
            },
        );
        assert!(
            engine
                .drain_actions()
                .any(|action| matches!(action, Action::ClearTimer { .. }))
        );
        for invalid in [0.0, -1.0, f64::NEG_INFINITY, f64::NAN] {
            engine.handle(0.0, Event::PollScaleChanged { scale: invalid });
            assert!(
                !engine
                    .drain_actions()
                    .any(|action| matches!(action, Action::SetTimer { .. })),
                "{invalid} must retain the pause"
            );
        }
    }

    #[test]
    fn an_empty_venue_catalogue_is_warned_about_and_never_applied() {
        let mut engine = crate::test_support::seeded_engine(Idle);
        engine.start(0.0);
        engine.store_mut().set_markets(vec![market("A")]);
        engine.store_mut().set_markets(Vec::new());
        assert!(engine.has_actions());
        let logs: Vec<_> = engine
            .drain_actions()
            .filter_map(|action| match action {
                Action::Notice(Notice::Event(crate::log::LogEvent { level, message, .. })) => {
                    Some((level, message))
                }
                _ => None,
            })
            .collect();
        assert_eq!(logs, [(Level::Warn, EMPTY_CATALOGUE_WARNING.to_owned())]);
        assert_eq!(engine.store().markets().len(), 1);
        assert_eq!(engine.health().snapshots_discarded, 1);
        assert!(engine.drain_actions().next().is_none());
        engine.set_log_level(Level::Error);
        engine.store_mut().set_markets(Vec::new());
        assert!(engine.drain_actions().next().is_none());
        assert_eq!(engine.health().snapshots_discarded, 2);
    }

    #[test]
    fn startup_elapsed_is_absent_without_a_valid_start_mark() {
        for start in [None, Some(f64::NAN), Some(f64::INFINITY), Some(2_000.0)] {
            let mut engine = crate::test_support::seeded_engine(Idle);
            engine.start(0.0);
            engine.startup_started_at = start;
            engine.startup_watch_at = Some(1_000.0);
            engine.handle(1_000.0, Event::PollScaleChanged { scale: 1.0 });
            let event = engine
                .drain_actions()
                .find_map(|a| match a {
                    Action::Notice(Notice::Event(e)) if e.code == log_code::STARTUP_INCOMPLETE => {
                        Some(e)
                    }
                    _ => None,
                })
                .unwrap();
            assert!(!event.fields.iter().any(|(name, _)| *name == "elapsedMs"));
            assert!(
                event
                    .fields
                    .contains(&("deadlineMs", STARTUP_WATCH_MS.into()))
            );
        }
    }

    #[test]
    fn private_startup_tickers_are_optional_for_watch_and_route_notice() {
        for policy in [
            PublicFeedPolicy::Disabled,
            PublicFeedPolicy::Direct,
            PublicFeedPolicy::Shared,
        ] {
            let mut engine = crate::test_support::seeded_engine(Idle);
            engine.set_account_startup(true);
            engine.set_public_feed_policy(policy).unwrap();
            engine.start(0.);
            engine.store.set_markets(vec![market("A")]);
            engine.store.set_balance(Default::default());
            engine.store.set_orders(vec![]);
            engine.store.set_positions(vec![]);
            assert!(!engine.store.loaded().tickers);
            assert!(
                notices(&mut engine, STARTUP_WATCH_MS).is_empty(),
                "{policy:?}"
            );
            Cx {
                now: STARTUP_WATCH_MS,
                store: &mut engine.store,
                io: &mut engine.io,
            }
            .unsupported_route_refused(&VenueError::unsupported_venue_route());
            let actions: Vec<_> = engine.drain_actions().collect();
            assert!(
                !actions
                    .iter()
                    .any(|a| matches!(a, Action::Notice(Notice::StartupFailed { .. }))),
                "{policy:?}: {actions:?}"
            );
            assert_eq!(actions.iter().filter(|a| matches!(a, Action::Notice(Notice::Event(event)) if event.level == Level::Error)).count(), 1);
        }
        let mut public = crate::test_support::seeded_engine(Idle);
        public.start(0.);
        public.store.set_markets(vec![market("A")]);
        Cx {
            now: 1.,
            store: &mut public.store,
            io: &mut public.io,
        }
        .unsupported_route_refused(&VenueError::unsupported_venue_route());
        assert!(
            public
                .drain_actions()
                .any(|a| matches!(a, Action::Notice(Notice::StartupFailed { .. })))
        );
    }

    #[test]
    fn startup_watch_reports_only_missing_required_section_causes() {
        let mut engine = crate::test_support::seeded_engine(Idle);
        engine.set_account_startup(true);
        engine.start(0.0);
        engine.store_mut().set_markets(vec![market("A")]);
        engine.store_mut().set_balance(Default::default());
        engine.handle(STARTUP_WATCH_MS, Event::PollScaleChanged { scale: 1.0 });
        let event = engine
            .drain_actions()
            .find_map(|a| match a {
                Action::Notice(Notice::Event(e)) if e.code == log_code::STARTUP_INCOMPLETE => {
                    Some(e)
                }
                _ => None,
            })
            .unwrap();
        for section in ["startupOrdersState", "startupPositionsState"] {
            assert!(
                event.fields.contains(&(section, "neverStarted".into())),
                "{section}: {:?}",
                event.fields
            );
        }
        assert!(
            !event
                .fields
                .iter()
                .any(|(key, _)| key.starts_with("startupMarkets")
                    || key.starts_with("startupBalance"))
        );
        assert_eq!(
            event.message,
            "Startup incomplete: still waiting for orders, positions"
        );
    }

    #[test]
    fn unloaded_startup_is_reported_until_every_section_loads() {
        let mut engine = crate::test_support::seeded_engine(Idle);
        engine.set_account_startup(true);
        engine.start(0.0);
        assert!(
            engine
                .drain_actions()
                .all(|action| !matches!(action, Action::SetTimer { .. })),
            "the watch adds no timer of its own"
        );
        engine.store_mut().set_markets(vec![market("A")]);
        assert!(notices(&mut engine, STARTUP_WATCH_MS - 1.0).is_empty());
        assert_eq!(
            notices(&mut engine, STARTUP_WATCH_MS),
            [(
                Level::Error,
                "Startup incomplete: still waiting for balance, orders, positions".to_owned()
            )]
        );
        assert!(notices(&mut engine, STARTUP_WATCH_MS + 1.0).is_empty());
        let store = engine.store_mut();
        store.set_balance(Default::default());
        store.set_orders(vec![]);
        store.set_positions(vec![]);
        let repeat = STARTUP_WATCH_MS + STARTUP_REPEAT_MS;
        assert!(notices(&mut engine, repeat).is_empty());
        engine.store_mut().set_tickers(vec![]);
        assert!(notices(&mut engine, repeat + STARTUP_REPEAT_MS).is_empty());
        assert!(notices(&mut engine, repeat + 10.0 * STARTUP_REPEAT_MS).is_empty());
    }

    #[test]
    fn public_only_engine_is_not_told_its_account_never_loaded() {
        let mut engine = crate::test_support::seeded_engine(Idle);
        engine.start(0.0);
        engine.store_mut().set_markets(vec![market("A")]);
        engine.store_mut().set_tickers(vec![]);
        assert!(notices(&mut engine, STARTUP_WATCH_MS).is_empty());
        let mut disabled = crate::test_support::seeded_engine(Idle);
        disabled
            .set_public_feed_policy(PublicFeedPolicy::Disabled)
            .unwrap();
        disabled.set_account_startup(true);
        disabled.start(0.0);
        let store = disabled.store_mut();
        store.set_markets(vec![market("A")]);
        store.set_balance(Default::default());
        store.set_orders(vec![]);
        store.set_positions(vec![]);
        assert!(notices(&mut disabled, STARTUP_WATCH_MS).is_empty());
    }
}

#[cfg(test)]
mod placement_ack_tests {
    use super::*;
    use crate::model::{Order, OrderSide, OrderStatus, OrderType};
    use crate::placement_acks::{ACK_WAIT_MS, FILL_GRACE_MS};

    /// Routes cancellation only through stored orders, like Bybit or Binance.
    struct StoredOnly {
        needs_stored: bool,
        sent: Vec<String>,
        placed: Vec<crate::model::PlaceOrderOpts>,
    }

    fn order(id: &str) -> Order {
        Order {
            id: id.into(),
            parent_id: None,
            status: OrderStatus::Open,
            symbol: "BTCUSDT".into(),
            kind: OrderType::Limit,
            side: OrderSide::Buy,
            price: 1.,
            amount: 1.,
            filled: 0.,
            remaining: 1.,
            reduce_only: false,
            close: None,
            client_order_id: None,
            time_in_force: None,
            last_update: 0.,
            trigger_type: None,
            take_profit: None,
            stop_loss: None,
            extra: None,
        }
    }

    impl Venue for StoredOnly {
        type Pending = ();
        fn cancel_needs_stored_order(&self) -> bool {
            self.needs_stored
        }
        fn start(&mut self, _cx: &mut Cx<'_, ()>) {}
        fn on_open(&mut self, _cx: &mut Cx<'_, ()>, _socket: SocketId) {}
        /// The private stream reports the order named by the message, a group
        /// child (`child@group`), a row with its client id (`id#client`), or a fill of an unstored order (`fill:id`).
        fn on_message(&mut self, cx: &mut Cx<'_, ()>, _socket: SocketId, text: &str) {
            if let Some(id) = text.strip_prefix("remove:") {
                cx.store.remove_orders(&[id]);
            } else if let Some(id) = text.strip_prefix("fill:") {
                cx.fill(Fill {
                    id: None,
                    order_id: id.into(),
                    symbol: "BTCUSDT".into(),
                    side: OrderSide::Buy,
                    price: 1.,
                    amount: 1.,
                });
            } else if let Some((id, client)) = text.split_once('#') {
                let mut row = order(id);
                row.client_order_id = Some(client.into());
                cx.store.upsert_order(row);
            } else if let Some((child, group)) = text.split_once('@') {
                let mut row = order(child);
                row.parent_id = Some(group.into());
                cx.store.upsert_order(row);
            } else {
                cx.store.upsert_order(order(text));
            }
        }
        fn on_close(&mut self, _cx: &mut Cx<'_, ()>, _socket: SocketId, _code: u16) {}
        fn on_response(&mut self, _cx: &mut Cx<'_, ()>, _pending: (), _response: Response<'_>) {}
        fn on_request_failed(&mut self, _cx: &mut Cx<'_, ()>, _pending: (), _error: &str) {}
        fn on_timer(&mut self, _cx: &mut Cx<'_, ()>, _timer: TimerId) {
            panic!("the venue sets no timers");
        }
        fn on_command(&mut self, cx: &mut Cx<'_, ()>, command: Command) {
            match command {
                Command::PlaceOrders { command, orders } => {
                    self.placed.extend(orders);
                    cx.done(command, r#"["7","8"]"#.into());
                }
                Command::CancelOrders { command, ids } => {
                    if let Some(id) = ids.iter().find(|id| cx.store.order(id).is_none()) {
                        cx.fail(command, format!("Order {id} not found"));
                    } else {
                        self.sent.extend(ids);
                        cx.done(command, "null".into());
                    }
                }
                Command::AmendOrder { command, id, .. } => {
                    if cx.store.order(&id).is_none() {
                        cx.fail(command, format!("Order {id} not found"));
                    } else {
                        self.sent.push(format!("amend {id}"));
                        cx.done(command, format!(r#"["{id}"]"#));
                    }
                }
                _ => {}
            }
        }
        fn book(&self, _symbol: &str) -> Option<&Book> {
            None
        }
        fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
            Box::new(std::iter::empty())
        }
    }

    fn engine(needs_stored: bool) -> Engine<StoredOnly> {
        let mut engine = crate::test_support::seeded_engine(StoredOnly {
            needs_stored,
            sent: Vec::new(),
            placed: Vec::new(),
        });
        engine.start(0.);
        engine
    }

    fn place(engine: &mut Engine<StoredOnly>, now: f64) {
        engine.handle(
            now,
            Event::Command(Command::PlaceOrders {
                command: 1,
                orders: Vec::new(),
            }),
        );
    }

    fn cancel(engine: &mut Engine<StoredOnly>, now: f64, command: CommandId, id: &str) {
        engine.handle(
            now,
            Event::Command(Command::CancelOrders {
                command,
                ids: vec![id.into()],
            }),
        );
    }

    fn results(engine: &mut Engine<StoredOnly>) -> Vec<(CommandId, Result<String, String>)> {
        engine
            .drain_actions()
            .filter_map(|action| match action {
                Action::Notice(Notice::CommandDone { command, result }) => {
                    Some((command, Ok(result)))
                }
                Action::Notice(Notice::CommandFailed { command, error }) => {
                    Some((command, Err(error.legacy_text())))
                }
                _ => None,
            })
            .collect()
    }

    fn own_timer(engine: &mut Engine<StoredOnly>) -> Option<(TimerId, f64)> {
        engine
            .drain_actions()
            .fold(None, |armed, action| match action {
                Action::SetTimer { timer, at_ms } => Some((timer, at_ms)),
                Action::ClearTimer { .. } => None,
                _ => armed,
            })
    }

    /// TEAL-1400: an edit in coins may wait for its order's placement. Its size is told when it goes
    /// on, and a refusal by then still names coins, not contracts.
    #[test]
    fn a_sized_edit_that_waits_stays_one() {
        let amend = r#"{"op":"amendOrderSize","command":2,"id":"7","symbol":"BTCUSDT","size":{"unit":"base","value":50}}"#;
        for (least, answer) in [
            (1, Ok(r#"["7"]"#)),
            (
                60,
                Err("Order size 50 BTC is below the market's minimum of 300 BTC."),
            ),
        ] {
            let listed = |least: u32| {
                let market: crate::model::Market = serde_json::from_value(serde_json::json!({
                    "id": "BTC", "symbol": "BTCUSDT", "base": "BTC", "quote": "USDT",
                    "active": true, "contractSize": 5, "precision": {"amount": 1, "price": 1},
                    "limits": {"amount": {"min": least, "max": 1000},
                               "leverage": {"min": 1, "max": 10}}
                }))
                .unwrap();
                vec![market]
            };
            let mut engine = engine(true);
            engine.store_mut().set_markets(listed(1));
            place(&mut engine, 0.);
            let _ = results(&mut engine);
            let edit = crate::command::decode_command(amend).unwrap();
            engine.handle(1., Event::Command(edit));
            let waiting: Vec<_> = engine.drain_actions().collect();
            assert!(!format!("{waiting:?}").contains("order.size_sent"));
            assert!(engine.venue().sent.is_empty(), "it waits for order 7");

            engine.store_mut().set_markets(listed(least));
            let socket = SocketId(1);
            engine.handle(2., Event::WsMessage { socket, text: "7" });
            let actions: Vec<_> = engine.drain_actions().collect();
            let told = actions.iter().filter(|action| {
                matches!(action, Action::Notice(Notice::Event(event))
                    if event.code == log_code::ORDER_SIZE_SENT)
            });
            assert_eq!(told.count(), usize::from(answer.is_ok()));
            let ended = actions.iter().find_map(|action| match action {
                Action::Notice(Notice::CommandDone { command: 2, result }) => {
                    Some(Ok(result.as_str()))
                }
                Action::Notice(Notice::CommandFailed { command: 2, error }) => {
                    Some(Err(error.message.as_str()))
                }
                _ => None,
            });
            assert_eq!(ended, Some(answer));
        }
    }

    /// TEAL-1370: an order marked `close` only ever reduces a position. Spot has none, and
    /// an order not marked `close` keeps its own flag.
    #[test]
    fn a_close_order_reaches_every_venue_as_reduce_only_except_on_spot() {
        for (symbol, is_spot) in [
            ("PERP", Some(Some(false))),
            ("UNSET", Some(None)),
            ("SPOT", Some(Some(true))),
            ("UNLISTED", None),
        ] {
            for kind in ["limit", "market", "stop_market", "take_profit_market"] {
                for close in [None, Some(false), Some(true)] {
                    for reduce_only in [None, Some(false), Some(true)] {
                        let mut engine = engine(false);
                        let markets = is_spot.map(|is_spot| {
                            let mut market: crate::model::Market =
                                serde_json::from_value(serde_json::json!({
                                    "id": symbol, "symbol": symbol, "base": symbol, "quote": "USD",
                                    "active": true,
                                    "precision": {"amount": 1, "price": 1},
                                    "limits": {"amount": {"min": 1, "max": 100},
                                               "leverage": {"min": 1, "max": 10}}
                                }))
                                .unwrap();
                            market.is_spot = is_spot;
                            market
                        });
                        engine
                            .store_mut()
                            .set_markets(markets.into_iter().collect());
                        let sent: crate::model::PlaceOrderOpts =
                            serde_json::from_value(serde_json::json!({
                                "symbol": symbol, "type": kind, "side": "sell", "amount": 2,
                                "price": 90, "close": close, "reduceOnly": reduce_only
                            }))
                            .unwrap();
                        engine.handle(
                            0.,
                            Event::Command(Command::PlaceOrders {
                                command: 1,
                                orders: vec![sent.clone()],
                            }),
                        );
                        let mut expected = sent;
                        if close == Some(true) && is_spot != Some(Some(true)) {
                            expected.reduce_only = Some(true);
                        }
                        assert_eq!(
                            serde_json::to_value(&engine.venue.placed).unwrap(),
                            serde_json::to_value([expected]).unwrap(),
                            "{symbol} {kind} close {close:?} reduce-only {reduce_only:?}"
                        );
                    }
                }
            }
        }
    }

    // AGT-120: an order that can only reduce never carries legs, on any venue; the whole
    // command is refused NotSent before the venue (whose stub would answer ["7","8"]).
    #[test]
    fn a_reduce_only_order_with_legs_is_refused_before_the_venue() {
        let order = |kind: &str, extra: &str| -> crate::model::PlaceOrderOpts {
            serde_json::from_str(&format!(
                r#"{{"symbol":"BTCUSDT","type":"{kind}","side":"sell","amount":1,"price":100{extra}}}"#
            ))
            .unwrap()
        };
        for (kind, legs, refused) in [
            ("limit", r#","reduceOnly":true,"stopLoss":120"#, true),
            ("limit", r#","reduceOnly":true,"takeProfit":80"#, true),
            (
                "limit",
                r#","reduceOnly":true,"stopLoss":0,"takeProfit":80"#,
                true,
            ),
            ("limit", r#","close":true,"stopLoss":120"#, true),
            ("market", r#","reduceOnly":true,"stopLoss":120"#, true),
            ("limit", r#","reduceOnly":true"#, false),
            (
                "limit",
                r#","reduceOnly":true,"stopLoss":0,"takeProfit":null"#,
                false,
            ),
            ("limit", r#","reduceOnly":false,"stopLoss":120"#, false),
            ("limit", r#","stopLoss":120,"takeProfit":80"#, false),
        ] {
            for needs_stored in [false, true] {
                let mut engine = engine(needs_stored);
                engine.handle(
                    0.,
                    Event::Command(Command::PlaceOrders {
                        command: 1,
                        orders: vec![order("limit", ""), order(kind, legs)],
                    }),
                );
                let outcomes: Vec<_> = engine
                    .drain_actions()
                    .filter_map(|action| match action {
                        Action::Notice(Notice::CommandDone { command, result }) => {
                            Some((command, Ok(result)))
                        }
                        Action::Notice(Notice::CommandFailed { command, error }) => {
                            Some((command, Err(error)))
                        }
                        _ => None,
                    })
                    .collect();
                assert_eq!(outcomes.len(), 1, "{legs}");
                match &outcomes[0] {
                    (1, Err(error)) if refused => {
                        assert_eq!(error.outcome, Some(crate::Outcome::NotSent), "{legs}");
                        assert_eq!(
                            error.legacy_text(),
                            crate::model::REDUCE_ONLY_LEGS_REFUSAL,
                            "{legs}"
                        );
                    }
                    (1, Ok(result)) if !refused => assert_eq!(result, r#"["7","8"]"#, "{legs}"),
                    other => panic!("{legs}: {other:?}"),
                }
            }
        }
    }

    #[test]
    fn cancel_of_an_acknowledged_placement_waits_for_the_stream_then_reaches_the_venue() {
        let mut engine = engine(true);
        place(&mut engine, 0.);
        assert_eq!(results(&mut engine), [(1, Ok(r#"["7","8"]"#.into()))]);
        // A chaser stopped mid-placement cancels the returned id at once.
        cancel(&mut engine, 1., 2, "7");
        assert!(
            engine.venue.sent.is_empty(),
            "held until the store has the order"
        );
        assert!(results(&mut engine).is_empty());
        engine.handle(
            2.,
            Event::WsMessage {
                socket: SocketId(1),
                text: "7",
            },
        );
        assert_eq!(engine.venue.sent, ["7"]);
        assert_eq!(results(&mut engine), [(2, Ok("null".into()))]);
    }

    #[test]
    fn an_amendment_of_an_acknowledged_placement_waits_too() {
        let mut engine = engine(true);
        place(&mut engine, 0.);
        engine.drain_actions().for_each(drop);
        engine.handle(
            1.,
            Event::Command(Command::AmendOrder {
                command: 2,
                id: "7".into(),
                price: Some(2.),
                amount: None,
            }),
        );
        assert!(engine.venue.sent.is_empty());
        engine.handle(
            2.,
            Event::WsMessage {
                socket: SocketId(1),
                text: "7",
            },
        );
        assert_eq!(engine.venue.sent, ["amend 7"]);
    }

    /// TEAL-1121: a placement answered with its client id is stored under the venue's.
    #[test]
    fn a_cancel_by_client_id_is_released_when_its_row_is_stored() {
        let mut engine = engine(true);
        place(&mut engine, 0.);
        engine.drain_actions().for_each(drop);
        cancel(&mut engine, 1., 2, "7");
        assert!(results(&mut engine).is_empty(), "held");
        engine.handle(
            2.,
            Event::WsMessage {
                socket: SocketId(1),
                text: "900#7",
            },
        );
        // Dispatched to the venue, which resolves client ids itself.
        assert_eq!(
            results(&mut engine),
            [(2, Err("Order 7 not found".to_owned()))]
        );
    }

    #[test]
    fn a_held_cancel_is_dispatched_at_its_deadline_and_fails_explicitly() {
        let mut engine = engine(true);
        place(&mut engine, 0.);
        engine.drain_actions().for_each(drop);
        cancel(&mut engine, 1., 2, "7");
        let (timer, at_ms) = own_timer(&mut engine).expect("an engine wake-up is armed");
        // The wait is bounded by the acknowledgement (placed at 0), not the cancel.
        assert_eq!(at_ms, ACK_WAIT_MS);
        engine.handle(at_ms, Event::TimerFired { timer });
        assert_eq!(
            results(&mut engine),
            [(2, Err("Order 7 not found".into()))],
            "the stream never reported the order: the venue answers, never silence"
        );
        // The expired id is not held again.
        cancel(&mut engine, at_ms + 1., 3, "7");
        assert_eq!(results(&mut engine), [(3, Err("Order 7 not found".into()))]);
    }

    #[test]
    fn released_cancel_disarms_the_wake_up() {
        let mut engine = engine(true);
        place(&mut engine, 0.);
        engine.drain_actions().for_each(drop);
        cancel(&mut engine, 1., 2, "7");
        let (timer, _) = own_timer(&mut engine).unwrap();
        engine.handle(
            2.,
            Event::WsMessage {
                socket: SocketId(1),
                text: "7",
            },
        );
        assert!(engine.drain_actions().any(
            |action| matches!(action, Action::ClearTimer { timer: cleared } if cleared == timer)
        ));
    }

    #[test]
    fn unrelated_ids_and_opted_out_venues_are_never_held() {
        let mut engine = engine(true);
        place(&mut engine, 0.);
        engine.drain_actions().for_each(drop);
        cancel(&mut engine, 1., 2, "unknown");
        assert_eq!(
            results(&mut engine),
            [(2, Err("Order unknown not found".into()))]
        );

        let mut engine = engine_without_hold();
        place(&mut engine, 0.);
        engine.drain_actions().for_each(drop);
        cancel(&mut engine, 1., 2, "7");
        assert_eq!(results(&mut engine), [(2, Err("Order 7 not found".into()))]);
    }

    fn stream(engine: &mut Engine<StoredOnly>, now: f64, text: &str) {
        engine.handle(
            now,
            Event::WsMessage {
                socket: SocketId(1),
                text,
            },
        );
    }

    #[test]
    fn stored_legs_and_group_children_release_a_held_cancel() {
        // OKX stores an algo order only as its `_sl` leg.
        let mut engine = engine(true);
        place(&mut engine, 0.);
        engine.drain_actions().for_each(drop);
        cancel(&mut engine, 1., 2, "7");
        stream(&mut engine, 2., "7_sl");
        assert!(
            results(&mut engine)
                .iter()
                .any(|(command, _)| *command == 2),
            "a stored leg is the order"
        );
        // Orderly stores only a TP/SL group's children, each naming the group.
        let mut grouped = engine_with_hold();
        place(&mut grouped, 0.);
        grouped.drain_actions().for_each(drop);
        cancel(&mut grouped, 1., 2, "7");
        stream(&mut grouped, 2., "70@7");
        assert!(
            results(&mut grouped)
                .iter()
                .any(|(command, _)| *command == 2)
        );
    }

    #[test]
    fn a_fill_of_an_unstored_order_shortens_its_wait_to_the_grace_period() {
        let mut engine = engine(true);
        place(&mut engine, 0.);
        engine.drain_actions().for_each(drop);
        cancel(&mut engine, 1., 2, "7");
        engine.drain_actions().for_each(drop);
        // A venue may drop a filled order rather than store it.
        stream(&mut engine, 2., "fill:7");
        let (timer, at_ms) = own_timer(&mut engine).expect("re-armed for the grace period");
        assert_eq!(at_ms, 2. + FILL_GRACE_MS);
        engine.handle(at_ms, Event::TimerFired { timer });
        assert_eq!(results(&mut engine), [(2, Err("Order 7 not found".into()))]);
    }

    #[test]
    fn a_partial_fill_before_the_order_row_keeps_the_cancel_until_the_row_lands() {
        let mut engine = engine(true);
        place(&mut engine, 0.);
        engine.drain_actions().for_each(drop);
        cancel(&mut engine, 1., 2, "7");
        // Bybit and Hyperliquid fills arrive on a topic separate from orders.
        stream(&mut engine, 2., "fill:7");
        assert!(
            results(&mut engine).is_empty(),
            "the remainder may still be live"
        );
        stream(&mut engine, 3., "7");
        assert_eq!(results(&mut engine), [(2, Ok("null".into()))]);
    }

    #[test]
    fn a_released_cancel_is_not_held_again_behind_a_later_one() {
        let mut engine = engine(true);
        place(&mut engine, 0.);
        engine.drain_actions().for_each(drop);
        cancel(&mut engine, 1., 2, "7");
        engine.handle(
            2.,
            Event::Command(Command::CancelOrders {
                command: 3,
                ids: vec!["7".into(), "8".into()],
            }),
        );
        stream(&mut engine, 3., "7");
        assert_eq!(
            results(&mut engine),
            [(2, Ok("null".into()))],
            "the first cancel goes out once 7 is stored; the second still waits for 8"
        );
        stream(&mut engine, 4., "8");
        assert_eq!(results(&mut engine), [(3, Ok("null".into()))]);
    }

    #[test]
    fn a_later_write_to_a_held_order_keeps_its_arrival_order() {
        let mut engine = engine(true);
        place(&mut engine, 0.);
        engine.drain_actions().for_each(drop);
        engine.handle(
            1.,
            Event::Command(Command::AmendOrder {
                command: 2,
                id: "7".into(),
                price: Some(2.),
                amount: None,
            }),
        );
        assert!(results(&mut engine).is_empty());
        // The id's own wait has ended while the amend is still held: the cancel
        // must not overtake it; the amend goes out first.
        cancel(&mut engine, ACK_WAIT_MS + 0.5, 3, "7");
        let order: Vec<_> = results(&mut engine)
            .into_iter()
            .map(|(command, _)| command)
            .collect();
        assert_eq!(order, [2, 3]);
    }

    #[test]
    fn a_fill_of_one_id_keeps_the_wait_for_the_others_in_the_command() {
        let mut engine = engine(true);
        place(&mut engine, 0.);
        engine.drain_actions().for_each(drop);
        engine.handle(
            1.,
            Event::Command(Command::CancelOrders {
                command: 2,
                ids: vec!["7".into(), "8".into()],
            }),
        );
        stream(&mut engine, 2., "fill:8");
        let (timer, at_ms) = own_timer(&mut engine).unwrap();
        assert_eq!(at_ms, ACK_WAIT_MS, "7 is still awaited for its full wait");
        // 7's row lands after the fill's grace; the cancel must still wait for it.
        engine.handle(2. + FILL_GRACE_MS + 1., Event::TimerFired { timer });
        assert!(results(&mut engine).is_empty());
        stream(&mut engine, 4000., "7");
        assert_eq!(results(&mut engine), [(2, Err("Order 8 not found".into()))]);
    }

    #[test]
    fn the_wake_up_never_targets_a_command_waiting_behind_another() {
        let mut engine = engine(true);
        place(&mut engine, 0.);
        engine.drain_actions().for_each(drop);
        cancel(&mut engine, 1., 2, "7");
        engine.handle(
            1.5,
            Event::Command(Command::CancelOrders {
                command: 3,
                ids: vec!["7".into(), "8".into()],
            }),
        );
        stream(&mut engine, 2., "fill:8");
        let (timer, at_ms) = own_timer(&mut engine).unwrap();
        assert_eq!(
            at_ms, ACK_WAIT_MS,
            "cancel 3 is behind cancel 2, which waits for 7"
        );
        engine.handle(at_ms, Event::TimerFired { timer });
        let order: Vec<_> = results(&mut engine)
            .into_iter()
            .map(|(command, _)| command)
            .collect();
        assert_eq!(order, [2, 3]);
        assert!(own_timer(&mut engine).is_none(), "nothing left to wake for");
    }

    #[test]
    fn an_order_stored_then_removed_does_not_hold_a_later_cancel() {
        // Hyperliquid removes terminal orders from the store.
        let mut engine = engine(true);
        place(&mut engine, 0.);
        stream(&mut engine, 1., "7");
        stream(&mut engine, 2., "remove:7");
        engine.drain_actions().for_each(drop);
        cancel(&mut engine, 3., 2, "7");
        assert_eq!(results(&mut engine), [(2, Err("Order 7 not found".into()))]);
    }

    fn engine_with_hold() -> Engine<StoredOnly> {
        engine(true)
    }

    fn engine_without_hold() -> Engine<StoredOnly> {
        engine(false)
    }
}

#[cfg(test)]
mod fill_frame_tests {
    use super::streaming_tests::market;
    use super::*;
    use crate::model::{Order, OrderSide, OrderStatus, OrderType};

    /// The private stream updates an order (`order`) or fills it (`fill`).
    struct Stream;

    fn order() -> Order {
        Order {
            id: "7".into(),
            parent_id: None,
            status: OrderStatus::Closed,
            symbol: "A".into(),
            kind: OrderType::Limit,
            side: OrderSide::Buy,
            price: 1.,
            amount: 1.,
            filled: 1.,
            remaining: 0.,
            reduce_only: false,
            close: None,
            client_order_id: None,
            time_in_force: None,
            last_update: 0.,
            trigger_type: None,
            take_profit: None,
            stop_loss: None,
            extra: None,
        }
    }

    impl Venue for Stream {
        type Pending = ();
        fn start(&mut self, _cx: &mut Cx<'_, ()>) {}
        fn on_open(&mut self, _cx: &mut Cx<'_, ()>, _socket: SocketId) {}
        fn on_message(&mut self, cx: &mut Cx<'_, ()>, _socket: SocketId, text: &str) {
            cx.store.upsert_order(order());
            if text == "fill" {
                cx.fill(Fill {
                    id: None,
                    order_id: "7".into(),
                    symbol: "A".into(),
                    side: OrderSide::Buy,
                    price: 1.,
                    amount: 1.,
                });
            }
        }
        fn on_close(&mut self, _cx: &mut Cx<'_, ()>, _socket: SocketId, _code: u16) {}
        fn on_response(&mut self, _cx: &mut Cx<'_, ()>, _pending: (), _response: Response<'_>) {}
        fn on_request_failed(&mut self, _cx: &mut Cx<'_, ()>, _pending: (), _error: &str) {}
        fn on_timer(&mut self, _cx: &mut Cx<'_, ()>, _timer: TimerId) {}
        fn on_command(&mut self, _cx: &mut Cx<'_, ()>, _command: Command) {}
        fn book(&self, _symbol: &str) -> Option<&Book> {
            None
        }
        fn books(&self) -> Box<dyn Iterator<Item = (&str, &Book)> + '_> {
            Box::new(std::iter::empty())
        }
    }

    fn started() -> Engine<Stream> {
        let mut engine = crate::test_support::seeded_engine(Stream);
        engine.start(0.);
        engine.store_mut().set_markets(vec![market("A")]);
        engine.take_frame(0.);
        engine
    }

    fn kinds(frame: Option<&[u8]>) -> Vec<u16> {
        frame
            .map(|frame| crate::wire::sections(frame).map(|(kind, _)| kind).collect())
            .unwrap_or_default()
    }

    fn message(engine: &mut Engine<Stream>, text: &str) {
        engine.handle(
            1.,
            Event::WsMessage {
                socket: SocketId(1),
                text,
            },
        );
    }

    #[test]
    fn a_book_cadence_flush_carries_the_orders_its_fills_belong_to() {
        let mut engine = started();
        message(&mut engine, "fill");
        let sections = kinds(engine.take_market_frame(1.));
        assert!(sections.contains(&section::FILLS));
        assert!(
            sections.contains(&section::ORDERS),
            "a fill must never reach a consumer before its order: {sections:?}"
        );
        assert!(
            kinds(engine.take_frame(2.)).is_empty(),
            "nothing is sent twice"
        );
    }

    #[test]
    fn a_book_cadence_flush_without_fills_leaves_store_sections_to_the_full_frame() {
        let mut engine = started();
        message(&mut engine, "order");
        assert!(!kinds(engine.take_market_frame(1.)).contains(&section::ORDERS));
        assert!(kinds(engine.take_frame(2.)).contains(&section::ORDERS));
    }
}

#[cfg(test)]
#[path = "signing_tests.rs"]
mod dispatch_signing_tests;

#[cfg(all(test, feature = "order-locks", feature = "http-plans"))]
#[path = "http_plan_boundary_tests.rs"]
mod http_plan_boundary_tests;

#[cfg(feature = "http-plans")]
#[path = "http_plan_expiry.rs"]
mod http_plan_expiry;

#[cfg(test)]
#[path = "cold_path_tests.rs"]
mod cold_path_tests;

#[cfg(all(test, feature = "order-locks"))]
#[path = "read_cover_lift_tests.rs"]
mod read_cover_lift_tests;

#[cfg(test)]
#[path = "refused_frame_hold_tests.rs"]
mod refused_frame_hold_tests;

#[cfg(all(test, feature = "order-locks"))]
#[path = "orders_refresh_tests.rs"]
mod orders_refresh_tests;

#[cfg(test)]
#[path = "retried_read_diagnostic_tests.rs"]
mod retried_read_diagnostic_tests;

#[cfg(test)]
#[path = "startup_cause_tests.rs"]
mod startup_cause_tests;
