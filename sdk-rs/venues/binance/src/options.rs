//! European Options codecs. Native quantities remain contracts, never futures lots.
use crate::{BinanceFutures, Pending, Query, Variant, reads};
use safe_cex_engine::credential_selection::{CredentialRole, PrimaryReason};
use safe_cex_engine::history::ReadCompletion;
use safe_cex_engine::model::{
    Balance, CurrencyBalance, DerivativeProduct, GreekConvention, Limits, Market, MinMax,
    OptionGreeks, Order, OrderSide, OrderStatus, OrderType, Position, PositionOption, PositionSide,
    Precision, ProductKind, Ticker, TimeInForce,
};
use safe_cex_engine::request_context::{Context, Owner, Scope};
use safe_cex_engine::store::{MarketSetting, OrderSnapshotToken};
use safe_cex_engine::{Cx, ErrorKind, Level, Response, TimerId, VenueError};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};

/// Binance European Options orders, from `POST /eapi/v1/order`
/// (developers.binance.com/docs/derivatives/option/trade/New-Order): `type` LIMIT
/// only, with a price; `timeInForce` GTC, IOC or FOK plus the `postOnly` flag;
/// `reduceOnly` with no time-in-force condition; no trigger, take-profit,
/// stop-loss or implied-volatility parameter. eapi has no modify endpoint, so
/// an amend cancels and places. Account greeks come from `/eapi/v1/marginAccount`.
pub(crate) const OPTION_CAPABILITIES: safe_cex_engine::OptionCapabilities =
    safe_cex_engine::OptionCapabilities {
        chain: true,
        account_greeks: safe_cex_engine::OptionGreeksSource::Venue,
        iv_orders: false,
        market_orders: false,
        trigger_orders: false,
        resting_reduce_only: true,
        native_amend: false,
        time_in_force: &safe_cex_engine::OptionCapabilities::EVERY_TIME_IN_FORCE,
        rfq: safe_cex_engine::OptionRfq::None,
    };

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Kind {
    Markets,
    Tickers,
    Marks,
    Balance,
    Positions,
    Orders,
    Fills,
    History,
}

pub struct Request {
    context: Context,
    kind: Kind,
    token: Option<OrderSnapshotToken>,
    read_epoch: u64,
    query: Option<safe_cex_engine::Query>,
}

#[derive(Default)]
pub(crate) struct State {
    busy: HashSet<Kind>,
    poll: Option<TimerId>,
    started: bool,
    orders_owed: bool,
    marks: HashMap<String, PolledMark>,
    /// Underlying units per contract, from each listing's `unit`.
    units: HashMap<String, f64>,
}

/// One `/eapi/v1/mark` row as the account poll keeps it.
struct PolledMark {
    price: f64,
    iv: Option<f64>,
    /// Per one unit of the underlying, `bsQuote` (see `options_products`).
    greeks: Option<[f64; 4]>,
}

/// The `/eapi/v1/mark` per-unit greeks, `bsQuote` as measured in `options_products`,
/// scaled to the position. Matches the TS reference's `BINANCE_POSITION_GREEK_UNITS`.
const POSITION_GREEK_UNITS: &str = "Black-Scholes per 1 unit of the underlying, in the premium asset: vega per 1 vol point, theta per calendar day; multiplied by the signed position size in units of the underlying (quantity × contract unit) from /eapi/v1/mark";

fn error(message: impl Into<String>) -> VenueError {
    VenueError::new(message).kind(ErrorKind::InvalidInput)
}
fn finite(text: &str) -> Result<f64, VenueError> {
    text.parse::<f64>()
        .ok()
        .filter(|v| v.is_finite())
        .ok_or_else(|| error("Malformed Binance option number"))
}
fn positive(text: &str) -> Result<f64, VenueError> {
    finite(text).and_then(|v| {
        if v > 0. {
            Ok(v)
        } else {
            Err(error("Binance option number must be positive"))
        }
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Catalogue {
    option_contracts: Vec<Contract>,
    option_symbols: Vec<Box<serde_json::value::RawValue>>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Contract {
    underlying: String,
    base_asset: String,
    settle_asset: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Symbol {
    symbol: String,
    underlying: String,
    quote_asset: String,
    status: String,
    side: String,
    strike_price: String,
    expiry_date: f64,
    filters: Vec<Filter>,
    /// Underlying units per contract.
    #[serde(default)]
    unit: Option<f64>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Filter {
    filter_type: String,
    #[serde(default)]
    tick_size: String,
    #[serde(default)]
    step_size: String,
    #[serde(default)]
    min_qty: String,
    #[serde(default)]
    max_qty: String,
    #[serde(default)]
    min_price: Option<String>,
}

type Listings = (
    Vec<Market>,
    Vec<DerivativeProduct>,
    HashMap<String, f64>,
    usize,
);

fn catalogue(body: &str) -> Result<Listings, VenueError> {
    let raw: Catalogue =
        serde_json::from_str(body).map_err(|_| error("Malformed Binance option catalogue"))?;
    let mut markets = Vec::new();
    let mut products = Vec::new();
    let mut units = HashMap::new();
    let mut seen = HashSet::new();
    let mut skipped = 0;
    for raw_row in raw.option_symbols {
        let Ok(row) = serde_json::from_str::<Symbol>(raw_row.get()) else {
            skipped += 1;
            continue;
        };
        if row.status != "TRADING" {
            continue;
        }
        let unit = row.unit.filter(|unit| unit.is_finite() && *unit > 0.);
        let Ok((market, product)) = option_market(row, &raw.option_contracts, markets.len() as u32)
        else {
            skipped += 1;
            continue;
        };
        if !seen.insert(market.symbol.clone()) {
            skipped += 1;
            continue;
        }
        if let Some(unit) = unit {
            units.insert(market.symbol.clone(), unit);
        }
        markets.push(market);
        products.push(product);
    }
    Ok((markets, products, units, skipped))
}

fn option_market(
    row: Symbol,
    contracts: &[Contract],
    index: u32,
) -> Result<(Market, DerivativeProduct), VenueError> {
    let contract = contracts
        .iter()
        .find(|c| c.underlying == row.underlying)
        .ok_or_else(|| error("Unknown option underlying"))?;
    let kind = match row.side.as_str() {
        "CALL" => ProductKind::Call,
        "PUT" => ProductKind::Put,
        _ => return Err(error("Unknown option right")),
    };
    let lot = row
        .filters
        .iter()
        .find(|f| f.filter_type == "LOT_SIZE")
        .ok_or_else(|| error("Missing option lot size"))?;
    let price = row
        .filters
        .iter()
        .find(|f| f.filter_type == "PRICE_FILTER")
        .ok_or_else(|| error("Missing option price filter"))?;
    if row.symbol.is_empty()
        || contract.base_asset.is_empty()
        || contract.settle_asset.is_empty()
        || row.quote_asset.is_empty()
        || !row.expiry_date.is_finite()
        || row.expiry_date <= 0.
    {
        return Err(error("Invalid option market identity"));
    }
    let amount = positive(&lot.step_size)?;
    let minimum = positive(&lot.min_qty)?;
    let maximum = positive(&lot.max_qty)?;
    if minimum > maximum {
        return Err(error("Invalid option quantity bounds"));
    }
    let product = DerivativeProduct {
        market: index,
        kind,
        underlying: contract.base_asset.clone(),
        expiry: Some(row.expiry_date),
        strike: Some(positive(&row.strike_price)?),
        settlement_asset: Some(contract.settle_asset.clone()),
        premium_asset: Some(row.quote_asset.clone()),
        style: Some("european".into()),
        settlement: Some("cash".into()),
        // Binance names a chain, and the index it settles against, by its underlying (`BTCUSDT`).
        chain: Some(contract.underlying.clone()),
        index: Some(contract.underlying.clone()),
        // The catalogue lists trading options only; none has settled.
        settlement_price: None,
    };
    let market = Market {
        id: row.symbol.clone(),
        symbol: row.symbol,
        pretty_symbol: None,
        base: contract.base_asset.clone(),
        quote: row.quote_asset,
        active: true,
        precision: Precision {
            amount,
            price: positive(&price.tick_size)?,
        },
        limits: Limits {
            amount: MinMax {
                min: minimum,
                max: maximum,
            },
            leverage: MinMax { min: 1., max: 1. },
            price: price
                .min_price
                .as_deref()
                .map(finite)
                .transpose()?
                .map(|min| safe_cex_engine::model::Min { min }),
        },
        contract_size: Some(1.),
        is_expiring: Some(true),
        is_inverse: Some(false),
        is_spot: None,
        is_perpetual: None,
        is_read_only: None,
        isolated_only: None,
        reduce_only_market: false,
        taker_fee: None,
        maker_fee: None,
    };
    Ok((market, product))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Daily {
    symbol: String,
    last_price: String,
    price_change_percent: String,
    volume: String,
    amount: String,
    bid_price: String,
    ask_price: String,
    exercise_price: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Mark {
    symbol: String,
    mark_price: String,
    #[serde(default, rename = "markIV")]
    mark_iv: Option<String>,
    #[serde(default)]
    delta: Option<String>,
    #[serde(default)]
    gamma: Option<String>,
    #[serde(default)]
    vega: Option<String>,
    #[serde(default)]
    theta: Option<String>,
}
impl Mark {
    /// The price must parse; IV and greeks a row cannot prove stay unknown,
    /// so one row's bad greek never stalls every ticker's mark.
    fn polled(self) -> Result<(String, PolledMark), VenueError> {
        let known = |text: &Option<String>| {
            text.as_deref()
                .and_then(|text| text.parse::<f64>().ok())
                .filter(|value| value.is_finite())
        };
        let greeks = [&self.delta, &self.gamma, &self.vega, &self.theta].map(known);
        let mark = PolledMark {
            price: finite(&self.mark_price)?,
            iv: known(&self.mark_iv).and_then(safe_cex_engine::option_chains::implied_volatility),
            // All four or none, as the chain path requires.
            greeks: greeks
                .iter()
                .all(Option::is_some)
                .then(|| greeks.map(|value| value.unwrap_or_default())),
        };
        Ok((self.symbol, mark))
    }
}
#[derive(Deserialize)]
struct Margin {
    asset: Vec<Asset>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Asset {
    asset: String,
    equity: String,
    available: String,
    initial_margin: String,
    #[serde(rename = "unrealizedPNL")]
    upnl: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PositionRow {
    symbol: String,
    side: String,
    quantity: String,
    entry_price: String,
    mark_value: String,
    #[serde(default)]
    mark_price: Option<String>,
    #[serde(rename = "unrealizedPNL")]
    upnl: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OrderRow {
    #[serde(deserialize_with = "native_id")]
    pub order_id: u64,
    pub symbol: String,
    pub side: String,
    pub status: String,
    pub quantity: String,
    pub executed_qty: String,
    pub price: String,
    #[serde(default)]
    pub reduce_only: bool,
    #[serde(default)]
    pub post_only: bool,
    #[serde(default)]
    pub client_order_id: Option<String>,
    #[serde(default)]
    pub time_in_force: Option<String>,
}
impl OrderRow {
    fn order(self, now: f64) -> Result<Order, VenueError> {
        let side = match self.side.as_str() {
            "BUY" => OrderSide::Buy,
            "SELL" => OrderSide::Sell,
            _ => return Err(error("Invalid option order side")),
        };
        let status = match self.status.as_str() {
            "NEW" | "ACCEPTED" | "PARTIALLY_FILLED" => OrderStatus::Open,
            "FILLED" => OrderStatus::Closed,
            "CANCELLED" | "CANCELED" | "REJECTED" | "EXPIRED" => OrderStatus::Canceled,
            _ => return Err(error("Unknown option order status")),
        };
        let amount = positive(&self.quantity)?;
        let filled = finite(&self.executed_qty)?;
        if self.order_id == 0 || self.symbol.is_empty() || filled < 0. || filled > amount {
            return Err(error("Invalid option order quantities"));
        }
        let time_in_force = if self.post_only {
            Some(TimeInForce::PostOnly)
        } else {
            match self.time_in_force.as_deref() {
                Some("GTC") => Some(TimeInForce::GoodTillCancel),
                Some("IOC") => Some(TimeInForce::ImmediateOrCancel),
                Some("FOK") => Some(TimeInForce::FillOrKill),
                None => None,
                _ => return Err(error("Invalid option time in force")),
            }
        };
        Ok(Order {
            id: self.order_id.to_string(),
            parent_id: None,
            symbol: self.symbol,
            status,
            kind: OrderType::Limit,
            side,
            price: positive(&self.price)?,
            amount,
            filled,
            remaining: amount - filled,
            reduce_only: self.reduce_only,
            close: None,
            client_order_id: self.client_order_id,
            time_in_force,
            last_update: now,
            trigger_type: None,
            take_profit: None,
            stop_loss: None,
            extra: None,
        })
    }
}

impl BinanceFutures {
    /// Binance publishes no per-position greek, IV or margin: greeks and IV come from
    /// the option's latest `/eapi/v1/mark` row, and the margin stays unknown.
    fn position_option(
        &self,
        cx: &Cx<'_, Pending>,
        row: &PositionRow,
        id: &str,
        side: PositionSide,
        contracts: f64,
    ) -> PositionOption {
        let polled = self.option_state.marks.get(&row.symbol);
        let mark = row
            .mark_price
            .as_deref()
            .and_then(|text| text.parse::<f64>().ok())
            .or(polled.map(|mark| mark.price))
            .filter(|mark| mark.is_finite() && *mark > 0.);
        let unit = self.option_state.units.get(&row.symbol).copied();
        let signed = if side == PositionSide::Short { -1. } else { 1. };
        // An unknown unit leaves the size in the underlying unknown, so no totals.
        let greeks = polled
            .and_then(|mark| Some((mark.greeks?, unit?)))
            .map(|(per_unit, unit)| {
                let [delta, gamma, vega, theta] =
                    per_unit.map(|value| Some(value * signed * contracts * unit));
                OptionGreeks {
                    delta,
                    gamma,
                    vega,
                    theta,
                    rho: None,
                    convention: GreekConvention::BsQuote,
                    units: POSITION_GREEK_UNITS.into(),
                }
            });
        PositionOption {
            position_id: id.to_owned(),
            greeks,
            mark_iv: polled.and_then(|mark| mark.iv),
            maintenance_margin: None,
            settlement: cx.store.option_settlement(&row.symbol, cx.protocol_now()),
            mark,
        }
    }
}

impl BinanceFutures {
    pub(crate) fn is_options(&self) -> bool {
        self.options.variant == Variant::Options
    }

    pub(crate) fn options_read(&mut self, cx: &mut Cx<'_, Pending>, kind: Kind) {
        if self.option_state.busy.contains(&kind) {
            return;
        }
        let private = matches!(kind, Kind::Balance | Kind::Positions | Kind::Orders);
        let selected = if private {
            let role = if kind == Kind::Orders {
                CredentialRole::PrimaryRead {
                    reason: PrimaryReason::PostUnknownOrderRead,
                    scope: None,
                }
            } else {
                CredentialRole::Read { scope: None }
            };
            match self.credentials.select(role) {
                Ok((selection, id)) => {
                    Some((selection.credential(id.credential.clone()), id.clone()))
                }
                Err(_) => return,
            }
        } else {
            None
        };
        let token = if kind == Kind::Orders {
            match cx.store.begin_orders_snapshot() {
                Some(token) => Some(token),
                None => {
                    cx.notice(
                        Level::Error,
                        "SNAPSHOT_EXHAUSTED",
                        "Binance Options order snapshot stamps exhausted",
                    );
                    return;
                }
            }
        } else {
            None
        };
        let issue = if matches!(kind, Kind::Tickers | Kind::Marks) {
            Cx::http_live_context
        } else {
            Cx::http_context
        };
        let Ok(context) = issue(
            cx,
            Scope::Background,
            reads::policy(selected.as_ref().map(|(c, _)| c.clone())),
        ) else {
            return;
        };
        let path = match kind {
            Kind::Markets => self.paths.exchange_info,
            Kind::Tickers => self.paths.daily,
            Kind::Marks => self.paths.premium_index,
            Kind::Balance => self.paths.balance,
            Kind::Positions => self.paths.position_risk,
            Kind::Orders => self.paths.open_orders,
            Kind::Fills | Kind::History => unreachable!(),
        };
        self.option_state.busy.insert(kind);
        if kind == Kind::Orders {
            self.option_state.orders_owed = false;
        }
        let request = Request {
            context: context.clone(),
            kind,
            token,
            read_epoch: cx.order_read_epoch(),
            query: None,
        };
        self.managed_read(
            cx,
            context,
            reads::Read {
                url: format!("{}{path}", self.urls.rest),
                credentials: selected.map(|(_, id)| id),
                query: Query::new(),
                stream: None,
            },
            Pending::Options(Box::new(request)),
        );
    }

    pub(crate) fn start_options(&mut self, cx: &mut Cx<'_, Pending>) {
        self.options_read(cx, Kind::Markets);
        self.options_observed(cx);
    }

    pub(crate) fn options_observed(&mut self, cx: &mut Cx<'_, Pending>) {
        if cx.now.is_finite() && self.option_state.poll.is_none() {
            self.option_state.poll = Some(cx.set_poll_timer(5_000.));
        }
    }

    pub(crate) fn options_reconcile(&mut self, cx: &mut Cx<'_, Pending>) {
        if self.option_state.busy.contains(&Kind::Orders) {
            self.option_state.orders_owed |= !cx.reconcile_reask();
        } else {
            self.options_read(cx, Kind::Orders);
        }
    }

    pub(crate) fn options_timer(&mut self, cx: &mut Cx<'_, Pending>, timer: TimerId) {
        if self.option_state.poll != Some(timer) {
            return;
        }
        self.option_state.poll = None;
        if cx.now.is_finite() {
            if !cx.store.loaded().markets {
                self.options_read(cx, Kind::Markets);
            } else {
                self.options_refresh(cx);
            }
            self.option_state.poll = Some(cx.set_poll_timer(5_000.));
        }
    }

    pub(crate) fn options_refresh(&mut self, cx: &mut Cx<'_, Pending>) {
        for kind in [Kind::Tickers, Kind::Marks] {
            self.options_read(cx, kind);
        }
        if self.credentials.has_primary() {
            for kind in [Kind::Balance, Kind::Positions, Kind::Orders] {
                self.options_read(cx, kind);
            }
        }
    }

    pub(crate) fn options_response(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        mut request: Request,
        response: Response<'_>,
    ) {
        if request.query.is_some() {
            if cx
                .validate_read_http_delivery(&request.context, &request.context)
                .is_err()
            {
                let _ = cx.finish_http_context(&request.context);
                return;
            }
            let result = crate::account::venue_error(&response).map_or_else(
                || self.options_query_result(&request, response.body),
                |(_, message)| Err(error(message)),
            );
            match result {
                Ok((result, page_rows)) if open_window(&request) && page_rows >= MAX_QUERY_ROWS => {
                    // The native read is one page; a full one may hide older rows.
                    let Owner::Command { id, .. } = request.context.owner() else {
                        let _ = cx.done_context(&request.context, result);
                        return;
                    };
                    match ReadCompletion::from_context(cx, id, request.context.clone()) {
                        Ok(mut completion) => {
                            completion.incomplete(
                                safe_cex_engine::history::IncompleteReason::PageFull,
                                "history is INCOMPLETE: Binance Options read one page and it was full",
                            );
                            let _ = completion.finish(cx, Ok(result));
                        }
                        Err(error) => {
                            let _ = cx.fail_context(&request.context, error.read_venue_error());
                        }
                    }
                }
                Ok((result, _)) => {
                    let _ = cx.done_context(&request.context, result);
                }
                Err(error) => {
                    let _ = cx.fail_context(&request.context, error);
                }
            }
            return;
        }
        if cx
            .validate_background_read_http_delivery(&request.context)
            .is_err()
        {
            self.options_failed(cx, request, "Expired option read");
            return;
        }
        let refused = crate::account::venue_error(&response)
            .filter(|(code, _)| *code == -2015)
            .map(|(code, message)| {
                VenueError::new(message)
                    .kind(ErrorKind::AuthInvalid)
                    .venue_code(code.to_string())
            });
        let result = crate::account::venue_error(&response).map_or_else(
            || self.publish_options(cx, &mut request, response.body),
            |(_, message)| Err(error(message)),
        );
        self.option_state.busy.remove(&request.kind);
        // A refused key ends the start; polling it would never load the account.
        if let Some(error) = refused {
            cx.startup_read_refused(&error);
        }
        let _ = cx.finish_http_context(&request.context);
        match result {
            Err(error) => cx.notice(Level::Warn, "REQUEST_FAILED", error.message),
            Ok(()) if request.kind == Kind::Markets => {
                if !self.option_state.started {
                    self.option_state.started = true;
                }
                self.options_refresh(cx);
            }
            _ => {}
        }
        if self.option_state.orders_owed {
            self.options_read(cx, Kind::Orders);
        }
    }

    pub(crate) fn options_failed(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: Request,
        message: &str,
    ) {
        if request.query.is_some() {
            let _ = cx.fail_context(
                &request.context,
                VenueError::new(message).kind(ErrorKind::Network),
            );
            return;
        }
        self.option_state.busy.remove(&request.kind);
        let _ = cx.finish_http_context(&request.context);
        if cx.now.is_finite() {
            cx.notice(Level::Warn, "REQUEST_FAILED", message);
        }
    }

    fn publish_options(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        request: &mut Request,
        body: &str,
    ) -> Result<(), VenueError> {
        match request.kind {
            Kind::Fills | Kind::History => {
                return Err(error("History delivered to a Background read"));
            }
            Kind::Markets => {
                let (markets, products, units, skipped) = catalogue(body)?;
                self.option_state.units = units;
                for _ in 0..skipped {
                    safe_cex_engine::startup::skipped_row(cx);
                }
                cx.store.set_markets(markets);
                cx.store.set_derivative_products(products);
                if !self.credentials.has_primary() {
                    cx.store.set_orders(Vec::new());
                    cx.store.set_positions(Vec::new());
                    cx.store.set_balance(Balance::default());
                }
            }
            Kind::Tickers => {
                let rows: Vec<Daily> =
                    serde_json::from_str(body).map_err(|_| error("Malformed option tickers"))?;
                let tickers = rows
                    .into_iter()
                    .filter(|r| cx.store.market(&r.symbol).is_some())
                    .map(|r| {
                        let last = finite(&r.last_price)?;
                        Ok(Ticker {
                            id: r.symbol.clone(),
                            symbol: r.symbol.clone(),
                            last,
                            bid: finite(&r.bid_price)?,
                            ask: finite(&r.ask_price)?,
                            mark: self
                                .option_state
                                .marks
                                .get(&r.symbol)
                                .map_or(last, |mark| mark.price),
                            index: finite(&r.exercise_price)?,
                            percentage: finite(&r.price_change_percent)? * 100.,
                            volume: finite(&r.volume)?,
                            quote_volume: finite(&r.amount)?,
                            ..Ticker::default()
                        })
                    })
                    .collect::<Result<Vec<_>, VenueError>>()?;
                cx.store.set_tickers(tickers);
            }
            Kind::Marks => {
                let rows: Vec<Mark> =
                    serde_json::from_str(body).map_err(|_| error("Malformed option marks"))?;
                let marks = rows
                    .into_iter()
                    .map(Mark::polled)
                    .collect::<Result<HashMap<_, _>, VenueError>>()?;
                for (symbol, mark) in &marks {
                    cx.store
                        .update_ticker(symbol, |ticker| ticker.mark = mark.price);
                }
                self.option_state.marks = marks;
            }
            Kind::Balance => {
                let raw: Margin =
                    serde_json::from_str(body).map_err(|_| error("Malformed option account"))?;
                let mut total = Balance::default();
                let mut currencies = Vec::new();
                let mut seen = HashSet::new();
                for asset in raw.asset {
                    if asset.asset.is_empty() || !seen.insert(asset.asset.clone()) {
                        return Err(error("Invalid option balance asset"));
                    }
                    let balance = Balance {
                        total: finite(&asset.equity)?,
                        free: finite(&asset.available)?,
                        used: finite(&asset.initial_margin)?,
                        upnl: finite(&asset.upnl)?,
                    };
                    total.total += balance.total;
                    total.free += balance.free;
                    total.used += balance.used;
                    total.upnl += balance.upnl;
                    currencies.push(CurrencyBalance {
                        currency: asset.asset,
                        balance,
                    });
                }
                if ![total.total, total.free, total.used, total.upnl]
                    .iter()
                    .all(|v| v.is_finite())
                {
                    return Err(error("Option balance overflow"));
                }
                cx.store.set_balance(total);
                cx.store.set_currency_balances(currencies);
            }
            Kind::Positions => {
                cx.store.invalidate_positions();
                let rows: Vec<PositionRow> =
                    serde_json::from_str(body).map_err(|_| error("Malformed option positions"))?;
                let mut positions = Vec::new();
                let mut option_rows = Vec::new();
                for row in rows {
                    let quantity = finite(&row.quantity)?;
                    if quantity == 0. && finite(&row.mark_value)? == 0. {
                        continue;
                    }
                    if cx.store.market(&row.symbol).is_none() {
                        return Err(error("Unknown option position symbol"));
                    }
                    let side = match row.side.as_str() {
                        "SHORT" => PositionSide::Short,
                        "LONG" => {
                            if quantity < 0. {
                                PositionSide::Short
                            } else {
                                PositionSide::Long
                            }
                        }
                        _ => return Err(error("Invalid option position side")),
                    };
                    let id = format!(
                        "{}-{}",
                        row.symbol,
                        if side == PositionSide::Short {
                            "short"
                        } else {
                            "long"
                        }
                    );
                    option_rows.push(self.position_option(cx, &row, &id, side, quantity.abs()));
                    positions.push(Position {
                        id,
                        symbol: row.symbol,
                        side,
                        entry_price: finite(&row.entry_price)?,
                        notional: finite(&row.mark_value)?.abs(),
                        leverage: 1.,
                        margin_type: None,
                        position_mode: None,
                        unrealized_pnl: finite(&row.upnl)?,
                        realized_pnl: None,
                        contracts: quantity.abs(),
                        liquidation_price: 0.,
                        margin_size: None,
                        last_update: Some(cx.now),
                    });
                }
                let settings: Vec<_> = positions
                    .iter()
                    .filter_map(|p| {
                        Some((
                            cx.store.market_index(&p.symbol)?,
                            MarketSetting {
                                leverage: 1.,
                                ..MarketSetting::default()
                            },
                        ))
                    })
                    .collect();
                cx.store.set_positions(positions);
                cx.store.set_position_options(option_rows);
                cx.store.reconcile_positions(true);
                cx.store.set_settings(settings);
            }
            Kind::Orders => {
                let rows: Vec<OrderRow> =
                    serde_json::from_str(body).map_err(|_| error("Malformed option orders"))?;
                // The cover never speaks for a contract this client does not carry; a row
                // naming none might be on a carried one, so it still fails the read.
                let orders = rows
                    .into_iter()
                    .filter(|r| r.symbol.is_empty() || cx.store.market(&r.symbol).is_some())
                    .map(|r| r.order(cx.now))
                    .collect::<Result<Vec<_>, _>>()?;
                let mut seen = HashSet::new();
                for order in &orders {
                    if cx.store.market(&order.symbol).is_none() || !seen.insert(order.id.clone()) {
                        return Err(error("Unknown or duplicate option order identity"));
                    }
                    let native = order
                        .id
                        .parse()
                        .map_err(|_| error("Invalid option order ID"))?;
                    let previous = cx
                        .store
                        .order(&order.id)
                        .filter(|o| o.symbol == order.symbol);
                    if self.account.order_terminal(order)
                        || previous.is_some_and(|o| {
                            matches!(o.status, OrderStatus::Closed | OrderStatus::Canceled)
                        })
                        || order.filled
                            < self
                                .known_native_filled(&order.symbol, native)
                                .max(previous.map_or(0., |o| o.filled))
                    {
                        return Err(error("Stale option order terminal or cumulative quantity"));
                    }
                }
                let token = request
                    .token
                    .take()
                    .ok_or_else(|| error("Missing order snapshot token"))?;
                // Every row above mapped, so a read no row changed under covers the account.
                let scope = safe_cex_engine::order_read_cover::OrderReadScope::Account {
                    key: "options",
                    account: &["options"],
                };
                // The token spans the entire response; no older read can clear a new mark.
                if cx.store.orders_snapshot_current(&token)
                    && !self.option_state.orders_owed
                    && cx
                        .orders_read_refusals(scope, |_| true, &orders)
                        .is_some_and(|refused| refused.is_empty())
                {
                    self.account.observe_snapshot_orders(&orders);
                    let _ = cx.commit_orders_read(scope, |_| true, orders, &[]);
                    cx.orders_reconciled_since(None, request.read_epoch);
                }
            }
        }
        Ok(())
    }
}

pub(crate) fn native_id<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Id {
        Number(u64),
        Text(String),
    }
    match Id::deserialize(d)? {
        Id::Number(id) => Ok(id),
        Id::Text(id) => id.parse().map_err(serde::de::Error::custom),
    }
}
pub(crate) fn placed_id(body: &str) -> Option<u64> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Proof {
        #[serde(deserialize_with = "native_id")]
        order_id: u64,
        code: Option<i64>,
    }
    if !body.trim_start().starts_with('{') {
        return None;
    }
    serde_json::from_str::<Proof>(body)
        .ok()
        .filter(|p| p.code.is_none() && p.order_id > 0)
        .map(|p| p.order_id)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HistoricalRow {
    #[serde(flatten)]
    order: OrderRow,
    #[serde(default, alias = "createDate")]
    create_time: f64,
    #[serde(default)]
    update_time: f64,
    #[serde(default)]
    avg_price: Option<String>,
}
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct HistoricalOrder {
    id: String,
    symbol: String,
    side: OrderSide,
    #[serde(rename = "type")]
    kind: OrderType,
    status: OrderStatus,
    price: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    average_price: Option<f64>,
    amount: f64,
    filled: f64,
    reduce_only: bool,
    created_time: f64,
    updated_time: f64,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FillRow {
    #[serde(default, deserialize_with = "optional_native_id")]
    trade_id: Option<u64>,
    #[serde(default, deserialize_with = "optional_native_id")]
    id: Option<u64>,
    #[serde(deserialize_with = "native_id")]
    order_id: u64,
    symbol: String,
    side: String,
    price: String,
    quantity: String,
    fee: String,
    quote_asset: String,
    liquidity: String,
    time: f64,
}
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct Fill {
    id: String,
    order_id: String,
    symbol: String,
    side: OrderSide,
    price: f64,
    qty: f64,
    timestamp: f64,
    commission: f64,
    commission_asset: String,
    maker: bool,
}

impl BinanceFutures {
    pub(crate) fn options_query(
        &mut self,
        cx: &mut Cx<'_, Pending>,
        query: safe_cex_engine::Query,
    ) {
        use safe_cex_engine::Query as Q;
        let (symbol, from, to, limit, kind) = match &query {
            Q::Fills {
                symbol: Some(symbol),
                from_ms,
                to_ms,
                limit,
                ..
            } => (symbol, *from_ms, *to_ms, *limit, Kind::Fills),
            Q::OrderHistory {
                symbol: Some(symbol),
                from_ms,
                to_ms,
                limit,
            } => (symbol, *from_ms, *to_ms, *limit, Kind::History),
            _ => {
                cx.refuse_command(safe_cex_engine::request_context::Operation::Read, VenueError::new("Binance Options history requires a symbol; income, public trades and client-ID lookup are unsupported").kind(ErrorKind::Unsupported));
                return;
            }
        };
        if symbol.is_empty()
            || [from, to]
                .into_iter()
                .flatten()
                .any(|v| !v.is_finite() || v < 0.)
            || matches!((from,to),(Some(a),Some(b)) if a>b)
            || limit.is_some_and(|n| n == 0 || n > 1000)
        {
            cx.refuse_command(
                safe_cex_engine::request_context::Operation::Read,
                error("Invalid Binance Options history bounds"),
            );
            return;
        }
        if !self.credentials.has_primary() {
            cx.refuse_command(
                safe_cex_engine::request_context::Operation::Read,
                error("Binance Options private credentials are required"),
            );
            return;
        }
        let Ok((selection, id)) = self
            .credentials
            .select(CredentialRole::Read { scope: None })
        else {
            cx.refuse_command(
                safe_cex_engine::request_context::Operation::Read,
                VenueError::new("Binance Options history requires credentials")
                    .kind(ErrorKind::AuthInvalid),
            );
            return;
        };
        let credential = selection.credential(id.credential.clone());
        let id = id.clone();
        let Ok(context) = cx.admit_http_command(reads::policy(Some(credential))) else {
            return;
        };
        let mut params = Query::new().str("symbol", symbol);
        if let Some(from) = from {
            params = params.num("startTime", from);
        }
        if let Some(to) = to {
            params = params.num("endTime", to);
        }
        if let Some(limit) = limit {
            params = params.num("limit", f64::from(limit));
        } else if from.is_some() {
            // The venue's own default page is 100 rows; ask for its maximum.
            params = params.num("limit", MAX_QUERY_ROWS as f64);
        }
        let path = if kind == Kind::Fills {
            self.paths.user_trades
        } else {
            self.paths.all_orders
        };
        let request = Request {
            context: context.clone(),
            kind,
            token: None,
            read_epoch: 0,
            query: Some(query),
        };
        self.managed_read(
            cx,
            context,
            reads::Read {
                url: format!("{}{path}", self.urls.rest),
                credentials: Some(id),
                query: params,
                stream: None,
            },
            Pending::Options(Box::new(request)),
        );
    }

    fn options_query_result(
        &self,
        request: &Request,
        body: &str,
    ) -> Result<(String, usize), VenueError> {
        let malformed = || error("Malformed Binance Options history response");
        match request.query.as_ref() {
            Some(safe_cex_engine::Query::Fills {
                symbol, order_id, ..
            }) => {
                let rows: Vec<FillRow> = serde_json::from_str(body).map_err(|_| malformed())?;
                let page_rows = rows.len();
                let mut fills = Vec::new();
                let mut seen = HashSet::new();
                for row in rows {
                    let trade_id = row.trade_id.or(row.id).ok_or_else(malformed)?;
                    if symbol.as_deref() != Some(row.symbol.as_str())
                        || trade_id == 0
                        || row.order_id == 0
                        || !row.time.is_finite()
                        || row.time < 0.
                    {
                        return Err(malformed());
                    }
                    if order_id
                        .as_ref()
                        .is_some_and(|id| *id != row.order_id.to_string())
                    {
                        continue;
                    }
                    if !seen.insert(trade_id) {
                        return Err(malformed());
                    }
                    let side = match row.side.as_str() {
                        "BUY" => OrderSide::Buy,
                        "SELL" => OrderSide::Sell,
                        _ => return Err(malformed()),
                    };
                    if !matches!(row.liquidity.as_str(), "MAKER" | "TAKER") {
                        return Err(malformed());
                    }
                    fills.push(Fill {
                        id: trade_id.to_string(),
                        order_id: row.order_id.to_string(),
                        symbol: row.symbol,
                        side,
                        price: positive(&row.price)?,
                        qty: positive(&row.quantity)?,
                        timestamp: row.time / 1000.,
                        commission: -finite(&row.fee)?,
                        commission_asset: row.quote_asset,
                        maker: row.liquidity == "MAKER",
                    });
                }
                Ok((
                    serde_json::to_string(&fills).map_err(|_| malformed())?,
                    page_rows,
                ))
            }
            Some(safe_cex_engine::Query::OrderHistory { symbol, .. }) => {
                let rows: Vec<HistoricalRow> =
                    serde_json::from_str(body).map_err(|_| malformed())?;
                let page_rows = rows.len();
                let mut history = Vec::new();
                let mut seen = HashSet::new();
                for row in rows {
                    let order = row.order.order(0.)?;
                    if symbol.as_deref() != Some(order.symbol.as_str())
                        || !seen.insert(order.id.clone())
                        || !row.create_time.is_finite()
                        || !row.update_time.is_finite()
                    {
                        return Err(malformed());
                    }
                    history.push(HistoricalOrder {
                        id: order.id,
                        symbol: order.symbol,
                        side: order.side,
                        kind: order.kind,
                        status: order.status,
                        price: order.price,
                        average_price: row
                            .avg_price
                            .as_deref()
                            .map(finite)
                            .transpose()?
                            .filter(|v| *v > 0.),
                        amount: order.amount,
                        filled: order.filled,
                        reduce_only: order.reduce_only,
                        created_time: row.create_time,
                        updated_time: row.update_time,
                    });
                }
                Ok((
                    serde_json::to_string(&history).map_err(|_| malformed())?,
                    page_rows,
                ))
            }
            _ => Err(malformed()),
        }
    }
}

/// The native row maximum of one history read.
const MAX_QUERY_ROWS: usize = 1000;

fn open_window(request: &Request) -> bool {
    matches!(
        request.query,
        Some(
            safe_cex_engine::Query::Fills {
                from_ms: Some(_),
                limit: None,
                ..
            } | safe_cex_engine::Query::OrderHistory {
                from_ms: Some(_),
                limit: None,
                ..
            }
        )
    )
}

fn optional_native_id<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    #[derive(Deserialize)]
    struct Id(#[serde(deserialize_with = "native_id")] u64);
    Option::<Id>::deserialize(d).map(|id| id.map(|id| id.0))
}

impl Request {
    pub(crate) fn startup_sections(&self) -> safe_cex_engine::startup::Sections {
        use safe_cex_engine::startup::Sections as S;
        match self.kind {
            Kind::Markets => S::MARKETS,
            Kind::Tickers | Kind::Marks => S::TICKERS,
            Kind::Balance => S::BALANCE,
            Kind::Positions => S::POSITIONS,
            Kind::Orders => S::ORDERS,
            _ => S::NONE,
        }
    }
}
