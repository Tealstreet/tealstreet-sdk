//! Cursor-owned history reads. Every streamed page remains private until its
//! envelope succeeds, and an unwalkable boundary is an explicit incomplete read.
use crate::sign::form;
use crate::wire::{number, optional_number};
use crate::{Kraken, Pending};
use safe_cex_engine::history::{Completion, CursorHistory, ReadCompletion, ReadCursorHistory};
use safe_cex_engine::json::ArrayAt;
use safe_cex_engine::model::{OrderSide, OrderStatus, OrderType};
use safe_cex_engine::paging::{CursorPage, CursorStep, CursorWalk, Stall};
use safe_cex_engine::request_context::Context;
use safe_cex_engine::time;
use safe_cex_engine::{
    Command, Cx, ErrorCause, ErrorKind, HistoryDecodeReason, HistorySchema, Method, Query,
    Response, VenueError,
};
use serde::{Deserialize, Serialize};
use std::{borrow::Cow, collections::HashMap};

// Futures error vocabulary: docs.kraken.com/api/docs/futures-api/trading/get-history.
fn response_failure(status: u16, code: &str, message: String) -> VenueError {
    let code = code.split(':').next().unwrap_or(code).trim();
    let (kind, cause) = match (status, code) {
        (500..=599, _) => (ErrorKind::VenueUnavailable, ErrorCause::HistoryVenueError),
        (429, _) => (ErrorKind::RateLimited, ErrorCause::HistoryRateLimited),
        (401, _) => (ErrorKind::AuthInvalid, ErrorCause::HistoryAuthInvalid),
        (403, _) => (ErrorKind::AuthPermission, ErrorCause::HistoryAuthPermission),
        (_, "apiLimitExceeded") => (ErrorKind::RateLimited, ErrorCause::HistoryRateLimited),
        (_, "authenticationError" | "unauthorized" | "nonceBelowThreshold" | "nonceDuplicate") => {
            (ErrorKind::AuthInvalid, ErrorCause::HistoryAuthInvalid)
        }
        (_, "Server Error" | "Unavailable" | "marketUnavailable") => {
            (ErrorKind::VenueUnavailable, ErrorCause::HistoryVenueError)
        }
        (400, _)
        | (_, "invalidArgument" | "requiredArgumentMissing" | "invalidAmount" | "invalidUnit") => {
            (ErrorKind::InvalidInput, ErrorCause::HistoryInvalidParams)
        }
        _ => (ErrorKind::Rejected, ErrorCause::HistoryVenueError),
    };
    let error = VenueError::new(message).kind(kind).cause_code(cause);
    if !code.is_empty() && code.len() <= 64 {
        error.venue_code(code)
    } else {
        error
    }
}

/// A non-2xx answer whose body is no JSON envelope (a maintenance HTML 503, an
/// empty 504) is classified by status like a JSON refusal; only a 2xx body that
/// fails to parse is a decode failure. The message never quotes the body.
pub(crate) fn non_json_refusal(response: &Response<'_>) -> Option<VenueError> {
    if (200..300).contains(&response.status) {
        return None;
    }
    let body = if response.body.trim().is_empty() {
        "empty body".to_owned()
    } else {
        match response
            .header("content-type")
            .and_then(|value| value.split(';').next())
            .map(str::trim)
            .filter(|value| {
                !value.is_empty()
                    && value.len() <= 64
                    && value.bytes().all(|b| b.is_ascii_graphic())
            }) {
            Some(content_type) => format!("non-JSON body, {content_type}"),
            None => "non-JSON body".to_owned(),
        }
    };
    let message = format!("Kraken history failed: HTTP {} ({body})", response.status);
    Some(response_failure(response.status, "", message))
}

const FILLS_PAGE: usize = 100;
const LEDGER_PAGE: usize = 500;
const ORDERS_PAGE: usize = 1000;
const MAX_PAGES: u32 = 50;
const WEEK: f64 = 7.0 * 86_400_000.0;

#[derive(Clone, Copy, PartialEq)]
enum Read {
    Fills,
    Income,
    Orders,
}
pub struct Request {
    history: Box<HistoryOwner>,
    read: Read,
    symbol: Option<String>,
    order: Option<String>,
    kind: Option<String>,
    from: f64,
    to: f64,
    limit: usize,
    count: usize,
    fresh: usize,
    oldest: f64,
    newest: f64,
    previous_time: Option<f64>,
    ascending: bool,
    descending: bool,
    failed: Option<String>,
    decode_reason: Option<HistoryDecodeReason>,
}
enum HistoryOwner {
    Local(CursorHistory<Row>),
    Provider {
        history: Box<ReadCursorHistory<Row>>,
        leg: Option<Context>,
    },
}
fn cursor_history<A: safe_cex_engine::history::HistoryAuthority>(
    completion: Completion<A>,
) -> CursorHistory<Row, A> {
    CursorHistory::new(
        completion,
        CursorWalk::new(MAX_PAGES)
            .stall_on_empty_page()
            .stall_on_no_new_rows(),
        stall_message,
        |rows| {
            serde_json::to_string(&rows.iter().map(|row| &row.data).collect::<Vec<_>>())
                .map_err(|error| VenueError::new(error.to_string()))
        },
    )
}
impl HistoryOwner {
    fn validate_delivery(&self, cx: &Cx<'_, Pending>) -> Result<(), String> {
        match self {
            Self::Local(_) => Ok(()),
            Self::Provider {
                history,
                leg: Some(leg),
            } => history
                .validate_delivery(cx, leg)
                .map_err(|reason| reason.to_string()),
            Self::Provider { .. } => Err("Kraken history response has no issued page".into()),
        }
    }
    fn command(&self) -> safe_cex_engine::CommandId {
        match self {
            Self::Local(h) => h.command(),
            Self::Provider { history, .. } => history.command(),
        }
    }
    fn accepted_len(&self) -> usize {
        match self {
            Self::Local(h) => h.accepted_len(),
            Self::Provider { history, .. } => history.accepted_len(),
        }
    }
    fn staged_len(&self) -> usize {
        match self {
            Self::Local(h) => h.staged_len(),
            Self::Provider { history, .. } => history.staged_len(),
        }
    }
    fn cursor(&self) -> Option<&str> {
        match self {
            Self::Local(h) => h.cursor(),
            Self::Provider { history, .. } => history.cursor(),
        }
    }
    fn root(&self) -> Option<&Context> {
        match self {
            Self::Local(_) => None,
            Self::Provider { history, .. } => Some(history.root()),
        }
    }
    fn fresh(&mut self, cx: &Cx<'_, Pending>, id: String) -> bool {
        match self {
            Self::Local(h) => h.fresh(id),
            Self::Provider {
                history,
                leg: Some(leg),
            } => history.admit(cx, leg).is_ok_and(|mut page| page.fresh(id)),
            Self::Provider { .. } => false,
        }
    }
    fn stage(&mut self, cx: &Cx<'_, Pending>, row: Row) {
        match self {
            Self::Local(h) => h.stage(row),
            Self::Provider {
                history,
                leg: Some(leg),
            } => {
                if let Ok(mut page) = history.admit(cx, leg) {
                    page.stage(row);
                }
            }
            Self::Provider { .. } => {}
        }
    }
    fn advance_with_coverage(
        &mut self,
        cx: &Cx<'_, Pending>,
        page: CursorPage,
        gap: Option<String>,
    ) -> CursorStep {
        match self {
            Self::Local(h) => h.advance_with_coverage(page, gap),
            Self::Provider {
                history,
                leg: Some(leg),
            } => history
                .admit(cx, leg)
                .map(|mut admission| admission.advance_with_coverage(page, gap))
                .unwrap_or(CursorStep::Done),
            Self::Provider { .. } => CursorStep::Done,
        }
    }
    fn reject(self, cx: &mut Cx<'_, Pending>, error: VenueError) {
        match self {
            Self::Local(h) => h.reject(cx, error),
            Self::Provider { history, .. } => {
                let _ = history.reject(cx, error);
            }
        }
    }
    fn finish_with(
        self,
        cx: &mut Cx<'_, Pending>,
        result: Result<(), VenueError>,
        encode: impl FnOnce(Vec<Row>) -> Result<String, VenueError>,
    ) {
        match self {
            Self::Local(h) => h.finish_with(cx, result, encode),
            Self::Provider { history, .. } => {
                let _ = history.finish_with(cx, result, encode);
            }
        }
    }
}
impl Request {
    pub(super) fn command(&self) -> safe_cex_engine::CommandId {
        self.history.command()
    }
    pub(super) fn root(&self) -> Option<&Context> {
        self.history.root()
    }
    pub(super) fn set_leg(&mut self, context: Context) {
        if let HistoryOwner::Provider { leg, .. } = self.history.as_mut() {
            *leg = Some(context);
        }
    }
    fn output_len(&self) -> usize {
        self.history.accepted_len() + self.history.staged_len()
    }
    fn reset_page(&mut self) {
        self.count = 0;
        self.fresh = 0;
        self.oldest = f64::INFINITY;
        self.newest = f64::NEG_INFINITY;
        self.previous_time = None;
        self.ascending = true;
        self.descending = true;
        self.failed = None;
        self.decode_reason = None;
    }
    fn order_refusal(&mut self, reason: HistoryDecodeReason, predicate: &'static str) -> String {
        self.decode_reason = Some(reason);
        format!("Kraken order history rejected: {predicate}")
    }
    fn observe(&mut self, cx: &Cx<'_, Pending>, time: f64, id: &str) -> Result<bool, String> {
        if !time.is_finite() || time < 0.0 || id.is_empty() {
            return Err("Kraken history row has an invalid timestamp or identity".into());
        }
        self.count += 1;
        self.oldest = self.oldest.min(time);
        self.newest = self.newest.max(time);
        if self.previous_time.is_some_and(|previous| previous > time) {
            self.ascending = false;
        }
        if self.previous_time.is_some_and(|previous| previous < time) {
            self.descending = false;
        }
        self.previous_time = Some(time);
        let fresh = self.history.fresh(cx, id.into());
        self.fresh += usize::from(fresh);
        Ok(fresh)
    }
    fn within(&self, time: f64, symbol: &str) -> bool {
        time >= self.from
            && time <= self.to
            && self
                .symbol
                .as_ref()
                .is_none_or(|expected| expected.eq_ignore_ascii_case(symbol))
    }
}
struct Row {
    time: f64,
    data: Data,
}
#[derive(Serialize)]
#[serde(untagged)]
enum Data {
    Execution(Execution),
    Income(Income),
    Order(HistoricalOrder),
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Execution {
    id: String,
    timestamp: f64,
    symbol: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    order_id: Option<String>,
    price: f64,
    qty: f64,
    side: OrderSide,
    maker: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    realized_pnl: Option<f64>,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Income {
    symbol: String,
    income_type: String,
    income: f64,
    asset: String,
    timestamp: f64,
    tran_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    trade_id: Option<String>,
    category: &'static str,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HistoricalOrder {
    id: String,
    symbol: String,
    side: OrderSide,
    #[serde(rename = "type")]
    kind: OrderType,
    status: OrderStatus,
    price: f64,
    amount: f64,
    filled: f64,
    reduce_only: bool,
    created_time: f64,
    updated_time: f64,
}
#[derive(Default, Deserialize)]
#[serde(transparent)]
pub(crate) struct Atom<'a>(#[serde(borrow, deserialize_with = "atom")] pub(crate) Cow<'a, str>);
fn atom<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Cow<'de, str>, D::Error> {
    struct Visitor;
    impl<'de> serde::de::Visitor<'de> for Visitor {
        type Value = Cow<'de, str>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("string or exact integer")
        }
        fn visit_borrowed_str<E: serde::de::Error>(self, s: &'de str) -> Result<Self::Value, E> {
            Ok(Cow::Borrowed(s))
        }
        fn visit_str<E: serde::de::Error>(self, s: &str) -> Result<Self::Value, E> {
            Ok(Cow::Owned(s.into()))
        }
        fn visit_u64<E: serde::de::Error>(self, n: u64) -> Result<Self::Value, E> {
            Ok(Cow::Owned(n.to_string()))
        }
        fn visit_i64<E: serde::de::Error>(self, n: i64) -> Result<Self::Value, E> {
            Ok(Cow::Owned(n.to_string()))
        }
    }
    d.deserialize_any(Visitor)
}
#[derive(Deserialize)]
struct FillWire<'a> {
    #[serde(borrow)]
    fill_id: Atom<'a>,
    #[serde(borrow)]
    symbol: Cow<'a, str>,
    #[serde(borrow)]
    side: Cow<'a, str>,
    #[serde(default, borrow)]
    order_id: Option<Atom<'a>>,
    #[serde(deserialize_with = "number")]
    size: f64,
    #[serde(deserialize_with = "number")]
    price: f64,
    #[serde(borrow, rename = "fillTime")]
    fill_time: Cow<'a, str>,
    #[serde(default, borrow, rename = "fillType")]
    fill_type: Cow<'a, str>,
    #[serde(default, deserialize_with = "optional_number")]
    realized_pnl: Option<f64>,
}
#[derive(Deserialize)]
struct LedgerWire<'a> {
    #[serde(borrow)]
    date: Cow<'a, str>,
    #[serde(default, borrow)]
    booking_uid: Atom<'a>,
    #[serde(default, borrow)]
    id: Atom<'a>,
    #[serde(default, borrow)]
    contract: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    info: Cow<'a, str>,
    #[serde(borrow)]
    asset: Cow<'a, str>,
    #[serde(default, borrow)]
    execution: Option<Atom<'a>>,
    #[serde(default, deserialize_with = "optional_number")]
    realized_pnl: Option<f64>,
    #[serde(default, deserialize_with = "optional_number")]
    realized_funding: Option<f64>,
    #[serde(default, deserialize_with = "optional_number")]
    fee: Option<f64>,
    #[serde(default, deserialize_with = "optional_number")]
    liquidation_fee: Option<f64>,
    #[serde(default, deserialize_with = "optional_number")]
    old_balance: Option<f64>,
    #[serde(default, deserialize_with = "optional_number")]
    new_balance: Option<f64>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OrderWire<'a> {
    #[serde(borrow)]
    uid: Cow<'a, str>,
    #[serde(borrow)]
    tradeable: Cow<'a, str>,
    #[serde(borrow)]
    direction: Cow<'a, str>,
    #[serde(deserialize_with = "number")]
    quantity: f64,
    #[serde(deserialize_with = "number")]
    filled: f64,
    #[serde(deserialize_with = "number")]
    timestamp: f64,
    #[serde(deserialize_with = "number")]
    limit_price: f64,
    #[serde(borrow)]
    order_type: Cow<'a, str>,
    reduce_only: bool,
    #[serde(deserialize_with = "number")]
    last_update_timestamp: f64,
}
#[derive(Deserialize)]
struct OrderEventWire<'a> {
    #[serde(borrow)]
    uid: Cow<'a, str>,
    #[serde(deserialize_with = "number")]
    timestamp: f64,
    #[serde(borrow)]
    event: OrderEvent<'a>,
}
#[derive(Deserialize)]
enum OrderEvent<'a> {
    #[serde(rename = "OrderPlaced")]
    Placed {
        #[serde(borrow)]
        order: OrderWire<'a>,
    },
    #[serde(rename = "OrderUpdated")]
    Updated {
        #[serde(borrow, rename = "newOrder")]
        new_order: OrderWire<'a>,
    },
    #[serde(rename = "OrderRejected")]
    Rejected {
        #[serde(borrow)]
        order: OrderWire<'a>,
    },
    #[serde(rename = "OrderCancelled")]
    Cancelled {
        #[serde(borrow)]
        order: OrderWire<'a>,
    },
    #[serde(rename = "OrderEditRejected")]
    EditRejected {
        #[serde(borrow, rename = "oldOrder")]
        _old_order: OrderWire<'a>,
    },
    #[serde(rename = "OrderNotFound")]
    NotFound(serde::de::IgnoredAny),
}

#[derive(Clone, Copy, Default)]
struct OrderDiagnosticField<'a>(Option<&'a serde_json::value::RawValue>);
impl<'de: 'a, 'a> Deserialize<'de> for OrderDiagnosticField<'a> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        <&serde_json::value::RawValue>::deserialize(d).map(|raw| Self(Some(raw)))
    }
}
impl OrderDiagnosticField<'_> {
    fn invalid_number(self) -> bool {
        self.0.is_none_or(|raw| {
            serde_json::from_str::<safe_cex_engine::de::Number>(raw.get()).is_err()
        })
    }
    fn identity_predicate(
        self,
        reason: HistoryDecodeReason,
        missing: &'static str,
        not_string: &'static str,
    ) -> Option<(HistoryDecodeReason, &'static str)> {
        match self.0 {
            None => Some((reason, missing)),
            // RawValue already validated the token; only JSON strings begin with a quote.
            Some(raw) if !raw.get().trim_start().starts_with('"') => Some((reason, not_string)),
            _ => None,
        }
    }
}
#[derive(Deserialize)]
struct OrderEventDiagnostic<'a> {
    #[serde(default, borrow)]
    uid: OrderDiagnosticField<'a>,
    #[serde(default, borrow)]
    timestamp: OrderDiagnosticField<'a>,
    #[serde(borrow)]
    event: OrderDiagnosticBody<'a>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OrderDiagnostic<'a> {
    #[serde(default, borrow)]
    uid: OrderDiagnosticField<'a>,
    #[serde(default, borrow)]
    tradeable: OrderDiagnosticField<'a>,
    #[serde(default, borrow)]
    quantity: OrderDiagnosticField<'a>,
    #[serde(default, borrow)]
    filled: OrderDiagnosticField<'a>,
    #[serde(default, borrow)]
    timestamp: OrderDiagnosticField<'a>,
    #[serde(default, borrow)]
    limit_price: OrderDiagnosticField<'a>,
    #[serde(default, borrow)]
    last_update_timestamp: OrderDiagnosticField<'a>,
}
#[derive(Deserialize)]
enum OrderDiagnosticBody<'a> {
    #[serde(
        rename = "OrderPlaced",
        alias = "OrderRejected",
        alias = "OrderCancelled"
    )]
    Order {
        #[serde(borrow)]
        order: OrderDiagnostic<'a>,
    },
    #[serde(rename = "OrderUpdated")]
    Updated {
        #[serde(borrow, rename = "newOrder")]
        order: OrderDiagnostic<'a>,
    },
    #[serde(rename = "OrderEditRejected")]
    EditRejected {
        #[serde(borrow, rename = "oldOrder")]
        order: OrderDiagnostic<'a>,
    },
    #[serde(rename = "OrderNotFound")]
    NotFound(serde::de::IgnoredAny),
}

// Probe borrowed, typed fields only after the strict decoder rejects the row.
// Closed labels replace serde errors without building a JSON tree or forwarding values.
fn order_decode_predicate(text: &str) -> (HistoryDecodeReason, &'static str) {
    let shape = (HistoryDecodeReason::RowShape, "rowShape");
    let Ok(row) = serde_json::from_str::<OrderEventDiagnostic<'_>>(text) else {
        return shape;
    };
    if let Some(predicate) = row.uid.identity_predicate(
        HistoryDecodeReason::Identity,
        "identity.eventUid.missing",
        "identity.eventUid.notString",
    ) {
        return predicate;
    }
    if row.timestamp.invalid_number() {
        return (
            HistoryDecodeReason::TimestampDecimal,
            "time.eventTimestamp.decimalParse",
        );
    }
    let order = match row.event {
        OrderDiagnosticBody::Order { order }
        | OrderDiagnosticBody::Updated { order }
        | OrderDiagnosticBody::EditRejected { order } => order,
        OrderDiagnosticBody::NotFound(_) => return shape,
    };
    for (field, reason, missing, not_string) in [
        (
            order.uid,
            HistoryDecodeReason::Identity,
            "identity.uid.missing",
            "identity.uid.notString",
        ),
        (
            order.tradeable,
            HistoryDecodeReason::Symbol,
            "identity.symbol.missing",
            "identity.symbol.notString",
        ),
    ] {
        if let Some(predicate) = field.identity_predicate(reason, missing, not_string) {
            return predicate;
        }
    }
    for (field, reason, predicate) in [
        (
            order.quantity,
            HistoryDecodeReason::QuantityDecimal,
            "economics.quantity.decimalParse",
        ),
        (
            order.filled,
            HistoryDecodeReason::FilledQuantityDecimal,
            "economics.filled.decimalParse",
        ),
        (
            order.timestamp,
            HistoryDecodeReason::TimestampDecimal,
            "time.timestamp.decimalParse",
        ),
        (
            order.limit_price,
            HistoryDecodeReason::LimitPriceDecimal,
            "economics.limitPrice.decimalParse",
        ),
        (
            order.last_update_timestamp,
            HistoryDecodeReason::LastUpdateTimestampDecimal,
            "time.lastUpdateTimestamp.decimalParse",
        ),
    ] {
        if field.invalid_number() {
            return (reason, predicate);
        }
    }
    shape
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Envelope<'a> {
    #[serde(default, borrow)]
    result: Cow<'a, str>,
    #[serde(default, borrow)]
    error: Cow<'a, str>,
    #[serde(default, borrow)]
    status: Cow<'a, str>,
    #[serde(default, borrow)]
    reason: Cow<'a, str>,
    #[serde(default)]
    fills: Option<serde::de::IgnoredAny>,
    #[serde(default)]
    logs: Option<serde::de::IgnoredAny>,
    #[serde(default)]
    elements: Option<serde::de::IgnoredAny>,
    #[serde(default)]
    len: Option<usize>,
    #[serde(default, borrow)]
    continuation_token: Option<Cow<'a, str>>,
}
pub(crate) fn side(value: &str) -> Result<OrderSide, String> {
    match value.to_ascii_lowercase().as_str() {
        "buy" => Ok(OrderSide::Buy),
        "sell" => Ok(OrderSide::Sell),
        _ => Err("Kraken history row has an unknown side".into()),
    }
}
fn kind(value: &str, price: f64) -> Result<OrderType, String> {
    Ok(match value.to_ascii_lowercase().as_str() {
        "limit" | "ioc" | "post" | "fillorkill" | "hedgeimmediateorcancel" => OrderType::Limit,
        // Historical orders describe an activated Stop's execution order, not
        // the trigger (which lives on a separate history endpoint).
        "stop" if price > 0.0 => OrderType::Limit,
        "stop" | "market" | "liquidation" | "assignment" | "unwind" | "block"
        | "coveredliquidation" | "hedgeassignment" | "rfq" | "partialliquidation" => {
            OrderType::Market
        }
        _ => return Err("Kraken history row has an unknown order type".into()),
    })
}
impl Kraken {
    pub(crate) fn history_command(&mut self, cx: &mut Cx<'_, Pending>, command: &Command) -> bool {
        let Command::Query { command, query } = command else {
            return false;
        };
        let (read, symbol, order, kind, from, to, limit) = match query {
            Query::OrderByClientId { .. } => {
                crate::public_context::local(
                    cx,
                    safe_cex_engine::request_context::Operation::Read,
                    Err("Kraken does not support caller client order IDs or their lookup".into()),
                );
                return true;
            }
            Query::Fills {
                symbol,
                order_id,
                from_ms,
                to_ms,
                limit,
            } => (
                Read::Fills,
                symbol.clone(),
                order_id.clone(),
                None,
                *from_ms,
                *to_ms,
                *limit,
            ),
            Query::Income {
                symbol,
                kind,
                from_ms,
                to_ms,
                limit,
            } => (
                Read::Income,
                symbol.clone(),
                None,
                kind.clone(),
                *from_ms,
                *to_ms,
                *limit,
            ),
            Query::OrderHistory {
                symbol,
                from_ms,
                to_ms,
                limit,
            } => (
                Read::Orders,
                symbol.clone(),
                None,
                None,
                *from_ms,
                *to_ms,
                *limit,
            ),
            Query::PublicTrades { .. } => return false,
        };
        let to = to.unwrap_or(cx.protocol_now());
        let from = from.unwrap_or((to - WEEK).max(0.0));
        if !from.is_finite()
            || !to.is_finite()
            || from < 0.0
            || to < from
            || to > 253_402_300_799_999.0
        {
            crate::public_context::local(
                cx,
                safe_cex_engine::request_context::Operation::Read,
                Err(
                    "Kraken history range must contain valid milliseconds in ascending order"
                        .into(),
                ),
            );
            return true;
        }
        let history = if let Some(ids) = &self.identities {
            use safe_cex_engine::credential_selection::{CredentialRole, PrimaryReason};
            let slots = crate::sign::setup::futures_slots(ids);
            let role = if read == Read::Fills {
                CredentialRole::Read { scope: None }
            } else {
                CredentialRole::PrimaryRead {
                    reason: PrimaryReason::History,
                    scope: None,
                }
            };
            let Ok((selection, identity)) = slots.select(role) else {
                cx.refuse_command(
                    safe_cex_engine::request_context::Operation::Read,
                    "Kraken history signing identity unavailable",
                );
                return true;
            };
            let mut policy =
                crate::public_context::policy(safe_cex_engine::request_context::Operation::Read);
            policy.credential = Some(selection.authority(identity));
            let Ok(root) = cx.admit_http_command(policy) else {
                return true;
            };
            let Ok(completion) = ReadCompletion::from_context(cx, *command, root) else {
                return true;
            };
            HistoryOwner::Provider {
                history: Box::new(cursor_history(completion)),
                leg: None,
            }
        } else {
            HistoryOwner::Local(cursor_history(Completion::new(*command)))
        };
        let request = Request {
            history: Box::new(history),
            read,
            symbol,
            order,
            kind,
            from,
            to,
            limit: limit.filter(|n| *n > 0).map_or(usize::MAX, |n| n as usize),
            count: 0,
            fresh: 0,
            oldest: f64::INFINITY,
            newest: f64::NEG_INFINITY,
            previous_time: None,
            ascending: true,
            descending: true,
            failed: None,
            decode_reason: None,
        };
        self.history_request(cx, request);
        true
    }
    fn history_request(&mut self, cx: &mut Cx<'_, Pending>, mut request: Request) {
        request.reset_page();
        let mut params = Vec::new();
        let (path, at) = match request.read {
            Read::Fills => {
                if let Some(cursor) = request.history.cursor() {
                    params.push(("lastFillTime", cursor.to_owned()));
                }
                ("/derivatives/api/v3/fills", ArrayAt::Field("fills"))
            }
            Read::Income => {
                params.push((
                    "since",
                    request
                        .history
                        .cursor()
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("{:.0}", request.from.floor())),
                ));
                params.push(("count", LEDGER_PAGE.to_string()));
                ("/api/history/v3/account-log", ArrayAt::Field("logs"))
            }
            Read::Orders => {
                params.extend([
                    ("since", format!("{:.0}", request.from.floor())),
                    ("before", format!("{:.0}", request.to.ceil() + 1.0)),
                    ("count", ORDERS_PAGE.to_string()),
                    ("sort", "desc".into()),
                    ("closed", "true".into()),
                    ("opened", "false".into()),
                ]);
                if let Some(symbol) = &request.symbol {
                    params.push(("tradeable", symbol.to_ascii_lowercase()));
                }
                if let Some(cursor) = request.history.cursor() {
                    params.push(("continuation_token", cursor.to_owned()));
                }
                ("/api/history/v3/orders", ArrayAt::Field("elements"))
            }
        };
        let command = request.history.command();
        let root = request.root().cloned();
        let form = form(&params);
        if let Err(error) = self.signed_streamed(
            cx,
            Method::Get,
            path,
            form,
            at,
            Pending::History(Box::new(request)),
        ) {
            if let Some(root) = root {
                let _ = cx.fail_context(&root, error);
            } else {
                cx.fail(command, error);
            }
        }
    }
    pub(crate) fn history_item(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: &mut Request,
        text: &str,
    ) {
        if request.failed.is_some() {
            return;
        }
        if let Err(error) = request.history.validate_delivery(cx) {
            request.failed = Some(error);
            return;
        }
        let result = match request.read {
            Read::Fills => self.history_fill(cx, request, text),
            Read::Income => self.history_ledger(cx, request, text),
            Read::Orders => self.history_order(cx, request, text),
        };
        if let Err(error) = result {
            request.failed = Some(error);
        }
    }
    fn history_fill(
        &self,
        cx: &Cx<'_, Pending>,
        request: &mut Request,
        text: &str,
    ) -> Result<(), String> {
        let row: FillWire<'_> = serde_json::from_str(text).map_err(|e| e.to_string())?;
        let time = timestamp(&row.fill_time).ok_or_else(|| {
            request.decode_reason = Some(HistoryDecodeReason::Timestamp);
            "Kraken execution has an invalid ISO timestamp"
        })?;
        let native_side = side(&row.side).inspect_err(|_| {
            request.decode_reason = Some(HistoryDecodeReason::Side);
        })?;
        if row.symbol.is_empty() || row.price <= 0.0 || row.size <= 0.0 {
            request.decode_reason = Some(if row.symbol.is_empty() {
                HistoryDecodeReason::Symbol
            } else if row.price <= 0.0 {
                HistoryDecodeReason::Economics
            } else {
                HistoryDecodeReason::Quantity
            });
            return Err("Kraken execution has invalid economics".into());
        }
        if row.fill_id.0.is_empty() {
            request.decode_reason = Some(HistoryDecodeReason::Identity);
        }
        if !request.observe(cx, time, &row.fill_id.0)? {
            return Ok(());
        }
        let symbol = row.symbol.to_ascii_uppercase();
        if !request.within(time, &symbol)
            || request
                .order
                .as_ref()
                .is_some_and(|id| row.order_id.as_ref().is_none_or(|wire| wire.0 != *id))
        {
            return Ok(());
        }
        request.history.stage(
            cx,
            Row {
                time,
                data: Data::Execution(Execution {
                    id: row.fill_id.0.into_owned(),
                    timestamp: (time / 1000.0).floor(),
                    symbol,
                    order_id: row
                        .order_id
                        .map(|v| v.0.into_owned())
                        .filter(|s| !s.is_empty()),
                    price: row.price,
                    qty: row.size,
                    side: native_side,
                    maker: row.fill_type.eq_ignore_ascii_case("maker"),
                    realized_pnl: row.realized_pnl,
                }),
            },
        );
        Ok(())
    }
    fn history_ledger(
        &self,
        cx: &Cx<'_, Pending>,
        request: &mut Request,
        text: &str,
    ) -> Result<(), String> {
        let row: LedgerWire<'_> = serde_json::from_str(text).map_err(|e| e.to_string())?;
        let time = timestamp(&row.date).ok_or_else(|| {
            request.decode_reason = Some(HistoryDecodeReason::Timestamp);
            "Kraken ledger has an invalid ISO timestamp"
        })?;
        let id = if row.booking_uid.0.is_empty() {
            &row.id.0
        } else {
            &row.booking_uid.0
        };
        let contract = row.contract.as_deref().unwrap_or_default();
        // Count native cash and position rows before filtering. Execution IDs
        // repeat across those legs and cannot be the paging identity.
        let identity = format!("{id}|{}|{contract}", row.asset);
        if id.is_empty() || !request.observe(cx, time, &identity)? {
            return if id.is_empty() {
                request.decode_reason = Some(HistoryDecodeReason::Identity);
                Err("Kraken ledger has no booking identity".into())
            } else {
                Ok(())
            };
        }
        if !row.asset.is_empty() && row.asset.eq_ignore_ascii_case(contract) {
            return Ok(());
        }
        let symbol = contract.to_ascii_uppercase();
        if !request.within(time, &symbol) {
            return Ok(());
        }
        let info = if row.info.is_empty() {
            "unknown"
        } else {
            &row.info
        };
        let mut values = Vec::new();
        for (value, suffix, category, kind_suffix, sign) in [
            (row.realized_pnl, "pnl", "realized_pnl", "", 1.0),
            (row.realized_funding, "funding", "funding", "_funding", 1.0),
            (row.fee, "fee", "commission", "_fee", -1.0),
            (
                row.liquidation_fee,
                "liquidation",
                "liquidation",
                "_liquidation_fee",
                -1.0,
            ),
        ] {
            if let Some(value) = value.filter(|n| *n != 0.0) {
                values.push((
                    value * sign,
                    suffix,
                    category,
                    format!("{info}{kind_suffix}"),
                ));
            }
        }
        if values.is_empty() {
            // A balance delta is evidence only when both balances were reported.
            if let (Some(old), Some(new)) = (row.old_balance, row.new_balance) {
                let delta = new - old;
                if !delta.is_finite() {
                    request.decode_reason = Some(HistoryDecodeReason::Economics);
                    return Err("Kraken ledger balance delta overflow".into());
                }
                if delta != 0.0 {
                    let lower = info.to_ascii_lowercase();
                    let category = if ["transfer", "conversion", "deposit", "withdraw"]
                        .iter()
                        .any(|s| lower.contains(s))
                    {
                        "transfer"
                    } else {
                        "other"
                    };
                    values.push((delta, category, category, info.into()));
                }
            }
        }
        for (income, suffix, category, income_type) in values {
            if request
                .kind
                .as_ref()
                .is_some_and(|expected| expected != &income_type)
            {
                continue;
            }
            request.history.stage(
                cx,
                Row {
                    time,
                    data: Data::Income(Income {
                        symbol: symbol.clone(),
                        income_type,
                        income,
                        asset: row.asset.to_ascii_uppercase(),
                        timestamp: time,
                        tran_id: format!("{id}:{suffix}"),
                        trade_id: row
                            .execution
                            .as_ref()
                            .map(|v| v.0.to_string())
                            .filter(|s| !s.is_empty()),
                        category,
                    }),
                },
            );
        }
        Ok(())
    }
    fn history_order(
        &self,
        cx: &Cx<'_, Pending>,
        request: &mut Request,
        text: &str,
    ) -> Result<(), String> {
        let event: OrderEventWire<'_> = serde_json::from_str(text).map_err(|_| {
            let (reason, predicate) = order_decode_predicate(text);
            request.order_refusal(reason, predicate)
        })?;
        if event.uid.is_empty() {
            return Err(
                request.order_refusal(HistoryDecodeReason::Identity, "identity.eventUid.empty")
            );
        } else if !event.timestamp.is_finite() || event.timestamp < 0.0 {
            return Err(request.order_refusal(
                HistoryDecodeReason::Timestamp,
                "time.eventTimestamp.negative",
            ));
        }
        if !request.observe(cx, event.timestamp, &event.uid)? {
            return Ok(());
        }
        let (order, canceled) = match event.event {
            OrderEvent::NotFound(_) => return Ok(()),
            OrderEvent::Placed { order } => (order, false),
            OrderEvent::Updated { new_order } => (new_order, false),
            OrderEvent::Rejected { order } | OrderEvent::Cancelled { order } => (order, true),
            // A refused edit cannot change an order's accepted state.
            OrderEvent::EditRejected { .. } => return Ok(()),
        };
        let symbol = order.tradeable.to_ascii_uppercase();
        let invalid = if order.uid.is_empty() {
            Some((HistoryDecodeReason::Identity, "identity.uid.empty"))
        } else if symbol.is_empty() {
            Some((HistoryDecodeReason::Symbol, "identity.symbol.empty"))
        } else if order.quantity < 0.0 {
            Some((
                HistoryDecodeReason::QuantityNegative,
                "economics.quantity.negative",
            ))
        } else if order.filled < 0.0 {
            Some((
                HistoryDecodeReason::FilledQuantityNegative,
                "economics.filled.negative",
            ))
        } else if order.quantity == 0.0 && order.filled == 0.0 && !canceled {
            Some((
                HistoryDecodeReason::QuantityZero,
                "economics.quantity.zeroForActiveOrder",
            ))
        } else if order.timestamp < 0.0 {
            Some((HistoryDecodeReason::Timestamp, "time.timestamp.negative"))
        } else if order.last_update_timestamp < order.timestamp {
            Some((
                HistoryDecodeReason::TimestampOrder,
                "time.lastUpdateTimestamp.beforeTimestamp",
            ))
        } else {
            None
        };
        if let Some((reason, predicate)) = invalid {
            return Err(request.order_refusal(reason, predicate));
        }
        if !request.within(event.timestamp, &symbol) {
            return Ok(());
        }
        // Kraken's order-event `quantity` is the UNFILLED remainder, not the size:
        // a full fill reports `quantity: "0"` beside the filled size.
        let status = if canceled {
            OrderStatus::Canceled
        } else if order.quantity == 0.0 {
            OrderStatus::Closed
        } else {
            return Ok(());
        };
        let native_side = side(&order.direction).inspect_err(|_| {
            request.decode_reason = Some(HistoryDecodeReason::Side);
        })?;
        let order_kind = kind(&order.order_type, order.limit_price).inspect_err(|_| {
            request.decode_reason = Some(HistoryDecodeReason::OrderType);
        })?;
        let mapped = HistoricalOrder {
            id: order.uid.into_owned(),
            symbol,
            side: native_side,
            kind: order_kind,
            status,
            price: order.limit_price,
            // Size = remainder + filled, summed at the inputs' decimal precision.
            amount: safe_cex_engine::num::decimal_subtract(order.quantity, -order.filled),
            filled: order.filled,
            reduce_only: order.reduce_only,
            created_time: order.timestamp,
            updated_time: event.timestamp.max(order.last_update_timestamp),
        };
        request.history.stage(
            cx,
            Row {
                time: mapped.updated_time,
                data: Data::Order(mapped),
            },
        );
        Ok(())
    }
    pub(crate) fn history_stream_error(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        response: Response<'_>,
    ) {
        let message = format!(
            "Kraken history failed: response did not contain the expected list: {}",
            response.body
        );
        let error = match serde_json::from_str::<Envelope<'_>>(response.body) {
            Ok(body)
                if !body.error.is_empty()
                    || !body.reason.is_empty()
                    || (!body.result.is_empty() && body.result != "success")
                    || (!body.status.is_empty() && body.status != "success") =>
            {
                let code = if !body.error.is_empty() {
                    &body.error
                } else if !body.reason.is_empty() {
                    &body.reason
                } else {
                    &body.status
                };
                response_failure(response.status, code, message)
            }
            _ => VenueError::new(message)
                .kind(ErrorKind::Internal)
                .cause_code(ErrorCause::HistoryDecode),
        };
        self.history_finish(cx, request, Err(error));
    }

    pub(crate) fn history_http(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        mut request: Request,
        response: Response<'_>,
    ) {
        if let Err(error) = request.history.validate_delivery(cx) {
            request.history.reject(cx, VenueError::new(error));
            return;
        }
        let envelope = match serde_json::from_str::<Envelope<'_>>(response.body) {
            Ok(envelope)
                if (200..300).contains(&response.status)
                    && envelope.error.is_empty()
                    && (envelope.result.is_empty() || envelope.result == "success")
                    && (envelope.status.is_empty() || envelope.status == "success") =>
            {
                envelope
            }
            Ok(envelope) => {
                let message = format!(
                    "Kraken history failed: HTTP {} {} {} {} {}",
                    response.status,
                    envelope.result,
                    envelope.status,
                    envelope.error,
                    envelope.reason
                );
                let code = if !envelope.error.is_empty() {
                    &envelope.error
                } else if !envelope.reason.is_empty() {
                    &envelope.reason
                } else {
                    &envelope.status
                };
                let error = response_failure(response.status, code, message);
                self.history_finish(cx, request, Err(error));
                return;
            }
            Err(error) => {
                match non_json_refusal(&response) {
                    Some(refusal) => self.history_finish(cx, request, Err(refusal)),
                    None => self.history_failed(cx, request, &format!("invalid envelope: {error}")),
                }
                return;
            }
        };
        let array_present = match request.read {
            Read::Fills => envelope.fills.is_some(),
            Read::Income => envelope.logs.is_some(),
            Read::Orders => envelope.elements.is_some(),
        };
        if !array_present {
            self.history_failed(cx, request, "required result array is absent");
            return;
        }
        if let Some(error) = request.failed.take() {
            let schema = match request.read {
                Read::Orders => HistorySchema::KrakenOrders,
                Read::Fills => HistorySchema::KrakenFills,
                Read::Income => HistorySchema::KrakenIncome,
            };
            let reason = request
                .decode_reason
                .unwrap_or(HistoryDecodeReason::RowShape);
            let failure = VenueError::new(format!("Kraken history failed: {error}"))
                .history_decode(schema, reason);
            self.history_finish(cx, request, Err(failure));
            return;
        }
        let mut gap = None;
        let next = match request.read {
            Read::Orders => {
                if envelope.len.is_some_and(|len| len != request.count) {
                    self.history_failed(cx, request, "order page length mismatch");
                    return;
                }
                let body_cursor = envelope
                    .continuation_token
                    .as_deref()
                    .filter(|s| !s.is_empty());
                let header_cursor = response
                    .header("Next-Continuation-Token")
                    .filter(|s| !s.is_empty());
                if body_cursor.is_some() && header_cursor.is_some() && body_cursor != header_cursor
                {
                    request.history.reject(
                        cx,
                        VenueError::new("Kraken history failed: conflicting order page cursors"),
                    );
                    return;
                }
                match body_cursor.or(header_cursor) {
                    Some(cursor) => Some(cursor.to_owned()),
                    None if request.count >= ORDERS_PAGE => {
                        request.history.reject(cx, VenueError::new(
                            "Kraken history failed: INCOMPLETE: saturated order page has no continuation token"));
                        return;
                    }
                    None => None,
                }
            }
            Read::Fills => {
                if request.count < FILLS_PAGE || request.oldest < request.from {
                    None
                } else {
                    Some(iso(request.oldest.floor() + 1.0))
                }
            }
            Read::Income => {
                if request.count < LEDGER_PAGE
                    || (request.descending && request.oldest < request.from)
                {
                    None
                } else if !request.ascending || request.oldest == request.newest {
                    // Only `since` reaches the venue, so a full page that cannot advance leaves
                    // rows unread. Like TS, return what was read and say it is truncated.
                    if request.output_len() < request.limit {
                        gap = Some(format!(
                            "Kraken income history is TRUNCATED: a full {LEDGER_PAGE}-row ledger page cannot be walked further with the venue's since-only cursor; some rows in the window are missing and any total is a lower bound."
                        ));
                    }
                    None
                } else if request.newest > request.to {
                    None
                } else {
                    Some(format!("{:.0}", request.newest.floor()))
                }
            }
        };
        match request.history.advance_with_coverage(
            cx,
            CursorPage {
                next,
                rows: request.count,
                fresh: request.fresh,
                want_more: true,
            },
            gap,
        ) {
            CursorStep::More(_) => self.history_request(cx, request),
            CursorStep::Done => self.history_finish(cx, request, Ok(())),
            CursorStep::Stalled(reason) => request
                .history
                .reject(cx, VenueError::new(stall_message(reason))),
        }
    }
    fn history_finish(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        result: Result<(), VenueError>,
    ) {
        let limit = request.limit;
        request.history.finish_with(cx, result, move |rows| {
            let mut orders: HashMap<String, HistoricalOrder> = HashMap::new();
            let mut output = Vec::new();
            for row in rows {
                match row.data {
                    Data::Order(order) => {
                        if orders
                            .get(&order.id)
                            .is_none_or(|previous| previous.updated_time < order.updated_time)
                        {
                            orders.insert(order.id.clone(), order);
                        }
                    }
                    data => output.push(Row {
                        time: row.time,
                        data,
                    }),
                }
            }
            for (_, order) in orders {
                output.push(Row {
                    time: order.updated_time,
                    data: Data::Order(order),
                });
            }
            output.sort_by(|a, b| b.time.total_cmp(&a.time));
            output.truncate(limit);
            let rows: Vec<_> = output.into_iter().map(|row| row.data).collect();
            serde_json::to_string(&rows).map_err(|error| VenueError::new(error.to_string()))
        });
    }
    pub(crate) fn history_refused(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        error: VenueError,
    ) {
        request.history.reject(cx, error);
    }
    pub(crate) fn history_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        error: &str,
    ) {
        let mut failure = self.account.read_error.clone().unwrap_or_else(|| {
            VenueError::new(error)
                .kind(ErrorKind::Internal)
                .cause_code(ErrorCause::HistoryDecode)
        });
        failure.message = format!("Kraken history failed: {error}");
        if failure.cause_code.is_none()
            && let Some(cause) = match failure.kind {
                Some(ErrorKind::Network) => Some(ErrorCause::HistoryNetwork),
                Some(ErrorKind::Timeout) => Some(ErrorCause::HistoryTimeout),
                _ => None,
            }
        {
            failure = failure.cause_code(cause);
        }
        self.history_finish(cx, request, Err(failure));
    }
}

pub(crate) fn stall_message(reason: Stall) -> String {
    match reason {
        Stall::PageBudget => "Kraken history is INCOMPLETE: page budget exhausted".into(),
        _ => "Kraken history failed: INCOMPLETE: history cursor made no progress or repeated a full boundary".into(),
    }
}

/// Strict ISO-8601/RFC3339 timestamps, retaining native milliseconds for range
/// tests and page cursors before any Execution output is rounded to seconds.
pub(crate) fn timestamp(text: &str) -> Option<f64> {
    let bytes = text.as_bytes();
    if bytes.len() < 20
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b't')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let n = |from: usize, to: usize| -> Option<i64> {
        let s = bytes.get(from..to)?;
        if !s.iter().all(u8::is_ascii_digit) {
            return None;
        }
        std::str::from_utf8(s).ok()?.parse().ok()
    };
    let year = n(0, 4)?;
    let month = n(5, 7)?;
    let day = n(8, 10)?;
    let hour = n(11, 13)?;
    let minute = n(14, 16)?;
    let second = n(17, 19)?;
    let days = time::days_in_month(year, month)?;
    if day < 1 || day > days || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let mut end = 19;
    let mut fraction = 0.0;
    if bytes.get(end) == Some(&b'.') {
        end += 1;
        let start = end;
        let mut scale = 100.0;
        while let Some(byte) = bytes.get(end).filter(|b| b.is_ascii_digit()) {
            fraction += f64::from(*byte - b'0') * scale;
            scale /= 10.0;
            end += 1;
        }
        if start == end {
            return None;
        }
    }
    let offset = match bytes.get(end) {
        Some(b'Z' | b'z') if end + 1 == bytes.len() => 0,
        Some(sign @ (b'+' | b'-'))
            if end + 6 == bytes.len() && bytes.get(end + 3) == Some(&b':') =>
        {
            let h = n(end + 1, end + 3)?;
            let m = n(end + 4, end + 6)?;
            if h > 23 || m > 59 {
                return None;
            }
            (h * 60 + m) * 60 * if *sign == b'+' { 1 } else { -1 }
        }
        _ => return None,
    };
    let epoch_days = time::days_from_civil(year, month, day);
    let ms = (epoch_days * 86400 + hour * 3600 + minute * 60 + second - offset) as f64 * 1000.0
        + fraction;
    (ms >= 0.0).then_some(ms)
}
pub(crate) fn iso(ms: f64) -> String {
    time::iso_millis(ms as i64)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn iso_roundtrip_and_strict_calendar() {
        for date in [
            "1970-01-01T00:00:00.000Z",
            "2024-02-29T13:12:59.999Z",
            "2026-10-20T00:00:00.001Z",
        ] {
            assert_eq!(iso(timestamp(date).unwrap()), date);
        }
        assert_eq!(
            timestamp("2026-10-20T01:30:00+01:30"),
            timestamp("2026-10-20T00:00:00Z")
        );
        assert_eq!(
            timestamp("2026-10-19T22:30:00-01:30"),
            timestamp("2026-10-20T00:00:00Z")
        );
        assert!(timestamp("2025-02-29T00:00:00Z").is_none());
        assert!(timestamp("2026-10-20T24:00:00Z").is_none());
        assert!(timestamp("2026-10-20T00:00:00.Z").is_none());
        assert!(timestamp("2026-10-20T00:00:00Ztail").is_none());
    }
}
