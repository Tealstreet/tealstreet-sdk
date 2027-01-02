//! Structured engine events and health counters (docs/plans/RUST_QUALITY.md,
//! "Logging and observability"). Hosts add venue and account context.

/// Ordered so a host-set minimum compares directly.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Debug,
    Info,
    Warn,
    Error,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Debug => "debug",
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "debug" => Some(Self::Debug),
            "info" => Some(Self::Info),
            "warn" => Some(Self::Warn),
            "error" => Some(Self::Error),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub enum Value {
    Str(String),
    Num(f64),
    Bool(bool),
    /// A field whose value must never leave the engine.
    Redacted,
    /// Closed engine vocabulary, encoded as the same JSON string without allocation.
    StaticStr(&'static str),
}

impl Value {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(text) => Some(text),
            Self::StaticStr(text) => Some(text),
            _ => None,
        }
    }
}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Str(a), Self::Str(b)) => a == b,
            (Self::StaticStr(a), Self::StaticStr(b)) => a == b,
            (Self::StaticStr(a), Self::Str(b)) | (Self::Str(b), Self::StaticStr(a)) => *a == b,
            (Self::Num(a), Self::Num(b)) => a == b,
            (Self::Bool(a), Self::Bool(b)) => a == b,
            (Self::Redacted, Self::Redacted) => true,
            _ => false,
        }
    }
}

/// Wraps a sensitive value so only its presence reaches a notice.
pub struct Redacted<T>(pub T);

impl<T> std::fmt::Debug for Redacted<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(REDACTED)
    }
}

impl<T> From<Redacted<T>> for Value {
    fn from(_: Redacted<T>) -> Self {
        Self::Redacted
    }
}

impl From<String> for Value {
    fn from(value: String) -> Self {
        Self::Str(value)
    }
}

impl From<&str> for Value {
    fn from(value: &str) -> Self {
        Self::Str(value.to_owned())
    }
}

impl From<f64> for Value {
    fn from(value: f64) -> Self {
        Self::Num(value)
    }
}

impl From<u32> for Value {
    fn from(value: u32) -> Self {
        Self::Num(value.into())
    }
}

impl From<u16> for Value {
    fn from(value: u16) -> Self {
        Self::Num(value.into())
    }
}

impl From<bool> for Value {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}

/// How a [`Value::Redacted`] field is written on every wire.
pub const REDACTED: &str = "[redacted]";

/// Messages and string fields are cut to this many bytes, so a raw body can never
/// flood a notice.
pub const MAX_LOG_BYTES: usize = 512;
const ELLIPSIS: &str = "…";

pub(crate) fn cap(mut text: String) -> String {
    if text.len() > MAX_LOG_BYTES {
        let mut end = MAX_LOG_BYTES - ELLIPSIS.len();
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push_str(ELLIPSIS);
    }
    text
}

#[derive(Clone, Debug, PartialEq)]
pub struct LogEvent {
    pub level: Level,
    /// Stable dotted identifier, such as `ws.reconnect`; message text may change.
    pub code: &'static str,
    pub message: String,
    pub fields: Vec<(&'static str, Value)>,
}

/// Codes counted in [`Health`]. The engine counts socket closes, reconnects
/// on a declared socket role, HTTP failures, and auth failures it sees
/// (`deactivate`, and auth-kind startup or command failures); venues emit the
/// rest through `Cx::event`. Venues tag every credential rejection
/// `auth.rejected`, and `Cx::retried_failure_error` does the same for a private
/// read the venue refused with an auth kind: one engine event counts at most one
/// auth failure, however many of these paths report it.
pub mod code {
    pub const WS_CLOSED: &str = "ws.closed";
    pub const WS_RECONNECT: &str = "ws.reconnect";
    pub const AUTH_REJECTED: &str = "auth.rejected";
    pub const HTTP_FAILED: &str = "http.failed";
    /// The engine counts HTTP 429 itself; venues emit this only for socket limits.
    pub const RATE_LIMITED: &str = "rate_limited";
    /// Counted once per report: a single discarded snapshot or row.
    pub const SNAPSHOT_DISCARDED: &str = "snapshot.discarded";
    /// Counted once per report: one skipped row, or one summary of several.
    pub const ROW_SKIPPED: &str = "row.skipped";
    /// Frame-fed: a confirmed settings write now outlasts the data source until it agrees.
    pub const SETTINGS_HELD: &str = "settings.held";
    /// Frame-fed: uncertain writes on `symbols` (comma-separated; empty: the
    /// account) wait for the data source's orders read; ask for one
    /// (`refreshAccountOrders`) once `liftAfterMs` has passed.
    pub const ORDERS_HELD: &str = "orders.held";
    /// Frame-fed: ask `refreshAccountOrders` once, for an Unknown cancel or a venue whose
    /// write changed rows only a read can show;
    /// `symbols` is comma-separated, empty for the account. This is no fence.
    pub const ORDERS_REFRESH: &str = "orders.refresh";
    /// Frame-fed: the data source never agreed with a held setting; its value now applies.
    pub const SETTINGS_HOLD_EXPIRED: &str = "settings.hold_expired";

    /// A replyless command diagnostic; attributed commands use CommandError.
    pub const COMMAND_FAILED: &str = "command.failed";
    /// A command ID was reused while the original command remains in flight.
    pub const COMMAND_DUPLICATE: &str = "command.duplicate";
    /// Startup is still missing required data after its watchdog deadline.
    pub const STARTUP_INCOMPLETE: &str = "startup.incomplete";
    /// Repeated public startup failures; retries continue without intervention.
    pub const STARTUP_DEGRADED: &str = "startup.degraded";
    /// Both required public sections loaded after startup degradation.
    pub const STARTUP_RECOVERED: &str = "startup.recovered";
    /// A trusted public-feed update was rejected by validation.
    pub const PUBLIC_FEED_REJECTED: &str = "public_feed.rejected";

    // Not counted. Hosts and apps match these codes, never message text.
    /// A socket dropped and the venue is reconnecting it.
    pub const WS_DISCONNECTED: &str = "ws.disconnected";
    /// A public socket has not opened in 20 s; a browser sees a refused upgrade only as this.
    pub const PUBLIC_FEED_UNAVAILABLE: &str = "ws.public_unavailable";
    /// A public socket opened after `PUBLIC_FEED_UNAVAILABLE`; hosts can take that notice down.
    pub const PUBLIC_FEED_RECOVERED: &str = "ws.public_recovered";
    /// A private or user-data stream could not be established or kept alive.
    pub const STREAM_UNAVAILABLE: &str = "stream.unavailable";
    /// A frame or response could not be decoded and was ignored.
    pub const STREAM_MALFORMED: &str = "stream.malformed";
    /// The venue refused a subscription, or one would exceed its limits.
    pub const SUBSCRIPTION_REJECTED: &str = "subscription.rejected";
    /// This engine has no feed of its own, so it counts no ticker deliveries: a price rule can't run.
    pub const TICKER_RECEIPTS_UNSUPPORTED: &str = "ticker_receipts.unsupported";
    /// A demanded stream will be subscribed when its existing startup work completes.
    pub const SUBSCRIPTION_DEFERRED: &str = "subscription.deferred";
    /// A repair ran: its topic, whether it resubscribed or reconnected, and the feed's last data.
    pub const SUBSCRIPTION_REPAIRED: &str = "subscription.repaired";
    /// The subscriptions one account's socket holds, against a venue's per-IP cap.
    pub const SUBSCRIPTION_COUNT: &str = "subscription.count";
    /// A working order the SDK cannot read holds the account's order list stale, so
    /// order-based protection (Auto SL) waits; once per order, with `orderId` and `symbol`.
    pub const ORDERS_UNREADABLE: &str = "orders.unreadable";
    /// An `orders.unreadable` order has ended or become readable; same fields.
    pub const ORDERS_READABLE: &str = "orders.readable";
    /// A REST read failed; the venue retries on its own schedule.
    pub const REQUEST_FAILED: &str = "request.failed";
    /// Reads are paused after the venue limited them.
    pub const REQUEST_PAUSED: &str = "request.paused";
    /// A price needed for valuation is missing; the previous value is kept.
    pub const VALUATION_UNAVAILABLE: &str = "valuation.unavailable";
    /// The venue rejected an order write. With an `orderId` field it is the venue's decision
    /// on that acknowledged order (`Cx::exchange_cancelled`, `Cx::leg_dropped`).
    pub const ORDER_REJECTED: &str = "order.rejected";
    /// The venue's decision to take the acknowledged order named by `orderId`. Only a venue
    /// that decides after its placement answer sends it (`Cx::order_accepted`).
    pub const ORDER_ACCEPTED: &str = "order.accepted";
    /// The account's order stream is subscribed (`Cx::order_stream_live`).
    pub const ORDER_STREAM_LIVE: &str = "orders.stream_live";
    /// An order was carried out only in part: a market order's rest was cancelled, or a stop does
    /// not cover its whole size. Also one whose fill cannot be confirmed. Hosts show it to the user.
    pub const ORDER_PARTIALLY_FILLED: &str = "order.partially_filled";
    /// Part of an order filled while the rest keeps resting, and nothing covers that part yet.
    /// Hosts show it to the user. Once per order, with `orderId` and `symbol`.
    pub const ORDER_PART_UNPROTECTED: &str = "order.part_unprotected";
    /// An opening order's size was cut to the venue's step, with its `command`, `index` in it,
    /// `symbol`, and `entered` and `rounded` in order-amount units (TEAL-1400). Hosts put it on
    /// the command's answer, so it passes every log level.
    pub const ORDER_SIZE_ROUNDED: &str = "order.size_rounded";
    /// What an order sized in coins or dollars goes out as, with its `command`, `index` in it,
    /// `symbol`, `unit` (`base` or `quote`), `sent` and, unless it is the whole position,
    /// `entered` (TEAL-1400). Part of the command's answer, like `ORDER_SIZE_ROUNDED`.
    pub const ORDER_SIZE_SENT: &str = "order.size_sent";
    /// A resting stop now closes only part of the position and is worth too little to be carried out
    /// when it fires. Hosts show it to the user. `smallestSize` is absent when only the whole position works.
    pub const STOP_TOO_SMALL: &str = "order.stop_too_small";
    /// An entry was placed again without the stop loss it had, because that stop was cancelled.
    /// Hosts show it to the user, with its `symbol`.
    pub const ORDER_WITHOUT_STOP: &str = "order.without_stop";
    /// The venue cancelled a stop loss or take profit as it fired, so it did not close the position.
    /// Hosts show it to the user, with its `symbol` and `orderId`.
    pub const STOP_CANCELLED_ON_FIRING: &str = "order.stop_cancelled_on_firing";
    /// A stop for a whole position had no such position left to close, so the SDK cancelled it or
    /// could not confirm that. Hosts show it to the user, with its `symbol` and `orderId`.
    pub const STOP_WITHOUT_POSITION: &str = "order.stop_without_position";
    /// The stop loss or take profit of an entry is an order of its own, and its entry went out without
    /// it, or the position is open without it. Hosts show it to the user, with its `symbol`.
    pub const ENTRY_STOP: &str = "order.entry_stop";
    /// An account's live updates have been missing for a while (TEAL-1517). Hosts show it to the
    /// user. Once per outage, whose start is `since`; `ACCOUNT_UPDATES_BACK` ends it.
    pub const ACCOUNT_UPDATES_MISSING: &str = "account.updates_missing";
    /// The live updates an `ACCOUNT_UPDATES_MISSING` told of are back, with the same `since`. At Info.
    pub const ACCOUNT_UPDATES_BACK: &str = "account.updates_back";
    /// Warnings a host passes on as text for its user; any other warning reaches only the log.
    /// `rust.exchange.ts` holds the same list for a page's own engine.
    pub const SHOWN: [&str; 7] = [
        ORDER_PART_UNPROTECTED,
        STOP_TOO_SMALL,
        ORDER_WITHOUT_STOP,
        STOP_CANCELLED_ON_FIRING,
        STOP_WITHOUT_POSITION,
        ENTRY_STOP,
        ACCOUNT_UPDATES_MISSING,
    ];
    /// One leg of a multi-order command (bracket, close, replace) failed.
    pub const CHILD_LEG_FAILED: &str = "child_leg.failed";
    /// Existing orders were cancelled or replaced as part of a command.
    pub const ORDERS_REPLACED: &str = "orders.replaced";
    /// A history walk stopped before covering its whole range.
    pub const HISTORY_INCOMPLETE: &str = "history.incomplete";
    /// A request asked for something this venue does not support.
    pub const COMMAND_UNSUPPORTED: &str = "command.unsupported";
    /// Account options are invalid, so the venue cannot start as configured.
    pub const CONFIG_INVALID: &str = "config.invalid";
    /// An order left before the account's setup was known to be wrong.
    pub const ORDER_SENT_UNCHECKED: &str = "order.sent_unchecked";
    /// A setting change was applied, but may behave unexpectedly as the user asked it.
    pub const SETTING_CAUTION: &str = "setting.caution";
    /// Startup progress, such as markets loaded.
    pub const STARTUP_PROGRESS: &str = "startup.progress";
    /// A routine account summary, logged at Debug.
    pub const BALANCE_SUMMARY: &str = "balance.summary";
    /// Hyperliquid refused this start's referral code, logged at Info.
    pub const REFERRER_UNSET: &str = "referrer.unset";
    /// An account's referral code was set, logged at Info.
    pub const REFERRER_SET: &str = "referrer.set";
    /// This start's referral write has no proven outcome, logged at Info.
    pub const REFERRER_UNCONFIRMED: &str = "referrer.unconfirmed";

    /// The code for a startup refusal, from the error's kind: only a
    /// credential rejection is `auth.rejected`.
    pub fn for_startup_error(error: &crate::error::VenueError) -> &'static str {
        use crate::error::ErrorKind;
        match error.kind {
            Some(ErrorKind::AuthInvalid | ErrorKind::AuthExpired | ErrorKind::AuthPermission) => {
                AUTH_REJECTED
            }
            Some(ErrorKind::InvalidInput | ErrorKind::Unsupported) => CONFIG_INVALID,
            _ => REQUEST_FAILED,
        }
    }
}

/// Counters since engine construction, read by hosts through `getHealth()`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Health {
    pub ws_opened: u32,
    pub ws_closed: u32,
    pub reconnects: u32,
    pub auth_failures: u32,
    pub http_failures: u32,
    pub rate_limited: u32,
    pub snapshots_discarded: u32,
    pub rows_skipped: u32,
    /// Engine clock time of the newest frame on a private-role socket. Venues
    /// that carry public feeds on that socket (Hyperliquid) advance it with them.
    pub last_private_message_ms: Option<f64>,
}

impl Health {
    pub(crate) fn count(&mut self, code: &str) {
        let counter = match code {
            code::WS_CLOSED => &mut self.ws_closed,
            code::WS_RECONNECT => &mut self.reconnects,
            code::AUTH_REJECTED => &mut self.auth_failures,
            code::HTTP_FAILED => &mut self.http_failures,
            code::RATE_LIMITED => &mut self.rate_limited,
            code::SNAPSHOT_DISCARDED => &mut self.snapshots_discarded,
            code::ROW_SKIPPED => &mut self.rows_skipped,
            _ => return,
        };
        *counter = counter.saturating_add(1);
    }
}

#[cfg(test)]
mod value_tests {
    use super::Value;

    #[test]
    fn static_and_owned_strings_have_equal_text_value() {
        assert_eq!(
            Value::StaticStr("neverStarted"),
            Value::from("neverStarted")
        );
        assert_eq!(Value::from("timeout"), Value::StaticStr("timeout"));
        assert_ne!(Value::StaticStr("started"), Value::StaticStr("failed"));
        assert_ne!(Value::StaticStr("1"), Value::Num(1.));
        assert_ne!(Value::Num(f64::NAN), Value::Num(f64::NAN));
    }
}
