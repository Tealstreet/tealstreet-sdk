//! Bounded rare reads; documented g-futures history uses textual enums, unlike
//! the numeric execution endpoint whose side enum remains unverified.
use crate::{Pending, PhemexPerpetuals};
use safe_cex_engine::credential_selection::PrimaryReason;
use safe_cex_engine::history::{ReadCompletion, ReadHistoryRows};
use safe_cex_engine::model::{Order, OrderStatus, OrderType};
use safe_cex_engine::request_context::{Context, Operation, Owner, Policy, RetryPolicy};
use safe_cex_engine::selected_read::{
    LocalRefusal, ReadLeg, ReadLegPolicy, ReadRequest, ReadRole, ReadRoot, SelectedRead,
};
use safe_cex_engine::{CommandId, Cx, Method, Query, Response, TimerId, VenueError, json::ArrayAt};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

const MAX_ROWS: u32 = 200;
/// Pages of a window read with no limit; beyond them the rows are flagged incomplete.
const MAX_WINDOW_PAGES: u32 = 50;

#[derive(Default)]
pub struct State {
    pub(super) active: HashSet<CommandId>,
    pub(super) deferred: Vec<(TimerId, Deferred)>,
    owners: HashMap<CommandId, Owner>,
}

pub(super) enum Deferred {
    Signed(Box<Request>),
    PublicTrades(Box<crate::public_trades::Read>),
}

pub struct Request {
    root: ReadRoot,
    leg: Option<ReadLeg>,
    symbol: String,
    native_symbol: String,
    from: Option<f64>,
    to: Option<f64>,
    limit: usize,
    /// A window with no limit walks `offset` until a short page.
    open_window: bool,
    offset: usize,
    pages: u32,
    order_id: Option<String>,
    client_id: Option<String>,
    rows: Rows,
    seen: HashSet<String>,
    count: usize,
    invalid: bool,
}

impl Request {
    pub(crate) fn validate_delivery(
        &self,
        cx: &Cx<'_, Pending>,
    ) -> Result<(), safe_cex_engine::request_context::Error> {
        self.root.validate_delivery(
            cx,
            self.leg
                .as_ref()
                .ok_or(safe_cex_engine::request_context::Error::Revoked)?,
        )
    }
    fn is_public_trade(&self) -> bool {
        matches!(self.rows, Rows::Trades(_))
    }
    pub(crate) fn is_lookup(&self) -> bool {
        self.client_id.is_some()
    }
}

enum Kind {
    Fills,
    Orders,
    Trades,
    Lookup,
}

enum Rows {
    Fills(Box<ReadHistoryRows<Execution>>),
    Orders(Box<ReadHistoryRows<HistoricalOrder>>),
    Trades(Box<ReadHistoryRows<Trade>>),
    Lookup(Vec<LookupRow>),
}

struct LookupRow {
    order: Order,
    cumulative_filled: Option<f64>,
}

/// The venue answers `{"code":0,"data":{"rows":[...]}}`; a bare array also reads.
pub(crate) const HISTORY_ROWS: ArrayAt =
    ArrayAt::Envelope(&[&["data", "rows"], &["data", "list"], &["data"], &[]]);
/// The row array of a whole or stream-emptied history body.
pub(crate) fn history_rows(body: &str) -> Option<&str> {
    use serde_json::value::RawValue;
    #[derive(Deserialize)]
    struct Page<'a> {
        #[serde(default)]
        code: i64,
        #[serde(borrow)]
        data: &'a RawValue,
    }
    #[derive(Deserialize)]
    struct Rows<'a> {
        #[serde(borrow, default)]
        rows: Option<&'a RawValue>,
        #[serde(borrow, default)]
        list: Option<&'a RawValue>,
    }
    if body.trim_start().starts_with('[') {
        return Some(body);
    }
    let page = serde_json::from_str::<Page<'_>>(body)
        .ok()
        .filter(|p| p.code == 0)?;
    if page.data.get().trim_start().starts_with('[') {
        return Some(page.data.get());
    }
    let rows = serde_json::from_str::<Rows<'_>>(page.data.get()).ok()?;
    rows.rows.or(rows.list).map(RawValue::get)
}
fn encode_rows<T: Serialize>(rows: &[T]) -> Result<String, VenueError> {
    serde_json::to_string(rows).map_err(|error| VenueError::new(error.to_string()))
}

fn owned_rows<T: Serialize>(completion: ReadCompletion) -> Box<ReadHistoryRows<T>> {
    Box::new(ReadHistoryRows::new(completion, encode_rows))
}

fn finish_rows<T: Serialize, P>(
    mut owner: ReadHistoryRows<T>,
    cx: &mut Cx<'_, P>,
    leg: &Context,
    limit: usize,
    time: impl Fn(&T) -> f64,
) {
    // These endpoints have exactly one response. No rows are admitted before
    // its complete HTTP/envelope/row verdict, so a failure can never be partial.
    let Ok(mut page) = owner.admit(cx, leg) else {
        return;
    };
    page.accept_page();
    let _ = owner.finish_with(cx, Ok(()), |mut rows| {
        rows.sort_by(|a, b| time(b).total_cmp(&time(a)));
        rows.truncate(limit);
        encode_rows(&rows)
    });
}

fn accept_rows<T: Serialize, P>(
    owner: &mut ReadHistoryRows<T>,
    cx: &mut Cx<'_, P>,
    leg: &Context,
) -> bool {
    let Ok(mut page) = owner.admit(cx, leg) else {
        return false;
    };
    page.accept_page();
    true
}

/// The owner keeps its accepted rows and emits the incomplete marker for the error.
fn finish_partial<T: Serialize, P>(
    owner: ReadHistoryRows<T>,
    cx: &mut Cx<'_, P>,
    error: VenueError,
    time: impl Fn(&T) -> f64,
) {
    let _ = owner.finish_with(cx, Err(error), |mut rows| {
        rows.sort_by(|a, b| time(b).total_cmp(&time(a)));
        encode_rows(&rows)
    });
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Number<'a> {
    Text(&'a str),
    Value(f64),
}
impl Number<'_> {
    fn value(&self) -> Option<f64> {
        let value = match self {
            Self::Text(text) => text.parse().ok()?,
            Self::Value(value) => *value,
        };
        value.is_finite().then_some(value)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FillRow<'a> {
    #[serde(rename = "execID", alias = "execId")]
    id: &'a str,
    #[serde(rename = "orderID", alias = "orderId")]
    order_id: &'a str,
    symbol: &'a str,
    side: &'a str,
    trade_type: &'a str,
    transact_time_ns: u64,
    #[serde(borrow)]
    exec_price_rp: Number<'a>,
    #[serde(borrow)]
    exec_qty_rq: Number<'a>,
    #[serde(borrow)]
    exec_fee_rv: Number<'a>,
    currency: &'a str,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OrderRow<'a> {
    #[serde(alias = "orderID")]
    order_id: &'a str,
    symbol: &'a str,
    side: &'a str,
    ord_type: &'a str,
    ord_status: &'a str,
    action_time_ns: u64,
    transact_time_ns: u64,
    #[serde(borrow)]
    price_rp: Number<'a>,
    #[serde(borrow)]
    order_qty_rq: Number<'a>,
    #[serde(borrow)]
    cum_qty_rq: Number<'a>,
    reduce_only: bool,
    #[serde(default)]
    stop_direction: &'a str,
    #[serde(default)]
    peg_price_type: &'a str,
    #[serde(default)]
    close_on_trigger: bool,
    #[serde(default, borrow)]
    stop_px_rp: Option<Number<'a>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Execution {
    id: String,
    timestamp: f64,
    symbol: String,
    order_id: String,
    price: f64,
    qty: f64,
    side: &'static str,
    commission: f64,
    commission_asset: String,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HistoricalOrder {
    id: String,
    symbol: String,
    side: &'static str,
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
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Trade {
    id: String,
    symbol: String,
    price: f64,
    qty: f64,
    quote_qty: f64,
    pub(super) timestamp: f64,
    side: &'static str,
}

fn side(value: &str) -> Option<&'static str> {
    match value {
        "Buy" => Some("buy"),
        "Sell" => Some("sell"),
        _ => None,
    }
}
fn bounds(from: Option<f64>, to: Option<f64>) -> bool {
    [from, to]
        .into_iter()
        .flatten()
        .all(|v| v.is_finite() && v >= 0.0 && v.fract() == 0.0 && v <= 9_007_199_254_740_991.0)
        && !matches!((from, to), (Some(a), Some(b)) if a > b)
}
fn within(request: &Request, timestamp: f64) -> bool {
    request.from.is_none_or(|from| timestamp >= from) && request.to.is_none_or(|to| timestamp <= to)
}
fn milliseconds(ns: u64) -> f64 {
    // Divide before conversion so large nanosecond integers never round across
    // a millisecond or second boundary.
    (ns / 1_000_000) as f64
}

impl PhemexPerpetuals {
    pub(super) fn history_symbol(&self, cx: &Cx<'_, Pending>, symbol: &str) -> Option<String> {
        if let Some(market) = cx.store.market(symbol) {
            return Some(market.symbol.clone());
        }
        let mut matches = cx.store.markets().iter().filter(|market| {
            market.symbol.eq_ignore_ascii_case(symbol)
                || market.id.eq_ignore_ascii_case(symbol)
                || self
                    .native_symbol(&market.symbol)
                    .eq_ignore_ascii_case(symbol)
        });
        let market = matches.next()?;
        // An alias must identify one listed contract, never a guessed settlement product.
        matches.next().is_none().then(|| market.symbol.clone())
    }

    pub(super) fn history_symbol_error() -> VenueError {
        VenueError::new(
            "Phemex history requires a known symbol; select a listed USDT/USDC perpetual market",
        )
        .kind(safe_cex_engine::ErrorKind::InvalidInput)
        .venue_code("unknown-symbol")
    }

    /// Every slot holds a read: nothing was sent, and the caller backs off and asks again
    /// (TEALSTREET-NEXT-FCS). Ingestion piled reads up here behind a stalled page.
    pub(crate) fn busy(text: &str) -> VenueError {
        VenueError::new(text)
            .kind(safe_cex_engine::ErrorKind::RateLimited)
            .outcome(safe_cex_engine::Outcome::NotSent)
    }

    pub(crate) fn finish_local_history(cx: &mut Cx<'_, Pending>, result: Result<&str, &str>) {
        Self::finish_local_history_result(cx, result.map_err(VenueError::new));
    }

    pub(crate) fn finish_local_history_result(
        cx: &mut Cx<'_, Pending>,
        result: Result<&str, VenueError>,
    ) {
        let Ok(context) = cx.admit_http_command(Policy {
            operation: Operation::Read,
            credential: None,
            timeout_ms: 20_000,
            pacing: None,
            retry: RetryPolicy::Never,
        }) else {
            return;
        };
        match result {
            Ok(data) => {
                let _ = cx.done_context(&context, data.into());
            }
            Err(error) => {
                let _ = cx.fail_context(&context, error);
            }
        }
    }
    pub(crate) fn history_query(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        query: Query,
    ) {
        if matches!(query, Query::Income { .. }) {
            self.income_query(cx, command, query);
            return;
        }
        if self.credentials.is_none()
            && self.read_credentials.is_none()
            && let Query::PublicTrades { symbol, limit } = query
        {
            self.fetch_public_trades(cx, command, symbol, limit);
            return;
        }
        let mut client_id = None;
        let (symbol, from, to, limit, order_id, kind) = match query {
            Query::OrderByClientId {
                symbol,
                client_order_id,
            } => {
                if !crate::trading::valid_client(&client_order_id) {
                    Self::finish_local_history(cx, Err("Invalid Phemex client order ID"));
                    return;
                }
                let Some(symbol) = self.history_symbol(cx, &symbol) else {
                    Self::finish_local_history(cx, Ok(r#"{"found":false,"definitive":false}"#));
                    return;
                };
                client_id = Some(client_order_id);
                (Some(symbol), None, None, Some(1), None, Kind::Lookup)
            }
            Query::Fills {
                symbol,
                order_id,
                from_ms,
                to_ms,
                limit,
            } => (symbol, from_ms, to_ms, limit, order_id, Kind::Fills),
            Query::OrderHistory {
                symbol,
                from_ms,
                to_ms,
                limit,
            } => (symbol, from_ms, to_ms, limit, None, Kind::Orders),
            Query::PublicTrades { symbol, limit } => {
                (Some(symbol), None, None, limit, None, Kind::Trades)
            }
            Query::Income { .. } => unreachable!(),
        };
        if (self.options.public_data_only || self.credentials.is_none())
            && !matches!(kind, Kind::Trades)
        {
            Self::finish_local_history(cx, Err("Phemex private history requires credentials"));
            return;
        }
        let Some(symbol) = symbol
            .as_deref()
            .and_then(|symbol| self.history_symbol(cx, symbol))
        else {
            Self::finish_local_history_result(cx, Err(Self::history_symbol_error()));
            return;
        };
        if !bounds(from, to) {
            Self::finish_local_history(cx, Err("Invalid Phemex history time range"));
            return;
        }
        if self.history.active.len() >= 16 || self.history.active.contains(&command) {
            let busy = Self::busy("Too many active Phemex history queries");
            Self::finish_local_history_result(cx, Err(busy));
            return;
        }
        let native_symbol = self.native_symbol(&symbol).to_owned();
        if !native_symbol
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            Self::finish_local_history(cx, Err("Unsupported Phemex native history symbol"));
            return;
        }
        let role = if matches!(kind, Kind::Lookup) {
            ReadRole::Primary {
                reason: PrimaryReason::ClientOrderLookup,
                scope: None,
            }
        } else {
            ReadRole::Read { scope: None }
        };
        let slots = if matches!(kind, Kind::Trades) {
            &self.public_read_slots
        } else {
            &self.read_slots
        };
        let Ok(root) = SelectedRead::command_root(
            cx,
            SelectedRead::select(slots, role),
            LocalRefusal {
                diagnostic: None,
                error: VenueError::new("Phemex private history requires credentials"),
            },
        ) else {
            return;
        };
        let completion = match ReadCompletion::from_context(cx, command, root.context().clone()) {
            Ok(completion) => completion,
            Err(error) => {
                let _ = cx.fail_context(root.context(), error.read_venue_error());
                return;
            }
        };
        let rows = match kind {
            Kind::Fills => Rows::Fills(owned_rows(completion)),
            Kind::Orders => Rows::Orders(owned_rows(completion)),
            Kind::Trades => Rows::Trades(owned_rows(completion)),
            Kind::Lookup => Rows::Lookup(Vec::new()),
        };
        self.history.owners.insert(command, root.context().owner());
        self.history.active.insert(command);
        let open_window =
            limit.is_none() && from.is_some() && matches!(kind, Kind::Fills | Kind::Orders);
        let limit = if open_window {
            MAX_ROWS as usize
        } else {
            limit.unwrap_or(100).clamp(1, MAX_ROWS) as usize
        };
        let request = Request {
            root,
            leg: None,
            symbol,
            native_symbol,
            from,
            to,
            limit,
            open_window,
            offset: 0,
            pages: 1,
            order_id,
            client_id,
            rows,
            seen: HashSet::new(),
            count: 0,
            invalid: false,
        };
        self.history_send(cx, request);
    }

    fn history_send(&mut self, cx: &mut Cx<'_, Pending>, mut request: Request) {
        if cx
            .validate_read_root_context(request.root.context())
            .is_err()
        {
            return;
        }
        if cx.now < self.paused_until {
            let timer = cx.set_timer(self.paused_until - cx.now);
            self.history
                .deferred
                .push((timer, Deferred::Signed(Box::new(request))));
            return;
        }
        let (path, at) = match request.rows {
            Rows::Lookup(_) => ("/api-data/g-futures/orders/by-order-id", HISTORY_ROWS),
            Rows::Fills(_) => ("/api-data/g-futures/trades", HISTORY_ROWS),
            Rows::Orders(_) => ("/api-data/g-futures/orders", HISTORY_ROWS),
            Rows::Trades(_) => ("/md/v2/trade", ArrayAt::Path(&["result", "trades_p"])),
        };
        let native_symbol = &request.native_symbol;
        let mut query = format!("symbol={native_symbol}");
        let from = request.from;
        let to = request.to;
        let limit = request.limit;
        if let Some(client_id) = &request.client_id {
            query.push_str("&clOrdID=");
            query.push_str(&crate::trading::encode(client_id));
        } else if !request.is_public_trade() {
            if let Some(from) = from {
                query.push_str(&format!("&start={from:.0}"));
            }
            if let Some(to) = to {
                query.push_str(&format!("&end={to:.0}"));
            }
            let offset = request.offset;
            query.push_str(&format!("&offset={offset}&limit={limit}"));
        }
        let leg = match request.root.leg(
            cx,
            ReadLegPolicy {
                timeout_ms: 20_000,
                pacing: None,
            },
        ) {
            Ok(leg) => leg,
            Err(error) => {
                self.history_failed(cx, request, error.read_venue_error());
                return;
            }
        };
        let testnet = self.options.testnet;
        let url = format!("{}{path}?{query}", self.rest());
        if let Err((Pending::History(request), error)) = leg.queue(
            cx,
            ReadRequest {
                method: Method::Get,
                url,
                body: None,
                stream: Some(at),
            },
            |identity| {
                Box::new(crate::dispatch_signing::Http::new(
                    identity.clone(),
                    testnet,
                    Method::Get,
                    path.into(),
                    query,
                    None,
                ))
            },
            |leg| {
                request.leg = Some(leg);
                Pending::History(request)
            },
        ) {
            self.history_failed(cx, request, error.read_venue_error());
        }
    }

    pub(crate) fn history_item(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: &mut Request,
        item: &str,
    ) {
        if request.invalid || request.validate_delivery(cx).is_err() {
            return;
        }
        request.count += 1;
        // The public trade endpoint has no requested size. Bound its documented
        // recent snapshot too; refuse oversized pages instead of retaining them.
        let cap = if request.is_public_trade() {
            1_000
        } else {
            MAX_ROWS as usize
        };
        if request.count > cap {
            request.invalid = true;
            return;
        }
        if decode(cx, request, item).is_none() {
            request.invalid = true;
        }
    }

    pub(crate) fn history_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        mut request: Request,
        response: Response<'_>,
    ) {
        if request.validate_delivery(cx).is_err() {
            return;
        }
        if !(200..300).contains(&response.status) {
            self.history_failed(
                cx,
                request,
                format!("Phemex history HTTP {}", response.status),
            );
            return;
        }
        // Direct/native hosts can deliver the full body instead of chunks.
        let parsed = if request.is_public_trade() {
            #[derive(Deserialize)]
            struct Envelope<'a> {
                #[serde(borrow)]
                result: Recent<'a>,
                error: Option<&'a serde_json::value::RawValue>,
            }
            #[derive(Deserialize)]
            struct Recent<'a> {
                symbol: &'a str,
                #[serde(borrow)]
                trades_p: &'a serde_json::value::RawValue,
            }
            serde_json::from_str::<Envelope<'_>>(response.body)
                .ok()
                .filter(|body| body.error.is_none() && body.result.symbol == request.native_symbol)
                .is_some_and(|body| {
                    safe_cex_engine::json::each::<&serde_json::value::RawValue>(
                        body.result.trades_p.get(),
                        |row| self.history_item(cx, &mut request, row.get()),
                    )
                    .is_ok()
                })
        } else {
            history_rows(response.body).is_some_and(|rows| {
                safe_cex_engine::json::each::<&serde_json::value::RawValue>(rows, |row| {
                    self.history_item(cx, &mut request, row.get())
                })
                .is_ok()
            })
        };
        if !parsed || request.invalid {
            self.history_failed(
                cx,
                request,
                "Malformed or oversized Phemex history response",
            );
            return;
        }
        if request.open_window && request.count >= MAX_ROWS as usize {
            let leg = request.leg.take().expect("delivered page has a leg");
            let accepted = match &mut request.rows {
                Rows::Fills(owner) => accept_rows(owner, cx, leg.context()),
                Rows::Orders(owner) => accept_rows(owner, cx, leg.context()),
                _ => false,
            };
            let _ = cx.finish_http_context(leg.context());
            if !accepted {
                return;
            }
            if request.pages < MAX_WINDOW_PAGES {
                request.pages += 1;
                request.offset += request.count;
                request.count = 0;
                self.history_send(cx, request);
                return;
            }
            self.retire_history(request.root.context().owner());
            let budget = || VenueError::new("Phemex history page budget reached");
            match request.rows {
                Rows::Fills(owner) => finish_partial(*owner, cx, budget(), |row| row.timestamp),
                Rows::Orders(owner) => finish_partial(*owner, cx, budget(), |row| row.created_time),
                _ => {}
            }
            return;
        }
        self.retire_history(request.root.context().owner());
        let output_limit = if request.open_window {
            usize::MAX
        } else {
            request.limit
        };
        match request.rows {
            Rows::Lookup(rows) => {
                #[derive(Serialize)]
                #[serde(rename_all = "camelCase")]
                struct Lookup<'a> {
                    found: bool,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    order: Option<&'a Order>,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    definitive: Option<bool>,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    cumulative_filled: Option<f64>,
                }
                let result = serde_json::to_string(&Lookup {
                    found: !rows.is_empty(),
                    order: rows.first().map(|row| &row.order),
                    // Neither an empty search nor a refusal row is absence (TEAL-43).
                    definitive: rows.is_empty().then_some(false),
                    cumulative_filled: rows.first().and_then(|row| row.cumulative_filled),
                });
                match result.map_err(|error| error.to_string()) {
                    Ok(data) => {
                        let _ = cx.done_context(request.root.context(), data);
                    }
                    Err(error) => {
                        let _ = cx.fail_context(request.root.context(), error);
                    }
                };
            }
            Rows::Fills(owner) => finish_rows(
                *owner,
                cx,
                request.leg.as_ref().unwrap().context(),
                output_limit,
                |row| row.timestamp,
            ),
            Rows::Orders(owner) => finish_rows(
                *owner,
                cx,
                request.leg.as_ref().unwrap().context(),
                output_limit,
                |row| row.created_time,
            ),
            Rows::Trades(owner) => finish_rows(
                *owner,
                cx,
                request.leg.as_ref().unwrap().context(),
                request.limit,
                |row| row.timestamp,
            ),
        }
    }

    pub(crate) fn history_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        error: impl Into<VenueError>,
    ) {
        let mut error = error.into();
        if !request.is_lookup() && error.kind.is_none() {
            error.kind = Some(safe_cex_engine::ErrorKind::Internal);
        }
        if let Some(leg) = request.leg {
            let _ = cx.finish_http_context(leg.context());
        }
        if cx
            .validate_read_root_context(request.root.context())
            .is_ok()
        {
            self.retire_history(request.root.context().owner());
            let _ = cx.fail_context(request.root.context(), error);
        }
    }
    pub(crate) fn retire_history(&mut self, owner: Owner) {
        self.history
            .deferred
            .retain(|(_, deferred)| match deferred {
                Deferred::Signed(read) => read.root.context().owner() != owner,
                Deferred::PublicTrades(_) => true,
            });
        let commands: Vec<_> = self
            .history
            .owners
            .iter()
            .filter_map(|(id, current)| (*current == owner).then_some(*id))
            .collect();
        for id in commands {
            self.history.owners.remove(&id);
            self.history.active.remove(&id);
        }
    }
    pub(crate) fn history_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) -> bool {
        let Some(index) = self
            .history
            .deferred
            .iter()
            .position(|(id, _)| *id == timer)
        else {
            return false;
        };
        let (_, deferred) = self.history.deferred.swap_remove(index);
        match deferred {
            Deferred::Signed(request) => self.history_send(cx, *request),
            Deferred::PublicTrades(read) => self.send_public_trades(cx, read),
        }
        true
    }
}

fn decode(cx: &Cx<'_, Pending>, request: &mut Request, text: &str) -> Option<()> {
    match request.rows {
        Rows::Lookup(_) => {
            let row: crate::account_wire::OrderRow<'_> = serde_json::from_str(text).ok()?;
            if row.symbol != request.native_symbol
                || Some(row.client_order_id.as_ref()) != request.client_id.as_deref()
                || request.count > 1
                || row.version() == 0
            {
                return None;
            }
            let mut orders = row.orders(milliseconds(row.version()))?;
            let order = orders.remove(0);
            // An unfilled refused, expired or cancelled row is no evidence of placement.
            let status = row.status.to_ascii_lowercase();
            let unplaced = order.filled == 0.0
                && matches!(
                    status.as_str(),
                    "rejected" | "expired" | "canceled" | "cancelled" | "deactivated"
                );
            if !unplaced && let Rows::Lookup(rows) = &mut request.rows {
                let cumulative_filled = row.cumulative().filter(|filled| {
                    filled.is_finite()
                        && *filled >= 0.
                        && (order.status != OrderStatus::Closed || *filled > 0.)
                });
                rows.push(LookupRow {
                    order,
                    cumulative_filled,
                });
            }
        }
        Rows::Fills(_) => {
            let row: FillRow<'_> = serde_json::from_str(text).ok()?;
            if row.trade_type != "Trade" {
                return Some(());
            }
            if row.id.is_empty()
                || row.order_id.is_empty()
                || row.currency.is_empty()
                || row.transact_time_ns == 0
            {
                return None;
            }
            let side = side(row.side)?;
            let price = row.exec_price_rp.value().filter(|v| *v > 0.0)?;
            let qty = row.exec_qty_rq.value().filter(|v| *v > 0.0)?;
            let fee = row.exec_fee_rv.value()?;
            let timestamp = milliseconds(row.transact_time_ns);
            if row.symbol != request.native_symbol
                || !within(request, timestamp)
                || request
                    .order_id
                    .as_deref()
                    .is_some_and(|id| id != row.order_id)
            {
                return Some(());
            }
            if !request.seen.insert(row.id.into()) {
                return Some(());
            }
            if let Rows::Fills(rows) = &mut request.rows {
                rows.admit(cx, request.leg.as_ref()?.context())
                    .ok()?
                    .stage(Execution {
                        id: row.id.into(),
                        timestamp: (row.transact_time_ns / 1_000_000_000) as f64,
                        symbol: request.symbol.clone(),
                        order_id: row.order_id.into(),
                        price,
                        qty,
                        side,
                        commission: fee.abs(),
                        commission_asset: row.currency.into(),
                    });
            }
        }
        Rows::Orders(_) => {
            let row: OrderRow<'_> = serde_json::from_str(text).ok()?;
            let side = side(row.side)?;
            let status = match row.ord_status {
                "New" | "Untriggered" | "PartiallyFilled" => return Some(()),
                "Filled" | "Triggered" => OrderStatus::Closed,
                "Canceled" | "Rejected" | "Deactivated" => OrderStatus::Canceled,
                _ => return None,
            };
            let conditional = matches!(
                row.ord_type,
                "Stop" | "StopLimit" | "MarketIfTouched" | "LimitIfTouched"
            );
            // Mainnet rows of this endpoint carry no `stopPxRp`; a present one must be
            // finite, and positive on a conditional (plain orders may send "0").
            let trigger = match row.stop_px_rp.as_ref() {
                Some(value) => value
                    .value()
                    .filter(|v| v.is_finite() && *v >= 0.0 && !(conditional && *v == 0.0))?,
                None => 0.0,
            };
            let amount = row.order_qty_rq.value().filter(|v| *v >= 0.0)?;
            // A qty-0 conditional closes the whole position (an entry's attached SL/TP).
            let reduce_only =
                row.reduce_only || row.close_on_trigger || conditional && amount == 0.0;
            let mut kind = match row.ord_type {
                "Limit" => OrderType::Limit,
                // Venue-initiated closes (liquidation, deleverage) have no order type.
                "Market" | "UNSPECIFIED" => OrderType::Market,
                _ if conditional && reduce_only => match (row.stop_direction, side) {
                    ("Rising", "sell") | ("Falling", "buy") => OrderType::TakeProfit,
                    ("Falling", "sell") | ("Rising", "buy") => OrderType::StopLoss,
                    // Refused rows report no direction; any other value still fails closed.
                    ("UNSPECIFIED", _) => OrderType::Conditional,
                    _ => return None,
                },
                _ if conditional => OrderType::Conditional,
                _ => return None,
            };
            if row.peg_price_type == "TrailingStopPeg" {
                kind = OrderType::TrailingStopLoss;
            } else if !matches!(row.peg_price_type, "" | "UNSPECIFIED") {
                return None;
            }
            let price = row.price_rp.value().filter(|v| *v >= 0.0)?;
            let filled = row
                .cum_qty_rq
                .value()
                .filter(|v| *v >= 0.0 && (amount == 0.0 || *v <= amount))?;
            if row.order_id.is_empty() || row.action_time_ns == 0 || row.transact_time_ns == 0 {
                return None;
            }
            let timestamp = milliseconds(row.action_time_ns);
            if row.symbol != request.native_symbol
                || !within(request, timestamp)
                || !request.seen.insert(row.order_id.into())
            {
                return Some(());
            }
            if let Rows::Orders(rows) = &mut request.rows {
                rows.admit(cx, request.leg.as_ref()?.context())
                    .ok()?
                    .stage(HistoricalOrder {
                        id: row.order_id.into(),
                        symbol: request.symbol.clone(),
                        side,
                        kind,
                        status,
                        price: if trigger > 0.0 { trigger } else { price },
                        amount,
                        filled,
                        reduce_only,
                        created_time: timestamp,
                        updated_time: milliseconds(row.transact_time_ns),
                    });
            }
        }
        Rows::Trades(_) => {
            let row = decode_public_trade(text, &request.symbol, request.count - 1)?;
            if let Rows::Trades(rows) = &mut request.rows {
                rows.admit(cx, request.leg.as_ref()?.context())
                    .ok()?
                    .stage(row);
            }
        }
    }
    Some(())
}

pub(super) fn decode_public_trade(text: &str, symbol: &str, index: usize) -> Option<Trade> {
    let (time, raw_side, price, qty): (u64, &str, Number<'_>, Number<'_>) =
        serde_json::from_str(text).ok()?;
    let side = side(raw_side)?;
    let price = price.value().filter(|v| *v > 0.0)?;
    let qty = qty.value().filter(|v| *v > 0.0)?;
    if time == 0 || !(price * qty).is_finite() {
        return None;
    }
    // The API has no execution ID; equal tuples can be distinct trades.
    Some(Trade {
        id: format!("{time}:{index}"),
        symbol: symbol.into(),
        price,
        qty,
        quote_qty: price * qty,
        timestamp: milliseconds(time),
        side,
    })
}
