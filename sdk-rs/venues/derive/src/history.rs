//! History reads: fills from `private/get_trade_history`, terminal orders from
//! `private/get_order_history`, and income from trades (realized PnL and fees)
//! followed by `private/get_funding_history`. Pages count from 1 under a window
//! end fixed at the first page, so rows landing mid-walk never shift a page; the
//! venue answers a page past `num_pages` with the last page, so the walk stops there.
use crate::account::{RpcError, WireOrder, rpc_error};
use crate::venue::{Derive, Pending};
use safe_cex_engine::de::Number as N;
use safe_cex_engine::history::{ReadCompletion, ReadCursorHistory};
use safe_cex_engine::json::ArrayAt;
use safe_cex_engine::paging::{CursorPage, CursorStep, CursorWalk};
use safe_cex_engine::request_context::Context;
use safe_cex_engine::selected_read::{
    LocalRefusal, ReadLeg, ReadLegPolicy, ReadRequest, ReadRoot, SelectedRead,
};
use safe_cex_engine::text::JoinWith;
use safe_cex_engine::{CommandId, Cx, Method, Query, Response, VenueError};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// The venue's largest page.
const PAGE_SIZE: u32 = 1000;
/// Pages per stage before the walk reports itself incomplete.
const PAGE_CAP: u32 = 200;
/// A bounded read without a window returns this many rows by default.
const DEFAULT_LIMIT: usize = 1000;

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Fills,
    Orders,
    IncomeTrades,
    Funding,
}
pub struct Request {
    root: ReadRoot,
    leg: Option<ReadLeg>,
    kind: Kind,
    subaccount: u64,
    instrument: Option<String>,
    order_id: Option<String>,
    income_kind: Option<String>,
    from: Option<u64>,
    to: u64,
    limit: usize,
    /// Rows the earlier stages kept; each stage's limit counts only its own rows.
    stage_start: usize,
    page: u32,
    rows: usize,
    fresh: usize,
    invalid: bool,
    seen: HashSet<String>,
    history: Box<ReadCursorHistory<Row>>,
}
struct Row {
    time: f64,
    id: String,
    json: String,
}

#[derive(Serialize)]
struct Body<'a> {
    subaccount_id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    instrument_name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    order_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    from_timestamp: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    to_timestamp: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    start_timestamp: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    end_timestamp: Option<u64>,
    page: u32,
    page_size: u32,
}
#[derive(Deserialize)]
struct Envelope {
    #[serde(default)]
    result: Option<PageResult>,
    #[serde(default)]
    error: Option<RpcError>,
}
/// Trade and order pages name their subaccount; funding pages carry it on each event instead.
#[derive(Deserialize)]
struct PageResult {
    #[serde(default)]
    subaccount_id: Option<u64>,
    pagination: Pagination,
}
#[derive(Deserialize)]
struct Pagination {
    num_pages: u32,
}
#[derive(Deserialize)]
struct Trade<'a> {
    trade_id: &'a str,
    order_id: &'a str,
    instrument_name: &'a str,
    direction: &'a str,
    trade_price: N,
    trade_amount: N,
    trade_fee: N,
    realized_pnl_excl_fees: N,
    liquidity_role: &'a str,
    timestamp: u64,
}
#[derive(Deserialize)]
struct HistoryOrder {
    #[serde(flatten)]
    order: WireOrder,
    average_price: N,
    creation_timestamp: u64,
    order_fee: N,
}
#[derive(Deserialize)]
struct Funding<'a> {
    batch_uuid: &'a str,
    batch_status: BatchStatus,
    instrument_name: &'a str,
    funding: N,
    subaccount_id: u64,
    timestamp: u64,
}
/// A funding event's batch lifecycle; only a `Settled` batch has paid or charged the account.
#[derive(Deserialize, PartialEq)]
enum BatchStatus {
    Batching,
    Executing,
    Da,
    Proving,
    Settling,
    Settled,
    BatchingError,
    ExecutingError,
    DaError,
    ProvingError,
    SettlingError,
    SettledError,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Execution<'a> {
    id: &'a str,
    timestamp: f64,
    symbol: &'a str,
    order_id: &'a str,
    price: f64,
    qty: f64,
    side: &'static str,
    commission: f64,
    commission_asset: &'static str,
    realized_pnl: f64,
    maker: bool,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HistoricalOrder<'a> {
    id: &'a str,
    symbol: &'a str,
    side: safe_cex_engine::model::OrderSide,
    #[serde(rename = "type")]
    kind: safe_cex_engine::model::OrderType,
    status: safe_cex_engine::model::OrderStatus,
    price: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    average_price: Option<f64>,
    amount: f64,
    filled: f64,
    created_time: u64,
    updated_time: f64,
    fees: f64,
    fee_asset: &'static str,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Income<'a> {
    symbol: &'a str,
    income_type: &'static str,
    income: f64,
    asset: &'static str,
    timestamp: u64,
    tran_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    trade_id: Option<&'a str>,
    category: &'static str,
}

fn encode(rows: &[Row]) -> Result<String, VenueError> {
    Ok(format!(
        "[{}]",
        rows.iter()
            .map(|r| r.json.as_str())
            .collect::<Vec<_>>()
            .join_with(",")
    ))
}

impl Request {
    fn include(&self, kind: &str) -> bool {
        self.income_kind.as_deref().is_none_or(|v| v == kind)
    }
    fn wants_trades(&self) -> bool {
        self.include("REALIZED_PNL") || self.include("COMMISSION") || self.include("REBATE")
    }
    fn within(&self, time: u64) -> bool {
        self.from.is_none_or(|from| time >= from) && time <= self.to
    }
    fn method(&self) -> &'static str {
        match self.kind {
            Kind::Fills | Kind::IncomeTrades => "get_trade_history",
            Kind::Orders => "get_order_history",
            Kind::Funding => "get_funding_history",
        }
    }
    fn stream(&self) -> ArrayAt {
        match self.kind {
            Kind::Fills | Kind::IncomeTrades => ArrayAt::Path(&["result", "trades"]),
            Kind::Orders => ArrayAt::Path(&["result", "orders"]),
            Kind::Funding => ArrayAt::Path(&["result", "events"]),
        }
    }
    fn body(&self) -> String {
        let funding = self.kind == Kind::Funding;
        serde_json::to_string(&Body {
            subaccount_id: self.subaccount,
            instrument_name: (self.kind != Kind::Orders)
                .then_some(self.instrument.as_deref())
                .flatten(),
            order_id: (self.kind == Kind::Fills)
                .then_some(self.order_id.as_deref())
                .flatten(),
            from_timestamp: self.from.filter(|_| !funding),
            to_timestamp: (!funding).then_some(self.to),
            start_timestamp: self.from.filter(|_| funding),
            end_timestamp: funding.then_some(self.to),
            page: self.page,
            page_size: PAGE_SIZE,
        })
        .expect("history body")
    }
    pub(crate) fn root(&self) -> &Context {
        self.root.context()
    }
    pub(crate) fn delivered(&self, cx: &Cx<'_, Pending>) -> bool {
        self.leg
            .as_ref()
            .is_some_and(|leg| self.root.validate_delivery(cx, leg).is_ok())
    }
    fn retire_leg(&mut self, cx: &mut Cx<'_, Pending>) {
        if let Some(leg) = self.leg.take() {
            let _ = cx.finish_http_context(leg.context());
        }
    }
    /// Counts one native row and stages what it yields the first time it is seen.
    fn push(
        &mut self,
        cx: &Cx<'_, Pending>,
        identity: String,
        rows: impl IntoIterator<Item = Row>,
    ) {
        self.rows += 1;
        if !self.seen.insert(identity) {
            return;
        }
        self.fresh += 1;
        if let Some(leg) = &self.leg
            && let Ok(mut page) = self.history.admit(cx, leg.context())
        {
            for row in rows {
                page.stage(row);
            }
        }
    }
}

fn side_name(direction: &str) -> Option<&'static str> {
    match direction {
        "buy" => Some("buy"),
        "sell" => Some("sell"),
        _ => None,
    }
}

impl Derive {
    pub(crate) fn query(&mut self, cx: &mut Cx<'_, Pending>, command: CommandId, query: Query) {
        let (kind, symbol, order_id, income_kind, from, to, limit) = match query {
            Query::Fills {
                symbol,
                order_id,
                from_ms,
                to_ms,
                limit,
            } => (Kind::Fills, symbol, order_id, None, from_ms, to_ms, limit),
            Query::OrderHistory {
                symbol,
                from_ms,
                to_ms,
                limit,
            } => (Kind::Orders, symbol, None, None, from_ms, to_ms, limit),
            Query::Income {
                symbol,
                kind,
                from_ms,
                to_ms,
                limit,
            } => (
                Kind::IncomeTrades,
                symbol,
                None,
                kind,
                from_ms,
                to_ms,
                limit,
            ),
            Query::OrderByClientId { .. } | Query::PublicTrades { .. } => {
                cx.refuse_command(
                    safe_cex_engine::request_context::Operation::Read,
                    "Derive does not support this operation yet",
                );
                return;
            }
        };
        let Ok(root) = SelectedRead::command_root(
            cx,
            SelectedRead::select(
                &self.slots(),
                safe_cex_engine::selected_read::ReadRole::Read { scope: None },
            ),
            LocalRefusal {
                diagnostic: None,
                error: VenueError::new("Derive credentials are required"),
            },
        ) else {
            return;
        };
        let Some(subaccount) = self.account.subaccount.filter(|_| self.private()) else {
            let _ = cx.fail_context(root.context(), "Derive account is not loaded");
            return;
        };
        let instrument = match symbol.as_deref() {
            None => None,
            Some(symbol) => match cx.store.market(symbol) {
                Some(market) => Some(market.id.clone()),
                None => {
                    let _ = cx.fail_context(root.context(), "Unknown Derive market");
                    return;
                }
            },
        };
        let to = to.unwrap_or_else(|| cx.protocol_now());
        if [from, Some(to)]
            .into_iter()
            .flatten()
            .any(|n| !n.is_finite() || n < 0. || n > 9_007_199_254_740_991.)
            || from.is_some_and(|from| from > to)
            || limit == Some(0)
        {
            let _ = cx.fail_context(root.context(), "Invalid Derive history range or limit");
            return;
        }
        let completion = match ReadCompletion::from_context(cx, command, root.context().clone()) {
            Ok(completion) => completion,
            Err(error) => {
                let _ = cx.fail_context(root.context(), error.read_venue_error());
                return;
            }
        };
        let mut request = Request {
            root,
            leg: None,
            kind,
            subaccount,
            instrument,
            order_id,
            income_kind,
            from: from.map(|n| n.floor() as u64),
            to: to.floor() as u64,
            // A window with no limit walks to its start; no default may stop it.
            limit: match limit {
                Some(limit) => limit as usize,
                None if from.is_some() => usize::MAX,
                None => DEFAULT_LIMIT,
            },
            stage_start: 0,
            page: 1,
            rows: 0,
            fresh: 0,
            invalid: false,
            seen: HashSet::new(),
            history: Box::new(ReadCursorHistory::new(
                completion,
                CursorWalk::starting_at(PAGE_CAP, "1".into()).stall_on_no_new_rows(),
                |_| "INCOMPLETE: Derive history page cap reached".into(),
                encode,
            )),
        };
        if request.kind == Kind::IncomeTrades && !request.wants_trades() {
            if !request.include("FUNDING_FEE") {
                let _ = request.history.finish(cx, Ok(()));
                return;
            }
            request.kind = Kind::Funding;
        }
        self.history_request(cx, request);
    }

    fn history_request(&mut self, cx: &mut Cx<'_, Pending>, r: Request) {
        if cx.validate_read_root_context(r.root()).is_err() {
            return;
        }
        let leg = match r.root.leg(
            cx,
            ReadLegPolicy {
                timeout_ms: 20_000,
                pacing: None,
            },
        ) {
            Ok(leg) => leg,
            Err(error) => {
                self.history_reject(cx, r, error.read_venue_error());
                return;
            }
        };
        let url = format!("{}/private/{}", self.rest(), r.method());
        let body = r.body();
        let wallet = self.options.wallet.clone().unwrap_or_default();
        let stream = r.stream();
        if let Err((Pending::History(r), error)) = leg.queue(
            cx,
            ReadRequest {
                method: Method::Post,
                url: url.clone(),
                body: Some(body.clone()),
                stream: Some(stream),
            },
            |identity| {
                Box::new(crate::auth::Headers::new(
                    identity.clone(),
                    wallet,
                    url,
                    Some(body),
                ))
            },
            |leg| {
                Pending::History(Box::new(Request {
                    leg: Some(leg),
                    ..r
                }))
            },
        ) {
            self.history_reject(cx, *r, error.read_venue_error());
        }
    }

    pub(crate) fn history_item(&self, cx: &Cx<'_, Pending>, r: &mut Request, item: &str) {
        if !r.delivered(cx) {
            return;
        }
        let mapped = match r.kind {
            Kind::Fills | Kind::IncomeTrades => self.history_trade(cx, r, item),
            Kind::Orders => self.history_order(cx, r, item),
            Kind::Funding => self.history_funding(cx, r, item),
        };
        r.invalid |= mapped.is_none();
    }

    fn history_trade(&self, cx: &Cx<'_, Pending>, r: &mut Request, item: &str) -> Option<()> {
        let t: Trade<'_> = serde_json::from_str(item).ok()?;
        let side = side_name(t.direction)?;
        let in_range = r.within(t.timestamp);
        let Some(market) = cx
            .store
            .market_by_id(t.instrument_name)
            .filter(|market| market.is_read_only != Some(true))
        else {
            // This history path reports perp fills.
            r.push(cx, t.trade_id.into(), None);
            return Some(());
        };
        let symbol = market.symbol.as_str();
        if r.kind == Kind::Fills {
            let row = in_range.then(|| Row {
                time: t.timestamp as f64,
                id: t.trade_id.into(),
                json: serde_json::to_string(&Execution {
                    id: t.trade_id,
                    timestamp: (t.timestamp / 1000) as f64,
                    symbol,
                    order_id: t.order_id,
                    price: t.trade_price.0,
                    qty: t.trade_amount.0,
                    side,
                    commission: t.trade_fee.0,
                    commission_asset: "USDC",
                    realized_pnl: t.realized_pnl_excl_fees.0,
                    maker: t.liquidity_role == "maker",
                })
                .expect("execution"),
            });
            r.push(cx, t.trade_id.into(), row);
            return Some(());
        }
        let fee = t.trade_fee.0;
        let rows: Vec<Row> = [
            (
                "REALIZED_PNL",
                t.realized_pnl_excl_fees.0,
                "realized_pnl",
                "pnl",
            ),
            (
                if fee < 0. { "REBATE" } else { "COMMISSION" },
                -fee,
                if fee < 0. { "rebate" } else { "commission" },
                "fee",
            ),
        ]
        .into_iter()
        .filter(|(kind, value, ..)| in_range && *value != 0. && r.include(kind))
        .map(|(kind, value, category, suffix)| {
            let tran_id = format!("{}:{suffix}", t.trade_id);
            Row {
                time: t.timestamp as f64,
                id: tran_id.clone(),
                json: serde_json::to_string(&Income {
                    symbol,
                    income_type: kind,
                    income: value,
                    asset: "USDC",
                    timestamp: t.timestamp,
                    tran_id,
                    trade_id: Some(t.trade_id),
                    category,
                })
                .expect("income"),
            }
        })
        .collect();
        r.push(cx, t.trade_id.into(), rows);
        Some(())
    }

    fn history_order(&self, cx: &Cx<'_, Pending>, r: &mut Request, item: &str) -> Option<()> {
        let row: HistoryOrder = serde_json::from_str(item).ok()?;
        let id = row.order.order_id.clone();
        let wanted = r.within(row.creation_timestamp)
            && r.instrument
                .as_deref()
                .is_none_or(|i| i == row.order.instrument_name);
        let mapped = self.order_row(cx, &row.order);
        if mapped.is_none()
            && cx
                .store
                .market_by_id(&row.order.instrument_name)
                .is_some_and(|market| market.is_read_only != Some(true))
        {
            return None;
        }
        let staged = mapped.filter(|_| wanted).map(|order| Row {
            time: row.creation_timestamp as f64,
            id: order.id.clone(),
            json: serde_json::to_string(&HistoricalOrder {
                id: &order.id,
                symbol: &order.symbol,
                side: order.side,
                kind: order.kind,
                status: order.status,
                price: order.price,
                average_price: Some(row.average_price.0).filter(|p| *p > 0.),
                amount: order.amount,
                filled: order.filled,
                created_time: row.creation_timestamp,
                updated_time: order.last_update,
                fees: row.order_fee.0,
                fee_asset: "USDC",
            })
            .expect("historical order"),
        });
        r.push(cx, id, staged);
        Some(())
    }

    fn history_funding(&self, cx: &Cx<'_, Pending>, r: &mut Request, item: &str) -> Option<()> {
        let f: Funding<'_> = serde_json::from_str(item).ok()?;
        if f.subaccount_id != r.subaccount {
            return None;
        }
        let tran_id = format!("{}:{}:{}", f.batch_uuid, f.instrument_name, f.timestamp);
        let row = cx
            .store
            .market_by_id(f.instrument_name)
            .filter(|market| {
                market.is_read_only != Some(true)
                    && f.batch_status == BatchStatus::Settled
                    && r.within(f.timestamp)
                    && f.funding.0 != 0.
            })
            .map(|market| Row {
                time: f.timestamp as f64,
                id: tran_id.clone(),
                json: serde_json::to_string(&Income {
                    symbol: &market.symbol,
                    income_type: "FUNDING_FEE",
                    income: f.funding.0,
                    asset: "USDC",
                    timestamp: f.timestamp,
                    tran_id: tran_id.clone(),
                    trade_id: None,
                    category: "funding",
                })
                .expect("income"),
            });
        r.push(cx, tran_id, row);
        Some(())
    }

    pub(crate) fn history_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        mut r: Request,
        response: Response<'_>,
    ) {
        if !r.delivered(cx) {
            return;
        }
        let pages = match serde_json::from_str::<Envelope>(response.body) {
            Ok(Envelope {
                error: Some(error), ..
            }) => {
                let error = rpc_error(&error, "history read");
                self.history_reject(cx, r, error);
                return;
            }
            Ok(Envelope {
                result: Some(result),
                ..
            }) if (200..300).contains(&response.status)
                && (result.subaccount_id == Some(r.subaccount)
                    || r.kind == Kind::Funding && result.subaccount_id.is_none())
                && !r.invalid =>
            {
                result.pagination.num_pages
            }
            _ => {
                let error = VenueError::new(format!(
                    "Malformed Derive history page (HTTP {})",
                    response.status
                ));
                self.history_reject(cx, r, error);
                return;
            }
        };
        let more = r.page < pages;
        let staged = r.history.accepted_len() + r.history.staged_len();
        let Some(leg) = r.leg.as_ref() else {
            return;
        };
        let Ok(mut page) = r.history.admit(cx, leg.context()) else {
            return;
        };
        let step = page.advance(CursorPage {
            next: more.then(|| (r.page + 1).to_string()),
            rows: r.rows,
            fresh: r.fresh,
            want_more: staged - r.stage_start < r.limit,
        });
        r.retire_leg(cx);
        match step {
            CursorStep::More(_) => {
                r.page += 1;
                r.rows = 0;
                r.fresh = 0;
                self.history_request(cx, r);
                return;
            }
            CursorStep::Stalled(_) => {
                self.history_reject(
                    cx,
                    r,
                    VenueError::new("INCOMPLETE: Derive history stalled or reached its page cap"),
                );
                return;
            }
            CursorStep::Done => {}
        }
        if r.kind == Kind::IncomeTrades && r.include("FUNDING_FEE") {
            r.kind = Kind::Funding;
            r.stage_start = r.history.accepted_len();
            if !r.history.restart_stage() {
                self.history_reject(cx, r, VenueError::new("Derive history stage failed"));
                return;
            }
            r.page = 1;
            r.rows = 0;
            r.fresh = 0;
            r.seen.clear();
            self.history_request(cx, r);
            return;
        }
        let limit = r.limit;
        let _ = r.history.finish_with(cx, Ok(()), move |mut rows| {
            rows.sort_by(|a, b| b.time.total_cmp(&a.time).then_with(|| a.id.cmp(&b.id)));
            rows.truncate(limit);
            encode(&rows)
        });
    }

    /// A reply without the expected list: an RPC refusal carries its own code.
    pub(crate) fn history_stream_error(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        r: Request,
        response: Response<'_>,
    ) {
        if !r.delivered(cx) {
            return;
        }
        let error = match serde_json::from_str::<Envelope>(response.body) {
            Ok(Envelope {
                error: Some(error), ..
            }) => rpc_error(&error, "history read"),
            _ => VenueError::new(format!(
                "Malformed Derive history page (HTTP {})",
                response.status
            )),
        };
        self.history_reject(cx, r, error);
    }

    pub(crate) fn history_reject(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        mut r: Request,
        error: VenueError,
    ) {
        r.retire_leg(cx);
        let _ = r.history.reject(cx, error);
    }
}
