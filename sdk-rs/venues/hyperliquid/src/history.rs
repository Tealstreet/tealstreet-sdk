//! Rare reads return JSON; no history rows enter the live store.
use crate::{Hyperliquid, Pending, account::side, wire::*};
use safe_cex_engine::history::{
    Completion, HistoryRows, IncompleteReason, ReadCompletion, ReadCursorHistory,
};
use safe_cex_engine::model::{OrderSide, OrderStatus, OrderType};
use safe_cex_engine::paging::{CursorPage, CursorStep, CursorWalk, Stall};
use safe_cex_engine::request_context::{
    CommandEntryError, Context, Operation, Policy, RetryPolicy,
};
use safe_cex_engine::{CommandId, Cx, ErrorKind, Outcome, Query, Response, VenueError};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Fills,
    Orders,
    IncomeFills,
    IncomeFunding,
    Trades,
    Lookup,
}
#[derive(Serialize)]
#[serde(untagged)]
enum HistoryRow {
    Execution(Execution),
    Order(OrderState),
    Income(Income),
    Trade(Trade),
}
pub struct Request {
    history: Box<ReadCursorHistory<HistoryRow>>,
    pub(crate) leg: Option<Context>,
    kind: Kind,
    query: Query,
    from: f64,
    to: f64,
    cursor: f64,
    newest: f64,
    added: usize,
    raw_count: u32,
    /// Oldest status time among this page's order rows; `historicalOrders`
    /// returns only the most recent 2000, so this is how far back the page reaches.
    /// NaN once any row has no usable time: how far the page reaches is then unknown.
    oldest_status: f64,
    seen: HashSet<String>,
    valid: bool,
}
impl Request {
    pub(crate) fn root(&self) -> &Context {
        self.history.root()
    }
    pub(crate) fn valid_delivery(&self, cx: &Cx<'_, Pending>) -> bool {
        self.leg
            .as_ref()
            .is_some_and(|leg| self.history.validate_delivery(cx, leg).is_ok())
    }
    pub(crate) fn streamed(&self) -> bool {
        self.kind != Kind::Lookup
    }
    /// Fills asked for by order id over a stated window: an algo's cancelled orders, whose fills
    /// decide what it may place next. No panel asks this way (they read from 0, or by symbol).
    pub(crate) fn settles_orders(&self) -> bool {
        self.kind == Kind::Fills
            && self.from > 0.0
            && matches!(
                &self.query,
                Query::Fills {
                    order_id: Some(_),
                    from_ms: Some(_),
                    ..
                }
            )
    }
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Execution {
    #[serde(skip)]
    time_ms: f64,
    #[serde(skip)]
    tid: u64,
    id: String,
    timestamp: f64,
    symbol: String,
    order_id: String,
    price: f64,
    qty: f64,
    side: OrderSide,
    commission: f64,
    commission_asset: String,
    realized_pnl: f64,
    maker: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    venue_reported_revenue: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    venue_reported_revenue_asset: Option<String>,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    price: Option<f64>,
    amount: f64,
    filled: f64,
    reduce_only: bool,
    created_time: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    updated_time: Option<f64>,
}
#[derive(Serialize)]
struct OrderState {
    #[serde(flatten)]
    order: HistoricalOrder,
    #[serde(skip)]
    time: f64,
    #[serde(skip)]
    rank: u8,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Income {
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
    side: OrderSide,
}
#[derive(Deserialize)]
struct Funding<'a> {
    time: f64,
    #[serde(default, borrow)]
    hash: &'a str,
    #[serde(borrow)]
    delta: FundingDelta<'a>,
}
#[derive(Deserialize)]
struct FundingDelta<'a> {
    #[serde(borrow)]
    coin: &'a str,
    #[serde(deserialize_with = "number")]
    usdc: f64,
}
#[derive(Deserialize)]
struct PublicTrade<'a> {
    #[serde(borrow)]
    coin: &'a str,
    #[serde(borrow)]
    side: &'a str,
    #[serde(deserialize_with = "number")]
    px: f64,
    #[serde(deserialize_with = "number")]
    sz: f64,
    time: f64,
    tid: u64,
}
impl Hyperliquid {
    /// `triggered` is a stop that has fired, whose close has neither filled nor been refused yet.
    fn found(&self, order: &safe_cex_engine::model::Order, triggered: bool) -> String {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Found<'a> {
            found: bool,
            order: &'a safe_cex_engine::model::Order,
            #[serde(skip_serializing_if = "std::ops::Not::not")]
            triggered: bool,
            #[serde(skip_serializing_if = "<[_]>::is_empty")]
            attached: &'a [crate::account::AttachedOrder],
            #[serde(skip_serializing_if = "Option::is_none")]
            attached_stop_client_id: Option<&'a str>,
        }
        let attached = self.attached_orders(&order.id);
        let entry = order.client_order_id.as_deref();
        serde_json::to_string(&Found {
            found: true,
            order,
            triggered,
            attached,
            // Only until the list names it.
            attached_stop_client_id: entry
                .filter(|_| attached.is_empty())
                .and_then(|entry| self.attached_stop_client_id(entry)),
        })
        .unwrap()
    }
    pub(crate) fn start_query(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        command: CommandId,
        query: Query,
    ) {
        if let Query::OrderByClientId {
            symbol,
            client_order_id,
        } = &query
        {
            // A Creating row may be a send still in flight; only the venue can say it is placed.
            let cached = cx.store.orders().iter().position(|o| {
                o.symbol == *symbol
                    && o.status != safe_cex_engine::model::OrderStatus::Creating
                    && o.client_order_id.as_deref() == Some(client_order_id)
            });
            if cached.is_some()
                || !crate::account::valid_cloid(client_order_id)
                || self.user().is_none()
            {
                let Ok(context) = cx.admit_http_command(Policy {
                    operation: Operation::Read,
                    credential: None,
                    timeout_ms: 20_000,
                    pacing: None,
                    retry: RetryPolicy::Never,
                }) else {
                    return;
                };
                let result = if let Some(index) = cached {
                    let order = &cx.store.orders()[index];
                    self.found(order, false)
                } else {
                    "{\"found\":false,\"definitive\":false}".into()
                };
                let _ = cx.done_context(&context, result);
                return;
            }
        }
        if self.spot {
            let mut completion = Completion::new(command);
            match query {
                Query::OrderByClientId { .. } => {
                    completion.finish(cx, Ok("{\"found\":false,\"definitive\":false}".into()));
                }
                Query::PublicTrades { .. } => {
                    completion.finish(
                        cx,
                        Err(VenueError::new(
                            "Hyperliquid spot public trades query is not supported",
                        )
                        .kind(ErrorKind::Unsupported)
                        .outcome(Outcome::NotSent)),
                    );
                }
                Query::Fills { .. } | Query::OrderHistory { .. } | Query::Income { .. } => {
                    completion.incomplete(
                        IncompleteReason::NoNativeRead,
                        "history is INCOMPLETE: Hyperliquid spot adapter has no native history read",
                    );
                    HistoryRows::<()>::new(completion, |rows| {
                        serde_json::to_string(rows)
                            .map_err(|error| VenueError::new(error.to_string()))
                    })
                    .finish(cx, Ok(()));
                }
            }
            return;
        }
        let root = match cx.admit_caller_read_root(None, None) {
            Ok(root) => root,
            Err(CommandEntryError::Rejected(_)) => return,
            Err(CommandEntryError::Revoked) => {
                let _ = cx.reject_expired_command(Operation::Read);
                return;
            }
        };
        let (kind, from, to) = match &query {
            Query::OrderByClientId { .. } => (Kind::Lookup, None, None),
            Query::Fills { from_ms, to_ms, .. } => (Kind::Fills, *from_ms, *to_ms),
            Query::OrderHistory { from_ms, to_ms, .. } => (Kind::Orders, *from_ms, *to_ms),
            Query::Income {
                kind,
                from_ms,
                to_ms,
                ..
            } => (
                if kind.as_deref() == Some("FUNDING_FEE") {
                    Kind::IncomeFunding
                } else {
                    Kind::IncomeFills
                },
                *from_ms,
                *to_ms,
            ),
            Query::PublicTrades { .. } => (Kind::Trades, None, None),
        };
        if kind != Kind::Trades && (self.options.public_data_only || self.user().is_none()) {
            let _ = cx.fail_context(&root, "Hyperliquid account identity is missing");
            return;
        }
        let to = to.unwrap_or(cx.protocol_now()).floor();
        let from = from
            .unwrap_or(if matches!(kind, Kind::Orders | Kind::Lookup) {
                0.0
            } else {
                (to - 30.0 * 86_400_000.0).max(0.0)
            })
            .floor();
        if !from.is_finite()
            || !to.is_finite()
            || from < 0.0
            || to > 9_007_199_254_740_991.0
            || from > to
        {
            let _ = cx.fail_context(&root, "Invalid history time range");
            return;
        }
        let completion = match ReadCompletion::from_context(cx, command, root.clone()) {
            Ok(completion) => completion,
            Err(error) => {
                let _ = cx.fail_context(&root, error.read_venue_error());
                return;
            }
        };
        let read = Request {
            history: Box::new(ReadCursorHistory::new(
                completion,
                CursorWalk::new(200),
                stall_message,
                encode_rows,
            )),
            leg: None,
            kind,
            query,
            from,
            to,
            cursor: from,
            newest: from,
            added: 0,
            raw_count: 0,
            oldest_status: f64::INFINITY,
            seen: HashSet::new(),
            valid: true,
        };
        self.history_page(cx, read);
    }
    fn history_page(&mut self, cx: &mut Cx<'_, Pending>, read: Request) {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Read<'a> {
            r#type: &'static str,
            #[serde(skip_serializing_if = "Option::is_none")]
            user: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            coin: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            start_time: Option<u64>,
            #[serde(skip_serializing_if = "Option::is_none")]
            end_time: Option<u64>,
            #[serde(skip_serializing_if = "Option::is_none")]
            aggregate_by_time: Option<bool>,
            #[serde(skip_serializing_if = "Option::is_none")]
            oid: Option<&'a str>,
        }
        let kind = match read.kind {
            Kind::Fills | Kind::IncomeFills => "userFillsByTime",
            Kind::Orders => "historicalOrders",
            Kind::IncomeFunding => "userFunding",
            Kind::Trades => "recentTrades",
            Kind::Lookup => "orderStatus",
        };
        let coin = if let Query::PublicTrades { symbol, .. } = &read.query {
            cx.store.market(symbol).map(|m| m.id.as_str())
        } else {
            None
        };
        if read.kind == Kind::Trades && coin.is_none() {
            let _ = cx.fail_context(read.root(), "Market not found");
            return;
        }
        let ranged = matches!(
            read.kind,
            Kind::Fills | Kind::IncomeFills | Kind::IncomeFunding
        );
        let body = serde_json::to_string(&Read {
            r#type: kind,
            user: (read.kind != Kind::Trades).then(|| self.user()).flatten(),
            coin,
            start_time: ranged.then_some(read.cursor as u64),
            end_time: ranged.then_some(read.to as u64),
            aggregate_by_time: matches!(read.kind, Kind::Fills | Kind::IncomeFills)
                .then_some(false),
            oid: if let Query::OrderByClientId {
                client_order_id, ..
            } = &read.query
            {
                Some(client_order_id)
            } else {
                None
            },
        })
        .unwrap();
        self.history_read(cx, body, read);
    }
    pub(crate) fn history_item(&self, cx: &Cx<'_, Pending>, read: &mut Request, item: &str) {
        let Some(leg) = read.leg.as_ref() else {
            return;
        };
        let Ok(mut page) = read.history.admit(cx, leg) else {
            return;
        };
        read.raw_count += 1;
        match read.kind {
            Kind::Lookup => {}
            Kind::Fills | Kind::IncomeFills => {
                let Ok(fill) = serde_json::from_str::<FillRow>(item) else {
                    read.valid = false;
                    return;
                };
                // Historical queries keep their established zero defaults and
                // gross realized-PnL convention, independent of live metadata.
                let fee = fill.fee.unwrap_or(0.);
                let closed_pnl = fill.closed_pnl.unwrap_or(0.);
                if fill.time < read.from || fill.time > read.to {
                    return;
                }
                if !read.seen.insert(fill.tid.to_string()) {
                    return;
                }
                read.added += 1;
                read.newest = read.newest.max(fill.time);
                let symbol = self.symbol(&fill.coin).unwrap_or(&fill.coin).to_owned();
                if !symbol_matches(&read.query, &symbol) {
                    return;
                }
                if read.kind == Kind::Fills {
                    if let Query::Fills {
                        order_id: Some(id), ..
                    } = &read.query
                        && !names_order(id, fill.oid)
                    {
                        return;
                    }
                    if fill.px <= 0.0 || fill.sz <= 0.0 || !["A", "B"].contains(&fill.side.as_ref())
                    {
                        return;
                    }
                    let asset = if fill.fee_token.is_empty() {
                        "USDC"
                    } else {
                        &fill.fee_token
                    };
                    page.stage(HistoryRow::Execution(Execution {
                        time_ms: fill.time,
                        tid: fill.tid,
                        id: fill.tid.to_string(),
                        timestamp: (fill.time / 1000.0).floor(),
                        symbol,
                        order_id: fill.oid.to_string(),
                        price: fill.px,
                        qty: fill.sz,
                        side: side(&fill.side),
                        commission: fee,
                        commission_asset: asset.into(),
                        realized_pnl: closed_pnl,
                        maker: !fill.crossed,
                        venue_reported_revenue: fill.builder_fee.map(f64::abs),
                        venue_reported_revenue_asset: fill.builder_fee.map(|_| asset.to_owned()),
                    }));
                } else {
                    let asset = if fill.fee_token.is_empty() {
                        "USDC"
                    } else {
                        &fill.fee_token
                    };
                    for (kind, value, category, suffix) in [
                        ("REALIZED_PNL", closed_pnl, "realized_pnl", "pnl"),
                        (
                            if fee < 0.0 { "REBATE" } else { "COMMISSION" },
                            -fee,
                            if fee < 0.0 { "rebate" } else { "commission" },
                            "fee",
                        ),
                    ] {
                        if value == 0.0 || !income_matches(&read.query, kind) {
                            continue;
                        }
                        page.stage(HistoryRow::Income(Income {
                            symbol: symbol.clone(),
                            income_type: kind,
                            income: value,
                            asset: asset.into(),
                            timestamp: fill.time,
                            tran_id: format!("{}:{suffix}", fill.tid),
                            trade_id: Some(fill.tid.to_string()),
                            category,
                        }));
                    }
                }
            }
            Kind::IncomeFunding => {
                let Ok(row) = serde_json::from_str::<Funding>(item) else {
                    read.valid = false;
                    return;
                };
                if row.time < read.from || row.time > read.to {
                    return;
                }
                let id = format!("{}:{}:{}", row.hash, row.delta.coin, row.time);
                if !read.seen.insert(id) {
                    return;
                }
                read.added += 1;
                read.newest = read.newest.max(row.time);
                let symbol = self.symbol(row.delta.coin).unwrap_or(row.delta.coin);
                if row.delta.usdc != 0.0 && symbol_matches(&read.query, symbol) {
                    page.stage(HistoryRow::Income(Income {
                        symbol: symbol.into(),
                        income_type: "FUNDING_FEE",
                        income: row.delta.usdc,
                        asset: "USDC".into(),
                        timestamp: row.time,
                        tran_id: format!(
                            "{}:{}:funding",
                            if row.hash.is_empty() {
                                row.time.to_string()
                            } else {
                                row.hash.into()
                            },
                            row.delta.coin
                        ),
                        trade_id: None,
                        category: "funding",
                    }));
                }
            }
            Kind::Orders => {
                let Ok(row) = serde_json::from_str::<OrderUpdate>(item) else {
                    read.valid = false;
                    return;
                };
                let wire = &row.order;
                // A status time is never earlier than creation, so creation stands in for a
                // missing one; with neither, the page's reach is unknown, never "covered".
                let reached = [row.status_timestamp, wire.timestamp]
                    .into_iter()
                    .find(|t| t.is_finite() && *t > 0.0)
                    .unwrap_or(f64::NAN);
                read.oldest_status = if reached.is_nan() || read.oldest_status.is_nan() {
                    f64::NAN
                } else {
                    read.oldest_status.min(reached)
                };
                if !["A", "B"].contains(&wire.side.as_ref()) || wire.timestamp <= 0.0 {
                    return;
                }
                let symbol = self.symbol(&wire.coin).unwrap_or(&wire.coin).to_owned();
                let status = if row.status == "filled" {
                    OrderStatus::Closed
                } else if row.status == "open" || row.status == "triggered" {
                    OrderStatus::Open
                } else {
                    OrderStatus::Canceled
                };
                let rank = if status == OrderStatus::Closed {
                    2
                } else if status == OrderStatus::Open {
                    0
                } else {
                    1
                };
                let id = wire.oid.to_string();
                let kind = match wire.order_type.to_ascii_lowercase().as_str() {
                    "market" => OrderType::Market,
                    "stop limit" | "stop market" => OrderType::StopLoss,
                    "take profit limit" | "take profit market" => OrderType::TakeProfit,
                    _ => OrderType::Limit,
                };
                page.stage(HistoryRow::Order(OrderState {
                    time: row.status_timestamp,
                    rank,
                    order: HistoricalOrder {
                        id,
                        symbol,
                        side: side(&wire.side),
                        kind,
                        status,
                        price: (wire.limit_px != 0.0).then_some(wire.limit_px),
                        amount: wire.orig_sz,
                        filled: (wire.orig_sz - wire.sz).max(0.0),
                        reduce_only: wire.reduce_only.unwrap_or(false),
                        created_time: wire.timestamp,
                        updated_time: (row.status_timestamp != 0.0).then_some(row.status_timestamp),
                    },
                }));
            }
            Kind::Trades => {
                let Ok(row) = serde_json::from_str::<PublicTrade>(item) else {
                    read.valid = false;
                    return;
                };
                let symbol = self.symbol(row.coin).unwrap_or(row.coin).to_owned();
                if let Query::PublicTrades { symbol: target, .. } = &read.query
                    && *target != symbol
                {
                    return;
                }
                let key = format!("{}:{}:{}", row.coin, row.time, row.tid);
                if !read.seen.insert(key) {
                    return;
                }
                page.stage(HistoryRow::Trade(Trade {
                    id: row.tid.to_string(),
                    symbol,
                    price: row.px,
                    qty: row.sz,
                    quote_qty: row.px * row.sz,
                    timestamp: row.time,
                    side: side(row.side),
                }));
            }
        }
    }
    pub(crate) fn history_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        read: Request,
        response: Response<'_>,
    ) {
        if !read.valid_delivery(cx) {
            return;
        }
        if !(200..300).contains(&response.status) || !read.valid {
            self.history_failed(
                cx,
                read,
                format!(
                    "Invalid Hyperliquid history response (HTTP {})",
                    response.status
                ),
            );
            return;
        }
        self.history_weight(cx, read.raw_count, read.streamed());
        self.history_answer(cx, read, response);
        // Only now: a next page asked for above keeps the weight this one gave back.
        self.pump_reads(cx);
    }
    fn history_answer(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        mut read: Request,
        response: Response<'_>,
    ) {
        if read.kind == Kind::Lookup {
            #[derive(Deserialize)]
            struct Lookup<'a> {
                #[serde(borrow)]
                status: &'a str,
                #[serde(default, borrow)]
                order: Option<OrderUpdate<'a>>,
            }
            let result = serde_json::from_str::<Lookup>(response.body)
                .map_err(|_| "Malformed Hyperliquid order lookup".to_owned())
                .and_then(|row| {
                    if row.status == "unknownOid" {
                        return Ok("{\"found\":false,\"definitive\":false}".into());
                    }
                    if row.status != "order" {
                        return Err("Malformed Hyperliquid order lookup status".into());
                    }
                    let row = row.order.ok_or("Missing lookup order")?;
                    // HL keeps no cloid unique, even among open orders, and answers with the
                    // latest order: a rejected row can hide an earlier live one (TEAL-43).
                    if row.status == "rejected" || row.status.ends_with("Rejected") {
                        return Ok("{\"found\":false,\"definitive\":false}".into());
                    }
                    let cancelled =
                        row.status.ends_with("anceled") || row.status == "scheduledCancel";
                    if !cancelled && !matches!(row.status.as_ref(), "open" | "triggered" | "filled")
                    {
                        return Ok("{\"found\":false,\"definitive\":false}".into());
                    }
                    if let Some(mut order) = self.map_order(cx, &row.order)
                        && symbol_matches(&read.query, &order.symbol)
                    {
                        order.status = if row.status == "open" || row.status == "triggered" {
                            OrderStatus::Open
                        } else if row.status == "filled" {
                            OrderStatus::Closed
                        } else {
                            OrderStatus::Canceled
                        };
                        Ok(self.found(&order, row.status == "triggered"))
                    } else {
                        Ok("{\"found\":false,\"definitive\":false}".into())
                    }
                });
            match result {
                Ok(data) => {
                    let _ = cx.done_context(read.root(), data);
                }
                Err(error) => {
                    let _ = cx.fail_context(read.root(), error);
                }
            };
            return;
        }
        let ranged = matches!(
            read.kind,
            Kind::Fills | Kind::IncomeFills | Kind::IncomeFunding
        );
        let cap = if read.kind == Kind::IncomeFunding {
            500
        } else {
            2000
        };
        let inclusive_gap = ranged && read.added == 0 && read.raw_count >= cap;
        // A full order page covers the window only when its oldest update is strictly
        // before the window start: a tie may cut a same-millisecond group, and an undated
        // row leaves the reach unknown, so both keep the marker (TEALSTREET-NEXT-EKE).
        let gap = if inclusive_gap {
            Some((
                IncompleteReason::CoverageGap,
                "Hyperliquid history stalled on a full inclusive page; requested range may be incomplete".to_owned(),
            ))
        } else if read.kind == Kind::Orders
            && read.raw_count >= 2000
            && (read.oldest_status.is_nan() || read.oldest_status >= read.from)
        {
            Some((
                IncompleteReason::RetentionLimit,
                "Hyperliquid order history reached its rolling retention limit".to_owned(),
            ))
        } else {
            None
        };
        // Inclusive physical bounds may repeat while new native IDs still advance.
        // Output filtering must not determine progress or manufacture completeness.
        let more = ranged && read.added > 0;
        let next = more.then(|| format!("{}:{}", read.newest, read.seen.len()));
        let gapped = gap.is_some();
        let leg = read.leg.as_ref().expect("validated history delivery");
        let Ok(mut page) = read.history.admit(cx, leg) else {
            return;
        };
        let step = page.advance_with_incomplete(
            CursorPage {
                next,
                rows: read.raw_count as usize,
                fresh: read.added,
                want_more: more,
            },
            gap,
        );
        if let CursorStep::More(_) = step {
            read.cursor = read.newest;
            read.added = 0;
            read.raw_count = 0;
            read.oldest_status = f64::INFINITY;
            read.leg = None;
            self.history_page(cx, read);
            return;
        }
        if read.settles_orders()
            && (gapped || matches!(step, CursorStep::Stalled(_)) || read.seen.len() >= FILLS_KEPT)
        {
            self.reject_history(
                cx,
                read,
                VenueError::new(
                    "Hyperliquid cut its list of fills off at its limit, so some may be missing",
                ),
            );
            return;
        }
        if read.kind == Kind::IncomeFills && matches!(&read.query, Query::Income { kind: None, .. })
        {
            if !read.history.restart_stage() {
                let _ = read.history.reject(
                    cx,
                    VenueError::new("Hyperliquid income stage restarted before completion"),
                );
                return;
            }
            read.kind = Kind::IncomeFunding;
            read.cursor = read.from;
            read.newest = read.from;
            read.added = 0;
            read.seen.clear();
            read.raw_count = 0;
            read.oldest_status = f64::INFINITY;
            read.leg = None;
            self.history_page(cx, read);
            return;
        }
        self.history_finish(cx, read, Ok(()));
    }
    fn history_finish(
        &self,
        cx: &mut Cx<'_, Pending>,
        read: Request,
        result: Result<(), VenueError>,
    ) {
        let Request {
            history,
            kind,
            query,
            from,
            to,
            ..
        } = read;
        let _ = history.finish_with(cx, result, |rows| {
            encode_query(kind, &query, from, to, rows)
        });
    }
    pub(crate) fn reject_history(
        &self,
        cx: &mut Cx<'_, Pending>,
        read: Request,
        error: VenueError,
    ) {
        let _ = read.history.reject(cx, error);
    }
    pub(crate) fn history_failed(
        &self,
        cx: &mut Cx<'_, Pending>,
        read: Request,
        error: impl Into<VenueError>,
    ) {
        if read.kind == Kind::Lookup {
            let _ = cx.fail_context(read.root(), error);
        } else if read.settles_orders() {
            // The pages already read would pass for the whole answer.
            self.reject_history(cx, read, error.into());
        } else {
            self.history_finish(cx, read, Err(error.into()));
        }
    }
}
/// Hyperliquid serves only an account's most recent 10,000 fills.
const FILLS_KEPT: usize = 10_000;
/// `ids` is one order id or several joined by commas.
fn names_order(ids: &str, oid: u64) -> bool {
    let oid = oid.to_string();
    ids.split(',').any(|id| id == oid)
}
fn symbol_matches(query: &Query, symbol: &str) -> bool {
    let wanted = match query {
        Query::Fills { symbol, .. }
        | Query::OrderHistory { symbol, .. }
        | Query::Income { symbol, .. } => symbol.as_deref(),
        Query::PublicTrades { symbol, .. } | Query::OrderByClientId { symbol, .. } => {
            Some(symbol.as_str())
        }
    };
    wanted.is_none_or(|s| s == symbol)
}
fn income_matches(query: &Query, kind: &str) -> bool {
    if let Query::Income { kind: wanted, .. } = query {
        wanted.as_deref().is_none_or(|k| k == kind)
    } else {
        true
    }
}

fn stall_message(reason: Stall) -> String {
    match reason {
        Stall::PageBudget => "Hyperliquid history reached the page cap; requested range may be incomplete",
        _ => "Hyperliquid history stalled on a full inclusive page; requested range may be incomplete",
    }.into()
}
fn encode_rows(rows: &[HistoryRow]) -> Result<String, VenueError> {
    serde_json::to_string(rows).map_err(|error| VenueError::new(error.to_string()))
}
fn encode_query(
    kind: Kind,
    query: &Query,
    from: f64,
    to: f64,
    rows: Vec<HistoryRow>,
) -> Result<String, VenueError> {
    let limit = match query {
        // A window with no limit asks for all of it; a default here would close it as covered.
        Query::Fills {
            limit,
            from_ms: Some(_),
            ..
        } => limit.map(|n| n.clamp(1, 500) as usize),
        Query::Fills { limit, .. } => Some(limit.unwrap_or(50).clamp(1, 500) as usize),
        Query::OrderHistory { limit, .. }
        | Query::Income { limit, .. }
        | Query::PublicTrades { limit, .. } => limit.map(|n| n as usize),
        Query::OrderByClientId { .. } => None,
    };
    let result = match kind {
        Kind::Fills => {
            let mut output: Vec<_> = rows
                .into_iter()
                .filter_map(|row| match row {
                    HistoryRow::Execution(row) => Some(row),
                    _ => None,
                })
                .collect();
            output.sort_by(|a, b| b.time_ms.total_cmp(&a.time_ms).then(b.tid.cmp(&a.tid)));
            if let Some(limit) = limit {
                output.truncate(limit);
            }
            serde_json::to_string(&output)
        }
        Kind::Orders => {
            let mut states: HashMap<String, OrderState> = HashMap::new();
            for row in rows {
                let HistoryRow::Order(row) = row else {
                    continue;
                };
                if states.get(&row.order.id).is_some_and(|old| {
                    old.time > row.time || (old.time == row.time && old.rank >= row.rank)
                }) {
                    continue;
                }
                states.insert(row.order.id.clone(), row);
            }
            let mut output: Vec<_> = states
                .into_values()
                .map(|s| s.order)
                .filter(|o| {
                    symbol_matches(query, &o.symbol)
                        && o.created_time >= from
                        && o.created_time <= to
                })
                .collect();
            output.sort_by(|a, b| {
                b.created_time
                    .total_cmp(&a.created_time)
                    .then(b.id.cmp(&a.id))
            });
            if let Some(limit) = limit {
                output.truncate(limit);
            }
            serde_json::to_string(&output)
        }
        Kind::IncomeFills | Kind::IncomeFunding => {
            let mut output: Vec<_> = rows
                .into_iter()
                .filter_map(|row| match row {
                    HistoryRow::Income(row) => Some(row),
                    _ => None,
                })
                .collect();
            output.sort_by(|a, b| {
                b.timestamp
                    .total_cmp(&a.timestamp)
                    .then(a.tran_id.cmp(&b.tran_id))
            });
            if let Some(limit) = limit {
                output.truncate(limit);
            }
            serde_json::to_string(&output)
        }
        Kind::Trades => {
            let mut output: Vec<_> = rows
                .into_iter()
                .filter_map(|row| match row {
                    HistoryRow::Trade(row) => Some(row),
                    _ => None,
                })
                .collect();
            output.sort_by(|a, b| b.timestamp.total_cmp(&a.timestamp));
            if let Some(limit) = limit {
                output.truncate(limit);
            }
            serde_json::to_string(&output)
        }
        Kind::Lookup => unreachable!("client-ID lookup uses its separate scalar completion"),
    };
    result.map_err(|error| VenueError::new(error.to_string()))
}
