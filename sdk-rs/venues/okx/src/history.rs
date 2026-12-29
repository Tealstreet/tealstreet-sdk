//! Typed, streamed rare reads. Native derivative quantities are contract counts.
use crate::{Okx, Pending, sign};
use safe_cex_engine::credential_selection::{PrimaryReason, SlotPolicy};
use safe_cex_engine::history::ReadCompletion;
use safe_cex_engine::json::ArrayAt;
use safe_cex_engine::model::{Order, OrderExtra, OrderSide, OrderStatus, OrderType, TimeInForce};
use safe_cex_engine::num::parse_decimal;
use safe_cex_engine::request_context::{
    CommandEntryError, Context, Operation, Owner, Policy, RetryPolicy,
};
use safe_cex_engine::selected_read::{
    CommandReadError, LocalRefusal, ReadLeg, ReadLegPolicy, ReadRequest, ReadRole, ReadRoot,
    SelectedRead,
};
use safe_cex_engine::url::encode;
use safe_cex_engine::{CommandId, Cx, Method, Query, Response, TimerId, num};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::borrow::Cow;
use std::collections::HashMap;

const PAGE: usize = 100;
const RECENT_MS: f64 = 6.0 * 24.0 * 3_600_000.0;
const ORDER_RECENT_MS: f64 = 7.0 * 24.0 * 3_600_000.0;
const CANCELED_ORDER_RETENTION_MS: f64 = 2.0 * 3_600_000.0;
const ORDERS_RECENT: &str = "/api/v5/trade/orders-history";
const ORDERS_ARCHIVE: &str = "/api/v5/trade/orders-history-archive";
const FILLS_RECENT: &str = "/api/v5/trade/fills";
const FILLS_ARCHIVE: &str = "/api/v5/trade/fills-history";
/// Pages per source, as for orders: a window past it is reported `pageBudget`.
const PAGE_CAP: usize = 50;
const PAGE_PACING_MS: f64 = 100.0;
/// fills-history allows 10 requests per 2 s per user; fills allows 60.
const FILLS_ARCHIVE_PACING_MS: f64 = 250.0;
const LEG_TIMEOUT_MS: f64 = 20_000.0;
/// The wait before a page that got no usable answer is asked for once more.
const RETRY_MS: f64 = 1_000.0;

#[derive(Default)]
pub struct HistoryState {
    delayed: Vec<(TimerId, Request)>,
}

pub struct Request {
    lookup: Option<String>,
    completion: ReadCompletion,
    selected: Option<ReadRoot>,
    leg: Option<HistoryLeg>,
    endpoint: &'static str,
    symbol: Option<String>,
    instrument: Option<String>,
    inst_type: &'static str,
    next_type: bool,
    archive_orders: bool,
    order_id: Option<String>,
    income_kind: Option<String>,
    from: Option<f64>,
    to: Option<f64>,
    limit: usize,
    /// A window with no limit: fills page through it by bill id, nothing truncates.
    open_window: bool,
    pages: usize,
    /// The read's one repeat of an unanswered page is spent.
    retried: bool,
    rows_seen: usize,
    /// Rows committed before the page in flight; a failed page rolls back to it.
    accepted: usize,
    count: usize,
    after: Option<String>,
    oldest: Option<String>,
    invalid: bool,
    indices: HashMap<String, usize>,
    rows: Rows,
}

enum HistoryLeg {
    Public(Context),
    Signed(ReadLeg),
}
impl HistoryLeg {
    fn context(&self) -> &Context {
        match self {
            Self::Public(context) => context,
            Self::Signed(leg) => leg.context(),
        }
    }
}

enum Rows {
    Fills(Vec<Execution>),
    Orders(Vec<HistoricalOrder>),
    Income(Vec<Income>),
    Trades(Vec<Trade>),
}

#[derive(Serialize)]
struct Found<'a> {
    found: bool,
    order: LookupOrder<'a>,
}
#[derive(Serialize)]
struct LookupOrder<'a> {
    #[serde(flatten)]
    order: Order,
    #[serde(skip_serializing_if = "Option::is_none")]
    info: Option<&'a RawValue>,
}
fn found(order: Order, info: Option<&RawValue>) -> Result<String, String> {
    serde_json::to_string(&Found {
        found: true,
        order: LookupOrder { order, info },
    })
    .map_err(|e| e.to_string())
}
const UNKNOWN: &str = r#"{"found":false,"definitive":false}"#;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Execution {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    timestamp: f64,
    symbol: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    order_id: Option<String>,
    price: f64,
    qty: f64,
    side: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    commission: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    commission_asset: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    position_side: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    realized_pnl: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    maker: Option<bool>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HistoricalOrder {
    id: String,
    symbol: String,
    side: String,
    #[serde(rename = "type")]
    kind: &'static str,
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    price: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    average_price: Option<f64>,
    amount: f64,
    filled: f64,
    reduce_only: bool,
    position_side: &'static str,
    created_time: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    updated_time: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    realized_pnl: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fees: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fee_asset: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rebate: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rebate_asset: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Income {
    #[serde(skip)]
    bill: String,
    symbol: String,
    income_type: &'static str,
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
struct Trade {
    id: String,
    symbol: String,
    price: f64,
    qty: f64,
    quote_qty: f64,
    timestamp: f64,
    side: String,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct FillRow<'a> {
    inst_id: &'a str,
    inst_type: &'a str,
    trade_id: &'a str,
    bill_id: &'a str,
    ord_id: &'a str,
    side: &'a str,
    fill_px: &'a str,
    fill_sz: &'a str,
    fill_time: &'a str,
    ts: &'a str,
    fee: &'a str,
    fee_ccy: &'a str,
    pos_side: &'a str,
    fill_pnl: &'a str,
    exec_type: &'a str,
    px: &'a str,
    avg_px: &'a str,
    sz: &'a str,
    acc_fill_sz: &'a str,
    u_time: &'a str,
    c_time: &'a str,
    order_id: &'a str,
    fill_fee: &'a str,
    ccy: &'a str,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct OrderRow<'a> {
    inst_id: &'a str,
    td_mode: &'a str,
    tgt_ccy: &'a str,
    ord_id: &'a str,
    side: &'a str,
    ord_type: &'a str,
    state: &'a str,
    px: &'a str,
    avg_px: &'a str,
    sz: &'a str,
    acc_fill_sz: &'a str,
    #[serde(borrow)]
    reduce_only: Option<Bool<'a>>,
    pos_side: &'a str,
    c_time: &'a str,
    u_time: &'a str,
    fee: Option<&'a str>,
    fee_ccy: Option<&'a str>,
    pnl: Option<&'a str>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Bool<'a> {
    Flag(bool),
    Text(&'a str),
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct BillRow<'a> {
    inst_id: &'a str,
    bill_id: &'a str,
    trade_id: &'a str,
    #[serde(rename = "type")]
    kind: &'a str,
    bal_chg: &'a str,
    fee: &'a str,
    pnl: &'a str,
    ccy: &'a str,
    ts: &'a str,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct TradeRow<'a> {
    inst_id: &'a str,
    trade_id: &'a str,
    side: &'a str,
    px: &'a str,
    sz: &'a str,
    ts: &'a str,
}

fn first<'a>(values: &[&'a str]) -> &'a str {
    values.iter().copied().find(|v| !v.is_empty()).unwrap_or("")
}
fn fill_bound(value: Option<f64>) -> Option<f64> {
    value.filter(|v| v.is_finite()).map(|v| {
        if v > 1_000_000_000_000.0 {
            v.floor()
        } else {
            (v * 1000.0).floor()
        }
    })
}
fn fill_seconds(value: f64) -> f64 {
    if value > 1_000_000_000_000.0 {
        value / 1000.0
    } else {
        value
    }
}
fn positive(value: &str) -> Option<f64> {
    parse_decimal(value).filter(|v| *v > 0.0)
}
fn text(value: &str) -> Option<String> {
    (!value.is_empty()).then(|| value.into())
}
fn hedge(value: &str) -> &'static str {
    match value {
        "long" => "long",
        "short" => "short",
        _ => "both",
    }
}
fn category(kind: &str) -> &'static str {
    match kind {
        "1" | "6" | "12" => "transfer",
        "2" => "realized_pnl",
        "5" | "9" => "liquidation",
        "8" => "funding",
        _ => "other",
    }
}
fn income_type(category: &str) -> &'static str {
    match category {
        "realized_pnl" => "REALIZED_PNL",
        "funding" => "FUNDING_FEE",
        "commission" => "COMMISSION",
        "rebate" => "REBATE",
        "transfer" => "TRANSFER",
        "liquidation" => "LIQUIDATION",
        _ => "OTHER",
    }
}
fn numeric_id(value: &str) -> &str {
    let value = value.trim_start_matches('0');
    if value.is_empty() { "0" } else { value }
}
fn id_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let (a, b) = (numeric_id(a), numeric_id(b));
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

/// OKX, or the edge in front of it, gave no answer that can be read.
pub(crate) fn unusable(status: u16) -> safe_cex_engine::VenueError {
    safe_cex_engine::VenueError::new(if status >= 500 {
        format!("OKX is unavailable right now (HTTP {status})")
    } else {
        format!("OKX’s reply couldn’t be read (HTTP {status})")
    })
    .kind(safe_cex_engine::ErrorKind::VenueUnavailable)
}

impl Request {
    pub(crate) fn root(&self) -> &Context {
        self.completion.root()
    }
    pub(crate) fn valid_delivery(&self, cx: &Cx<'_, Pending>) -> bool {
        self.leg.as_ref().is_some_and(|leg| {
            let selected = match (&self.selected, leg) {
                (Some(root), HistoryLeg::Signed(leg)) => root.validate_delivery(cx, leg).is_ok(),
                (None, HistoryLeg::Public(_)) => true,
                _ => false,
            };
            selected && self.completion.validate_delivery(cx, leg.context()).is_ok()
        })
    }
    pub(crate) fn is_lookup(&self) -> bool {
        self.lookup.is_some()
    }
    fn within(&self, timestamp: f64) -> bool {
        self.from.is_none_or(|v| timestamp >= v) && self.to.is_none_or(|v| timestamp <= v)
    }
    fn cursor(&mut self, value: &str) {
        if !value.is_empty()
            && value.bytes().all(|b| b.is_ascii_digit())
            && self
                .oldest
                .as_deref()
                .is_none_or(|old| id_cmp(value, old).is_lt())
        {
            self.oldest = Some(value.into());
        }
    }
    fn len(&self) -> usize {
        match &self.rows {
            Rows::Fills(rows) => rows.len(),
            Rows::Orders(rows) => rows.len(),
            Rows::Income(rows) => rows.len(),
            Rows::Trades(rows) => rows.len(),
        }
    }
    /// Drops the rows a failed page appended. A row it replaced shares its key
    /// with an accepted one: the same venue row, re-delivered.
    fn roll_back_page(&mut self) {
        let accepted = self.accepted;
        match &mut self.rows {
            Rows::Fills(rows) => rows.truncate(accepted),
            Rows::Orders(rows) => rows.truncate(accepted),
            Rows::Income(rows) => rows.truncate(accepted),
            Rows::Trades(rows) => rows.truncate(accepted),
        }
        self.indices.retain(|_, index| *index < accepted);
    }
    fn put<T>(indices: &mut HashMap<String, usize>, rows: &mut Vec<T>, key: String, row: T) {
        if let Some(index) = indices.get(&key) {
            rows[*index] = row;
        } else {
            indices.insert(key, rows.len());
            rows.push(row);
        }
    }
    fn finish(mut self, cx: &mut Cx<'_, Pending>) {
        // Retention can expire while pages are in flight. Use the completion
        // clock so an admission-time boundary cannot become a false success.
        if self.lookup.is_none()
            && matches!(self.rows, Rows::Orders(_))
            && self
                .from
                .is_none_or(|from| from <= cx.protocol_now() - CANCELED_ORDER_RETENTION_MS)
        {
            self.completion.incomplete(
                safe_cex_engine::history::IncompleteReason::RetentionLimit,
                "OKX order history is incomplete: unfilled canceled orders are retained for only two hours and are absent from the archive",
            );
        }
        let json = match &mut self.rows {
            Rows::Fills(rows) => {
                rows.sort_by(|a, b| b.timestamp.total_cmp(&a.timestamp));
                if !self.open_window {
                    rows.truncate(self.limit);
                }
                serde_json::to_string(rows)
            }
            Rows::Orders(rows) => {
                rows.sort_by(|a, b| b.created_time.total_cmp(&a.created_time));
                rows.truncate(self.limit);
                serde_json::to_string(rows)
            }
            Rows::Income(rows) => {
                rows.sort_by(|a, b| b.timestamp.total_cmp(&a.timestamp));
                let mut bills = std::collections::HashSet::new();
                for row in rows.iter() {
                    if bills.len() >= self.limit && !bills.contains(&row.bill) {
                        break;
                    }
                    bills.insert(row.bill.clone());
                }
                rows.retain(|row| bills.contains(&row.bill));
                serde_json::to_string(rows)
            }
            Rows::Trades(rows) => serde_json::to_string(rows),
        };
        {
            let _ = self.completion.finish(
                cx,
                json.map_err(|e| safe_cex_engine::VenueError::new(e.to_string())),
            );
        };
    }
}

impl Okx {
    pub(crate) fn start_query(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        query: Query,
    ) {
        if let Query::OrderByClientId {
            symbol,
            client_order_id,
        } = query
        {
            self.start_lookup(cx, command, symbol, client_order_id);
            return;
        }
        let public = matches!(query, Query::PublicTrades { .. });
        let keyless = self.credentials.is_none() && !public;
        // Swaps keep the TypeScript reader's symbol-scoped fills. Spot has no income ledger
        // to name the traded symbols, so its account-wide read must reach the venue.
        let empty_fills = !self.is_spot() && matches!(&query, Query::Fills { symbol: None, .. });
        let open_window = matches!(
            &query,
            Query::Fills {
                from_ms: Some(_),
                limit: None,
                ..
            } | Query::OrderHistory {
                from_ms: Some(_),
                limit: None,
                ..
            } | Query::Income {
                from_ms: Some(_),
                limit: None,
                ..
            }
        );
        let (endpoint, symbol, order_id, income_kind, from, to, limit, rows) = match query {
            Query::OrderByClientId { .. } => unreachable!(),
            Query::Fills {
                symbol,
                order_id,
                from_ms,
                to_ms,
                limit,
            } => (
                FILLS_RECENT,
                symbol,
                order_id,
                None,
                fill_bound(from_ms),
                fill_bound(to_ms),
                limit.unwrap_or(100).clamp(1, 100) as usize,
                Rows::Fills(Vec::new()),
            ),
            Query::OrderHistory {
                symbol,
                from_ms,
                to_ms,
                limit,
            } => (
                ORDERS_RECENT,
                symbol,
                None,
                None,
                from_ms,
                to_ms,
                limit.filter(|v| *v > 0).map_or(usize::MAX, |v| v as usize),
                Rows::Orders(Vec::new()),
            ),
            Query::Income {
                symbol,
                kind,
                from_ms,
                to_ms,
                limit,
            } => (
                if from_ms.is_some_and(|from| cx.protocol_now() - from > RECENT_MS) {
                    "/api/v5/account/bills-archive"
                } else {
                    "/api/v5/account/bills"
                },
                symbol,
                None,
                kind,
                from_ms,
                to_ms,
                limit.filter(|v| *v > 0).map_or(usize::MAX, |v| v as usize),
                Rows::Income(Vec::new()),
            ),
            Query::PublicTrades { symbol, limit } => (
                "/api/v5/market/trades",
                Some(symbol),
                None,
                None,
                None,
                None,
                limit.unwrap_or(100).clamp(1, 500) as usize,
                Rows::Trades(Vec::new()),
            ),
        };
        let instrument = symbol
            .as_ref()
            .and_then(|s| cx.store.market(s))
            .map(|m| m.id.clone());
        let local = if keyless || empty_fills {
            Some(Ok("[]"))
        } else if [from, to].into_iter().flatten().any(|v| !v.is_finite())
            || from.zip(to).is_some_and(|(from, to)| from > to)
        {
            Some(Err("invalid OKX history time bounds"))
        } else if symbol.is_some() && instrument.is_none() && matches!(rows, Rows::Orders(_)) {
            Some(Err("OKX order history has an unresolved historical market"))
        } else if symbol.is_some() && instrument.is_none() {
            Some(Ok("[]"))
        } else {
            None
        };
        let (root, selected) = if !public && local.is_none() {
            let slots = self.read_slots(SlotPolicy {
                secondary_requires_primary: true,
            });
            let selected = SelectedRead::select(&slots, ReadRole::Read { scope: None });
            match SelectedRead::command_root(
                cx,
                selected,
                LocalRefusal {
                    diagnostic: None,
                    error: safe_cex_engine::VenueError::new(
                        "OKX history credential selection failed",
                    ),
                },
            ) {
                Ok(root) => (root.context().clone(), Some(root)),
                Err(CommandReadError::Entry(CommandEntryError::Revoked)) => {
                    let _ = cx.reject_expired_command(Operation::Read);
                    return;
                }
                Err(_) => return,
            }
        } else {
            match cx.admit_caller_read_root(None, None) {
                Ok(root) => (root, None),
                Err(CommandEntryError::Rejected(_)) => return,
                Err(CommandEntryError::Revoked) => {
                    let _ = cx.reject_expired_command(Operation::Read);
                    return;
                }
            }
        };
        if let Some(local) = local {
            match local {
                Ok(data) => {
                    let _ = cx.done_context(&root, data.into());
                }
                Err(error) => {
                    let _ = cx.fail_context(&root, error);
                }
            }
            return;
        }
        let inst_type = instrument
            .as_deref()
            .map_or(self.instrument_types()[0].as_str(), |id| {
                self.instrument_type(id)
            });
        let next_type = self.options.eea && instrument.is_none();
        let completion = match ReadCompletion::from_context(cx, command, root.clone()) {
            Ok(completion) => completion,
            Err(error) => {
                let _ = cx.fail_context(&root, error.read_venue_error());
                return;
            }
        };
        // Select the archive once; all its pages retain the admitted read root.
        let now = cx.protocol_now();
        let archive_orders = matches!(rows, Rows::Orders(_))
            && from.is_some_and(|from| from < now - ORDER_RECENT_MS);
        self.history_request(
            cx,
            Request {
                lookup: None,
                completion,
                selected,
                leg: None,
                endpoint,
                symbol,
                instrument,
                inst_type,
                next_type,
                archive_orders,
                order_id,
                income_kind,
                from,
                to,
                limit,
                open_window: open_window && matches!(rows, Rows::Fills(_)),
                rows,
                pages: 0,
                retried: false,
                rows_seen: 0,
                accepted: 0,
                count: 0,
                after: None,
                oldest: None,
                invalid: false,
                indices: HashMap::new(),
            },
        );
    }

    fn start_lookup(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        symbol: String,
        client_order_id: String,
    ) {
        let instrument = cx.store.market(&symbol).map(|market| market.id.clone());
        let local = if client_order_id.is_empty()
            || client_order_id.len() > 32
            || !client_order_id.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            Some(Err("Invalid OKX client order ID".into()))
        } else if instrument.is_none() {
            Some(Ok(UNKNOWN.into()))
        }
        // Secondary GET snapshots may belong to another account. Their cached
        // client IDs cannot establish primary placement identity.
        else if self.options.read_credentials.is_none()
            // A Creating row may be a send still in flight; only the venue can say it is placed.
            && let Some(order) = cx.store.orders().iter().find(|order| {
                order.symbol == symbol
                    && order.status != OrderStatus::Creating
                    && order.client_order_id.as_deref() == Some(&client_order_id)
            })
        {
            Some(found(order.clone(), None))
        } else if self.credentials.is_none() || self.options.public_data_only {
            Some(Err("OKX client order lookup requires credentials".into()))
        } else {
            None
        };
        let (root, selected) = if local.is_none() {
            let slots = self.read_slots(SlotPolicy {
                secondary_requires_primary: true,
            });
            let selected = SelectedRead::select(
                &slots,
                ReadRole::Primary {
                    reason: PrimaryReason::ClientOrderLookup,
                    scope: None,
                },
            );
            match SelectedRead::command_root(
                cx,
                selected,
                LocalRefusal {
                    diagnostic: None,
                    error: safe_cex_engine::VenueError::new(
                        "OKX client order lookup requires credentials",
                    ),
                },
            ) {
                Ok(root) => (root.context().clone(), Some(root)),
                Err(CommandReadError::Entry(CommandEntryError::Revoked)) => {
                    let _ = cx.reject_expired_command(Operation::Read);
                    return;
                }
                Err(_) => return,
            }
        } else {
            match cx.admit_caller_read_root(None, None) {
                Ok(root) => (root, None),
                Err(CommandEntryError::Rejected(_)) => return,
                Err(CommandEntryError::Revoked) => {
                    let _ = cx.reject_expired_command(Operation::Read);
                    return;
                }
            }
        };
        if let Some(local) = local {
            match local {
                Ok(data) => {
                    let _ = cx.done_context(&root, data);
                }
                Err(error) => {
                    let _ = cx.fail_context(&root, error);
                }
            };
            return;
        }
        let instrument = instrument.expect("remote lookup has a market");
        let path = format!(
            "/api/v5/trade/order?instId={}&clOrdId={}",
            encode(&instrument),
            encode(&client_order_id)
        );
        let completion = match ReadCompletion::from_context(cx, command, root.clone()) {
            Ok(completion) => completion,
            Err(error) => {
                let _ = cx.fail_context(&root, error.read_venue_error());
                return;
            }
        };
        let read = Request {
            lookup: Some(client_order_id),
            open_window: false,
            completion,
            selected,
            leg: None,
            endpoint: "/api/v5/trade/order",
            symbol: Some(symbol),
            instrument: Some(instrument),
            inst_type: self.instrument_types()[0].as_str(),
            next_type: false,
            archive_orders: false,
            order_id: None,
            income_kind: None,
            from: None,
            to: None,
            limit: 1,
            pages: 0,
            retried: false,
            rows_seen: 0,
            accepted: 0,
            count: 0,
            after: None,
            oldest: None,
            invalid: false,
            indices: HashMap::new(),
            rows: Rows::Orders(Vec::new()),
        };
        let Some(leg) = self.history_leg(cx, &read) else {
            return;
        };
        self.send_history(cx, read, leg, &path, false);
    }

    pub(crate) fn history_lookup_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        r: Request,
        response: Response<'_>,
    ) {
        if !r.valid_delivery(cx) {
            return;
        }
        let result = (|| {
            let envelope: crate::wire::Envelope<'_> = serde_json::from_str(response.body)
                .map_err(|e| format!("Malformed OKX lookup: {e}"))?;
            // "Order does not exist" is never absence: OKX says an accepted order "may not
            // entered matching engine" yet and bounds that only by an `expTime` we don't send.
            if envelope.code == "51603" && (200..300).contains(&response.status) {
                return Ok(UNKNOWN.into());
            }
            if envelope.code != "0" {
                return Err(format!("OKX {}: {}", envelope.code, envelope.msg));
            }
            if !(200..300).contains(&response.status) {
                return Err(format!("OKX HTTP {}", response.status));
            }
            let raw = envelope
                .data
                .ok_or_else(|| "Missing OKX lookup data".to_owned())?;
            let rows: Vec<&RawValue> = serde_json::from_str(raw.get())
                .map_err(|e| format!("Malformed OKX lookup list: {e}"))?;
            if rows.is_empty() {
                return Ok(UNKNOWN.into());
            }
            if rows.len() != 1 {
                return Err("Ambiguous OKX lookup rows".into());
            }
            let row: crate::wire::OrderRow<'_> = serde_json::from_str(rows[0].get())
                .map_err(|e| format!("Malformed OKX lookup row: {e}"))?;
            if !self.cash_order(row.td_mode)
                || Some(row.inst_id) != r.instrument.as_deref()
                || Some(row.cl_ord_id) != r.lookup.as_deref()
            {
                return Err("OKX lookup identity mismatch".into());
            }
            let status = match row.state {
                "live" | "partially_filled" => OrderStatus::Open,
                "filled" => OrderStatus::Closed,
                "canceled" | "mmp_canceled" => OrderStatus::Canceled,
                _ => return Err("Invalid OKX lookup status".into()),
            };
            let parse = |text: &str| {
                text.parse::<f64>()
                    .ok()
                    .filter(|value| value.is_finite() && *value >= 0.0)
                    .ok_or_else(|| "Invalid OKX lookup number".to_owned())
            };
            let amount = parse(row.sz)?;
            let filled_native = parse(row.acc_fill_sz)?;
            if row.ord_id.is_empty()
                || !matches!(row.side, "buy" | "sell")
                || amount <= 0.0
                || (filled_native > amount && !(self.is_spot() && row.tgt_ccy == "quote_ccy"))
            {
                return Err("Invalid OKX lookup order".into());
            }
            // A post-only reject also reads canceled; with nothing filled it cannot say it was placed.
            if status == OrderStatus::Canceled && filled_native == 0.0 {
                return Ok(UNKNOWN.into());
            }
            let kind = match row.ord_type {
                "market" | "optimal_limit_ioc" => OrderType::Market,
                "limit" | "post_only" | "fok" | "ioc" => OrderType::Limit,
                _ => return Err("Invalid OKX lookup order type".into()),
            };
            let symbol = r
                .symbol
                .as_deref()
                .ok_or_else(|| "Missing OKX lookup symbol".to_owned())?;
            let market = cx
                .store
                .market(symbol)
                .ok_or_else(|| "Unknown OKX lookup symbol".to_owned())?;
            let price = if row.px.is_empty() {
                0.0
            } else {
                parse(row.px)?
            };
            let reference_text = first(&[row.px, row.avg_px, row.fill_px, row.last]);
            let reference = if reference_text.is_empty() {
                0.0
            } else {
                parse(reference_text)?
            };
            let amount = if self.is_spot() {
                crate::spot::order_size(amount, filled_native, row.tgt_ccy, reference)
            } else {
                amount
            };
            let filled = self.contracts_to_base(cx, market, filled_native, reference);
            let remaining_native = (amount - filled_native).max(0.0);
            let remaining = self.contracts_to_base(cx, market, remaining_native, reference);
            if !filled.is_finite() || !remaining.is_finite() {
                return Err("Invalid OKX lookup converted size".into());
            }
            let order = Order {
                id: row.ord_id.into(),
                parent_id: None,
                status,
                symbol: symbol.into(),
                kind,
                side: if row.side == "buy" {
                    OrderSide::Buy
                } else {
                    OrderSide::Sell
                },
                price,
                amount,
                filled,
                remaining,
                reduce_only: row.reduce_only,
                close: None,
                client_order_id: Some(row.cl_ord_id.into()),
                time_in_force: Some(match row.ord_type {
                    "post_only" => TimeInForce::PostOnly,
                    "fok" => TimeInForce::FillOrKill,
                    "ioc" | "optimal_limit_ioc" => TimeInForce::ImmediateOrCancel,
                    _ => TimeInForce::GoodTillCancel,
                }),
                last_update: if row.u_time.is_empty() {
                    cx.now
                } else {
                    parse(row.u_time)?
                },
                trigger_type: None,
                take_profit: None,
                stop_loss: None,
                extra: Some(OrderExtra {
                    remaining_native: Some(remaining_native),
                    filled_in_placement_units: Some(filled_native),
                    ..OrderExtra::default()
                }),
            };
            found(order, Some(rows[0]))
        })();
        match result {
            Ok(data) => {
                let _ = cx.done_context(r.root(), data);
            }
            Err(error) => {
                let _ = cx.fail_context(r.root(), error);
            }
        };
    }

    fn history_request(&self, cx: &mut Cx<'_, Pending>, mut r: Request) {
        let Some(leg) = self.history_leg(cx, &r) else {
            return;
        };
        r.count = 0;
        r.oldest = None;
        r.pages += 1;
        r.accepted = r.len();
        let page_limit = match r.rows {
            Rows::Fills(_) | Rows::Trades(_) => r.limit,
            _ => PAGE,
        };
        let mut path = format!("{}?", r.endpoint);
        if !matches!(r.rows, Rows::Trades(_)) {
            path.push_str(&format!("instType={}&", r.inst_type));
        }
        if let Some(id) = &r.instrument {
            path.push_str(&format!("instId={id}&"));
        }
        if let Some(id) = &r.order_id {
            // IDs are opaque. Percent encode rather than allowing query injection.
            path.push_str(&format!("ordId={}&", encode(id)));
        }
        for (key, value) in [("begin", r.from), ("end", r.to)] {
            if let Some(value) = value {
                path.push_str(&format!("{key}={}&", num::format(value)));
            }
        }
        if matches!(r.rows, Rows::Income(_)) {
            let kind = match r.income_kind.as_deref() {
                Some("REALIZED_PNL" | "COMMISSION" | "REBATE") => Some("2"),
                Some("FUNDING_FEE") => Some("8"),
                _ => None,
            };
            if let Some(kind) = kind {
                path.push_str(&format!("type={kind}&"));
            }
        }
        path.push_str(&format!("limit={page_limit}"));
        if let Some(after) = &r.after {
            path.push_str(&format!("&after={after}"));
        }
        self.send_history(cx, r, leg, &path, true);
    }

    pub(crate) fn history_item(&self, cx: &mut Cx<'_, Pending>, r: &mut Request, item: &str) {
        if !r.valid_delivery(cx) {
            return;
        }
        r.count += 1;
        match r.rows {
            Rows::Fills(_) => {
                let Ok(row) = serde_json::from_str::<FillRow<'_>>(item) else {
                    r.invalid = true;
                    return;
                };
                r.cursor(row.bill_id);
                if self.is_spot() && !matches!(row.inst_type, "" | "SPOT") {
                    return;
                }
                let market = cx
                    .store
                    .market_by_id(row.inst_id)
                    .or_else(|| r.symbol.as_ref().and_then(|symbol| cx.store.market(symbol)));
                // A delisted Spot pair needs no contract data: its fill sizes are base units.
                let symbol = match market {
                    Some(market) => market.symbol.clone(),
                    None if self.is_spot() && !row.inst_id.is_empty() => {
                        crate::spot::symbol(row.inst_id)
                    }
                    None => {
                        if self.is_spot() {
                            r.completion.incomplete(
                                safe_cex_engine::history::IncompleteReason::CoverageGap,
                                "OKX fill history has a fill without an instrument",
                            );
                        }
                        return;
                    }
                };
                let order_id = first(&[row.ord_id, row.order_id]);
                let (Some(price), Some(size), Some(time)) = (
                    positive(first(&[row.fill_px, row.px, row.avg_px])),
                    positive(first(&[row.fill_sz, row.sz, row.acc_fill_sz])),
                    positive(first(&[row.fill_time, row.ts, row.u_time, row.c_time])),
                ) else {
                    return;
                };
                let time_ms = if time > 1_000_000_000_000.0 {
                    time
                } else {
                    time * 1000.0
                };
                if r.symbol.as_deref().is_some_and(|wanted| wanted != symbol)
                    || !matches!(row.side, "buy" | "sell")
                    || !r.within(time_ms)
                    || r.order_id
                        .as_deref()
                        .is_some_and(|id| !order_id.is_empty() && id != order_id)
                {
                    return;
                }
                let qty = market.map_or(size, |m| self.contracts_to_base(cx, m, size, price));
                if !qty.is_finite() || qty <= 0.0 {
                    return;
                }
                let id = text(row.trade_id).or_else(|| text(row.bill_id));
                let timestamp = fill_seconds(time);
                // OKX trade IDs are unique per instrument, and a Spot read spans instruments.
                let key = id
                    .as_ref()
                    .map(|id| format!("id:{}:{id}", row.inst_id))
                    .unwrap_or_else(|| {
                        // Keep the existing fallback identity at whole-second precision.
                        let identity_timestamp = timestamp.floor();
                        format!(
                            "{}:{}:{identity_timestamp}:{price}:{qty}:{}",
                            row.inst_id, order_id, row.side
                        )
                    });
                let execution = Execution {
                    id,
                    timestamp,
                    symbol,
                    order_id: text(order_id),
                    price,
                    qty,
                    side: row.side.into(),
                    commission: {
                        let value = first(&[row.fee, row.fill_fee]);
                        parse_decimal(if value.is_empty() { "0" } else { value }).map(|fee| -fee)
                    },
                    commission_asset: text(first(&[row.fee_ccy, row.ccy])),
                    position_side: (!row.pos_side.is_empty()).then(|| hedge(row.pos_side)),
                    realized_pnl: parse_decimal(row.fill_pnl),
                    maker: (!row.exec_type.is_empty())
                        .then(|| row.exec_type.eq_ignore_ascii_case("M")),
                };
                if let Rows::Fills(rows) = &mut r.rows {
                    Request::put(&mut r.indices, rows, key, execution);
                }
            }
            Rows::Orders(_) => {
                let Ok(row) = serde_json::from_str::<OrderRow<'_>>(item) else {
                    r.invalid = true;
                    return;
                };
                r.cursor(row.ord_id);
                if !self.cash_order(row.td_mode) {
                    return;
                }
                let Some(time) = positive(row.c_time) else {
                    return;
                };
                if row.ord_id.is_empty() || !matches!(row.side, "buy" | "sell") || !r.within(time) {
                    return;
                }
                let Some(m) = cx.store.market_by_id(row.inst_id) else {
                    if r.instrument.as_deref().is_none_or(|id| id == row.inst_id) {
                        r.completion.incomplete(
                            safe_cex_engine::history::IncompleteReason::CoverageGap,
                            "OKX order history has an unresolved historical market; contract metadata is unavailable",
                        );
                    }
                    return;
                };
                if r.symbol.as_deref().is_some_and(|s| s != m.symbol) {
                    return;
                }
                // Derivative fee is a signed aggregate: negative charge, positive credit.
                // Preserve the reported total in its direction; do not infer gross fee/rebate splits.
                let fee = row.fee.and_then(parse_decimal);
                let rebate = fee.filter(|value| *value > 0.0);
                let reference = positive(row.avg_px)
                    .or_else(|| positive(row.px))
                    .unwrap_or(0.0);
                let amount = num::parse(row.sz);
                let filled = num::parse(row.acc_fill_sz);
                let amount = if self.is_spot() {
                    crate::spot::order_size(amount, filled, row.tgt_ccy, reference)
                } else {
                    amount
                };
                let order = HistoricalOrder {
                    id: row.ord_id.into(),
                    symbol: m.symbol.clone(),
                    side: row.side.into(),
                    kind: if matches!(row.ord_type, "market" | "optimal_limit_ioc") {
                        "market"
                    } else {
                        "limit"
                    },
                    status: match row.state {
                        "live" | "partially_filled" => "open",
                        "canceled" | "mmp_canceled" => "canceled",
                        _ => "closed",
                    },
                    price: positive(row.px),
                    average_price: positive(row.avg_px),
                    amount: self.contracts_to_base(cx, m, amount, reference),
                    filled: self.contracts_to_base(cx, m, filled, reference),
                    reduce_only: matches!(
                        row.reduce_only,
                        Some(Bool::Flag(true) | Bool::Text("true"))
                    ),
                    position_side: hedge(row.pos_side),
                    created_time: time,
                    updated_time: positive(row.u_time),
                    // Native order pnl excludes fees; it is not position-history net realizedPnl.
                    realized_pnl: row.pnl.and_then(parse_decimal),
                    fees: fee.filter(|value| *value <= 0.0).map(f64::abs),
                    fee_asset: row.fee_ccy.and_then(text),
                    rebate,
                    rebate_asset: rebate.and(row.fee_ccy).and_then(text),
                };
                if let Rows::Orders(rows) = &mut r.rows {
                    // A duplicate archive row must not overwrite the recent endpoint's
                    // authoritative state (especially an unfilled cancellation).
                    if r.endpoint != ORDERS_ARCHIVE || !r.indices.contains_key(row.ord_id) {
                        Request::put(&mut r.indices, rows, row.ord_id.into(), order);
                    }
                }
            }
            Rows::Income(_) => {
                let Ok(row) = serde_json::from_str::<BillRow<'_>>(item) else {
                    r.invalid = true;
                    return;
                };
                r.cursor(row.bill_id);
                let Some(timestamp) = positive(row.ts) else {
                    return;
                };
                if !r.within(timestamp) {
                    return;
                }
                let symbol = cx
                    .store
                    .market_by_id(row.inst_id)
                    .map_or(row.inst_id, |m| m.symbol.as_str());
                if r.symbol.as_deref().is_some_and(|s| s != symbol) {
                    return;
                }
                let (fee, pnl, balance) = (
                    num::parse(row.fee),
                    num::parse(row.pnl),
                    num::parse(row.bal_chg),
                );
                let residual = balance - fee - pnl;
                let bill_id = if row.bill_id.is_empty() {
                    row.ts
                } else {
                    row.bill_id
                };
                let cat = category(row.kind);
                for (amount, category, suffix, include) in [
                    (pnl, cat, "pnl", pnl != 0.0),
                    (
                        fee,
                        if fee < 0.0 { "commission" } else { "rebate" },
                        "fee",
                        fee != 0.0,
                    ),
                    (
                        residual,
                        cat,
                        "adj",
                        residual.abs() > 1e-12f64.max(1e-9 * balance.abs()),
                    ),
                ] {
                    if !include {
                        continue;
                    }
                    let record = Income {
                        bill: bill_id.into(),
                        symbol: symbol.into(),
                        income_type: income_type(category),
                        income: amount,
                        asset: row.ccy.into(),
                        timestamp,
                        tran_id: format!("{bill_id}:{suffix}"),
                        trade_id: text(row.trade_id),
                        category,
                    };
                    if let Rows::Income(rows) = &mut r.rows {
                        Request::put(&mut r.indices, rows, record.tran_id.clone(), record);
                    }
                }
            }
            Rows::Trades(_) => {
                let Ok(row) = serde_json::from_str::<TradeRow<'_>>(item) else {
                    r.invalid = true;
                    return;
                };
                let Some(m) = cx.store.market_by_id(row.inst_id) else {
                    return;
                };
                let (Some(price), Some(size), Some(timestamp)) =
                    (positive(row.px), positive(row.sz), positive(row.ts))
                else {
                    return;
                };
                if row.trade_id.is_empty()
                    || !matches!(row.side, "buy" | "sell")
                    || r.symbol.as_deref() != Some(m.symbol.as_str())
                {
                    return;
                }
                let qty = self.contracts_to_base(cx, m, size, price);
                if !qty.is_finite() || qty <= 0.0 || !(price * qty).is_finite() {
                    return;
                }
                let trade = Trade {
                    id: row.trade_id.into(),
                    symbol: m.symbol.clone(),
                    price,
                    qty,
                    quote_qty: price * qty,
                    timestamp,
                    side: row.side.into(),
                };
                if let Rows::Trades(rows) = &mut r.rows {
                    Request::put(&mut r.indices, rows, row.trade_id.into(), trade);
                }
            }
        }
    }

    pub(crate) fn history_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        mut r: Request,
        _response: Response<'_>,
    ) {
        if !r.valid_delivery(cx) {
            return;
        }
        if r.invalid {
            self.history_failed(cx, r, "malformed OKX history list item");
            return;
        }
        r.rows_seen += r.count;
        if matches!(r.rows, Rows::Fills(_)) {
            let recent = r.endpoint == FILLS_RECENT;
            if r.open_window && r.count >= r.limit {
                let pacing = if recent {
                    PAGE_PACING_MS
                } else {
                    FILLS_ARCHIVE_PACING_MS
                };
                self.next_page(cx, r, PAGE_CAP, pacing);
            } else if recent && r.count < r.limit {
                // Both endpoints serve the same bills. A window continues below the
                // recent endpoint's oldest one; a limited read keeps its single page.
                r.after = if r.open_window {
                    match (r.oldest.take(), r.after.take()) {
                        (Some(a), Some(b)) => Some(if id_cmp(&a, &b).is_lt() { a } else { b }),
                        (a, b) => a.or(b),
                    }
                } else {
                    None
                };
                r.endpoint = FILLS_ARCHIVE;
                r.pages = 0;
                if let Some(r) = self.within_root_wait(cx, r, 0.0) {
                    self.history_request(cx, r);
                }
            } else {
                r.finish(cx);
            }
            return;
        }
        let (cap, enough) = match &r.rows {
            Rows::Orders(_) => (PAGE_CAP, false),
            Rows::Income(_) => (200, r.rows_seen >= r.limit),
            Rows::Trades(_) => {
                r.finish(cx);
                return;
            }
            Rows::Fills(_) => unreachable!(),
        };
        if r.count < PAGE || enough {
            if r.next_type {
                r.next_type = false;
                r.inst_type = "FUTURES";
                r.after = None;
                r.oldest = None;
                r.pages = 0;
                r.rows_seen = 0;
                self.history_request(cx, r);
                return;
            }
            if r.archive_orders {
                r.archive_orders = false;
                r.endpoint = ORDERS_ARCHIVE;
                r.inst_type = r
                    .instrument
                    .as_deref()
                    .map_or(self.instrument_types()[0].as_str(), |id| {
                        self.instrument_type(id)
                    });
                r.next_type = self.options.eea && r.instrument.is_none();
                r.after = None;
                r.oldest = None;
                r.pages = 0;
                r.rows_seen = 0;
                // Both sources share the original root/deadline and the existing
                // 100ms history continuation pacing.
                let timer = cx.set_timer(PAGE_PACING_MS);
                self.history.delayed.push((timer, r));
                return;
            }
            r.finish(cx);
            return;
        }
        self.next_page(cx, r, cap, PAGE_PACING_MS);
    }

    /// Queues the page below the smallest id seen, unless the source's page
    /// budget is spent or the cursor did not advance; either ends the read incomplete.
    fn next_page(&mut self, cx: &mut Cx<'_, Pending>, mut r: Request, cap: usize, pacing_ms: f64) {
        if r.pages >= cap {
            if self.options.eea && r.instrument.is_none() {
                let _ = cx.fail_context(
                    r.root(),
                    "OKX composite history hit page cap; incomplete source",
                );
                return;
            }
            r.completion.incomplete(
                safe_cex_engine::history::IncompleteReason::PageBudget,
                format!("OKX history hit {cap}-page cap; older rows were not fetched"),
            );
            r.finish(cx);
            return;
        }
        // Decimal-string comparison avoids precision loss for 64-bit OKX IDs.
        if r.oldest.as_deref().is_none_or(|next| {
            r.after
                .as_deref()
                .is_some_and(|old| !id_cmp(next, old).is_lt())
        }) {
            if self.options.eea && r.instrument.is_none() {
                let _ = cx.fail_context(
                    r.root(),
                    "OKX composite history cursor did not advance; incomplete source",
                );
                return;
            }
            r.completion.incomplete(
                safe_cex_engine::history::IncompleteReason::CursorStalled,
                "OKX history cursor did not advance; older rows were not fetched",
            );
            r.finish(cx);
            return;
        }
        let mut r = if matches!(r.rows, Rows::Fills(_)) {
            let Some(r) = self.within_root_wait(cx, r, pacing_ms) else {
                return;
            };
            r
        } else {
            r
        };
        r.after = r.oldest.take();
        let timer = cx.set_timer(pacing_ms);
        self.history.delayed.push((timer, r));
    }

    /// A later fills page must reach its own leg timeout before the root's wait
    /// ends, so a slow walk stops `requestBudget` with its rows instead of timing out.
    fn within_root_wait(
        &self,
        cx: &mut Cx<'_, Pending>,
        mut r: Request,
        delay_ms: f64,
    ) -> Option<Request> {
        if cx.now + delay_ms + LEG_TIMEOUT_MS < r.root().deadline() {
            return Some(r);
        }
        if self.options.eea && r.instrument.is_none() {
            let _ = cx.fail_context(
                r.root(),
                "OKX composite history ran out of request time; incomplete source",
            );
            return None;
        }
        r.completion.incomplete(
            safe_cex_engine::history::IncompleteReason::RequestBudget,
            "OKX history ran out of request time; older rows were not fetched",
        );
        r.finish(cx);
        None
    }

    /// A page OKX refused, or answered with an error page or anything else that is not its JSON.
    /// The error never quotes such a body, which can be a whole web page (TEALSTREET-NEXT-E76).
    pub(crate) fn history_refused(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        r: Request,
        response: &Response<'_>,
        error: String,
    ) {
        #[derive(Deserialize)]
        struct Answer<'a> {
            #[serde(borrow)]
            code: Cow<'a, str>,
            #[serde(borrow, default)]
            msg: Cow<'a, str>,
        }
        let status = response.status;
        let answered = (200..300).contains(&status);
        let answer = serde_json::from_str::<Answer<'_>>(response.body).ok();
        let native = answer
            .as_ref()
            .filter(|answer| !matches!(&*answer.code, "" | "0"))
            .map(|answer| format!("OKX {}: {}", answer.code, answer.msg));
        if status >= 500 || (answered && answer.is_none()) {
            let mut error = unusable(status);
            if let Some(native) = native {
                error.message = native;
            }
            self.history_unanswered(cx, r, error);
            return;
        }
        let refusal = native.unwrap_or_else(|| {
            if answered {
                error
            } else {
                format!("OKX refused the read (HTTP {status})")
            }
        });
        self.history_failed(cx, r, refusal);
    }

    /// A page with no usable answer is read once more, if its answer can still arrive in time.
    pub(crate) fn history_unanswered(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        mut r: Request,
        error: safe_cex_engine::VenueError,
    ) {
        if r.retried || r.is_lookup() || cx.now + RETRY_MS + LEG_TIMEOUT_MS >= r.root().deadline() {
            self.history_failed(cx, r, error);
            return;
        }
        r.retried = true;
        r.roll_back_page();
        r.invalid = false;
        r.pages -= 1;
        let timer = cx.set_timer(RETRY_MS);
        self.history.delayed.push((timer, r));
    }

    /// A failed page never claims absence. With accepted rows a query returns
    /// them plus one incomplete marker; with none it rejects. Lookups and EEA
    /// composite reads stay strict, as their caps and stalls are.
    pub(crate) fn history_failed(
        &self,
        cx: &mut Cx<'_, Pending>,
        mut r: Request,
        error: impl Into<safe_cex_engine::VenueError>,
    ) {
        let mut error = error.into();
        error.message = format!("OKX history: {}", error.message);
        if cx
            .command_error_context(r.root(), error.message.clone())
            .is_err()
        {
            return;
        }
        r.roll_back_page();
        let composite = self.options.eea && r.instrument.is_none();
        if r.is_lookup() || composite || r.accepted == 0 {
            let _ = cx.fail_context(r.root(), error);
            return;
        }
        r.completion.incomplete(
            safe_cex_engine::history::IncompleteReason::LaterPageFailed,
            format!("history is INCOMPLETE: {}", error.message),
        );
        r.finish(cx);
    }
    /// A page that was never sent fails strictly until rows are accepted; after
    /// that it ends the read `laterPageFailed`, as a failed later response does.
    pub(crate) fn history_sign_failed(
        &self,
        cx: &mut Cx<'_, Pending>,
        r: Request,
        error: safe_cex_engine::VenueError,
    ) {
        if r.accepted == 0 || r.is_lookup() || (self.options.eea && r.instrument.is_none()) {
            let _ = cx.fail_context(r.root(), error);
            return;
        }
        self.history_failed(cx, r, error);
    }
    pub(crate) fn retire_history(&mut self, owner: Owner) {
        self.history
            .delayed
            .retain(|(_, read)| read.root().owner() != owner);
    }
    fn history_leg(&self, cx: &mut Cx<'_, Pending>, read: &Request) -> Option<HistoryLeg> {
        let leg = if let Some(root) = &read.selected {
            root.leg(
                cx,
                ReadLegPolicy {
                    timeout_ms: LEG_TIMEOUT_MS as u32,
                    pacing: None,
                },
            )
            .map(HistoryLeg::Signed)
        } else {
            cx.http_leg_context(
                read.root(),
                Policy {
                    operation: Operation::Read,
                    credential: None,
                    timeout_ms: LEG_TIMEOUT_MS as u32,
                    pacing: None,
                    retry: RetryPolicy::Never,
                },
            )
            .map(HistoryLeg::Public)
        };
        match leg {
            Ok(leg) => Some(leg),
            Err(error) => {
                let _ = cx.fail_context(read.root(), error.read_venue_error());
                None
            }
        }
    }
    fn send_history(
        &self,
        cx: &mut Cx<'_, Pending>,
        mut read: Request,
        leg: HistoryLeg,
        path: &str,
        streamed: bool,
    ) {
        let url = format!("{}{path}", self.rest());
        let public = matches!(&leg, HistoryLeg::Public(_));
        let sent = match leg {
            HistoryLeg::Signed(leg) => {
                let testnet = self.options.testnet;
                leg.queue(
                    cx,
                    ReadRequest {
                        method: Method::Get,
                        url,
                        body: None,
                        stream: streamed.then_some(ArrayAt::EnvelopeField("data")),
                    },
                    |identity| {
                        Box::new(sign::Http::new(Some(identity.clone()), path.into()).demo(testnet))
                    },
                    |leg| {
                        read.leg = Some(HistoryLeg::Signed(leg));
                        Pending::History(Box::new(read))
                    },
                )
            }
            HistoryLeg::Public(leg) => {
                read.leg = Some(HistoryLeg::Public(leg.clone()));
                if self.options.testnet {
                    cx.request_managed_with_headers(
                        leg,
                        None,
                        Method::Get,
                        url,
                        sign::DEMO_HEADERS,
                        None,
                        Pending::History(Box::new(read)),
                    )
                } else {
                    cx.request_managed(
                        leg,
                        None,
                        Method::Get,
                        url,
                        None,
                        Pending::History(Box::new(read)),
                    )
                }
            }
        };
        match sent {
            Ok(id) if streamed && public => cx.stream_response(id, ArrayAt::EnvelopeField("data")),
            Ok(_) => {}
            Err((Pending::History(read), error)) => {
                self.history_sign_failed(cx, *read, error.read_venue_error())
            }
            Err(_) => unreachable!("history submission retains its pending"),
        }
    }

    pub(crate) fn history_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) -> bool {
        let Some(index) = self.history.delayed.iter().position(|(id, _)| *id == timer) else {
            return false;
        };
        let (_, read) = self.history.delayed.swap_remove(index);
        self.history_request(cx, read);
        true
    }
}
