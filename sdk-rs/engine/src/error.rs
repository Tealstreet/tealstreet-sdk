//! Structured command and lifecycle failures. `message` is the user-facing
//! text hosts have always shown; the other fields let consumers classify a
//! failure without matching that text.
#[cfg(feature = "bingx-write-diagnostics")]
#[path = "error/bingx_write_shape.rs"]
pub mod bingx_write_shape;

use serde::Serialize;
use std::fmt;

/// Closed host-to-engine failure label; only exact relay refusal evidence produces it.
pub const UNSUPPORTED_VENUE_ROUTE_FAILURE: &str =
    "HTTP transport request failed (cause: unsupported-venue-route)";

/// The reason text for a reduce-only order the venue refused. It names no cause: a code
/// such as Binance -2022 does not say whether any position exists.
pub const REDUCE_ONLY_REFUSED: &str = "the reduce-only order would not reduce a position";

/// The reason text ending every post-only order the venue refused, or cancelled after accepting
/// it, because it would have taken liquidity. Consumers test `message.ends_with` it (TEAL-209).
pub const POST_ONLY_REFUSED: &str = "the post-only order would have taken liquidity";

/// Ends the refusal of a cancel that would leave the filled part of an order without its stop
/// (TEAL-1267). Consumers test that the message contains it, as other orders' results may follow,
/// to offer the cancel without a stop.
pub const CANCEL_HELD: &str = "cancelling now would leave the filled part without a stop";

/// How a cancel-all ends beside an unconfirmed order, which it cannot reach before it arrives.
pub const UNCERTAIN_AFTER_CANCEL_ALL: &str =
    "An earlier order hasn’t been confirmed and may still be open. Check your open orders.";

/// The same beside an order that was only just sent: the exchange accepted it, no list shows it yet, and
/// its cancel has no answer or takes the row it still lacks.
pub const UNHEARD_AFTER_CANCEL_ALL: &str = "An order you just sent isn’t confirmed as cancelled and may still be open. Check it on the exchange, or cancel again.";

/// How a cancel-all on `symbol` (empty: every symbol) ends that `cancelled` all orders it knew of while
/// the exchange's own list, which may show others, could not be read whole. It names both.
pub fn unlisted_after_cancel_all(symbol: &str, cancelled: usize) -> String {
    let on = match symbol {
        "" => String::new(),
        symbol => format!("{symbol} "),
    };
    let orders = match cancelled {
        0 => {
            return format!(
                "The exchange didn’t confirm that no {on}order is left, so some may still be open. Check your open orders."
            );
        }
        1 => "order was",
        _ => "orders were",
    };
    format!(
        "{cancelled} {on}{orders} cancelled, but the exchange didn’t confirm that none is left, so others may still be open. Check your open orders."
    )
}

/// What a cancel-all on `symbol` (empty: every symbol) says while it still looks for other orders.
pub fn looking_after_cancel_all(symbol: &str) -> String {
    match symbol {
        "" => "Still checking whether other orders are open.".into(),
        symbol => format!("Still checking whether other {symbol} orders are open."),
    }
}

/// How a cancel-all ends when a stop, take-profit or closing order was placed while it ran: that
/// one protects a position, so it stays.
pub const KEPT_AFTER_CANCEL_ALL: &str = "Your other orders were cancelled. A stop or closing order that appeared meanwhile is still open.";
/// The same for `count` of them.
pub fn kept_after_cancel_all(count: usize) -> String {
    if count < 2 {
        return KEPT_AFTER_CANCEL_ALL.into();
    }
    format!(
        "Your other orders were cancelled. {count} stops or closing orders that appeared meanwhile are still open."
    )
}

/// What an order with no confirmed outcome tells the user, bracket-cancel notes included. NX
/// keeps this exact text on screen (`UNKNOWN_ORDER_OUTCOME_MESSAGE`), as it does "may still be open".
pub const UNCONFIRMED_ORDER: &str =
    "We couldn’t confirm this order. Check Open Orders and Positions before trying again.";

/// `message` with its closing full stop dropped and [`POST_ONLY_REFUSED`] appended, for a site
/// whose kind and outcome are not a plain refusal (a venue that cancelled the resting order).
pub fn post_only_refused_text(message: &str) -> String {
    let message = message.trim_end().trim_end_matches('.');
    format!("{message}: {POST_ONLY_REFUSED}")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(any(test, feature = "test-support"), derive(serde::Deserialize))]
#[serde(rename_all = "camelCase")]
pub enum ErrorKind {
    Rejected,
    InvalidInput,
    InsufficientBalance,
    AuthInvalid,
    AuthExpired,
    AuthPermission,
    RateLimited,
    Network,
    Timeout,
    VenueUnavailable,
    Unsupported,
    Internal,
}

impl ErrorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rejected => "rejected",
            Self::InvalidInput => "invalidInput",
            Self::InsufficientBalance => "insufficientBalance",
            Self::AuthInvalid => "authInvalid",
            Self::AuthExpired => "authExpired",
            Self::AuthPermission => "authPermission",
            Self::RateLimited => "rateLimited",
            Self::Network => "network",
            Self::Timeout => "timeout",
            Self::VenueUnavailable => "venueUnavailable",
            Self::Unsupported => "unsupported",
            Self::Internal => "internal",
        }
    }
}

/// Whether a write reached the venue. `None` on [`VenueError`] means the site
/// has not classified it, never that it is safe to resend.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(any(test, feature = "test-support"), derive(serde::Deserialize))]
#[serde(rename_all = "camelCase")]
pub enum Outcome {
    NotSent,
    Rejected,
    Unknown,
}

/// Exact native order identities retained for partial or uncertain commands.
/// With Unknown, identities are reconciliation evidence, not proof of attributed
/// caller-leg success. Codecs unable to map rows to caller orders leave counts unset.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Partial {
    pub order_ids: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed_index: Option<usize>,
}

/// Definitive builder approval refusal; unknown/failed checks never carry this.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum BuilderAuthorizationReason {
    Unauthorized,
    CapTooLow,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BuilderAuthorization {
    pub code: &'static str,
    pub reason: BuilderAuthorizationReason,
    pub required_raw: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authorized_raw: Option<u32>,
}

/// Closed failure classifications; no raw venue text enters this field.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ErrorCause {
    UnsupportedVenueRoute,
    /// Native proof that a closing order has no position to reduce.
    ReduceOnlyNoPosition,
    /// Native proof of a post-only refusal or auto-cancel because it would match.
    PostOnlyWouldTake,
    /// The target order was already filled or cancelled, and this write changed nothing:
    /// the venue refused it, or its own report of the fill stopped it unsent. An expected
    /// refusal, never set on an Unknown outcome.
    OrderGone,
    /// The venue refused the signed transaction's sequence number (nonce) even after a
    /// fresh resync, so it was not accepted: an expected refusal, never on an Unknown.
    /// A tag on an ordinary refusal, not `classify::Verdict::NonceRefused` (NotSent, no resend).
    StaleNonce,
    /// Refused before entry: an earlier order on the symbol waits for a fresh orders read,
    /// after which the same order may be sent. Nothing went out.
    OrderFenced,
    /// Tealstreet's own proxy refused our login before it forwards anything, so nothing was
    /// sent. The SDK never resends the order on its own.
    ProxyAuthorization,
    /// The account's saved setup lets nothing be sent, so every other order is refused the same way
    /// until it changes. Nothing went out.
    AccountSetup,
    /// The Phemex trading table is full. The refused write was never dispatched.
    #[cfg(any(not(target_arch = "wasm32"), feature = "phemex-trading-capacity"))]
    PhemexTradingCapacity,
    ProtectiveAmendRefused,
    #[serde(rename = "WRITE_HTTP_4XX")]
    WriteHttp4xx,
    #[serde(rename = "WRITE_HTTP_5XX")]
    WriteHttp5xx,
    WriteTimeout,
    WriteDecodeUnproven,
    WriteInterrupted,
    HistoryRateLimited,
    HistoryAuthInvalid,
    HistoryAuthPermission,
    HistoryInvalidParams,
    HistoryVenueError,
    HistoryHttpError,
    HistoryDecode,
    HistoryCursorStalled,
    HistoryPageLimit,
    HistoryWindowMismatch,
    HistoryNetwork,
    HistoryTimeout,
}

impl ErrorCause {
    pub fn unproven_write_http(status: u16) -> Option<Self> {
        match status {
            400..=499 => Some(Self::WriteHttp4xx),
            500..=599 => Some(Self::WriteHttp5xx),
            _ => None,
        }
    }

    pub fn interrupted_write(kind: ErrorKind) -> Self {
        match kind {
            ErrorKind::Timeout => Self::WriteTimeout,
            ErrorKind::Internal => Self::WriteDecodeUnproven,
            _ => Self::WriteInterrupted,
        }
    }

    pub fn order_refusal_str(self) -> Option<&'static str> {
        match self {
            Self::ReduceOnlyNoPosition => Some("REDUCE_ONLY_NO_POSITION"),
            Self::PostOnlyWouldTake => Some("POST_ONLY_WOULD_TAKE"),
            _ => None,
        }
    }

    pub(crate) fn expected_refusal(self) -> bool {
        matches!(self, Self::OrderGone | Self::StaleNonce) || self.order_refusal_str().is_some()
    }
}

/// Closed native row schemas; never includes a symbol, identity or response text.
#[cfg(feature = "history-row-diagnostics")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum HistorySchema {
    BitgetClassicFills,
    BitgetUtaFills,
    BitgetClassicOrders,
    BitgetUtaOrders,
    BitgetClassicIncome,
    BitgetUtaIncome,
    BitgetPublicTrades,
    KrakenFills,
    KrakenOrders,
    KrakenIncome,
    BingxIncome,
    BingxOrders,
}

#[cfg(feature = "history-row-diagnostics")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum HistoryDecodeReason {
    RowShape,
    Identity,
    Symbol,
    Quantity,
    FilledQuantity,
    Timestamp,
    TimestampOrder,
    Side,
    OrderStatus,
    OrderType,
    Fee,
    Market,
    Economics,
    QuantityNegative,
    QuantityZero,
    FilledQuantityNegative,
    FilledQuantityExceedsQuantity,
    QuantityDecimal,
    FilledQuantityDecimal,
    TimestampDecimal,
    LastUpdateTimestampDecimal,
    LimitPriceDecimal,
    FieldType,
    FieldValue,
    EnvelopeShape,
    EnvelopeCode,
    DataShape,
}

#[cfg(feature = "history-row-diagnostics")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum HistoryDecodeField {
    #[serde(rename = "root")]
    Root,
    #[serde(rename = "code")]
    Code,
    #[serde(rename = "msg")]
    Message,
    #[serde(rename = "data")]
    Data,
    #[serde(rename = "data.orders")]
    DataOrders,
    #[serde(rename = "row")]
    Row,
    #[serde(rename = "row.symbol")]
    Symbol,
    #[serde(rename = "row.incomeType")]
    IncomeType,
    #[serde(rename = "row.income")]
    Income,
    #[serde(rename = "row.asset")]
    Asset,
    #[serde(rename = "row.time")]
    Time,
    #[serde(rename = "row.tranId")]
    TranId,
    #[serde(rename = "row.tradeId")]
    TradeId,
    #[serde(rename = "row.orderId")]
    OrderId,
    #[serde(rename = "row.side")]
    Side,
    #[serde(rename = "row.type")]
    OrderType,
    #[serde(rename = "row.status")]
    Status,
    #[serde(rename = "row.price")]
    Price,
    #[serde(rename = "row.avgPrice")]
    AveragePrice,
    #[serde(rename = "row.origQty")]
    Quantity,
    #[serde(rename = "row.executedQty")]
    FilledQuantity,
    #[serde(rename = "row.reduceOnly")]
    ReduceOnly,
    #[serde(rename = "row.positionSide")]
    PositionSide,
    #[serde(rename = "row.updateTime")]
    UpdateTime,
}

#[cfg(feature = "history-row-diagnostics")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum HistoryExpectedType {
    Object,
    Array,
    Integer,
    String,
    NumberOrNumericString,
    StringOrInteger,
    BooleanOrStringOrNull,
    StringOrNull,
    StringOrIntegerOrNull,
    ArrayOrObject,
}

#[cfg(feature = "history-row-diagnostics")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum HistoryJsonType {
    Missing,
    InvalidJson,
    Null,
    Boolean,
    Number,
    String,
    Array,
    Object,
}

#[cfg(feature = "history-row-diagnostics")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum HistoryEnvelopeCode {
    Present,
    Absent,
    Unavailable,
}

#[cfg(feature = "history-row-diagnostics")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryDecodeShape {
    pub field: HistoryDecodeField,
    pub expected: HistoryExpectedType,
    pub actual: HistoryJsonType,
    pub envelope_code: HistoryEnvelopeCode,
}

// Preserve the original two-byte optional detail in every VenueError queue.
// BingX's expected type is fixed by its field/schema, never response content.
#[cfg(feature = "history-row-diagnostics")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HistoryDecode(std::num::NonZeroU16);

#[cfg(feature = "history-row-diagnostics")]
impl HistoryDecode {
    pub fn new(schema: HistorySchema, reason: HistoryDecodeReason) -> Self {
        Self(
            std::num::NonZeroU16::new(((schema as u16) << 5 | reason as u16) + 1)
                .expect("closed schema/reason fits below the shape tag"),
        )
    }

    pub fn with_shape(
        schema: HistorySchema,
        reason: HistoryDecodeReason,
        shape: HistoryDecodeShape,
    ) -> Option<Self> {
        use HistorySchema as S;
        if !matches!(schema, S::BingxIncome | S::BingxOrders)
            || shape.expected != Self::expected(schema, shape.field)
        {
            return None;
        }
        let reason = Self::SHAPE_REASONS.iter().position(|r| *r == reason)? as u16;
        let bits = 0x8000
            | (u16::from(schema == S::BingxOrders) << 14)
            | reason << 10
            | (shape.envelope_code as u16) << 8
            | (shape.actual as u16) << 5
            | shape.field as u16;
        std::num::NonZeroU16::new(bits).map(Self)
    }

    const SHAPE_REASONS: [HistoryDecodeReason; 9] = {
        use HistoryDecodeReason as R;
        [
            R::RowShape,
            R::FieldType,
            R::FieldValue,
            R::EnvelopeShape,
            R::EnvelopeCode,
            R::DataShape,
            R::Side,
            R::OrderType,
            R::OrderStatus,
        ]
    };

    /// The fixed BingX schema determines the expected type, never response values.
    pub fn expected(schema: HistorySchema, field: HistoryDecodeField) -> HistoryExpectedType {
        use HistoryDecodeField as F;
        use HistoryExpectedType as E;
        match field {
            F::Root | F::Row => E::Object,
            F::Code => E::Integer,
            F::Data if schema == HistorySchema::BingxOrders => E::ArrayOrObject,
            F::Data | F::DataOrders => E::Array,
            F::TranId | F::OrderId => E::StringOrInteger,
            F::TradeId => E::StringOrIntegerOrNull,
            F::ReduceOnly => E::BooleanOrStringOrNull,
            F::PositionSide => E::StringOrNull,
            F::Income
            | F::Time
            | F::Price
            | F::AveragePrice
            | F::Quantity
            | F::FilledQuantity
            | F::UpdateTime => E::NumberOrNumericString,
            F::Message
            | F::Symbol
            | F::IncomeType
            | F::Asset
            | F::Side
            | F::OrderType
            | F::Status => E::String,
        }
    }
}

#[cfg(feature = "history-row-diagnostics")]
impl HistoryDecode {
    // One concrete JSON encoder avoids duplicating this cold detail across sinks.
    #[inline(never)]
    fn wire_json(&self) -> serde_json::Result<Box<serde_json::value::RawValue>> {
        use HistoryDecodeField as F;
        use HistorySchema as H;
        const SCHEMAS: &[&str] = &[
            "bitgetClassicFills",
            "bitgetUtaFills",
            "bitgetClassicOrders",
            "bitgetUtaOrders",
            "bitgetClassicIncome",
            "bitgetUtaIncome",
            "bitgetPublicTrades",
            "krakenFills",
            "krakenOrders",
            "krakenIncome",
            "bingxIncome",
            "bingxOrders",
        ];
        const REASONS: &[&str] = &[
            "rowShape",
            "identity",
            "symbol",
            "quantity",
            "filledQuantity",
            "timestamp",
            "timestampOrder",
            "side",
            "orderStatus",
            "orderType",
            "fee",
            "market",
            "economics",
            "quantityNegative",
            "quantityZero",
            "filledQuantityNegative",
            "filledQuantityExceedsQuantity",
            "quantityDecimal",
            "filledQuantityDecimal",
            "timestampDecimal",
            "lastUpdateTimestampDecimal",
            "limitPriceDecimal",
            "fieldType",
            "fieldValue",
            "envelopeShape",
            "envelopeCode",
            "dataShape",
        ];
        const FIELDS: &[F] = &[
            F::Root,
            F::Code,
            F::Message,
            F::Data,
            F::DataOrders,
            F::Row,
            F::Symbol,
            F::IncomeType,
            F::Income,
            F::Asset,
            F::Time,
            F::TranId,
            F::TradeId,
            F::OrderId,
            F::Side,
            F::OrderType,
            F::Status,
            F::Price,
            F::AveragePrice,
            F::Quantity,
            F::FilledQuantity,
            F::ReduceOnly,
            F::PositionSide,
            F::UpdateTime,
        ];
        const PATHS: &[&str] = &[
            "root",
            "code",
            "msg",
            "data",
            "data.orders",
            "row",
            "row.symbol",
            "row.incomeType",
            "row.income",
            "row.asset",
            "row.time",
            "row.tranId",
            "row.tradeId",
            "row.orderId",
            "row.side",
            "row.type",
            "row.status",
            "row.price",
            "row.avgPrice",
            "row.origQty",
            "row.executedQty",
            "row.reduceOnly",
            "row.positionSide",
            "row.updateTime",
        ];
        const EXPECTED: &[&str] = &[
            "object",
            "array",
            "integer",
            "string",
            "numberOrNumericString",
            "stringOrInteger",
            "booleanOrStringOrNull",
            "stringOrNull",
            "stringOrIntegerOrNull",
            "arrayOrObject",
        ];
        const ACTUAL: &[&str] = &[
            "missing",
            "invalidJson",
            "null",
            "boolean",
            "number",
            "string",
            "array",
            "object",
        ];
        const CODES: &[&str] = &["present", "absent", "unavailable"];
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Shape {
            field: &'static str,
            expected: &'static str,
            actual: &'static str,
            envelope_code: &'static str,
        }
        #[derive(Serialize)]
        struct Wire {
            schema: &'static str,
            reason: &'static str,
            #[serde(skip_serializing_if = "Option::is_none")]
            shape: Option<Shape>,
        }
        let bits = self.0.get();
        let wire = if bits & 0x8000 == 0 {
            let bits = bits - 1;
            Wire {
                schema: SCHEMAS[(bits >> 5) as usize],
                reason: REASONS[(bits & 31) as usize],
                shape: None,
            }
        } else {
            let schema = if bits & 0x4000 == 0 {
                H::BingxIncome
            } else {
                H::BingxOrders
            };
            let field_index = (bits & 31) as usize;
            Wire {
                schema: SCHEMAS[schema as usize],
                reason: REASONS[Self::SHAPE_REASONS[((bits >> 10) & 15) as usize] as usize],
                shape: Some(Shape {
                    field: PATHS[field_index],
                    expected: EXPECTED[Self::expected(schema, FIELDS[field_index]) as usize],
                    actual: ACTUAL[((bits >> 5) & 7) as usize],
                    envelope_code: CODES[((bits >> 8) & 3) as usize],
                }),
            }
        };
        serde_json::value::to_raw_value(&wire)
    }
}

#[cfg(feature = "history-row-diagnostics")]
impl Serialize for HistoryDecode {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.wire_json()
            .map_err(serde::ser::Error::custom)?
            .serialize(serializer)
    }
}

// A thin optional pointer offsets the closed diagnostic without growing native
// error queues or Result error variants. Its JSON and string view stay unchanged.
#[cfg(feature = "bingx-write-diagnostics")]
#[derive(Clone, PartialEq, Serialize)]
#[serde(transparent)]
pub struct VenueMessage(Box<MessageText>);
#[cfg(feature = "bingx-write-diagnostics")]
#[derive(Clone, PartialEq, Serialize)]
#[serde(transparent)]
struct MessageText {
    text: String,
}
#[cfg(feature = "bingx-write-diagnostics")]
impl std::ops::Deref for VenueMessage {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0.text
    }
}
#[cfg(feature = "bingx-write-diagnostics")]
impl VenueMessage {
    pub fn into_string(self) -> String {
        self.0.text
    }
}
#[cfg(feature = "bingx-write-diagnostics")]
impl AsRef<str> for VenueMessage {
    fn as_ref(&self) -> &str {
        &self.0.text
    }
}
#[cfg(feature = "bingx-write-diagnostics")]
impl fmt::Display for VenueMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        #[cfg(not(target_arch = "wasm32"))]
        return fmt::Display::fmt(&crate::diagnostic::scrub(&self.0.text), f);
        #[cfg(target_arch = "wasm32")]
        fmt::Display::fmt(&self.0.text, f)
    }
}
#[cfg(feature = "bingx-write-diagnostics")]
impl fmt::Debug for VenueMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("VenueMessage { .. }")
    }
}
#[cfg(feature = "bingx-write-diagnostics")]
impl From<String> for VenueMessage {
    fn from(value: String) -> Self {
        Self(Box::new(MessageText {
            text: value.into_boxed_str().into_string(),
        }))
    }
}
#[cfg(feature = "bingx-write-diagnostics")]
impl From<&str> for VenueMessage {
    fn from(value: &str) -> Self {
        value.to_owned().into()
    }
}
#[cfg(feature = "bingx-write-diagnostics")]
impl From<Box<str>> for VenueMessage {
    fn from(value: Box<str>) -> Self {
        value.into_string().into()
    }
}

#[cfg(not(feature = "bingx-write-diagnostics"))]
pub type VenueMessage = Box<str>;

#[derive(Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VenueError {
    #[cfg(feature = "bingx-write-diagnostics")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bingx_write_shape: Option<bingx_write_shape::BingxWriteShape>,
    #[cfg_attr(
        not(target_arch = "wasm32"),
        serde(serialize_with = "crate::diagnostic::serialize_text")
    )]
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<ErrorKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<Outcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub venue_code: Option<String>,
    /// Closed, SDK-owned diagnostic classification, distinct from the venue's code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cause_code: Option<ErrorCause>,
    #[cfg(feature = "history-row-diagnostics")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history_decode: Option<HistoryDecode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(
        not(target_arch = "wasm32"),
        serde(serialize_with = "crate::diagnostic::serialize_optional_text")
    )]
    pub venue_message: Option<VenueMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub partial: Option<Box<Partial>>,
    /// Indexed outcomes recorded by the venue's existing write path.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elements: Option<Box<crate::write_plan::ElementOutcomes>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub builder_authorization: Option<Box<BuilderAuthorization>>,
    /// A stop or take-profit edit whose replacement was refused after its cancel landed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protection: Option<Protection>,
    /// The closed shape of the order a failed amend targeted, for diagnostics only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amend_target: Option<AmendTarget>,
    /// A command's fallback whose words describe its outcome better than its first
    /// failed leg, without claiming `protection` (a put-back of unknown outcome).
    #[serde(skip)]
    pub presents: bool,
}

impl std::fmt::Debug for VenueError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("VenueError { .. }")
    }
}

/// Closed facts about an amended order: no symbol, price or size.
// Packed into one byte so the option fits VenueError's spare padding byte.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct AmendTarget(std::num::NonZeroU8);

impl AmendTarget {
    pub fn new(
        order_type: crate::model::OrderType,
        reduce_only: bool,
        market: MarketClass,
    ) -> Self {
        use crate::model::OrderType as T;
        let order_type = match order_type {
            T::Market => 0,
            T::Limit => 1,
            T::Conditional => 2,
            T::StopLoss => 3,
            T::TakeProfit => 4,
            T::TrailingStopLoss => 5,
        };
        let market = match market {
            MarketClass::Perp => 0,
            MarketClass::BuilderPerp => 1,
            MarketClass::Spot => 2,
        };
        // Bit 0 marks presence; bits 1..=3, 4 and 5..=6 hold the closed facts.
        Self(
            std::num::NonZeroU8::MIN
                | ((market << 5) | (u8::from(reduce_only) << 4) | (order_type << 1)),
        )
    }

    pub fn order_type(self) -> crate::model::OrderType {
        use crate::model::OrderType as T;
        match self.0.get() >> 1 & 0x07 {
            0 => T::Market,
            1 => T::Limit,
            2 => T::Conditional,
            3 => T::StopLoss,
            4 => T::TakeProfit,
            _ => T::TrailingStopLoss,
        }
    }

    pub fn reduce_only(self) -> bool {
        self.0.get() & 0x10 != 0
    }

    pub fn market(self) -> MarketClass {
        match self.0.get() >> 5 & 0x03 {
            0 => MarketClass::Perp,
            1 => MarketClass::BuilderPerp,
            _ => MarketClass::Spot,
        }
    }
}

impl std::fmt::Debug for AmendTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AmendTarget")
            .field("order_type", &self.order_type())
            .field("reduce_only", &self.reduce_only())
            .field("market", &self.market())
            .finish()
    }
}

impl Serialize for AmendTarget {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Fields {
            order_type: crate::model::OrderType,
            reduce_only: bool,
            market: MarketClass,
        }
        Fields {
            order_type: self.order_type(),
            reduce_only: self.reduce_only(),
            market: self.market(),
        }
        .serialize(serializer)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum MarketClass {
    Perp,
    /// A perp listed by a builder-deployed DEX (Hyperliquid HIP-3).
    BuilderPerp,
    Spot,
}

/// What a refused protective replacement left the position with.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(any(test, feature = "test-support"), derive(serde::Deserialize))]
#[serde(rename_all = "camelCase")]
pub enum Protection {
    /// The old order was placed again, unchanged; only its id differs.
    Restored,
    /// Placing the old order again failed too: the position has no such order.
    Unprotected,
}

impl VenueError {
    pub(crate) fn unsent_without_effects(&self) -> bool {
        self.outcome == Some(Outcome::NotSent)
            && self.protection.is_none()
            && self.partial.as_ref().is_none_or(|partial| {
                partial.order_ids.is_empty()
                    && partial.total.is_none()
                    && partial.failed_index.is_none()
            })
            && self.elements.as_ref().is_none_or(|elements| {
                elements.0.iter().all(|element| match &element.result {
                    crate::write_plan::ElementResult::NotSent { error } => error
                        .as_ref()
                        .is_none_or(|error| error.unsent_without_effects()),
                    _ => false,
                })
            })
    }

    pub(crate) fn clear_unsafe_protective_refusal(&mut self) {
        if self.cause_code == Some(ErrorCause::ProtectiveAmendRefused)
            && !self.unsent_without_effects()
        {
            self.cause_code = None;
        }
    }

    /// An expected refusal is safe to present only when nothing else happened. A gone
    /// order may also be known before the write is sent (TEALSTREET-NEXT-FH3).
    #[inline(never)]
    pub(crate) fn clear_unsafe_expected_refusal(&mut self) {
        if self.cause_code.is_some_and(ErrorCause::expected_refusal)
            && self.outcome != Some(Outcome::Rejected)
            && !(self.cause_code == Some(ErrorCause::OrderGone) && self.unsent_without_effects())
        {
            self.cause_code = None;
        }
    }

    pub fn unsupported_venue_route() -> Self {
        Self::new("this venue route is unsupported by the Tealstreet relay. Change account routing or reconnect after the route is supported.")
            .kind(ErrorKind::Unsupported)
            .cause_code(ErrorCause::UnsupportedVenueRoute)
    }

    pub fn proxy_authorization() -> Self {
        Self::new("We couldn’t send this through the Tealstreet proxy. Try again in a moment.")
            .kind(ErrorKind::Network)
            .cause_code(ErrorCause::ProxyAuthorization)
    }

    pub(crate) fn http_failure(message: &str, kind: ErrorKind) -> Self {
        if message == UNSUPPORTED_VENUE_ROUTE_FAILURE {
            Self::unsupported_venue_route()
        } else {
            Self::new(message).kind(kind)
        }
    }

    pub fn new(message: impl Into<String>) -> Self {
        Self::from_message(message.into())
    }

    // Out of line so call sites share one struct initialisation (wasm size budget).
    #[inline(never)]
    fn from_message(message: String) -> Self {
        Self {
            message,
            ..Self::default()
        }
    }

    pub fn builder_authorization(mut self, detail: BuilderAuthorization) -> Self {
        self.builder_authorization = Some(Box::new(detail));
        self
    }

    pub fn kind(mut self, kind: ErrorKind) -> Self {
        self.kind = Some(kind);
        self
    }

    pub fn outcome(mut self, outcome: Outcome) -> Self {
        self.outcome = Some(outcome);
        self
    }

    pub fn venue_code(mut self, code: impl Into<String>) -> Self {
        self.venue_code = Some(code.into());
        self
    }

    pub fn cause_code(mut self, code: ErrorCause) -> Self {
        self.cause_code = Some(code);
        self
    }

    pub fn amend_target(mut self, target: AmendTarget) -> Self {
        self.amend_target = Some(target);
        self
    }

    #[cfg(feature = "history-row-diagnostics")]
    pub fn history_decode(mut self, schema: HistorySchema, reason: HistoryDecodeReason) -> Self {
        self.kind = Some(ErrorKind::Internal);
        self.cause_code = Some(ErrorCause::HistoryDecode);
        self.history_decode = Some(HistoryDecode::new(schema, reason));
        self
    }

    pub fn venue_message(mut self, message: impl Into<String>) -> Self {
        self.venue_message = Some(VenueMessage::from(message.into()));
        self
    }

    /// A reduce-only order the venue refused, at send or by cancelling it after
    /// acceptance. Every venue uses this one text so both read the same;
    /// the venue's own words stay in `venue_message`.
    pub fn reduce_only_refused(venue_text: impl Into<String>) -> Self {
        Self::new(REDUCE_ONLY_REFUSED)
            .kind(ErrorKind::Rejected)
            .outcome(Outcome::Rejected)
            .venue_message(venue_text)
    }

    /// The same refusal arriving as a cancel whose own status names it (Lighter
    /// `canceled-reduce-only`); a cancel that names no cause must not use this.
    pub fn reduce_only_cancelled(
        venue: &str,
        side: crate::model::OrderSide,
        symbol: &str,
        venue_text: impl Into<String>,
    ) -> Self {
        let side = match side {
            crate::model::OrderSide::Buy => "buy",
            crate::model::OrderSide::Sell => "sell",
        };
        let mut error = Self::reduce_only_refused(venue_text);
        error.message =
            format!("{venue} cancelled the {side} {symbol} order: {REDUCE_ONLY_REFUSED}");
        error
    }

    /// A post-only order the venue refused at send, or cancelled after acceptance, because it
    /// would have taken liquidity. `message` is the text this refusal always read, kept as the
    /// prefix (less a closing full stop) so existing readers still match it;
    /// [`POST_ONLY_REFUSED`] ends it.
    pub fn post_only_refused(message: impl Into<String>, venue_text: impl Into<String>) -> Self {
        Self::new(post_only_refused_text(&message.into()))
            .kind(ErrorKind::Rejected)
            .outcome(Outcome::Rejected)
            .cause_code(ErrorCause::PostOnlyWouldTake)
            .venue_message(venue_text)
    }

    /// A non-finite delay is dropped rather than serialized as `null`.
    pub fn retry_after_ms(mut self, ms: f64) -> Self {
        self.retry_after_ms = ms.is_finite().then_some(ms);
        self
    }

    /// Records accepted orders; an empty list leaves the error whole.
    pub fn partial(self, order_ids: &[String], total: usize, failed_index: usize) -> Self {
        self.partial_with(order_ids, Some(total), Some(failed_index))
    }

    /// Records accepted orders whose position in the caller's batch is unknown.
    pub fn partial_ids(self, order_ids: &[String]) -> Self {
        self.partial_with(order_ids, None, None)
    }

    fn partial_with(
        mut self,
        order_ids: &[String],
        total: Option<usize>,
        failed_index: Option<usize>,
    ) -> Self {
        if !order_ids.is_empty() {
            self.partial = Some(Box::new(Partial {
                order_ids: order_ids.to_vec(),
                total,
                failed_index,
            }));
        }
        self
    }

    /// The `error` string hosts send today: the message, or for a partial
    /// batch the JSON object `host.mjs` unpacks into `partialOrderIds`.
    pub fn legacy_text(&self) -> String {
        let Some(partial) = &self.partial else {
            return self.message.clone();
        };
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Legacy<'a> {
            message: &'a str,
            partial_order_ids: &'a [String],
            partial_order_count: usize,
            #[serde(skip_serializing_if = "Option::is_none")]
            total_order_count: Option<usize>,
            #[serde(skip_serializing_if = "Option::is_none")]
            failed_order_index: Option<usize>,
        }
        serde_json::to_string(&Legacy {
            message: &self.message,
            partial_order_ids: &partial.order_ids,
            partial_order_count: partial.order_ids.len(),
            total_order_count: partial.total,
            failed_order_index: partial.failed_index,
        })
        .unwrap_or_else(|_| self.message.clone())
    }
}

/// Local operation failure: this call dispatched nothing new. `NotSent` never proves
/// the whole command unsent; the mutation journal overrides it from earlier
/// releases, and an earlier released read may still have reached the venue.
impl crate::request_context::Error {
    pub fn kind(self) -> ErrorKind {
        match self {
            Self::TimedOut => ErrorKind::Timeout,
            Self::Invalid | Self::Revoked | Self::Duplicate | Self::RetryForbidden => {
                ErrorKind::InvalidInput
            }
            Self::Capacity | Self::State | Self::Stale => ErrorKind::Internal,
        }
    }

    pub fn venue_error(self) -> VenueError {
        VenueError::new(self.to_string())
            .kind(self.kind())
            .outcome(Outcome::NotSent)
    }

    /// Read admission failures carry no financial outcome.
    pub fn read_venue_error(self) -> VenueError {
        VenueError::new(self.to_string()).kind(self.kind())
    }
}

impl fmt::Display for crate::request_context::Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use crate::request_context::Error;
        f.write_str(match self {
            Error::Invalid => "This request couldn’t be prepared",
            Error::Capacity => "The account’s request queue is full. Try again shortly.",
            Error::Duplicate => "Request is already in flight",
            Error::State => "This request isn’t ready to send",
            Error::TimedOut => "This request timed out",
            Error::Stale => "This request is out of date",
            Error::Revoked => "This request was interrupted",
            Error::RetryForbidden => "This request can’t be sent again",
        })
    }
}

impl From<String> for VenueError {
    fn from(message: String) -> Self {
        Self::new(message)
    }
}

impl From<&str> for VenueError {
    fn from(message: &str) -> Self {
        Self::new(message)
    }
}

impl From<&String> for VenueError {
    fn from(message: &String) -> Self {
        Self::new(message.as_str())
    }
}

/// What a refusal naming the API key's IP whitelist tells the user to do.
pub const IP_WHITELIST_HINT: &str = "The API key's IP whitelist does not include this server: add the new Tealstreet IPs to the key on the exchange";
/// For a key refusal whose text leaves the cause open (bad key, IP or permissions).
pub const IP_WHITELIST_MAYBE_HINT: &str =
    "If the API key has an IP whitelist, add the new Tealstreet IPs to it";
const IP_WHITELIST_WORDS: [&str; 10] = [
    "whitelist",
    "white list",
    "allowlist",
    "allow list",
    "bound ip",
    "unmatched ip",
    "ip not allowed",
    "ip is not allowed",
    "ip restriction",
    "invalid ip",
];

/// How plainly `text` blames the API key's IP whitelist, if it does.
fn ip_whitelist_refusal(text: &str, auth_kind: bool) -> Option<&'static str> {
    let lower = text.to_ascii_lowercase();
    // The site already says it (Bybit's own hint, GRVT, Bitget's WS login).
    if lower.contains("tealstreet ip") {
        return None;
    }
    if !lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| word == "ip")
    {
        return None;
    }
    let named = IP_WHITELIST_WORDS.iter().any(|word| lower.contains(word));
    // "Bad API key, API secret or incorrect IP whitelist" names no single cause.
    if named && !lower.contains(" or ") {
        Some(IP_WHITELIST_HINT)
    } else if named || auth_kind {
        Some(IP_WHITELIST_MAYBE_HINT)
    } else {
        None
    }
}

fn is_auth(kind: Option<ErrorKind>) -> bool {
    matches!(
        kind,
        Some(ErrorKind::AuthInvalid | ErrorKind::AuthExpired | ErrorKind::AuthPermission)
    )
}

fn with_hint(message: &str, hint: &str) -> String {
    let message = message.trim_end().trim_end_matches('.');
    format!("{message}. {hint}")
}

/// `message` with the IP whitelist hint when it blames the key's IP whitelist,
/// and whether it names that as the cause, for a notice that has only text.
pub fn ip_whitelist_text(message: &str, kind: Option<ErrorKind>) -> Option<(String, bool)> {
    let hint = ip_whitelist_refusal(message, is_auth(kind))?;
    Some((with_hint(message, hint), hint == IP_WHITELIST_HINT))
}

impl VenueError {
    /// The venue's code for an IP the key's whitelist excludes, whatever its text says.
    pub fn ip_whitelist_refused(mut self) -> Self {
        self.kind = Some(ErrorKind::AuthPermission);
        if !self.message.to_ascii_lowercase().contains("tealstreet ip") {
            self.message = with_hint(&self.message, IP_WHITELIST_HINT);
        }
        self
    }

    /// A refusal blaming the key's IP whitelist says to add the new IPs, and
    /// one that names it as the cause is an auth permission refusal, whatever
    /// the site classified: retrying cannot pass it.
    pub fn with_ip_whitelist_hint(mut self) -> Self {
        let auth = is_auth(self.kind);
        let hint = ip_whitelist_refusal(&self.message, auth).or_else(|| {
            self.venue_message
                .as_deref()
                .and_then(|venue| ip_whitelist_refusal(venue, auth))
                .filter(|_| !self.message.to_ascii_lowercase().contains("tealstreet ip"))
        });
        if let Some(hint) = hint {
            if hint == IP_WHITELIST_HINT && !auth {
                self.kind = Some(ErrorKind::AuthPermission);
            }
            self.message = with_hint(&self.message, hint);
        }
        self
    }
}

impl fmt::Display for VenueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        #[cfg(not(target_arch = "wasm32"))]
        return f.write_str(&crate::diagnostic::scrub(&self.message));
        #[cfg(target_arch = "wasm32")]
        f.write_str(&self.message)
    }
}

impl std::error::Error for VenueError {}

/// The action sentences this SDK (and its callers' retained copy) ends user text
/// with. Only these are actions: any other venue text is detail and is kept.
const GUIDANCE_ACTIONS: &[&str] = &[
    "Check your open orders before trying again",
    "Check your open orders before adding protection",
    "Check your open orders and position before adding protection",
    "Check your open orders before adding another stop",
    "Check your open orders before cancelling all orders",
    "Check your open orders before placing or editing orders",
    "Check your open orders before placing a replacement",
    "Check your open orders before making another change",
    "Check your open orders before editing it",
    "Check your open orders before editing again",
    "Check your open orders before restarting it",
    "Check your open orders before restarting them",
    "Check your open orders before restarting automated orders",
    "Check your open orders before starting it again",
    "Check your open orders before using a new order ID",
    "Check your open orders for a second stop",
    "Check your open orders for a duplicate",
    "Check your open orders and positions before trying again",
    "Check your open orders and positions for fills",
    "Check your open orders and positions",
    "Check your open orders",
    "Check your orders and positions before trying again",
    "Check your orders",
    "Check Open Orders and Positions before trying again",
    "Check Open Orders before retrying",
    "Check Open Orders",
    "Check it before stopping it again",
    "Check your leverage before trying again",
    "Check your position mode before trying again",
    "Check the setting before trying again",
];

fn is_guidance(sentence: &str) -> bool {
    let sentence = sentence.trim().trim_end_matches('.');
    GUIDANCE_ACTIONS.iter().any(|action| {
        sentence.len() == action.len()
            && sentence.get(1..) == action.get(1..)
            && sentence[..1].eq_ignore_ascii_case(&action[..1])
    })
}

/// Splits one of our trailing action sentences off user text. Anything else,
/// including venue text that starts with "Check", is returned whole.
pub fn split_action(text: &str) -> (&str, Option<&str>) {
    let text = text.trim();
    if is_guidance(text) {
        return ("", Some(text));
    }
    let mut from = text.len();
    while let Some(at) = text[..from].rfind(". ") {
        if is_guidance(&text[at + 2..]) {
            return (&text[..at], Some(&text[at + 2..]));
        }
        from = at;
    }
    (text, None)
}

/// One action for a composed text: protection advice wins, then the earliest.
fn pick_action<'a>(actions: impl IntoIterator<Item = Option<&'a str>>) -> Option<&'a str> {
    let actions: Vec<&str> = actions.into_iter().flatten().collect();
    actions
        .iter()
        .find(|action| action.contains("protection"))
        .or(actions.first())
        .copied()
}

fn finish(body: &str, action: Option<&str>) -> String {
    let body = body.trim().trim_end_matches(['.', ';', ':', ' ']);
    let Some(action) = action else {
        return body.to_owned();
    };
    let mut action = action.trim().trim_end_matches('.').to_owned();
    if let Some(first) = action.get(..1) {
        action.replace_range(..1, &first.to_uppercase());
    }
    if body.is_empty() {
        format!("{action}.")
    } else {
        format!("{body}. {action}.")
    }
}

/// Adds native `detail` after what happened. A composed text keeps one action
/// sentence, last; joining after an action would read "…again.: detail".
pub fn with_detail(text: &str, detail: &str) -> String {
    let (what, text_action) = split_action(text);
    let (detail, detail_action) = split_action(detail);
    if text_action.is_none() && detail_action.is_none() {
        // No action to keep last: the detail stays verbatim.
        return if detail.trim().is_empty() {
            text.to_owned()
        } else {
            format!("{}: {}", text.trim_end_matches('.'), detail.trim())
        };
    }
    let detail = detail.trim().trim_end_matches('.');
    let what = what.trim_end_matches('.');
    let body = if detail.is_empty() {
        what.to_owned()
    } else {
        format!("{what}: {detail}")
    };
    finish(&body, pick_action([text_action, detail_action]))
}

/// A declined replacement whose put-back of the original is unconfirmed: the
/// decline is fact, only the restore is uncertain, and one action comes last.
pub fn restore_unconfirmed_text(declined: &str, unknown: &str, detail: &str) -> String {
    let (declined, declined_action) = split_action(declined);
    let (_, unknown_action) = split_action(unknown);
    let (detail, detail_action) = split_action(detail);
    let detail = detail.trim().trim_end_matches('.');
    let declined = declined.trim_end_matches('.');
    let body = if detail.is_empty() {
        format!("{declined}; restoring the original wasn’t confirmed")
    } else {
        format!("{declined}; restoring the original wasn’t confirmed: {detail}")
    };
    finish(
        &body,
        pick_action([unknown_action, declined_action, detail_action]),
    )
}

/// Whether `message` says what `text` says, ends with exactly one action (a
/// protection action may outrank `text`'s) and has no ".;" or ".:" join.
pub fn carries_guidance(message: &str, text: &str) -> bool {
    let (body, action) = split_action(text);
    let body = body.trim_end_matches('.');
    let lower = message.to_lowercase();
    let actions = lower.matches("check your open orders").count()
        + lower.matches("check open orders").count()
        + lower
            .matches("check the setting before trying again")
            .count();
    message.contains(body)
        && !message.contains(".;")
        && !message.contains(".:")
        && (action.is_none() || (split_action(message).1.is_some() && actions == 1))
}

/// Appends a venue's terminal note to the presented message. A part the message
/// already carries is not repeated, and the result keeps one action, last.
pub fn join_note(message: &str, note: &str) -> String {
    let (body, message_action) = split_action(message);
    let body = body.trim_end_matches('.');
    let present: Vec<&str> = body
        .split("; ")
        .map(|part| part.trim_end_matches('.'))
        .collect();
    let mut actions = vec![message_action];
    let mut added: Vec<&str> = Vec::new();
    for part in note.split("; ") {
        let (part, action) = split_action(part);
        actions.push(action);
        let part = part.trim().trim_end_matches('.');
        if part.is_empty()
            || present.contains(&part)
            || body.ends_with(part)
            || added.contains(&part)
        {
            continue;
        }
        added.push(part);
    }
    let body = if added.is_empty() {
        body.to_owned()
    } else if body.is_empty() {
        added.join("; ")
    } else {
        format!("{body}; {}", added.join("; "))
    };
    match pick_action(actions) {
        Some(action) => finish(&body, Some(action)),
        None if added.is_empty() => message.to_owned(),
        None => body,
    }
}

/// What a non-stop order's edit cost: its cancel landed and nothing replaced it.
pub fn order_gone_text(symbol: &str, unknown: bool) -> String {
    order_ended_text(symbol, CANCELLED, unknown)
}

/// The same when the cancel found the order already terminal: the venue cannot
/// say whether it filled or was cancelled, so neither is claimed.
pub fn order_closed_text(symbol: &str, unknown: bool) -> String {
    order_ended_text(symbol, ALREADY_CLOSED, unknown)
}

const CANCELLED: &str = "was cancelled";
const ALREADY_CLOSED: &str = "was already closed (filled or cancelled)";

fn order_ended_text(symbol: &str, ended: &str, unknown: bool) -> String {
    if unknown {
        format!(
            "Your {symbol} order {ended}, but its replacement wasn’t confirmed. Check your open orders before trying again."
        )
    } else {
        format!("Your {symbol} order {ended} and its replacement was declined")
    }
}

/// What a stop's edit cost: its cancel landed and nothing replaced it. One text for
/// every venue, because a vanished stop is what the user must act on.
pub fn stop_gone_text(
    symbol: &str,
    side: crate::model::OrderSide,
    kind: crate::model::OrderType,
    unknown: bool,
) -> String {
    stop_ended_text(symbol, side, kind, CANCELLED, unknown)
}

/// The same when the cancel found the stop already terminal (see `order_closed_text`).
pub fn stop_closed_text(
    symbol: &str,
    side: crate::model::OrderSide,
    kind: crate::model::OrderType,
    unknown: bool,
) -> String {
    stop_ended_text(symbol, side, kind, ALREADY_CLOSED, unknown)
}

fn stop_ended_text(
    symbol: &str,
    side: crate::model::OrderSide,
    kind: crate::model::OrderType,
    ended: &str,
    unknown: bool,
) -> String {
    use crate::model::{OrderSide, OrderType};
    let position = match side {
        OrderSide::Sell => "long",
        OrderSide::Buy => "short",
    };
    let order = if kind == OrderType::TakeProfit {
        "take profit"
    } else {
        "stop"
    };
    if unknown {
        format!(
            "Your {symbol} {position} position’s {order} {ended}, but its replacement wasn’t confirmed. Check your open orders before adding protection."
        )
    } else {
        format!(
            "Your {symbol} {position} position has no {order}: the previous {order} {ended} and its replacement was declined"
        )
    }
}

/// What the error for an unconfirmed gone order says of the venue's answer. The chaser matches it.
pub const GONE_ORDER_TEXT: &str = "Order not found: already canceled or filled";

fn their_order(symbol: &str) -> String {
    if symbol.is_empty() {
        return "Your order".to_owned();
    }
    format!("Your {symbol} order")
}

/// The refusal for an order proven to have filled before its cancel.
pub fn already_filled(symbol: &str, amount: Option<(f64, f64)>) -> VenueError {
    let amount = amount
        .map(|(filled, size)| format!(" ({filled} of {size})"))
        .unwrap_or_default();
    let order = their_order(symbol);
    let mut error = VenueError::new(format!(
        "{order} had already filled{amount} before the cancel, so it was not cancelled."
    ))
    .kind(ErrorKind::Rejected)
    .outcome(Outcome::Rejected);
    error.cause_code = Some(ErrorCause::OrderGone);
    error.presents = true;
    error
}

/// Every `closed_unconfirmed` says this, whatever the venue's own words are.
pub(crate) const FILL_UNCONFIRMED: &str = "whether it filled is not confirmed yet";

/// The error for a gone order nothing proves cancelled or filled. `said` is the venue's name
/// and words.
pub fn closed_unconfirmed(symbol: &str, said: &str, triggered: bool) -> VenueError {
    let closed = if triggered {
        "had already triggered"
    } else {
        "was already closed"
    };
    let order = their_order(symbol);
    let mut error = VenueError::new(format!(
        "{order} {closed} when the cancel arrived ({said}), and {FILL_UNCONFIRMED}. Check your fills before placing it again."
    ))
    .kind(ErrorKind::Rejected)
    .outcome(Outcome::Unknown);
    error.presents = true;
    error
}

/// Whether the venue answered a cancel that the order is no longer open, with no word on how it
/// ended: what [`closed_unconfirmed`] makes.
pub fn says_closed(error: &VenueError) -> bool {
    error.presents && error.message.contains(FILL_UNCONFIRMED)
}

// Rule 5 (Sam, 2026-11-20): display wording only; outcome and no-retry checks stay.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amend_target_round_trips_every_order_type_reduce_only_and_market() {
        use crate::model::OrderType as T;
        for (order_type, order_type_json) in [
            (T::Market, "market"),
            (T::Limit, "limit"),
            (T::Conditional, "conditional"),
            (T::StopLoss, "stop_market"),
            (T::TakeProfit, "take_profit_market"),
            (T::TrailingStopLoss, "trailing_stop_market"),
        ] {
            for reduce_only in [false, true] {
                for (market, market_json) in [
                    (MarketClass::Perp, "perp"),
                    (MarketClass::BuilderPerp, "builderPerp"),
                    (MarketClass::Spot, "spot"),
                ] {
                    let target = AmendTarget::new(order_type, reduce_only, market);
                    assert_eq!(
                        (target.order_type(), target.reduce_only(), target.market()),
                        (order_type, reduce_only, market)
                    );
                    assert_eq!(
                        serde_json::to_string(&target).unwrap(),
                        format!(
                            r#"{{"orderType":"{order_type_json}","reduceOnly":{reduce_only},"market":"{market_json}"}}"#
                        )
                    );
                }
            }
        }
    }

    #[test]
    fn amend_target_serializes_named_facts_and_keeps_one_byte_option() {
        let error = VenueError::new("x").amend_target(AmendTarget::new(
            crate::model::OrderType::StopLoss,
            true,
            MarketClass::BuilderPerp,
        ));
        assert_eq!(
            serde_json::to_value(&error).unwrap()["amendTarget"],
            serde_json::json!({"orderType": "stop_market", "reduceOnly": true, "market": "builderPerp"})
        );
        assert_eq!(std::mem::size_of::<Option<AmendTarget>>(), 1);
    }

    /// A settings write's detail goes before its one action, as for orders (ECJ).
    #[test]
    fn settings_actions_stay_last() {
        for (what, action) in [
            ("leverage", "Check your leverage before trying again."),
            (
                "position mode",
                "Check your position mode before trying again.",
            ),
        ] {
            let text = format!("We couldn’t confirm this {what} change. {action}");
            assert_eq!(
                join_note(&text, &format!("{text}; 2 orders were placed")),
                format!("We couldn’t confirm this {what} change; 2 orders were placed. {action}")
            );
        }
    }

    #[test]
    fn reduce_only_refused_is_a_definitive_rejection_keeping_the_venue_words() {
        let error = VenueError::reduce_only_refused("ReduceOnly Order is rejected.");
        assert_eq!(error.message, REDUCE_ONLY_REFUSED);
        assert_eq!(error.kind, Some(ErrorKind::Rejected));
        assert_eq!(error.outcome, Some(Outcome::Rejected));
        assert_eq!(
            error.venue_message.as_deref(),
            Some("ReduceOnly Order is rejected.")
        );
    }

    #[test]
    fn a_reduce_only_cancel_reads_as_the_same_refusal_naming_the_order() {
        let error = VenueError::reduce_only_cancelled(
            "Lighter",
            crate::model::OrderSide::Sell,
            "BTCUSDT",
            "canceled-reduce-only",
        );
        assert_eq!(
            error.message,
            format!("Lighter cancelled the sell BTCUSDT order: {REDUCE_ONLY_REFUSED}")
        );
        assert_eq!(
            (error.kind, error.outcome),
            (Some(ErrorKind::Rejected), Some(Outcome::Rejected))
        );
    }

    #[test]
    fn a_post_only_refusal_keeps_its_old_text_and_ends_with_the_reason() {
        let error = VenueError::post_only_refused(
            "Paradex order rejected: POST_ONLY_WOULD_CROSS",
            "POST_ONLY_WOULD_CROSS",
        );
        assert_eq!(
            error.message,
            format!("Paradex order rejected: POST_ONLY_WOULD_CROSS: {POST_ONLY_REFUSED}")
        );
        assert!(error.message.ends_with(POST_ONLY_REFUSED));
        assert_eq!(
            (error.kind, error.outcome),
            (Some(ErrorKind::Rejected), Some(Outcome::Rejected))
        );
        assert_eq!(
            error.venue_message.as_deref(),
            Some("POST_ONLY_WOULD_CROSS")
        );
        let sentence = VenueError::post_only_refused("Not placed.", "canceled-post-only");
        assert_eq!(sentence.message, format!("Not placed: {POST_ONLY_REFUSED}"));
    }

    /// Venue refusals naming the key's IP whitelist, as the venues word them.
    const NAMED: [&str; 9] = [
        "Unmatched IP, please check your API key's bound IP addresses.",
        "Your IP is not included in your API key's IP whitelist",
        "Current IP does not match the bound IP",
        "Invalid IP",
        "Ip not in whitelist",
        "Request IP is not whitelisted",
        "The IP address is not in the API whitelist",
        "IP_ILLEGAL: IP address not whitelisted",
        "403 IP is not whitelisted",
    ];

    #[test]
    fn a_refusal_naming_the_ip_whitelist_says_to_add_the_new_ips() {
        for text in NAMED {
            let error = VenueError::new(format!("Venue rejected the order: {text}"))
                .kind(ErrorKind::Rejected)
                .with_ip_whitelist_hint();
            assert!(
                error.message.ends_with(IP_WHITELIST_HINT),
                "{}",
                error.message
            );
            assert!(
                error.message.contains(text.trim_end_matches('.')),
                "{}",
                error.message
            );
            assert_eq!(error.kind, Some(ErrorKind::AuthPermission), "{text}");
        }
    }

    #[test]
    fn a_key_refusal_that_leaves_the_cause_open_only_suggests_the_whitelist() {
        for text in [
            "Invalid API-key, IP, or permissions for action.",
            "Bad API key, API secret or incorrect IP whitelist.",
        ] {
            let error = VenueError::new(text)
                .kind(ErrorKind::AuthInvalid)
                .with_ip_whitelist_hint();
            assert!(
                error.message.ends_with(IP_WHITELIST_MAYBE_HINT),
                "{}",
                error.message
            );
            assert_eq!(error.kind, Some(ErrorKind::AuthInvalid), "{text}");
        }
    }

    #[test]
    fn other_failures_and_a_site_that_already_says_it_are_left_alone() {
        for (text, kind) in [
            (
                "Way too much request weight used; IP banned until 1700000000000",
                ErrorKind::RateLimited,
            ),
            ("Too many requests from this IP", ErrorKind::RateLimited),
            ("Order price 10010.5 out of range", ErrorKind::Rejected),
            ("API key is invalid.", ErrorKind::AuthInvalid),
            (
                "Bybit refused this API key from this IP address: the key is restricted to other IPs. Add the current Tealstreet IPs to the key's IP allowlist on Bybit, or create a new key",
                ErrorKind::AuthPermission,
            ),
        ] {
            let error = VenueError::new(text).kind(kind).with_ip_whitelist_hint();
            assert_eq!(error.message, text);
            assert_eq!(error.kind, Some(kind));
        }
    }

    #[test]
    fn the_venue_message_counts_and_the_hint_is_added_once() {
        let error = VenueError::new("Bitunix account read failed: code 10004")
            .venue_message("The current ip is not in the apikey ip whitelist")
            .with_ip_whitelist_hint();
        assert!(
            error.message.ends_with(IP_WHITELIST_HINT),
            "{}",
            error.message
        );
        assert_eq!(error.clone().with_ip_whitelist_hint(), error);
        let coded = VenueError::new("KuCoin rejected the order (400006)").ip_whitelist_refused();
        assert_eq!(coded.kind, Some(ErrorKind::AuthPermission));
        assert_eq!(coded.clone().ip_whitelist_refused(), coded);
        assert_eq!(coded.clone().with_ip_whitelist_hint(), coded);
    }

    #[test]
    fn builder_approval_details_are_optional_and_keep_the_legacy_text() {
        let error = VenueError::new("Builder cap too low")
            .builder_authorization(BuilderAuthorization {
                code: "GRVT_BUILDER_UNAUTHORIZED",
                reason: BuilderAuthorizationReason::CapTooLow,
                required_raw: 300,
                authorized_raw: Some(100),
            })
            .kind(ErrorKind::InvalidInput)
            .outcome(Outcome::NotSent);
        assert_eq!(error.legacy_text(), "Builder cap too low");
        assert_eq!(
            serde_json::to_string(&error).unwrap(),
            r#"{"message":"Builder cap too low","kind":"invalidInput","outcome":"notSent","builderAuthorization":{"code":"GRVT_BUILDER_UNAUTHORIZED","reason":"cap-too-low","requiredRaw":300,"authorizedRaw":100}}"#
        );
    }

    #[test]
    fn plain_errors_keep_their_text_and_serialize_only_the_message() {
        let error = VenueError::from("Order would trigger immediately");
        assert_eq!(error.legacy_text(), "Order would trigger immediately");
        assert_eq!(
            serde_json::to_string(&error).unwrap(),
            r#"{"message":"Order would trigger immediately"}"#
        );
    }

    #[test]
    fn partial_batches_keep_the_legacy_json_text_byte_for_byte() {
        let ids = ["a".to_owned(), "b".to_owned()];
        let error = VenueError::new("leg 3 rejected").partial(&ids, 4, 2);
        assert_eq!(
            error.legacy_text(),
            r#"{"message":"leg 3 rejected","partialOrderIds":["a","b"],"partialOrderCount":2,"totalOrderCount":4,"failedOrderIndex":2}"#
        );
        assert_eq!(
            serde_json::to_string(&error).unwrap(),
            r#"{"message":"leg 3 rejected","partial":{"orderIds":["a","b"],"total":4,"failedIndex":2}}"#
        );
    }

    #[test]
    fn unmapped_partials_omit_the_counts_they_cannot_know() {
        let ids = ["a".to_owned()];
        let error = VenueError::new("leg rejected").partial_ids(&ids);
        assert_eq!(
            error.legacy_text(),
            r#"{"message":"leg rejected","partialOrderIds":["a"],"partialOrderCount":1}"#
        );
        assert_eq!(
            serde_json::to_string(&error).unwrap(),
            r#"{"message":"leg rejected","partial":{"orderIds":["a"]}}"#
        );
    }

    #[test]
    fn an_empty_partial_is_a_whole_failure() {
        let error = VenueError::new("rejected").partial(&[], 3, 0);
        assert_eq!(error.partial, None);
        assert_eq!(error.legacy_text(), "rejected");
    }

    #[test]
    fn a_non_finite_retry_delay_is_left_out() {
        let error = VenueError::new("busy").retry_after_ms(f64::NAN);
        assert_eq!(
            serde_json::to_string(&error).unwrap(),
            r#"{"message":"busy"}"#
        );
    }

    #[test]
    fn request_context_refusals_are_typed_not_sent_failures() {
        use crate::request_context::Error;
        let error = Error::TimedOut.venue_error();
        assert_eq!(error.message, "This request timed out");
        assert_eq!(error.kind, Some(ErrorKind::Timeout));
        assert_eq!(error.outcome, Some(Outcome::NotSent));
        for (reason, kind) in [
            (Error::Invalid, ErrorKind::InvalidInput),
            (Error::Revoked, ErrorKind::InvalidInput),
            (Error::Duplicate, ErrorKind::InvalidInput),
            (Error::RetryForbidden, ErrorKind::InvalidInput),
            (Error::Capacity, ErrorKind::Internal),
            (Error::State, ErrorKind::Internal),
            (Error::Stale, ErrorKind::Internal),
        ] {
            let error = reason.venue_error();
            assert_eq!(error.kind, Some(kind), "{reason:?}");
            assert_eq!(error.outcome, Some(Outcome::NotSent), "{reason:?}");
            assert!(!error.message.is_empty());
        }
    }

    #[test]
    fn read_admission_refusals_keep_kind_and_text_without_financial_outcome() {
        use crate::request_context::Error;
        for reason in [
            Error::TimedOut,
            Error::Invalid,
            Error::Revoked,
            Error::Duplicate,
            Error::RetryForbidden,
            Error::Capacity,
            Error::State,
            Error::Stale,
        ] {
            let read = reason.read_venue_error();
            let generic = reason.venue_error();
            assert_eq!(read.message, generic.message);
            assert_eq!(read.kind, generic.kind);
            assert_eq!(read.outcome, None);
            assert_eq!(generic.outcome, Some(Outcome::NotSent));
        }
    }

    #[test]
    fn classified_fields_serialize_in_camel_case() {
        let error = VenueError::new("Too many requests")
            .kind(ErrorKind::RateLimited)
            .outcome(Outcome::NotSent)
            .venue_code("10006")
            .venue_message("Too many visits")
            .retry_after_ms(1000.0);
        assert_eq!(
            serde_json::to_string(&error).unwrap(),
            r#"{"message":"Too many requests","kind":"rateLimited","outcome":"notSent","venueCode":"10006","venueMessage":"Too many visits","retryAfterMs":1000.0}"#
        );
    }

    #[test]
    fn a_closed_cause_serializes_separately_from_the_venue_code() {
        let error = VenueError::new("read refused")
            .kind(ErrorKind::RateLimited)
            .cause_code(ErrorCause::HistoryRateLimited)
            .venue_code("100410");
        let json = serde_json::to_value(error).unwrap();
        assert_eq!(json["causeCode"], "HISTORY_RATE_LIMITED");
        assert_eq!(json["venueCode"], "100410");
        assert!(std::mem::size_of::<VenueError>() < 128);
    }

    #[test]
    fn a_vanished_order_names_its_symbol() {
        assert_eq!(
            super::order_gone_text("BTCUSDT", false),
            "Your BTCUSDT order was cancelled and its replacement was declined"
        );
        assert!(
            super::order_gone_text("ETHUSDT", true)
                .contains("Your ETHUSDT order was cancelled, but its replacement wasn’t confirmed")
        );
    }

    #[test]
    fn an_already_closed_order_or_stop_claims_neither_fill_nor_cancel() {
        use crate::model::{OrderSide, OrderType};
        assert_eq!(
            super::order_closed_text("BTCUSDT", false),
            "Your BTCUSDT order was already closed (filled or cancelled) and its replacement was declined"
        );
        assert_eq!(
            super::stop_closed_text("BTCUSDT", OrderSide::Sell, OrderType::StopLoss, false),
            "Your BTCUSDT long position has no stop: the previous stop was already closed (filled or cancelled) and its replacement was declined"
        );
        assert!(
            super::stop_closed_text("ETHUSDT", OrderSide::Buy, OrderType::TakeProfit, true)
                .starts_with("Your ETHUSDT short position’s take profit was already closed (filled or cancelled), but its replacement wasn’t confirmed")
        );
    }

    #[test]
    fn a_vanished_stop_names_its_symbol_and_position() {
        use crate::model::{OrderSide, OrderType};
        assert_eq!(
            super::stop_gone_text("BTCUSDT", OrderSide::Sell, OrderType::StopLoss, false),
            "Your BTCUSDT long position has no stop: the previous stop was cancelled and its replacement was declined"
        );
        assert!(
            super::stop_gone_text("ETHUSDT", OrderSide::Buy, OrderType::TakeProfit, true)
                .starts_with("Your ETHUSDT short position’s take profit was cancelled, but its replacement wasn’t confirmed")
        );
    }
}

#[cfg(all(test, feature = "bingx-write-diagnostics"))]
mod venue_message_tests {
    use super::*;
    #[test]
    fn thin_message_keeps_wire_text_and_discards_spare_capacity() {
        let mut text = String::with_capacity(65_536);
        text.push_str("fixture venue message");
        let message = VenueMessage::from(text);
        assert_eq!(message.0.text.capacity(), message.len());
        assert_eq!(message.as_ref(), "fixture venue message");
        assert_eq!(
            serde_json::to_string(&message).unwrap(),
            r#""fixture venue message""#
        );
        assert_eq!(format!("{message:?}"), "VenueMessage { .. }");
        assert_eq!(message.clone().into_string(), "fixture venue message");
        assert_eq!(
            std::mem::size_of::<Option<VenueMessage>>(),
            std::mem::size_of::<usize>()
        );
        #[cfg(target_pointer_width = "64")]
        assert!(std::mem::size_of::<(Box<()>, VenueError)>() < 128);
    }
}

#[cfg(test)]
mod gone_detail_tests {
    use super::*;

    #[test]
    fn setting_guidance_requires_exactly_one_action() {
        let setting = "We couldn’t confirm this change. Check the setting before trying again.";
        assert!(carries_guidance(setting, setting));
        assert!(carries_guidance(&with_detail(setting, "HTTP 502"), setting));
        for action in [
            "Check the setting before trying again.",
            "Check your open orders before trying again.",
            "Check Open Orders before retrying.",
        ] {
            assert!(!carries_guidance(&format!("{setting} {action}"), setting));
        }
        let order = "We couldn’t confirm this change. Check your open orders before trying again.";
        assert!(carries_guidance(order, order));
        assert!(!carries_guidance(&format!("{order} {order}"), order));
    }

    fn actions(text: &str) -> usize {
        let lower = text.to_lowercase();
        lower.matches("check your open orders").count() + lower.matches("check open orders").count()
    }

    /// Every composer, over the gone texts all venues share and the engine's own
    /// guided and unguided messages: no ".;" or ".:", and at most one action.
    #[test]
    fn composed_user_text_keeps_one_action_and_clean_joins() {
        use crate::model::{OrderSide, OrderType};
        let mut texts = vec![
            String::new(),
            "No reply arrived".into(),
            "lost write response.".into(),
            "We couldn’t confirm this change. Check your open orders before trying again.".into(),
            "The exchange reply didn’t confirm this change. Check your open orders before trying again.".into(),
            "Too many new orders. check Open Orders before retrying".into(),
        ];
        for unknown in [true, false] {
            texts.push(order_gone_text("BTCUSDT", unknown));
            texts.push(order_closed_text("BTCUSDT", unknown));
            for kind in [OrderType::StopLoss, OrderType::TakeProfit] {
                texts.push(stop_gone_text("BTCUSDT", OrderSide::Sell, kind, unknown));
                texts.push(stop_closed_text("BTCUSDT", OrderSide::Sell, kind, unknown));
            }
        }
        for a in &texts {
            for b in &texts {
                let composed = [
                    with_detail(a, b),
                    join_note(a, b),
                    restore_unconfirmed_text(&order_gone_text("BTCUSDT", false), a, b),
                ];
                for text in composed {
                    assert!(
                        !text.contains(".;") && !text.contains(".:"),
                        "{a:?} + {b:?}: {text}"
                    );
                    assert!(actions(&text) <= 1, "{a:?} + {b:?}: {text}");
                    if actions(a) + actions(b) > 0 && !text.contains("restoring") {
                        assert_eq!(actions(&text), 1, "{a:?} + {b:?}: {text}");
                    }
                }
            }
        }
        // Venue text that merely starts with "Check" is detail, never dropped.
        for detail in [
            "check sum mismatch",
            "Check failed: insufficient margin",
            "Leverage too high. Check your leverage settings",
        ] {
            for text in [
                with_detail(&order_gone_text("BTCUSDT", true), detail),
                join_note(&order_gone_text("BTCUSDT", true), detail),
                join_note(detail, &order_gone_text("BTCUSDT", true)),
                restore_unconfirmed_text(
                    &order_gone_text("BTCUSDT", false),
                    &order_gone_text("BTCUSDT", true),
                    detail,
                ),
            ] {
                assert!(
                    text.contains(detail.trim_end_matches('.')),
                    "{detail}: {text}"
                );
                assert_eq!(actions(&text), 1, "{detail}: {text}");
            }
        }
        // Deterministic fuzz: venue-like detail built from non-guidance fragments
        // (some start with "Check") survives every composer verbatim.
        let fragments = [
            "Check failed",
            "check sum mismatch",
            "Check your leverage settings",
            "check the margin mode",
            "Margin is insufficient",
            "HTTP 502",
            "order 12",
            "Checking position",
            "check",
            "Check",
            "Leverage too high",
        ];
        let separators = [". ", ": ", "; ", " ", ", "];
        let mut seed: u64 = 0x5eed;
        let mut next = |n: usize| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as usize % n
        };
        for _ in 0..20_000 {
            let mut detail = fragments[next(fragments.len())].to_owned();
            for _ in 0..next(3) {
                detail.push_str(separators[next(separators.len())]);
                detail.push_str(fragments[next(fragments.len())]);
            }
            if next(2) == 0 {
                detail.push('.');
            }
            let kept = detail.trim_end_matches('.');
            let base = [
                order_gone_text("BTCUSDT", true),
                stop_gone_text("BTCUSDT", OrderSide::Buy, OrderType::TakeProfit, true),
            ][next(2)]
            .clone();
            let composed = [
                (with_detail(&base, &detail), false),
                (join_note(&base, &detail), true),
                (
                    restore_unconfirmed_text(&order_gone_text("BTCUSDT", false), &base, &detail),
                    false,
                ),
            ];
            for (text, parts) in composed {
                // The note join folds a repeated identical part; every distinct part stays.
                if parts {
                    for part in kept.split("; ") {
                        assert!(
                            text.contains(part.trim_end_matches('.')),
                            "{detail:?}: {text}"
                        );
                    }
                } else {
                    assert!(text.contains(kept), "{detail:?}: {text}");
                }
                assert_eq!(actions(&text), 1, "{detail:?}: {text}");
                assert!(
                    !text.contains(".;") && !text.contains(".:"),
                    "{detail:?}: {text}"
                );
            }
        }
        let stop = stop_gone_text("BTCUSDT", OrderSide::Sell, OrderType::StopLoss, true);
        let guided = "We couldn’t confirm this change. Check your open orders before trying again.";
        assert!(with_detail(&stop, guided).ends_with("before adding protection."));
        assert!(join_note(guided, &stop).ends_with("before adding protection."));
    }

    #[test]
    fn detail_sits_before_the_action_and_never_after_its_full_stop() {
        let unknown = order_gone_text("BTCUSDT", true);
        assert_eq!(
            with_detail(&unknown, "HTTP 502."),
            "Your BTCUSDT order was cancelled, but its replacement wasn’t confirmed: HTTP 502. Check your open orders before trying again."
        );
        let declined = order_gone_text("BTCUSDT", false);
        assert_eq!(
            with_detail(&declined, "insufficient margin"),
            "Your BTCUSDT order was cancelled and its replacement was declined: insufficient margin"
        );
        assert_eq!(
            restore_unconfirmed_text(
                &with_detail(&declined, "insufficient margin"),
                &unknown,
                "timeout"
            ),
            "Your BTCUSDT order was cancelled and its replacement was declined: insufficient margin; restoring the original wasn’t confirmed: timeout. Check your open orders before trying again."
        );
        for text in [&unknown, &declined] {
            assert!(!with_detail(text, "x").contains(".:"));
        }
        let guided = "We couldn’t confirm this change. Check your open orders before trying again.";
        assert_eq!(
            with_detail(&unknown, guided)
                .matches("Check your open orders")
                .count(),
            1
        );
        let restored = restore_unconfirmed_text(&declined, &unknown, guided);
        assert_eq!(restored.matches("Check your open orders").count(), 1);
        assert!(restored.ends_with(guided), "{restored}");
    }
}
